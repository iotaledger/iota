// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use iota_config::node::ExpensiveSafetyCheckConfig;
use iota_metrics::spawn_monitored_task;
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{CheckpointCommitment, EndOfEpochData, GasCostSummary};
use iota_swarm_config::test_utils::{CommitteeFixture, empty_contents};
use iota_types::{
    attestation::AttestationVerdict,
    committee::ProtocolVersion,
    crypto::{AuthorityKeyPair, get_key_pair},
    iota_system_state::epoch_start_iota_system_state::EpochStartSystemState,
    messages_checkpoint::{
        ECMHLiveObjectSetDigest, VerifiedCheckpoint, VerifiedCheckpointContents,
    },
    supported_protocol_versions::SupportedProtocolVersions,
};
use tokio::time::timeout;
use typed_store::Map;

use super::*;
use crate::{
    authority::{
        AuthorityState,
        authority_per_epoch_store::scorer::MAX_SCORE,
        epoch_start_configuration::{EpochFlag, EpochStartConfiguration},
        test_authority_builder::TestAuthorityBuilder,
    },
    checkpoints::{
        CheckpointStore, CheckpointWatermark, FullCheckpointContentsCache,
        FullCheckpointContentsCacheMetrics, test_checkpoint_with_contents,
    },
    global_state_hasher::GlobalStateHasher,
};

/// The fallback (per-item) load path runs when contents were not synced via
/// state sync — the validator case. It must populate the contents cache so
/// state-sync peers can be served without reconstruction.
#[tokio::test]
pub async fn test_fallback_load_populates_contents_cache() {
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(tmp_dir.path());
    let (_state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;

    // sync_new_checkpoints persists only the digest-form contents, like a
    // validator's checkpoint builder, so the executor takes the fallback path.
    let checkpoint = sync_new_checkpoints(&checkpoint_store, 1, None, &committee)
        .pop()
        .unwrap();
    let seq = checkpoint.sequence_number();
    assert!(
        checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(seq)
            .is_none()
    );

    executor.load_checkpoint_transactions(checkpoint.clone());

    let cached = checkpoint_store
        .get_full_checkpoint_contents_by_sequence_number(seq)
        .expect("fallback load should populate the contents cache");
    assert_eq!(
        cached.checkpoint_contents().digest(),
        checkpoint.contents_digest
    );
    // The peer-serving lookup by contents digest must hit too.
    assert!(
        checkpoint_store
            .get_full_checkpoint_contents_by_digest(&checkpoint.contents_digest)
            .is_some()
    );
}

/// With the cache disabled (budget 0), the fallback load must not populate it.
#[tokio::test]
pub async fn test_fallback_load_skips_contents_cache_when_disabled() {
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new_with_contents_cache(
        tmp_dir.path(),
        None,
        FullCheckpointContentsCache::new(0, FullCheckpointContentsCacheMetrics::new_for_tests()),
    );
    let (_state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;

    let checkpoint = sync_new_checkpoints(&checkpoint_store, 1, None, &committee)
        .pop()
        .unwrap();
    let seq = checkpoint.sequence_number();

    executor.load_checkpoint_transactions(checkpoint);

    assert!(
        checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(seq)
            .is_none()
    );
}

/// During deep catch-up the cache window rides the state-sync frontier far
/// ahead of the executor; the fallback load must not displace it with entries
/// that lowest-seq eviction would remove immediately.
#[tokio::test]
pub async fn test_fallback_load_skips_contents_cache_below_window() {
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new_with_contents_cache(
        tmp_dir.path(),
        None,
        // A 1-byte budget any real entry exceeds, so the cache is at budget
        // as soon as the frontier entry below lands.
        FullCheckpointContentsCache::new(1, FullCheckpointContentsCacheMetrics::new_for_tests()),
    );
    let (_state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;

    // Simulate the state-sync frontier far ahead of the executor.
    let frontier_seq = 10_000;
    let frontier_contents = FullCheckpointContents::random_for_testing();
    let frontier_checkpoint = test_checkpoint_with_contents(0, frontier_seq, &frontier_contents);
    checkpoint_store.cache_full_checkpoint_contents(
        frontier_checkpoint.sequence_number(),
        frontier_checkpoint.contents_digest,
        frontier_contents,
    );

    let checkpoint = sync_new_checkpoints(&checkpoint_store, 1, None, &committee)
        .pop()
        .unwrap();
    let seq = checkpoint.sequence_number();

    executor.load_checkpoint_transactions(checkpoint);

    assert!(
        checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(seq)
            .is_none()
    );
    assert!(
        checkpoint_store
            .get_full_checkpoint_contents_by_sequence_number(frontier_seq)
            .is_some()
    );
}

#[tokio::test]
pub async fn test_notify_read_locally_computed_checkpoint() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (_state, _executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let checkpoint = sync_new_checkpoints(&checkpoint_store, 1, None, &committee)
        .pop()
        .unwrap();
    let seq = checkpoint.sequence_number();

    let store = checkpoint_store.clone();
    let waiter =
        tokio::spawn(async move { store.notify_read_locally_computed_checkpoint(seq).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());

    checkpoint_store
        .tables
        .locally_computed_checkpoints
        .insert(&seq, checkpoint.data())
        .unwrap();
    checkpoint_store.notify_locally_computed_checkpoints(std::iter::once(checkpoint.data()));
    let summary = timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&summary, checkpoint.data());

    // Already built: returns without waiting.
    let summary = timeout(
        Duration::from_secs(5),
        checkpoint_store.notify_read_locally_computed_checkpoint(seq),
    )
    .await
    .unwrap();
    assert_eq!(&summary, checkpoint.data());
}

#[tokio::test]
pub async fn test_notify_read_epoch_last_checkpoint() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (_state, _executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let previous = sync_new_checkpoints(&checkpoint_store, 1, None, &committee)
        .pop()
        .unwrap();

    let store = checkpoint_store.clone();
    let waiter =
        tokio::spawn(async move { store.notify_read_epoch_last_checkpoint_seq_number(0).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());

    let end_of_epoch =
        make_end_of_epoch_checkpoint(previous, &committee, &next_committee(&committee));
    checkpoint_store
        .insert_verified_checkpoint(&end_of_epoch)
        .unwrap();
    let seq = timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq, end_of_epoch.sequence_number());
}

/// With `enable_pcool_flow`, a committee validator does not
/// execute a synced checkpoint it has not built while its epoch is running.
/// Once the certified last checkpoint of the epoch is known, it switches to
/// executing synced checkpoints for the rest of the epoch.
#[tokio::test]
pub async fn test_validator_waits_for_local_build_until_epoch_end() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let epoch_store = state.epoch_store_for_testing().clone();
    let checkpoints = sync_new_checkpoints(&checkpoint_store, 2, None, &committee);
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    // Genesis (seq 0) is never built locally and executes from synced data.
    // Seq 1 waits for the local build.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap(),
        Some(0)
    );
    assert!(!epoch_store.is_executing_synced_checkpoints());

    // The certified end of the epoch becomes known, but is not marked synced,
    // so the executor does not try to execute it.
    let end_of_epoch = make_end_of_epoch_checkpoint(
        checkpoints[1].clone(),
        &committee,
        &next_committee(&committee),
    );
    checkpoint_store
        .insert_verified_checkpoint(&end_of_epoch)
        .unwrap();

    timeout(Duration::from_secs(30), async {
        while checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            != Some(1)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("checkpoint 1 should execute from synced data after the epoch ended");
    assert!(epoch_store.is_executing_synced_checkpoints());
    executor_handle.abort();
}

/// Once a committee validator executes synced checkpoints for the rest of the
/// epoch, it also executes the synced data of a checkpoint it built itself:
/// after a restart its builder no longer runs, so the state hash of that
/// checkpoint may never be computed.
#[tokio::test]
pub async fn test_switched_validator_executes_synced_data_of_locally_built_checkpoint() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let checkpoints = sync_new_checkpoints(&checkpoint_store, 2, None, &committee);
    checkpoint_store
        .tables
        .locally_computed_checkpoints
        .insert(&1, checkpoints[1].data())
        .unwrap();
    state
        .epoch_store_for_testing()
        .start_executing_synced_checkpoints()
        .await;
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    timeout(Duration::from_secs(30), async {
        while checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            != Some(1)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("checkpoint 1 should execute from synced data");
    executor_handle.abort();
}

/// With the P-COOL flow, a committee validator does not finish a
/// checkpoint it built before a restart while the transactions in it have not
/// executed again. Their outputs were only in memory, so the consensus handler
/// has to replay their commit and execute them first.
#[tokio::test]
pub async fn test_validator_waits_for_the_transactions_of_a_locally_built_checkpoint() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let epoch_store = state.epoch_store_for_testing().clone();
    assert!(epoch_store.pcool_bookkeeping_enabled());
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for (checkpoint, contents) in checkpoints.iter().zip(&contents) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
    }
    // Built and hashed before the restart; its transactions have not executed
    // since.
    checkpoint_store
        .tables
        .locally_computed_checkpoints
        .insert(&1, checkpoints[1].data())
        .unwrap();
    epoch_store
        .insert_state_hash_for_checkpoint(&1, &GlobalStateHash::default())
        .unwrap();
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap(),
        Some(0),
        "checkpoint 1 must wait until its transactions have executed"
    );
    executor_handle.abort();
}

/// A committee validator that switched to executing synced checkpoints before a
/// restart resumes the switch once its consensus handler replays past the last
/// commit it processed before the switch. A checkpoint it built and marked
/// synced before the restart can still have transactions the replay has not
/// executed again. With readers' synced watermark held in memory and the saved
/// one moving only over checkpoints whose contents are stored, the restarted
/// executor does not reach that checkpoint until state sync marks it synced
/// again with its contents available.
#[tokio::test]
pub async fn test_switched_validator_waits_for_the_transactions_of_a_locally_built_checkpoint() {
    let checkpoint_store_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(checkpoint_store_dir.path());
    let (state, executor, hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let epoch_store = state.epoch_store_for_testing().clone();
    assert!(epoch_store.pcool_bookkeeping_enabled());
    let historic_ledger = state.database_for_testing().get_historic_ledger().clone();
    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger.clone())
        .unwrap();
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for (checkpoint, contents) in checkpoints.iter().zip(&contents) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
    }
    // Built here; its transactions are only in memory.
    checkpoint_store
        .tables
        .locally_computed_checkpoints
        .insert(&1, checkpoints[1].data())
        .unwrap();

    // Before the restart the genesis checkpoint executed; checkpoint 1 waited
    // for the consensus handler.
    checkpoint_store
        .update_highest_executed_checkpoint(&checkpoints[0])
        .unwrap();

    // The restart: the store opens again from its saved synced watermark.
    drop(executor);
    drop(checkpoint_store);
    let checkpoint_store = CheckpointStore::new(checkpoint_store_dir.path());
    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger)
        .unwrap();
    epoch_store.resume_executing_synced_checkpoints();
    let executor = CheckpointExecutor::new_for_tests(
        epoch_store.clone(),
        checkpoint_store.clone(),
        state.clone(),
        hasher,
    );
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !executor_handle.is_finished(),
        "the executor must keep waiting for the transactions of checkpoint 1"
    );
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap(),
        Some(0),
        "checkpoint 1 must wait until its transactions have executed"
    );
    executor_handle.abort();
}

/// Without the P-COOL flow, a committee validator executes
/// a synced checkpoint it has not built at once.
#[tokio::test]
pub async fn test_validator_executes_synced_checkpoints_without_the_flag() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    });
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    sync_new_checkpoints(&checkpoint_store, 2, None, &committee);
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    timeout(Duration::from_secs(30), async {
        while checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            != Some(1)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("checkpoint 1 should execute from synced data at once");
    assert!(
        !state
            .epoch_store_for_testing()
            .is_executing_synced_checkpoints()
    );
    executor_handle.abort();
}

/// Test checkpoint executor happy path, test that checkpoint executor correctly
/// picks up where it left off in the event of a mid-epoch node crash, on a
/// committee validator without the P-COOL flow.
#[tokio::test]
pub async fn test_checkpoint_executor_crash_recovery() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_pcool_flow_for_testing(false);
        config
    });
    run_crash_recovery(true).await;
}

/// The same crash recovery on a node outside the committee, which executes
/// synced checkpoints as a committee validator does once it has switched to
/// them.
#[tokio::test]
pub async fn test_checkpoint_executor_crash_recovery_outside_the_committee() {
    run_crash_recovery(false).await;
}

/// Executes synced checkpoints, restarts the executor mid-epoch, and checks
/// that it continues from the highest executed checkpoint.
async fn run_crash_recovery(in_committee: bool) {
    telemetry_subscribers::init_for_testing();

    let buffer_size = num_cpus::get() * 2;
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(tmp_dir.path());

    let (state, executor, accumulator, committee): (
        Arc<AuthorityState>,
        CheckpointExecutor,
        Arc<GlobalStateHasher>,
        CommitteeFixture,
    ) = init_executor_test(checkpoint_store.clone(), in_committee).await;

    assert!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .is_none()
    );
    let checkpoints = sync_new_checkpoints(&checkpoint_store, buffer_size, None, &committee);

    let epoch_store = state.epoch_store_for_testing().clone();
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    // Use a timer to ensure all checkpoints are executed
    let timeout_duration = Duration::from_secs(60);
    tokio::time::timeout(timeout_duration, async {
        loop {
            let highest_executed = checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .unwrap()
                .unwrap_or_default();

            if highest_executed == (buffer_size as u64) - 1 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Timeout waiting for checkpoints to be executed");

    // Simulate node restart
    executor_handle.abort();

    // Sync more checkpoints in the meantime
    let _ = sync_new_checkpoints(
        &checkpoint_store,
        buffer_size,
        Some(checkpoints.last().cloned().unwrap()),
        &committee,
    );

    // Restart checkpoint executor and ensure that it picks up where it left off
    let executor = CheckpointExecutor::new_for_tests(
        epoch_store.clone(),
        checkpoint_store.clone(),
        state.clone(),
        accumulator.clone(),
    );

    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    // Use a timer to ensure all checkpoints are executed
    tokio::time::timeout(timeout_duration, async {
        loop {
            let highest_executed = checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .unwrap()
                .unwrap_or_default();

            if highest_executed == 2 * (buffer_size as u64) - 1 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Timeout waiting for checkpoints to be executed after restart");

    executor_handle.abort();
}

/// Test that checkpoint execution correctly signals end of epoch after
/// receiving last checkpoint of epoch, then resumes executing checkpoints
/// from the next epoch if called after reconfig
///
/// TODO(william) disabling reconfig unit tests here for now until we can work
/// on correctly inserting transactions, especially the change_epoch tx. As it
/// stands, this is better tested in existing reconfig simtests
#[tokio::test]
#[ignore]
pub async fn test_checkpoint_executor_cross_epoch() {
    let buffer_size = 10;
    let num_to_sync_per_epoch = buffer_size * 2;
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(tmp_dir.path());

    let (authority_state, executor, accumulator, first_committee): (
        Arc<AuthorityState>,
        CheckpointExecutor,
        Arc<GlobalStateHasher>,
        CommitteeFixture,
    ) = init_executor_test(checkpoint_store.clone(), false).await;

    let epoch_store = authority_state.epoch_store_for_testing();
    let epoch = epoch_store.epoch();
    assert_eq!(epoch, 0);

    assert!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .is_none()
    );

    // sync 20 checkpoints
    let cold_start_checkpoints = sync_new_checkpoints(
        &checkpoint_store,
        num_to_sync_per_epoch,
        None,
        &first_committee,
    );

    // sync end of epoch checkpoint
    let last_executed_checkpoint = cold_start_checkpoints.last().cloned().unwrap();
    let (end_of_epoch_0_checkpoint, second_committee) = sync_end_of_epoch_checkpoint(
        authority_state.clone(),
        &checkpoint_store,
        last_executed_checkpoint.clone(),
        &first_committee,
    )
    .await;

    // sync 20 more checkpoints
    let next_epoch_checkpoints = sync_new_checkpoints(
        &checkpoint_store,
        num_to_sync_per_epoch,
        Some(end_of_epoch_0_checkpoint.clone()),
        &second_committee,
    );

    authority_state
        .get_checkpoint_store()
        .tables
        .epoch_last_checkpoint_map
        .insert(
            &end_of_epoch_0_checkpoint.epoch,
            &end_of_epoch_0_checkpoint.sequence_number(),
        )
        .unwrap();
    authority_state
        .get_checkpoint_store()
        .tables
        .certified_checkpoints
        .insert(
            &end_of_epoch_0_checkpoint.sequence_number(),
            end_of_epoch_0_checkpoint.serializable_ref(),
        )
        .unwrap();
    // sync end of epoch checkpoint
    let last_executed_checkpoint = next_epoch_checkpoints.last().cloned().unwrap();
    let (_end_of_epoch_1_checkpoint, _third_committee) = sync_end_of_epoch_checkpoint(
        authority_state.clone(),
        &checkpoint_store,
        last_executed_checkpoint.clone(),
        &second_committee,
    )
    .await;

    // Ensure root state hash for epoch does not exist before we close epoch
    assert!(
        authority_state
            .get_global_state_hash_store()
            .get_root_state_hash_for_epoch(0)
            .unwrap()
            .is_none()
    );

    // Ensure executor reaches end of epoch in a timely manner
    timeout(Duration::from_secs(5), async {
        executor.run_epoch(None).await;
    })
    .await
    .unwrap();

    // We should have synced up to epoch boundary
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap(),
        num_to_sync_per_epoch as u64,
    );

    let first_epoch = 0;

    // Ensure root state hash for epoch exists at end of epoch
    authority_state
        .get_global_state_hash_store()
        .get_root_state_hash_for_epoch(first_epoch)
        .unwrap()
        .expect("root state hash for epoch should exist");

    let system_state = EpochStartSystemState::new_for_testing_with_epoch(1);

    let new_epoch_store = authority_state
        .reconfigure(
            &authority_state.epoch_store_for_testing(),
            SupportedProtocolVersions::SYSTEM_DEFAULT,
            second_committee.committee().clone(),
            EpochStartConfiguration::new(
                system_state,
                Default::default(),
                authority_state.get_object_store(),
                EpochFlag::default_flags_for_new_epoch(&authority_state.config),
            )
            .unwrap(),
            accumulator.clone(),
            &ExpensiveSafetyCheckConfig::default(),
            // Since the expensive checks are disabled, per the line above, the value we pass here
            // won't be used.
            0,
            checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .unwrap()
                .unwrap(),
        )
        .await
        .unwrap();

    // Create a new executor for the next epoch since run_epoch consumes self
    let executor = CheckpointExecutor::new_for_tests(
        new_epoch_store.clone(),
        checkpoint_store.clone(),
        authority_state.clone(),
        accumulator.clone(),
    );

    // checkpoint execution should resume starting at checkpoints
    // of next epoch
    timeout(Duration::from_secs(5), async {
        executor.run_epoch(None).await;
    })
    .await
    .unwrap();

    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap(),
        2 * num_to_sync_per_epoch as u64 + 1,
    );

    let second_epoch = 1;
    assert!(second_epoch == new_epoch_store.epoch());

    authority_state
        .get_global_state_hash_store()
        .get_root_state_hash_for_epoch(second_epoch)
        .unwrap()
        .expect("root state hash for epoch should exist");
}

/// Test that if we crash at end of epoch / during reconfig, we recover on
/// startup by starting at the old epoch and immediately retrying reconfig
///
/// TODO(william) disabling reconfig unit tests here for now until we can work
/// on correctly inserting transactions, especially the change_epoch tx. As it
/// stands, this is better tested in existing reconfig simtests
#[tokio::test]
#[ignore]
pub async fn test_reconfig_crash_recovery() {
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(tmp_dir.path());

    // new Node (syncing from checkpoint 0)
    let (authority_state, executor, accumulator, first_committee): (
        Arc<AuthorityState>,
        CheckpointExecutor,
        Arc<GlobalStateHasher>,
        CommitteeFixture,
    ) = init_executor_test(checkpoint_store.clone(), false).await;

    assert!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .is_none()
    );

    // sync 1 checkpoint
    let checkpoint = sync_new_checkpoints(&checkpoint_store, 1, None, &first_committee)
        .pop()
        .unwrap();

    // sync end of epoch checkpoint
    let (end_of_epoch_checkpoint, second_committee) = sync_end_of_epoch_checkpoint(
        authority_state.clone(),
        &checkpoint_store,
        checkpoint,
        &first_committee,
    )
    .await;
    // sync 1 more checkpoint
    let _next_epoch_checkpoints = sync_new_checkpoints(
        &checkpoint_store,
        1,
        Some(end_of_epoch_checkpoint.clone()),
        &second_committee,
    );

    timeout(Duration::from_secs(1), async {
        executor.run_epoch(None).await;
    })
    .await
    .unwrap();

    // Check that we stopped execution at epoch boundary
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap(),
        end_of_epoch_checkpoint.sequence_number(),
    );

    // Drop and re-instantiate checkpoint executor without performing reconfig. This
    // is logically equivalent to reconfig crashing and the node restarting, in
    // which case executor should be able to infer that, rather than beginning
    // execution of the next epoch, we should immediately exit so that reconfig
    // can be reattempted.
    let executor = CheckpointExecutor::new_for_tests(
        authority_state.epoch_store_for_testing().clone(),
        checkpoint_store.clone(),
        authority_state.clone(),
        accumulator.clone(),
    );

    timeout(Duration::from_millis(200), async {
        executor.run_epoch(None).await;
    })
    .await
    .unwrap();

    // Check that we have still not gone beyond epoch boundary
    assert_eq!(
        checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap(),
        end_of_epoch_checkpoint.sequence_number(),
    );
}

/// Only records other than `Valid` are certified, so a valid local record
/// matches an absent certified one.
#[test]
fn attestation_record_differs_ignores_a_valid_local_record() {
    use AttestationVerdict::{Inaccurate, Refuted, Undecided, Valid, ValidAfterRerun};
    let record = |verdict| {
        Some(AttestationRecord {
            attestor: 1,
            verdict,
        })
    };
    assert!(!attestation_record_differs(record(Valid), None));
    assert!(!attestation_record_differs(None, None));
    assert!(attestation_record_differs(record(Inaccurate), None));
    assert!(attestation_record_differs(None, record(Inaccurate)));
    let refuted = record(Refuted { units: 7 });
    assert!(!attestation_record_differs(refuted, refuted));
    let undecided = record(Undecided);
    assert!(!attestation_record_differs(undecided, undecided));
    assert!(attestation_record_differs(undecided, None));
    let valid_after_rerun = record(ValidAfterRerun { units: 4 });
    assert!(!attestation_record_differs(
        valid_after_rerun,
        valid_after_rerun
    ));
    assert!(attestation_record_differs(valid_after_rerun, None));
    assert!(attestation_record_differs(
        valid_after_rerun,
        record(ValidAfterRerun { units: 5 })
    ));
}

/// Only the members whose totals reach the threshold are cut off.
#[test]
fn cut_off_attestors_are_the_members_taking_the_whole_score() {
    let (committee, _) = Committee::new_simple_test_committee();
    let totals = AttestationTotals {
        refuted_units_squared: [(0, 100), (1, 99)].into(),
    };
    let first = *committee.authority_by_index(0).unwrap();
    assert_eq!(
        cut_off_attestors(&totals, 100, &committee),
        BTreeSet::from([first])
    );
}

/// Builds the executor for a committee validator when `in_committee`, or for a
/// node outside the committee, which executes synced checkpoints the way a
/// fullnode does.
async fn init_executor_test(
    store: Arc<CheckpointStore>,
    in_committee: bool,
) -> (
    Arc<AuthorityState>,
    CheckpointExecutor,
    Arc<GlobalStateHasher>,
    CommitteeFixture,
) {
    let network_config =
        iota_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir().build();
    let (_, non_committee_key): (_, AuthorityKeyPair) = get_key_pair();
    let keypair = if in_committee {
        network_config.validator_configs()[0].authority_key_pair()
    } else {
        &non_committee_key
    };
    let builder =
        TestAuthorityBuilder::new().with_genesis_and_keypair(&network_config.genesis, keypair);
    // Only full nodes maintain the RPC indexes, and a committee validator
    // executes the checkpoints it built without staging index updates.
    let builder = if in_committee {
        builder.disable_indexer()
    } else {
        builder
    };
    let state = builder.build().await;

    let accumulator = GlobalStateHasher::new_for_tests(state.get_global_state_hash_store().clone());
    let accumulator = Arc::new(accumulator);

    let executor = CheckpointExecutor::new_for_tests(
        state.epoch_store_for_testing().clone(),
        store.clone(),
        state.clone(),
        accumulator.clone(),
    );
    (
        state,
        executor,
        accumulator,
        CommitteeFixture::from_network_config(&network_config),
    )
}

/// Creates and simulates syncing of a new checkpoint by StateSync, i.e. new
/// checkpoint is persisted, along with its contents, highest synced checkpoint
/// watermark is updated. Returns created checkpoints
fn sync_new_checkpoints(
    checkpoint_store: &CheckpointStore,
    number_of_checkpoints: usize,
    previous_checkpoint: Option<VerifiedCheckpoint>,
    committee: &CommitteeFixture,
) -> Vec<VerifiedCheckpoint> {
    let (ordered_checkpoints, contents, _sequence_number_to_digest, _checkpoints) =
        committee.make_empty_checkpoints(number_of_checkpoints, previous_checkpoint);

    for (checkpoint, content) in ordered_checkpoints.iter().zip(contents.iter()) {
        sync_checkpoint(checkpoint_store, checkpoint, content);
    }

    ordered_checkpoints
}

async fn sync_end_of_epoch_checkpoint(
    authority_state: Arc<AuthorityState>,
    checkpoint_store: &CheckpointStore,
    previous_checkpoint: VerifiedCheckpoint,
    committee: &CommitteeFixture,
) -> (VerifiedCheckpoint, CommitteeFixture) {
    let new_committee = next_committee(committee);
    let checkpoint = make_end_of_epoch_checkpoint(previous_checkpoint, committee, &new_committee);
    let epoch_store = authority_state.epoch_store_for_testing().clone();
    authority_state
        .create_and_execute_advance_epoch_tx(
            &epoch_store,
            &GasCostSummary::new(0, 0, 0, 0, 0),
            checkpoint.sequence_number(),
            0, // epoch_start_timestamp_ms
            vec![MAX_SCORE; epoch_store.committee().num_members()],
        )
        .await
        .expect("Failed to create and execute advance epoch tx");
    sync_checkpoint(checkpoint_store, &checkpoint, &empty_contents());
    (checkpoint, new_committee)
}

fn next_committee(committee: &CommitteeFixture) -> CommitteeFixture {
    CommitteeFixture::generate(
        rand::rand_core::UnwrapErr(rand::rngs::SysRng),
        committee.committee().epoch + 1,
        4,
    )
}

fn make_end_of_epoch_checkpoint(
    previous_checkpoint: VerifiedCheckpoint,
    committee: &CommitteeFixture,
    new_committee: &CommitteeFixture,
) -> VerifiedCheckpoint {
    let (_sequence_number, _digest, checkpoint) = committee.make_end_of_epoch_checkpoint(
        previous_checkpoint,
        Some(EndOfEpochData {
            next_epoch_committee: new_committee.committee().committee_members(),
            next_epoch_protocol_version: ProtocolVersion::MIN.as_u64(),
            epoch_commitments: vec![CheckpointCommitment::EcmhLiveObjectSet {
                digest: ECMHLiveObjectSetDigest::default().digest,
            }],
            // Do not simulate supply changes in tests.
            // We would need to build this checkpoint after the execution of advance_epoch to
            // obtain this number from the SystemEpochInfoEvent.
            epoch_supply_change: 0,
        }),
    );
    checkpoint
}

fn sync_checkpoint(
    checkpoint_store: &CheckpointStore,
    checkpoint: &VerifiedCheckpoint,
    contents: &VerifiedCheckpointContents,
) {
    checkpoint_store
        .insert_verified_checkpoint(checkpoint)
        .unwrap();
    checkpoint_store
        .insert_checkpoint_contents(checkpoint, contents.clone().into_checkpoint_contents())
        .unwrap();
    checkpoint_store
        .update_highest_synced_checkpoint(checkpoint)
        .unwrap();
}

/// The synced watermark readers of `checkpoint_store` see.
fn synced_checkpoint(checkpoint_store: &CheckpointStore) -> Option<CheckpointSequenceNumber> {
    checkpoint_store
        .get_highest_synced_checkpoint_seq_number()
        .unwrap()
}

/// The synced watermark saved in the checkpoint store, which a restarted node
/// starts from.
fn saved_synced_checkpoint(checkpoint_store: &CheckpointStore) -> Option<CheckpointSequenceNumber> {
    checkpoint_store
        .tables
        .watermarks
        .get(&CheckpointWatermark::HighestSynced)
        .unwrap()
        .map(|(sequence_number, _digest)| sequence_number)
}

/// With readers' synced watermark held in memory, marking a checkpoint synced
/// moves what readers see at once. The saved watermark only
/// passes checkpoints that have executed or whose transactions and effects are
/// stored, so it never passes one whose contents a restart would lose.
#[tokio::test]
pub async fn test_the_saved_synced_watermark_passes_only_stored_contents() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, _executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    checkpoint_store
        .hold_synced_watermark_in_memory(state.database_for_testing().get_historic_ledger().clone())
        .unwrap();
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(4, None);
    // 2 is downloaded, so its transactions and effects are stored. 1 and 3
    // are only in memory, like checkpoints this node built and has not
    // executed.
    state
        .get_state_sync_store()
        .try_multi_insert_transaction_and_effects(contents[2].transactions())
        .unwrap();
    for (checkpoint, contents) in checkpoints.iter().zip(&contents) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
    }
    let synced = || {
        checkpoint_store
            .get_highest_synced_checkpoint_seq_number()
            .unwrap()
    };
    assert_eq!(synced(), Some(3));

    let mut expected_saved = [Some(0), Some(2), Some(2), Some(3)].into_iter();
    for checkpoint in &checkpoints {
        checkpoint_store
            .update_highest_executed_checkpoint(checkpoint)
            .unwrap();
        assert_eq!(
            saved_synced_checkpoint(&checkpoint_store),
            expected_saved.next().unwrap(),
            "after executing checkpoint {}",
            checkpoint.sequence_number()
        );
        assert_eq!(
            synced(),
            Some(3),
            "readers keep seeing every synced checkpoint"
        );
    }
}

/// After a restart readers start from the saved synced watermark, below the
/// checkpoints whose contents were only in memory. State sync then marks those
/// synced again, and the saved watermark keeps moving forwards from where it
/// was as they execute.
#[tokio::test]
pub async fn test_a_restarted_store_starts_from_the_saved_synced_watermark() {
    let checkpoint_store_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(checkpoint_store_dir.path());
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    drop(executor);
    let historic_ledger = state.database_for_testing().get_historic_ledger().clone();
    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger.clone())
        .unwrap();
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(4, None);
    state
        .get_state_sync_store()
        .try_multi_insert_transaction_and_effects(contents[2].transactions())
        .unwrap();
    for (checkpoint, contents) in checkpoints.iter().zip(&contents) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
    }
    checkpoint_store
        .update_highest_executed_checkpoint(&checkpoints[0])
        .unwrap();
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(3));
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(0));

    // The restart: the store opens again from its saved synced watermark.
    drop(checkpoint_store);
    let checkpoint_store = CheckpointStore::new(checkpoint_store_dir.path());
    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger)
        .unwrap();
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(0));
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(0));

    for checkpoint in &checkpoints[1..] {
        checkpoint_store
            .update_highest_synced_checkpoint(checkpoint)
            .unwrap();
    }
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(3));
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(0));
    checkpoint_store
        .update_highest_executed_checkpoint(&checkpoints[1])
        .unwrap();
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(2));
}

/// A running node starts holding the synced watermark in memory at an epoch
/// change, when every synced checkpoint of the ending epoch has executed. What
/// readers see does not move, and from then on the saved watermark only passes
/// checkpoints whose contents are stored. Starting again changes nothing.
#[tokio::test]
pub async fn test_holding_the_synced_watermark_in_memory_from_an_epoch_change() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, _executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let historic_ledger = state.database_for_testing().get_historic_ledger().clone();
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(5, None);
    for (checkpoint, contents) in checkpoints.iter().zip(&contents).take(4) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
        checkpoint_store
            .update_highest_executed_checkpoint(checkpoint)
            .unwrap();
    }

    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger.clone())
        .unwrap();
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(3));
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(3));

    // Built here and not executed yet, so only in memory.
    sync_checkpoint(&checkpoint_store, &checkpoints[4], &contents[4]);
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(4));
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(3));

    checkpoint_store
        .hold_synced_watermark_in_memory(historic_ledger)
        .unwrap();
    assert_eq!(synced_checkpoint(&checkpoint_store), Some(4));

    checkpoint_store
        .update_highest_executed_checkpoint(&checkpoints[4])
        .unwrap();
    assert_eq!(saved_synced_checkpoint(&checkpoint_store), Some(4));
}

/// Readers of a synced watermark held in memory never take the lock that
/// serializes its writes, so they do not wait for a write in progress, which
/// reads the store.
#[tokio::test]
pub async fn test_synced_watermark_readers_do_not_wait_for_a_write() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, _executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    checkpoint_store
        .hold_synced_watermark_in_memory(state.database_for_testing().get_historic_ledger().clone())
        .unwrap();
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for (checkpoint, contents) in checkpoints.iter().zip(&contents) {
        sync_checkpoint(&checkpoint_store, checkpoint, contents);
    }

    let _write = checkpoint_store.synced_writes.lock();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader_store = checkpoint_store.clone();
    std::thread::spawn(move || {
        let _ = sender.send(synced_checkpoint(&reader_store));
    });
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(10)),
        Ok(Some(1)),
        "a reader must not wait for the write"
    );
}

/// The synced watermark promises that the contents of every checkpoint up to
/// it are stored: the checkpoint executor loads them as soon as its wait
/// returns, and panics when they are missing. A write that would carry the
/// watermark past a checkpoint whose contents are still being downloaded
/// moves nothing, and the executor waiting for that checkpoint is released
/// once the checkpoint is marked synced itself.
#[tokio::test]
async fn the_synced_watermark_does_not_pass_a_checkpoint_the_write_skips() {
    let tmp_dir = iota_common::tempdir();
    let checkpoint_store = CheckpointStore::new(tmp_dir.path());
    let committee =
        CommitteeFixture::generate(rand::rand_core::UnwrapErr(rand::rngs::SysRng), 0, 4);
    // Random contents, so that no checkpoint finds its contents under the
    // digest of another.
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    for checkpoint in &checkpoints {
        checkpoint_store
            .insert_verified_checkpoint(checkpoint)
            .unwrap();
    }
    for i in [0, 2] {
        checkpoint_store
            .insert_checkpoint_contents(
                &checkpoints[i],
                contents[i].clone().into_checkpoint_contents(),
            )
            .unwrap();
    }
    assert!(
        checkpoint_store
            .update_highest_synced_checkpoint(&checkpoints[0])
            .unwrap()
    );

    let downloading = checkpoints[1].sequence_number();
    let mut waiter = tokio::spawn({
        let checkpoint_store = checkpoint_store.clone();
        async move {
            checkpoint_store
                .notify_read_synced_checkpoint(downloading)
                .await
        }
    });

    // Checkpoint 2 is marked synced while the contents of checkpoint 1 are
    // still being downloaded.
    assert!(
        !checkpoint_store
            .update_highest_synced_checkpoint(&checkpoints[2])
            .unwrap()
    );
    assert_eq!(
        checkpoint_store
            .get_highest_synced_checkpoint_seq_number()
            .unwrap(),
        Some(0)
    );
    assert!(
        timeout(Duration::from_millis(200), &mut waiter)
            .await
            .is_err(),
        "the waiter for checkpoint {downloading} was released before its contents were stored"
    );

    // The contents arrive, and the checkpoints are marked synced in order.
    checkpoint_store
        .insert_checkpoint_contents(
            &checkpoints[1],
            contents[1].clone().into_checkpoint_contents(),
        )
        .unwrap();
    assert!(
        checkpoint_store
            .update_highest_synced_checkpoint(&checkpoints[1])
            .unwrap()
    );
    let released = timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the waiter should be released once its checkpoint is synced")
        .unwrap();
    assert_eq!(released.sequence_number(), downloading);
    assert!(
        checkpoint_store
            .update_highest_synced_checkpoint(&checkpoints[2])
            .unwrap()
    );
}

/// A committee validator can restart holding a summary it built before the
/// crash whose state hash was never saved: the builder queues a checkpoint's
/// effects for hashing before it writes the summary. After the restart the
/// builder rebuilds the checkpoint only once the consensus replay is done,
/// and the replay can itself wait on the executor, so the executor must not
/// wait for the builder's hash: once the consensus handler has executed the
/// checkpoint's transactions, the executor holds every effect it needs to
/// hash the checkpoint itself.
#[tokio::test]
pub async fn test_locally_built_checkpoint_without_its_state_hash_executes_without_the_builder() {
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (state, executor, _hasher, committee) =
        init_executor_test(checkpoint_store.clone(), true).await;
    let epoch_store = state.epoch_store_for_testing().clone();
    assert!(epoch_store.pcool_bookkeeping_enabled());
    // Empty contents: every transaction of checkpoint 1 has executed.
    let checkpoints = sync_new_checkpoints(&checkpoint_store, 2, None, &committee);
    // Built before the crash; its state hash was never saved, and no builder
    // runs to save it.
    checkpoint_store
        .tables
        .locally_computed_checkpoints
        .insert(&1, checkpoints[1].data())
        .unwrap();
    let executor_handle = spawn_monitored_task!(async move { executor.run_epoch(None).await });

    let executed = timeout(Duration::from_secs(10), async {
        while checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            != Some(1)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    executor_handle.abort();
    executed.expect(
        "checkpoint 1 must execute without the builder's state hash, \
         but the executor still waits for it",
    );
    assert!(
        epoch_store
            .get_state_hash_for_checkpoint(&1)
            .unwrap()
            .is_some(),
        "the executor must save the state hash it computed"
    );
}
