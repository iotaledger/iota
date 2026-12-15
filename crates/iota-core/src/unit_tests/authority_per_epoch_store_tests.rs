// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use iota_config::node::ExpensiveSafetyCheckConfig;
use iota_protocol_config::PerObjectCongestionControlMode;
use iota_sdk_types::{
    Address, DenyRuleSetKind, LatestDenyRuleSet, ObjectId, TransactionDigest, Version,
    deny_switches,
};
use iota_types::{
    attestation::{Attestation, AttestationData},
    base_types::AuthorityName,
    committee::Committee,
    crypto::KeypairTraits,
    error::IotaResult,
    messages_consensus::TransactionDenyRuleProposalV2,
    transaction::{SenderSignedTransactionAPI, TransactionKey},
};
use tokio::time::timeout;
use typed_store::{Map, rocks::DBBatch};

use crate::{
    authority::{
        AuthorityState,
        authority_per_epoch_store::{
            AuthorityPerEpochStore, CongestionControlParameters, ExecutionIndices,
            ExecutionIndicesWithStats, LAST_CONSENSUS_STATS_ADDR, compute_deny_rule_update_chunks,
            consensus_quarantine::ConsensusCommitOutput,
        },
        epoch_start_configuration::EpochStartConfiguration,
        shared_object_congestion_tracker::{
            SequencingResult, SharedObjectCongestionTracker,
            shared_object_test_utils::{TEST_ONLY_GAS_PRICE, build_transaction},
        },
        test_authority_builder::TestAuthorityBuilder,
    },
    execution_scheduler::transaction_manager::{
        AttestationSource, VerifiedExecutableAttestedTransaction,
    },
};

/// Records an overload notification through the same path
/// `process_consensus_transaction` uses: buffer it in `ConsensusCommitOutput`
/// and flush via `write_to_batch`. This is the only sanctioned way to populate
/// `authority_overload_notifications` outside the consensus loop.
fn flush_overload_notification(
    store: &AuthorityPerEpochStore,
    authority: AuthorityName,
    percentage: u8,
) {
    let mut output = ConsensusCommitOutput::new(0, 0);
    output.record_overload_notification(authority, percentage);
    output.set_default_commit_stats_for_testing();
    let mut batch: DBBatch = store.db_batch_for_test();
    output.write_to_batch(store, &mut batch).unwrap();
    batch.write().unwrap();
    // The commit flush loop updates the in-memory cache in lockstep with the
    // table write; this helper writes the table directly, so update the cache
    // explicitly to keep the two consistent.
    store.apply_overload_notification_to_cache_for_test(authority, percentage);
}

/// Stores `stats` as the last consensus stats, the row a restart resumes
/// from.
pub(crate) fn store_last_consensus_stats(
    store: &AuthorityPerEpochStore,
    stats: &ExecutionIndicesWithStats,
) {
    store
        .tables()
        .unwrap()
        .last_consensus_stats
        .insert(&LAST_CONSENSUS_STATS_ADDR, stats)
        .unwrap();
}

#[tokio::test]
async fn test_notify_read_executed_transactions_to_checkpoint() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let checkpoint_sequence_1 = 10;
    let checkpoint_sequence_2 = 12;

    let txes_to_be_notified = vec![
        TransactionDigest::random(),
        TransactionDigest::random(),
        TransactionDigest::random(),
    ];

    // Insert only the first transaction already
    store
        .insert_finalized_transactions(
            vec![txes_to_be_notified[0]].as_slice(),
            checkpoint_sequence_1,
            0,
        )
        .expect("Should not fail");

    // Now register to get notified for the addition of some of the above
    // transactions
    let txes_to_be_notified_cloned = txes_to_be_notified.clone();
    let handle = tokio::spawn(async move {
        let notify = store.transactions_executed_in_checkpoint_notify(txes_to_be_notified_cloned);
        notify.await
    });

    // Now insert the rest of the transactions
    let store = authority_state.epoch_store_for_testing();
    store
        .insert_finalized_transactions(&txes_to_be_notified[1..], checkpoint_sequence_2, 0)
        .expect("Should not fail");

    // We should get notified about all the transactions having been executed via
    // checkpoints
    let _ = timeout(Duration::from_secs(5), handle)
        .await
        .expect("Should not timeout")
        .expect("Should not fail");

    // And the transactions should be found into the table
    let result = store
        .multi_get_transaction_checkpoint(txes_to_be_notified.as_slice())
        .expect("Should not fail");
    assert_eq!(result.len(), txes_to_be_notified.len());

    assert_eq!(result[0].unwrap(), checkpoint_sequence_1);
    assert_eq!(result[1].unwrap(), checkpoint_sequence_2);
    assert_eq!(result[2].unwrap(), checkpoint_sequence_2);
}

#[tokio::test]
async fn wait_for_transactions_in_checkpoint_returns_promptly_on_notify() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();

    // Two digests: the first is already in the DB before the wait starts and
    // should resolve via the `get_timestamp` closure; the second is inserted
    // after the wait registers and should resolve via the notification path.
    let preexisting_digest = TransactionDigest::random();
    let pending_digest = TransactionDigest::random();
    let preexisting_seq = 3;
    let preexisting_ts_via_closure = 42;
    let pending_seq = 7;
    let pending_ts = 1_700_000_000_000;

    // Pre-populate the first digest before the wait registers.
    store
        .insert_finalized_transactions(&[preexisting_digest], preexisting_seq, 0)
        .expect("insert_finalized_transactions should succeed");

    let waiter_store = store.clone();
    let waiter_digests = vec![preexisting_digest, pending_digest];
    let waiter = tokio::spawn(async move {
        waiter_store
            .wait_for_transactions_in_checkpoint_with_timeout(
                &waiter_digests,
                Duration::from_secs(30),
                |_seq| preexisting_ts_via_closure,
            )
            .await
    });

    // Give the waiter a moment to register before firing the notification.
    tokio::time::sleep(Duration::from_millis(50)).await;
    store
        .insert_finalized_transactions(&[pending_digest], pending_seq, pending_ts)
        .expect("insert_finalized_transactions should succeed");

    // With the bug, this hangs for the full 30s timeout and trips the outer 2s
    // timeout; with the fix, the call returns in milliseconds.
    let results = timeout(Duration::from_secs(2), waiter)
        .await
        .expect("wait did not return promptly after notification")
        .expect("waiter task panicked")
        .expect("wait_for_transactions_in_checkpoint_with_timeout returned error");

    assert_eq!(results.len(), 2);
    // Already-checkpointed: timestamp resolved by closure.
    assert_eq!(
        results[0],
        Some((preexisting_seq, preexisting_ts_via_closure))
    );
    // Notified during the wait: timestamp comes from the notification payload.
    assert_eq!(results[1], Some((pending_seq, pending_ts)));
}

#[tokio::test]
async fn wait_for_transactions_in_checkpoint_times_out_without_notify() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();

    let digests = vec![TransactionDigest::random(), TransactionDigest::random()];
    let wait_timeout = Duration::from_millis(200);

    let started = Instant::now();
    let results = store
        .wait_for_transactions_in_checkpoint_with_timeout(&digests, wait_timeout, |_seq| 0)
        .await
        .expect("wait_for_transactions_in_checkpoint_with_timeout returned error");
    let elapsed = started.elapsed();

    assert_eq!(results.len(), 2);
    assert!(results.iter().all(Option::is_none));
    assert!(
        elapsed >= wait_timeout,
        "expected to wait at least the full timeout, waited {elapsed:?}"
    );
    assert!(
        elapsed < wait_timeout * 5,
        "wait took unreasonably long: {elapsed:?}"
    );
}

#[tokio::test]
async fn wait_for_checkpoint_inclusion_resolves_across_reconfiguration() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let digest = TransactionDigest::random();
    let seq = 5;
    let ts = 1_700_000_000_000;

    let state = authority_state.clone();
    let waiter = tokio::spawn(async move {
        state
            .wait_for_checkpoint_mapping(
                &[digest],
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await
    });
    // Let the waiter register on the current (soon-to-be-old) epoch store.
    tokio::time::sleep(Duration::from_millis(50)).await;

    authority_state.reconfigure_for_testing().await;
    // Let the waiter hop to the new epoch store and register there, so the
    // mapping below is delivered through the notification path (which carries
    // the timestamp; the DB-read path would fall back to a checkpoint summary
    // lookup that has nothing to find in this test).
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The mapping lands in the next epoch's store, as happens for a transaction
    // that is still uncheckpointed when the epoch ends.
    authority_state
        .epoch_store_for_testing()
        .insert_finalized_transactions(&[digest], seq, ts)
        .expect("insert_finalized_transactions should succeed");

    let results = timeout(Duration::from_secs(5), waiter)
        .await
        .expect("wait did not resolve promptly after reconfiguration")
        .expect("waiter task panicked")
        .expect("wait_for_checkpoint_mapping returned error");
    assert_eq!(results.get(&digest), Some(&(seq, ts)));
}

#[tokio::test]
async fn wait_for_checkpoint_inclusion_recovers_mapping_from_old_epoch_store() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let old_store = authority_state.epoch_store_for_testing().clone();
    let digest = TransactionDigest::random();
    let seq = 5;

    let state = authority_state.clone();
    let waiter = tokio::spawn(async move {
        state
            .wait_for_checkpoint_mapping(
                &[digest],
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await
    });
    // Let the waiter register on the current (soon-to-be-old) epoch store.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Write the mapping directly to the old store's table without firing the
    // notification, modeling a notification the waiter raced with at the
    // boundary. The waiter must recover it by re-reading the old store's
    // table after epoch termination.
    let mut batch = old_store.db_batch_for_test();
    batch
        .insert_batch(
            &old_store
                .tables()
                .expect("old epoch store tables should still be open")
                .executed_transactions_to_checkpoint,
            [(digest, seq)],
        )
        .expect("insert_batch should succeed");
    batch.write().expect("batch write should succeed");

    authority_state.reconfigure_for_testing().await;

    let results = timeout(Duration::from_secs(5), waiter)
        .await
        .expect("wait did not resolve promptly after reconfiguration")
        .expect("waiter task panicked")
        .expect("wait_for_checkpoint_mapping returned error");
    // No checkpoint summary exists in this test, so the timestamp resolves
    // to the 0 fallback.
    assert_eq!(results.get(&digest), Some(&(seq, 0)));
}

/// Persisted overload notifications must round-trip through
/// `ConsensusCommitOutput::record_overload_notification` (flushed via
/// `write_to_batch`) -> `load_overload_notifications`. Re-recording in a
/// subsequent commit overwrites the previous percentage.
#[tokio::test]
async fn test_load_overload_notifications_round_trip() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;

    assert!(
        store.load_overload_notifications().unwrap().is_empty(),
        "no notifications recorded yet",
    );

    flush_overload_notification(&store, me, 25);
    assert_eq!(
        store
            .load_overload_notifications()
            .unwrap()
            .get(&me)
            .copied(),
        Some(25),
    );

    // A subsequent commit's recorder call from the same authority overwrites
    // the prior value once flushed.
    flush_overload_notification(&store, me, 75);
    assert_eq!(
        store
            .load_overload_notifications()
            .unwrap()
            .get(&me)
            .copied(),
        Some(75),
    );
}

/// `compute_quorum_load_shedding_percentage` must read the percentile from
/// the supplied map without consulting the DB. With a single-authority test
/// committee the 2f+1 quorum value is just that authority's reported value
/// (or 0 when absent). This is the same code path used to apply in-batch
/// `OverloadNotificationV1` overrides on top of the persisted map before
/// dropping user transactions.
#[tokio::test]
async fn test_compute_quorum_load_shedding_percentage_uses_overlay() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;

    // Empty overlay -> 0%.
    let empty: HashMap<_, _> = HashMap::new();
    assert_eq!(store.compute_quorum_load_shedding_percentage(&empty), 0);

    // Overlay-only value is reflected without touching the DB.
    let mut overlay = HashMap::new();
    overlay.insert(me, 60);
    assert_eq!(store.compute_quorum_load_shedding_percentage(&overlay), 60);

    // Persist a different value and confirm the overlay wins, mirroring the
    // last-writer-wins behavior of the pre-pass merge step.
    flush_overload_notification(&store, me, 10);
    let mut merged = store.load_overload_notifications().unwrap();
    merged.insert(me, 90);
    assert_eq!(store.compute_quorum_load_shedding_percentage(&merged), 90);

    // Without the overlay, only the persisted value is visible.
    assert_eq!(store.get_quorum_load_shedding_percentage().unwrap(), 10);
}
/// `load_overload_notifications` must return the same notification map
/// whether a given authority's latest reported percentage lives in the
/// persisted `authority_overload_notifications` DBMap or in a still-queued
/// `ConsensusCommitOutput` inside `ConsensusOutputQuarantine`. The "logical
/// state" of overload notifications is the union of (a) everything flushed to
/// disk so far and (b) everything processed but not yet flushed; the read
/// path must surface that union, not just (a).
///
/// This invariance under the disk/queue split is what makes the
/// post-consensus drop decision deterministic: the same set of notifications
/// fed into `compute_quorum_load_shedding_percentage` regardless of where the
/// flush boundary happens to fall when the read is taken.
///
/// The test reads a value through path (b) — a queued, not-yet-flushed commit —
/// and through path (a) — held fully on disk with an empty quarantine, on a
/// second independent authority that models the freshly started / drained
/// state. Both reads must agree, and the derived
/// `get_quorum_load_shedding_percentage` must match. A single authority can't
/// test path (a) cleanly: its queued entry lingers, making the read a tautology
/// of disk overlaid by the identical queued value.
#[tokio::test]
async fn test_load_overload_notifications_invariant_under_disk_queue_split() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let authority_name = store.name;

    // Disk holds an earlier value for the authority.
    flush_overload_notification(&store, authority_name, 30);
    assert_eq!(
        store
            .load_overload_notifications()
            .unwrap()
            .get(&authority_name)
            .copied(),
        Some(30),
    );

    // A later commit has been processed and its output is sitting in the
    // quarantine queue, *not* yet flushed. This is the common steady-state
    // condition while consensus runs ahead of the checkpoint executor —
    // potentially many commits queue up before any of them flush.
    let mut later = ConsensusCommitOutput::default();
    later.record_overload_notification(authority_name, 80);
    later.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(later);

    // The read that drives the post-consensus drop decision must see the
    // queued value, not the stale on-disk one.
    let from_queue = store
        .load_overload_notifications()
        .unwrap()
        .get(&authority_name)
        .copied();
    assert_eq!(
        from_queue,
        Some(80),
        "queued notifications must be visible via load_overload_notifications",
    );

    // The other end of the split: the same logical state held fully on disk
    // with nothing queued, as a freshly started authority sees it once the
    // queued commit has drained. A second, independent authority — empty
    // quarantine — with 80 persisted must read back the same value as the
    // queued case above. (Reusing the first authority would not test this:
    // its queued entry lingers, so the read would be disk(80)
    // overlaid by queue(80).)
    let fresh_state = TestAuthorityBuilder::new().build().await;
    let fresh_store = fresh_state.epoch_store_for_testing();
    let fresh_authority = fresh_store.name;
    flush_overload_notification(&fresh_store, fresh_authority, 80);

    let from_disk = fresh_store
        .load_overload_notifications()
        .unwrap()
        .get(&fresh_authority)
        .copied();
    assert_eq!(
        from_queue, from_disk,
        "load_overload_notifications must be invariant under the disk/queue split",
    );

    // The derived quorum percentage must agree with the disk-only view.
    assert_eq!(
        fresh_store.get_quorum_load_shedding_percentage().unwrap(),
        80,
    );
}

fn deny_proposal(
    authority: AuthorityName,
    generation: u64,
    proposed_rules: impl Into<DenyRuleSetKind>,
) -> TransactionDenyRuleProposalV2 {
    TransactionDenyRuleProposalV2 {
        authority,
        generation,
        proposed_rules: proposed_rules.into(),
    }
}

/// The switch set naming exactly `names`.
fn deny_switches_on(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn rules_denying_address(address: Address) -> DenyRuleSetKind {
    DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        ..Default::default()
    })
}

/// Sets one deny list entry or one switch on a rule set.
type SetDenyRuleField = Box<dyn Fn(&mut LatestDenyRuleSet)>;

/// Reopens `store` with the deny-rules object present, as the epoch after its
/// creation starts. The caller keeps a protocol config override alive for it.
fn reopen_with_deny_rules_object(
    authority_state: &AuthorityState,
    store: &AuthorityPerEpochStore,
    initial_shared_version: Version,
) -> Arc<AuthorityPerEpochStore> {
    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(initial_shared_version, DenyRuleSetKind::default());
    reopen_with_config(authority_state, store, epoch_start_configuration)
}

/// Reopens `store` over the same epoch DB, as a restart does.
pub(crate) fn reopen(
    authority_state: &AuthorityState,
    store: &AuthorityPerEpochStore,
) -> Arc<AuthorityPerEpochStore> {
    reopen_with_config(
        authority_state,
        store,
        (*store.epoch_start_configuration).clone(),
    )
}

/// [`reopen`], starting from `epoch_start_configuration` instead of the
/// store's own.
fn reopen_with_config(
    authority_state: &AuthorityState,
    store: &AuthorityPerEpochStore,
    epoch_start_configuration: EpochStartConfiguration,
) -> Arc<AuthorityPerEpochStore> {
    store.release_db_handles();
    wait_for_epoch_db_to_close();
    // The closed DB's RocksDB file lock is occasionally still held when the
    // open starts, which panics; over thousands of reopens in one process
    // that happens, so the open is tried a few times.
    const ATTEMPTS: u32 = 5;
    for attempt in 1..=ATTEMPTS {
        let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            AuthorityPerEpochStore::new(
                store.name,
                store.committee().clone(),
                &store.parent_path,
                store.db_options.clone(),
                store.metrics.clone(),
                epoch_start_configuration.clone(),
                authority_state.get_backing_package_store().clone(),
                store.execution_component.metrics(),
                store.signature_verifier.metrics.clone(),
                &ExpensiveSafetyCheckConfig::default(),
                store.chain,
                0,
            )
            .unwrap()
        }));
        match opened {
            Ok(reopened) => return reopened,
            Err(panic) if attempt == ATTEMPTS => std::panic::resume_unwind(panic),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    unreachable!("the last attempt returns or resumes its panic")
}

/// Blocks until no epoch DB is open in this process. Releasing the store's
/// handles does not close the DB at once: each column family's metrics task
/// holds it while a report is queued or running on a blocking thread, and
/// opening it again before then fails on the RocksDB lock. The count is per
/// process, which holds under nextest, one process per test.
fn wait_for_epoch_db_to_close() {
    let open_epoch_dbs = typed_store::DBMetrics::get()
        .op_metrics
        .rocksdb_num_active_db_handles
        .with_label_values(&["epoch"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while open_epoch_dbs.get() > 0 {
        assert!(
            Instant::now() < deadline,
            "the epoch DB should close once its metrics reports finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Empties every table a run of P-COOL post-consensus validation writes: the
/// handler object state and its attestation totals, the saved validation
/// decisions, the owned-object locks, the processed consensus messages, the
/// resume point and the commit the node switched to synced checkpoints after.
/// A [`reopen`] after it starts from an empty epoch.
#[cfg(not(msim))]
pub(crate) fn clear_pcool_validation_tables(store: &AuthorityPerEpochStore) -> IotaResult {
    let tables = store.tables()?;
    tables.handler_processed_objects.schedule_delete_all()?;
    tables.attestation_totals_by_commit.schedule_delete_all()?;
    tables.post_consensus_decisions.schedule_delete_all()?;
    tables
        .post_consensus_decision_candidates
        .schedule_delete_all()?;
    tables
        .owned_object_locked_transactions
        .schedule_delete_all()?;
    tables.consensus_message_processed.schedule_delete_all()?;
    tables.last_consensus_stats.schedule_delete_all()?;
    tables
        .last_commit_before_synced_checkpoint_execution
        .schedule_delete_all()?;
    Ok(())
}

/// Records a deny rule proposal through the same path
/// `process_consensus_transaction` will use: buffer it in
/// `ConsensusCommitOutput` and flush via `write_to_batch`. See
/// `flush_overload_notification`.
fn flush_deny_rule_proposal(
    store: &AuthorityPerEpochStore,
    proposal: TransactionDenyRuleProposalV2,
) {
    let mut output = ConsensusCommitOutput::new(0, 0);
    output.record_deny_rule_proposal(proposal.clone());
    output.set_default_commit_stats_for_testing();
    let mut batch: DBBatch = store.db_batch_for_test();
    output.write_to_batch(store, &mut batch).unwrap();
    batch.write().unwrap();
    store.apply_deny_rule_proposal_to_cache_for_test(proposal);
}

/// Deny list entries activate at f+1 supporting stake, kill switches at 2f+1,
/// and non-members contribute nothing. With the 4-validator equal-stake test
/// committee (2500 each, normalized to 10000): 2 supporters = 5000 clears
/// f+1 (3334) but not 2f+1 (6667); 3 supporters = 7500 clears both.
#[test]
fn compute_active_transaction_deny_rules_applies_stake_thresholds() {
    let (committee, keys) = Committee::new_simple_test_committee();
    let names: Vec<AuthorityName> = keys.iter().map(|key| key.public().into()).collect();
    let active_address = Address::new([1u8; 32]);
    let minority_address = Address::new([2u8; 32]);
    let non_member_address = Address::new([3u8; 32]);
    let active_object = ObjectId::new([4u8; 32]);
    let minority_object = ObjectId::new([5u8; 32]);
    let active_package = ObjectId::new([6u8; 32]);
    let minority_package = ObjectId::new([7u8; 32]);

    let mut proposals: BTreeMap<AuthorityName, TransactionDenyRuleProposalV2> = BTreeMap::new();
    // Two members support the `active_*` entries; switch support ranges from
    // 3 members (receiving/move authenticator) through 2 (shared object,
    // package publish) and 1 (user transaction) to 0 (package upgrade).
    proposals.insert(
        names[0],
        deny_proposal(
            names[0],
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                denied_addresses: [active_address, minority_address].into(),
                denied_objects: [active_object, minority_object].into(),
                denied_packages: [active_package, minority_package].into(),
                switches: deny_switches_on(&[
                    deny_switches::SHARED_OBJECT_DISABLED,
                    deny_switches::USER_TRANSACTION_DISABLED,
                    deny_switches::PACKAGE_PUBLISH_DISABLED,
                    deny_switches::RECEIVING_OBJECTS_DISABLED,
                    deny_switches::MOVE_AUTHENTICATOR_DISABLED,
                ]),
            }),
        ),
    );
    proposals.insert(
        names[1],
        deny_proposal(
            names[1],
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                denied_addresses: [active_address].into(),
                denied_objects: [active_object].into(),
                denied_packages: [active_package].into(),
                switches: deny_switches_on(&[
                    deny_switches::SHARED_OBJECT_DISABLED,
                    deny_switches::PACKAGE_PUBLISH_DISABLED,
                    deny_switches::RECEIVING_OBJECTS_DISABLED,
                    deny_switches::MOVE_AUTHENTICATOR_DISABLED,
                ]),
            }),
        ),
    );
    proposals.insert(
        names[2],
        deny_proposal(
            names[2],
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                switches: deny_switches_on(&[
                    deny_switches::RECEIVING_OBJECTS_DISABLED,
                    deny_switches::MOVE_AUTHENTICATOR_DISABLED,
                ]),
                ..Default::default()
            }),
        ),
    );
    // A non-member's proposal must weigh 0.
    let non_member = AuthorityName::ZERO;
    proposals.insert(
        non_member,
        deny_proposal(
            non_member,
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                denied_addresses: [non_member_address, minority_address].into(),
                denied_objects: [minority_object].into(),
                denied_packages: [minority_package].into(),
                switches: deny_switches_on(&[
                    deny_switches::USER_TRANSACTION_DISABLED,
                    deny_switches::PACKAGE_UPGRADE_DISABLED,
                ]),
            }),
        ),
    );

    let active =
        AuthorityPerEpochStore::compute_active_transaction_deny_rules(&proposals, &committee);
    // Deny lists: 5000 >= f+1 active; 2500 (+0 from the non-member) < f+1.
    assert!(active.denied_addresses().contains(&active_address));
    assert!(!active.denied_addresses().contains(&minority_address));
    assert!(!active.denied_addresses().contains(&non_member_address));
    assert!(active.denied_objects().contains(&active_object));
    assert!(!active.denied_objects().contains(&minority_object));
    assert!(active.denied_packages().contains(&active_package));
    assert!(!active.denied_packages().contains(&minority_package));
    // Kill switches: 7500 >= 2f+1 on; 5000, 2500 (+0), and 0 stay off.
    assert!(
        active
            .switches()
            .contains(deny_switches::RECEIVING_OBJECTS_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::MOVE_AUTHENTICATOR_DISABLED)
    );
    assert!(
        !active
            .switches()
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    );
    assert!(
        !active
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert!(
        !active
            .switches()
            .contains(deny_switches::PACKAGE_PUBLISH_DISABLED)
    );
    assert!(
        !active
            .switches()
            .contains(deny_switches::PACKAGE_UPGRADE_DISABLED)
    );
}

/// A switch is active once 2f+1 stake names it, whatever its name, so the
/// switches added after the first version follow the same threshold. With the
/// 4-validator equal-stake test committee, 2 supporters stay below 2f+1 and 3
/// clear it.
#[test]
fn compute_active_transaction_deny_rules_applies_the_switch_threshold_to_every_name() {
    let (committee, keys) = Committee::new_simple_test_committee();
    let names: Vec<AuthorityName> = keys.iter().map(|key| key.public().into()).collect();
    for switch in [
        deny_switches::CLAIM_ACCOUNT_DISABLED,
        deny_switches::BUILTIN_AUTHENTICATOR_DISABLED,
    ] {
        let rules = DenyRuleSetKind::from(LatestDenyRuleSet {
            switches: deny_switches_on(&[switch]),
            ..Default::default()
        });
        let mut proposals = BTreeMap::new();
        for name in &names[..2] {
            proposals.insert(*name, deny_proposal(*name, 1, rules.clone()));
        }
        let active =
            AuthorityPerEpochStore::compute_active_transaction_deny_rules(&proposals, &committee);
        assert!(!active.switches().contains(switch), "{switch} below 2f+1");

        proposals.insert(names[2], deny_proposal(names[2], 1, rules.clone()));
        let active =
            AuthorityPerEpochStore::compute_active_transaction_deny_rules(&proposals, &committee);
        assert_eq!(active, rules, "{switch} at 2f+1");
    }
}

/// The enforcement union keeps every mirrored on-chain entry and switch
/// active regardless of the proposal-derived aggregate, so rules carry
/// across the epoch boundary before supporters re-announce.
#[test]
fn union_deny_rule_sets_keeps_mirrored_state_active() {
    use crate::authority::authority_per_epoch_store::union_deny_rule_sets;

    // Every list gets a mirrored-only, an aggregate-only, and a shared entry.
    // Each side turns on three switches of its own.
    let shared = Address::new([1u8; 32]);
    let mirrored = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [shared, Address::new([2u8; 32])].into(),
        denied_objects: [ObjectId::new([3u8; 32])].into(),
        denied_packages: [ObjectId::new([4u8; 32])].into(),
        switches: deny_switches_on(&[
            deny_switches::PACKAGE_PUBLISH_DISABLED,
            deny_switches::SHARED_OBJECT_DISABLED,
            deny_switches::RECEIVING_OBJECTS_DISABLED,
        ]),
    });
    let aggregate = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [shared, Address::new([5u8; 32])].into(),
        denied_objects: [ObjectId::new([6u8; 32])].into(),
        denied_packages: [ObjectId::new([7u8; 32])].into(),
        switches: deny_switches_on(&[
            deny_switches::PACKAGE_UPGRADE_DISABLED,
            deny_switches::USER_TRANSACTION_DISABLED,
            deny_switches::MOVE_AUTHENTICATOR_DISABLED,
        ]),
    });

    let active = union_deny_rule_sets(aggregate, &mirrored);
    assert_eq!(
        *active.denied_addresses(),
        [shared, Address::new([2u8; 32]), Address::new([5u8; 32])].into()
    );
    assert_eq!(
        *active.denied_objects(),
        [ObjectId::new([3u8; 32]), ObjectId::new([6u8; 32])].into()
    );
    assert_eq!(
        *active.denied_packages(),
        [ObjectId::new([4u8; 32]), ObjectId::new([7u8; 32])].into()
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::PACKAGE_PUBLISH_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::PACKAGE_UPGRADE_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::RECEIVING_OBJECTS_DISABLED)
    );
    assert!(
        active
            .switches()
            .contains(deny_switches::MOVE_AUTHENTICATOR_DISABLED)
    );

    // An empty aggregate changes nothing. A fresh epoch starts this way.
    // This also pins the switches the mirror leaves off.
    let active = union_deny_rule_sets(DenyRuleSetKind::default(), &mirrored);
    assert_eq!(active, mirrored);
}

/// `announced_deny_rule_stake` sums the committee stake behind recorded
/// proposals: empty proposals count as announcements, non-members weigh 0.
#[tokio::test]
async fn announced_deny_rule_stake_counts_recorded_proposals() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;

    assert_eq!(store.announced_deny_rule_stake(), 0);

    // A non-member's recorded proposal contributes no stake.
    flush_deny_rule_proposal(
        &store,
        deny_proposal(AuthorityName::ZERO, 1, DenyRuleSetKind::default()),
    );
    assert_eq!(store.announced_deny_rule_stake(), 0);

    // An empty proposal is an announcement: the single-validator test
    // committee holds all stake.
    flush_deny_rule_proposal(&store, deny_proposal(me, 1, DenyRuleSetKind::default()));
    assert_eq!(
        store.announced_deny_rule_stake(),
        store.committee().total_votes()
    );
}

/// A proposal replaces the recorded one from the same authority only when its
/// generation is strictly newer, both across commits
/// (`should_record_deny_rule_proposal`) and within one commit
/// (`ConsensusCommitOutput::record_deny_rule_proposal`).
#[tokio::test]
async fn deny_rule_proposals_dedup_by_strictly_newer_generation() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let old_rules = rules_denying_address(Address::new([1u8; 32]));
    let new_rules = rules_denying_address(Address::new([2u8; 32]));

    flush_deny_rule_proposal(&store, deny_proposal(me, 5, old_rules.clone()));
    assert!(!store.should_record_deny_rule_proposal(&deny_proposal(me, 3, new_rules.clone())));
    assert!(!store.should_record_deny_rule_proposal(&deny_proposal(me, 5, new_rules.clone())));
    assert!(store.should_record_deny_rule_proposal(&deny_proposal(me, 6, new_rules.clone())));

    // Within one commit the output itself keeps only the newest generation.
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(deny_proposal(me, 8, new_rules.clone()));
    output.record_deny_rule_proposal(deny_proposal(me, 7, old_rules.clone()));
    output.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(output);

    let recorded = store.load_deny_rule_proposals().unwrap();
    assert_eq!(recorded.get(&me).unwrap().generation, 8);
    assert_eq!(recorded.get(&me).unwrap().proposed_rules, new_rules);

    // The staleness check must see the queued generation (8), not the flushed
    // one (5).
    assert!(!store.should_record_deny_rule_proposal(&deny_proposal(me, 7, new_rules.clone())));
    assert!(!store.should_record_deny_rule_proposal(&deny_proposal(me, 8, new_rules.clone())));
    assert!(store.should_record_deny_rule_proposal(&deny_proposal(me, 9, new_rules.clone())));

    // A newer generation recorded after an older one replaces it.
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(deny_proposal(me, 9, old_rules));
    output.record_deny_rule_proposal(deny_proposal(me, 10, new_rules.clone()));
    output.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(output);

    let recorded = store.load_deny_rule_proposals().unwrap();
    assert_eq!(recorded.get(&me).unwrap().generation, 10);
    assert_eq!(recorded.get(&me).unwrap().proposed_rules, new_rules);
}

/// `update_active_transaction_deny_rules` recomputes from the recorded
/// proposals and reports whether the active set changed. A newer full-state
/// proposal that omits an entry withdraws that vote, deactivating the entry
/// (drop-to-remove).
#[tokio::test]
async fn update_active_transaction_deny_rules_drops_withdrawn_rules() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    // The single-validator test committee holds all stake, clearing both
    // thresholds alone.
    let me = store.name;
    let address = Address::new([1u8; 32]);

    assert_eq!(
        *store.get_active_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );
    assert!(!store.update_active_transaction_deny_rules().unwrap());

    flush_deny_rule_proposal(
        &store,
        deny_proposal(
            me,
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                denied_addresses: [address].into(),
                switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
                ..Default::default()
            }),
        ),
    );
    assert!(store.update_active_transaction_deny_rules().unwrap());
    let active = store.get_active_transaction_deny_rules();
    assert!(active.denied_addresses().contains(&address));
    assert!(
        active
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );

    // Newer proposal without the switch withdraws it; the address stays.
    flush_deny_rule_proposal(&store, deny_proposal(me, 2, rules_denying_address(address)));
    assert!(store.update_active_transaction_deny_rules().unwrap());
    let active = store.get_active_transaction_deny_rules();
    assert!(active.denied_addresses().contains(&address));
    assert!(
        !active
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );

    // An empty proposal withdraws everything.
    flush_deny_rule_proposal(&store, deny_proposal(me, 3, DenyRuleSetKind::default()));
    assert!(store.update_active_transaction_deny_rules().unwrap());
    assert_eq!(
        *store.get_active_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );
    assert!(!store.update_active_transaction_deny_rules().unwrap());
}

/// `load_deny_rule_proposals` must return the same map whether an authority's
/// newest proposal lives in the persisted `deny_rule_proposals_v2` DBMap or in a
/// still-queued `ConsensusCommitOutput`. See
/// `test_load_overload_notifications_invariant_under_disk_queue_split`.
#[tokio::test]
async fn load_deny_rule_proposals_invariant_under_disk_queue_split() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;

    // Disk holds an earlier proposal.
    flush_deny_rule_proposal(
        &store,
        deny_proposal(me, 1, rules_denying_address(Address::new([1u8; 32]))),
    );

    // A later commit's proposal is queued, not yet flushed; the read must
    // surface it over the stale on-disk one.
    let queued_rules = rules_denying_address(Address::new([2u8; 32]));
    let mut later = ConsensusCommitOutput::default();
    later.record_deny_rule_proposal(deny_proposal(me, 2, queued_rules.clone()));
    later.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(later);

    let from_queue = store.load_deny_rule_proposals().unwrap();
    assert_eq!(from_queue.get(&me).unwrap().generation, 2);
    assert_eq!(from_queue.get(&me).unwrap().proposed_rules, queued_rules);

    // The same logical state held fully on disk with nothing queued, as a
    // freshly started authority sees it.
    let fresh_state = TestAuthorityBuilder::new().build().await;
    let fresh_store = fresh_state.epoch_store_for_testing();
    let fresh_me = fresh_store.name;
    flush_deny_rule_proposal(
        &fresh_store,
        deny_proposal(fresh_me, 2, queued_rules.clone()),
    );

    let from_disk = fresh_store.load_deny_rule_proposals().unwrap();
    assert_eq!(from_disk.get(&fresh_me).unwrap().generation, 2);
    assert_eq!(
        from_disk.get(&fresh_me).unwrap().proposed_rules,
        queued_rules
    );
}

/// A restart must resume with the persisted deny rules: reopening the epoch
/// store over the same DB re-seeds the proposal cache and derives the active
/// set from the `deny_rule_proposals_v2` table alone, with no cache priming or
/// update call.
#[tokio::test]
async fn restart_seed_restores_persisted_deny_rules() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let address = Address::new([1u8; 32]);
    let rules = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    flush_deny_rule_proposal(&store, deny_proposal(me, 1, rules.clone()));

    // Reopen over the same epoch DB, as a restart does.
    store.release_db_handles();
    let reopened = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        (*store.epoch_start_configuration).clone(),
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();

    let persisted = reopened.load_deny_rule_proposals().unwrap();
    assert_eq!(persisted.get(&me).unwrap().generation, 1);
    assert_eq!(persisted.get(&me).unwrap().proposed_rules, rules);
    let active = reopened.get_active_transaction_deny_rules();
    assert!(active.denied_addresses().contains(&address));
    assert!(
        active
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
}

/// Under `TotalComputationUnits`, the estimated execution duration is the
/// attested computation units when present, and `gas_budget / gas_price`
/// otherwise.
#[test]
fn test_get_estimated_execution_duration_total_computation_units_mode() {
    let params = CongestionControlParameters::new_for_test(
        PerObjectCongestionControlMode::TotalComputationUnits,
        false,           // congestion_control_min_free_execution_slot
        Some(1_000_000), // max_execution_duration_per_commit
        Some(0),         // max_congestion_limit_overshoot_per_commit
        0,               // max_gas_price (irrelevant here)
        false,           // use_congestion_limit_overshoot_in_gas_price_feedback_mechanism
        true,            // use_separate_gas_price_feedback_mechanism_for_randomness
    );

    let gas_budget = 12_345;
    let attested_units = 9_876;

    // Attested transaction returns its attested computation units.
    let attested_tx = attest(
        build_transaction(&[], gas_budget, TEST_ONLY_GAS_PRICE),
        attested_units,
    );
    assert_eq!(
        params.get_estimated_execution_duration(&attested_tx),
        attested_units,
    );

    // Unattested transaction falls back to gas_budget converted to gas units.
    let unattested_tx = build_transaction(&[], gas_budget, TEST_ONLY_GAS_PRICE);
    assert_eq!(
        params.get_estimated_execution_duration(&unattested_tx),
        gas_budget / TEST_ONLY_GAS_PRICE,
    );

    // Unattested transaction with a zero gas price: the `gas_budget / gas_price`
    // fallback must not divide by zero.
    let zero_gas_price_tx = build_transaction(&[], gas_budget, 0);
    assert_eq!(
        params.get_estimated_execution_duration(&zero_gas_price_tx),
        0,
    );

    // An attestation with zero computation units should not use the gas-budget
    // fallback.
    let zero_cost_attested_tx = attest(build_transaction(&[], gas_budget, TEST_ONLY_GAS_PRICE), 0);
    assert_eq!(
        params.get_estimated_execution_duration(&zero_cost_attested_tx),
        0,
    );
}

/// Attaches a validator attestation with the given `computation_units`
/// to a transaction produced by `build_transaction`.
fn attest(
    tx: VerifiedExecutableAttestedTransaction,
    computation_units: u64,
) -> VerifiedExecutableAttestedTransaction {
    let (inner, _) = tx.into_parts();
    VerifiedExecutableAttestedTransaction::new(
        inner,
        AttestationSource::Attestation {
            attestation: Attestation::Authority {
                payload: AttestationData::V1 {
                    computation_units,
                    shared_object_versions: vec![],
                },
                authority_index: 0,
            },
            sequenced_at: ExecutionIndices::default(),
        },
    )
}

/// Within `TotalComputationUnits` mode, a commit of attested transactions is
/// scheduled differently from a commit of the same transactions without an
/// attestation: attested txs use the (cheap) attested computation units, while
/// unattested txs fall back to the (much larger) gas budget per the documented
/// fallback in `get_estimated_execution_duration`.
///
/// Note this is an in-mode contrast, not a production comparison: under
/// `TotalTxCount` (the production default for chains without validator
/// attestation), unattested txs are billed at one unit each.
#[test]
fn test_total_computation_units_attested_vs_unattested_commit_scheduling() {
    // Per-commit limit is large enough to schedule three attested transactions
    // (30 units each → cumulative 90) but too small to schedule even a single
    // unattested transaction whose gas budget converts to 200 gas units
    // (`gas_budget / gas_price`) > limit 100.
    const MAX_EXECUTION_DURATION_PER_COMMIT: u64 = 100;
    const TX_GAS_BUDGET: u64 = 200 * TEST_ONLY_GAS_PRICE;
    const TX_ATTESTED_UNITS: u64 = 30;

    let params = CongestionControlParameters::new_for_test(
        PerObjectCongestionControlMode::TotalComputationUnits,
        false,                                   // min_free_execution_slot
        Some(MAX_EXECUTION_DURATION_PER_COMMIT), // max_execution_duration_per_commit
        Some(0),                                 // overshoot
        0,                                       // max_gas_price (irrelevant)
        false,
        true,
    );

    let shared_obj = ObjectId::random();

    // --- Attested commit: three transactions all schedule, end-to-end. ---
    let mut tracker = SharedObjectCongestionTracker::new(
        std::iter::empty(),
        Vec::new(),
        std::iter::empty(),
        params.clone(),
    );
    for i in 0..3 {
        let tx = attest(
            build_transaction(&[(shared_obj, true)], TX_GAS_BUDGET, TEST_ONLY_GAS_PRICE),
            TX_ATTESTED_UNITS,
        );
        let shared_input_objects = tx.shared_input_objects();
        tracker.initialize_object_execution_slots(&shared_input_objects);
        match tracker.try_schedule(&tx, &HashMap::new(), 0) {
            SequencingResult::Schedule(start_time) => {
                assert_eq!(
                    start_time,
                    i * TX_ATTESTED_UNITS,
                    "attested tx #{i} should be scheduled back-to-back",
                );
                tracker.bump_object_execution_slots(&tx, start_time);
            }
            SequencingResult::Defer(_, congested) => {
                panic!("attested tx #{i} should schedule, got defer on {congested:?}")
            }
            SequencingResult::DeferForDependency(..) => {
                panic!("attested tx #{i} has no dependency to defer for")
            }
        }
    }

    // --- Unattested commit: the very first transaction defers. ---
    let mut tracker = SharedObjectCongestionTracker::new(
        std::iter::empty(),
        Vec::new(),
        std::iter::empty(),
        params,
    );
    let tx = build_transaction(&[(shared_obj, true)], TX_GAS_BUDGET, TEST_ONLY_GAS_PRICE);
    tracker.initialize_object_execution_slots(&tx.shared_input_objects());
    match tracker.try_schedule(&tx, &HashMap::new(), 0) {
        SequencingResult::Defer(_, congested) => {
            assert_eq!(congested, vec![shared_obj]);
        }
        SequencingResult::Schedule(start_time) => {
            panic!("unattested tx should defer, got schedule at {start_time}");
        }
        SequencingResult::DeferForDependency(..) => {
            panic!("unattested tx has no dependency to defer for");
        }
    }
}
/// `compute_removable_transaction_deny_rules` releases a mirrored entry only
/// once 2f+1 stake has announced without it and a mirrored switch only once
/// f+1 has; stake that has not announced counts neither way, non-members
/// weigh 0. With 10 validators of 1000 stake each, 2f+1 is 7 validators
/// and f+1 is 4. The address shows why a quorum of announcements is not
/// enough: 7 announced with 1 supporter leave 3 silent validators that can
/// still lift the entry to f+1.
#[test]
fn compute_removable_transaction_deny_rules_waits_for_explicit_non_support() {
    let (committee, keys) = Committee::new_simple_test_committee_of_size(10);
    let names: Vec<AuthorityName> = keys.iter().map(|key| key.public().into()).collect();
    let address = Address::new([1u8; 32]);
    let mirror = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    // Validators 0..4 deny the address; validators 0..7 support the switch.
    let proposal = |index: usize| {
        deny_proposal(
            names[index],
            1,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                denied_addresses: (index < 4).then_some(address).into_iter().collect(),
                switches: if index < 7 {
                    deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED])
                } else {
                    BTreeSet::new()
                },
                ..Default::default()
            }),
        )
    };
    let active = |proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposalV2>| {
        AuthorityPerEpochStore::compute_active_transaction_deny_rules(proposals, &committee)
    };
    let removable = |proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposalV2>| {
        AuthorityPerEpochStore::compute_removable_transaction_deny_rules(
            proposals, &committee, &mirror,
        )
    };

    // No announcement yet: nothing is removable.
    let mut proposals = BTreeMap::new();
    assert_eq!(removable(&proposals), DenyRuleSetKind::default());

    // Validators 3..10 announce first, one supporting the address and four
    // the switch. Neither is removable: the 3 silent validators could still
    // lift both. A non-member changes nothing.
    for index in 3..10 {
        let announced = proposal(index);
        proposals.insert(announced.authority, announced);
    }
    proposals.insert(
        AuthorityName::ZERO,
        deny_proposal(AuthorityName::ZERO, 1, DenyRuleSetKind::default()),
    );
    let aggregate = active(&proposals);
    assert!(!aggregate.denied_addresses().contains(&address));
    assert!(
        !aggregate
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(removable(&proposals), DenyRuleSetKind::default());

    // The silent validators announce: both reach their activation threshold.
    for index in 0..3 {
        let announced = proposal(index);
        proposals.insert(announced.authority, announced);
    }
    let aggregate = active(&proposals);
    assert!(aggregate.denied_addresses().contains(&address));
    assert!(
        aggregate
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(removable(&proposals), DenyRuleSetKind::default());

    // One supporter of each withdraws: 7 validators have announced without
    // the address and 4 without the switch.
    proposals.insert(
        names[0],
        deny_proposal(
            names[0],
            2,
            DenyRuleSetKind::from(LatestDenyRuleSet {
                switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
                ..Default::default()
            }),
        ),
    );
    proposals.insert(
        names[6],
        deny_proposal(names[6], 2, DenyRuleSetKind::default()),
    );
    let aggregate = active(&proposals);
    assert!(!aggregate.denied_addresses().contains(&address));
    assert!(
        !aggregate
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(removable(&proposals), mirror);
}

/// Each deny list and each switch becomes removable on its own at the exact
/// stake cutoff: a list entry once 6667 stake has announced without it and
/// not at 6666, a switch at 3334 and not at 3333. One field at a time, so a
/// wiring mistake between fields cannot cancel out.
#[test]
fn compute_removable_transaction_deny_rules_cuts_over_per_field_at_the_exact_stake() {
    let (members, keys) = Committee::new_simple_test_committee_of_size(3);
    let names: Vec<AuthorityName> = keys.iter().map(|key| key.public().into()).collect();
    let total = members.total_votes();
    let quorum = members.quorum_threshold();
    let validity = members.validity_threshold();

    let fields: Vec<(u64, SetDenyRuleField)> = vec![
        (
            quorum,
            Box::new(|rules| {
                rules.denied_addresses.insert(Address::new([1u8; 32]));
            }),
        ),
        (
            quorum,
            Box::new(|rules| {
                rules.denied_objects.insert(ObjectId::new([2u8; 32]));
            }),
        ),
        (
            quorum,
            Box::new(|rules| {
                rules.denied_packages.insert(ObjectId::new([3u8; 32]));
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::PACKAGE_PUBLISH_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::PACKAGE_UPGRADE_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::SHARED_OBJECT_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::USER_TRANSACTION_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::RECEIVING_OBJECTS_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::MOVE_AUTHENTICATOR_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned());
            }),
        ),
        (
            validity,
            Box::new(|rules| {
                rules
                    .switches
                    .insert(deny_switches::BUILTIN_AUTHENTICATOR_DISABLED.to_owned());
            }),
        ),
    ];
    for (cutoff, set) in fields {
        let mut only = LatestDenyRuleSet::default();
        set(&mut only);
        let only = DenyRuleSetKind::from(only);
        // The supporter holds the rest of the stake, so non-support reaches
        // the cutoff exactly when the one-unit validator announces.
        let committee = Committee::new_for_testing_with_normalized_voting_power(
            members.epoch,
            [
                (names[0], cutoff - 1),
                (names[1], 1),
                (names[2], total - cutoff),
            ]
            .into(),
        );
        let removable = |proposals: &BTreeMap<AuthorityName, TransactionDenyRuleProposalV2>| {
            AuthorityPerEpochStore::compute_removable_transaction_deny_rules(
                proposals, &committee, &only,
            )
        };

        let mut proposals = BTreeMap::new();
        proposals.insert(names[2], deny_proposal(names[2], 1, only.clone()));
        proposals.insert(
            names[0],
            deny_proposal(names[0], 1, DenyRuleSetKind::default()),
        );
        assert_eq!(
            removable(&proposals),
            DenyRuleSetKind::default(),
            "one stake unit short of the cutoff must hold {only:?}"
        );

        proposals.insert(
            names[1],
            deny_proposal(names[1], 1, DenyRuleSetKind::default()),
        );
        assert_eq!(
            removable(&proposals),
            only,
            "the cutoff must release exactly {only:?}"
        );
    }
}

/// Over random committees, stake splits and announcement sets, what is
/// removable is not active and stays inactive even if every validator still
/// to announce then supports it. What is held back could still be activated
/// that way. Covers the normalized thresholds under rounding, which the
/// equal-stake examples cannot.
#[test]
fn removable_deny_rules_cannot_be_reactivated_by_silent_stake() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    let mut rng = StdRng::seed_from_u64(7);
    let address = Address::new([1u8; 32]);
    let mirror = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    let supporting = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    for _ in 0..500 {
        let size = rng.random_range(1..=12);
        let (members, keys) = Committee::new_simple_test_committee_of_size(size);
        let committee = Committee::new_for_testing_with_normalized_voting_power(
            members.epoch,
            keys.iter()
                .map(|key| (AuthorityName::from(key.public()), rng.random_range(1..=100)))
                .collect(),
        );
        let names: Vec<AuthorityName> = keys.iter().map(|key| key.public().into()).collect();

        let mut proposals = BTreeMap::new();
        let mut silent = Vec::new();
        for name in &names {
            match rng.random_range(0..3) {
                0 => silent.push(*name),
                1 => {
                    proposals.insert(*name, deny_proposal(*name, 1, DenyRuleSetKind::default()));
                }
                _ => {
                    proposals.insert(*name, deny_proposal(*name, 1, supporting.clone()));
                }
            }
        }
        let removable = AuthorityPerEpochStore::compute_removable_transaction_deny_rules(
            &proposals, &committee, &mirror,
        );
        let active =
            AuthorityPerEpochStore::compute_active_transaction_deny_rules(&proposals, &committee);
        let entry_removable = removable.denied_addresses().contains(&address);
        let switch_removable = removable
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED);
        assert!(!(entry_removable && active.denied_addresses().contains(&address)));
        assert!(
            !(switch_removable
                && active
                    .switches()
                    .contains(deny_switches::USER_TRANSACTION_DISABLED))
        );

        for name in silent {
            proposals.insert(name, deny_proposal(name, 1, supporting.clone()));
        }
        let active =
            AuthorityPerEpochStore::compute_active_transaction_deny_rules(&proposals, &committee);
        assert!(
            !(entry_removable && active.denied_addresses().contains(&address)),
            "a removable entry was reactivated by the silent stake"
        );
        assert!(
            !(switch_removable
                && active
                    .switches()
                    .contains(deny_switches::USER_TRANSACTION_DISABLED)),
            "a removable switch was reactivated by the silent stake"
        );
        assert!(
            entry_removable || active.denied_addresses().contains(&address),
            "an entry was held back although the silent stake could not activate it"
        );
        assert!(
            switch_removable
                || active
                    .switches()
                    .contains(deny_switches::USER_TRANSACTION_DISABLED),
            "a switch was held back although the silent stake could not activate it"
        );
    }
}

/// `compute_deny_rule_update_chunks` removes each deny list and each switch
/// on its own, so a swapped field in its wiring cannot cancel out. With the
/// field in the mirror and removable, the one chunk removes exactly it. With
/// nothing removable, no chunk is produced and the field stays.
#[test]
fn deny_rule_update_chunks_remove_each_field_on_its_own() {
    let version = Version::from_u64(5);
    let fields: Vec<SetDenyRuleField> = vec![
        Box::new(|rules| {
            rules.denied_addresses.insert(Address::new([1u8; 32]));
        }),
        Box::new(|rules| {
            rules.denied_objects.insert(ObjectId::new([2u8; 32]));
        }),
        Box::new(|rules| {
            rules.denied_packages.insert(ObjectId::new([3u8; 32]));
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::PACKAGE_PUBLISH_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::PACKAGE_UPGRADE_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::SHARED_OBJECT_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::USER_TRANSACTION_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::RECEIVING_OBJECTS_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::MOVE_AUTHENTICATOR_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned());
        }),
        Box::new(|rules| {
            rules
                .switches
                .insert(deny_switches::BUILTIN_AUTHENTICATOR_DISABLED.to_owned());
        }),
    ];
    let nothing = DenyRuleSetKind::default();
    for set in fields {
        let mut only = LatestDenyRuleSet::default();
        set(&mut only);
        let only = DenyRuleSetKind::from(only);

        let (chunks, target) =
            compute_deny_rule_update_chunks(&nothing, &only, &nothing, 1000, 7, 42, version);
        assert!(chunks.is_empty(), "nothing removable must hold {only:?}");
        assert_eq!(target, only);

        let (chunks, target) =
            compute_deny_rule_update_chunks(&nothing, &only, &only, 1000, 7, 42, version);
        assert_eq!(chunks.len(), 1, "removing {only:?}");
        let chunk = &chunks[0];
        assert!(chunk.added_addresses.is_empty());
        assert!(chunk.added_objects.is_empty());
        assert!(chunk.added_packages.is_empty());
        // Lists leave through the removed sets, switches through their
        // absolute state in the chunk.
        let removed = DenyRuleSetKind::from(LatestDenyRuleSet {
            denied_addresses: chunk.removed_addresses.clone(),
            denied_objects: chunk.removed_objects.clone(),
            denied_packages: chunk.removed_packages.clone(),
            ..Default::default()
        });
        let lists = DenyRuleSetKind::from(LatestDenyRuleSet {
            denied_addresses: only.denied_addresses().clone(),
            denied_objects: only.denied_objects().clone(),
            denied_packages: only.denied_packages().clone(),
            ..Default::default()
        });
        assert_eq!(removed, lists, "removing {only:?}");
        assert!(chunk.switches.is_empty(), "removing {only:?}");
        assert_eq!(target, nothing);
    }
}

/// `compute_deny_rule_update_chunks` decision table: no diff yields no
/// chunks; additions and switch activations always apply; entry removals and
/// switch deactivations apply only for the removable part of the mirror.
#[test]
fn deny_rule_update_chunks_remove_only_the_removable() {
    let staying = Address::new([1u8; 32]);
    let leaving = Address::new([2u8; 32]);
    let arriving = Address::new([3u8; 32]);
    let mirror = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [staying, leaving].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    let aggregate = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [staying, arriving].into(),
        switches: deny_switches_on(&[deny_switches::SHARED_OBJECT_DISABLED]),
        ..Default::default()
    });
    let nothing = DenyRuleSetKind::default();
    let version = Version::from_u64(5);

    // Object already up to date: nothing to inject, whatever is removable.
    for removable in [&nothing, &mirror] {
        let (chunks, target) =
            compute_deny_rule_update_chunks(&mirror, &mirror, removable, 1000, 7, 42, version);
        assert!(chunks.is_empty());
        assert_eq!(target, mirror);
    }

    // Nothing removable: the arriving address and the newly active switch go
    // out, but the leaving address stays and the mirrored switch stays on.
    let (chunks, target) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &nothing, 1000, 7, 42, version);
    assert_eq!(chunks.len(), 1);
    let chunk = &chunks[0];
    assert_eq!(chunk.epoch, 7);
    assert_eq!(chunk.round, 42);
    assert_eq!(chunk.deny_rules_obj_initial_shared_version, version);
    assert_eq!(chunk.added_addresses, [arriving].into());
    assert!(chunk.removed_addresses.is_empty());
    assert!(
        chunk
            .switches
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    );
    assert!(
        chunk
            .switches
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(
        *target.denied_addresses(),
        [staying, leaving, arriving].into()
    );
    assert!(
        target
            .switches()
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    );
    assert!(
        target
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );

    // The whole mirror removable: the full diff applies and the object
    // reaches the aggregate exactly. The staying address is removable too,
    // but the aggregate still carries it.
    let (chunks, target) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &mirror, 1000, 7, 42, version);
    assert_eq!(chunks.len(), 1);
    let chunk = &chunks[0];
    assert_eq!(chunk.added_addresses, [arriving].into());
    assert_eq!(chunk.removed_addresses, [leaving].into());
    assert!(
        chunk
            .switches
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    );
    assert!(
        !chunk
            .switches
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(target, aggregate);

    // Only the entries removable: the leaving address goes while the
    // mirrored switch stays on.
    let entries_only = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: mirror.denied_addresses().clone(),
        ..Default::default()
    });
    let (chunks, target) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &entries_only, 1000, 7, 42, version);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].removed_addresses, [leaving].into());
    assert!(
        chunks[0]
            .switches
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
    assert_eq!(*target.denied_addresses(), [staying, arriving].into());
    assert!(
        target
            .switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );

    // A switch deactivation alone is also held until the switch is removable.
    let switch_off = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: mirror.denied_addresses().clone(),
        ..Default::default()
    });
    let (chunks, target) =
        compute_deny_rule_update_chunks(&switch_off, &mirror, &nothing, 1000, 7, 42, version);
    assert!(chunks.is_empty());
    assert_eq!(target, mirror);
    let (chunks, _) =
        compute_deny_rule_update_chunks(&switch_off, &mirror, &mirror, 1000, 7, 42, version);
    assert_eq!(chunks.len(), 1);
    assert!(
        !chunks[0]
            .switches
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    );
}

/// A delta larger than the per-transaction limit splits into disjoint chunks
/// that reassemble to the full diff, each within the limit and carrying the
/// same switch states — and the split is deterministic.
#[test]
fn deny_rule_update_chunks_split_deterministically() {
    let mirror = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_packages: (0..2u8).map(|i| ObjectId::new([100 + i; 32])).collect(),
        ..Default::default()
    });
    let aggregate = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: (0..5u8).map(|i| Address::new([i; 32])).collect(),
        denied_objects: (0..3u8).map(|i| ObjectId::new([50 + i; 32])).collect(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });
    let version = Version::from_u64(5);

    // 5 added addresses + 3 added objects + 2 removed packages = 10 entries.
    let (chunks, target) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &mirror, 3, 7, 42, version);
    assert_eq!(chunks.len(), 4);
    assert_eq!(target, aggregate);

    let mut added_addresses = std::collections::BTreeSet::new();
    let mut added_objects = std::collections::BTreeSet::new();
    let mut removed_packages = std::collections::BTreeSet::new();
    for chunk in &chunks {
        let entries = chunk.added_addresses.len()
            + chunk.removed_addresses.len()
            + chunk.added_objects.len()
            + chunk.removed_objects.len()
            + chunk.added_packages.len()
            + chunk.removed_packages.len();
        assert!(entries <= 3);
        // Disjointness: no entry may appear in two chunks.
        for key in &chunk.added_addresses {
            assert!(added_addresses.insert(*key));
        }
        for key in &chunk.added_objects {
            assert!(added_objects.insert(*key));
        }
        for key in &chunk.removed_packages {
            assert!(removed_packages.insert(*key));
        }
        assert!(chunk.removed_addresses.is_empty());
        assert!(chunk.removed_objects.is_empty());
        assert!(chunk.added_packages.is_empty());
        // Every chunk carries the absolute switch states and target object.
        assert!(
            chunk
                .switches
                .contains(deny_switches::USER_TRANSACTION_DISABLED)
        );
        assert_eq!(chunk.epoch, 7);
        assert_eq!(chunk.round, 42);
        assert_eq!(chunk.deny_rules_obj_initial_shared_version, version);
    }
    assert_eq!(added_addresses, *aggregate.denied_addresses());
    assert_eq!(added_objects, *aggregate.denied_objects());
    assert_eq!(removed_packages, *mirror.denied_packages());

    // Same inputs, same chunks.
    let (again, _) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &mirror, 3, 7, 42, version);
    assert_eq!(chunks, again);

    // A zero limit is clamped to one entry per transaction.
    let (chunks, _) =
        compute_deny_rule_update_chunks(&aggregate, &mirror, &mirror, 0, 7, 42, version);
    assert_eq!(chunks.len(), 10);
}

/// A mid-epoch restart resumes from the persisted mirror row — written
/// atomically with each injecting commit — not from the epoch-start seed,
/// which is stale once injections have advanced the object.
#[tokio::test]
async fn restart_recovers_the_deny_rule_mirror() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let address = Address::new([7u8; 32]);

    // Fresh epoch: no persisted row, the mirror starts from the seed.
    assert_eq!(
        *store.get_mirrored_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );

    // An injecting commit persists the advanced mirror with its results.
    let mirror = rules_denying_address(address);
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_mirror(mirror.clone());
    output.set_default_commit_stats_for_testing();
    let mut batch = store.db_batch_for_test();
    output.write_to_batch(&store, &mut batch).unwrap();
    batch.write().unwrap();

    // Reopen over the same epoch DB, as a restart does.
    store.release_db_handles();
    let reopened = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        (*store.epoch_start_configuration).clone(),
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();

    assert_eq!(*reopened.get_mirrored_transaction_deny_rules(), mirror);
    // The recovered mirror flows back into enforcement.
    assert!(
        reopened
            .get_active_transaction_deny_rules()
            .denied_addresses()
            .contains(&address)
    );
}

/// Without `transaction_deny_rules_v2` the P-COOL flow keeps the first
/// versions: the commit recording a proposal injects a
/// `TransactionDenyRulesUpdate` carrying the six switches as fields, and the
/// proposal and the advanced mirror survive a restart through the first
/// version's tables.
#[tokio::test]
async fn without_the_v2_flag_commits_inject_and_persist_the_first_versions() {
    use std::collections::{BTreeSet, VecDeque};

    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
    use iota_sdk_types::TransactionKind;
    use iota_types::transaction::TransactionAPI;

    use crate::consensus_handler::ConsensusCommitInfo;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_transaction_deny_rules_v2_for_testing(false);
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
    assert!(protocol_config.enable_pcool_flow());
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .build()
        .await;
    // The builder's config override drops when `build` returns; keep one
    // alive for the reopened epoch stores below.
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let address = Address::new([1u8; 32]);
    let rules = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: [address].into(),
        switches: deny_switches_on(&[deny_switches::USER_TRANSACTION_DISABLED]),
        ..Default::default()
    });

    let initial_shared_version = Version::from_u64(3);
    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(initial_shared_version, DenyRuleSetKind::default());
    let reopen = |store: &AuthorityPerEpochStore| {
        store.release_db_handles();
        AuthorityPerEpochStore::new(
            store.name,
            store.committee().clone(),
            &store.parent_path,
            store.db_options.clone(),
            store.metrics.clone(),
            epoch_start_configuration.clone(),
            authority_state.get_backing_package_store().clone(),
            store.execution_component.metrics(),
            store.signature_verifier.metrics.clone(),
            &ExpensiveSafetyCheckConfig::default(),
            store.chain,
            0,
        )
        .unwrap()
    };
    let store = reopen(&store);

    let proposal = deny_proposal(me, 1, rules.clone());
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(proposal);
    let mut transactions = VecDeque::new();
    let mut roots = BTreeSet::new();
    store
        .add_deny_rule_update_transactions(
            &mut output,
            &mut transactions,
            &mut roots,
            &ConsensusCommitInfo::new_for_test(1, 1, 0, false),
        )
        .unwrap();
    assert_eq!(transactions.len(), 1);
    let TransactionKind::TransactionDenyRulesUpdate(update) =
        transactions[0].as_tx().unwrap().data().transaction().kind()
    else {
        panic!("expected a first-version deny-rules update transaction");
    };
    assert_eq!(update.added_addresses, [address].into());
    assert!(update.user_transaction_disabled);
    assert!(!update.package_publish_disabled);
    assert_eq!(*store.get_mirrored_transaction_deny_rules(), rules);

    output.set_default_commit_stats_for_testing();
    let mut batch = store.db_batch_for_test();
    output.write_to_batch(&store, &mut batch).unwrap();
    batch.write().unwrap();

    let reopened = reopen(&store);
    assert_eq!(*reopened.get_mirrored_transaction_deny_rules(), rules);
    assert_eq!(
        reopened
            .recorded_deny_rule_proposal(&me)
            .map(|proposal| proposal.proposed_rules),
        Some(rules.clone())
    );
    assert_eq!(*reopened.get_active_transaction_deny_rules(), rules);
}

/// Injection at the commit boundary: with the flag on and the object present,
/// the commit that records a proposal injects a `TransactionDenyRulesUpdateV2`
/// and advances the mirror in lockstep, and later commits stay quiet while
/// the object is up to date. Without the object nothing is injected.
#[tokio::test]
async fn commit_injects_deny_rule_updates_and_advances_mirror() {
    use std::collections::VecDeque;

    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
    use iota_sdk_types::TransactionKind;
    use iota_types::transaction::TransactionAPI;

    use crate::consensus_handler::ConsensusCommitInfo;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .build()
        .await;
    // The builder's config override drops when `build` returns; keep one
    // alive for the reopened epoch store below.
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let address = Address::new([1u8; 32]);

    // The object does not exist this epoch: nothing to update.
    let commit_info = ConsensusCommitInfo::new_for_test(1, 1, 0, false);
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(deny_proposal(me, 1, rules_denying_address(address)));
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert!(transactions.is_empty());
    assert!(roots.is_empty());

    // Reopen with the object present at the epoch boundary, as the epoch
    // after its creation starts.
    let initial_shared_version = Version::from_u64(3);
    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(initial_shared_version, DenyRuleSetKind::default());
    store.release_db_handles();
    let store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        epoch_start_configuration,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    // The single validator holds all stake, so the commit recording its
    // proposal injects the full aggregate.
    let proposal = deny_proposal(me, 1, rules_denying_address(address));
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(proposal.clone());
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert_eq!(transactions.len(), 1);
    let TransactionKind::TransactionDenyRulesUpdateV2(update) =
        transactions[0].as_tx().unwrap().data().transaction().kind()
    else {
        panic!("expected a deny-rules update transaction");
    };
    let update = update.as_v2();
    assert_eq!(update.added_addresses, [address].into());
    assert_eq!(
        update.deny_rules_obj_initial_shared_version,
        initial_shared_version
    );
    assert_eq!(
        *store.get_mirrored_transaction_deny_rules(),
        rules_denying_address(address)
    );
    // Nothing else in a commit can depend on the deny-rules object, so the
    // update only reaches a checkpoint if it is a root of its own.
    assert_eq!(
        roots,
        [transactions[0].key()].into_iter().collect(),
        "the injected update must be registered as a checkpoint root"
    );

    // The advanced mirror is persisted with the same commit output as the
    // proposal.
    output.set_default_commit_stats_for_testing();
    let mut batch = store.db_batch_for_test();
    output.write_to_batch(&store, &mut batch).unwrap();
    batch.write().unwrap();
    store.apply_deny_rule_proposal_to_cache_for_test(proposal);
    // The recompute that follows the commit enforces the injected entry.
    assert!(store.update_active_transaction_deny_rules().unwrap());

    // A commit without a proposal derives nothing, and one re-announcing the
    // same rules finds the object up to date: neither injects.
    let re_announced = deny_proposal(me, 2, rules_denying_address(address));
    for recorded in [None, Some(re_announced)] {
        let mut output = ConsensusCommitOutput::default();
        if let Some(proposal) = recorded {
            output.record_deny_rule_proposal(proposal);
        }
        let mut transactions = VecDeque::new();
        let mut roots = std::collections::BTreeSet::new();
        store
            .add_deny_rule_update_transactions(
                &mut output,
                &mut transactions,
                &mut roots,
                &commit_info,
            )
            .unwrap();
        assert!(transactions.is_empty());
        assert!(roots.is_empty());
    }

    // The commit recording the withdrawal injects the removal and drops the
    // entry from the mirror. The recompute that follows the commit then
    // drops it from the enforced active set.
    let mut output = ConsensusCommitOutput::default();
    let withdrawal = deny_proposal(me, 3, DenyRuleSetKind::default());
    output.record_deny_rule_proposal(withdrawal.clone());
    assert!(
        store
            .get_active_transaction_deny_rules()
            .denied_addresses()
            .contains(&address)
    );
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert_eq!(transactions.len(), 1);
    let TransactionKind::TransactionDenyRulesUpdateV2(update) =
        transactions[0].as_tx().unwrap().data().transaction().kind()
    else {
        panic!("expected a deny-rules update transaction");
    };
    let update = update.as_v2();
    assert_eq!(update.removed_addresses, [address].into());
    assert_eq!(
        *store.get_mirrored_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );
    assert_eq!(roots, [transactions[0].key()].into_iter().collect());
    store.apply_deny_rule_proposal_to_cache_for_test(withdrawal);
    assert!(store.update_active_transaction_deny_rules().unwrap());
    assert_eq!(
        *store.get_active_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );
}

/// The quarantine push carries a commit through: it records the proposal,
/// keeps the mirror `add_deny_rule_update_transactions` advanced, and
/// recomputes the active set from both. A proposal-free commit pushed
/// afterwards changes none of the three.
#[tokio::test]
async fn pushed_commit_records_the_proposal_and_recomputes_enforcement() {
    use std::collections::VecDeque;

    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};

    use crate::consensus_handler::ConsensusCommitInfo;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .build()
        .await;
    // The builder's config override drops when `build` returns; keep one
    // alive for the reopened epoch store below.
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let rules = rules_denying_address(Address::new([1u8; 32]));

    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(Version::from_u64(3), DenyRuleSetKind::default());
    store.release_db_handles();
    let store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        epoch_start_configuration,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();

    let commit_info = ConsensusCommitInfo::new_for_test(1, 1, 0, false);
    let proposal = deny_proposal(me, 1, rules.clone());
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(proposal.clone());
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(*store.get_mirrored_transaction_deny_rules(), rules);
    // Enforcement follows only once the commit is pushed.
    assert_eq!(
        *store.get_active_transaction_deny_rules(),
        DenyRuleSetKind::default()
    );
    output.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(output);

    assert_eq!(
        store.recorded_deny_rule_proposal(&me),
        Some(proposal.clone())
    );
    assert_eq!(*store.get_mirrored_transaction_deny_rules(), rules);
    assert_eq!(*store.get_active_transaction_deny_rules(), rules);

    let mut output = ConsensusCommitOutput::default();
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert!(transactions.is_empty());
    output.set_default_commit_stats_for_testing();
    store.push_consensus_output_for_tests(output);

    assert_eq!(store.recorded_deny_rule_proposal(&me), Some(proposal));
    assert_eq!(*store.get_mirrored_transaction_deny_rules(), rules);
    assert_eq!(*store.get_active_transaction_deny_rules(), rules);
}

/// `process_consensus_transactions` builds the commit queue with two
/// `push_front`s, the deny-rule update first and the consensus commit prologue
/// after it, so the prologue stays the first transaction of every commit.
#[tokio::test]
async fn deny_rule_update_is_scheduled_right_after_the_prologue() {
    use std::num::NonZeroUsize;

    use iota_network::randomness;
    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
    use iota_sdk_types::TransactionKind;
    use iota_swarm_config::network_config_builder::ConfigBuilder;
    use iota_types::{messages_consensus::ConsensusTransaction, transaction::TransactionAPI};

    use crate::{
        checkpoints::CheckpointServiceNoop,
        consensus_handler::{SequencedConsensusTransaction, SequencedConsensusTransactionKind},
        epoch::randomness::RandomnessManager,
        mock_consensus::{ConsensusMode, MockConsensusClient},
    };

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
    // The validator's own key is needed below: the reopened store gets its own
    // randomness manager, and one is built from the committee member's key.
    let network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(1).unwrap())
        .build();
    let validator = &network_config.validator_configs[0];
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .with_genesis_and_keypair(&network_config.genesis, validator.authority_key_pair())
        .build()
        .await;
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let store = reopen_with_deny_rules_object(&authority_state, &store, Version::from_u64(3));
    // The commit boundary insists on a randomness manager; one whose DKG never
    // completes keeps randomness out of the commit.
    let randomness_manager = RandomnessManager::try_new(
        Arc::downgrade(&store),
        Box::new(MockConsensusClient::new(
            Arc::downgrade(&authority_state),
            ConsensusMode::Noop,
        )),
        randomness::Handle::new_stub(),
        validator.authority_key_pair(),
    )
    .await
    .unwrap();
    store
        .set_randomness_manager(randomness_manager)
        .await
        .unwrap();
    // The proposal arrives in this commit, authored by this validator.
    let sequenced = SequencedConsensusTransaction {
        certificate_author_index: 0,
        certificate_author: me,
        consensus_index: Default::default(),
        transaction: SequencedConsensusTransactionKind::External(
            ConsensusTransaction::new_transaction_deny_rule_proposal_v2(deny_proposal(
                me,
                1,
                rules_denying_address(Address::new([1u8; 32])),
            )),
        ),
    };

    let (scheduled, _assigned_versions) = store
        .process_consensus_transactions_for_tests(
            vec![sequenced],
            &Arc::new(CheckpointServiceNoop {}),
            authority_state.get_object_cache_reader().as_ref(),
            &authority_state.metrics,
            false,
            &authority_state,
        )
        .await
        .unwrap();

    assert_eq!(scheduled.len(), 2);
    let kind = |i: usize| {
        scheduled[i]
            .as_tx()
            .expect("the commit queue holds transactions only")
            .data()
            .transaction()
            .kind()
            .clone()
    };
    assert!(matches!(
        kind(0),
        TransactionKind::ConsensusCommitPrologueV1(_)
    ));
    assert!(matches!(
        kind(1),
        TransactionKind::TransactionDenyRulesUpdateV2(_)
    ));
}

/// A commit processed after `close_all_tx` ignores every chunk: nothing is
/// scheduled or rooted, the mirror is held back, and the unchanged mirror
/// re-derives the identical delta for the next derivation.
#[tokio::test]
async fn skipped_deny_rule_chunks_hold_the_mirror_back() {
    use std::collections::VecDeque;

    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};

    use crate::consensus_handler::ConsensusCommitInfo;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .build()
        .await;
    // The builder's config override drops when `build` returns; keep one
    // alive for the reopened epoch store below.
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let store = authority_state.epoch_store_for_testing();
    let me = store.name;
    let address = Address::new([1u8; 32]);

    let initial_shared_version = Version::from_u64(3);
    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(initial_shared_version, DenyRuleSetKind::default());
    store.release_db_handles();
    let store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        epoch_start_configuration,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    // Close the epoch before `add_deny_rule_update_transactions` runs.
    // Production closes it only after that call, so no chunk is ignored
    // there; this test forces that case.
    store.get_reconfig_state_write_lock_guard().close_all_tx();

    let commit_info = ConsensusCommitInfo::new_for_test(1, 1, 0, false);
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(deny_proposal(me, 1, rules_denying_address(address)));
    let mut transactions = VecDeque::new();
    let mut roots = std::collections::BTreeSet::new();
    store
        .add_deny_rule_update_transactions(&mut output, &mut transactions, &mut roots, &commit_info)
        .unwrap();
    assert!(transactions.is_empty());
    assert!(roots.is_empty());
    assert_eq!(
        *store.get_mirrored_transaction_deny_rules(),
        DenyRuleSetKind::default(),
        "an ignored chunk must hold the mirror back"
    );

    // The held-back mirror would derive the identical delta again.
    let mirror = store.get_mirrored_transaction_deny_rules();
    let (chunks, target) = compute_deny_rule_update_chunks(
        &rules_denying_address(address),
        &mirror,
        &DenyRuleSetKind::default(),
        1000,
        store.epoch(),
        1,
        initial_shared_version,
    );
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].added_addresses, [address].into());
    assert_eq!(target, rules_denying_address(address));
}

/// Every chunk of a split delta becomes its own checkpoint root: a chunk that
/// executes but reaches no checkpoint would leave the object behind on every
/// node that follows checkpoints rather than consensus.
#[tokio::test]
async fn every_injected_deny_rule_chunk_becomes_a_checkpoint_root() {
    use std::collections::{BTreeSet, VecDeque};

    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};

    use crate::consensus_handler::ConsensusCommitInfo;

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    // One entry per transaction, so the four denied addresses below split
    // across four chunks.
    protocol_config.set_deny_rule_update_max_entries_per_tx_for_testing(1);
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config.clone())
        .build()
        .await;
    let store = authority_state.epoch_store_for_testing();
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| protocol_config.clone());
    let me = store.name;
    let rules = DenyRuleSetKind::from(LatestDenyRuleSet {
        denied_addresses: (0..4u8).map(|i| Address::new([i; 32])).collect(),
        ..Default::default()
    });

    let mut epoch_start_configuration = (*store.epoch_start_configuration).clone();
    epoch_start_configuration
        .set_transaction_deny_rules_for_testing(Version::from_u64(3), DenyRuleSetKind::default());
    store.release_db_handles();
    let store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        epoch_start_configuration,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    let mut output = ConsensusCommitOutput::default();
    output.record_deny_rule_proposal(deny_proposal(me, 1, rules));
    let mut transactions = VecDeque::new();
    let mut roots = BTreeSet::new();
    store
        .add_deny_rule_update_transactions(
            &mut output,
            &mut transactions,
            &mut roots,
            &ConsensusCommitInfo::new_for_test(1, 1, 0, false),
        )
        .unwrap();

    assert_eq!(transactions.len(), 4);
    let injected: BTreeSet<_> = transactions.iter().map(|tx| tx.key()).collect();
    assert_eq!(roots, injected);
}

/// The guard only compares on a node that kept a mirror through the closing
/// epoch: matching states pass, and a node outside the closing committee is
/// exempt even when its seed lags the object.
#[tokio::test]
async fn deny_rule_mirror_guard_exempts_nodes_outside_the_committee() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    // Close the epoch so the comparisons below run rather than being exempt.
    store.get_reconfig_state_write_lock_guard().close_all_tx();
    let walked = rules_denying_address(Address::new([9u8; 32]));

    // Matching states (both default) pass for a committee member, as does a
    // configuration without the object.
    let mut matching = (*store.epoch_start_configuration).clone();
    matching
        .set_transaction_deny_rules_for_testing(Version::from_u64(3), DenyRuleSetKind::default());
    // `debug_fatal!` aborts test configurations, so returning is the assertion.
    authority_state.check_transaction_deny_rules_consistency(&store, &matching);
    authority_state
        .check_transaction_deny_rules_consistency(&store, &store.epoch_start_configuration);

    // A node that was not in the closing epoch's committee has no mirror to
    // compare: reopen the store under a foreign committee and diverge the
    // walked state — the guard must not fire.
    let mut diverged = (*store.epoch_start_configuration).clone();
    diverged.set_transaction_deny_rules_for_testing(Version::from_u64(3), walked);
    // The simple test committee is seeded like the test authority's own keys,
    // so drop this node's name explicitly to get a committee it is not in.
    let (simple_committee, _keys) = Committee::new_simple_test_committee();
    let foreign_committee = Committee::new_for_testing_with_normalized_voting_power(
        0,
        simple_committee
            .members()
            .filter(|(name, _)| *name != store.name)
            .map(|(name, stake)| (*name, *stake))
            .collect(),
    );
    store.release_db_handles();
    let fullnode_store = AuthorityPerEpochStore::new(
        store.name,
        std::sync::Arc::new(foreign_committee),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        (*store.epoch_start_configuration).clone(),
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    assert!(authority_state.is_fullnode(&fullnode_store));
    authority_state.check_transaction_deny_rules_consistency(&fullnode_store, &diverged);
}

/// With the object present, a fresh epoch persists the mirror seed row
/// immediately, so a row absent although commits have flushed is a lost
/// row: the store refuses to open rather than start from the stale seed.
#[tokio::test]
#[should_panic(expected = "deny_rule_mirror row is missing")]
async fn lost_mirror_row_after_flushed_commits_fails_the_reopen() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let mut with_object = (*store.epoch_start_configuration).clone();
    with_object
        .set_transaction_deny_rules_for_testing(Version::from_u64(3), DenyRuleSetKind::default());

    // Fresh epoch with the object: the constructor writes the seed row.
    store.release_db_handles();
    let store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        with_object.clone(),
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    let tables = store.tables().unwrap();
    assert!(tables.deny_rule_mirror_v2.get(&()).unwrap().is_some());

    // Flush a commit, then lose the row.
    flush_deny_rule_proposal(
        &store,
        deny_proposal(store.name, 1, DenyRuleSetKind::default()),
    );
    tables.deny_rule_mirror_v2.remove(&()).unwrap();
    drop(tables);
    store.release_db_handles();
    let _ = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        with_object,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    );
}

/// A validator that crosses the boundary by executing synced checkpoints
/// never closes the epoch in its own consensus. Its mirror legitimately
/// lags the object and the re-seed repairs it. The guard must not report
/// that lag as a divergence.
#[tokio::test]
async fn deny_rule_mirror_guard_exempts_an_epoch_consensus_did_not_close() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    // The reconfig state stays at its default: the epoch was never closed.
    let mut diverged = (*store.epoch_start_configuration).clone();
    diverged.set_transaction_deny_rules_for_testing(
        Version::from_u64(3),
        rules_denying_address(Address::new([9u8; 32])),
    );
    // `debug_fatal!` aborts test configurations, so returning is the assertion.
    authority_state.check_transaction_deny_rules_consistency(&store, &diverged);
    assert_eq!(store.metrics.deny_rule_mirror_divergence.get(), 0);
}

/// A diverged mirror is reported: `debug_fatal!` aborts test configurations,
/// so a divergence introduced by a bug fails the suite. The epoch is closed
/// first so the comparison runs.
#[tokio::test]
#[should_panic(expected = "diverged from the mirrored state")]
async fn deny_rule_mirror_guard_reports_divergence() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    store.get_reconfig_state_write_lock_guard().close_all_tx();
    let mut diverged = (*store.epoch_start_configuration).clone();
    diverged.set_transaction_deny_rules_for_testing(
        Version::from_u64(3),
        rules_denying_address(Address::new([9u8; 32])),
    );
    authority_state.check_transaction_deny_rules_consistency(&store, &diverged);
}

/// Objects cannot be deleted, so a walk finding no object after the closing
/// epoch had one means the local store lost it. Unlike a readable divergence
/// there is nothing to re-seed from, so this fail-stops in every build.
#[tokio::test]
#[should_panic(expected = "missing from the state walked")]
async fn deny_rule_mirror_guard_fails_on_a_missing_object() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let next_without_object = (*store.epoch_start_configuration).clone();
    let mut with_object = (*store.epoch_start_configuration).clone();
    with_object
        .set_transaction_deny_rules_for_testing(Version::from_u64(3), DenyRuleSetKind::default());
    store.release_db_handles();
    let closing_store = AuthorityPerEpochStore::new(
        store.name,
        store.committee().clone(),
        &store.parent_path,
        store.db_options.clone(),
        store.metrics.clone(),
        with_object,
        authority_state.get_backing_package_store().clone(),
        store.execution_component.metrics(),
        store.signature_verifier.metrics.clone(),
        &ExpensiveSafetyCheckConfig::default(),
        store.chain,
        0,
    )
    .unwrap();
    authority_state.check_transaction_deny_rules_consistency(&closing_store, &next_without_object);
}

/// Failure effects for either deny rules update kind fire the report;
/// success effects and other transaction kinds do not. Identification is by
/// kind, so a fresh authority — a restart — reports a failure it never
/// scheduled; a tracking-set refactor would break this test. The effects
/// arrive with an expected digest here, as they do while executing a certified
/// checkpoint, so the report counts and logs without asserting.
#[tokio::test]
async fn failed_deny_rule_update_execution_is_reported() {
    use std::collections::BTreeSet;

    use iota_sdk_types::{
        ExecutionError, ExecutionStatus, TransactionDenyRulesUpdate, TransactionDenyRulesUpdateV2,
    };
    use iota_types::{
        effects::TestEffectsBuilder, executable_transaction::VerifiedExecutableTransaction,
        transaction::VerifiedTransaction,
    };

    let update_transaction = || {
        VerifiedExecutableTransaction::new_system(
            VerifiedTransaction::new_transaction_deny_rules_update(TransactionDenyRulesUpdate {
                epoch: 0,
                round: 1,
                added_addresses: [Address::new([7u8; 32])].into(),
                removed_addresses: BTreeSet::new(),
                added_objects: BTreeSet::new(),
                removed_objects: BTreeSet::new(),
                added_packages: BTreeSet::new(),
                removed_packages: BTreeSet::new(),
                package_publish_disabled: false,
                package_upgrade_disabled: false,
                shared_object_disabled: false,
                user_transaction_disabled: false,
                receiving_objects_disabled: false,
                move_authenticator_disabled: false,
                deny_rules_obj_initial_shared_version: Version::from_u64(1),
            }),
            0,
        )
    };
    let failure = || ExecutionStatus::Failure {
        error: ExecutionError::InsufficientGas,
        command: None,
    };
    let update_effects = |transaction: &VerifiedExecutableTransaction, status: ExecutionStatus| {
        TestEffectsBuilder::new(transaction.data())
            .with_shared_input_versions(
                [(
                    iota_types::IOTA_TRANSACTION_DENY_RULES_OBJECT_ID,
                    Version::from_u64(1),
                )]
                .into(),
            )
            .with_status(status)
            .build()
    };

    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let failures = || store.metrics.deny_rule_update_execution_failures.get();

    let update = update_transaction();
    let effects = update_effects(&update, ExecutionStatus::Success);
    authority_state.report_failed_deny_rule_update_execution(
        &update,
        &effects,
        Some(effects.digest()),
        &store,
    );
    assert_eq!(failures(), 0);

    let effects = update_effects(&update, failure());
    authority_state.report_failed_deny_rule_update_execution(
        &update,
        &effects,
        Some(effects.digest()),
        &store,
    );
    assert_eq!(failures(), 1);

    let update_v2 = VerifiedExecutableTransaction::new_system(
        VerifiedTransaction::new_transaction_deny_rules_update_v2(TransactionDenyRulesUpdateV2 {
            epoch: 0,
            round: 2,
            added_addresses: [Address::new([7u8; 32])].into(),
            removed_addresses: BTreeSet::new(),
            added_objects: BTreeSet::new(),
            removed_objects: BTreeSet::new(),
            added_packages: BTreeSet::new(),
            removed_packages: BTreeSet::new(),
            switches: BTreeSet::new(),
            deny_rules_obj_initial_shared_version: Version::from_u64(1),
        }),
        0,
    );
    let effects = update_effects(&update_v2, failure());
    authority_state.report_failed_deny_rule_update_execution(
        &update_v2,
        &effects,
        Some(effects.digest()),
        &store,
    );
    assert_eq!(failures(), 2);

    let genesis = VerifiedExecutableTransaction::new_system(
        VerifiedTransaction::new_genesis_transaction(Vec::new(), Vec::new()),
        0,
    );
    let genesis_effects = TestEffectsBuilder::new(genesis.data())
        .with_status(failure())
        .build();
    authority_state.report_failed_deny_rule_update_execution(
        &genesis,
        &genesis_effects,
        Some(genesis_effects.digest()),
        &store,
    );
    assert_eq!(failures(), 2);

    let restarted_state = TestAuthorityBuilder::new().build().await;
    let restarted_store = restarted_state.epoch_store_for_testing();
    let update = update_transaction();
    let effects = update_effects(&update, failure());
    restarted_state.report_failed_deny_rule_update_execution(
        &update,
        &effects,
        Some(effects.digest()),
        &restarted_store,
    );
    assert_eq!(
        restarted_store
            .metrics
            .deny_rule_update_execution_failures
            .get(),
        1
    );
}

/// Effects the node derived itself carry no expected digest, and a failure in
/// them is this node's own broken invariant: the report asserts. Only the
/// simulator can observe a `debug_fatal!` instead of aborting on it, so the
/// live path is covered here rather than in the plain unit test above.
#[cfg(msim)]
#[iota_macros::sim_test]
async fn failed_deny_rule_update_execution_asserts_on_derived_effects() {
    use std::{
        collections::BTreeSet,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use iota_common::register_debug_fatal_handler;
    use iota_sdk_types::{ExecutionError, ExecutionStatus, TransactionDenyRulesUpdate};
    use iota_types::{
        effects::TestEffectsBuilder, executable_transaction::VerifiedExecutableTransaction,
        transaction::VerifiedTransaction,
    };

    let asserted = Arc::new(AtomicUsize::new(0));
    register_debug_fatal_handler!("TransactionDenyRulesUpdate failed execution", {
        let asserted = asserted.clone();
        move || {
            asserted.fetch_add(1, Ordering::SeqCst);
        }
    });

    let update = VerifiedExecutableTransaction::new_system(
        VerifiedTransaction::new_transaction_deny_rules_update(TransactionDenyRulesUpdate {
            epoch: 0,
            round: 1,
            added_addresses: [Address::new([7u8; 32])].into(),
            removed_addresses: BTreeSet::new(),
            added_objects: BTreeSet::new(),
            removed_objects: BTreeSet::new(),
            added_packages: BTreeSet::new(),
            removed_packages: BTreeSet::new(),
            package_publish_disabled: false,
            package_upgrade_disabled: false,
            shared_object_disabled: false,
            user_transaction_disabled: false,
            receiving_objects_disabled: false,
            move_authenticator_disabled: false,
            deny_rules_obj_initial_shared_version: Version::from_u64(1),
        }),
        0,
    );
    let effects = |status| {
        TestEffectsBuilder::new(update.data())
            .with_shared_input_versions(
                [(
                    iota_types::IOTA_TRANSACTION_DENY_RULES_OBJECT_ID,
                    Version::from_u64(1),
                )]
                .into(),
            )
            .with_status(status)
            .build()
    };

    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();

    authority_state.report_failed_deny_rule_update_execution(
        &update,
        &effects(ExecutionStatus::Success),
        None,
        &store,
    );
    assert_eq!(asserted.load(Ordering::SeqCst), 0);
    assert_eq!(store.metrics.deny_rule_update_execution_failures.get(), 0);

    authority_state.report_failed_deny_rule_update_execution(
        &update,
        &effects(ExecutionStatus::Failure {
            error: ExecutionError::InsufficientGas,
            command: None,
        }),
        None,
        &store,
    );
    assert_eq!(asserted.load(Ordering::SeqCst), 1);
    assert_eq!(store.metrics.deny_rule_update_execution_failures.get(), 1);
}

/// Every consensus transaction kind that can be built well-formed and
/// authored by the authority it names passes `verify_consensus_transaction`
/// exactly when its feature gate is enabled, matching what `IotaTxValidator`
/// enforces before a block is voted for. Every gating flag is set explicitly
/// and the test runs with them all off and all on, so each gated kind is seen
/// rejected and accepted regardless of the chain defaults.
///
/// `CertifiedTransaction` and `CheckpointSignature` are left out: building
/// them needs a certificate or a signed checkpoint summary, and the function
/// checks nothing flag-related for either.
#[rstest::rstest]
#[tokio::test]
async fn verify_consensus_transaction_mirrors_feature_gates(
    #[values(false, true)] gated_features_enabled: bool,
) {
    use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
    use iota_sdk_types::crypto::{Intent, IntentMessage, IntentScope};
    use iota_types::{
        attestation::AttestedTransaction,
        base_types::random_object_ref,
        crypto::{
            AccountPrivateKey, AuthoritySignature, IotaAuthoritySignature as _,
            deterministic_random_account_private_key,
        },
        messages_consensus::{
            AuthorityCapabilitiesV1, ConsensusTransaction, ConsensusTransactionKind,
            MisbehaviorObservationsV1, MisbehaviorObservationsV2, SignedAuthorityCapabilitiesV1,
            TransactionDenyRuleProposal, VersionedMisbehaviorReport,
        },
        supported_protocol_versions::SupportedProtocolVersions,
    };

    use crate::{
        authority::authority_per_epoch_store::misbehavior::MisbehaviorReportVersion,
        consensus_handler::{SequencedConsensusTransaction, SequencedConsensusTransactionKind},
        test_utils::{consensus_transaction_feature_gate, make_transfer_iota_transaction},
    };

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_pcool_flow_for_testing(gated_features_enabled);
    protocol_config.set_calculate_validator_scores_for_testing(gated_features_enabled);
    let authority = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;
    let epoch_store = authority.epoch_store_for_testing();
    let config = epoch_store.protocol_config();
    let me = epoch_store.name;
    assert_eq!(epoch_store.committee().authority_by_index(0), Some(&me));
    let committee_size = epoch_store.committee().num_members();

    let (sender, sender_key): (_, AccountPrivateKey) = deterministic_random_account_private_key();
    let user_tx = make_transfer_iota_transaction(
        random_object_ref(),
        Address::random(),
        None,
        sender,
        &sender_key,
        epoch_store.reference_gas_price(),
    );
    let capabilities = || {
        AuthorityCapabilitiesV1::new(
            me,
            Chain::Unknown,
            SupportedProtocolVersions::SYSTEM_DEFAULT,
            vec![],
        )
    };
    let signed_capabilities = {
        let capabilities = capabilities();
        let signature = AuthoritySignature::new_secure(
            &IntentMessage::new(
                Intent::iota_app(IntentScope::AuthorityCapabilities),
                &capabilities,
            ),
            &epoch_store.epoch(),
            &*authority.secret,
        );
        SignedAuthorityCapabilitiesV1::new_from_data_and_sig(capabilities, signature)
    };
    let report = match MisbehaviorReportVersion::from_protocol(config) {
        MisbehaviorReportVersion::V1 => VersionedMisbehaviorReport::new_v1(
            me,
            0,
            MisbehaviorObservationsV1 {
                faulty_blocks_provable: vec![0; committee_size],
                faulty_blocks_unprovable: vec![0; committee_size],
                missing_proposals: vec![0; committee_size],
                equivocations: vec![0; committee_size],
            },
        ),
        MisbehaviorReportVersion::V2 => VersionedMisbehaviorReport::new_v2(
            me,
            0,
            MisbehaviorObservationsV2 {
                faulty_blocks_provable: vec![0; committee_size],
                faulty_blocks_unprovable: vec![0; committee_size],
                missing_proposals: vec![0; committee_size],
                equivocations: vec![0; committee_size],
                invalid_bundle_parts: vec![0; committee_size],
            },
        ),
    };

    #[allow(deprecated)]
    let kinds = vec![
        (
            "UserTransactionV1",
            ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
                user_tx, None,
            ))),
        ),
        ("EndOfPublish", ConsensusTransactionKind::EndOfPublish(me)),
        (
            "CapabilityNotificationV1",
            ConsensusTransactionKind::CapabilityNotificationV1(capabilities()),
        ),
        (
            "SignedCapabilityNotificationV1",
            ConsensusTransactionKind::SignedCapabilityNotificationV1(signed_capabilities),
        ),
        (
            "RandomnessDkgMessage",
            ConsensusTransactionKind::RandomnessDkgMessage(me, vec![]),
        ),
        (
            "RandomnessDkgConfirmation",
            ConsensusTransactionKind::RandomnessDkgConfirmation(me, vec![]),
        ),
        (
            "MisbehaviorReport",
            ConsensusTransactionKind::MisbehaviorReport(report),
        ),
        (
            "NewJWKFetchedDeprecated",
            ConsensusTransactionKind::NewJWKFetchedDeprecated,
        ),
        (
            "OverloadNotificationV1",
            ConsensusTransactionKind::OverloadNotificationV1(me, 0, 50),
        ),
        (
            "TransactionDenyRuleProposal",
            ConsensusTransactionKind::TransactionDenyRuleProposal(TransactionDenyRuleProposal {
                authority: me,
                generation: 1,
                proposed_rules: Default::default(),
            }),
        ),
        (
            "TransactionDenyRuleProposalV2",
            ConsensusTransactionKind::TransactionDenyRuleProposalV2(
                TransactionDenyRuleProposalV2 {
                    authority: me,
                    generation: 1,
                    proposed_rules: DenyRuleSetKind::default(),
                },
            ),
        ),
    ];

    for (name, kind) in kinds {
        let expected = consensus_transaction_feature_gate(&kind, config).unwrap_or(true);
        let sequenced = SequencedConsensusTransaction {
            certificate_author_index: 0,
            certificate_author: me,
            consensus_index: Default::default(),
            transaction: SequencedConsensusTransactionKind::External(ConsensusTransaction {
                tracking_id: [0; 8],
                kind,
            }),
        };
        let verified = epoch_store
            .verify_consensus_transaction(sequenced, &authority.metrics.skipped_consensus_txns);
        assert_eq!(
            verified.is_some(),
            expected,
            "{name} with gated features enabled: {gated_features_enabled}",
        );
    }
}

/// Starting to execute synced checkpoints is visible at once, and returns only
/// once the consensus handler is between commits.
#[tokio::test]
async fn start_executing_synced_checkpoints_waits_for_the_commit_in_progress() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing().clone();
    assert!(!store.is_executing_synced_checkpoints());

    // The consensus handler is in the middle of a commit.
    let commit_guard = store.lock_consensus_commit().await;
    let start = tokio::spawn({
        let store = store.clone();
        async move { store.start_executing_synced_checkpoints().await }
    });
    timeout(
        Duration::from_secs(5),
        store.wait_for_synced_checkpoint_execution(),
    )
    .await
    .unwrap();
    assert!(store.is_executing_synced_checkpoints());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!start.is_finished());

    drop(commit_guard);
    timeout(Duration::from_secs(5), start)
        .await
        .unwrap()
        .unwrap();
}

/// Starting to execute synced checkpoints saves the last commit the consensus
/// handler finished, not the one it was processing, and a restart reads it
/// back without being switched yet: the handler replays the commits up to it
/// and switches at the next one.
#[tokio::test]
async fn start_executing_synced_checkpoints_saves_the_last_handled_commit() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing().clone();
    assert_eq!(
        store
            .last_commit_before_synced_checkpoint_execution()
            .unwrap(),
        None
    );

    let commit_guard = store.lock_consensus_commit().await;
    store.record_handled_commit(6);
    store.record_handled_commit(7);
    drop(commit_guard);
    // Commit 8 is in progress when the switch starts and is abandoned.
    let commit_guard = store.lock_consensus_commit().await;
    let start = tokio::spawn({
        let store = store.clone();
        async move { store.start_executing_synced_checkpoints().await }
    });
    timeout(
        Duration::from_secs(5),
        store.wait_for_synced_checkpoint_execution(),
    )
    .await
    .unwrap();
    drop(commit_guard);
    timeout(Duration::from_secs(5), start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .last_commit_before_synced_checkpoint_execution()
            .unwrap(),
        Some(7)
    );

    // A second start leaves the saved commit as it is.
    store.record_handled_commit(9);
    store.start_executing_synced_checkpoints().await;
    let reopened = reopen(&authority_state, &store);
    assert!(!reopened.is_executing_synced_checkpoints());
    assert_eq!(
        reopened
            .last_commit_before_synced_checkpoint_execution()
            .unwrap(),
        Some(7)
    );
    reopened.resume_executing_synced_checkpoints();
    assert!(reopened.is_executing_synced_checkpoints());
}

// === P-COOL post-consensus validation: the handler object state ===
//
// A row is one entry of the handler object state. It records that a
// transaction in some commit produced version `V` of object `id`: the commit,
// the digest, and whether the object is live, deleted or wrapped at that
// version. "The row at `(id, V)`" is that entry. Rows not yet written to the
// table are held in memory.

mod handler_object_state_storage {
    use std::collections::BTreeSet;

    use futures::FutureExt;
    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::{
        Address, ObjectDigest, ObjectReference, Owner, SenderSignedTransaction, TransactionEffects,
    };
    use iota_test_transaction_builder::TestTransactionBuilder;
    use iota_types::{
        attestation::AttestationTotals,
        effects::{TestEffectsBuilder, TransactionEffectsAPI},
        storage::ObjectKey,
    };

    use super::*;
    use crate::authority::authority_per_epoch_store::handler_object_state::{
        CommitIndex, HandlerProcessedObject, HandlerProcessedObjectKind,
    };

    fn owned_inputs_tx(gas_version: u64) -> SenderSignedTransaction {
        let tx_data = TestTransactionBuilder::new(
            Address::ZERO,
            ObjectReference::new(
                ObjectId::random(),
                Version::from_u64(gas_version),
                ObjectDigest::random(),
            ),
            0,
        )
        .transfer_iota(None, Address::ZERO)
        .build();
        SenderSignedTransaction::new(tx_data, vec![])
    }

    /// The effects of a transaction consuming `(consumed, consumed_version)`
    /// plus its gas coin.
    fn executed_owned_tx_effects(
        consumed: ObjectId,
        consumed_version: u64,
        gas_version: u64,
    ) -> TransactionEffects {
        let transaction = owned_inputs_tx(gas_version);
        TestEffectsBuilder::new(&transaction)
            .with_mutated_objects([(
                consumed,
                Version::from_u64(consumed_version),
                Owner::Address(Address::ZERO),
            )])
            .build()
    }

    fn generate_live_entry(produced_at: CommitIndex) -> HandlerProcessedObject {
        HandlerProcessedObject {
            digest: ObjectDigest::random(),
            kind: HandlerProcessedObjectKind::Live,
            produced_at,
            initial_shared_version: None,
            replaced_version: None,
            deleted_by: None,
        }
    }

    #[tokio::test]
    async fn handler_processed_rows_are_read_by_exact_key_from_memory_and_the_table() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();
        let state = epoch_store.handler_object_state_for_testing();
        let id = ObjectId::random();
        let key = |version: u64| ObjectKey(id, Version::from_u64(version));
        let read_processed_object =
            |version: u64| epoch_store.handler_processed_object(&key(version)).unwrap();

        let complete_commit = |index, rows: &[(ObjectKey, HandlerProcessedObject)]| {
            epoch_store.assign_commit_to_transactions(index, vec![]);
            epoch_store
                .record_commit_fully_executed(index, rows, Default::default())
                .unwrap();
        };

        let v5 = generate_live_entry(1);
        complete_commit(1, &[(key(5), v5)]);
        assert_eq!(read_processed_object(5), Some(v5));
        assert_eq!(read_processed_object(4), None);

        // An earlier commit's row arriving later sits beside the newer one.
        let v3 = generate_live_entry(0);
        complete_commit(0, &[(key(3), v3)]);
        assert_eq!(state.overlay_size_for_testing(), 2);
        assert_eq!(read_processed_object(3), Some(v3));
        assert_eq!(read_processed_object(5), Some(v5));

        // Flushing the newer commit moves only its row from memory to the
        // table, and the row stays readable throughout.
        epoch_store
            .flush_commit_rows_for_testing(1, vec![(key(5), v5)])
            .unwrap();
        assert_eq!(state.overlay_size_for_testing(), 1);
        assert_eq!(read_processed_object(3), Some(v3));
        assert_eq!(read_processed_object(5), Some(v5));

        // The earlier commit flushing afterwards (out of commit order) adds
        // its row to the table beside the newer one.
        epoch_store
            .flush_commit_rows_for_testing(0, vec![(key(3), v3)])
            .unwrap();
        assert_eq!(state.overlay_size_for_testing(), 0);
        let tables = epoch_store.tables().unwrap();
        assert_eq!(
            tables.handler_processed_objects.get(&key(3)).unwrap(),
            Some(v3)
        );
        assert_eq!(
            tables.handler_processed_objects.get(&key(5)).unwrap(),
            Some(v5)
        );
        assert_eq!(read_processed_object(3), Some(v3));
        assert_eq!(read_processed_object(5), Some(v5));
        assert_eq!(read_processed_object(4), None);

        // A later commit's row is readable from memory while the rows in the
        // table stay readable too.
        let v7 = generate_live_entry(2);
        complete_commit(2, &[(key(7), v7)]);
        assert_eq!(read_processed_object(7), Some(v7));
        assert_eq!(read_processed_object(5), Some(v5));
    }

    #[tokio::test]
    async fn flushed_rows_for_one_id_keep_every_version() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();
        let state = epoch_store.handler_object_state_for_testing();
        let id = ObjectId::random();

        // Two commits write the same id (a sender's gas coin used in
        // consecutive commits); each flush writes only its own commit's row.
        let key = |version: u64| ObjectKey(id, Version::from_u64(version));
        let v3 = generate_live_entry(1);
        let v5 = generate_live_entry(2);
        epoch_store.assign_commit_to_transactions(1, vec![]);
        epoch_store
            .record_commit_fully_executed(1, &[(key(3), v3)], Default::default())
            .unwrap();
        epoch_store.assign_commit_to_transactions(2, vec![]);
        epoch_store
            .record_commit_fully_executed(2, &[(key(5), v5)], Default::default())
            .unwrap();

        // Commit 2's row for the same id lands beside commit 1's rather than
        // replacing it: both versions stay durable and readable by their key.
        epoch_store
            .flush_commit_rows_for_testing(1, vec![(key(3), v3)])
            .unwrap();
        epoch_store
            .flush_commit_rows_for_testing(2, vec![(key(5), v5)])
            .unwrap();
        assert_eq!(state.overlay_size_for_testing(), 0);
        let tables = epoch_store.tables().unwrap();
        assert_eq!(
            tables.handler_processed_objects.get(&key(3)).unwrap(),
            Some(v3)
        );
        assert_eq!(
            tables.handler_processed_objects.get(&key(5)).unwrap(),
            Some(v5)
        );
        assert_eq!(
            epoch_store.handler_processed_object(&key(3)).unwrap(),
            Some(v3)
        );
        assert_eq!(
            epoch_store.handler_processed_object(&key(5)).unwrap(),
            Some(v5)
        );
    }

    /// The highest row of an id is found in memory alone, in the table
    /// alone, and across both from whichever holds the higher version, never
    /// from a neighbouring id.
    #[tokio::test]
    async fn highest_handler_processed_row_reads_from_memory_and_the_table() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();
        let state = epoch_store.handler_object_state_for_testing();
        let mut ids = [ObjectId::random(), ObjectId::random()];
        ids.sort();
        let [low, high] = ids;
        let key = |id, version: u64| ObjectKey(id, Version::from_u64(version));
        let highest = |id| epoch_store.highest_handler_processed_row(&id).unwrap();
        let complete_commit = |index, rows: &[(ObjectKey, HandlerProcessedObject)]| {
            epoch_store.assign_commit_to_transactions(index, vec![]);
            epoch_store
                .record_commit_fully_executed(index, rows, Default::default())
                .unwrap();
        };

        assert_eq!(highest(low), None);

        // In memory only.
        let low_v3 = generate_live_entry(1);
        let high_v9 = generate_live_entry(1);
        let commit_1_rows = vec![(key(low, 3), low_v3), (key(high, 9), high_v9)];
        complete_commit(1, &commit_1_rows);
        assert_eq!(state.overlay_size_for_testing(), 2);
        assert_eq!(highest(low), Some((key(low, 3), low_v3)));
        assert_eq!(highest(high), Some((key(high, 9), high_v9)));

        // Table only.
        epoch_store
            .flush_commit_rows_for_testing(1, commit_1_rows)
            .unwrap();
        assert_eq!(state.overlay_size_for_testing(), 0);
        assert_eq!(highest(low), Some((key(low, 3), low_v3)));
        assert_eq!(highest(high), Some((key(high, 9), high_v9)));

        // Both, memory holding the higher version.
        let low_v5 = generate_live_entry(2);
        complete_commit(2, &[(key(low, 5), low_v5)]);
        assert_eq!(highest(low), Some((key(low, 5), low_v5)));

        // Both, the table holding the higher version.
        epoch_store
            .flush_commit_rows_for_testing(2, vec![(key(low, 5), low_v5)])
            .unwrap();
        let low_v4 = generate_live_entry(3);
        complete_commit(3, &[(key(low, 4), low_v4)]);
        assert_eq!(state.overlay_size_for_testing(), 1);
        assert_eq!(highest(low), Some((key(low, 5), low_v5)));
        assert_eq!(highest(high), Some((key(high, 9), high_v9)));
    }

    /// The lowest row of an id above a version is found in memory alone,
    /// in the table alone, and across both from whichever holds the lower
    /// version, never at the version itself or from a neighbouring id.
    #[tokio::test]
    async fn lowest_handler_processed_row_above_reads_from_memory_and_the_table() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();
        let state = epoch_store.handler_object_state_for_testing();
        let mut ids = [ObjectId::random(), ObjectId::random()];
        ids.sort();
        let [low, high] = ids;
        let key = |id, version: u64| ObjectKey(id, Version::from_u64(version));
        let lowest_above = |id, version: u64| {
            epoch_store
                .lowest_handler_processed_row_above(&id, Version::from_u64(version))
                .unwrap()
        };
        let complete_commit = |index, rows: &[(ObjectKey, HandlerProcessedObject)]| {
            epoch_store.assign_commit_to_transactions(index, vec![]);
            epoch_store
                .record_commit_fully_executed(index, rows, Default::default())
                .unwrap();
        };

        assert_eq!(lowest_above(high, 0), None);

        // In memory only.
        let low_v9 = generate_live_entry(1);
        let high_v5 = generate_live_entry(1);
        let commit_1_rows = vec![(key(low, 9), low_v9), (key(high, 5), high_v5)];
        complete_commit(1, &commit_1_rows);
        assert_eq!(state.overlay_size_for_testing(), 2);
        assert_eq!(lowest_above(high, 3), Some((key(high, 5), high_v5)));
        assert_eq!(lowest_above(high, 5), None);
        assert_eq!(lowest_above(low, 3), Some((key(low, 9), low_v9)));
        assert_eq!(lowest_above(low, 9), None);

        // Table only.
        epoch_store
            .flush_commit_rows_for_testing(1, commit_1_rows)
            .unwrap();
        assert_eq!(state.overlay_size_for_testing(), 0);
        assert_eq!(lowest_above(high, 3), Some((key(high, 5), high_v5)));
        assert_eq!(lowest_above(high, 5), None);
        assert_eq!(lowest_above(low, 3), Some((key(low, 9), low_v9)));
        assert_eq!(lowest_above(low, 9), None);

        // Both, memory holding the lower version.
        let high_v4 = generate_live_entry(2);
        complete_commit(2, &[(key(high, 4), high_v4)]);
        assert_eq!(lowest_above(high, 3), Some((key(high, 4), high_v4)));
        assert_eq!(lowest_above(high, 4), Some((key(high, 5), high_v5)));

        // Both, the table holding the lower version.
        epoch_store
            .flush_commit_rows_for_testing(2, vec![(key(high, 4), high_v4)])
            .unwrap();
        let high_v7 = generate_live_entry(3);
        complete_commit(3, &[(key(high, 7), high_v7)]);
        assert_eq!(state.overlay_size_for_testing(), 1);
        assert_eq!(lowest_above(high, 3), Some((key(high, 4), high_v4)));
        assert_eq!(lowest_above(high, 5), Some((key(high, 7), high_v7)));
        assert_eq!(lowest_above(low, 3), Some((key(low, 9), low_v9)));
        assert_eq!(lowest_above(low, 9), None);
    }

    /// Executing a transaction whose commit the handler has assigned puts its
    /// rows in memory, produced at that commit.
    #[tokio::test]
    async fn executing_a_transaction_of_an_assigned_commit_records_its_rows_at_that_commit() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();

        let mutated = ObjectId::random();
        let effects = executed_owned_tx_effects(mutated, 5, 1);

        let key = TransactionKey::Digest(*effects.transaction_digest());
        epoch_store.assign_commit_to_transactions(6, vec![key]);
        epoch_store.record_executed_transaction(&key, &effects);

        let row = epoch_store
            .handler_processed_object(&ObjectKey(mutated, effects.lamport_version()))
            .unwrap()
            .expect("the transaction executed in assigned commit 6 has a handler-processed row");
        assert_eq!(row.produced_at, 6);
    }

    /// An execution whose commit the handler has not assigned is a bug, until
    /// this node executes synced checkpoints for the rest of the epoch; then
    /// it writes nothing. The report is a `fatal!`, which panics, so the
    /// first call runs under `catch_unwind`.
    #[tokio::test]
    async fn execution_without_an_assigned_commit_panics_unless_executing_synced_checkpoints() {
        let authority = TestAuthorityBuilder::new().build().await;
        let epoch_store = authority.epoch_store_for_testing();

        let mutated = ObjectId::random();
        let effects = executed_owned_tx_effects(mutated, 5, 1);
        let key = TransactionKey::Digest(*effects.transaction_digest());
        let written = ObjectKey(mutated, effects.lamport_version());

        let unassigned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            epoch_store.record_executed_transaction(&key, &effects);
        }));
        assert!(unassigned.is_err(), "an unassigned execution is reported");
        assert_eq!(
            epoch_store.handler_processed_object(&written).unwrap(),
            None
        );

        epoch_store.start_executing_synced_checkpoints().await;
        epoch_store.record_executed_transaction(&key, &effects);
        assert_eq!(
            epoch_store.handler_processed_object(&written).unwrap(),
            None
        );
        assert_eq!(
            epoch_store
                .handler_object_state_for_testing()
                .overlay_size_for_testing(),
            0
        );
    }

    /// The highest fully executed commit starts at the durable resume point,
    /// both on a fresh epoch and when the epoch store reopens mid-epoch, and
    /// never moves down.
    #[tokio::test]
    async fn highest_fully_executed_commit_resumes_from_the_flushed_commit() {
        let authority = TestAuthorityBuilder::new().build().await;
        let store = authority.epoch_store_for_testing().clone();
        let assert_highest = |store: &AuthorityPerEpochStore, index: CommitIndex| {
            assert_eq!(
                *store
                    .subscribe_highest_fully_executed_commit()
                    .unwrap()
                    .borrow(),
                index
            );
            assert_eq!(
                store
                    .metrics
                    .handler_object_state_highest_fully_executed_commit
                    .get(),
                index as i64
            );
        };

        assert_highest(&store, 0);
        store
            .wait_for_fully_executed_commit(0)
            .now_or_never()
            .expect("waiting for the resume point must return immediately");

        // A waiter blocked before the flushes is released by the flush of its
        // commit, not by an earlier one.
        let mut waiter = std::pin::pin!(store.wait_for_fully_executed_commit(2));
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        for index in [1, 2] {
            store.assign_commit_to_transactions(index, vec![]);
            store
                .flush_commit_through_quarantine_for_testing(index, vec![])
                .unwrap();
            assert_highest(&store, index);
            assert_eq!(futures::poll!(waiter.as_mut()).is_ready(), index == 2);
        }

        let reopened = reopen(&authority, &store);
        reopened.set_effects_store(authority.get_transaction_cache_reader().clone());
        assert_highest(&reopened, 2);

        // Completing a later commit before an earlier one raises the value;
        // the earlier completion arriving afterwards does not lower it.
        reopened.assign_commit_to_transactions(3, vec![]);
        reopened.assign_commit_to_transactions(4, vec![]);
        reopened
            .record_commit_fully_executed(4, &[], Default::default())
            .unwrap();
        reopened
            .record_commit_fully_executed(3, &[], Default::default())
            .unwrap();
        assert_highest(&reopened, 4);
    }

    /// The attestors cut off as of a horizon count only the commits through
    /// it, and a reopened epoch store reads the same from the flushed totals.
    #[tokio::test]
    async fn attestors_cut_off_count_only_commits_through_the_horizon() {
        const MAX_REFUTED_UNITS_SQUARED: u64 = 100;
        let authority = TestAuthorityBuilder::new().build().await;
        let store = authority.epoch_store_for_testing().clone();
        let totals = |entries: &[(u8, u64)]| AttestationTotals {
            refuted_units_squared: entries.iter().copied().collect(),
        };
        // Enough empty commits for the resume point's horizon to reach 5.
        let distance = store
            .protocol_config()
            .pcool_deterministic_validation_horizon_distance();
        for index in 1..=5 + distance {
            let commit_totals = match index {
                // Attestor 0 reaches the whole cut at commit 2, attestor 1
                // only with commit 5.
                2 => totals(&[(0, 100), (1, 64)]),
                5 => totals(&[(1, 36)]),
                _ => AttestationTotals::default(),
            };
            store.assign_commit_to_transactions(index, vec![]);
            store
                .record_commit_fully_executed(index, &[], commit_totals)
                .unwrap();
        }
        let cut_off = |store: &AuthorityPerEpochStore, horizon| {
            store
                .handler_object_state_for_testing()
                .attestors_cut_off_as_of(horizon, MAX_REFUTED_UNITS_SQUARED)
        };
        assert_eq!(cut_off(&store, 1), BTreeSet::new());
        assert_eq!(cut_off(&store, 4), BTreeSet::from([0]));
        assert_eq!(cut_off(&store, 5), BTreeSet::from([0, 1]));
        // A lower horizon read after a higher one still stops at it.
        assert_eq!(cut_off(&store, 4), BTreeSet::from([0]));

        for index in 1..=5 + distance {
            store
                .flush_commit_through_quarantine_for_testing(index, vec![])
                .unwrap();
        }
        // The reopened store seeds its sum only with the cutoff on, which the
        // config asserts tie to attestation.
        let _cutoff = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_validator_attestation_for_testing(true);
            config.set_checkpoint_summary_version_specific_data_for_testing(2);
            config.set_attestation_max_refuted_units_squared_for_testing(MAX_REFUTED_UNITS_SQUARED);
            config
        });
        let reopened = reopen(&authority, &store);
        // Seeded as of the resume point's horizon, before validation reads any.
        let state = reopened.handler_object_state_for_testing();
        assert!(state.is_cut_off_as_of_highest_horizon(0, MAX_REFUTED_UNITS_SQUARED));
        assert!(state.is_cut_off_as_of_highest_horizon(1, MAX_REFUTED_UNITS_SQUARED));
        assert_eq!(cut_off(&reopened, 4), BTreeSet::from([0]));
        assert_eq!(cut_off(&reopened, 5), BTreeSet::from([0, 1]));
    }
}

/// A transaction in a checkpoint the indexes have not reached by the deadline
/// is still returned, as it is final, and is reported as not indexed.
#[tokio::test]
async fn wait_for_checkpoint_inclusion_keeps_a_checkpointed_transaction_not_yet_indexed() {
    let authority_state = TestAuthorityBuilder::new().build().await;
    let digest = TransactionDigest::random();
    let seq = 5;
    let ts = 1_700_000_000_000;
    authority_state
        .epoch_store_for_testing()
        .insert_finalized_transactions(&[digest], seq, ts)
        .expect("insert_finalized_transactions should succeed");

    let results = authority_state
        .wait_for_checkpoint_inclusion(&[digest], Duration::from_millis(100))
        .await
        .expect("wait_for_checkpoint_inclusion returned error");

    // Read back from the table, without a summary to take the timestamp from.
    assert_eq!(results.get(&digest).map(|&(seq, _)| seq), Some(seq));
    assert!(!authority_state.is_checkpoint_indexed(seq).unwrap());
}

mod consensus_stats {
    use crate::authority::authority_per_epoch_store::{
        ConsensusStats, ConsensusStatsV1, ConsensusStatsV2,
    };

    const MIN_GAP: u64 = 10;

    fn record(stats: &mut ConsensusStatsV2, rounds: &[u64]) {
        for &round in rounds {
            stats.record_committed_header_round(0, round);
        }
    }

    #[test]
    fn absent_rounds_count_only_gaps_of_at_least_min_gap() {
        let mut stats = ConsensusStatsV2::new(1, MIN_GAP);
        // Gaps of 1, 8 and 0 rounds.
        record(&mut stats, &[2, 11, 12]);
        assert_eq!(stats.absent_rounds, [0]);
        // A gap of exactly `MIN_GAP` rounds counts in full.
        record(&mut stats, &[23]);
        assert_eq!(stats.absent_rounds, [10]);
        // Gaps of 9 and 30 rounds.
        record(&mut stats, &[33, 64]);
        assert_eq!(stats.absent_rounds, [40]);
        assert_eq!(stats.num_committed_header_rounds, [6]);
    }

    #[test]
    fn absent_rounds_with_min_gap_0_or_1_count_every_gap() {
        for min_gap in [0, 1] {
            let mut stats = ConsensusStatsV2::new(1, min_gap);
            // Gaps of 2, 0 and 1 rounds.
            record(&mut stats, &[3, 4, 6]);
            assert_eq!(stats.absent_rounds, [3]);
        }
    }

    #[test]
    fn a_round_not_above_the_last_one_is_ignored() {
        let mut stats = ConsensusStatsV2::new(1, MIN_GAP);
        // The gap from the start of the epoch counts.
        record(&mut stats, &[20]);
        assert_eq!(stats.absent_rounds, [19]);
        record(&mut stats, &[20, 15]);
        assert_eq!(stats.absent_rounds, [19]);
        assert_eq!(stats.num_committed_header_rounds, [1]);
        // The last round stays 20, so the next gap is measured from it.
        record(&mut stats, &[31]);
        assert_eq!(stats.absent_rounds, [29]);
        assert_eq!(stats.num_committed_header_rounds, [2]);
    }

    #[test]
    fn stored_v1_stats_still_decode_as_v1() {
        // The BCS encoding of V1 stats that epoch databases already hold:
        // variant 0, then `num_messages` [1, 2] and `num_user_transactions`
        // [3, 4].
        let bytes = [
            0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0, 0, 0, 0, 4, 0,
            0, 0, 0, 0, 0, 0,
        ];
        let v1 = ConsensusStats::V1(ConsensusStatsV1 {
            num_messages: vec![1, 2],
            num_user_transactions: vec![3, 4],
        });
        assert_eq!(bcs::from_bytes::<ConsensusStats>(&bytes).unwrap(), v1);
        assert_eq!(bcs::to_bytes(&v1).unwrap(), bytes);
    }
}

/// Scores recorded in a commit output are loaded again when the store opens.
#[tokio::test]
async fn final_validator_scores_are_loaded_when_the_store_opens() {
    let _guard =
        iota_protocol_config::ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_scorer_version_for_testing(3);
            config.set_consensus_absent_rounds_min_gap_for_testing(10);
            config.set_calculate_validator_scores_for_testing(true);
            config
        });
    let authority_state = TestAuthorityBuilder::new().build().await;
    let store = authority_state.epoch_store_for_testing();
    let scores: Vec<u64> = (0..store.committee().num_members() as u64).collect();
    let mut output = ConsensusCommitOutput::new(0, 0);
    output.record_final_validator_scores(scores.clone());
    output.set_default_commit_stats_for_testing();
    let mut batch: DBBatch = store.db_batch_for_test();
    output.write_to_batch(&store, &mut batch).unwrap();
    batch.write().unwrap();

    let reopened = reopen(&authority_state, &store);
    assert_eq!(reopened.scoreboard.scores_for_change_epoch(), scores);
}
