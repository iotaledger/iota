// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Downloads snapshot files through one queue, which limits how many download
//! attempts run at once, adapts that number to how the download server
//! responds, and retries failed attempts.

use std::{
    collections::{HashSet, VecDeque},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use backoff::{ExponentialBackoff, backoff::Backoff};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use indicatif::MultiProgress;
use object_store::path::Path;
use tokio::time::Instant;

use crate::progress::println_or_log;

/// After downloads of this many different files failed without a success
/// between them, or of as many files as the limit if it is lower, the limit of
/// parallel downloads is halved. A throttled download halves it on its own.
const FAILED_FILES_PER_DECREASE: usize = 3;

/// The shortest time between two decreases of the limit of parallel downloads.
/// Retries that start right after a decrease often fail for the same reason
/// before the lower limit can help.
const MIN_TIME_BETWEEN_DECREASES: Duration = Duration::from_secs(60);

/// After this many successful downloads since the last change of the limit of
/// parallel downloads, each started after the latest decrease, the limit is
/// raised by one.
const SUCCESSES_PER_INCREASE: usize = 10;

/// How many attempts a file whose bytes do not match the manifest checksum
/// gets.
const MAX_ATTEMPTS_WITH_A_WRONG_CHECKSUM: usize = 3;

/// The shortest pause after an attempt whose bytes did not match the manifest
/// checksum, so that a server or proxy that serves a cut-off file for a short
/// while does not use up all its attempts.
const MIN_PAUSE_AFTER_A_WRONG_CHECKSUM: Duration = Duration::from_secs(10);

/// What a failed download attempt says about the next attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DownloadFailure {
    /// The file is missing or access is denied; another attempt fails the
    /// same way.
    Permanent,
    /// The server asked for fewer requests (HTTP 429 or 503).
    Throttled,
    /// Any other failure, e.g. a reset connection or a timeout.
    Transient,
}

/// Classifies the failure of a download attempt by the HTTP status in the
/// error chain. An error without a status is [`DownloadFailure::Transient`].
///
/// Only the unsigned HTTP store reports a status. The other stores turn their
/// errors into text, so all their failures are transient.
pub(crate) fn classify_download_failure(err: &anyhow::Error) -> DownloadFailure {
    let status = err.chain().find_map(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
    });
    match status {
        Some(
            reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::UNAUTHORIZED,
        ) => DownloadFailure::Permanent,
        Some(reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE) => {
            DownloadFailure::Throttled
        }
        _ => DownloadFailure::Transient,
    }
}

/// The limit of download attempts that may run at once.
///
/// The limit starts at the maximum. It is halved, down to one, when the server
/// throttles a download or when the downloads of several files fail in a row,
/// at most once a minute, and it grows back by one after a run of successful
/// downloads.
pub(crate) struct ParallelDownloads {
    limit: usize,
    max: usize,
    num_decreases: u64,
    latest_decrease: Option<Instant>,
    successes_since_change: usize,
    // The files whose downloads failed since the last success.
    failed_files: HashSet<Path>,
}

impl ParallelDownloads {
    /// Starts with a limit of `max` attempts at once, which it never exceeds.
    pub(crate) fn new(max: NonZeroUsize) -> Self {
        Self {
            limit: max.get(),
            max: max.get(),
            num_decreases: 0,
            latest_decrease: None,
            successes_since_change: 0,
            failed_files: HashSet::new(),
        }
    }

    /// The number of attempts that may run at once now.
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// The limit at the start, which it never exceeds.
    pub(crate) fn max(&self) -> usize {
        self.max
    }

    /// How often the limit went down so far. Pass the value from the start
    /// of an attempt to [`Self::record_success`] or [`Self::record_failure`].
    pub(crate) fn num_decreases(&self) -> u64 {
        self.num_decreases
    }

    /// Records a successful attempt that started when [`Self::num_decreases`]
    /// returned `num_decreases_at_start`. Returns a line to show the operator
    /// when the limit is back at the maximum.
    pub(crate) fn record_success(&mut self, num_decreases_at_start: u64) -> Option<String> {
        // Any success shows that the server still serves files.
        self.failed_files.clear();
        // Only a download that started at the current limit shows that the
        // limit works.
        if num_decreases_at_start != self.num_decreases {
            return None;
        }
        self.successes_since_change += 1;
        if self.successes_since_change < SUCCESSES_PER_INCREASE {
            return None;
        }
        self.successes_since_change = 0;
        if self.limit == self.max {
            return None;
        }
        self.limit += 1;
        (self.limit == self.max).then(|| format!("Parallel downloads are back at {}", self.max))
    }

    /// Records an attempt to download `path` that failed with `failure` at
    /// `now` and started when [`Self::num_decreases`] returned
    /// `num_decreases_at_start`. Returns a line to show the operator when the
    /// limit went down.
    pub(crate) fn record_failure(
        &mut self,
        path: &Path,
        failure: DownloadFailure,
        num_decreases_at_start: u64,
        now: Instant,
    ) -> Option<String> {
        let reason = match failure {
            DownloadFailure::Permanent => return None,
            DownloadFailure::Throttled => "the download server asks for fewer requests",
            DownloadFailure::Transient => "downloads keep failing",
        };
        // A failure of an attempt that started before the latest decrease
        // happened under the old limit, which is already reduced. At a limit
        // of one there is nothing to lower.
        if num_decreases_at_start != self.num_decreases || self.limit == 1 {
            return None;
        }
        // The limit should not grow while downloads at it still fail.
        self.successes_since_change = 0;
        if failure == DownloadFailure::Transient {
            // One file that keeps failing says little about the server. At a
            // low limit few files run at once, so fewer have to fail.
            self.failed_files.insert(path.clone());
        }
        let decreased_recently = self
            .latest_decrease
            .is_some_and(|latest| now < latest + MIN_TIME_BETWEEN_DECREASES);
        if decreased_recently
            || (failure == DownloadFailure::Transient
                && self.failed_files.len() < FAILED_FILES_PER_DECREASE.min(self.limit))
        {
            return None;
        }
        self.num_decreases += 1;
        self.latest_decrease = Some(now);
        self.failed_files.clear();
        let old_limit = self.limit;
        self.limit = (old_limit / 2).max(1);
        Some(format!(
            "Parallel downloads reduced from {old_limit} to {}, {reason}",
            self.limit
        ))
    }
}

/// How long the download of one file is retried, and the pauses between its
/// attempts.
#[derive(Clone)]
pub(crate) struct DownloadRetries {
    /// The longest time the attempts of one file and the pauses between them
    /// may take. Time spent waiting until fewer downloads run than the limit
    /// does not count. A file always gets a second attempt, even when its
    /// first attempt alone took longer. A failed retry also ends the run when
    /// no download made progress for this long.
    pub(crate) timeout: Duration,
    /// The pauses between the attempts of one file. Each file starts with a
    /// copy of it.
    pub(crate) pauses: ExponentialBackoff,
}

impl DownloadRetries {
    /// Retries each file for up to `timeout`, with growing pauses.
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            pauses: ExponentialBackoff {
                max_elapsed_time: None,
                ..Default::default()
            },
        }
    }
}

/// Pauses that all last `pause`.
#[cfg(test)]
pub(crate) fn constant_pauses(pause: Duration) -> ExponentialBackoff {
    ExponentialBackoff {
        current_interval: pause,
        initial_interval: pause,
        max_interval: pause,
        randomization_factor: 0.0,
        max_elapsed_time: None,
        ..Default::default()
    }
}

/// Why a download attempt failed.
pub(crate) enum FailedAttempt {
    /// The download failed. The file is retried unless the failure is
    /// permanent. `took` is how long the attempt ran.
    Download {
        error: anyhow::Error,
        took: Duration,
    },
    /// The downloaded bytes do not match the manifest checksum. The file gets
    /// a few attempts, and the failure does not lower the limit of parallel
    /// downloads. `took` is how long the attempt ran.
    WrongChecksum {
        error: anyhow::Error,
        took: Duration,
    },
    /// Any other failure, e.g. a failed write. It ends the run at once.
    Other(anyhow::Error),
}

/// Formats `duration` in whole seconds, minutes and hours, e.g. `1m 40s`, or
/// in milliseconds when it is shorter than a second, e.g. `500ms`.
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs == 0 {
        return format!("{}ms", duration.as_millis());
    }
    let (hours, minutes, seconds) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m {seconds}s"),
        _ => format!("{hours}h {minutes}m {seconds}s"),
    }
}

/// A file of the queue that has been tried, with what its retries used up.
struct StartedFile<File> {
    path: Path,
    file: File,
    pauses: ExponentialBackoff,
    time_spent: Duration,
    num_attempts: usize,
    num_wrong_checksums: usize,
}

/// The end of one attempt.
struct FinishedAttempt<File, Output> {
    started: StartedFile<File>,
    num_decreases_at_start: u64,
    result: Result<Output, FailedAttempt>,
}

/// Downloads files with no more attempts at once than the limit of
/// [`ParallelDownloads`], and retries a failed attempt after a pause, as
/// [`DownloadRetries`] says.
///
/// A file not tried yet starts only while the running downloads and the files
/// waiting for their next attempt are fewer than the maximum limit. A file
/// whose pause is over starts before a file not tried yet. Each failed
/// attempt, each decrease of the limit, and its return to the maximum are
/// shown on the progress display.
pub(crate) struct DownloadQueue<'a, File, Output, StartAttempt> {
    not_tried: VecDeque<(Path, File)>,
    waiting_for_retry: Vec<(Instant, StartedFile<File>)>,
    running: FuturesUnordered<BoxFuture<'a, FinishedAttempt<File, Output>>>,
    start_attempt: StartAttempt,
    parallel_downloads: &'a mut ParallelDownloads,
    retries: DownloadRetries,
    multi_progress: MultiProgress,
    // Counts every byte any attempt received.
    bytes_received: Arc<AtomicU64>,
    // When a download last succeeded or any attempt last received bytes, or
    // when the queue was created, and the count of bytes at that time.
    latest_progress: Instant,
    bytes_at_latest_progress: u64,
}

impl<'a, File, Output, StartAttempt> DownloadQueue<'a, File, Output, StartAttempt>
where
    File: Send + 'a,
    Output: Send + 'a,
    StartAttempt: FnMut(&Path, &File) -> BoxFuture<'a, Result<Output, FailedAttempt>>,
{
    /// A queue of `files`, each with the path that the messages name it by.
    ///
    /// `start_attempt` is called once for each attempt, at the moment the
    /// attempt may start. Its future is polled only while [`Self::next`] is.
    ///
    /// `bytes_received` must count every byte the attempts receive, failed
    /// attempts included. Bytes that arrive count as progress: while they do,
    /// a failed retry does not end the run for lack of a successful download.
    /// Each file's own retry time still ends it.
    pub(crate) fn new(
        files: impl IntoIterator<Item = (Path, File)>,
        start_attempt: StartAttempt,
        parallel_downloads: &'a mut ParallelDownloads,
        retries: DownloadRetries,
        multi_progress: MultiProgress,
        bytes_received: Arc<AtomicU64>,
    ) -> Self {
        let bytes_at_latest_progress = bytes_received.load(Ordering::Relaxed);
        Self {
            not_tried: files.into_iter().collect(),
            waiting_for_retry: Vec::new(),
            running: FuturesUnordered::new(),
            start_attempt,
            parallel_downloads,
            retries,
            multi_progress,
            bytes_received,
            latest_progress: Instant::now(),
            bytes_at_latest_progress,
        }
    }

    /// The time since a download last succeeded or an attempt last received
    /// bytes.
    fn time_without_progress(&mut self) -> Duration {
        let now = Instant::now();
        let bytes = self.bytes_received.load(Ordering::Relaxed);
        if bytes != self.bytes_at_latest_progress {
            self.bytes_at_latest_progress = bytes;
            self.latest_progress = now;
        }
        now - self.latest_progress
    }

    /// The next downloaded file, in the order the downloads end. When it
    /// returns a file, the attempts that its end allows have already started.
    /// Returns `None` once every file is downloaded, and on every call after
    /// that.
    ///
    /// Cancel safe: a dropped call loses no file.
    ///
    /// # Errors
    ///
    /// Returns an error when an attempt fails with [`FailedAttempt::Other`],
    /// when a download fails with a missing file or denied access, when a
    /// file still fails after its retries used up the timeout, when a retry
    /// fails while no download made progress for the timeout, or when a
    /// file's bytes did not match the manifest checksum in a few attempts.
    /// Attempts that still run go on until the queue is dropped.
    pub(crate) async fn next(&mut self) -> Option<anyhow::Result<(File, Output)>> {
        loop {
            self.start_attempts();
            let earliest_retry = self
                .waiting_for_retry
                .iter()
                .map(|(not_before, _)| *not_before)
                .min();
            if self.running.is_empty() {
                tokio::time::sleep_until(earliest_retry?).await;
                continue;
            }
            let below_limit = self.running.len() < self.parallel_downloads.limit();
            let finished = match earliest_retry.filter(|_| below_limit) {
                Some(not_before) => tokio::select! {
                    finished = self.running.next() => finished,
                    () = tokio::time::sleep_until(not_before) => continue,
                },
                None => self.running.next().await,
            };
            if let Some(result) = finished.and_then(|finished| self.finish(finished)) {
                return Some(result);
            }
        }
    }

    /// Starts attempts as long as the limit and the maximum allow.
    fn start_attempts(&mut self) {
        let now = Instant::now();
        while self.running.len() < self.parallel_downloads.limit() {
            let ready_retry = self
                .waiting_for_retry
                .iter()
                .enumerate()
                .filter(|(_, (not_before, _))| *not_before <= now)
                .min_by_key(|(_, (not_before, _))| *not_before)
                .map(|(index, _)| index);
            let mut started = if let Some(index) = ready_retry {
                self.waiting_for_retry.remove(index).1
            } else if self.running.len() + self.waiting_for_retry.len()
                < self.parallel_downloads.max()
            {
                let Some((path, file)) = self.not_tried.pop_front() else {
                    break;
                };
                StartedFile {
                    path,
                    file,
                    pauses: self.retries.pauses.clone(),
                    time_spent: Duration::ZERO,
                    num_attempts: 0,
                    num_wrong_checksums: 0,
                }
            } else {
                break;
            };
            started.num_attempts += 1;
            let attempt = (self.start_attempt)(&started.path, &started.file);
            let num_decreases_at_start = self.parallel_downloads.num_decreases();
            self.running.push(
                async move {
                    FinishedAttempt {
                        result: attempt.await,
                        started,
                        num_decreases_at_start,
                    }
                }
                .boxed(),
            );
        }
    }

    /// Handles the end of an attempt. Returns what [`Self::next`] returns, or
    /// `None` when the file waits for its next attempt.
    fn finish(
        &mut self,
        finished: FinishedAttempt<File, Output>,
    ) -> Option<anyhow::Result<(File, Output)>> {
        let FinishedAttempt {
            mut started,
            num_decreases_at_start,
            result,
        } = finished;
        let path = started.path.clone();
        let (error, took, wrong_checksum) = match result {
            Ok(output) => {
                self.latest_progress = Instant::now();
                if let Some(line) = self
                    .parallel_downloads
                    .record_success(num_decreases_at_start)
                {
                    self.println(line);
                }
                self.start_attempts();
                return Some(Ok((started.file, output)));
            }
            Err(FailedAttempt::Other(error)) => return Some(Err(error)),
            Err(FailedAttempt::WrongChecksum { error, took }) => {
                started.num_wrong_checksums += 1;
                if started.num_wrong_checksums >= MAX_ATTEMPTS_WITH_A_WRONG_CHECKSUM {
                    self.println(format!(
                        "Download of {path} failed, its checksum did not match in {} attempts: \
                         {error:#}",
                        started.num_wrong_checksums,
                    ));
                    return Some(Err(error.context(format!("failed to download {path}"))));
                }
                (error, took, true)
            }
            Err(FailedAttempt::Download { error, took }) => {
                let failure = classify_download_failure(&error);
                if let Some(line) = self.parallel_downloads.record_failure(
                    &path,
                    failure,
                    num_decreases_at_start,
                    Instant::now(),
                ) {
                    self.println(line);
                }
                if failure == DownloadFailure::Permanent {
                    self.println(format!(
                        "Download of {path} failed and is not retried: {error:#}"
                    ));
                    return Some(Err(error.context(format!("failed to download {path}"))));
                }
                (error, took, false)
            }
        };
        started.time_spent += took;
        let timeout = self.retries.timeout;
        let is_first_attempt = started.num_attempts == 1;
        // Each file's retry time counts only its own attempts and pauses. When
        // the limit is low and every attempt fails slowly, the files take
        // turns and the run would last many times the timeout. Attempts that
        // receive bytes before they fail still count as progress, so then the
        // files' own retry times end the run.
        let without_progress = self.time_without_progress();
        if !is_first_attempt && !wrong_checksum && without_progress > timeout {
            self.println(format!(
                "Download of {path} failed, and no download made progress for {}: {error:#}",
                format_duration(without_progress),
            ));
            return Some(Err(error.context(format!(
                "failed to download {path}; no download made progress for {}",
                format_duration(without_progress)
            ))));
        }
        let pause = started
            .pauses
            .next_backoff()
            .map(|pause| {
                if wrong_checksum {
                    pause.max(MIN_PAUSE_AFTER_A_WRONG_CHECKSUM)
                } else {
                    pause
                }
            })
            // A wrong checksum is bounded by its number of attempts.
            .filter(|pause| {
                is_first_attempt || wrong_checksum || started.time_spent + *pause <= timeout
            });
        let Some(pause) = pause else {
            self.println(format!(
                "Download of {path} failed, its retries ran out after {}: {error:#}",
                format_duration(started.time_spent),
            ));
            return Some(Err(error.context(format!("failed to download {path}"))));
        };
        let attempts_left = if wrong_checksum {
            format!(
                "attempt {} of {MAX_ATTEMPTS_WITH_A_WRONG_CHECKSUM}",
                started.num_wrong_checksums + 1
            )
        } else if started.time_spent + pause > timeout {
            "one more attempt".to_owned()
        } else {
            format!(
                "retried for {} of {}",
                format_duration(started.time_spent),
                format_duration(timeout)
            )
        };
        self.println(format!(
            "Download of {path} failed, next attempt in {} ({attempts_left}): {error:#}",
            format_duration(pause),
        ));
        started.time_spent += pause;
        self.waiting_for_retry
            .push((Instant::now() + pause, started));
        None
    }

    /// Shows `line` above the progress bars, which would otherwise draw over
    /// the end of a long line, or logs it when the display is hidden.
    fn println(&self, line: String) {
        // Failing to show a status line must not fail a download.
        println_or_log(&self.multi_progress, line).ok();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet, HashMap},
        num::NonZeroUsize,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };

    use futures::{FutureExt, future::BoxFuture};
    use indicatif::{MultiProgress, ProgressDrawTarget};
    use object_store::path::Path;
    use tokio::time::Instant;

    use super::{
        DownloadFailure, DownloadQueue, DownloadRetries, FailedAttempt, ParallelDownloads,
        classify_download_failure, constant_pauses, format_duration,
    };
    use crate::{
        progress::DEFAULT_DOWNLOAD_RETRY_TIMEOUT,
        tests::{capture_default_tool_logs, operator_lines},
    };

    const NAMES: [&str; 10] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];

    fn parallel_downloads(max: usize) -> ParallelDownloads {
        ParallelDownloads::new(NonZeroUsize::new(max).unwrap())
    }

    /// A limit of `max` parallel downloads that a throttled attempt already
    /// halved.
    fn halved_parallel_downloads(max: usize) -> ParallelDownloads {
        let mut parallel_downloads = parallel_downloads(max);
        parallel_downloads.record_failure(
            &Path::from("x"),
            DownloadFailure::Throttled,
            0,
            Instant::now(),
        );
        assert_eq!(parallel_downloads.limit(), max / 2);
        parallel_downloads
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn retries(timeout: Duration, pause: Duration) -> DownloadRetries {
        DownloadRetries {
            timeout,
            pauses: constant_pauses(pause),
        }
    }

    fn hidden_multi_progress() -> MultiProgress {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    }

    fn status_error(status: http::StatusCode) -> anyhow::Error {
        let response =
            reqwest::Response::from(http::Response::builder().status(status).body("").unwrap());
        anyhow::Error::new(response.error_for_status().unwrap_err()).context("failed to get file")
    }

    /// How a scripted attempt ends.
    #[derive(Clone, Copy)]
    enum Outcome {
        Succeeds,
        FailsTransiently,
        IsThrottled,
        FindsNoFile,
        HasWrongChecksum,
        FailsToWrite,
        /// Fails at once with a transient error when the attempt starts before
        /// this time after the script started, as in a network outage on the
        /// client side. Succeeds after the attempt's time otherwise.
        FailsAtOnceBefore(Duration),
    }

    /// An attempt that ends with `outcome` after `took`.
    #[derive(Clone, Copy)]
    struct ScriptedAttempt {
        took: Duration,
        outcome: Outcome,
    }

    fn after(millis: u64, outcome: Outcome) -> ScriptedAttempt {
        ScriptedAttempt {
            took: ms(millis),
            outcome,
        }
    }

    #[derive(Default)]
    struct AttemptLog {
        // The file and start time of each attempt, in the order they started.
        started: Vec<(&'static str, Duration)>,
        num_running: usize,
        max_running: usize,
    }

    /// Files whose attempts go as their scripts say; the last attempt of a
    /// script repeats. The attempts do no I/O, they only wait on the clock.
    struct Script {
        files: Vec<&'static str>,
        attempts: Arc<HashMap<&'static str, Vec<ScriptedAttempt>>>,
        log: Arc<Mutex<AttemptLog>>,
        start: Instant,
    }

    impl Script {
        fn new(files: Vec<(&'static str, Vec<ScriptedAttempt>)>) -> Self {
            Self {
                files: files.iter().map(|(name, _)| *name).collect(),
                attempts: Arc::new(files.into_iter().collect()),
                log: Arc::default(),
                start: Instant::now(),
            }
        }

        /// Every file of `NAMES` with the same script.
        fn all_names(attempts: &[ScriptedAttempt]) -> Self {
            Self::new(
                NAMES
                    .iter()
                    .map(|&name| (name, attempts.to_vec()))
                    .collect(),
            )
        }

        fn files(&self) -> Vec<(Path, &'static str)> {
            self.files
                .iter()
                .map(|&name| (Path::from(name), name))
                .collect()
        }

        fn start_attempt<'a>(
            &self,
        ) -> impl FnMut(
            &Path,
            &&'static str,
        ) -> BoxFuture<'a, Result<&'static str, FailedAttempt>>
        + use<'a> {
            let attempts = self.attempts.clone();
            let log = self.log.clone();
            let start = self.start;
            move |_path: &Path,
                  name: &&'static str|
                  -> BoxFuture<'a, Result<&'static str, FailedAttempt>> {
                let name = *name;
                let attempt = {
                    let mut log = log.lock().unwrap();
                    let num_earlier = log.started.iter().filter(|(n, _)| *n == name).count();
                    let started_at = start.elapsed();
                    log.started.push((name, started_at));
                    log.num_running += 1;
                    log.max_running = log.max_running.max(log.num_running);
                    let script = &attempts[name];
                    match script[num_earlier.min(script.len() - 1)] {
                        ScriptedAttempt {
                            took,
                            outcome: Outcome::FailsAtOnceBefore(outage_end),
                        } => {
                            if started_at < outage_end {
                                after(0, Outcome::FailsTransiently)
                            } else {
                                ScriptedAttempt {
                                    took,
                                    outcome: Outcome::Succeeds,
                                }
                            }
                        }
                        attempt => attempt,
                    }
                };
                let log = log.clone();
                async move {
                    tokio::time::sleep(attempt.took).await;
                    log.lock().unwrap().num_running -= 1;
                    let download_failure = |error| FailedAttempt::Download {
                        error,
                        took: attempt.took,
                    };
                    match attempt.outcome {
                        Outcome::Succeeds => Ok(name),
                        Outcome::FailsTransiently => {
                            Err(download_failure(anyhow::anyhow!("connection reset")))
                        }
                        Outcome::IsThrottled => Err(download_failure(status_error(
                            http::StatusCode::TOO_MANY_REQUESTS,
                        ))),
                        Outcome::FindsNoFile => {
                            Err(download_failure(status_error(http::StatusCode::NOT_FOUND)))
                        }
                        Outcome::HasWrongChecksum => Err(FailedAttempt::WrongChecksum {
                            error: anyhow::anyhow!("checksum does not match"),
                            took: attempt.took,
                        }),
                        Outcome::FailsToWrite => {
                            Err(FailedAttempt::Other(anyhow::anyhow!("no space left")))
                        }
                        Outcome::FailsAtOnceBefore(_) => {
                            unreachable!("the attempt's outcome is chosen when it starts")
                        }
                    }
                }
                .boxed()
            }
        }

        /// The file and start time of each attempt, in the order they
        /// started.
        fn started(&self) -> Vec<(&'static str, Duration)> {
            self.log.lock().unwrap().started.clone()
        }

        /// The file of each attempt, in the order they started.
        fn started_files(&self) -> Vec<&'static str> {
            self.started().into_iter().map(|(name, _)| name).collect()
        }

        fn max_running(&self) -> usize {
            self.log.lock().unwrap().max_running
        }
    }

    /// Takes every file out of `queue`, in the order the downloads end.
    async fn download_all<'a, StartAttempt>(
        queue: &mut DownloadQueue<'a, &'static str, &'static str, StartAttempt>,
    ) -> anyhow::Result<Vec<&'static str>>
    where
        StartAttempt:
            FnMut(&Path, &&'static str) -> BoxFuture<'a, Result<&'static str, FailedAttempt>>,
    {
        let mut downloaded = Vec::new();
        while let Some(result) = queue.next().await {
            let (file, output) = result?;
            assert_eq!(file, output);
            downloaded.push(file);
        }
        Ok(downloaded)
    }

    #[tokio::test(start_paused = true)]
    async fn no_more_attempts_than_the_limit_run_at_once() {
        let script = Script::all_names(&[after(10, Outcome::Succeeds)]);
        let mut parallel_downloads = parallel_downloads(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(1000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        let mut downloaded = download_all(&mut queue).await.unwrap();
        downloaded.sort();
        assert_eq!(downloaded, NAMES);
        assert_eq!(script.max_running(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_attempt_starts_again_only_after_its_pause() {
        let script = Script::new(vec![(
            "a",
            vec![
                after(10, Outcome::FailsTransiently),
                after(10, Outcome::Succeeds),
            ],
        )]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(100)),
            hidden_multi_progress(),
            Arc::default(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["a"]);
        assert_eq!(script.started(), [("a", ms(0)), ("a", ms(110))]);
    }

    /// Files waiting for their next attempt count against the maximum, so a
    /// server that fails every attempt does not get a first attempt of every
    /// file.
    #[tokio::test(start_paused = true)]
    async fn while_attempts_fail_no_more_than_the_maximum_number_of_files_are_started() {
        let script = Script::all_names(&[after(10, Outcome::FailsTransiently)]);
        let mut parallel_downloads = parallel_downloads(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(1000), ms(100)),
            hidden_multi_progress(),
            Arc::default(),
        );

        download_all(&mut queue).await.unwrap_err();
        let started_files: BTreeSet<_> = script.started_files().into_iter().collect();
        assert_eq!(started_files, BTreeSet::from(["a", "b"]));
    }

    /// With a limit of one, b runs while a pauses. When b ends, a's pause is
    /// over, and a starts before c.
    #[tokio::test(start_paused = true)]
    async fn a_file_whose_pause_is_over_starts_before_a_file_not_yet_tried() {
        let script = Script::new(vec![
            (
                "a",
                vec![
                    after(10, Outcome::FailsTransiently),
                    after(10, Outcome::Succeeds),
                ],
            ),
            ("b", vec![after(100, Outcome::Succeeds)]),
            ("c", vec![after(10, Outcome::Succeeds)]),
        ]);
        let mut parallel_downloads = halved_parallel_downloads(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["b", "a", "c"]);
        assert_eq!(script.started_files(), ["a", "b", "a", "c"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_waiting_for_retry_does_not_count_as_a_running_download() {
        let script = Script::new(vec![
            (
                "a",
                vec![
                    after(10, Outcome::FailsTransiently),
                    after(10, Outcome::Succeeds),
                ],
            ),
            ("b", vec![after(10, Outcome::Succeeds)]),
        ]);
        let mut parallel_downloads = halved_parallel_downloads(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1000)),
            hidden_multi_progress(),
            Arc::default(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["b", "a"]);
        assert_eq!(
            script.started(),
            [("a", ms(0)), ("b", ms(10)), ("a", ms(1010))]
        );
    }

    /// Eight attempts start, and three of them are throttled. The first one
    /// halves the limit to four; the other two started before that, so they
    /// do not lower it again. The other five still run, ending one every 100 ms, so
    /// the next attempt starts only once three of them run.
    #[tokio::test(start_paused = true)]
    async fn after_a_decrease_nothing_starts_until_fewer_downloads_run_than_the_limit() {
        let mut files: Vec<_> = NAMES[..3]
            .iter()
            .map(|&name| {
                (
                    name,
                    vec![
                        after(10, Outcome::IsThrottled),
                        after(10, Outcome::Succeeds),
                    ],
                )
            })
            .collect();
        files.extend((3..8u64).map(|i| {
            (
                NAMES[i as usize],
                vec![after(100 * (i - 2), Outcome::Succeeds)],
            )
        }));
        files.extend(
            NAMES[8..]
                .iter()
                .map(|&name| (name, vec![after(10, Outcome::Succeeds)])),
        );
        let script = Script::new(files);
        let mut parallel_downloads = parallel_downloads(8);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        let mut downloaded = download_all(&mut queue).await.unwrap();
        downloaded.sort();
        assert_eq!(downloaded, NAMES);
        let started = script.started();
        assert!(
            started[..8].iter().all(|&(_, at)| at == ms(0)),
            "{started:?}"
        );
        // The throttled files lower the limit to 4 at 10 ms. Of the five
        // other downloads, two have to end before fewer than 4 run.
        assert_eq!(started[8], ("a", ms(200)), "{started:?}");
        drop(queue);
        assert_eq!(parallel_downloads.limit(), 4);
    }

    /// a's attempts and pauses take 10 + 1 + 10 + 1 + 10 ms, more than the
    /// timeout of 25 ms. Between its first two attempts, a waits 49 ms for b
    /// to end, as the limit is one, which does not count.
    #[tokio::test(start_paused = true)]
    async fn the_retry_time_counts_attempts_and_pauses_but_not_the_wait_for_the_limit() {
        let script = Script::new(vec![
            ("a", vec![after(10, Outcome::FailsTransiently)]),
            ("b", vec![after(50, Outcome::Succeeds)]),
        ]);
        let mut parallel_downloads = halved_parallel_downloads(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(25), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();

        let (file, _) = queue.next().await.unwrap().unwrap();
        assert_eq!(file, "b");
        let error = queue.next().await.unwrap().unwrap_err();
        assert_eq!(start.elapsed(), ms(81));
        assert!(
            format!("{error:#}").contains("connection reset"),
            "{error:#}"
        );
        assert_eq!(script.started_files(), ["a", "b", "a", "a"]);
    }

    /// The first attempt alone takes longer than the retry timeout, and the
    /// file still gets a second attempt.
    #[tokio::test(start_paused = true)]
    async fn a_first_attempt_longer_than_the_retry_timeout_is_retried() {
        let script = Script::new(vec![(
            "a",
            vec![
                after(30, Outcome::FailsTransiently),
                after(30, Outcome::Succeeds),
            ],
        )]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(25), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["a"]);
        assert_eq!(script.started(), [("a", ms(0)), ("a", ms(31))]);
    }

    /// A second attempt that also fails after the retry timeout is used up
    /// ends the run.
    #[tokio::test(start_paused = true)]
    async fn the_attempt_after_a_first_attempt_longer_than_the_retry_timeout_is_the_last() {
        let script = Script::new(vec![("a", vec![after(30, Outcome::FailsTransiently)])]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(25), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        download_all(&mut queue).await.unwrap_err();
        assert_eq!(script.started_files(), ["a", "a"]);
    }

    /// A file whose bytes keep failing the checksum gets three attempts, at
    /// least 10 s apart, even after its retry timeout of 5 s, and these
    /// failures of several files do not lower the limit of parallel downloads.
    #[tokio::test(start_paused = true)]
    async fn a_wrong_checksum_ends_the_run_after_three_attempts_and_keeps_the_limit() {
        let script = Script::new(
            ["a", "b", "c"]
                .map(|name| (name, vec![after(10, Outcome::HasWrongChecksum)]))
                .to_vec(),
        );
        let mut parallel_downloads = parallel_downloads(4);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(5_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        let error = download_all(&mut queue).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("checksum does not match"),
            "{error:#}"
        );
        let started_files = script.started_files();
        let most_attempts_of_a_file = ["a", "b", "c"]
            .map(|name| {
                started_files
                    .iter()
                    .filter(|started| **started == name)
                    .count()
            })
            .into_iter()
            .max();
        assert_eq!(most_attempts_of_a_file, Some(3), "{started_files:?}");
        let started = script.started();
        for name in ["a", "b", "c"] {
            let starts: Vec<_> = started
                .iter()
                .filter(|(started_name, _)| *started_name == name)
                .map(|(_, at)| *at)
                .collect();
            for pair in starts.windows(2) {
                assert!(
                    pair[1] - pair[0] >= super::MIN_PAUSE_AFTER_A_WRONG_CHECKSUM,
                    "{name}: {starts:?}"
                );
            }
        }
        drop(queue);
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_file_ends_the_run_at_once() {
        let script = Script::new(vec![
            ("a", vec![after(10, Outcome::FindsNoFile)]),
            ("b", vec![after(1000, Outcome::Succeeds)]),
        ]);
        let mut parallel_downloads = parallel_downloads(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();

        let error = queue.next().await.unwrap().unwrap_err();
        assert_eq!(start.elapsed(), ms(10));
        let message = format!("{error:#}");
        assert!(
            message.contains("failed to download a") && message.contains("404"),
            "{message}"
        );
        assert_eq!(script.started_files(), ["a", "b"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_other_than_a_download_ends_the_run_at_once() {
        let script = Script::new(vec![("a", vec![after(10, Outcome::FailsToWrite)])]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();

        let error = queue.next().await.unwrap().unwrap_err();
        assert_eq!(start.elapsed(), ms(10));
        assert!(format!("{error:#}").contains("no space left"), "{error:#}");
        assert_eq!(script.started_files(), ["a"]);
    }

    /// Every attempt fails after 10 ms, and the pauses last 100 ms. The first
    /// three failures halve the limit to one, but the pauses leave room for
    /// the attempts of the other files, so a never waits for the limit. Its ten
    /// attempts and nine pauses take 1 s, the timeout, and end the run.
    #[tokio::test(start_paused = true)]
    async fn when_every_attempt_fails_the_run_ends_one_retry_timeout_after_the_first_attempt() {
        const TIMEOUT: Duration = Duration::from_secs(1);
        let script = Script::all_names(&[after(10, Outcome::FailsTransiently)]);
        let mut parallel_downloads = parallel_downloads(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(TIMEOUT, ms(100)),
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();

        download_all(&mut queue).await.unwrap_err();
        assert_eq!(start.elapsed(), TIMEOUT);
        let started_files: BTreeSet<_> = script.started_files().into_iter().collect();
        assert_eq!(started_files, BTreeSet::from(["a", "b", "c"]));
    }

    /// A limit of four parallel downloads that failures already took down to
    /// one.
    fn parallel_downloads_lowered_to_one() -> ParallelDownloads {
        let mut parallel_downloads = parallel_downloads(4);
        let now = Instant::now();
        for (name, at) in [("x", now), ("y", now), ("z", now)].into_iter().chain(
            [("v", now), ("w", now)]
                .map(|(name, at)| (name, at + super::MIN_TIME_BETWEEN_DECREASES)),
        ) {
            let num_decreases = parallel_downloads.num_decreases();
            parallel_downloads.record_failure(
                &Path::from(name),
                DownloadFailure::Transient,
                num_decreases,
                at,
            );
        }
        assert_eq!(parallel_downloads.limit(), 1);
        parallel_downloads
    }

    /// At a limit of one, the started files take turns, and each one's retry
    /// time only counts its own attempts, 100 s each: a fails at 100 s, b at
    /// 200 s, a again at 300 s. b's second attempt fails at 400 s, when no
    /// download made progress for longer than the 300 s timeout, and ends the
    /// run, although b's own retry time is only 200 s.
    #[tokio::test(start_paused = true)]
    async fn the_run_ends_when_no_download_received_bytes_for_the_retry_timeout() {
        const TIMEOUT: Duration = Duration::from_secs(300);
        let script = Script::all_names(&[after(100_000, Outcome::FailsTransiently)]);
        let mut parallel_downloads = parallel_downloads_lowered_to_one();
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(TIMEOUT, ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();

        let error = download_all(&mut queue).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("no download made progress"),
            "{error:#}"
        );
        assert!(
            start.elapsed() >= Duration::from_secs(400)
                && start.elapsed() < Duration::from_secs(401),
            "{:?}",
            start.elapsed()
        );
    }

    /// As in the test above, but bytes keep arriving, so b's failure at 400 s
    /// does not end the run. a's third attempt fails at 500 s, when a's own
    /// retry time is used up.
    #[tokio::test(start_paused = true)]
    async fn received_bytes_keep_the_run_going_until_a_files_retry_time_is_used_up() {
        const TIMEOUT: Duration = Duration::from_secs(300);
        let script = Script::all_names(&[after(100_000, Outcome::FailsTransiently)]);
        let mut parallel_downloads = parallel_downloads_lowered_to_one();
        let bytes_received = Arc::new(AtomicU64::new(0));
        let receiving = tokio::spawn({
            let bytes_received = bytes_received.clone();
            async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    bytes_received.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(TIMEOUT, ms(1)),
            hidden_multi_progress(),
            bytes_received,
        );
        let start = Instant::now();

        let error = download_all(&mut queue).await.unwrap_err();
        receiving.abort();
        let message = format!("{error:#}");
        assert!(
            !message.contains("no download made progress")
                && message.contains("failed to download a"),
            "{message}"
        );
        assert!(
            start.elapsed() >= Duration::from_secs(500)
                && start.elapsed() < Duration::from_secs(501),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn calling_next_again_after_dropping_it_returns_every_file_exactly_once() {
        let mut files = vec![(
            "a",
            vec![
                after(7, Outcome::FailsTransiently),
                after(5, Outcome::Succeeds),
            ],
        )];
        files.extend(
            (1..10u64).map(|i| (NAMES[i as usize], vec![after(3 * i + 1, Outcome::Succeeds)])),
        );
        let script = Script::new(files);
        let mut parallel_downloads = parallel_downloads(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(2)),
            hidden_multi_progress(),
            Arc::default(),
        );

        let mut downloaded = Vec::new();
        let mut num_dropped = 0;
        loop {
            match tokio::time::timeout(ms(2), queue.next()).await {
                Err(_elapsed) => num_dropped += 1,
                Ok(None) => break,
                Ok(Some(result)) => downloaded.push(result.unwrap().0),
            }
        }
        assert!(num_dropped > 0);
        downloaded.sort();
        assert_eq!(downloaded, NAMES);
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_attempt_has_started_when_next_returns_a_downloaded_file() {
        let script = Script::new(vec![
            ("a", vec![after(10, Outcome::Succeeds)]),
            ("b", vec![after(10, Outcome::Succeeds)]),
        ]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        let (file, _) = queue.next().await.unwrap().unwrap();
        assert_eq!(file, "a");
        assert_eq!(script.started(), [("a", ms(0)), ("b", ms(10))]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_keeps_returning_none_once_every_file_is_downloaded() {
        let script = Script::new(vec![("a", vec![after(10, Outcome::Succeeds)])]);
        let mut parallel_downloads = parallel_downloads(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
            Arc::default(),
        );

        assert_eq!(queue.next().await.unwrap().unwrap().0, "a");
        for _ in 0..3 {
            assert!(queue.next().await.is_none());
        }
        assert_eq!(script.started_files(), ["a"]);
    }

    /// Takes every file out of a queue of `script`'s files, as
    /// [`download_all`] does, and captures the log meanwhile. Returns the
    /// result, how long it took, and the lines that `iota-tool` shows the
    /// operator.
    async fn download_all_showing_lines(
        script: &Script,
        parallel_downloads: &mut ParallelDownloads,
        retries: DownloadRetries,
    ) -> (anyhow::Result<Vec<&'static str>>, Duration, Vec<String>) {
        let log_dir = iota_common::tempdir();
        let log_path = log_dir.path().join("log");
        let log_guard = capture_default_tool_logs(&log_path).unwrap();
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            parallel_downloads,
            retries,
            hidden_multi_progress(),
            Arc::default(),
        );
        let start = Instant::now();
        let result = download_all(&mut queue).await;
        let elapsed = start.elapsed();
        drop(queue);
        drop(log_guard);
        let lines = operator_lines(&std::fs::read_to_string(&log_path).unwrap());
        (result, elapsed, lines)
    }

    /// Checks that the run of `script` ends with `expected_error`, and that
    /// the operator sees `expected_lines`.
    async fn assert_run_ends_showing(
        script: Script,
        mut parallel_downloads: ParallelDownloads,
        retries: DownloadRetries,
        expected_error: &str,
        expected_lines: &[&str],
    ) {
        let (result, _, lines) =
            download_all_showing_lines(&script, &mut parallel_downloads, retries).await;
        assert_eq!(format!("{:#}", result.unwrap_err()), expected_error);
        assert_eq!(lines, expected_lines);
    }

    /// The attempt that ends the run is shown like the others, with why the
    /// run ends.
    #[tokio::test(start_paused = true)]
    async fn the_operator_sees_why_a_failed_download_ends_the_run() {
        // A missing file.
        let not_found = format!("{:#}", status_error(http::StatusCode::NOT_FOUND));
        assert_run_ends_showing(
            Script::new(vec![("a", vec![after(10, Outcome::FindsNoFile)])]),
            parallel_downloads(1),
            retries(ms(10_000), ms(1)),
            &format!("failed to download a: {not_found}"),
            &[&format!(
                "Download of a failed and is not retried: {not_found}"
            )],
        )
        .await;
        // A file whose bytes never match the checksum.
        assert_run_ends_showing(
            Script::new(vec![("a", vec![after(10, Outcome::HasWrongChecksum)])]),
            parallel_downloads(1),
            retries(ms(5_000), ms(1)),
            "failed to download a: checksum does not match",
            &[
                "Download of a failed, next attempt in 10s (attempt 2 of 3): checksum does not \
                 match",
                "Download of a failed, next attempt in 10s (attempt 3 of 3): checksum does not \
                 match",
                "Download of a failed, its checksum did not match in 3 attempts: checksum does \
                 not match",
            ],
        )
        .await;
        // A file whose attempts fail at once until its retry time is used up.
        assert_run_ends_showing(
            Script::new(vec![("a", vec![after(0, Outcome::FailsTransiently)])]),
            parallel_downloads(1),
            retries(ms(25), ms(10)),
            "failed to download a: connection reset",
            &[
                "Download of a failed, next attempt in 10ms (retried for 0ms of 25ms): connection \
                 reset",
                "Download of a failed, next attempt in 10ms (retried for 10ms of 25ms): \
                 connection reset",
                "Download of a failed, its retries ran out after 20ms: connection reset",
            ],
        )
        .await;
        // Files that take turns at a limit of one and receive no bytes, as in
        // `the_run_ends_when_no_download_received_bytes_for_the_retry_timeout`.
        assert_run_ends_showing(
            Script::all_names(&[after(100_000, Outcome::FailsTransiently)]),
            parallel_downloads_lowered_to_one(),
            retries(Duration::from_secs(300), ms(1)),
            "failed to download b; no download made progress for 6m 40s: connection reset",
            &[
                "Download of a failed, next attempt in 1ms (retried for 1m 40s of 5m 0s): \
                 connection reset",
                "Download of b failed, next attempt in 1ms (retried for 1m 40s of 5m 0s): \
                 connection reset",
                "Download of a failed, next attempt in 1ms (retried for 3m 20s of 5m 0s): \
                 connection reset",
                "Download of b failed, and no download made progress for 6m 40s: connection reset",
            ],
        )
        .await;
    }

    /// The counter of received bytes can hold bytes when the queue is created,
    /// as the one of the object files holds those of the reference files.
    /// They are not progress: as in
    /// `the_run_ends_when_no_download_received_bytes_for_the_retry_timeout`,
    /// b's second attempt ends the run at 400 s.
    #[tokio::test(start_paused = true)]
    async fn bytes_counted_before_the_queue_was_created_are_not_progress() {
        let script = Script::all_names(&[after(100_000, Outcome::FailsTransiently)]);
        let mut parallel_downloads = parallel_downloads_lowered_to_one();
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut parallel_downloads,
            retries(Duration::from_secs(300), ms(1)),
            hidden_multi_progress(),
            Arc::new(AtomicU64::new(1_000)),
        );
        let start = Instant::now();

        let error = download_all(&mut queue).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(400));
        assert_eq!(
            format!("{error:#}"),
            "failed to download b; no download made progress for 6m 40s: connection reset"
        );
        assert_eq!(script.started_files(), ["a", "b", "a", "b"]);
    }

    const MAX_PARALLEL_DOWNLOADS_IN_AN_OUTAGE: usize = 4;

    /// Downloads every file of `NAMES` with the default retry timeout and
    /// pauses of 10 s, through a network outage on the client side of
    /// `outage`: until then, every attempt fails at once with a transient
    /// error, with no bytes and no HTTP status. After it, every attempt
    /// succeeds after 1 s. Returns what [`download_all_showing_lines`]
    /// returns, and the file and start time of each attempt.
    async fn download_all_through_an_outage(
        outage: Duration,
    ) -> (
        anyhow::Result<Vec<&'static str>>,
        Duration,
        Vec<String>,
        Vec<(&'static str, Duration)>,
    ) {
        let script = Script::all_names(&[after(1_000, Outcome::FailsAtOnceBefore(outage))]);
        let (result, elapsed, lines) = download_all_showing_lines(
            &script,
            &mut parallel_downloads(MAX_PARALLEL_DOWNLOADS_IN_AN_OUTAGE),
            retries(DEFAULT_DOWNLOAD_RETRY_TIMEOUT, Duration::from_secs(10)),
        )
        .await;
        (result, elapsed, lines, script.started())
    }

    /// The files that `started` lists, and for each, its number of attempts.
    fn attempts_by_file(started: &[(&'static str, Duration)]) -> BTreeMap<&'static str, usize> {
        let mut attempts = BTreeMap::new();
        for (name, _) in started {
            *attempts.entry(*name).or_default() += 1;
        }
        attempts
    }

    /// Checks that each attempt of `failed_attempts` gave the operator a line
    /// that says when it is tried again.
    fn assert_each_failed_attempt_shows_a_retry_line(
        failed_attempts: &[(&'static str, Duration)],
        lines: &[String],
    ) {
        for (name, num_failed) in attempts_by_file(failed_attempts) {
            let line_start = format!("Download of {name} failed, next attempt in ");
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with(&line_start))
                    .count(),
                num_failed,
                "{name}: {lines:#?}"
            );
        }
    }

    /// An outage of 10 min, shorter than the retry timeout, does not end the
    /// run: after it, every file is downloaded once. During the outage, no
    /// more files start than the maximum number of parallel downloads, and
    /// the operator sees each failed attempt.
    #[tokio::test(start_paused = true)]
    async fn an_outage_shorter_than_the_retry_timeout_does_not_end_the_run() {
        const OUTAGE: Duration = Duration::from_secs(10 * 60);
        let (result, _, lines, started) = download_all_through_an_outage(OUTAGE).await;

        let mut downloaded = result.unwrap();
        downloaded.sort();
        assert_eq!(downloaded, NAMES);
        let (failed_attempts, later_attempts): (Vec<_>, Vec<_>) =
            started.into_iter().partition(|(_, at)| *at < OUTAGE);
        assert_eq!(
            attempts_by_file(&later_attempts),
            NAMES.into_iter().map(|name| (name, 1)).collect()
        );
        let files_tried_in_the_outage = attempts_by_file(&failed_attempts);
        assert_eq!(
            files_tried_in_the_outage.len(),
            MAX_PARALLEL_DOWNLOADS_IN_AN_OUTAGE,
            "{files_tried_in_the_outage:?}"
        );
        assert_each_failed_attempt_shows_a_retry_line(&failed_attempts, &lines);
    }

    /// A clock for [`ParallelDownloads`] tests, which pass the time of each
    /// failure explicitly.
    struct Clock {
        start: Instant,
        elapsed: Duration,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                elapsed: Duration::ZERO,
            }
        }

        fn now(&self) -> Instant {
            self.start + self.elapsed
        }

        fn advance(&mut self, by: Duration) {
            self.elapsed += by;
        }

        /// Moves past the time in which no further decrease happens.
        fn wait_out_a_decrease(&mut self) {
            self.advance(super::MIN_TIME_BETWEEN_DECREASES);
        }
    }

    /// Records an attempt of `name` that starts and fails at `clock`'s now.
    fn fail(
        parallel_downloads: &mut ParallelDownloads,
        clock: &Clock,
        name: &str,
        failure: DownloadFailure,
    ) {
        let num_decreases = parallel_downloads.num_decreases();
        parallel_downloads.record_failure(&Path::from(name), failure, num_decreases, clock.now());
    }

    /// Records an attempt that starts now and succeeds.
    fn succeed(parallel_downloads: &mut ParallelDownloads) {
        let num_decreases = parallel_downloads.num_decreases();
        parallel_downloads.record_success(num_decreases);
    }

    /// Lets 3 different files fail transiently.
    fn fail_three_files(parallel_downloads: &mut ParallelDownloads, clock: &Clock) {
        for name in ["x", "y", "z"] {
            fail(parallel_downloads, clock, name, DownloadFailure::Transient);
        }
    }

    #[tokio::test]
    async fn a_throttled_download_halves_the_limit() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn the_limit_is_halved_at_most_once_a_minute() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 4);
        clock.advance(Duration::from_secs(59));
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        fail_three_files(&mut parallel_downloads, &clock);
        assert_eq!(parallel_downloads.limit(), 4);
        clock.advance(Duration::from_secs(1));
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 2);
    }

    #[tokio::test]
    async fn transient_failures_of_three_files_halve_the_limit() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Transient,
        );
        fail(
            &mut parallel_downloads,
            &clock,
            "b",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 8);
        fail(
            &mut parallel_downloads,
            &clock,
            "c",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn transient_failures_of_one_file_keep_the_limit() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        for _ in 0..5 {
            fail(
                &mut parallel_downloads,
                &clock,
                "a",
                DownloadFailure::Transient,
            );
        }
        fail(
            &mut parallel_downloads,
            &clock,
            "b",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 8);
        fail(
            &mut parallel_downloads,
            &clock,
            "c",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn failures_far_apart_add_up_without_a_success_between_them() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        for name in ["a", "b", "c"] {
            fail(
                &mut parallel_downloads,
                &clock,
                name,
                DownloadFailure::Transient,
            );
            clock.advance(Duration::from_secs(300));
        }
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn failures_right_after_a_decrease_hold_back_the_increase() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 4);
        for _ in 0..9 {
            succeed(&mut parallel_downloads);
        }
        clock.advance(Duration::from_secs(10));
        fail(
            &mut parallel_downloads,
            &clock,
            "b",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 4);
        succeed(&mut parallel_downloads);
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn failures_right_after_a_decrease_count_toward_the_next_one() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        clock.advance(Duration::from_secs(10));
        fail_three_files(&mut parallel_downloads, &clock);
        assert_eq!(parallel_downloads.limit(), 4);
        clock.wait_out_a_decrease();
        fail(
            &mut parallel_downloads,
            &clock,
            "w",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 2);
    }

    #[tokio::test]
    async fn a_success_resets_the_count_of_failed_files() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Transient,
        );
        fail(
            &mut parallel_downloads,
            &clock,
            "b",
            DownloadFailure::Transient,
        );
        succeed(&mut parallel_downloads);
        fail(
            &mut parallel_downloads,
            &clock,
            "c",
            DownloadFailure::Transient,
        );
        fail(
            &mut parallel_downloads,
            &clock,
            "d",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 8);
        fail(
            &mut parallel_downloads,
            &clock,
            "e",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn downloads_that_all_fail_take_the_limit_down_to_one() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(16);
        let mut limits = Vec::new();
        for round in 0..4 {
            for file in 0..3 {
                let name = format!("{round}_{file}");
                fail(
                    &mut parallel_downloads,
                    &clock,
                    &name,
                    DownloadFailure::Transient,
                );
            }
            limits.push(parallel_downloads.limit());
            clock.wait_out_a_decrease();
        }
        assert_eq!(limits, [8, 4, 2, 1]);
    }

    #[tokio::test]
    async fn with_a_limit_of_two_failures_of_two_files_halve_it() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(2);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 2);
        fail(
            &mut parallel_downloads,
            &clock,
            "b",
            DownloadFailure::Transient,
        );
        assert_eq!(parallel_downloads.limit(), 1);
    }

    #[tokio::test]
    async fn a_failure_at_a_limit_of_one_does_not_hold_back_the_increase() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(2);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 1);
        clock.wait_out_a_decrease();
        for _ in 0..9 {
            succeed(&mut parallel_downloads);
        }
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        succeed(&mut parallel_downloads);
        assert_eq!(parallel_downloads.limit(), 2);
    }

    #[tokio::test]
    async fn failures_of_downloads_that_started_before_a_decrease_do_not_count() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        let started_before = parallel_downloads.num_decreases();
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 4);
        clock.wait_out_a_decrease();
        for name in ["a", "b", "c"] {
            parallel_downloads.record_failure(
                &Path::from(name),
                DownloadFailure::Throttled,
                started_before,
                clock.now(),
            );
        }
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn a_success_of_a_download_that_started_before_a_decrease_does_not_raise_the_limit() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        let started_before = parallel_downloads.num_decreases();
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        for _ in 0..20 {
            parallel_downloads.record_success(started_before);
        }
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn downloads_failing_together_halve_the_limit_once() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        let started: Vec<u64> = (0..8).map(|_| parallel_downloads.num_decreases()).collect();
        for (name, num_decreases) in NAMES.iter().zip(started) {
            parallel_downloads.record_failure(
                &Path::from(*name),
                DownloadFailure::Throttled,
                num_decreases,
                clock.now(),
            );
        }
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[tokio::test]
    async fn a_permanent_failure_keeps_the_limit() {
        let clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(8);
        for name in ["a", "b", "c", "d", "e"] {
            fail(
                &mut parallel_downloads,
                &clock,
                name,
                DownloadFailure::Permanent,
            );
        }
        assert_eq!(parallel_downloads.limit(), 8);
    }

    #[tokio::test]
    async fn ten_successes_raise_the_limit_by_one_up_to_the_maximum() {
        let mut clock = Clock::new();
        let mut parallel_downloads = parallel_downloads(4);
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        clock.wait_out_a_decrease();
        fail(
            &mut parallel_downloads,
            &clock,
            "a",
            DownloadFailure::Throttled,
        );
        assert_eq!(parallel_downloads.limit(), 1);
        for _ in 0..9 {
            succeed(&mut parallel_downloads);
        }
        assert_eq!(parallel_downloads.limit(), 1);
        succeed(&mut parallel_downloads);
        assert_eq!(parallel_downloads.limit(), 2);
        for _ in 0..50 {
            succeed(&mut parallel_downloads);
        }
        assert_eq!(parallel_downloads.limit(), 4);
    }

    #[test]
    fn download_failures_are_classified_by_http_status() {
        for status in [
            http::StatusCode::NOT_FOUND,
            http::StatusCode::FORBIDDEN,
            http::StatusCode::UNAUTHORIZED,
        ] {
            assert_eq!(
                classify_download_failure(&status_error(status)),
                DownloadFailure::Permanent,
                "{status}"
            );
        }
        for status in [
            http::StatusCode::TOO_MANY_REQUESTS,
            http::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                classify_download_failure(&status_error(status)),
                DownloadFailure::Throttled,
                "{status}"
            );
        }
        assert_eq!(
            classify_download_failure(&status_error(http::StatusCode::INTERNAL_SERVER_ERROR)),
            DownloadFailure::Transient
        );
        assert_eq!(
            classify_download_failure(&anyhow::anyhow!("connection reset")),
            DownloadFailure::Transient
        );
    }

    #[test]
    fn durations_are_formatted_in_milliseconds_below_a_second_and_whole_seconds_above() {
        assert_eq!(format_duration(Duration::ZERO), "0ms");
        assert_eq!(format_duration(Duration::from_millis(500)), "500ms");
        assert_eq!(format_duration(Duration::from_millis(4_600)), "4s");
        assert_eq!(format_duration(Duration::from_secs(100)), "1m 40s");
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h 0m 0s");
    }
}
