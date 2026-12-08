// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Downloads snapshot files through one queue, which limits how many download
//! attempts run at once, adapts that number to how the download server
//! responds, and retries failed attempts.

use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};

use backoff::{ExponentialBackoff, backoff::Backoff};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use indicatif::MultiProgress;
use object_store::path::Path;
use tokio::time::Instant;

use crate::progress::println_or_log;

/// After this many failed downloads without a success between them, the
/// number of parallel downloads is halved as if the server had asked for fewer
/// requests.
const TRANSIENT_FAILURES_PER_DECREASE: usize = 3;

/// After this many successful downloads that started after the last change,
/// the number of parallel downloads is raised by one.
const SUCCESSES_PER_INCREASE: usize = 10;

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

/// The number of download attempts that may run at once.
///
/// It starts at the maximum. It is halved, down to one, when the server
/// throttles a download or when several downloads fail in a row, and it grows
/// back by one after a run of successful downloads. After a halving, it is
/// halved again only once a download has succeeded at the lower number.
pub(crate) struct ParallelDownloadTarget {
    current: usize,
    max: usize,
    num_decreases: u64,
    // Whether a download that started after the latest decrease succeeded,
    // or there was no decrease yet.
    succeeded_since_decrease: bool,
    successes_since_change: usize,
    transient_failures: usize,
}

impl ParallelDownloadTarget {
    /// Starts at `max` attempts at once, which it never exceeds.
    pub(crate) fn new(max: NonZeroUsize) -> Self {
        Self {
            current: max.get(),
            max: max.get(),
            num_decreases: 0,
            succeeded_since_decrease: true,
            successes_since_change: 0,
            transient_failures: 0,
        }
    }

    /// The number of attempts that may run at once now.
    pub(crate) fn get(&self) -> usize {
        self.current
    }

    /// The number of attempts the target starts at and never exceeds.
    pub(crate) fn max(&self) -> usize {
        self.max
    }

    /// How often the target went down so far. Pass the value from the start
    /// of an attempt to [`Self::record_success`] or [`Self::record_failure`].
    pub(crate) fn num_decreases(&self) -> u64 {
        self.num_decreases
    }

    /// Records a successful attempt that started when [`Self::num_decreases`]
    /// returned `num_decreases_at_start`. Returns a line to show the operator
    /// when the target is back at the maximum.
    pub(crate) fn record_success(&mut self, num_decreases_at_start: u64) -> Option<String> {
        self.transient_failures = 0;
        // Only a download that started at the current target shows that the
        // target works.
        if num_decreases_at_start != self.num_decreases {
            return None;
        }
        self.succeeded_since_decrease = true;
        self.successes_since_change += 1;
        if self.successes_since_change < SUCCESSES_PER_INCREASE {
            return None;
        }
        self.successes_since_change = 0;
        if self.current == self.max {
            return None;
        }
        self.current += 1;
        (self.current == self.max).then(|| format!("Parallel downloads are back at {}", self.max))
    }

    /// Records an attempt that failed with `failure` and started when
    /// [`Self::num_decreases`] returned `num_decreases_at_start`. Returns a
    /// line to show the operator when the target went down.
    pub(crate) fn record_failure(
        &mut self,
        failure: DownloadFailure,
        num_decreases_at_start: u64,
    ) -> Option<String> {
        // A failure of an attempt that started before the latest decrease
        // happened under the old target, which is already reduced. Until a
        // download succeeds at the lower target, the failures may all come
        // from one file that is retried, which says little about the target.
        if num_decreases_at_start != self.num_decreases || !self.succeeded_since_decrease {
            return None;
        }
        let reason = match failure {
            DownloadFailure::Permanent => return None,
            DownloadFailure::Throttled => "the download server asks for fewer requests",
            DownloadFailure::Transient => {
                self.transient_failures += 1;
                if self.transient_failures < TRANSIENT_FAILURES_PER_DECREASE {
                    return None;
                }
                "downloads keep failing"
            }
        };
        self.num_decreases += 1;
        self.succeeded_since_decrease = false;
        self.transient_failures = 0;
        self.successes_since_change = 0;
        let old_target = self.current;
        let new_target = (old_target / 2).max(1);
        if new_target == old_target {
            return None;
        }
        self.current = new_target;
        Some(format!(
            "Parallel downloads reduced from {old_target} to {new_target}, {reason}"
        ))
    }
}

/// How long the download of one file is retried, and the pauses between its
/// attempts.
#[derive(Clone)]
pub(crate) struct DownloadRetries {
    /// The longest time the attempts of one file and the pauses between them
    /// may take. Time spent waiting for a free place does not count.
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
    /// The download failed, or its bytes are wrong. The file is retried
    /// unless the failure is permanent. `took` is how long the attempt ran.
    Download {
        error: anyhow::Error,
        took: Duration,
    },
    /// Any other failure, e.g. a failed write. It ends the run at once.
    Other(anyhow::Error),
}

/// Formats `duration` in whole seconds, minutes and hours, e.g. `1m 40s`.
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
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
}

/// The end of one attempt.
struct FinishedAttempt<File, Output> {
    started: StartedFile<File>,
    num_decreases_at_start: u64,
    result: Result<Output, FailedAttempt>,
}

/// Downloads files with no more attempts at once than a
/// [`ParallelDownloadTarget`] allows, and retries a failed attempt after a
/// pause, as [`DownloadRetries`] says.
///
/// A file not tried yet starts only while the running attempts and the files
/// waiting for their next attempt are fewer than the maximum of the target. A
/// file whose pause is over starts before a file not tried yet. Each failed
/// attempt, and each change of the target, is shown on the progress display.
pub(crate) struct DownloadQueue<'a, File, Output, StartAttempt> {
    not_tried: VecDeque<(Path, File)>,
    waiting_for_retry: Vec<(Instant, StartedFile<File>)>,
    running: FuturesUnordered<BoxFuture<'a, FinishedAttempt<File, Output>>>,
    start_attempt: StartAttempt,
    target: &'a mut ParallelDownloadTarget,
    retries: DownloadRetries,
    multi_progress: MultiProgress,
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
    pub(crate) fn new(
        files: impl IntoIterator<Item = (Path, File)>,
        start_attempt: StartAttempt,
        target: &'a mut ParallelDownloadTarget,
        retries: DownloadRetries,
        multi_progress: MultiProgress,
    ) -> Self {
        Self {
            not_tried: files.into_iter().collect(),
            waiting_for_retry: Vec::new(),
            running: FuturesUnordered::new(),
            start_attempt,
            target,
            retries,
            multi_progress,
        }
    }

    /// The next downloaded file, in the order the downloads end. When it
    /// returns a file, the attempts that the freed place allows have already
    /// started. Returns `None` once every file is downloaded, and on every
    /// call after that.
    ///
    /// Cancel safe: a dropped call loses no file.
    ///
    /// # Errors
    ///
    /// Returns an error when an attempt fails with [`FailedAttempt::Other`],
    /// when a download fails with a missing file or denied access, or when a
    /// file still fails after its retries used up the timeout. Attempts that
    /// still run go on until the queue is dropped.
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
            let place_is_free = self.running.len() < self.target.get();
            let finished = match earliest_retry.filter(|_| place_is_free) {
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

    /// Starts attempts as long as the target and the maximum allow.
    fn start_attempts(&mut self) {
        let now = Instant::now();
        while self.running.len() < self.target.get() {
            let ready_retry = self
                .waiting_for_retry
                .iter()
                .enumerate()
                .filter(|(_, (not_before, _))| *not_before <= now)
                .min_by_key(|(_, (not_before, _))| *not_before)
                .map(|(index, _)| index);
            let started = if let Some(index) = ready_retry {
                self.waiting_for_retry.remove(index).1
            } else if self.running.len() + self.waiting_for_retry.len() < self.target.max() {
                let Some((path, file)) = self.not_tried.pop_front() else {
                    break;
                };
                StartedFile {
                    path,
                    file,
                    pauses: self.retries.pauses.clone(),
                    time_spent: Duration::ZERO,
                }
            } else {
                break;
            };
            let attempt = (self.start_attempt)(&started.path, &started.file);
            let num_decreases_at_start = self.target.num_decreases();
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
        let (error, took) = match result {
            Ok(output) => {
                if let Some(line) = self.target.record_success(num_decreases_at_start) {
                    self.println(line);
                }
                self.start_attempts();
                return Some(Ok((started.file, output)));
            }
            Err(FailedAttempt::Other(error)) => return Some(Err(error)),
            Err(FailedAttempt::Download { error, took }) => (error, took),
        };
        let failure = classify_download_failure(&error);
        if let Some(line) = self.target.record_failure(failure, num_decreases_at_start) {
            self.println(line);
        }
        let path = started.path.clone();
        if failure == DownloadFailure::Permanent {
            self.println(format!(
                "Download of {path} failed and is not retried: {error:#}"
            ));
            return Some(Err(error.context(format!("Failed to download {path}"))));
        }
        started.time_spent += took;
        let timeout = self.retries.timeout;
        let pause = started
            .pauses
            .next_backoff()
            .filter(|pause| started.time_spent + *pause <= timeout);
        let Some(pause) = pause else {
            self.println(format!(
                "Download of {path} failed, its retries ran out after {}: {error:#}",
                format_duration(started.time_spent),
            ));
            return Some(Err(error.context(format!("Failed to download {path}"))));
        };
        self.println(format!(
            "Download of {path} failed, next attempt in {} (retried for {} of {}): {error:#}",
            format_duration(pause),
            format_duration(started.time_spent),
            format_duration(timeout),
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
        collections::{BTreeSet, HashMap},
        num::NonZeroUsize,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use futures::{FutureExt, future::BoxFuture};
    use indicatif::{MultiProgress, ProgressDrawTarget};
    use object_store::path::Path;
    use tokio::time::Instant;

    use super::{
        DownloadFailure, DownloadQueue, DownloadRetries, FailedAttempt, ParallelDownloadTarget,
        classify_download_failure, constant_pauses, format_duration,
    };

    const NAMES: [&str; 10] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];

    fn target(max: usize) -> ParallelDownloadTarget {
        ParallelDownloadTarget::new(NonZeroUsize::new(max).unwrap())
    }

    /// A target of `max` that a throttled attempt already halved.
    fn halved_target(max: usize) -> ParallelDownloadTarget {
        let mut target = target(max);
        target.record_failure(DownloadFailure::Throttled, 0);
        assert_eq!(target.get(), max / 2);
        target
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
        FailsToWrite,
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
        ) -> impl FnMut(&Path, &&'static str) -> BoxFuture<'a, Result<&'static str, FailedAttempt>>
        {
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
                    log.started.push((name, start.elapsed()));
                    log.num_running += 1;
                    log.max_running = log.max_running.max(log.num_running);
                    let script = &attempts[name];
                    script[num_earlier.min(script.len() - 1)]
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
                        Outcome::FailsToWrite => {
                            Err(FailedAttempt::Other(anyhow::anyhow!("no space left")))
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
    async fn no_more_attempts_than_the_target_run_at_once() {
        let script = Script::all_names(&[after(10, Outcome::Succeeds)]);
        let mut target = target(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(1000), ms(1)),
            hidden_multi_progress(),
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
        let mut target = target(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(100)),
            hidden_multi_progress(),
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
        let mut target = target(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(1000), ms(100)),
            hidden_multi_progress(),
        );

        download_all(&mut queue).await.unwrap_err();
        let started_files: BTreeSet<_> = script.started_files().into_iter().collect();
        assert_eq!(started_files, BTreeSet::from(["a", "b"]));
    }

    /// With one place, b takes it while a pauses. When b ends, a's pause is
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
        let mut target = halved_target(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["b", "a", "c"]);
        assert_eq!(script.started_files(), ["a", "b", "a", "c"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_waiting_for_retry_holds_no_running_place() {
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
        let mut target = halved_target(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1000)),
            hidden_multi_progress(),
        );

        assert_eq!(download_all(&mut queue).await.unwrap(), ["b", "a"]);
        assert_eq!(
            script.started(),
            [("a", ms(0)), ("b", ms(10)), ("a", ms(1010))]
        );
    }

    /// Eight attempts start, and the first one is throttled, which halves the
    /// target to four. The other seven still run, ending one every 100 ms, so
    /// the next attempt starts only once three of them run.
    #[tokio::test(start_paused = true)]
    async fn after_a_decrease_nothing_starts_until_fewer_than_the_target_run() {
        let mut files = vec![(
            "a",
            vec![
                after(10, Outcome::IsThrottled),
                after(10, Outcome::Succeeds),
            ],
        )];
        files.extend(
            (1..8u64).map(|i| (NAMES[i as usize], vec![after(100 * i, Outcome::Succeeds)])),
        );
        files.extend(
            NAMES[8..]
                .iter()
                .map(|&name| (name, vec![after(10, Outcome::Succeeds)])),
        );
        let script = Script::new(files);
        let mut target = target(8);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );

        let mut downloaded = download_all(&mut queue).await.unwrap();
        downloaded.sort();
        assert_eq!(downloaded, NAMES);
        let started = script.started();
        assert!(
            started[..8].iter().all(|&(_, at)| at == ms(0)),
            "{started:?}"
        );
        assert_eq!(started[8], ("a", ms(400)), "{started:?}");
        drop(queue);
        assert_eq!(target.get(), 4);
    }

    /// a's attempts and pauses take 10 + 1 + 10 + 1 + 10 ms, more than the
    /// timeout of 25 ms. Between its first two attempts, a waits 49 ms for b
    /// to free the one place, which does not count.
    #[tokio::test(start_paused = true)]
    async fn the_retry_time_counts_attempts_and_pauses_but_not_the_wait_for_a_place() {
        let script = Script::new(vec![
            ("a", vec![after(10, Outcome::FailsTransiently)]),
            ("b", vec![after(50, Outcome::Succeeds)]),
        ]);
        let mut target = halved_target(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(25), ms(1)),
            hidden_multi_progress(),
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

    #[tokio::test(start_paused = true)]
    async fn a_missing_file_ends_the_run_at_once() {
        let script = Script::new(vec![
            ("a", vec![after(10, Outcome::FindsNoFile)]),
            ("b", vec![after(1000, Outcome::Succeeds)]),
        ]);
        let mut target = target(2);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );
        let start = Instant::now();

        let error = queue.next().await.unwrap().unwrap_err();
        assert_eq!(start.elapsed(), ms(10));
        let message = format!("{error:#}");
        assert!(
            message.contains("Failed to download a") && message.contains("404"),
            "{message}"
        );
        assert_eq!(script.started_files(), ["a", "b"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_other_than_a_download_ends_the_run_at_once() {
        let script = Script::new(vec![("a", vec![after(10, Outcome::FailsToWrite)])]);
        let mut target = target(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );
        let start = Instant::now();

        let error = queue.next().await.unwrap().unwrap_err();
        assert_eq!(start.elapsed(), ms(10));
        assert!(format!("{error:#}").contains("no space left"), "{error:#}");
        assert_eq!(script.started_files(), ["a"]);
    }

    /// Every attempt fails after 10 ms, and the pauses last 100 ms. The first
    /// three failures halve the target to one, but the pauses leave room for
    /// the attempts of the other files, so a waits for no place. Its ten
    /// attempts and nine pauses take 1 s, the timeout, and end the run.
    #[tokio::test(start_paused = true)]
    async fn when_every_attempt_fails_the_run_ends_one_retry_timeout_after_the_first_attempt() {
        const TIMEOUT: Duration = Duration::from_secs(1);
        let script = Script::all_names(&[after(10, Outcome::FailsTransiently)]);
        let mut target = target(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(TIMEOUT, ms(100)),
            hidden_multi_progress(),
        );
        let start = Instant::now();

        download_all(&mut queue).await.unwrap_err();
        assert_eq!(start.elapsed(), TIMEOUT);
        let started_files: BTreeSet<_> = script.started_files().into_iter().collect();
        assert_eq!(started_files, BTreeSet::from(["a", "b", "c"]));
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
        let mut target = target(3);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(2)),
            hidden_multi_progress(),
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
        let mut target = target(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );

        let (file, _) = queue.next().await.unwrap().unwrap();
        assert_eq!(file, "a");
        assert_eq!(script.started(), [("a", ms(0)), ("b", ms(10))]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_keeps_returning_none_once_every_file_is_downloaded() {
        let script = Script::new(vec![("a", vec![after(10, Outcome::Succeeds)])]);
        let mut target = target(1);
        let mut queue = DownloadQueue::new(
            script.files(),
            script.start_attempt(),
            &mut target,
            retries(ms(10_000), ms(1)),
            hidden_multi_progress(),
        );

        assert_eq!(queue.next().await.unwrap().unwrap().0, "a");
        for _ in 0..3 {
            assert!(queue.next().await.is_none());
        }
        assert_eq!(script.started_files(), ["a"]);
    }

    /// Records an attempt that starts now and fails with `failure`.
    fn fail(target: &mut ParallelDownloadTarget, failure: DownloadFailure) {
        let num_decreases = target.num_decreases();
        target.record_failure(failure, num_decreases);
    }

    /// Records an attempt that starts now and succeeds.
    fn succeed(target: &mut ParallelDownloadTarget) {
        let num_decreases = target.num_decreases();
        target.record_success(num_decreases);
    }

    #[test]
    fn a_throttled_download_halves_the_limit() {
        let mut target = target(8);
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 4);
        succeed(&mut target);
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 2);
    }

    #[test]
    fn a_success_of_a_download_that_started_before_the_halving_allows_no_further_halving() {
        let mut target = target(8);
        let started_before = target.num_decreases();
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 4);
        target.record_success(started_before);
        assert_eq!(target.successes_since_change, 0);
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 4);
        succeed(&mut target);
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 2);
    }

    #[test]
    fn one_file_that_stays_throttled_halves_the_limit_once() {
        let mut target = target(8);
        for _ in 0..5 {
            fail(&mut target, DownloadFailure::Throttled);
        }
        assert_eq!(target.get(), 4);
        for _ in 0..5 {
            fail(&mut target, DownloadFailure::Transient);
        }
        assert_eq!(target.get(), 4);
    }

    #[test]
    fn downloads_failing_together_halve_the_limit_once() {
        let mut target = target(8);
        let started: Vec<u64> = (0..4).map(|_| target.num_decreases()).collect();
        for num_decreases in started {
            target.record_failure(DownloadFailure::Throttled, num_decreases);
        }
        assert_eq!(target.get(), 4);
    }

    #[test]
    fn three_transient_failures_without_a_success_halve_the_limit() {
        let mut target = target(8);
        fail(&mut target, DownloadFailure::Transient);
        fail(&mut target, DownloadFailure::Transient);
        succeed(&mut target);
        fail(&mut target, DownloadFailure::Transient);
        fail(&mut target, DownloadFailure::Transient);
        assert_eq!(target.get(), 8, "a success resets the failure count");
        fail(&mut target, DownloadFailure::Transient);
        assert_eq!(target.get(), 4);
    }

    #[test]
    fn a_permanent_failure_keeps_the_limit() {
        let mut target = target(8);
        for _ in 0..5 {
            fail(&mut target, DownloadFailure::Permanent);
        }
        assert_eq!(target.get(), 8);
    }

    #[test]
    fn the_limit_never_drops_below_one() {
        let mut target = target(3);
        for _ in 0..5 {
            fail(&mut target, DownloadFailure::Throttled);
            succeed(&mut target);
        }
        assert_eq!(target.get(), 1);
    }

    #[test]
    fn ten_successes_raise_the_limit_by_one_up_to_the_maximum() {
        let mut target = target(4);
        fail(&mut target, DownloadFailure::Throttled);
        succeed(&mut target);
        fail(&mut target, DownloadFailure::Throttled);
        assert_eq!(target.get(), 1);
        for _ in 0..9 {
            succeed(&mut target);
        }
        assert_eq!(target.get(), 1);
        succeed(&mut target);
        assert_eq!(target.get(), 2);
        for _ in 0..50 {
            succeed(&mut target);
        }
        assert_eq!(target.get(), 4);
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
    fn durations_are_formatted_in_whole_seconds_minutes_and_hours() {
        assert_eq!(format_duration(Duration::from_millis(4_600)), "4s");
        assert_eq!(format_duration(Duration::from_secs(100)), "1m 40s");
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h 0m 0s");
    }
}
