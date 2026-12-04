// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The snapshots of the RPC index store that paginated queries read their
//! pages from, so that the pages of one query do not change while the node
//! keeps indexing checkpoints.
//!
//! The first page of a query reads from a snapshot of the latest indexed
//! checkpoint, which every query starting at that checkpoint shares, so
//! clients cannot make the node take more than one snapshot per indexed
//! checkpoint. No snapshot is dropped while a page reads it. A snapshot no
//! next page follows is dropped once no page reads it. Otherwise it is dropped
//! the idle timeout after the last page that was followed by another one was
//! built from it, and is not handed to new pages once its maximum lifetime
//! has passed, however often it is used. Between pages only the snapshot is
//! kept, never an iterator, so no SST file is held.
//!
//! While a snapshot is held, the historic object buckets that hold the
//! versions its rows name are not dropped, so a page does not lose objects
//! that the owner held when the snapshot was taken.

use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    time::Duration,
};

use arc_swap::ArcSwapOption;
use iota_config::node::PageSnapshotConfig;
use iota_types::{messages_checkpoint::CheckpointSequenceNumber, storage::PageSnapshotRef};
use parking_lot::Mutex;
use prometheus_filtered::{
    Histogram, IntCounterVec, IntGauge, MetricLevel, Registry, register_histogram_with_registry,
    register_int_counter_vec_with_registry, register_int_gauge_with_registry,
};
use tokio::time::Instant;
use typed_store::{
    SharedDbSnapshot, TypedStoreError, database::Database, rocks::DBMap, traits::Map,
};

use crate::authority::object_retention::{ObjectRetention, ObjectRetentionGuard};

/// How often snapshots that are no longer kept are dropped.
const SWEEP_PERIOD: Duration = Duration::from_secs(1);

/// The snapshot one page of a paginated query reads from.
pub(crate) struct PageSnapshot {
    /// `None` when the page reads the current state.
    pub(crate) snapshot: Option<Arc<SharedDbSnapshot>>,
    /// What the token of the next page names, `None` when the snapshot is
    /// not kept for it.
    pub(crate) reference: Option<PageSnapshotRef>,
    /// Keeps the object versions the snapshot's rows name readable.
    object_retention: Option<Arc<ObjectRetentionGuard>>,
}

impl PageSnapshot {
    /// `rows`, read from this snapshot, which keep the object versions they
    /// name readable until they are dropped.
    pub(crate) fn holding_objects<I: Iterator>(&self, rows: I) -> impl Iterator<Item = I::Item> {
        RowsHoldingObjects {
            rows,
            _object_retention: self.object_retention.clone(),
        }
    }
}

struct RowsHoldingObjects<I> {
    rows: I,
    _object_retention: Option<Arc<ObjectRetentionGuard>>,
}

impl<I: Iterator> Iterator for RowsHoldingObjects<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next()
    }
}

pub(crate) struct PageSnapshots {
    db: Arc<Database>,
    /// Random per open, so that a token from another node or an earlier run
    /// never names one of this store's snapshots.
    node: u64,
    idle_timeout: Duration,
    max_lifetime: Duration,
    max_snapshots: usize,
    /// Unset until the authority state is created, and in tests without one.
    object_retention: ArcSwapOption<ObjectRetention>,
    kept: Mutex<BTreeMap<CheckpointSequenceNumber, KeptSnapshot>>,
    metrics: PageSnapshotMetrics,
}

struct KeptSnapshot {
    snapshot: Arc<SharedDbSnapshot>,
    object_retention: Option<Arc<ObjectRetentionGuard>>,
    taken: Instant,
    /// When the last page followed by another one was built from it, `None`
    /// until one was.
    extended: Option<Instant>,
}

impl PageSnapshots {
    /// Drops expired snapshots in the background while the returned value is
    /// alive, if there is a Tokio runtime to do it on.
    ///
    /// # Panics
    ///
    /// If `registry` already holds the page snapshot metrics.
    pub(crate) fn new(
        db: Arc<Database>,
        config: &PageSnapshotConfig,
        registry: &Registry,
    ) -> Arc<Self> {
        let snapshots = Arc::new(Self {
            db,
            node: rand::random(),
            idle_timeout: config.idle_timeout(),
            max_lifetime: config.max_lifetime(),
            // A snapshot that expires as soon as it is taken would cost a
            // snapshot for every page without serving a next one.
            max_snapshots: if config.idle_timeout().is_zero() || config.max_lifetime().is_zero() {
                0
            } else {
                config.max_snapshots
            },
            object_retention: ArcSwapOption::empty(),
            kept: Mutex::new(BTreeMap::new()),
            metrics: PageSnapshotMetrics::new(registry),
        });
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&snapshots);
            runtime.spawn(Self::sweep_periodically(weak));
        }
        snapshots
    }

    /// Keeps the object versions that the rows of each snapshot taken from
    /// now on name readable while the snapshot is held, replacing the
    /// retention of an earlier call for the snapshots taken after this one.
    pub(crate) fn set_object_retention(&self, object_retention: Arc<ObjectRetention>) {
        self.object_retention.store(Some(object_retention));
    }

    async fn sweep_periodically(snapshots: Weak<Self>) {
        let mut interval = tokio::time::interval(SWEEP_PERIOD);
        loop {
            interval.tick().await;
            let Some(snapshots) = snapshots.upgrade() else {
                break;
            };
            snapshots.drop_expired(Instant::now());
        }
    }

    /// The snapshot `requested` names if it is still kept, otherwise a
    /// snapshot of the latest checkpoint indexed in `watermark`'s database.
    /// Reads the current state when no snapshot may be kept.
    pub(crate) fn acquire(
        &self,
        requested: Option<PageSnapshotRef>,
        watermark: &DBMap<(), CheckpointSequenceNumber>,
    ) -> Result<PageSnapshot, TypedStoreError> {
        if self.max_snapshots == 0 {
            return Ok(PageSnapshot {
                snapshot: None,
                reference: None,
                object_retention: None,
            });
        }
        let now = Instant::now();
        // Why the snapshot the token names is not read, if a token names one;
        // the page is counted under this instead of what it reads.
        let mut missed = None;
        if let Some(requested) = requested {
            if requested.node != self.node {
                missed = Some("other_node");
            } else if let Some(page) = self.kept_page(requested.checkpoint, now) {
                self.record_request(None, "reused");
                return Ok(page);
            } else {
                missed = Some("expired");
            }
        }

        if let Some(checkpoint) = watermark.get(&())? {
            if let Some(page) = self.kept_page(checkpoint, now) {
                self.record_request(missed, "shared");
                return Ok(page);
            }
        }
        // Full until the sweep drops expired snapshots, so a page does not
        // take a snapshot only to throw it away.
        if self.kept.lock().len() >= self.max_snapshots {
            self.record_request(missed, "full");
            return Ok(PageSnapshot {
                snapshot: None,
                reference: None,
                object_retention: None,
            });
        }

        // Taken before the snapshot, so that no bucket holding a version the
        // snapshot's rows name is dropped in between.
        let object_retention = self
            .object_retention
            .load()
            .as_ref()
            .map(|object_retention| Arc::new(object_retention.retain()));
        let snapshot = Arc::new(self.db.shared_snapshot());
        // Every checkpoint's index rows are written in one batch together
        // with the watermark, so the snapshot holds exactly the checkpoints
        // up to the watermark it reads.
        let Some(checkpoint) = watermark.get_at_shared_snapshot(&snapshot, &())? else {
            self.record_request(missed, "taken");
            return Ok(PageSnapshot {
                snapshot: Some(snapshot),
                reference: None,
                object_retention,
            });
        };

        let mut kept = self.kept.lock();
        // Another query may have taken one since the watermark was read.
        if let Some(existing) = kept.get(&checkpoint) {
            if now < self.expires_at(existing) {
                self.record_request(missed, "shared");
                return Ok(self.page_of(checkpoint, existing));
            }
        }
        if !kept.contains_key(&checkpoint) && kept.len() >= self.max_snapshots {
            self.record_request(missed, "full");
            return Ok(PageSnapshot {
                snapshot: Some(snapshot),
                reference: None,
                object_retention,
            });
        }
        self.record_request(missed, "taken");
        let new = KeptSnapshot {
            snapshot,
            object_retention,
            taken: now,
            extended: None,
        };
        let page = self.page_of(checkpoint, &new);
        if let Some(replaced) = kept.insert(checkpoint, new) {
            self.record_dropped(&replaced);
        }
        self.metrics.kept.set(kept.len() as i64);
        Ok(page)
    }

    /// Keeps `reference`'s snapshot for another idle timeout, up to its
    /// maximum lifetime. Call it while the page built from the snapshot still
    /// holds it, so that it has not been dropped however long the page took.
    pub(crate) fn extend(&self, reference: PageSnapshotRef) {
        if reference.node != self.node {
            return;
        }
        let now = Instant::now();
        let mut kept = self.kept.lock();
        if let Some(kept) = kept.get_mut(&reference.checkpoint) {
            if now < kept.taken + self.max_lifetime {
                kept.extended = Some(now);
            }
        }
    }

    fn kept_page(
        &self,
        checkpoint: CheckpointSequenceNumber,
        now: Instant,
    ) -> Option<PageSnapshot> {
        let kept = self.kept.lock();
        let kept = kept.get(&checkpoint)?;
        (now < self.expires_at(kept)).then(|| self.page_of(checkpoint, kept))
    }

    fn page_of(&self, checkpoint: CheckpointSequenceNumber, kept: &KeptSnapshot) -> PageSnapshot {
        PageSnapshot {
            snapshot: Some(kept.snapshot.clone()),
            reference: Some(PageSnapshotRef {
                node: self.node,
                checkpoint,
            }),
            object_retention: kept.object_retention.clone(),
        }
    }

    fn expires_at(&self, kept: &KeptSnapshot) -> Instant {
        (kept.extended.unwrap_or(kept.taken) + self.idle_timeout)
            .min(kept.taken + self.max_lifetime)
    }

    /// Whether no page reads `kept` any more, and it has expired or no next
    /// page followed a page built from it.
    fn is_done(&self, kept: &KeptSnapshot, now: Instant) -> bool {
        Arc::strong_count(&kept.snapshot) == 1
            && (now >= self.expires_at(kept) || kept.extended.is_none())
    }

    fn drop_expired(&self, now: Instant) {
        let mut kept = self.kept.lock();
        kept.retain(|_, snapshot| {
            let done = self.is_done(snapshot, now);
            if done {
                self.record_dropped(snapshot);
            }
            !done
        });
        self.metrics.kept.set(kept.len() as i64);
    }

    fn record_request(&self, missed: Option<&'static str>, read: &'static str) {
        self.metrics
            .requests
            .with_label_values(&[missed.unwrap_or(read)])
            .inc();
    }

    fn record_dropped(&self, kept: &KeptSnapshot) {
        if let Some(extended) = kept.extended {
            self.metrics
                .used_for
                .observe((extended - kept.taken).as_secs_f64());
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_checkpoints(&self) -> Vec<CheckpointSequenceNumber> {
        self.kept.lock().keys().copied().collect()
    }
}

struct PageSnapshotMetrics {
    kept: IntGauge,
    requests: IntCounterVec,
    used_for: Histogram,
}

impl PageSnapshotMetrics {
    fn new(registry: &Registry) -> Self {
        Self {
            kept: register_int_gauge_with_registry!(
                "rpc_index_page_snapshots",
                "Snapshots of the RPC index store kept for paginated queries",
                registry;
                MetricLevel::Info,
            )
            .expect("page snapshot metrics are registered once per registry"),
            requests: register_int_counter_vec_with_registry!(
                "rpc_index_page_snapshot_requests",
                "Pages of paginated queries by the snapshot they read from, each counted once: \
                 `reused` the one their token names, `shared` one another query took at the \
                 same checkpoint, `taken` a new one, `full` the current state because the node \
                 keeps as many snapshots as it may. A page whose token names a snapshot it \
                 cannot read is counted instead as `expired` when that snapshot is gone, or \
                 `other_node` when it is one of another node or an earlier run of this one",
                &["result"],
                registry;
                MetricLevel::Info,
            )
            .expect("page snapshot metrics are registered once per registry"),
            used_for: register_histogram_with_registry!(
                "rpc_index_page_snapshot_used_seconds",
                "How long after it was taken a dropped page snapshot was last read by a page followed by another one",
                vec![0.0, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 180.0, 240.0, 300.0, 600.0],
                registry;
                MetricLevel::Info,
            )
            .expect("page snapshot metrics are registered once per registry"),
        }
    }
}

#[cfg(test)]
#[path = "../unit_tests/page_snapshots_tests.rs"]
mod tests;
