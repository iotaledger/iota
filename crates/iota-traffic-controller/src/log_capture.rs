// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Reads back the log lines that the node writes, for tests of this crate and
//! of the servers that use it.

use std::{
    future::Future,
    io,
    sync::{Arc, Mutex},
};

use tracing::instrument::WithSubscriber;
use tracing_subscriber::fmt::MakeWriter;

/// Collects what a subscriber writes, for tests to read back.
#[derive(Clone, Default)]
pub struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl CapturedLog {
    pub fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The block log lines written so far.
    pub fn block_lines(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|line| line.contains("client_blocked "))
            .collect()
    }
}

impl io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for CapturedLog {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn plain_subscriber(log: &CapturedLog) -> impl tracing::Subscriber + Send + Sync + 'static {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.clone())
        .finish()
}

/// Runs `f` with a subscriber that writes plain text as the node does without
/// `RUST_LOG_JSON`, and returns what it wrote.
pub fn capture_plain(f: impl FnOnce()) -> CapturedLog {
    let log = CapturedLog::default();
    capture_plain_into(&log, f);
    log
}

/// Runs `f` as [`capture_plain`] does, and adds what it writes to `log`.
pub fn capture_plain_into(log: &CapturedLog, f: impl FnOnce()) {
    tracing::subscriber::with_default(plain_subscriber(log), f);
}

/// Polls `future` with a subscriber as [`capture_plain`] does, and returns
/// its output and what the subscriber wrote. Only the code that the future
/// itself runs is captured, not the tasks it spawns.
pub async fn capture_plain_async<F: Future>(future: F) -> (F::Output, CapturedLog) {
    let log = CapturedLog::default();
    let output = future.with_subscriber(plain_subscriber(&log)).await;
    (output, log)
}
