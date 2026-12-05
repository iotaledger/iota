// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Limits how many snapshot downloads run at once, and adapts that limit to
//! how the download server responds.

use std::{num::NonZeroUsize, sync::Mutex};

use indicatif::MultiProgress;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::progress::println_or_log;

/// After this many failed downloads without a success between them, the limit
/// is halved as if the server had asked for fewer requests.
const TRANSIENT_FAILURES_PER_DECREASE: usize = 3;

/// After this many successful downloads that started after the last change,
/// the limit is raised by one.
const SUCCESSES_PER_INCREASE: usize = 10;

/// What a failed download attempt says about the next attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadFailure {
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

/// Limits the number of download attempts that run at once.
///
/// The limit starts at the maximum. It is halved, down to one, when the server
/// throttles a download or when several downloads fail in a row, and it grows
/// back by one after a run of successful downloads. After a halving, it is
/// halved again only once a download has succeeded at the lower limit. Each
/// halving and the return to the maximum are reported on the progress display.
pub struct DownloadLimiter {
    semaphore: Semaphore,
    state: Mutex<LimiterState>,
    max: usize,
    multi_progress: MultiProgress,
}

struct LimiterState {
    limit: usize,
    // Slots taken away by a decrease while they were held. Released permits
    // are forgotten until this is back at zero.
    permits_to_forget: usize,
    num_decreases: u64,
    // Whether a download that started after the latest decrease succeeded,
    // or there was no decrease yet.
    succeeded_since_decrease: bool,
    successes_since_change: usize,
    transient_failures: usize,
}

impl DownloadLimiter {
    /// Makes a limiter for at most `max` downloads at once, which reports
    /// changes of the limit on `multi_progress`.
    pub fn new(max: NonZeroUsize, multi_progress: MultiProgress) -> Self {
        Self {
            semaphore: Semaphore::new(max.get()),
            state: Mutex::new(LimiterState {
                limit: max.get(),
                permits_to_forget: 0,
                num_decreases: 0,
                succeeded_since_decrease: true,
                successes_since_change: 0,
                transient_failures: 0,
            }),
            max: max.get(),
            multi_progress,
        }
    }

    /// Waits until another download may start. Hold the permit for one
    /// download attempt, then report its outcome through it.
    ///
    /// # Panics
    ///
    /// Panics if the semaphore of the limiter was closed, which the limiter
    /// never does.
    pub async fn acquire(&self) -> DownloadPermit<'_> {
        let permit = self
            .semaphore
            .acquire()
            .await
            .expect("the semaphore is never closed");
        let num_decreases = self.lock_state().num_decreases;
        DownloadPermit {
            limiter: self,
            permit: Some(permit),
            num_decreases,
        }
    }

    /// The number of downloads that may run at once now.
    #[cfg(test)]
    pub(crate) fn limit(&self) -> usize {
        self.lock_state().limit
    }

    /// Reports `msg` on the progress display, or logs it when the display is
    /// hidden.
    pub(crate) fn println_or_log(&self, msg: impl AsRef<str>) {
        // Failing to print a status message must not fail a download.
        println_or_log(&self.multi_progress, msg).ok();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LimiterState> {
        // The state stays consistent at every point a panic could occur, so
        // a poisoned lock is still usable.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_success(&self, num_decreases_at_acquire: u64) {
        let mut state = self.lock_state();
        state.transient_failures = 0;
        // Only a download that started at the current limit shows that the
        // limit works.
        if num_decreases_at_acquire != state.num_decreases {
            return;
        }
        state.succeeded_since_decrease = true;
        state.successes_since_change += 1;
        if state.successes_since_change < SUCCESSES_PER_INCREASE {
            return;
        }
        state.successes_since_change = 0;
        if state.limit == self.max {
            return;
        }
        state.limit += 1;
        if state.permits_to_forget > 0 {
            state.permits_to_forget -= 1;
        } else {
            self.semaphore.add_permits(1);
        }
        if state.limit == self.max {
            self.println_or_log(format!("Parallel downloads are back at {}", self.max));
        }
    }

    fn record_failure(&self, failure: DownloadFailure, num_decreases_at_acquire: u64) {
        let mut state = self.lock_state();
        // A failure of an attempt that started before the latest decrease
        // happened under the old limit, which is already reduced. Until a
        // download succeeds at the lower limit, the failures may all come from
        // one file that is retried, which says little about the limit.
        if num_decreases_at_acquire != state.num_decreases || !state.succeeded_since_decrease {
            return;
        }
        let reason = match failure {
            DownloadFailure::Permanent => return,
            DownloadFailure::Throttled => "the download server asks for fewer requests",
            DownloadFailure::Transient => {
                state.transient_failures += 1;
                if state.transient_failures < TRANSIENT_FAILURES_PER_DECREASE {
                    return;
                }
                "downloads keep failing"
            }
        };
        state.num_decreases += 1;
        state.succeeded_since_decrease = false;
        state.transient_failures = 0;
        state.successes_since_change = 0;
        let old_limit = state.limit;
        let new_limit = (old_limit / 2).max(1);
        if new_limit == old_limit {
            return;
        }
        let num_removed = old_limit - new_limit;
        let num_forgotten = self.semaphore.forget_permits(num_removed);
        state.permits_to_forget += num_removed - num_forgotten;
        state.limit = new_limit;
        self.println_or_log(format!(
            "Parallel downloads reduced from {old_limit} to {new_limit}, {reason}"
        ));
    }

    fn release(&self, permit: SemaphorePermit<'_>) {
        let mut state = self.lock_state();
        if state.permits_to_forget > 0 {
            state.permits_to_forget -= 1;
            permit.forget();
        }
    }
}

/// Allows one download attempt. Dropping it without reporting an outcome only
/// frees the slot.
pub struct DownloadPermit<'a> {
    limiter: &'a DownloadLimiter,
    permit: Option<SemaphorePermit<'a>>,
    num_decreases: u64,
}

impl DownloadPermit<'_> {
    /// Reports that the download attempt succeeded.
    pub fn succeeded(self) {
        self.limiter.record_success(self.num_decreases);
    }

    /// Reports that the download attempt failed with `failure`.
    pub fn failed(self, failure: DownloadFailure) {
        self.limiter.record_failure(failure, self.num_decreases);
    }
}

impl Drop for DownloadPermit<'_> {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.limiter.release(permit);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use indicatif::{MultiProgress, ProgressDrawTarget};

    use super::{DownloadFailure, DownloadLimiter, classify_download_failure};

    fn limiter(max: usize) -> DownloadLimiter {
        DownloadLimiter::new(
            NonZeroUsize::new(max).unwrap(),
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden()),
        )
    }

    fn status_error(status: http::StatusCode) -> anyhow::Error {
        let response =
            reqwest::Response::from(http::Response::builder().status(status).body("").unwrap());
        anyhow::Error::new(response.error_for_status().unwrap_err()).context("failed to get file")
    }

    #[tokio::test]
    async fn a_throttled_download_halves_the_limit() {
        let limiter = limiter(8);
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 4);
        limiter.acquire().await.succeeded();
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 2);
    }

    #[tokio::test]
    async fn a_success_of_a_download_that_started_before_the_halving_allows_no_further_halving() {
        let limiter = limiter(8);
        let started_before = limiter.acquire().await;
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 4);
        started_before.succeeded();
        assert_eq!(limiter.lock_state().successes_since_change, 0);
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 4);
        limiter.acquire().await.succeeded();
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 2);
    }

    #[tokio::test]
    async fn one_file_that_stays_throttled_halves_the_limit_once() {
        let limiter = limiter(8);
        for _ in 0..5 {
            limiter.acquire().await.failed(DownloadFailure::Throttled);
        }
        assert_eq!(limiter.limit(), 4);
        for _ in 0..5 {
            limiter.acquire().await.failed(DownloadFailure::Transient);
        }
        assert_eq!(limiter.limit(), 4);
    }

    #[tokio::test]
    async fn downloads_failing_together_halve_the_limit_once() {
        let limiter = limiter(8);
        let mut permits = Vec::new();
        for _ in 0..4 {
            permits.push(limiter.acquire().await);
        }
        for permit in permits {
            permit.failed(DownloadFailure::Throttled);
        }
        assert_eq!(limiter.limit(), 4);
    }

    #[tokio::test]
    async fn three_transient_failures_without_a_success_halve_the_limit() {
        let limiter = limiter(8);
        limiter.acquire().await.failed(DownloadFailure::Transient);
        limiter.acquire().await.failed(DownloadFailure::Transient);
        limiter.acquire().await.succeeded();
        limiter.acquire().await.failed(DownloadFailure::Transient);
        limiter.acquire().await.failed(DownloadFailure::Transient);
        assert_eq!(limiter.limit(), 8, "a success resets the failure count");
        limiter.acquire().await.failed(DownloadFailure::Transient);
        assert_eq!(limiter.limit(), 4);
    }

    #[tokio::test]
    async fn a_permanent_failure_keeps_the_limit() {
        let limiter = limiter(8);
        for _ in 0..5 {
            limiter.acquire().await.failed(DownloadFailure::Permanent);
        }
        assert_eq!(limiter.limit(), 8);
    }

    #[tokio::test]
    async fn the_limit_never_drops_below_one() {
        let limiter = limiter(3);
        for _ in 0..5 {
            limiter.acquire().await.failed(DownloadFailure::Throttled);
            limiter.acquire().await.succeeded();
        }
        assert_eq!(limiter.limit(), 1);
        assert_eq!(limiter.semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn ten_successes_raise_the_limit_by_one_up_to_the_maximum() {
        let limiter = limiter(4);
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        limiter.acquire().await.succeeded();
        limiter.acquire().await.failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 1);
        for _ in 0..9 {
            limiter.acquire().await.succeeded();
        }
        assert_eq!(limiter.limit(), 1);
        limiter.acquire().await.succeeded();
        assert_eq!(limiter.limit(), 2);
        for _ in 0..50 {
            limiter.acquire().await.succeeded();
        }
        assert_eq!(limiter.limit(), 4);
        assert_eq!(limiter.semaphore.available_permits(), 4);
    }

    #[tokio::test]
    async fn no_more_downloads_than_the_limit_hold_a_permit() {
        let limiter = limiter(8);
        let mut permits = Vec::new();
        for _ in 0..8 {
            permits.push(limiter.acquire().await);
        }
        permits.pop().unwrap().failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 4);
        // The failed attempt's slot is gone, and of the 7 permits still held,
        // the first 3 released are gone as well.
        assert_eq!(limiter.semaphore.available_permits(), 0);
        for _ in 0..3 {
            drop(permits.pop());
            assert_eq!(limiter.semaphore.available_permits(), 0);
        }
        drop(permits.pop());
        assert_eq!(limiter.semaphore.available_permits(), 1);
        drop(permits);
        assert_eq!(limiter.semaphore.available_permits(), 4);
    }

    #[tokio::test]
    async fn a_raised_limit_first_keeps_a_slot_that_was_to_be_forgotten() {
        let limiter = limiter(4);
        let held = limiter.acquire().await;
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(limiter.acquire().await);
        }
        others.pop().unwrap().failed(DownloadFailure::Throttled);
        assert_eq!(limiter.limit(), 2);
        // Ten successes while three permits are still held.
        for _ in 0..10 {
            limiter.record_success(1);
        }
        assert_eq!(limiter.limit(), 3);
        drop(others);
        drop(held);
        assert_eq!(limiter.semaphore.available_permits(), 3);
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
}
