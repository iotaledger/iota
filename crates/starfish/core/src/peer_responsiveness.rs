// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Per-peer responsiveness tracking and ranking for synchronizer peer
//! selection.
//!
//! The transactions synchronizer, the commit syncer and the header
//! synchronizer pick peers to fetch from. On a node with slow or asymmetric
//! inbound links a uniform choice regularly draws slow-but-not-failing peers,
//! adding avoidable latency to payload, commit and header retrieval. Each fetch
//! source in
//! [`DataSource::RESPONSIVENESS_SOURCES`] is tracked separately, so a peer's
//! record on one kind of fetch does not decide its rank on another. Until a
//! source has a sample of its own for a peer, it places that peer by what the
//! nearest source in [`DataSource::responsiveness_fallbacks`] that has measured
//! it saw.
//!
//! [`PeerResponsiveness`] tracks a per-peer smoothed "effective latency" fed by
//! those existing latency/outcome signals, and exposes
//! [`PeerResponsiveness::prioritize`] which reorders the candidate set to
//! prefer responsive peers. It is a preference, never a change of membership:
//! the output is always a permutation of the input, and every fetched response
//! is still fully verified, so a peer that merely appears fast is never trusted
//! to deliver. A peer that fails or stalls is demoted by a timeout-scale
//! penalty and moved behind every healthy candidate rather than excluded, so
//! liveness is preserved and it recovers with its next success.
//!
//! Selection sorts healthy candidates by effective latency, permutes the
//! window of the best peers by draws with probability proportional to the
//! inverse latency — the selection shape of the checkpoint state-sync's peer
//! balancer, with a weighted draw inside the window — and keeps the remaining
//! healthy candidates in latency order. Peers whose most recent fetch failed
//! always come last, outside the randomization. So fast peers lead in
//! proportion to how fast they are, the window keeps a large slow tail from
//! diluting the weights, and a just-failed peer cannot displace a healthy
//! one. An exploration fraction of selections ignores
//! ranking (including the failure state) and shuffles uniformly, so every peer
//! keeps being sampled and a failed peer re-enters the ranked draw as soon as
//! a fetch succeeds again.
//!
//! Block-bundle streaming also tracks primary block-stream latency per peer,
//! which shard peer selection requires of every peer it asks and uses to order
//! the peers it has not measured yet, and header delivery latency per
//! (peer, author) pair, used for header peer selection. The shard reconstructor
//! reports shard delivery per (peer, author) pair, used for shard peer
//! selection.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use rand::{RngExt, seq::SliceRandom as _};
use starfish_config::{AuthorityIndex, Committee};

use crate::{Round, block_header::BlockTimestampMs, dag_state::DataSource, metrics::Metrics};

impl DataSource {
    /// Fetch sources ranked by peer responsiveness. Sources not listed here are
    /// not ranked, and every [`PeerResponsiveness`] call for them is a no-op.
    pub(crate) const RESPONSIVENESS_SOURCES: [DataSource; 4] = [
        DataSource::TransactionSynchronizer,
        DataSource::CommitSyncer,
        DataSource::FastCommitSyncer,
        DataSource::HeaderSynchronizerRequested,
    ];

    /// Sources whose measurements order the peers this source has no sample
    /// for yet, tried in this order until one of them has measured the peer.
    ///
    /// A commit syncer reads the other flavor first (same fetches, same
    /// scale), then the header synchronizer (same endpoint, and seeded for
    /// every peer by the startup probe), then the transactions synchronizer
    /// (always populated, but its fetches are the lightest). The transactions
    /// and header synchronizers read each other, the closest scale either has.
    fn responsiveness_fallbacks(self) -> &'static [DataSource] {
        match self {
            DataSource::CommitSyncer => &[
                DataSource::FastCommitSyncer,
                DataSource::HeaderSynchronizerRequested,
                DataSource::TransactionSynchronizer,
            ],
            DataSource::FastCommitSyncer => &[
                DataSource::CommitSyncer,
                DataSource::HeaderSynchronizerRequested,
                DataSource::TransactionSynchronizer,
            ],
            DataSource::TransactionSynchronizer => &[DataSource::HeaderSynchronizerRequested],
            DataSource::HeaderSynchronizerRequested => &[DataSource::TransactionSynchronizer],
            _ => &[],
        }
    }

    /// Latency assumed for a peer that neither this source nor any of its
    /// fallbacks has measured, on the scale of this source's own fetches so
    /// that an untried peer is not placed ahead of the peers it has measured.
    fn neutral_latency_ms(self) -> f64 {
        match self {
            DataSource::CommitSyncer => COMMIT_SYNC_NEUTRAL_LATENCY_MS,
            DataSource::FastCommitSyncer => FAST_COMMIT_SYNC_NEUTRAL_LATENCY_MS,
            DataSource::HeaderSynchronizerRequested => HEADER_SYNC_NEUTRAL_LATENCY_MS,
            _ => TRANSACTIONS_SYNC_NEUTRAL_LATENCY_MS,
        }
    }
}

/// Probability that a `prioritize` call ignores ranking and returns a uniform
/// shuffle, applied uniformly to every fetch kind. Guarantees every eligible
/// peer keeps a floor probability of being tried early regardless of its rank,
/// which bounds monopolization, prevents starvation of the latency tail, and
/// keeps every peer's measurement fresh.
const EXPLORE_PROBABILITY: f64 = 0.05;

/// The weighted draw permutes only this many of the best-ranked healthy peers;
/// peers beyond the window follow in plain latency order. Bounding the draw to
/// a small window keeps the inverse-latency weights meaningful (a large slow
/// tail cannot dilute them); the sorted-then-sample-from-a-window shape
/// follows the checkpoint state-sync's `PEER_BALANCER_SELECTION_WINDOW`
/// selection, which is proven in production.
const SELECTION_WINDOW: usize = 5;

/// Floor applied to every latency sample (ms). Keeps effective latency strictly
/// positive so a selection weight can never divide-by-zero or let a near-zero
/// sample produce an unbounded weight.
const MIN_LATENCY_MS: f64 = 1.0;

/// Effective latency (ms) assigned to a peer nothing is known about yet: no
/// sample for the source being ranked, and none for any of its fallbacks
/// either. Each source has its own, on the scale its fetches measure, so that
/// an untried peer is placed among the peers that source has measured rather
/// than ahead of or behind all of them.
///
/// This one is the transactions synchronizer's, whose fetches are small and
/// frequent.
const TRANSACTIONS_SYNC_NEUTRAL_LATENCY_MS: f64 = 250.0;

/// Neutral prior for regular commit sync, which fetches the commits, their
/// headers and their transactions in requests of their own. Taken from what
/// these fetches measure on testnet and mainnet.
const COMMIT_SYNC_NEUTRAL_LATENCY_MS: f64 = 4_000.0;

/// Neutral prior for fast commit sync, which serves a range in one request
/// and so measures quicker than regular sync on the same networks.
const FAST_COMMIT_SYNC_NEUTRAL_LATENCY_MS: f64 = 2_000.0;

/// Neutral prior for the header synchronizer, rarely reached: the startup
/// probe seeds this track for every reachable peer before the first header
/// goes missing.
const HEADER_SYNC_NEUTRAL_LATENCY_MS: f64 = 500.0;

/// EWMA weight for a successful sample. Small, so the score is "slow to
/// trust".
const ALPHA_SUCCESS: f64 = 0.3;

/// Time after a payload is complete during which its shards are still timed.
/// After a reconstruction, a peer asked for them early enough, as
/// [`SHARD_REQUEST_MARGIN_ROUNDS`] sets, that sends none by then is penalized
/// as delivering its shard at the end of this time, unless one of its block
/// bundles was rejected for commit lag or solid commit lag around then.
pub(crate) const SHARD_DELIVERY_WINDOW: Duration = Duration::from_secs(1);

/// Maximum number of an author's rounds a peer picked at random stays selected
/// to push that author's shards without a shard delivery or a missed shard
/// being recorded for it.
const MAX_SHARD_EXPLORATION_ROUNDS: Round = 40;

/// Number of an author's rounds after a peer is first asked to push that
/// author's shards for which its missed shards are not penalized. The request
/// takes a bundle to reach the peer and its shard another to come back, while
/// the peers asked earlier push as soon as they get the block.
pub(crate) const SHARD_REQUEST_MARGIN_ROUNDS: Round = 2;

/// First sample seeds the value; later ones are EWMA-blended with weight
/// `alpha`.
fn blend_latency_ms(prev: Option<f64>, sample_ms: f64, alpha: f64) -> f64 {
    match prev {
        None => sample_ms,
        Some(prev) => (1.0 - alpha) * prev + alpha * sample_ms,
    }
}

#[derive(Clone, Default)]
struct PeerStat {
    /// Smoothed effective latency in milliseconds; `None` until the first
    /// sample.
    effective_latency_ms: Option<f64>,
    /// Whether the most recent fetch from this peer failed; cleared by the
    /// next success.
    last_fetch_failed: bool,
}

/// Per-fetch-source per-peer statistics, keyed by the fetch source. Each vector
/// is indexed by [`AuthorityIndex`] and sized to the committee, so the slot for
/// `own_index` simply stays unused. Only the sources in
/// [`DataSource::RESPONSIVENESS_SOURCES`] are present.
struct Tracks {
    per_kind: HashMap<DataSource, Vec<PeerStat>>,
}

/// Tracks per-peer responsiveness to select peers for the transactions
/// synchronizer, the commit syncer, the header synchronizer, and header and
/// shard pushes. Shared per epoch.
pub(crate) struct PeerResponsiveness {
    metrics: Arc<Metrics>,
    committee_size: usize,
    inner: Mutex<Tracks>,
    /// Smoothed primary block-stream latency, indexed by peer.
    streaming_blocks: Mutex<Vec<Option<f64>>>,
    /// Smoothed streaming-delivery latency, indexed `[peer][author]`.
    streaming_headers: Mutex<Vec<Vec<Option<f64>>>>,
    /// Shard delivery of each peer for each author, and the peers selected to
    /// push each author's shards.
    shards: Mutex<ShardTracks>,
}

/// The outcome of one selection of the peers to push an author's shards.
pub(crate) struct ShardPeerSelection {
    pub(crate) peers: Vec<AuthorityIndex>,
    /// Latency the last-ranked selected peer is ranked by: its shard delivery
    /// latency, which can be negative, or its block-stream latency while it
    /// has none.
    pub(crate) required_latency_ms: f64,
}

/// Shard delivery of one peer for one author.
#[derive(Clone, Copy, Default)]
struct ShardStat {
    /// Smoothed time from the author's block timestamp to the arrival of the
    /// peer's shard of that block, measured on the local clock, or the
    /// penalty for a missed shard. It includes the local clock's offset from
    /// the author's, the same for every peer, so it is negative when the
    /// author's clock runs ahead by more than the delay; only its order among
    /// the peers of one author is used. `None` until a shard delivery or a
    /// missed shard is recorded.
    latency_ms: Option<f64>,
    /// Whether the last shard recorded for the peer was missed. Cleared by its
    /// next delivered shard.
    last_shard_missed: bool,
}

/// Shard delivery state, kept under one lock with the peers it ranks.
struct ShardTracks {
    /// Indexed `[peer][author]`.
    stats: Vec<Vec<ShardStat>>,
    /// Peers asked to push each author's shards, indexed by author. Nothing is
    /// recorded while shard peer selection is disabled, when every peer is
    /// asked.
    asked: Vec<AskedShardPeers>,
    /// Local clock time when each peer's latest block bundle was rejected for
    /// commit lag or solid commit lag, so its shards never reached the shard
    /// reconstructor, indexed by peer.
    bundle_rejected_ms: Vec<Option<BlockTimestampMs>>,
    /// Highest round of each author's payloads reconstructed from shards and
    /// verified, or received in full in the author's own blocks, indexed by
    /// author. 0 until one is recorded.
    payload_rounds: Vec<Round>,
}

/// The peers asked to push one author's shards.
#[derive(Clone, Default)]
struct AskedShardPeers {
    /// Each asked peer and the round it was first asked as of, as
    /// [`PeerResponsiveness::select_shard_peers`] sets it.
    peers: BTreeMap<AuthorityIndex, Round>,
    /// A peer picked at random among the unselected ones and the round it was
    /// picked as of, as [`PeerResponsiveness::select_shard_peers`] sets it.
    /// It is ranked in place of the last-ranked selected peer until a shard
    /// delivery or a missed shard is recorded for it, it ranks among the
    /// selected peers on its own, it stops being a candidate, or
    /// [`MAX_SHARD_EXPLORATION_ROUNDS`] pass.
    explored: Option<(AuthorityIndex, Round)>,
}

impl PeerResponsiveness {
    pub(crate) fn new(committee: &Committee, metrics: Arc<Metrics>) -> Arc<Self> {
        let size = committee.size();
        Arc::new(Self {
            metrics,
            committee_size: size,
            inner: Mutex::new(Tracks {
                per_kind: DataSource::RESPONSIVENESS_SOURCES
                    .into_iter()
                    .map(|source| (source, vec![PeerStat::default(); size]))
                    .collect(),
            }),
            streaming_blocks: Mutex::new(vec![None; size]),
            streaming_headers: Mutex::new(vec![vec![None; size]; size]),
            shards: Mutex::new(ShardTracks {
                stats: vec![vec![ShardStat::default(); size]; size],
                asked: vec![AskedShardPeers::default(); size],
                bundle_rejected_ms: vec![None; size],
                payload_rounds: vec![0; size],
            }),
        })
    }

    /// Records the delivery of a primary block received on `peer`'s stream,
    /// measured from the block's own timestamp to `now_ms`. The peer sets that
    /// timestamp, so its clock offset is part of the sample and, unlike the
    /// per-author header latency, does not cancel across peers. A timestamp
    /// ahead of `now_ms` is dropped rather than floored, or a clock running
    /// ahead would read as the fastest peer.
    pub(crate) fn record_streaming_block_delivery(
        &self,
        peer: AuthorityIndex,
        now_ms: BlockTimestampMs,
        timestamp_ms: BlockTimestampMs,
    ) {
        if timestamp_ms > now_ms {
            return;
        }
        let sample = ((now_ms - timestamp_ms) as f64).max(MIN_LATENCY_MS);
        let mut streaming_blocks = self.streaming_blocks.lock();
        let Some(previous) = streaming_blocks.get_mut(peer.value()) else {
            return;
        };
        *previous = Some(blend_latency_ms(*previous, sample, ALPHA_SUCCESS));
    }

    /// Clears the block-stream latency when the stream to `peer` ends or
    /// restarts.
    pub(crate) fn clear_streaming_block_delivery(&self, peer: AuthorityIndex) {
        let mut streaming_blocks = self.streaming_blocks.lock();
        let Some(latency) = streaming_blocks.get_mut(peer.value()) else {
            return;
        };
        *latency = None;
    }

    /// Selects the peers to push `author`'s shards and remembers each peer
    /// newly asked with the round it is asked as of: the higher of
    /// `author_round` and the highest round [`Self::record_payload_round`]
    /// recorded for `author`.
    ///
    /// Peers whose last shard recorded for `author` was delivered come first,
    /// fastest first, then peers with none recorded, by block-stream latency,
    /// then peers whose last shard was missed. The selection is the shortest
    /// prefix that provides enough shards and stake for reconstruction even
    /// without any one of its peers, or only enough when no prefix does that.
    /// A fraction of calls pick a random unselected peer that is ranked in
    /// place of the last-ranked selected one, as described on
    /// [`AskedShardPeers::explored`]. The local node, `author` and peers
    /// without a block-stream latency are excluded. Returns `None`, and forgets
    /// the asked peers, while the ranked peers together do not provide enough.
    pub(crate) fn select_shard_peers<R: RngExt>(
        &self,
        committee: &Committee,
        own_index: AuthorityIndex,
        author: AuthorityIndex,
        author_round: Round,
        rng: &mut R,
    ) -> Option<ShardPeerSelection> {
        let block_latencies = self.streaming_blocks.lock().clone();
        let mut shards = self.shards.lock();
        let ShardTracks {
            stats,
            asked,
            payload_rounds,
            ..
        } = &mut *shards;
        let asked_round = payload_rounds
            .get(author.value())
            .map_or(author_round, |payload_round| {
                author_round.max(*payload_round)
            });
        let asked = asked.get_mut(author.value())?;

        // Ranked by (group, latency): delivered, then not measured, then missed.
        let mut candidates: Vec<(AuthorityIndex, (u8, f64))> = stats
            .iter()
            .zip(&block_latencies)
            .enumerate()
            .filter_map(|(index, (row, block_latency))| {
                let peer = AuthorityIndex::from(index as u8);
                if peer == own_index || peer == author {
                    return None;
                }
                // Shards arrive on the peer's block stream, so a peer without
                // one is not asked.
                let block_latency = (*block_latency)?;
                let stat = row.get(author.value())?;
                let rank = match stat.latency_ms {
                    Some(latency) if stat.last_shard_missed => (2, latency),
                    Some(latency) => (0, latency),
                    None => (1, block_latency),
                };
                Some((peer, rank))
            })
            .collect();
        candidates.sort_by(|(left_peer, left_rank), (right_peer, right_rank)| {
            left_rank
                .0
                .cmp(&right_rank.0)
                .then_with(|| left_rank.1.total_cmp(&right_rank.1))
                .then_with(|| left_peer.cmp(right_peer))
        });

        let ranked_peers = |candidates: &[(AuthorityIndex, (u8, f64))]| -> Vec<AuthorityIndex> {
            candidates.iter().map(|(peer, _)| *peer).collect()
        };
        let Some(mut peer_count) = Self::shard_peer_count(committee, &ranked_peers(&candidates))
        else {
            *asked = AskedShardPeers::default();
            return None;
        };

        // A pending explored peer is dropped once it ranks among the selected
        // peers on its own, stops being a candidate, or was picked
        // `MAX_SHARD_EXPLORATION_ROUNDS` of the author's rounds ago.
        let unselected = &candidates[peer_count..];
        if asked.explored.is_some_and(|(explored, explored_round)| {
            !unselected.iter().any(|(peer, _)| *peer == explored)
                || asked_round >= explored_round.saturating_add(MAX_SHARD_EXPLORATION_ROUNDS)
        }) {
            asked.explored = None;
        }
        if asked.explored.is_none() && !unselected.is_empty() && self.should_explore(rng) {
            let (explored, _) = unselected[rng.random_range(0..unselected.len())];
            asked.explored = Some((explored, asked_round));
        }
        if let Some((explored, _)) = asked.explored {
            if let Some(position) = candidates.iter().position(|(peer, _)| *peer == explored) {
                let candidate = candidates.remove(position);
                candidates.insert(peer_count - 1, candidate);
                // Keeps the explored peer even when the new order needs fewer peers.
                peer_count = Self::shard_peer_count(committee, &ranked_peers(&candidates))
                    .map_or(peer_count, |count| count.max(peer_count));
            }
        }

        let peers = ranked_peers(&candidates[..peer_count]);
        asked.peers.retain(|peer, _| peers.contains(peer));
        for peer in &peers {
            asked.peers.entry(*peer).or_insert(asked_round);
        }

        Some(ShardPeerSelection {
            peers,
            required_latency_ms: candidates[peer_count - 1].1.1,
        })
    }

    /// Records a successful fetch from `peer` for `source` that took `latency`.
    ///
    /// Callers must only report latency for fetches that delivered useful data;
    /// a response that returned nothing (or a small fraction of what was
    /// requested) should be reported via [`Self::record_failure_with_timeout`]
    /// (or with a latency scaled up by the shortfall), so a peer cannot look
    /// fast by replying quickly with little. A shortfall-scaled latency must be
    /// capped at the operation's failure penalty: the failure is the ceiling of
    /// the scale, and a peer that delivered something must never record worse
    /// than one that failed.
    pub(crate) fn record_success(
        &self,
        source: DataSource,
        peer: AuthorityIndex,
        latency: Duration,
    ) {
        let sample = (latency.as_secs_f64() * 1_000.0).max(MIN_LATENCY_MS);
        self.update(source, peer, sample, ALPHA_SUCCESS);
    }

    /// Records a failed or timed-out fetch from `peer` for `source`, demoting
    /// it to at least the operation's timeout, and never below the neutral
    /// prior so a failure is never recorded as a fast sample. Until its next
    /// success the peer is also ordered behind every non-failed candidate
    /// (see [`Self::prioritize`]).
    pub(crate) fn record_failure_with_timeout(
        &self,
        source: DataSource,
        peer: AuthorityIndex,
        timeout: Duration,
    ) {
        let sample = (timeout.as_secs_f64() * 1_000.0).max(source.neutral_latency_ms());
        self.update_failure(source, peer, sample);
    }

    /// Records one bundle's header deliveries from `peer`, duplicates
    /// included — sampling only first deliveries would leave a consistently
    /// second peer unmeasured. One sample per author, from its newest header,
    /// measured from the header's own timestamp to `now_ms`: the author's
    /// clock bias cancels across peers and a re-delivery cannot read fast.
    /// The lock is taken once per bundle.
    pub(crate) fn record_streaming_header_deliveries(
        &self,
        peer: AuthorityIndex,
        now_ms: BlockTimestampMs,
        headers: impl IntoIterator<Item = (AuthorityIndex, Round, BlockTimestampMs)>,
    ) {
        let mut newest_per_author: Vec<Option<(Round, BlockTimestampMs)>> =
            vec![None; self.committee_size];
        for (author, round, timestamp_ms) in headers {
            let Some(newest) = newest_per_author.get_mut(author.value()) else {
                continue;
            };
            if newest.is_none_or(|(current_round, _)| current_round < round) {
                *newest = Some((round, timestamp_ms));
            }
        }
        let mut table = self.streaming_headers.lock();
        let Some(row) = table.get_mut(peer.value()) else {
            return;
        };
        for (author, newest) in newest_per_author.into_iter().enumerate() {
            let Some((_, timestamp_ms)) = newest else {
                continue;
            };
            let sample = (now_ms.saturating_sub(timestamp_ms) as f64).max(MIN_LATENCY_MS);
            row[author] = Some(blend_latency_ms(row[author], sample, ALPHA_SUCCESS));
        }
    }

    fn update(&self, source: DataSource, peer: AuthorityIndex, sample: f64, alpha: f64) {
        let snapshot = {
            let mut tracks = self.inner.lock();
            let Some(track) = tracks.per_kind.get_mut(&source) else {
                return;
            };
            let Some(stat) = track.get_mut(peer.value()) else {
                return;
            };
            stat.effective_latency_ms =
                Some(blend_latency_ms(stat.effective_latency_ms, sample, alpha));
            stat.last_fetch_failed = false;
            Self::snapshot(track)
        };

        self.publish_expected_latencies(source, &snapshot);
    }

    fn update_failure(&self, source: DataSource, peer: AuthorityIndex, sample: f64) {
        let snapshot = {
            let mut tracks = self.inner.lock();
            let Some(track) = tracks.per_kind.get_mut(&source) else {
                return;
            };
            let Some(stat) = track.get_mut(peer.value()) else {
                return;
            };
            let new = match stat.effective_latency_ms {
                None => sample,
                Some(prev) => prev.max(sample),
            };
            stat.effective_latency_ms = Some(new);
            stat.last_fetch_failed = true;
            Self::snapshot(track)
        };

        self.publish_expected_latencies(source, &snapshot);
    }

    /// Reorders `candidates` in place to prefer peers that have been more
    /// responsive for `source`, keeping the set itself unchanged (the output is
    /// a permutation of the input: never adds or drops a peer).
    ///
    /// Non-failed candidates are sorted by effective latency; the
    /// [`SELECTION_WINDOW`] best are then permuted by repeated draws with
    /// probability proportional to `1 / effective_latency`, and the remaining
    /// non-failed candidates follow in latency order. A peer whose most recent
    /// fetch failed does not take part in the randomization at all: it is
    /// ordered behind every non-failed candidate (fastest of the failed first)
    /// until its next success. A fraction of calls (see
    /// [`EXPLORE_PROBABILITY`]) ignore ranking and return a uniform shuffle.
    /// `rng` is consumed fresh on every call.
    ///
    /// A candidate with no sample for `source` is placed by its latency from
    /// the nearest source in [`DataSource::responsiveness_fallbacks`] that has
    /// measured it, and by [`DataSource::neutral_latency_ms`] only when none of
    /// them has. A fallback that measures lighter fetches than `source` can put
    /// an untried peer ahead of one this source has already measured; that is
    /// the intended trade, since it is the reachable-and-quick signal available
    /// before this source has any sample of its own. Only the latency is taken
    /// from a fallback, never the failure state, so a peer that failed on
    /// another source ranks as healthy here - carrying the timeout-scale
    /// latency that failure left behind.
    pub(crate) fn prioritize<R: RngExt>(
        &self,
        source: DataSource,
        candidates: &mut [AuthorityIndex],
        rng: &mut R,
    ) {
        if candidates.len() <= 1 {
            return;
        }

        // Exploration round: ignore ranking entirely. This is the floor that
        // keeps every peer reachable early and prevents any peer from
        // monopolizing the head of the list across rounds.
        if self.should_explore(rng) {
            candidates.shuffle(rng);
            return;
        }

        // Snapshot each candidate's own sample, the first fallback sample that
        // exists for it and its failure state under the lock, then release it
        // before ordering (parking_lot::Mutex must not be held across the work).
        let samples: Vec<(Option<f64>, Option<f64>, bool)> = {
            let tracks = self.inner.lock();
            let Some(track) = tracks.per_kind.get(&source) else {
                return;
            };
            let fallback_tracks: Vec<_> = source
                .responsiveness_fallbacks()
                .iter()
                .filter_map(|fallback| tracks.per_kind.get(fallback))
                .collect();
            candidates
                .iter()
                .map(|peer| {
                    let stat = track.get(peer.value());
                    let fallback_latency = fallback_tracks.iter().find_map(|track| {
                        track
                            .get(peer.value())
                            .and_then(|stat| stat.effective_latency_ms)
                    });
                    (
                        stat.and_then(|stat| stat.effective_latency_ms),
                        fallback_latency,
                        stat.is_some_and(|stat| stat.last_fetch_failed),
                    )
                })
                .collect()
        };

        // A peer with no sample for this source is placed by what the closest
        // fallback that has measured it saw, and only by the neutral prior when
        // none of them has. Every sample is floored so it stays strictly
        // positive.
        let neutral = source.neutral_latency_ms();
        let stats: Vec<(f64, bool)> = samples
            .iter()
            .map(|(own, fallback, last_fetch_failed)| {
                (
                    own.or(*fallback).unwrap_or(neutral).max(MIN_LATENCY_MS),
                    *last_fetch_failed,
                )
            })
            .collect();

        Self::reorder_by_latency(candidates, &stats, rng);
    }

    /// Returns whether this selection should explore instead of using ranking.
    pub(crate) fn should_explore<R: RngExt>(&self, rng: &mut R) -> bool {
        rng.random::<f64>() < EXPLORE_PROBABILITY
    }

    /// Returns the uniquely fastest peer measured delivering `author`'s
    /// headers.
    pub(crate) fn fastest_peer_for_header_delivery(
        &self,
        author: AuthorityIndex,
        candidates: &[AuthorityIndex],
    ) -> Option<(AuthorityIndex, f64)> {
        let latencies = self.header_delivery_latencies(author, candidates);
        let fastest_latency = latencies.iter().flatten().copied().min_by(f64::total_cmp)?;
        let mut fastest = candidates
            .iter()
            .copied()
            .zip(latencies)
            .filter(|(_, latency)| {
                latency.is_some_and(|latency| latency.total_cmp(&fastest_latency).is_eq())
            })
            .map(|(peer, _)| peer);
        let peer = fastest.next()?;
        fastest.next().is_none().then_some((peer, fastest_latency))
    }

    /// Returns the slowest peer, treating an unmeasured peer as slower.
    pub(crate) fn slowest_peer_for_header_delivery(
        &self,
        author: AuthorityIndex,
        candidates: &[AuthorityIndex],
    ) -> Option<(AuthorityIndex, Option<f64>)> {
        candidates
            .iter()
            .copied()
            .zip(self.header_delivery_latencies(author, candidates))
            .max_by(|(left_peer, left_latency), (right_peer, right_latency)| {
                left_latency
                    .unwrap_or(f64::INFINITY)
                    .total_cmp(&right_latency.unwrap_or(f64::INFINITY))
                    .then_with(|| left_peer.cmp(right_peer))
            })
    }

    fn header_delivery_latencies(
        &self,
        author: AuthorityIndex,
        candidates: &[AuthorityIndex],
    ) -> Vec<Option<f64>> {
        let table = self.streaming_headers.lock();
        candidates
            .iter()
            .map(|peer| {
                table
                    .get(peer.value())
                    .and_then(|row| row.get(author.value()).copied().flatten())
            })
            .collect()
    }

    /// Writes the ranked order back into `candidates` from per-candidate
    /// `(effective latency, last fetch failed)` stats; the ordering rules are
    /// described on [`Self::prioritize`].
    fn reorder_by_latency<R: RngExt>(
        candidates: &mut [AuthorityIndex],
        stats: &[(f64, bool)],
        rng: &mut R,
    ) {
        let mut healthy: Vec<(f64, f64, AuthorityIndex)> = Vec::new();
        let mut failed: Vec<(f64, f64, AuthorityIndex)> = Vec::new();
        for (peer, (latency, last_fetch_failed)) in candidates.iter().zip(stats) {
            let entry = (*latency, rng.random::<f64>(), *peer);
            if *last_fetch_failed {
                failed.push(entry);
            } else {
                healthy.push(entry);
            }
        }
        let by_latency_then_key =
            |a: &(f64, f64, AuthorityIndex), b: &(f64, f64, AuthorityIndex)| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            };
        healthy.sort_by(by_latency_then_key);
        failed.sort_by(by_latency_then_key);

        let mut ordered: Vec<AuthorityIndex> = Vec::with_capacity(candidates.len());
        let tail = healthy.split_off(healthy.len().min(SELECTION_WINDOW));
        while !healthy.is_empty() {
            let total: f64 = healthy.iter().map(|(latency, _, _)| 1.0 / latency).sum();
            let mut draw = rng.random::<f64>() * total;
            let mut chosen = healthy.len() - 1;
            for (i, (latency, _, _)) in healthy.iter().enumerate() {
                draw -= 1.0 / latency;
                if draw <= 0.0 {
                    chosen = i;
                    break;
                }
            }
            ordered.push(healthy.remove(chosen).2);
        }
        ordered.extend(tail.into_iter().map(|(_, _, peer)| peer));
        ordered.extend(failed.into_iter().map(|(_, _, peer)| peer));

        for (slot, peer) in candidates.iter_mut().zip(ordered) {
            *slot = peer;
        }
    }

    fn snapshot(track: &[PeerStat]) -> Vec<PeerStat> {
        track.to_vec()
    }

    /// Recomputes and publishes, for `source`, the expected per-fetch latency
    /// under two selection strategies over the peers measured so far: `uniform`
    /// (a random peer, the behaviour without ranking) and `weighted` (this
    /// module's ranking, including its exploration fraction). `uniform /
    /// weighted` is the latency improvement the ranking buys; equal values mean
    /// peers are homogeneous and ranking is not helping. Untried peers carry no
    /// sample and are excluded.
    fn publish_expected_latencies(&self, source: DataSource, stats: &[PeerStat]) {
        let measured: Vec<(f64, bool)> = stats
            .iter()
            .filter_map(|stat| {
                stat.effective_latency_ms
                    .map(|latency| (latency.max(MIN_LATENCY_MS), stat.last_fetch_failed))
            })
            .collect();
        if measured.is_empty() {
            return;
        }

        let uniform =
            measured.iter().map(|(latency, _)| latency).sum::<f64>() / measured.len() as f64;

        // The first pick is drawn from the window of the fastest healthy
        // measured peers with weight `1 / latency`; the expected latency of
        // such a draw is the harmonic mean of the window. The exploration
        // fraction falls back to a uniform draw. With every measured peer
        // failed, the draw degenerates to the failed set.
        let mut pool: Vec<f64> = measured
            .iter()
            .filter(|(_, last_fetch_failed)| !*last_fetch_failed)
            .map(|(latency, _)| *latency)
            .collect();
        if pool.is_empty() {
            pool = measured.iter().map(|(latency, _)| *latency).collect();
        }
        pool.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let window = pool.len().min(SELECTION_WINDOW);
        let harmonic_mean = window as f64
            / pool[..window]
                .iter()
                .map(|latency| 1.0 / latency)
                .sum::<f64>();
        let weighted = (1.0 - EXPLORE_PROBABILITY) * harmonic_mean + EXPLORE_PROBABILITY * uniform;

        let gauge = &self
            .metrics
            .node_metrics
            .peer_responsiveness_expected_latency_ms;
        gauge
            .with_label_values(&[source.as_str(), "uniform"])
            .set(uniform);
        gauge
            .with_label_values(&[source.as_str(), "weighted"])
            .set(weighted);
    }

    #[cfg(test)]
    pub(crate) fn effective_latency_ms(
        &self,
        source: DataSource,
        peer: AuthorityIndex,
    ) -> Option<f64> {
        self.inner
            .lock()
            .per_kind
            .get(&source)?
            .get(peer.value())
            .and_then(|stat| stat.effective_latency_ms)
    }

    #[cfg(test)]
    pub(crate) fn streaming_header_latency_ms(
        &self,
        peer: AuthorityIndex,
        author: AuthorityIndex,
    ) -> Option<f64> {
        *self
            .streaming_headers
            .lock()
            .get(peer.value())?
            .get(author.value())?
    }

    #[cfg(test)]
    pub(crate) fn streaming_block_latency_ms(&self, peer: AuthorityIndex) -> Option<f64> {
        *self.streaming_blocks.lock().get(peer.value())?
    }

    /// Number of leading `peers` to select: the shortest prefix that provides
    /// enough shards and stake for reconstruction even without its
    /// highest-stake peer, or the shortest that provides enough when no prefix
    /// does that. `None` when all of `peers` together do not provide enough.
    fn shard_peer_count(committee: &Committee, peers: &[AuthorityIndex]) -> Option<usize> {
        let info_length = committee.info_length();
        let count_position = info_length.checked_sub(1)?;
        peers.get(count_position)?;

        let mut stake = 0;
        let stake_position = peers.iter().position(|peer| {
            stake += committee.stake(*peer);
            committee.reached_validity(stake)
        })?;
        let minimum_peer_count = count_position.max(stake_position) + 1;

        // The highest-stake peer is the one whose absence costs the most stake.
        let mut stake = 0;
        let mut highest_stake = 0;
        let peer_count = peers
            .iter()
            .position(|peer| {
                let peer_stake = committee.stake(*peer);
                stake += peer_stake;
                highest_stake = highest_stake.max(peer_stake);
                committee.reached_validity(stake - highest_stake)
            })
            .map(|position| position.max(info_length) + 1)
            .filter(|peer_count| *peer_count <= peers.len())
            .unwrap_or(minimum_peer_count);
        Some(peer_count)
    }

    /// Forgets the peers asked to push `author`'s shards.
    pub(crate) fn clear_shard_peers(&self, author: AuthorityIndex) {
        if let Some(asked) = self.shards.lock().asked.get_mut(author.value()) {
            *asked = AskedShardPeers::default();
        }
    }

    /// Returns the peers asked to push `author`'s shards early enough to be
    /// expected to send their shard of its block at `round`: those first asked
    /// as of a round more than [`SHARD_REQUEST_MARGIN_ROUNDS`] below `round`,
    /// as [`Self::select_shard_peers`] sets it. Empty while shard peer
    /// selection is disabled.
    pub(crate) fn shard_peers_expected_to_send(
        &self,
        author: AuthorityIndex,
        round: Round,
    ) -> Vec<AuthorityIndex> {
        self.shards
            .lock()
            .asked
            .get(author.value())
            .map(|asked| {
                asked
                    .peers
                    .iter()
                    .filter(|(_, asked_round)| {
                        asked_round.saturating_add(SHARD_REQUEST_MARGIN_ROUNDS) < round
                    })
                    .map(|(peer, _)| *peer)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Records the shards of one of `author`'s blocks, stamped `timestamp_ms`,
    /// that arrived by `window_end_ms`, [`SHARD_DELIVERY_WINDOW`] after its
    /// payload was complete. Each of `missing_peers`, asked for a shard that
    /// sent none, is penalized as delivering it at `window_end_ms`; the penalty
    /// replaces a lower latency instead of being blended into it. A missing
    /// peer whose block bundle was rejected for commit lag or solid commit lag
    /// from [`SHARD_DELIVERY_WINDOW`] before the payload was complete onwards is
    /// not penalized, as its shard may have been rejected with it. Samples are
    /// local times minus `timestamp_ms` and are negative when the author's
    /// clock runs ahead of the local one by more than the delay.
    pub(crate) fn record_shard_deliveries(
        &self,
        author: AuthorityIndex,
        timestamp_ms: BlockTimestampMs,
        arrivals: &BTreeMap<AuthorityIndex, BlockTimestampMs>,
        missing_peers: &[AuthorityIndex],
        window_end_ms: BlockTimestampMs,
    ) {
        let window_ms = SHARD_DELIVERY_WINDOW.as_millis() as BlockTimestampMs;
        let mut shards = self.shards.lock();
        let ShardTracks {
            stats,
            asked,
            bundle_rejected_ms,
            ..
        } = &mut *shards;
        // Not floored: an author clock running ahead of the local one would
        // otherwise make every peer tie at the floor.
        let since_timestamp = |time_ms: BlockTimestampMs| time_ms as f64 - timestamp_ms as f64;
        for (peer, arrival_ms) in arrivals {
            if let Some(stat) = stats
                .get_mut(peer.value())
                .and_then(|row| row.get_mut(author.value()))
            {
                let sample = since_timestamp(*arrival_ms);
                stat.latency_ms = Some(blend_latency_ms(stat.latency_ms, sample, ALPHA_SUCCESS));
                stat.last_shard_missed = false;
            }
        }
        let penalty = since_timestamp(window_end_ms);
        let mut penalized_peers = Vec::with_capacity(missing_peers.len());
        for peer in missing_peers {
            let bundle_rejected = bundle_rejected_ms
                .get(peer.value())
                .copied()
                .flatten()
                .is_some_and(|rejected_ms| {
                    rejected_ms.saturating_add(2 * window_ms) >= window_end_ms
                });
            if bundle_rejected {
                continue;
            }
            if let Some(stat) = stats
                .get_mut(peer.value())
                .and_then(|row| row.get_mut(author.value()))
            {
                stat.latency_ms = Some(
                    stat.latency_ms
                        .map_or(penalty, |latency| latency.max(penalty)),
                );
                stat.last_shard_missed = true;
                penalized_peers.push(*peer);
            }
        }
        if let Some(asked) = asked.get_mut(author.value()) {
            if asked.explored.is_some_and(|(explored, _)| {
                arrivals.contains_key(&explored) || penalized_peers.contains(&explored)
            }) {
                asked.explored = None;
            }
        }
    }

    /// Records that a block bundle from `peer` was rejected at `now_ms` for
    /// commit lag or solid commit lag, so its shards never reached the shard
    /// reconstructor.
    pub(crate) fn record_rejected_bundle(&self, peer: AuthorityIndex, now_ms: BlockTimestampMs) {
        if let Some(rejected_ms) = self.shards.lock().bundle_rejected_ms.get_mut(peer.value()) {
            *rejected_ms = Some(now_ms);
        }
    }

    /// Records that `author`'s payload at `round` was reconstructed from shards
    /// and verified, or arrived in full in `author`'s own block. Only the
    /// highest round recorded for `author` is kept.
    pub(crate) fn record_payload_round(&self, author: AuthorityIndex, round: Round) {
        if let Some(payload_round) = self.shards.lock().payload_rounds.get_mut(author.value()) {
            *payload_round = (*payload_round).max(round);
        }
    }

    /// Returns `peer`'s shard delivery latency for `author` and whether its
    /// last shard was missed.
    #[cfg(test)]
    pub(crate) fn shard_delivery(
        &self,
        peer: AuthorityIndex,
        author: AuthorityIndex,
    ) -> (Option<f64>, bool) {
        let stat = self.shards.lock().stats[peer.value()][author.value()];
        (stat.latency_ms, stat.last_shard_missed)
    }
}

#[cfg(test)]
mod tests {
    use rand::{SeedableRng, rngs::StdRng};
    use rstest::rstest;

    use super::*;
    use crate::metrics::test_metrics;

    fn responsiveness(committee_size: usize) -> Arc<PeerResponsiveness> {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; committee_size]);
        PeerResponsiveness::new(&committee, test_metrics())
    }

    fn idx(i: u8) -> AuthorityIndex {
        AuthorityIndex::new_for_test(i)
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Counts, over `trials` seeded calls, how often each candidate ends up
    /// first. Deterministic for a fixed seed.
    fn lead_counts(
        pr: &PeerResponsiveness,
        source: DataSource,
        candidates: &[AuthorityIndex],
        trials: usize,
        seed: u64,
    ) -> std::collections::BTreeMap<AuthorityIndex, usize> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut counts = std::collections::BTreeMap::new();
        for _ in 0..trials {
            let mut c = candidates.to_vec();
            pr.prioritize(source, &mut c, &mut rng);
            *counts.entry(c[0]).or_insert(0) += 1;
        }
        counts
    }

    fn record_streaming_header_delivery(
        pr: &PeerResponsiveness,
        peer: AuthorityIndex,
        author: AuthorityIndex,
        latency_ms: u64,
    ) {
        pr.record_streaming_header_deliveries(peer, latency_ms, [(author, 1, 0)]);
    }

    #[test]
    fn fastest_header_delivery_peer_is_reported() {
        let pr = responsiveness(6);
        let author = idx(5);
        record_streaming_header_delivery(&pr, idx(1), author, 10);
        for peer in [2u8, 3, 4] {
            record_streaming_header_delivery(&pr, idx(peer), author, 1_000);
        }
        let candidates = vec![idx(1), idx(2), idx(3), idx(4)];
        assert_eq!(
            pr.fastest_peer_for_header_delivery(author, &candidates),
            Some((idx(1), 10.0))
        );
    }

    #[test]
    fn unmeasured_selected_peer_is_replaced_first() {
        let pr = responsiveness(5);
        let author = idx(4);
        record_streaming_header_delivery(&pr, idx(1), author, 10);
        record_streaming_header_delivery(&pr, idx(2), author, 1_000);
        let candidates = vec![idx(1), idx(2), idx(3)];

        assert_eq!(
            pr.slowest_peer_for_header_delivery(author, &candidates),
            Some((idx(3), None))
        );
    }

    #[test]
    fn prioritize_empty_and_single_are_noop() {
        let pr = responsiveness(4);
        let mut rng = StdRng::seed_from_u64(1);

        let mut empty: Vec<AuthorityIndex> = vec![];
        pr.prioritize(DataSource::TransactionSynchronizer, &mut empty, &mut rng);
        assert!(empty.is_empty());

        let mut single = vec![idx(2)];
        pr.prioritize(DataSource::TransactionSynchronizer, &mut single, &mut rng);
        assert_eq!(single, vec![idx(2)]);
    }

    #[test]
    fn prioritize_preserves_membership() {
        let pr = responsiveness(7);
        // Give peers a spread of scores, including a failure and untried peers.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(10));
        pr.record_success(DataSource::TransactionSynchronizer, idx(2), ms(900));
        pr.record_failure_with_timeout(DataSource::TransactionSynchronizer, idx(3), ms(2_000));
        // idx(4), idx(5), idx(6) remain untried.

        // Duplicates must not be dropped either.
        let candidates = [1, 1, 2, 2, 3, 4, 5, 6].map(idx).to_vec();
        for seed in 0..200u64 {
            let mut c = candidates.clone();
            let mut rng = StdRng::seed_from_u64(seed);
            pr.prioritize(DataSource::TransactionSynchronizer, &mut c, &mut rng);
            let mut sorted = c.clone();
            sorted.sort();
            let mut expected = candidates.clone();
            expected.sort();
            assert_eq!(
                sorted, expected,
                "prioritize must be a permutation (seed {seed})"
            );
        }
    }

    #[test]
    fn record_success_seeds_then_smooths_ewma() {
        let pr = responsiveness(4);
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(100));
        assert_eq!(
            pr.effective_latency_ms(DataSource::TransactionSynchronizer, idx(1)),
            Some(100.0)
        );
        // Second sample blends with ALPHA_SUCCESS: 0.7*100 + 0.3*200 = 130.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(200));
        let v = pr
            .effective_latency_ms(DataSource::TransactionSynchronizer, idx(1))
            .unwrap();
        assert!((v - 130.0).abs() < 1e-6, "got {v}");
    }

    #[test]
    fn streaming_delivery_seeds_then_smooths_ewma() {
        let pr = responsiveness(4);
        pr.record_streaming_header_deliveries(idx(1), 1_000, [(idx(2), 1, 900)]);
        assert_eq!(pr.streaming_header_latency_ms(idx(1), idx(2)), Some(100.0));
        // Second sample blends with ALPHA_SUCCESS: 0.7*100 + 0.3*200 = 130.
        pr.record_streaming_header_deliveries(idx(1), 1_400, [(idx(2), 2, 1_200)]);
        let v = pr.streaming_header_latency_ms(idx(1), idx(2)).unwrap();
        assert!((v - 130.0).abs() < 1e-6, "got {v}");
    }

    #[test]
    fn streaming_delivery_samples_newest_header_per_author() {
        let pr = responsiveness(4);
        // One sample per author, from its newest header, regardless of order.
        pr.record_streaming_header_deliveries(idx(1), 1_000, [(idx(2), 5, 950), (idx(2), 2, 100)]);
        assert_eq!(pr.streaming_header_latency_ms(idx(1), idx(2)), Some(50.0));
    }

    #[test]
    fn streaming_cells_are_independent() {
        let pr = responsiveness(4);
        // Each (peer, author) cell is a separate measurement.
        pr.record_streaming_header_deliveries(idx(1), 1_000, [(idx(2), 1, 700), (idx(3), 1, 950)]);
        pr.record_streaming_header_deliveries(idx(3), 1_000, [(idx(2), 1, 300)]);

        assert_eq!(pr.streaming_header_latency_ms(idx(1), idx(2)), Some(300.0));
        assert_eq!(pr.streaming_header_latency_ms(idx(1), idx(3)), Some(50.0));
        assert_eq!(pr.streaming_header_latency_ms(idx(3), idx(2)), Some(700.0));
        assert_eq!(pr.streaming_header_latency_ms(idx(2), idx(1)), None);
        // The table does not leak into the per-source fetch tracks.
        assert_eq!(
            pr.effective_latency_ms(DataSource::TransactionSynchronizer, idx(1)),
            None
        );
    }

    #[test]
    fn streaming_delivery_out_of_range_is_noop() {
        let pr = responsiveness(4);
        pr.record_streaming_header_deliveries(idx(200), 1_000, [(idx(1), 1, 900)]);
        pr.record_streaming_header_deliveries(idx(1), 1_000, [(idx(200), 1, 900)]);
        assert_eq!(pr.streaming_header_latency_ms(idx(1), idx(1)), None);
    }

    #[test]
    fn streaming_block_delivery_seeds_then_smooths_ewma() {
        let pr = responsiveness(4);
        pr.record_streaming_block_delivery(idx(1), 100, 0);
        assert_eq!(pr.streaming_block_latency_ms(idx(1)), Some(100.0));

        pr.record_streaming_block_delivery(idx(1), 200, 0);
        let latency = pr.streaming_block_latency_ms(idx(1)).unwrap();
        assert!((latency - 130.0).abs() < 1e-6, "got {latency}");

        pr.clear_streaming_block_delivery(idx(1));
        assert_eq!(pr.streaming_block_latency_ms(idx(1)), None);
    }

    #[test]
    fn streaming_block_delivery_ahead_of_now_is_dropped() {
        let pr = responsiveness(4);
        pr.record_streaming_block_delivery(idx(1), 1_000, 1_001);
        assert_eq!(pr.streaming_block_latency_ms(idx(1)), None);

        pr.record_streaming_block_delivery(idx(1), 1_000, 900);
        pr.record_streaming_block_delivery(idx(1), 1_000, 1_001);
        assert_eq!(pr.streaming_block_latency_ms(idx(1)), Some(100.0));
    }

    #[test]
    fn shard_peers_meet_count_and_stake_thresholds() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 30]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(29);
        for peer in 1..29u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64, 0);
        }

        let selection = select_shard_peers_seeded(&pr, &committee, author, 0).unwrap();

        assert_eq!(committee.info_length(), 12);
        assert_eq!(selection.peers, (1..=13).map(idx).collect::<Vec<_>>());
        assert_eq!(selection.required_latency_ms, 13.0);
    }

    #[test]
    fn shard_peers_include_enough_stake() {
        let (committee, _) =
            starfish_config::local_committee_and_keys(0, vec![1, 1, 1, 1, 100, 100, 1]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }

        let selection = select_shard_peers_seeded(&pr, &committee, idx(6), 0).unwrap();

        assert_eq!(committee.info_length(), 3);
        assert_eq!(selection.peers, [1, 2, 3, 4, 5].map(idx));
        assert_eq!(selection.required_latency_ms, 50.0);
    }

    #[test]
    fn shard_peer_selection_requires_enough_measurements() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        pr.record_streaming_block_delivery(idx(1), 10, 0);
        pr.record_streaming_block_delivery(idx(2), 20, 0);

        assert!(select_shard_peers_seeded(&pr, &committee, idx(6), 0).is_none());
    }

    /// A failure raises a faster peer's latency to the timeout and leaves a
    /// slower peer's latency as it is.
    #[rstest]
    #[case::fast_peer_becomes_slow(10, 2_000.0)]
    #[case::slow_peer_never_improves(10_000, 10_000.0)]
    fn failure_raises_latency_to_at_least_the_timeout(
        #[case] success_ms: u64,
        #[case] expected_ms: f64,
    ) {
        let pr = responsiveness(4);
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(success_ms));
        pr.record_failure_with_timeout(DataSource::TransactionSynchronizer, idx(1), ms(2_000));
        assert_eq!(
            pr.effective_latency_ms(DataSource::TransactionSynchronizer, idx(1)),
            Some(expected_ms)
        );
    }

    #[test]
    fn min_latency_floor_avoids_zero_score() {
        let pr = responsiveness(4);
        // A sub-millisecond/zero sample must be floored, never stored as 0.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), Duration::ZERO);
        assert_eq!(
            pr.effective_latency_ms(DataSource::TransactionSynchronizer, idx(1)),
            Some(MIN_LATENCY_MS)
        );
    }

    #[test]
    fn cold_start_is_uniform() {
        let pr = responsiveness(5);
        // All untried, all neutral, all one bucket, uniform shuffle.
        let candidates = vec![idx(1), idx(2), idx(3), idx(4)];
        let counts = lead_counts(
            &pr,
            DataSource::TransactionSynchronizer,
            &candidates,
            10_000,
            7,
        );
        for p in [1u8, 2, 3, 4] {
            let fraction = *counts.get(&idx(p)).unwrap_or(&0) as f64 / 10_000.0;
            // Each of 4 peers should lead ~25% of the time.
            assert!(
                (fraction - 0.25).abs() < 0.05,
                "peer {p} fraction {fraction}"
            );
        }
    }

    /// A track with no samples yet still orders peers, using what a fallback
    /// source has measured about the same peers.
    #[rstest]
    #[case(DataSource::CommitSyncer, DataSource::TransactionSynchronizer)]
    #[case(
        DataSource::TransactionSynchronizer,
        DataSource::HeaderSynchronizerRequested
    )]
    fn cold_start_follows_the_fallback_order(
        #[case] source: DataSource,
        #[case] fallback: DataSource,
    ) {
        let pr = responsiveness(5);
        for (peer, latency) in [(1, 400), (2, 300), (3, 200), (4, 100)] {
            pr.record_success(fallback, idx(peer), ms(latency));
        }

        let candidates = vec![idx(1), idx(2), idx(3), idx(4)];
        let counts = lead_counts(&pr, source, &candidates, 10_000, 7);

        // Without the fallback all four would tie on the neutral prior and lead
        // equally often. Instead they lead in the fallback's order.
        let lead = |peer| *counts.get(&idx(peer)).unwrap_or(&0);
        assert!(
            lead(4) > lead(3) && lead(3) > lead(2) && lead(2) > lead(1),
            "{source:?} should follow the {fallback:?} order, got {counts:?}"
        );
        // The fallback latencies are close together, so the weights are too:
        // the fastest peer leads more than the uniform 25% but not always.
        let fastest = lead(4) as f64 / 10_000.0;
        assert!(
            (0.30..0.55).contains(&fastest),
            "fastest peer elsewhere should lead more than uniformly, got {fastest}"
        );
    }

    /// Both commit syncers place a peer by the other commit syncer's or the
    /// header synchronizer's measurement before the transactions synchronizer's.
    #[rstest]
    #[case(DataSource::CommitSyncer, DataSource::FastCommitSyncer)]
    #[case(DataSource::FastCommitSyncer, DataSource::CommitSyncer)]
    #[case(DataSource::CommitSyncer, DataSource::HeaderSynchronizerRequested)]
    #[case(DataSource::FastCommitSyncer, DataSource::HeaderSynchronizerRequested)]
    fn commit_sync_reads_an_earlier_fallback_before_transactions(
        #[case] source: DataSource,
        #[case] earlier: DataSource,
    ) {
        let pr = responsiveness(4);
        // Peer 1 is slow on the earlier fallback but quick on transaction
        // fetches; peer 2 is only known to the latter.
        pr.record_success(earlier, idx(1), ms(5_000));
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(10));
        pr.record_success(DataSource::TransactionSynchronizer, idx(2), ms(10));

        let counts = lead_counts(&pr, source, &[idx(1), idx(2)], 10_000, 5);

        // Reading the transactions synchronizer first would place both peers
        // at 10ms and split the lead evenly between them.
        let leads = *counts.get(&idx(2)).unwrap_or(&0) as f64 / 10_000.0;
        assert!(
            leads > 0.9,
            "{source:?} should rank by what {earlier:?} measured, got {counts:?}"
        );
    }

    /// Fallback latencies that are all the same say nothing about which peer is
    /// quicker, so the order must stay uniform rather than following the peers'
    /// place in the candidate list.
    #[test]
    fn equal_fallback_latencies_keep_a_uniform_order() {
        let pr = responsiveness(5);
        for peer in [1, 2, 3, 4] {
            pr.record_success(DataSource::TransactionSynchronizer, idx(peer), ms(7));
        }

        let candidates = vec![idx(1), idx(2), idx(3), idx(4)];
        let counts = lead_counts(&pr, DataSource::CommitSyncer, &candidates, 10_000, 7);

        for peer in [1u8, 2, 3, 4] {
            let fraction = *counts.get(&idx(peer)).unwrap_or(&0) as f64 / 10_000.0;
            assert!(
                (fraction - 0.25).abs() < 0.05,
                "peer {peer} fraction {fraction}"
            );
        }
    }

    /// A peer with no sample for this source is placed by its fallback latency,
    /// and only by the neutral prior when the fallback has not measured it
    /// either. The fallback covers lighter fetches, so an untried peer it saw
    /// as quick can lead a peer this source measured as slow.
    #[test]
    fn untried_peers_are_placed_by_their_fallback_latency() {
        let pr = responsiveness(6);
        // Peer 1 has a commit-sync sample of its own, peers 2 and 3 only a
        // transactions-synchronizer one, and peer 4 none at all.
        pr.record_success(DataSource::CommitSyncer, idx(1), ms(100));
        pr.record_success(DataSource::TransactionSynchronizer, idx(2), ms(20));
        pr.record_success(DataSource::TransactionSynchronizer, idx(3), ms(200));

        let candidates = vec![idx(1), idx(2), idx(3), idx(4)];
        let counts = lead_counts(&pr, DataSource::CommitSyncer, &candidates, 10_000, 11);

        // Placed at 20ms, 100ms, 200ms and the commit-sync prior of 4000ms, so
        // the peer neither source has seen trails all three.
        let lead = |peer| *counts.get(&idx(peer)).unwrap_or(&0);
        assert!(
            lead(2) > lead(1) && lead(1) > lead(3) && lead(3) > lead(4),
            "peers should lead in placed-latency order, got {counts:?}"
        );
    }

    #[test]
    fn transactions_prefer_low_latency_peers_over_a_large_slow_tail() {
        let pr = responsiveness(50);
        let low_latency = [idx(1), idx(2), idx(3), idx(4)];
        for (peer, latency) in [(1, 150), (2, 250), (3, 300), (4, 450)] {
            pr.record_success(DataSource::TransactionSynchronizer, idx(peer), ms(latency));
        }
        for peer in 5..50 {
            pr.record_success(DataSource::TransactionSynchronizer, idx(peer), ms(1_200));
        }

        let candidates: Vec<_> = (1..50).map(idx).collect();
        let counts = lead_counts(
            &pr,
            DataSource::TransactionSynchronizer,
            &candidates,
            10_000,
            1,
        );

        // The four low-latency peers are only 4 of 49 candidates (uniform share
        // 8%); the weighted draw within the window puts one of them first far
        // more often, and a large slow tail cannot dilute the lead.
        let low_leads: usize = low_latency
            .iter()
            .map(|p| *counts.get(p).unwrap_or(&0))
            .sum();
        assert!(
            low_leads as f64 / 10_000.0 > 0.6,
            "low-latency peers should lead most rounds: {low_leads}"
        );
        // The single fastest peer leads far more than any individual slow peer
        // (weight 1/150 against 1/1200 within the shared window).
        let fastest = *counts.get(&idx(1)).unwrap_or(&0);
        let worst_slow = (5..50)
            .map(|p| *counts.get(&idx(p)).unwrap_or(&0))
            .max()
            .unwrap_or(0);
        assert!(
            fastest > 5 * worst_slow,
            "fastest peer {fastest} should dominate any slow peer {worst_slow}"
        );
    }

    #[test]
    fn measured_fast_peer_leads_more_often_than_untried_peers() {
        // The weighted draw favors a peer measured faster than the neutral
        // prior over untried peers in proportion to its weight: 1/200 against
        // 1/250 per untried peer (lead shares ~0.24 against ~0.19).
        let pr = responsiveness(6);
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(200));
        // idx(2)..=idx(5) are untried (neutral prior, 250ms > 200ms).
        let candidates = vec![idx(1), idx(2), idx(3), idx(4), idx(5)];
        let counts = lead_counts(
            &pr,
            DataSource::TransactionSynchronizer,
            &candidates,
            10_000,
            11,
        );
        let measured_leads = *counts.get(&idx(1)).unwrap_or(&0);
        for p in [2u8, 3, 4, 5] {
            let untried_leads = *counts.get(&idx(p)).unwrap_or(&0);
            assert!(
                measured_leads > untried_leads,
                "measured-fast peer ({measured_leads}) should lead more often \
                 than untried peer {p} ({untried_leads})"
            );
        }
    }

    #[test]
    fn peers_beyond_the_selection_window_lead_only_by_exploration() {
        // Peer 12 is ranked last but only slightly slower: drawn by weight
        // alone it would lead about 7.6% of the time. Outside the selection
        // window it leads only through exploration, about 0.4%.
        let pr = responsiveness(13);
        for p in 1..=11u8 {
            pr.record_success(DataSource::TransactionSynchronizer, idx(p), ms(100));
        }
        pr.record_success(DataSource::TransactionSynchronizer, idx(12), ms(110));
        let candidates: Vec<_> = (1..=12).map(idx).collect();
        let counts = lead_counts(
            &pr,
            DataSource::TransactionSynchronizer,
            &candidates,
            10_000,
            5,
        );
        let beyond = *counts.get(&idx(12)).unwrap_or(&0);
        assert!(beyond > 0, "exploration must still put it first sometimes");
        assert!(
            (beyond as f64) / 10_000.0 < 0.02,
            "beyond-window peer should lead only by exploration: {beyond}"
        );
    }

    #[test]
    fn transactions_rank_unknown_peers_ahead_of_known_slow_peers() {
        let pr = responsiveness(6);
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(1_200));
        pr.record_success(DataSource::TransactionSynchronizer, idx(2), ms(1_500));
        // idx(3), idx(4), idx(5) are unknown (neutral prior).

        let candidates = vec![idx(1), idx(2), idx(3), idx(4), idx(5)];
        let unknown = [idx(3), idx(4), idx(5)];
        let counts = lead_counts(
            &pr,
            DataSource::TransactionSynchronizer,
            &candidates,
            10_000,
            3,
        );
        let unknown_leads: usize = unknown.iter().map(|p| *counts.get(p).unwrap_or(&0)).sum();
        // Neutral-prior peers carry far more selection weight than known-slow
        // ones, so an unknown peer leads the large majority of rounds.
        assert!(
            unknown_leads as f64 / 10_000.0 > 0.85,
            "unknown peers should lead most ranked transaction rounds: {unknown_leads}"
        );
    }

    #[test]
    fn last_failed_peer_goes_last_until_it_succeeds() {
        let pr = responsiveness(4);
        // idx(1) has a fast history but its most recent fetch failed;
        // idx(2) is a measured slow-but-healthy peer; idx(3) is untried.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(10));
        pr.record_failure_with_timeout(DataSource::TransactionSynchronizer, idx(1), ms(2_000));
        pr.record_success(DataSource::TransactionSynchronizer, idx(2), ms(1_000));
        let candidates = vec![idx(1), idx(2), idx(3)];

        let trials = 10_000;
        let count_positions = |seed: u64| {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut last = 0usize;
            let mut first = 0usize;
            for _ in 0..trials {
                let mut c = candidates.clone();
                pr.prioritize(DataSource::TransactionSynchronizer, &mut c, &mut rng);
                if c[2] == idx(1) {
                    last += 1;
                }
                if c[0] == idx(1) {
                    first += 1;
                }
            }
            (last, first)
        };

        // Outside the exploration shuffle the failed peer is always last, and
        // only exploration can put it first.
        let (last, first) = count_positions(23);
        assert!(
            last as f64 / trials as f64 > 0.93,
            "failed peer should be pinned last: {last}"
        );
        assert!(
            (first as f64) / (trials as f64) < 0.05,
            "failed peer should lead only via exploration: {first}"
        );

        // A single success clears the failure state: the peer competes in the
        // randomized tiers again and is no longer pinned last.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(10));
        let (last_after, _) = count_positions(29);
        assert!(
            (last_after as f64) / (trials as f64) < 0.8,
            "recovered peer must not stay pinned last: {last_after}"
        );
    }

    #[test]
    fn transient_failure_recovers_within_bounded_successes() {
        let pr = responsiveness(4);
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(20));
        pr.record_failure_with_timeout(DataSource::TransactionSynchronizer, idx(1), ms(2_000));
        let penalized = pr
            .effective_latency_ms(DataSource::TransactionSynchronizer, idx(1))
            .unwrap();
        // A bounded number of good samples brings it back near its fast latency.
        for _ in 0..10 {
            pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(20));
        }
        let recovered = pr
            .effective_latency_ms(DataSource::TransactionSynchronizer, idx(1))
            .unwrap();
        assert!(recovered < penalized);
        assert!(
            recovered < TRANSACTIONS_SYNC_NEUTRAL_LATENCY_MS,
            "recovered to {recovered}"
        );
    }

    #[test]
    fn expected_latency_metric_reports_weighting_improvement() {
        let pr = responsiveness(5);
        // One fast peer among slow ones: the weighted expectation should sit well
        // below the uniform average, the latency the ranking saves.
        pr.record_success(DataSource::TransactionSynchronizer, idx(1), ms(50));
        for p in [2u8, 3, 4] {
            pr.record_success(DataSource::TransactionSynchronizer, idx(p), ms(800));
        }

        let gauge = &pr
            .metrics
            .node_metrics
            .peer_responsiveness_expected_latency_ms;
        let uniform = gauge
            .with_label_values(&[DataSource::TransactionSynchronizer.as_str(), "uniform"])
            .get();
        let weighted = gauge
            .with_label_values(&[DataSource::TransactionSynchronizer.as_str(), "weighted"])
            .get();

        // Uniform is the plain average over measured peers.
        assert!(
            (uniform - (50.0 + 3.0 * 800.0) / 4.0).abs() < 1e-6,
            "uniform {uniform}"
        );
        // Weighting biases toward the fast peer, so the expectation is far lower.
        assert!(
            weighted < uniform,
            "weighted {weighted} should beat uniform {uniform}"
        );
    }

    #[test]
    fn shard_peers_fall_back_to_the_minimum_set_with_too_few_candidates() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 4]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        pr.record_streaming_block_delivery(idx(1), 10, 0);
        pr.record_streaming_block_delivery(idx(2), 20, 0);

        let selection = select_shard_peers_seeded(&pr, &committee, idx(3), 0).unwrap();

        assert_eq!(committee.info_length(), 2);
        assert_eq!(selection.peers, [1, 2].map(idx));
    }

    /// A peer that set its block timestamps to look fastest delivers one shard
    /// fast, then misses one: the penalty replaces its latency and it ranks
    /// behind a peer not measured yet, until its next delivered shard.
    #[test]
    fn missed_shard_peer_ranks_behind_unmeasured_peers() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        pr.record_streaming_block_delivery(idx(1), 1_000, 999);
        for peer in 2..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), 1_000, 1_000 - peer as u64 * 10);
        }
        let selection = select_shard_peers_seeded(&pr, &committee, author, 1).unwrap();
        assert_eq!(selection.peers, [1, 2, 3, 4].map(idx));
        let delivered_by_others = BTreeMap::from([(idx(2), 80), (idx(3), 90), (idx(4), 100)]);
        let mut all_delivered = delivered_by_others.clone();
        all_delivered.insert(idx(1), 50);
        pr.record_shard_deliveries(author, 0, &all_delivered, &[], 1_100);

        pr.record_shard_deliveries(author, 0, &delivered_by_others, &[idx(1)], 1_100);

        assert_eq!(pr.shard_delivery(idx(1), author), (Some(1_100.0), true));
        let selection = select_shard_peers_seeded(&pr, &committee, author, 2).unwrap();
        assert_eq!(selection.peers, [2, 3, 4, 5].map(idx));

        pr.record_shard_deliveries(author, 0, &all_delivered, &[], 1_100);

        let selection = select_shard_peers_seeded(&pr, &committee, author, 3).unwrap();
        assert_eq!(selection.peers, [2, 3, 4, 1].map(idx));
    }

    /// Peers 1 to 3 are asked at round 10 and peer 5 at round 12; each is
    /// expected to send only for blocks more than `SHARD_REQUEST_MARGIN_ROUNDS`
    /// above.
    #[test]
    fn shard_peers_expected_to_send_exclude_recently_asked_ones() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }
        select_shard_peers_seeded(&pr, &committee, author, 10).unwrap();
        pr.record_shard_deliveries(author, 0, &BTreeMap::from([(idx(5), 10)]), &[], 1_000);

        let selection = select_shard_peers_seeded(&pr, &committee, author, 12).unwrap();

        assert_eq!(selection.peers, [5, 1, 2, 3].map(idx));
        assert!(
            pr.shard_peers_expected_to_send(author, 10 + SHARD_REQUEST_MARGIN_ROUNDS)
                .is_empty()
        );
        assert_eq!(
            pr.shard_peers_expected_to_send(author, 11 + SHARD_REQUEST_MARGIN_ROUNDS),
            [1, 2, 3].map(idx)
        );
        assert_eq!(
            pr.shard_peers_expected_to_send(author, 13 + SHARD_REQUEST_MARGIN_ROUNDS),
            [1, 2, 3, 5].map(idx)
        );
    }

    /// Peers are asked as of the author's highest recorded payload round when
    /// it is ahead of the round the caller passes, and peers already asked keep
    /// their round.
    #[test]
    fn shard_peers_are_asked_as_of_the_highest_payload_round() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }
        select_shard_peers_seeded(&pr, &committee, author, 10).unwrap();
        pr.record_payload_round(author, 20);
        pr.record_payload_round(author, 15);
        pr.record_shard_deliveries(author, 0, &BTreeMap::from([(idx(5), 10)]), &[], 1_000);

        // Peer 5 is newly asked, as of round 20.
        select_shard_peers_seeded(&pr, &committee, author, 10).unwrap();

        assert_eq!(
            pr.shard_peers_expected_to_send(author, 20 + SHARD_REQUEST_MARGIN_ROUNDS),
            [1, 2, 3].map(idx)
        );
        assert_eq!(
            pr.shard_peers_expected_to_send(author, 21 + SHARD_REQUEST_MARGIN_ROUNDS),
            [1, 2, 3, 5].map(idx)
        );
    }

    #[test]
    fn shard_deliveries_rank_peers_when_the_author_clock_runs_ahead() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), 10, 0);
        }

        pr.record_shard_deliveries(
            author,
            1_000,
            &BTreeMap::from([
                (idx(1), 950),
                (idx(2), 900),
                (idx(3), 970),
                (idx(4), 990),
                (idx(5), 960),
            ]),
            &[],
            2_000,
        );

        let selection = select_shard_peers_seeded(&pr, &committee, author, 1).unwrap();
        assert_eq!(selection.peers, [2, 1, 5, 3].map(idx));
    }

    /// Selects shard peers for `author` with the local node at index 0 and an
    /// rng seeded the same way on every call.
    fn select_shard_peers_seeded(
        pr: &PeerResponsiveness,
        committee: &Committee,
        author: AuthorityIndex,
        round: Round,
    ) -> Option<ShardPeerSelection> {
        pr.select_shard_peers(
            committee,
            idx(0),
            author,
            round,
            &mut StdRng::seed_from_u64(0),
        )
    }

    /// Selects shard peers for author 6 among peers 1 to 5 until peer 5, the
    /// only unselected candidate, is explored. Returns the author round it was
    /// picked at.
    fn explore_peer_5(pr: &PeerResponsiveness, committee: &Committee, rng: &mut StdRng) -> Round {
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }
        (1..1_000)
            .find(|round| {
                let selection = pr
                    .select_shard_peers(committee, idx(0), idx(6), *round, rng)
                    .unwrap();
                selection.peers.contains(&idx(5))
            })
            .unwrap()
    }

    /// The explored peer is ranked in place of the last-ranked selected peer for
    /// `MAX_SHARD_EXPLORATION_ROUNDS - 1` more rounds, and its pick is dropped
    /// at the cap.
    #[test]
    fn explored_shard_peer_is_kept_until_the_round_cap() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        let mut rng = StdRng::seed_from_u64(0);
        let explored_round = explore_peer_5(&pr, &committee, &mut rng);

        for round in explored_round + 1..explored_round + MAX_SHARD_EXPLORATION_ROUNDS {
            let selection = pr
                .select_shard_peers(&committee, idx(0), author, round, &mut rng)
                .unwrap();
            assert_eq!(selection.peers, [1, 2, 3, 5].map(idx));
        }
        pr.select_shard_peers(
            &committee,
            idx(0),
            author,
            explored_round + MAX_SHARD_EXPLORATION_ROUNDS,
            &mut rng,
        )
        .unwrap();

        assert_ne!(
            pr.shards.lock().asked[author.value()].explored,
            Some((idx(5), explored_round))
        );
    }

    /// The explored peer's pick ends once its missed shard is recorded, and
    /// stays while its missed shard is not recorded because its block bundle
    /// was rejected.
    #[rstest]
    #[case::missed_shard_recorded(false)]
    #[case::bundle_rejected(true)]
    fn explored_shard_peer_is_dropped_only_once_recorded(#[case] bundle_rejected: bool) {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        let mut rng = StdRng::seed_from_u64(0);
        explore_peer_5(&pr, &committee, &mut rng);
        if bundle_rejected {
            pr.record_rejected_bundle(idx(5), 0);
        }

        pr.record_shard_deliveries(author, 0, &BTreeMap::new(), &[idx(5)], 1_000);

        assert_eq!(
            pr.shards.lock().asked[author.value()].explored.is_some(),
            bundle_rejected
        );
    }

    #[test]
    fn shard_peer_whose_block_stream_ended_is_not_selected() {
        let (committee, _) = starfish_config::local_committee_and_keys(0, vec![1; 7]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        let author = idx(6);
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }
        pr.record_shard_deliveries(author, 0, &BTreeMap::from([(idx(1), 10)]), &[], 1_000);

        pr.clear_streaming_block_delivery(idx(1));

        let selection = select_shard_peers_seeded(&pr, &committee, author, 1).unwrap();
        assert_eq!(selection.peers, [2, 3, 4, 5].map(idx));
    }

    /// Candidates in latency order have stakes 100, 1, 1, 1, 100: peers 1 to 3
    /// meet both thresholds, but without peer 1 only all five do.
    #[test]
    fn shard_peers_survive_losing_their_highest_stake_peer() {
        let (committee, _) =
            starfish_config::local_committee_and_keys(0, vec![1, 100, 1, 1, 1, 100, 1]);
        let pr = PeerResponsiveness::new(&committee, test_metrics());
        for peer in 1..=5u8 {
            pr.record_streaming_block_delivery(idx(peer), peer as u64 * 10, 0);
        }

        let selection = select_shard_peers_seeded(&pr, &committee, idx(6), 1).unwrap();

        assert_eq!(selection.peers, [1, 2, 3, 4, 5].map(idx));
    }

    /// A missing peer is not penalized when its block bundle was rejected from
    /// a delivery window before the payload was complete onwards.
    #[test]
    fn missing_peer_whose_bundle_was_rejected_is_not_penalized() {
        let pr = responsiveness(7);
        let author = idx(6);
        // The payload was complete at 2_100, so the window ended at 3_100.
        pr.record_rejected_bundle(idx(1), 1_100);
        pr.record_rejected_bundle(idx(2), 1_099);

        pr.record_shard_deliveries(
            author,
            0,
            &BTreeMap::new(),
            &[idx(1), idx(2), idx(3)],
            3_100,
        );

        assert_eq!(pr.shard_delivery(idx(1), author), (None, false));
        assert_eq!(pr.shard_delivery(idx(2), author), (Some(3_100.0), true));
        assert_eq!(pr.shard_delivery(idx(3), author), (Some(3_100.0), true));
    }
}
