// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use fastcrypto::{hash::MultisetHash, traits::ToFromBytes};
use futures::{
    TryStreamExt,
    future::{AbortHandle, join_all},
};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use iota_config::{
    genesis::Genesis,
    object_storage_config::{ObjectStoreConfig, ObjectStoreType},
};
use iota_core::{
    authority::{AuthorityStore, authority_store_tables::AuthorityPerpetualTables},
    authority_client::{NetworkAuthorityClient, validator::ValidatorAPI},
    checkpoints::CheckpointStore,
    epoch::committee_store::CommitteeStore,
    execution_cache::build_execution_cache_from_env,
    rpc_indexes::{
        live_scan::RpcIndexesRestorer,
        schema::{IndexGroup, RPC_INDEXES_DIR},
    },
    storage::RocksDbStore,
};
use iota_data_ingestion_core::history::reader::{
    HistoricalReader, HistoricalReaderConfig, make_blob_iterator_for_range,
};
use iota_multiaddr::Multiaddr;
use iota_network::default_iota_network_config;
use iota_sdk::{IotaClient, IotaClientBuilder};
use iota_sdk_types::{
    CheckpointCommitment, CheckpointContentsDigest, CheckpointSummary, ObjectDigest, ObjectId,
    Owner, TransactionDigest, Version,
};
use iota_snapshot::{
    LiveObjectDigestMismatch, VerifiedEpochInfo,
    progress::{ProgressTicker, ProgressUnit, make_multi_progress, println_or_log},
    reader::{StateAccumulatorSender, StateSnapshotReaderV1},
    restore::RestoreWithIndexes,
    setup_db_state,
};
use iota_storage::object_store::{
    ObjectStoreGetExt,
    http::HttpDownloaderBuilder,
    util::{SUCCESS_MARKER, get_path},
};
use iota_types::{
    base_types::*,
    committee::QUORUM_THRESHOLD,
    crypto::AuthorityPublicKeyBytes,
    digests::ChainIdentifier,
    global_state_hash::GlobalStateHash,
    messages_checkpoint::{ECMHLiveObjectSetDigest, VerifiedCheckpoint},
    messages_grpc::{
        LayoutGenerationOption, ObjectInfoRequest, ObjectInfoRequestKind, ObjectInfoResponse,
        TransactionInfoRequest, TransactionStatus,
    },
    object::MoveStructExt,
    storage::WriteStore,
};
use itertools::Itertools;
use prometheus_filtered::Registry;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

pub mod commands;
pub mod db_tool;

use crate::db_tool::{historic_db_path, perpetual_options};
pub mod fire_drill;
pub mod genesis_ceremony;
pub mod genesis_inspector;

#[derive(
    Clone, Serialize, Deserialize, Debug, PartialEq, Copy, PartialOrd, Ord, Eq, ValueEnum, Default,
)]
pub enum SnapshotVerifyMode {
    /// verification of both db state and downloaded checkpoints are skipped.
    /// This is the fastest mode, but is unsafe, and thus should only be used
    /// if you fully trust the source for both the snapshot and the checkpoint
    /// archive.
    None,
    /// verify snapshot state during download, but no post-restore db
    /// verification. Checkpoint verification is performed.
    #[default]
    Normal,
    /// In ADDITION to the behavior of `--verify normal`, verify db state
    /// post-restore against the end of epoch state root commitment.
    Strict,
}

// Make clients for fetching relevant data (objects, transactions, checkpoints)
// from the current committee members.
async fn make_clients(
    iota_client: &Arc<IotaClient>,
) -> Result<BTreeMap<AuthorityName, (Multiaddr, NetworkAuthorityClient)>> {
    let mut net_config = default_iota_network_config();
    net_config.connect_timeout = Some(Duration::from_secs(5));
    let mut authority_clients = BTreeMap::new();

    let state = iota_client
        .governance_api()
        .get_latest_iota_system_state()
        .await?;

    for committee_member in state.iter_committee_members() {
        let net_addr = Multiaddr::try_from(committee_member.net_address.clone())
            .unwrap()
            .rewrite_http_to_https();
        let tls_config = iota_tls::create_rustls_client_config(
            iota_types::crypto::network_pubkey_from_bytes(&committee_member.network_pubkey_bytes)?,
            iota_tls::IOTA_VALIDATOR_SERVER_NAME.to_string(),
            None,
        );
        let channel = net_config
            .connect_lazy(&net_addr, tls_config)
            .map_err(|err| anyhow!(err.to_string()))?;
        let client = NetworkAuthorityClient::new(channel);
        let public_key_bytes =
            AuthorityPublicKeyBytes::from_bytes(&committee_member.authority_pubkey_bytes)?;
        authority_clients.insert(public_key_bytes, (net_addr, client));
    }

    Ok(authority_clients)
}

type ObjectVersionResponses = (Option<Version>, Result<ObjectInfoResponse>, f64);
pub struct ObjectData {
    requested_id: ObjectId,
    responses: Vec<(AuthorityName, Multiaddr, ObjectVersionResponses)>,
}

trait OptionDebug<T> {
    fn opt_debug(&self, def_str: &str) -> String;
}

impl<T> OptionDebug<T> for Option<T>
where
    T: std::fmt::Debug,
{
    fn opt_debug(&self, def_str: &str) -> String {
        match self {
            None => def_str.to_string(),
            Some(t) => format!("{t:?}"),
        }
    }
}

#[expect(clippy::type_complexity)]
pub struct GroupedObjectOutput {
    pub grouped_results: BTreeMap<
        Option<(
            Option<Version>,
            ObjectDigest,
            TransactionDigest,
            Owner,
            Option<TransactionDigest>,
        )>,
        Vec<AuthorityName>,
    >,
    pub voting_power: Vec<(
        Option<(
            Option<Version>,
            ObjectDigest,
            TransactionDigest,
            Owner,
            Option<TransactionDigest>,
        )>,
        u64,
    )>,
    pub available_voting_power: u64,
    pub fully_locked: bool,
}

impl GroupedObjectOutput {
    pub fn new(
        object_data: ObjectData,
        committee: Arc<BTreeMap<AuthorityPublicKeyBytes, u64>>,
    ) -> Self {
        let mut grouped_results = BTreeMap::new();
        let mut voting_power = BTreeMap::new();
        let mut available_voting_power = 0;
        for (name, _, (version, resp, _elapsed)) in &object_data.responses {
            let stake = committee.get(name).unwrap();
            let key = match resp {
                Ok(r) => {
                    let obj_digest = r.object.object_ref().digest;
                    let parent_tx_digest = r.object.previous_transaction;
                    let owner = r.object.owner;
                    let lock = r.lock_for_debugging.as_ref().map(|lock| *lock.digest());
                    if lock.is_none() {
                        available_voting_power += stake;
                    }
                    Some((*version, obj_digest, parent_tx_digest, owner, lock))
                }
                Err(_) => None,
            };
            let entry = grouped_results.entry(key).or_insert_with(Vec::new);
            entry.push(*name);
            let entry: &mut u64 = voting_power.entry(key).or_default();
            *entry += stake;
        }
        let voting_power = voting_power
            .into_iter()
            .sorted_by(|(_, v1), (_, v2)| Ord::cmp(v2, v1))
            .collect::<Vec<_>>();
        let mut fully_locked = false;
        if !voting_power.is_empty()
            && voting_power.first().unwrap().1 + available_voting_power < QUORUM_THRESHOLD
        {
            fully_locked = true;
        }
        Self {
            grouped_results,
            voting_power,
            available_voting_power,
            fully_locked,
        }
    }
}

impl std::fmt::Display for GroupedObjectOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "available stake: {}", self.available_voting_power)?;
        writeln!(f, "fully locked: {}", self.fully_locked)?;
        writeln!(f, "{:<100}\n", "-".repeat(100))?;
        for (key, stake) in &self.voting_power {
            let val = self.grouped_results.get(key).unwrap();
            writeln!(f, "total stake: {stake}")?;
            match key {
                Some((_version, obj_digest, parent_tx_digest, owner, lock)) => {
                    let lock = lock.opt_debug("no-known-lock");
                    writeln!(f, "obj ref: {obj_digest}")?;
                    writeln!(f, "parent tx: {parent_tx_digest}")?;
                    writeln!(f, "owner: {owner}")?;
                    writeln!(f, "lock: {lock}")?;
                    for (i, name) in val.iter().enumerate() {
                        writeln!(f, "        {:<4} {:<20}", i, name.concise(),)?;
                    }
                }
                None => {
                    writeln!(f, "ERROR")?;
                    for (i, name) in val.iter().enumerate() {
                        writeln!(f, "        {:<4} {:<20}", i, name.concise(),)?;
                    }
                }
            };
            writeln!(f, "{:<100}\n", "-".repeat(100))?;
        }
        Ok(())
    }
}

struct ConciseObjectOutput(ObjectData);

impl ConciseObjectOutput {
    fn header() -> String {
        format!(
            "{:<20} {:<8} {:<66} {:<45} {}",
            "validator", "version", "digest", "parent_cert", "owner"
        )
    }
}

impl std::fmt::Display for ConciseObjectOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (name, _multi_addr, (version, resp, _time_elapsed)) in &self.0.responses {
            write!(
                f,
                "{:<20} {:<8}",
                format!("{:?}", name.concise()),
                version.opt_debug("-")
            )?;
            match resp {
                Err(_) => writeln!(
                    f,
                    "{:<66} {:<45} {:<51}",
                    "object-fetch-failed", "no-cert-available", "no-owner-available"
                )?,
                Ok(resp) => {
                    let obj_digest = resp.object.object_ref().digest;
                    let parent = resp.object.previous_transaction;
                    let owner = resp.object.owner;
                    write!(f, " {obj_digest:<66} {parent:<45} {owner:<51}")?;
                }
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

struct VerboseObjectOutput(ObjectData);

impl std::fmt::Display for VerboseObjectOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Object: {}", self.0.requested_id)?;

        for (name, multiaddr, (version, resp, timespent)) in &self.0.responses {
            writeln!(f, "validator: {:?}, addr: {:?}", name.concise(), multiaddr)?;
            writeln!(
                f,
                "-- version: {} ({:.3}s)",
                version.opt_debug("<version not available>"),
                timespent,
            )?;

            match resp {
                Err(e) => writeln!(f, "Error fetching object: {e}")?,
                Ok(resp) => {
                    writeln!(f, "  -- object digest: {}", resp.object.object_ref().digest)?;
                    if resp.object.is_package() {
                        writeln!(f, "  -- object: <Move Package>")?;
                    } else if let Some(layout) = &resp.layout {
                        writeln!(
                            f,
                            "  -- object: Move Object: {}",
                            resp.object
                                .data
                                .as_opt_struct()
                                .unwrap()
                                .to_move_struct(layout)
                                .unwrap()
                        )?;
                    }
                    writeln!(f, "  -- owner: {}", resp.object.owner)?;
                    writeln!(
                        f,
                        "  -- locked by: {}",
                        resp.lock_for_debugging.opt_debug("<not locked>")
                    )?;
                }
            }
        }
        Ok(())
    }
}

pub async fn get_object(
    obj_id: ObjectId,
    version: Option<u64>,
    validator: Option<AuthorityName>,
    clients: Arc<BTreeMap<AuthorityName, (Multiaddr, NetworkAuthorityClient)>>,
) -> Result<ObjectData> {
    let responses = join_all(
        clients
            .iter()
            .filter(|(name, _)| {
                if let Some(v) = validator {
                    v == **name
                } else {
                    true
                }
            })
            .map(|(name, (address, client))| async {
                let object_version = get_object_impl(client, obj_id, version).await;
                (*name, address.clone(), object_version)
            }),
    )
    .await;

    Ok(ObjectData {
        requested_id: obj_id,
        responses,
    })
}

pub async fn get_transaction_block(
    tx_digest: TransactionDigest,
    show_input_tx: bool,
    fullnode_rpc: String,
) -> Result<String> {
    let iota_client = Arc::new(IotaClientBuilder::default().build(fullnode_rpc).await?);
    let clients = make_clients(&iota_client).await?;
    let timer = Instant::now();
    let responses = join_all(clients.iter().map(|(name, (address, client))| async {
        let result = client
            .handle_transaction_info_request(TransactionInfoRequest {
                transaction_digest: tx_digest,
            })
            .await;
        (
            *name,
            address.clone(),
            result,
            timer.elapsed().as_secs_f64(),
        )
    }))
    .await;

    // Grab one validator that return Some(TransactionInfoResponse)
    let validator_aware_of_tx = responses.iter().find(|r| r.2.is_ok());

    let responses = responses
        .iter()
        .map(|r| {
            let key =
                r.2.as_ref()
                    .map(|ok_result| match &ok_result.status {
                        TransactionStatus::Signed(_) => None,
                        TransactionStatus::Executed(_, effects, _) => Some(effects.digest()),
                    })
                    .ok();
            let err = r.2.as_ref().err();
            (key, err, r)
        })
        .sorted_by(|(k1, err1, _), (k2, err2, _)| {
            Ord::cmp(k1, k2).then_with(|| Ord::cmp(err1, err2))
        })
        .chunk_by(|(_, _err, r)| {
            r.2.as_ref().map(|ok_result| match &ok_result.status {
                TransactionStatus::Signed(_) => None,
                TransactionStatus::Executed(_, effects, _) => Some((
                    ok_result.transaction.transaction(),
                    effects.data(),
                    effects.digest(),
                )),
            })
        });
    let mut s = String::new();
    for (i, (key, group)) in responses.into_iter().enumerate() {
        match key {
            Ok(Some((tx, effects, effects_digest))) => {
                writeln!(
                    &mut s,
                    "#{i:<2} tx_digest: {tx_digest:<68} effects_digest: {effects_digest}",
                )?;
                writeln!(&mut s, "{effects:#?}")?;
                if show_input_tx {
                    writeln!(&mut s, "{tx:#?}")?;
                }
            }
            Ok(None) => {
                writeln!(
                    &mut s,
                    "#{i:<2} tx_digest: {tx_digest:<68?} Signed but not executed"
                )?;
                if show_input_tx {
                    // In this case, we expect at least one validator knows about this tx
                    let validator_aware_of_tx = validator_aware_of_tx.unwrap();
                    let client = &clients.get(&validator_aware_of_tx.0).unwrap().1;
                    let tx_info = client.handle_transaction_info_request(TransactionInfoRequest {
                        transaction_digest: tx_digest,
                    }).await.unwrap_or_else(|e| panic!("Validator {:?} should have known about tx_digest: {:?}, got error: {:?}", validator_aware_of_tx.0, tx_digest, e));
                    writeln!(&mut s, "{tx_info:#?}")?;
                }
            }
            other => {
                writeln!(&mut s, "#{i:<2} {other:#?}")?;
            }
        }
        for (j, (_, _, res)) in group.enumerate() {
            writeln!(
                &mut s,
                "        {:<4} {:<20} {:<56} ({:.3}s)",
                j,
                res.0.concise(),
                format!("{}", res.1),
                res.3
            )?;
        }
        writeln!(&mut s, "{:<100}\n", "-".repeat(100))?;
    }
    Ok(s)
}

async fn get_object_impl(
    client: &NetworkAuthorityClient,
    id: ObjectId,
    version: Option<u64>,
) -> (Option<Version>, Result<ObjectInfoResponse>, f64) {
    let start = Instant::now();
    let resp = client
        .handle_object_info_request(ObjectInfoRequest {
            object_id: id,
            generate_layout: LayoutGenerationOption::Generate,
            request_kind: match version {
                None => ObjectInfoRequestKind::LatestObjectInfo,
                Some(v) => ObjectInfoRequestKind::PastObjectInfoDebug(Version::from_u64(v)),
            },
        })
        .await
        .map_err(anyhow::Error::from);
    let elapsed = start.elapsed().as_secs_f64();

    let resp_version = resp.as_ref().ok().map(|r| r.object.version());
    (resp_version, resp, elapsed)
}

pub(crate) fn make_anemo_config() -> anemo_cli::Config {
    use iota_network::{discovery::*, state_sync::*};

    // TODO: implement `ServiceInfo` generation in anemo-build and use here.
    anemo_cli::Config::new()
        // IOTA discovery
        .add_service(
            "Discovery",
            anemo_cli::ServiceInfo::new().add_method(
                "GetKnownPeersV2",
                anemo_cli::ron_method!(DiscoveryClient, get_known_peers_v2, ()),
            ),
        )
        // IOTA state sync
        .add_service(
            "StateSync",
            anemo_cli::ServiceInfo::new()
                .add_method(
                    "PushCheckpointSummary",
                    anemo_cli::ron_method!(
                        StateSyncClient,
                        push_checkpoint_summary,
                        iota_types::messages_checkpoint::CertifiedCheckpointSummary
                    ),
                )
                .add_method(
                    "GetCheckpointSummary",
                    anemo_cli::ron_method!(
                        StateSyncClient,
                        get_checkpoint_summary,
                        GetCheckpointSummaryRequest
                    ),
                )
                .add_method(
                    "GetCheckpointContents",
                    anemo_cli::ron_method!(
                        StateSyncClient,
                        get_checkpoint_contents,
                        CheckpointContentsDigest
                    ),
                )
                .add_method(
                    "GetCheckpointAvailability",
                    anemo_cli::ron_method!(StateSyncClient, get_checkpoint_availability, ()),
                ),
        )
}

/// Insert the genesis checkpoint if the store doesn't hold it yet.
fn insert_genesis_checkpoint(
    checkpoint_store: &CheckpointStore,
    genesis: &Genesis,
) -> Result<(), anyhow::Error> {
    // Looked up by sequence number, like
    // `CheckpointStore::insert_genesis_checkpoint` does: a lookup by digest
    // finds nothing once the genesis epoch has expired.
    if checkpoint_store
        .get_checkpoint_by_sequence_number(0)?
        .is_none_or(|stored| stored.digest() != genesis.checkpoint().digest())
    {
        checkpoint_store.insert_checkpoint_contents(
            &genesis.checkpoint(),
            genesis.checkpoint_contents().clone(),
        )?;
        checkpoint_store.insert_verified_checkpoint(&genesis.checkpoint())?;
        checkpoint_store.update_highest_synced_checkpoint(&genesis.checkpoint())?;
    }
    Ok(())
}

/// Set all four checkpoint watermarks to the restore checkpoint.
///
/// SAFETY: they must be set together so the executor starts from
/// `highest_executed + 1` and never tries to access checkpoint contents in
/// the restored (summary-only) range.
fn set_restore_watermarks(
    checkpoint_store: &CheckpointStore,
    checkpoint: &VerifiedCheckpoint,
) -> Result<(), anyhow::Error> {
    checkpoint_store.update_highest_verified_checkpoint(checkpoint)?;
    // The checkpoint store marks a checkpoint synced only after the ones
    // below it, whose contents the restored range does not hold. Set the
    // watermark directly, forwards only like the other three.
    if checkpoint_store.get_highest_synced_checkpoint_seq_number()?
        < Some(checkpoint.sequence_number())
    {
        checkpoint_store.set_highest_synced_checkpoint_subtle(checkpoint)?;
    }
    checkpoint_store.update_highest_executed_checkpoint(checkpoint)?;
    checkpoint_store.update_highest_pruned_checkpoint(checkpoint)?;
    Ok(())
}

/// Backfill **every** checkpoint summary up to the node's highest synced
/// checkpoint from the checkpoint archive at `ingestion_url`, into an existing
/// (stopped) node's checkpoint store at `node_db_path`.
///
/// A node restored from a formal snapshot holds only the end-of-epoch
/// summaries; this fills in every intermediate one so the node holds the
/// complete header chain from genesis (e.g. to serve historical checkpoint
/// queries, or to be a full summary source for syncing peers). It only inserts
/// summaries below the node's existing watermarks — it never moves a watermark,
/// so the node's synced/executed/pruned state is untouched.
///
/// Summaries are taken as-is from `ingestion_url` without chain verification,
/// so the checkpoint archive is trusted to serve this node's own chain.
pub(crate) async fn backfill_checkpoint_summaries(
    node_db_path: &Path,
    ingestion_url: String,
    num_parallel_downloads: NonZeroUsize,
    disable_progress_bar: bool,
) -> anyhow::Result<()> {
    let m = &make_multi_progress(disable_progress_bar);

    // Open the stopped node's existing stores in place. The committee store
    // already holds the genesis committee (from restore/sync), so it is opened
    // without re-supplying one.
    AuthorityPerpetualTables::ensure_per_epoch_layout(&node_db_path.join("store"))?;
    let (perpetual_db, historic_objects, historic_ledger, epoch_markers) =
        AuthorityPerpetualTables::open_with_historic_objects(
            &node_db_path.join("store"),
            perpetual_options(node_db_path),
        )?;
    let committee_store = Arc::new(CommitteeStore::open(node_db_path.join("epochs"), None)?);
    let checkpoint_store = CheckpointStore::new_with_historic_db_path(
        &node_db_path.join("checkpoints"),
        &historic_db_path(node_db_path),
    );
    let store = AuthorityStore::open_no_genesis(
        Arc::new(perpetual_db),
        Arc::new(historic_objects),
        Arc::new(historic_ledger),
        Arc::new(epoch_markers),
        false,
        &Registry::default(),
    )?;
    let cache_traits = build_execution_cache_from_env(&Registry::default(), &store);
    let state_sync_store =
        &RocksDbStore::new(cache_traits, committee_store, checkpoint_store.clone());

    let highest_synced = checkpoint_store
        .get_highest_synced_checkpoint_seq_number()?
        .ok_or_else(|| {
            anyhow!("checkpoint store at {node_db_path:?} is empty; restore the node first")
        })?;

    if highest_synced == 0 {
        println_or_log(
            m,
            "Nothing to backfill: the node has only the genesis checkpoint.",
        )?;
        return Ok(());
    }

    // Read the checkpoint archive through the HistoricalReader — the batched,
    // MANIFEST-indexed layout the archive is actually written in.
    let reader = HistoricalReader::new(HistoricalReaderConfig {
        remote_store_config: checkpoint_archive_object_store_config(&ingestion_url),
        download_concurrency: num_parallel_downloads,
    })?;
    reader.sync_manifest_once().await?;

    // The archive is contiguous from genesis but trails the tip, so it may not
    // yet reach the node's highest synced checkpoint. Fill up to what it has.
    let archive_latest = reader.latest_available_checkpoint().await?;
    let target = highest_synced.min(archive_latest);
    if archive_latest < highest_synced {
        println_or_log(
            m,
            format!(
                "Checkpoint archive only reaches checkpoint {archive_latest}; filling summaries up to \
             there (the node is synced to {highest_synced}). Re-run once the archive catches up."
            ),
        )?;
    }
    if target == 0 {
        println_or_log(
            m,
            "Nothing to backfill: the checkpoint archive has nothing past genesis.",
        )?;
        return Ok(());
    }

    // Download the batch files covering `[1, target]` once each and insert every
    // checkpoint's summary; genesis (0) is the chain root and already present.
    // This fills in the missing historical summaries below the node's watermarks
    // without moving any of them.
    let range = 1..target + 1;
    let counter = Arc::new(AtomicU64::new(0));
    let ticker = ProgressTicker::spawn(
        m.add(
            ProgressBar::new(target).with_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] {wide_bar} Backfilling checkpoint summaries: {pos}/{len} \
                     ({per_sec}, ETA {eta})",
                )
                .unwrap(),
            ),
        ),
        "Backfilling checkpoint summaries",
        ProgressUnit::Count("checkpoints"),
        Some(counter.clone()),
    );

    let mut blobs = reader.stream_blobs_for_range(range.clone()).await?;
    while let Some(blob) = blobs.try_next().await? {
        for checkpoint in make_blob_iterator_for_range(blob, range.clone())? {
            state_sync_store
                .try_insert_checkpoint(&VerifiedCheckpoint::new_unchecked(
                    checkpoint.checkpoint_summary,
                ))
                .map_err(|e| anyhow!("Failed to insert checkpoint summary: {e}"))?;
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
    ticker.finish_with_message("Checkpoint summary backfill is complete");
    println_or_log(
        m,
        format!("Successfully backfilled checkpoint summaries up to checkpoint {target}"),
    )?;
    Ok(())
}

/// Build an [`ObjectStoreConfig`] for a checkpoint archive URL: a local
/// `file://` directory, or otherwise a public (unsigned) S3-compatible endpoint.
fn checkpoint_archive_object_store_config(url: &str) -> ObjectStoreConfig {
    if let Some(dir) = url.strip_prefix("file://") {
        ObjectStoreConfig {
            object_store: Some(ObjectStoreType::File),
            directory: Some(PathBuf::from(dir)),
            ..Default::default()
        }
    } else {
        ObjectStoreConfig {
            object_store: Some(ObjectStoreType::S3),
            object_store_connection_limit: 20,
            aws_endpoint: Some(url.to_string()),
            aws_virtual_hosted_style_request: true,
            no_sign_request: true,
            ..Default::default()
        }
    }
}

/// Seed the checkpoint store from the snapshot's chain-verified EPOCH_INFO —
/// the archive-free default of the formal restore: the genesis checkpoint
/// plus every epoch's certified closing summary, with the committees handed
/// to the committee store.
fn sync_summaries_from_epoch_info(
    checkpoint_store: &CheckpointStore,
    committee_store: &CommitteeStore,
    genesis: &Genesis,
    verified: &VerifiedEpochInfo,
    epoch: EpochId,
) -> Result<(), anyhow::Error> {
    anyhow::ensure!(
        verified.entries().len() as u64 == epoch + 1,
        "EPOCH_INFO covers {} epochs but the restore targets the end of epoch {epoch}",
        verified.entries().len(),
    );

    insert_genesis_checkpoint(checkpoint_store, genesis)?;

    // `committees()[i + 1]` is the committee that entry `i`'s
    // `end_of_epoch_data` handed forward.
    for (entry, next_committee) in verified.entries().iter().zip(&verified.committees()[1..]) {
        committee_store.insert_new_committee(next_committee)?;
        checkpoint_store.insert_verified_checkpoint(&VerifiedCheckpoint::new_unchecked(
            entry.last_checkpoint_summary.clone(),
        ))?;
    }

    let last_checkpoint = VerifiedCheckpoint::new_unchecked(
        verified
            .entries()
            .last()
            .expect("length checked above")
            .last_checkpoint_summary
            .clone(),
    );
    set_restore_watermarks(checkpoint_store, &last_checkpoint)?;
    Ok(())
}

pub async fn get_latest_available_epoch(
    snapshot_store_config: &ObjectStoreConfig,
) -> Result<u64, anyhow::Error> {
    // Thin wrapper over the snapshot library; keeps the existing CLI API.
    iota_snapshot::reader::latest_available_epoch(snapshot_store_config).await
}

pub async fn check_completed_snapshot(
    snapshot_store_config: &ObjectStoreConfig,
    epoch: EpochId,
) -> Result<(), anyhow::Error> {
    let success_marker = format!("epoch_{epoch}/{SUCCESS_MARKER}");
    let remote_object_store = if snapshot_store_config.no_sign_request {
        snapshot_store_config.make_http()?
    } else {
        snapshot_store_config.make().map(Arc::new)?
    };
    if remote_object_store
        .exists(&get_path(success_marker.as_str()))
        .await?
    {
        Ok(())
    } else {
        bail!(
            "missing success marker at {}/{}",
            snapshot_store_config.bucket.as_ref().unwrap_or(
                &snapshot_store_config
                    .clone()
                    .aws_endpoint
                    .unwrap_or("unknown_bucket".to_string())
            ),
            success_marker
        )
    }
}

/// Opens the restore target of a formal snapshot restore into the staging
/// directory `path`, for `num_parallel_inserts` inserts at once. Unless
/// `skip_rpc_indexes`, also returns the RPC indexes restorer that the target
/// writes to. Blocks its thread.
fn open_restore_target(
    path: &Path,
    perpetual_db: Arc<AuthorityPerpetualTables>,
    num_parallel_inserts: NonZeroUsize,
    skip_rpc_indexes: bool,
) -> Result<(RestoreWithIndexes, Option<Arc<RpcIndexesRestorer>>)> {
    // Both groups, because a restore cannot know which of them the node will
    // enable later.
    let rpc_indexes = (!skip_rpc_indexes)
        .then(|| {
            RpcIndexesRestorer::open(
                path.join(RPC_INDEXES_DIR),
                BTreeSet::from([IndexGroup::JsonRpc, IndexGroup::Grpc]),
                num_parallel_inserts,
            )
        })
        .transpose()?
        .map(Arc::new);
    let restore_target =
        RestoreWithIndexes::new(perpetual_db, rpc_indexes.clone(), num_parallel_inserts);
    Ok((restore_target, rpc_indexes))
}

/// The name of the file in the staging directory that records which snapshot
/// the staging directory is restored from.
const RESTORE_SOURCE_FILE: &str = "restore_source";

/// The snapshot a staging directory is restored from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestoreSource {
    epoch: EpochId,
    /// The sha3 digest at the end of the snapshot's MANIFEST file.
    manifest_digest: [u8; 32],
}

/// The snapshot that the staging directory `staging` is restored from, or
/// `None` if it does not record one that can be read.
fn read_restore_source(staging: &Path) -> Option<RestoreSource> {
    let contents = fs::read_to_string(staging.join(RESTORE_SOURCE_FILE)).ok()?;
    let (epoch, manifest_digest) = contents.trim().split_once(' ')?;
    Some(RestoreSource {
        epoch: epoch.parse().ok()?,
        manifest_digest: hex::decode(manifest_digest).ok()?.try_into().ok()?,
    })
}

/// Records in the staging directory `staging` that it is restored from
/// `source`. The record is replaced as a whole, also if the process stops
/// while it is written.
fn write_restore_source(staging: &Path, source: &RestoreSource) -> Result<()> {
    let path = staging.join(RESTORE_SOURCE_FILE);
    let temp_path = staging.join(format!("{RESTORE_SOURCE_FILE}.tmp"));
    let write = || -> std::io::Result<()> {
        let mut file = fs::File::create(&temp_path)?;
        std::io::Write::write_all(
            &mut file,
            format!("{} {}\n", source.epoch, hex::encode(source.manifest_digest)).as_bytes(),
        )?;
        file.sync_all()?;
        fs::rename(&temp_path, &path)
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

/// Removes the staging directory `staging` if it exists, telling why with
/// `reason`. The record of its snapshot goes first, so that a removal that is
/// interrupted leaves nothing that a later restore would continue from.
fn remove_staging(staging: &Path, reason: &str, m: &MultiProgress) -> Result<()> {
    if !staging.exists() {
        return Ok(());
    }
    // A previous run's staging directory holds a whole restored database, so
    // removing it can take a while.
    println_or_log(
        m,
        format!(
            "Removing the previous staging directory at {}, {reason}",
            staging.display()
        ),
    )?;
    let record = staging.join(RESTORE_SOURCE_FILE);
    match fs::remove_file(&record) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(
                anyhow::Error::new(e).context(format!("failed to remove {}", record.display()))
            );
        }
    }
    fs::remove_dir_all(staging).with_context(|| format!("failed to remove {}", staging.display()))
}

/// Removes the staging directory `staging` and the downloaded files in
/// `snapshot_dir`, for a restore that starts over.
fn start_over(staging: &Path, snapshot_dir: &Path, m: &MultiProgress) -> Result<()> {
    remove_staging(staging, "--no-resume is set", m)?;
    if snapshot_dir.exists() {
        fs::remove_dir_all(snapshot_dir)
            .with_context(|| format!("failed to remove {}", snapshot_dir.display()))?;
    }
    Ok(())
}

/// The interrupted restore in `staging` that a restore of `epoch` continues
/// from. There is none if `staging` records no snapshot or a snapshot of
/// another epoch; then returns why, to pass to [`remove_interrupted_restore`].
fn interrupted_restore_of_epoch(staging: &Path, epoch: EpochId) -> Result<RestoreSource, String> {
    match read_restore_source(staging) {
        Some(previous) if previous.epoch == epoch => Ok(previous),
        Some(previous) => Err(format!(
            "it holds an interrupted restore of epoch {}, the snapshot to restore is of epoch \
             {epoch}",
            previous.epoch
        )),
        None => Err("it records no snapshot that its restore could continue from".to_string()),
    }
}

/// Removes the staging directory `staging`, telling why with `reason`, and
/// the files that `snapshot_dir` holds for epochs other than `epoch`. The
/// snapshot reader already started over in the directory of `epoch`.
fn remove_interrupted_restore(
    staging: &Path,
    snapshot_dir: &Path,
    epoch: EpochId,
    reason: &str,
    m: &MultiProgress,
) -> Result<()> {
    remove_staging(staging, reason, m)?;
    if !snapshot_dir.exists() {
        return Ok(());
    }
    let epoch_dir = format!("epoch_{epoch}");
    let entries = fs::read_dir(snapshot_dir)
        .with_context(|| format!("failed to read {}", snapshot_dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read {}", snapshot_dir.display()))?;
        if entry.file_name() == epoch_dir.as_str() {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.with_context(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(())
}

/// Passes on `result` of a check of the restored database in `staging`. If
/// the check found that the restored live objects do not match the root state
/// digest, first removes the record of the snapshot from `staging`, so that
/// the next run starts over instead of continuing from that database.
///
/// # Errors
///
/// Returns the error of `result`. If the record cannot be removed, returns an
/// error that starts with the mismatch and then says so.
fn forget_restore_on_digest_mismatch<T>(staging: &Path, result: Result<T>) -> Result<T> {
    let error = match result {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    if error.downcast_ref::<LiveObjectDigestMismatch>().is_none() {
        return Err(error);
    }
    let record = staging.join(RESTORE_SOURCE_FILE);
    match fs::remove_file(&record) {
        Ok(()) => Err(error),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(error),
        Err(e) => Err(anyhow!(
            "{error:#}; failed to remove {}: {e}; run the command again with --no-resume to start \
             over",
            record.display()
        )),
    }
}

/// Checks that the live objects of the snapshot, whose state hash is
/// `root_global_state_hash`, hash to the root state digest that
/// `last_checkpoint`, the last checkpoint of `epoch`, commits to.
///
/// # Errors
///
/// Returns a [`LiveObjectDigestMismatch`] if they do not.
///
/// # Panics
///
/// Panics if `last_checkpoint` is not of `epoch` or commits to no root state
/// digest.
fn check_root_state_hash(
    last_checkpoint: &CheckpointSummary,
    epoch: EpochId,
    root_global_state_hash: &GlobalStateHash,
) -> Result<()> {
    assert_eq!(
        last_checkpoint.epoch, epoch,
        "Expected highest verified checkpoint ({}) to be for epoch {} but was for epoch {}",
        last_checkpoint.sequence_number, epoch, last_checkpoint.epoch
    );
    let commitment = last_checkpoint
        .end_of_epoch_data
        .as_ref()
        .expect("Expected highest verified checkpoint to have end of epoch data")
        .epoch_commitments
        .last()
        .expect(
            "End of epoch has no commitments. This likely means that the epoch \
            you are attempting to restore from does not support end of epoch state \
            digest commitment. If restoring from mainnet, `--epoch` must be > 20, \
            and for testnet, `--epoch` must be > 12.",
        );
    match commitment {
        CheckpointCommitment::EcmhLiveObjectSet {
            digest: consensus_digest,
        } => {
            let local_digest: ECMHLiveObjectSetDigest = root_global_state_hash.digest().into();
            if *consensus_digest != local_digest.digest {
                return Err(LiveObjectDigestMismatch {
                    epoch,
                    expected: *consensus_digest,
                    expected_from: "the commitment of the epoch",
                    local: local_digest.digest,
                    read_from: "the snapshot's reference files",
                }
                .into());
            }
            Ok(())
        }
        _ => unimplemented!("a new CheckpointCommitment variant was added and must be handled"),
    }
}

/// Makes the staging directory `staging` ready for a restore from `current`.
/// Keeps it if it is restored from `previous` and that is `current`; then
/// removes its RPC indexes, which an earlier run left incomplete. Otherwise
/// starts a new one that records `current`. Returns whether it was kept.
fn prepare_staging(
    staging: &Path,
    previous: Option<&RestoreSource>,
    current: &RestoreSource,
    m: &MultiProgress,
) -> Result<bool> {
    if previous == Some(current) && staging.exists() {
        let rpc_indexes_path = staging.join(RPC_INDEXES_DIR);
        if rpc_indexes_path.exists() {
            fs::remove_dir_all(&rpc_indexes_path)
                .with_context(|| format!("failed to remove {}", rpc_indexes_path.display()))?;
        }
        return Ok(true);
    }
    let reason = match previous {
        Some(previous) => format!(
            "the snapshot to restore has a different MANIFEST than the interrupted restore of \
             epoch {}",
            previous.epoch
        ),
        None => "it records no snapshot that its restore could continue from".to_string(),
    };
    remove_staging(staging, &reason, m)?;
    fs::create_dir_all(staging)
        .with_context(|| format!("failed to create {}", staging.display()))?;
    write_restore_source(staging, current)?;
    Ok(false)
}

/// Restores the formal snapshot of `epoch` into `path/live`.
///
/// Unless `no_resume`, a restore of the same snapshot that was interrupted is
/// continued from the files it restored, which it keeps in `path/staging` and
/// `path/snapshot`. A continued restore does not build the RPC indexes; the
/// node builds them on its first start.
pub async fn download_formal_snapshot(
    path: &Path,
    epoch: EpochId,
    genesis: &Path,
    snapshot_store_config: ObjectStoreConfig,
    num_parallel_downloads: NonZeroUsize,
    num_parallel_inserts: NonZeroUsize,
    verify: SnapshotVerifyMode,
    skip_rpc_indexes: bool,
    disable_progress_bar: bool,
    download_retry_timeout: Duration,
    no_resume: bool,
) -> Result<(), anyhow::Error> {
    let m = make_multi_progress(disable_progress_bar);
    println_or_log(
        &m,
        format!(
            "Beginning formal snapshot restore to end of epoch {epoch}, verification mode: \
             {verify:?}",
        ),
    )?;
    let snapshot_dir = path.join("snapshot");
    let path = path.join("staging").to_path_buf();
    if no_resume {
        start_over(&path, &snapshot_dir, &m)?;
    }
    // Otherwise an interrupted restore is removed only after the snapshot
    // passed the chain check below, so that a run against the wrong network
    // keeps it.
    let restore_to_continue = interrupted_restore_of_epoch(&path, epoch);

    println_or_log(&m, format!("Loading genesis from {}", genesis.display()))?;
    let genesis = Genesis::load(genesis)
        .with_context(|| format!("failed to load genesis from {}", genesis.display()))?;
    let genesis_committee = genesis.committee()?;
    let expected_chain_id = ChainIdentifier::from(*genesis.checkpoint().digest());

    // The reader reads the snapshot's MANIFEST and nothing else, so the
    // EPOCH_INFO check below happens before any of the snapshot proper is
    // transferred; the reference and object files come down in `read` at the
    // end of this function.
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(snapshot_dir.to_path_buf()),
        ..Default::default()
    };
    let mut reader = StateSnapshotReaderV1::new(
        epoch,
        &snapshot_store_config,
        &local_store_config,
        num_parallel_downloads,
        m.clone(),
        restore_to_continue.is_ok(), // skip_reset_local_store
    )
    .await?
    .with_download_retry_timeout(download_retry_timeout);

    // Chain-verify the snapshot's EPOCH_INFO up front: every entry's certified
    // closing summary is checked against the committee chain walked from the
    // operator's genesis. It drives the default (archive-free) summary sync and
    // the checkpoint store's epoch seeding, and rejects a wrong-network or
    // tampered snapshot before anything large is downloaded.
    let snapshot_chain_id = reader.chain_id();
    let epoch_info = reader.read_epoch_info().await?;
    // One signature check and one boundary proof per epoch since genesis.
    println_or_log(
        &m,
        format!(
            "Verifying the epoch chain from genesis to the end of epoch {epoch} ({} epochs)",
            epoch_info.entries().len()
        ),
    )?;
    let verified_epoch_info = iota_snapshot::verify_epoch_info_chain(
        epoch_info,
        epoch,
        genesis_committee.clone(),
        genesis.iota_system_object(),
        snapshot_chain_id,
        expected_chain_id,
    )?;

    let source = RestoreSource {
        epoch,
        manifest_digest: reader.manifest_digest(),
    };
    let previous_source = match restore_to_continue {
        Ok(previous) => Some(previous),
        Err(reason) => {
            remove_interrupted_restore(&path, &snapshot_dir, epoch, &reason, &m)?;
            None
        }
    };
    let staging_is_kept = prepare_staging(&path, previous_source.as_ref(), &source, &m)?;

    let (perpetual_db, historic_objects, historic_ledger, epoch_markers) =
        AuthorityPerpetualTables::open_with_historic_objects(
            &path.join("store"),
            perpetual_options(&path),
        )?;
    let perpetual_db = Arc::new(perpetual_db);
    let historic_objects = Arc::new(historic_objects);
    let historic_ledger = Arc::new(historic_ledger);
    let resumed = staging_is_kept && !perpetual_db.database_is_empty()?;
    if resumed {
        println_or_log(
            &m,
            format!(
                "Continuing the restore of epoch {epoch} from {}",
                path.display()
            ),
        )?;
        if !skip_rpc_indexes {
            println_or_log(
                &m,
                "A continued restore does not build the RPC indexes, the node builds them on its \
                 first start",
            )?;
        }
    }

    let committee_store = Arc::new(CommitteeStore::new(
        path.join("epochs"),
        &genesis_committee,
        None,
    ));
    let checkpoint_store = CheckpointStore::new_with_historic_db_path(
        &path.join("checkpoints"),
        &historic_db_path(&path),
    );

    // Seed the end-of-epoch summaries and committees straight from the
    // chain-verified EPOCH_INFO — the restore needs no checkpoint archive. A
    // node that additionally wants the full intermediate summary history can
    // run `iota-tool backfill-checkpoint-summaries` afterwards.
    println_or_log(
        &m,
        format!(
            "Seeding the checkpoint store with {} end-of-epoch summaries and committees",
            verified_epoch_info.entries().len()
        ),
    )?;
    sync_summaries_from_epoch_info(
        &checkpoint_store,
        &committee_store,
        &genesis,
        &verified_epoch_info,
        epoch,
    )?;

    let (restore_target, rpc_indexes) = open_restore_target(
        &path,
        perpetual_db.clone(),
        num_parallel_inserts,
        skip_rpc_indexes || resumed,
    )?;

    let (abort_handle, abort_registration) = AbortHandle::new_pair();

    // TODO if verify is false, we should skip generating these and
    // not pass in a channel to the reader
    let (sender, mut receiver) = mpsc::channel(num_parallel_downloads.get());
    let (accumulation_done_sender, accumulation_done_receiver) = oneshot::channel();

    let snapshot_handle = tokio::spawn(async move {
        let accumulator = Some(StateAccumulatorSender {
            partials: sender,
            completion: accumulation_done_sender,
        });
        reader
            .read_to_db(&restore_target, abort_registration, accumulator)
            .await
            .with_context(|| {
                format!(
                    "failed to read snapshot; running the command again with `--epoch {epoch}` \
                     may continue from the files restored so far"
                )
            })?;

        Ok::<(), anyhow::Error>(())
    });
    // The partial hashes must be drained before the completion signal is
    // awaited: the reader's accumulation tasks block on this bounded channel
    // and only signal completion after the last of them, so awaiting
    // completion first would deadlock the restore.
    let mut root_global_state_hash = GlobalStateHash::default();
    let mut num_live_objects = 0;
    while let Some((partial_hash, num_objects)) = receiver.recv().await {
        num_live_objects += num_objects;
        root_global_state_hash.union(&partial_hash);
    }
    // A dropped completion sender means the restore failed before every
    // partial hash was sent, so the hash accumulated above is incomplete —
    // surface the restore's own error rather than the digest mismatch its
    // partial hash would produce below.
    if accumulation_done_receiver.await.is_err() {
        snapshot_handle
            .await
            .map_err(|error| anyhow!("Snapshot task failed: {error}"))??;
        return Err(anyhow!("Snapshot accumulation did not complete"));
    }

    let last_checkpoint = checkpoint_store
        .get_highest_verified_checkpoint()?
        .expect("Expected nonempty checkpoint store");

    // Perform snapshot state verification
    if verify != SnapshotVerifyMode::None {
        if let Err(error) =
            check_root_state_hash(last_checkpoint.data(), epoch, &root_global_state_hash)
        {
            // Stops the downloads and waits for the read to end, so that
            // nothing writes to the staging directory any more. The read then
            // fails because it was aborted; the mismatch is the error to
            // report.
            abort_handle.abort();
            if let Err(join_error) = snapshot_handle.await {
                if join_error.is_panic() {
                    std::panic::resume_unwind(join_error.into_panic());
                }
            }
            return forget_restore_on_digest_mismatch(&path, Err(error));
        }
        let progress_bar = m.add(
            ProgressBar::new(1).with_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] {wide_bar} Verifying snapshot contents against root state hash ({msg})",
                )
                .expect("the progress template is valid"),
            ),
        );
        progress_bar.finish_with_message("Verification complete");
    } else {
        println_or_log(
            &m,
            "WARNING: Skipping snapshot verification! \
            This is highly discouraged unless you fully trust the source of this snapshot and its contents.
            If this was unintentional, rerun with `--verify` set to `normal` or `strict`.",
        )?;
    }

    snapshot_handle
        .await
        .map_err(|error| anyhow!("Snapshot restore task failed: {error}"))??;

    let setup_result = setup_db_state(
        epoch,
        root_global_state_hash.clone(),
        perpetual_db.clone(),
        checkpoint_store.clone(),
        committee_store,
        verify == SnapshotVerifyMode::Strict,
        num_live_objects,
        m.clone(),
    )
    .await
    .map_err(|error| {
        if error.is::<LiveObjectDigestMismatch>() {
            error
        } else {
            error.context(
                "failed to set up the restored database; if this repeats, run the command again \
                 with --no-resume to start over",
            )
        }
    });
    forget_restore_on_digest_mismatch(&path, setup_result)?;

    // Seed the epoch chain into the staging CheckpointStore unconditionally;
    // every node holds it.
    verified_epoch_info
        .restore_epoch_info(&*checkpoint_store)
        .await?;

    let authority_store = AuthorityStore::open_no_genesis(
        perpetual_db.clone(),
        historic_objects,
        historic_ledger,
        Arc::new(epoch_markers),
        false,
        &Registry::default(),
    )?;
    checkpoint_store.ensure_current_epoch_info(&authority_store)?;

    // Finalized so the node opens it in place instead of re-indexing; this
    // also closes its RocksDB handles before the rename below.
    if let Some(rpc_indexes) = rpc_indexes {
        let rpc_indexes_path = path.join(RPC_INDEXES_DIR);
        Arc::into_inner(rpc_indexes)
            .expect("the snapshot task is awaited, so its restorer handle is gone")
            .finalize(last_checkpoint.sequence_number, &*perpetual_db)
            .await?;
        RpcIndexesRestorer::verify_restored(
            &rpc_indexes_path,
            Some(&historic_db_path(&path)),
            last_checkpoint.sequence_number,
            num_live_objects,
        )
        .await?;
    }

    let new_path = path.parent().unwrap().join("live");
    if new_path.exists() {
        fs::remove_dir_all(new_path.clone())?;
    }
    fs::rename(&path, &new_path)?;
    // Removed only now: until the rename, a run that is interrupted can still
    // continue from the staging directory. The restore is complete, so a
    // failed removal only gets a warning.
    let record = new_path.join(RESTORE_SOURCE_FILE);
    if let Err(e) = fs::remove_file(&record) {
        println_or_log(
            &m,
            format!("WARNING: failed to remove {}: {e}", record.display()),
        )
        .ok();
    }
    if let Err(e) = fs::remove_dir_all(&snapshot_dir) {
        println_or_log(
            &m,
            format!(
                "WARNING: failed to remove the downloaded files in {}: {e}",
                snapshot_dir.display()
            ),
        )
        .ok();
    }
    println!("Successfully restored state from snapshot at end of epoch {epoch}");

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroUsize, sync::Arc};

    use fastcrypto::hash::MultisetHash;
    use iota_core::{
        authority::authority_store_tables::AuthorityPerpetualTables,
        rpc_indexes::schema::RPC_INDEXES_DIR,
    };
    use iota_sdk_types::{
        CheckpointCommitment, CheckpointSummary, Digest, EndOfEpochData, GasCostSummary,
    };
    use iota_snapshot::{
        LiveObjectDigestMismatch, progress::make_multi_progress, restore::Restore,
    };
    use iota_types::{
        committee::EpochId, global_state_hash::GlobalStateHash,
        messages_checkpoint::ECMHLiveObjectSetDigest,
    };

    use super::{
        RESTORE_SOURCE_FILE, RestoreSource, check_root_state_hash,
        forget_restore_on_digest_mismatch, interrupted_restore_of_epoch, open_restore_target,
        prepare_staging, read_restore_source, remove_interrupted_restore, start_over,
        write_restore_source,
    };

    #[test]
    fn a_written_restore_source_is_read_back() {
        let dir = iota_common::tempdir();
        let source = RestoreSource {
            epoch: 210,
            manifest_digest: [7; 32],
        };
        write_restore_source(dir.path(), &source).unwrap();
        assert_eq!(read_restore_source(dir.path()), Some(source));

        let newer = RestoreSource {
            epoch: 211,
            manifest_digest: [8; 32],
        };
        write_restore_source(dir.path(), &newer).unwrap();
        assert_eq!(read_restore_source(dir.path()), Some(newer));
    }

    #[test]
    fn a_missing_or_unreadable_restore_source_is_none() {
        let dir = iota_common::tempdir();
        assert_eq!(read_restore_source(dir.path()), None);
        for contents in ["", "210", "x 0707", "210 0707", "210 not-hex"] {
            std::fs::write(dir.path().join(RESTORE_SOURCE_FILE), contents).unwrap();
            assert_eq!(read_restore_source(dir.path()), None, "{contents:?}");
        }
    }

    const PREVIOUS: RestoreSource = RestoreSource {
        epoch: 210,
        manifest_digest: [7; 32],
    };

    /// Leaves in `dir` what an interrupted restore of `PREVIOUS` leaves: a
    /// staging directory with its record, a database file and RPC indexes,
    /// and a downloaded file in its epoch's directory of the snapshot
    /// directory.
    fn interrupted_restore(dir: &std::path::Path) {
        let staging = dir.join("staging");
        std::fs::create_dir_all(staging.join("store")).unwrap();
        std::fs::write(staging.join("store").join("db"), b"db").unwrap();
        std::fs::create_dir_all(staging.join(RPC_INDEXES_DIR)).unwrap();
        write_restore_source(&staging, &PREVIOUS).unwrap();
        std::fs::create_dir_all(dir.join("snapshot/epoch_210")).unwrap();
        std::fs::write(dir.join("snapshot/epoch_210/ref"), b"ref").unwrap();
    }

    /// Prepares the staging directory in `dir` for a restore of `current`,
    /// as `download_formal_snapshot` does, and returns whether it was kept.
    fn prepare(dir: &std::path::Path, current: &RestoreSource, no_resume: bool) -> bool {
        let m = make_multi_progress(true);
        let staging = dir.join("staging");
        if no_resume {
            start_over(&staging, &dir.join("snapshot"), &m).unwrap();
        }
        let previous = match interrupted_restore_of_epoch(&staging, current.epoch) {
            Ok(previous) => Some(previous),
            Err(reason) => {
                remove_interrupted_restore(
                    &staging,
                    &dir.join("snapshot"),
                    current.epoch,
                    &reason,
                    &m,
                )
                .unwrap();
                None
            }
        };
        let kept = prepare_staging(&staging, previous.as_ref(), current, &m).unwrap();
        assert_eq!(read_restore_source(&staging), Some(*current));
        kept
    }

    #[test]
    fn a_restore_of_the_same_snapshot_keeps_the_staging_directory() {
        let dir = iota_common::tempdir();
        interrupted_restore(dir.path());
        assert!(prepare(dir.path(), &PREVIOUS, false));
        assert!(dir.path().join("staging/store/db").exists());
        assert!(dir.path().join("snapshot/epoch_210/ref").exists());
        assert!(
            !dir.path().join("staging").join(RPC_INDEXES_DIR).exists(),
            "the RPC indexes of the earlier run must be removed"
        );
    }

    #[test]
    fn a_restore_of_another_snapshot_of_the_same_epoch_removes_the_staging_directory() {
        let dir = iota_common::tempdir();
        interrupted_restore(dir.path());
        let current = RestoreSource {
            manifest_digest: [8; 32],
            ..PREVIOUS
        };
        assert!(!prepare(dir.path(), &current, false));
        assert!(!dir.path().join("staging/store").exists());
        // Its reference files are checked against the new MANIFEST.
        assert!(dir.path().join("snapshot/epoch_210/ref").exists());
    }

    #[test]
    fn no_resume_removes_the_interrupted_restore() {
        let dir = iota_common::tempdir();
        interrupted_restore(dir.path());
        assert!(!prepare(dir.path(), &PREVIOUS, true));
        assert!(!dir.path().join("staging/store").exists());
        assert!(!dir.path().join("snapshot").exists());
    }

    #[test]
    fn a_restore_of_another_epoch_removes_the_interrupted_restore() {
        let dir = iota_common::tempdir();
        interrupted_restore(dir.path());
        let current = RestoreSource {
            epoch: 211,
            ..PREVIOUS
        };
        // What the snapshot reader downloaded for the new epoch, and a stray
        // file.
        std::fs::create_dir_all(dir.path().join("snapshot/epoch_211")).unwrap();
        std::fs::write(dir.path().join("snapshot/epoch_211/MANIFEST"), b"manifest").unwrap();
        std::fs::write(dir.path().join("snapshot/stray"), b"stray").unwrap();
        assert!(!prepare(dir.path(), &current, false));
        assert!(!dir.path().join("staging/store").exists());
        assert!(!dir.path().join("snapshot/epoch_210").exists());
        assert!(!dir.path().join("snapshot/stray").exists());
        assert!(dir.path().join("snapshot/epoch_211/MANIFEST").exists());
    }

    fn digest_mismatch() -> anyhow::Error {
        LiveObjectDigestMismatch {
            epoch: 210,
            expected: Digest::new([1; 32]),
            expected_from: "the snapshot's reference files",
            local: Digest::new([2; 32]),
            read_from: "the restored database",
        }
        .into()
    }

    /// The last checkpoint of `epoch`, committing to `digest`.
    fn end_of_epoch_checkpoint(epoch: EpochId, digest: Digest) -> CheckpointSummary {
        CheckpointSummary {
            epoch,
            sequence_number: 0,
            network_total_transactions: 0,
            contents_digest: Default::default(),
            previous_digest: None,
            epoch_rolling_gas_cost_summary: GasCostSummary::default(),
            end_of_epoch_data: Some(EndOfEpochData {
                next_epoch_committee: Vec::new(),
                next_epoch_protocol_version: 1,
                epoch_commitments: vec![CheckpointCommitment::EcmhLiveObjectSet { digest }],
                epoch_supply_change: 0,
            }),
            timestamp_ms: 0,
            version_specific_data: Vec::new(),
            checkpoint_commitments: Vec::new(),
        }
    }

    #[test]
    fn a_root_state_hash_that_differs_from_the_commitment_is_a_digest_mismatch() {
        let state_hash = GlobalStateHash::default();
        let digest = ECMHLiveObjectSetDigest::from(state_hash.digest()).digest;
        check_root_state_hash(&end_of_epoch_checkpoint(210, digest), 210, &state_hash).unwrap();

        let error = check_root_state_hash(
            &end_of_epoch_checkpoint(210, Digest::new([1; 32])),
            210,
            &state_hash,
        )
        .unwrap_err();
        assert!(error.is::<LiveObjectDigestMismatch>(), "{error:#}");
    }

    #[test]
    fn a_digest_mismatch_removes_the_record() {
        let dir = iota_common::tempdir();
        write_restore_source(dir.path(), &PREVIOUS).unwrap();
        let error = forget_restore_on_digest_mismatch::<()>(dir.path(), Err(digest_mismatch()))
            .unwrap_err();
        assert!(error.downcast_ref::<LiveObjectDigestMismatch>().is_some());
        assert_eq!(read_restore_source(dir.path()), None);
    }

    #[test]
    fn another_error_keeps_the_record() {
        let dir = iota_common::tempdir();
        write_restore_source(dir.path(), &PREVIOUS).unwrap();
        forget_restore_on_digest_mismatch::<()>(
            dir.path(),
            Err(anyhow::anyhow!("no space left on the test device")),
        )
        .unwrap_err();
        forget_restore_on_digest_mismatch(dir.path(), Ok(())).unwrap();
        assert_eq!(read_restore_source(dir.path()), Some(PREVIOUS));
    }

    #[test]
    fn a_record_that_cannot_be_removed_is_reported_with_the_digest_mismatch() {
        let dir = iota_common::tempdir();
        // A directory in place of the record cannot be removed as a file.
        std::fs::create_dir(dir.path().join(RESTORE_SOURCE_FILE)).unwrap();
        let error = forget_restore_on_digest_mismatch::<()>(dir.path(), Err(digest_mismatch()))
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.starts_with("end of epoch 210"), "{message}");
        assert!(message.contains("--no-resume"), "{message}");
    }

    #[test]
    fn a_first_restore_starts_a_staging_directory() {
        let dir = iota_common::tempdir();
        assert!(!prepare(dir.path(), &PREVIOUS, false));
    }

    #[tokio::test]
    async fn the_restore_target_and_the_restorer_are_sized_for_the_parallel_inserts() {
        let num_parallel_inserts = NonZeroUsize::new(3).unwrap();
        for skip_rpc_indexes in [false, true] {
            let dir = iota_common::tempdir();
            let perpetual_db = Arc::new(AuthorityPerpetualTables::open(
                &dir.path().join("store"),
                None,
            ));
            let (restore_target, rpc_indexes) = open_restore_target(
                dir.path(),
                perpetual_db,
                num_parallel_inserts,
                skip_rpc_indexes,
            )
            .unwrap();
            assert_eq!(
                restore_target.max_concurrent_inserts(),
                num_parallel_inserts,
                "skip_rpc_indexes = {skip_rpc_indexes}"
            );
            assert_eq!(
                rpc_indexes.map(|restorer| restorer.partitions_at_once()),
                (!skip_rpc_indexes).then_some(num_parallel_inserts)
            );
        }
    }
}
