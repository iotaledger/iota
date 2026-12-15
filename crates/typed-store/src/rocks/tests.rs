// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    ops::{Bound, RangeBounds},
};

use rstest::rstest;
use serde::{Serialize, de::DeserializeOwned};

use super::*;
use crate::{
    be_fix_int_ser,
    database::drop_tolerant_write_options,
    traits::{DbIterator, Map},
};

fn get_iter<K, V>(db: &DBMap<K, V>) -> impl Iterator<Item = (K, V)> + use<'_, K, V>
where
    K: Serialize + DeserializeOwned,
    V: Serialize + DeserializeOwned,
{
    db.safe_iter().map(|item| item.unwrap())
}

fn get_reverse_iter<'a, K, V>(
    db: &'a DBMap<K, V>,
    range: impl RangeBounds<K> + 'a,
) -> impl Iterator<Item = Result<(K, V), TypedStoreError>> + 'a
where
    K: Serialize + DeserializeOwned,
    V: Serialize + DeserializeOwned,
{
    db.safe_range_iter_reversed(range)
}

fn get_iter_with_bounds<K, V>(
    db: &DBMap<K, V>,
    lower_bound: Option<K>,
    upper_bound: Option<K>,
) -> impl Iterator<Item = (K, V)> + use<'_, K, V>
where
    K: Serialize + DeserializeOwned,
    V: Serialize + DeserializeOwned,
{
    db.safe_iter_with_bounds(lower_bound, upper_bound)
        .map(|item| item.unwrap())
}

fn get_range_iter<'a, K, V>(
    db: &'a DBMap<K, V>,
    range: impl RangeBounds<K> + 'a,
) -> impl Iterator<Item = (K, V)> + 'a
where
    K: Serialize + DeserializeOwned,
    V: Serialize + DeserializeOwned,
{
    db.safe_range_iter(range).map(|item| item.unwrap())
}

#[tokio::test]
async fn test_open() {
    let tmp_dir = iota_common::tempdir();
    let _db = open_map::<_, u32, String>(tmp_dir.path(), None);
}

#[tokio::test]
async fn test_reopen() {
    let tmp_dir = iota_common::tempdir();
    let arc = {
        let db = open_map::<_, u32, String>(tmp_dir.path(), None);
        db.insert(&123456789, &"123456789".to_string())
            .expect("Failed to insert");
        db
    };
    let db = DBMap::<u32, String>::reopen(&arc.db, None, &ReadWriteOptions::default(), false)
        .expect("Failed to re-open storage");
    assert!(
        db.contains_key(&123456789)
            .expect("Failed to retrieve item in storage")
    );
}

#[tokio::test]
async fn test_contains_key() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123456789, &"123456789".to_string())
        .expect("Failed to insert");
    assert!(
        db.contains_key(&123456789)
            .expect("Failed to call contains key")
    );
    assert!(
        !db.contains_key(&000000000)
            .expect("Failed to call contains key")
    );
}

#[tokio::test]
async fn test_safe_drop_db() {
    let tmp_dir = iota_common::tempdir();
    let path = tmp_dir.path();
    {
        let db: DBMap<i32, String> = open_map(path, Some("table"));
        db.insert(&777, &"123".to_string()).unwrap();
    }
    assert!(
        safe_drop_db(path.to_path_buf(), Duration::from_secs(5))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_drop_records_close_duration() {
    let tmp_dir = iota_common::tempdir();
    let db_name = "test_drop_records_close_duration";
    let close_duration = DBMetrics::get()
        .op_metrics
        .rocksdb_close_duration_ms
        .with_label_values(&[db_name]);
    close_duration.set(-1);
    let db = open_cf_opts(
        tmp_dir.path(),
        None,
        MetricConf::new(db_name),
        &[(
            rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
            rocksdb::Options::default(),
        )],
    )
    .expect("failed to open rocksdb");
    drop(db);
    assert!(close_duration.get() >= 0);
}

/// A column family metrics report waiting for a blocking thread does not keep
/// the database open.
#[cfg(not(msim))]
#[test]
fn a_queued_metrics_report_does_not_keep_the_database_open() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("a current-thread runtime can be built");
    runtime.block_on(async {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || blocked.recv());
        let tmp_dir = iota_common::tempdir();
        let map: DBMap<u32, String> = open_map(tmp_dir.path(), None);
        let close = map.db.close_handle();
        // Long enough for the metrics task's first tick, due at once, to fire
        // and queue its report behind `blocker`.
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(map);
        assert!(crate::database::wait_for_database_close(close).await);
        release
            .send(())
            .expect("the blocking task waits for the release");
        blocker
            .await
            .expect("the blocking task does not panic")
            .expect("the release is sent");
    });
}

#[tokio::test]
async fn test_multi_contain() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123, &"123".to_string())
        .expect("Failed to insert");
    db.insert(&456, &"456".to_string())
        .expect("Failed to insert");
    db.insert(&789, &"789".to_string())
        .expect("Failed to insert");

    let result = db
        .multi_contains_keys([123, 456])
        .expect("Failed to check multi keys existence");

    assert_eq!(result.len(), 2);
    assert!(result[0]);
    assert!(result[1]);

    let result = db
        .multi_contains_keys([123, 987, 789])
        .expect("Failed to check multi keys existence");

    assert_eq!(result.len(), 3);
    assert!(result[0]);
    assert!(!result[1]);
    assert!(result[2]);
}

#[tokio::test]
async fn test_get() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123456789, &"123456789".to_string())
        .expect("Failed to insert");
    assert_eq!(
        Some("123456789".to_string()),
        db.get(&123456789).expect("Failed to get")
    );
    assert_eq!(None, db.get(&000000000).expect("Failed to get"));
}

#[tokio::test]
async fn test_multi_get() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123, &"123".to_string())
        .expect("Failed to insert");
    db.insert(&456, &"456".to_string())
        .expect("Failed to insert");

    let result = db.multi_get([123, 456, 789]).expect("Failed to multi get");

    assert_eq!(result.len(), 3);
    assert_eq!(result[0], Some("123".to_string()));
    assert_eq!(result[1], Some("456".to_string()));
    assert_eq!(result[2], None);
}

#[tokio::test]
async fn test_skip() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123, &"123".to_string())
        .expect("Failed to insert");
    db.insert(&456, &"456".to_string())
        .expect("Failed to insert");
    db.insert(&789, &"789".to_string())
        .expect("Failed to insert");

    // Skip all smaller
    let key_vals: Vec<_> = get_iter_with_bounds(&db, Some(456), None).collect();
    assert_eq!(key_vals.len(), 2);
    assert_eq!(key_vals[0], (456, "456".to_string()));
    assert_eq!(key_vals[1], (789, "789".to_string()));

    // Skip to the end
    assert_eq!(get_iter_with_bounds(&db, Some(999), None).count(), 0);

    // Skip to last
    assert_eq!(
        get_reverse_iter(&db, ..).next(),
        Some(Ok((789, "789".to_string()))),
    );

    // Skip to successor of first value
    assert_eq!(get_iter_with_bounds(&db, Some(000), None).count(), 3);
    assert_eq!(get_iter_with_bounds(&db, Some(000), None).count(), 3);
}

#[tokio::test]
async fn test_reverse_iter_with_bounds() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);
    db.insert(&123, &"123".to_string())
        .expect("Failed to insert");
    db.insert(&456, &"456".to_string())
        .expect("Failed to insert");
    db.insert(&789, &"789".to_string())
        .expect("Failed to insert");

    let mut iter = get_reverse_iter(&db, ..=999);
    assert_eq!(iter.next().unwrap(), Ok((789, "789".to_string())));

    db.insert(&999, &"999".to_string())
        .expect("Failed to insert");
    let mut iter = get_reverse_iter(&db, ..=999);
    assert_eq!(iter.next().unwrap(), Ok((999, "999".to_string())));

    let mut iter = get_reverse_iter(&db, ..);
    assert_eq!(iter.next().unwrap(), Ok((999, "999".to_string())));
}

#[tokio::test]
async fn test_remove() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&123456789, &"123456789".to_string())
        .expect("Failed to insert");
    assert!(db.get(&123456789).expect("Failed to get").is_some());

    db.remove(&123456789).expect("Failed to remove");
    assert!(db.get(&123456789).expect("Failed to get").is_none());
}

#[tokio::test]
async fn test_iter() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);
    db.insert(&123456789, &"123456789".to_string())
        .expect("Failed to insert");
    db.insert(&987654321, &"987654321".to_string())
        .expect("Failed to insert");

    let mut iter = get_iter(&db);

    assert_eq!(Some((123456789, "123456789".to_string())), iter.next());
    assert_eq!(Some((987654321, "987654321".to_string())), iter.next());
    assert_eq!(None, iter.next());
}

#[tokio::test]
async fn test_iter_reverse() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    db.insert(&1, &"1".to_string()).expect("Failed to insert");
    db.insert(&2, &"2".to_string()).expect("Failed to insert");
    db.insert(&3, &"3".to_string()).expect("Failed to insert");

    let mut iter = get_reverse_iter(&db, ..);
    assert_eq!(Some(Ok((3, "3".to_string()))), iter.next());
    assert_eq!(Some(Ok((2, "2".to_string()))), iter.next());
    assert_eq!(Some(Ok((1, "1".to_string()))), iter.next());
    assert_eq!(None, iter.next());

    let mut iter = get_iter_with_bounds(&db, Some(1), None);
    assert_eq!(Some((1, "1".to_string())), iter.next());
    assert_eq!(Some((2, "2".to_string())), iter.next());
}

#[tokio::test]
async fn test_insert_batch() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);
    let keys_vals = (1..100).map(|i| (i, i.to_string()));
    let mut insert_batch = db.batch();
    insert_batch
        .insert_batch(&db, keys_vals.clone())
        .expect("Failed to batch insert");
    insert_batch.write().expect("Failed to execute batch");
    for (k, v) in keys_vals {
        let val = db.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }
}

#[tokio::test]
async fn test_insert_batch_across_cf() {
    let tmp_dir = iota_common::tempdir();
    let rocks = open_rocksdb(tmp_dir.path(), &["First_CF", "Second_CF"]);

    let db_cf_1 = DBMap::reopen(
        &rocks,
        Some("First_CF"),
        &ReadWriteOptions::default(),
        false,
    )
    .expect("Failed to open storage");
    let keys_vals_1 = (1..100).map(|i| (i, i.to_string()));

    let db_cf_2 = DBMap::reopen(
        &rocks,
        Some("Second_CF"),
        &ReadWriteOptions::default(),
        false,
    )
    .expect("Failed to open storage");
    let keys_vals_2 = (1000..1100).map(|i| (i, i.to_string()));

    let mut batch = db_cf_1.batch();
    batch
        .insert_batch(&db_cf_1, keys_vals_1.clone())
        .expect("Failed to batch insert")
        .insert_batch(&db_cf_2, keys_vals_2.clone())
        .expect("Failed to batch insert");

    batch.write().expect("Failed to execute batch");
    for (k, v) in keys_vals_1 {
        let val = db_cf_1.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }

    for (k, v) in keys_vals_2 {
        let val = db_cf_2.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }
}

#[tokio::test]
async fn test_insert_batch_across_different_db() {
    let tmp_dir1 = iota_common::tempdir();
    let rocks = open_rocksdb(tmp_dir1.path(), &["First_CF", "Second_CF"]);
    let tmp_dir2 = iota_common::tempdir();
    let rocks2 = open_rocksdb(tmp_dir2.path(), &["First_CF", "Second_CF"]);

    let db_cf_1: DBMap<i32, String> = DBMap::reopen(
        &rocks,
        Some("First_CF"),
        &ReadWriteOptions::default(),
        false,
    )
    .expect("Failed to open storage");
    let keys_vals_1 = (1..100).map(|i| (i, i.to_string()));

    let db_cf_2: DBMap<i32, String> = DBMap::reopen(
        &rocks2,
        Some("Second_CF"),
        &ReadWriteOptions::default(),
        false,
    )
    .expect("Failed to open storage");
    let keys_vals_2 = (1000..1100).map(|i| (i, i.to_string()));

    assert!(
        db_cf_1
            .batch()
            .insert_batch(&db_cf_1, keys_vals_1)
            .expect("Failed to batch insert")
            .insert_batch(&db_cf_2, keys_vals_2)
            .is_err()
    );
}

#[tokio::test]
async fn test_delete_batch() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map::<_, u32, String>(tmp_dir.path(), None);

    let keys_vals = (1..100).map(|i| (i, i.to_string()));
    let mut batch = db.batch();
    batch
        .insert_batch(&db, keys_vals)
        .expect("Failed to batch insert");

    // delete the odd-index keys
    let deletion_keys = (1..100).step_by(2);
    batch
        .delete_batch(&db, deletion_keys)
        .expect("Failed to batch delete");

    batch.write().expect("Failed to execute batch");

    for (k, _) in get_iter(&db) {
        assert_eq!(k % 2, 0);
    }
}

#[tokio::test]
async fn test_delete_range() {
    let tmp_dir = iota_common::tempdir();
    let options = ReadWriteOptions::default();
    let db: DBMap<i32, String> = DBMap::reopen(
        &open_rocksdb(tmp_dir.path(), &[rocksdb::DEFAULT_COLUMN_FAMILY_NAME]),
        None,
        &options,
        false,
    )
    .unwrap();

    // Note that the last element is (100, "100".to_owned()) here
    let keys_vals = (0..101).map(|i| (i, i.to_string()));
    let mut batch = db.batch();
    batch
        .insert_batch(&db, keys_vals)
        .expect("Failed to batch insert");

    batch
        .schedule_delete_range(&db, &50, &100)
        .expect("Failed to delete range");

    batch.write().expect("Failed to execute batch");

    for k in 0..50 {
        assert!(db.contains_key(&k).expect("Failed to query legal key"),);
    }
    for k in 50..100 {
        assert!(!db.contains_key(&k).expect("Failed to query legal key"));
    }

    // range operator is not inclusive of to
    assert!(db.contains_key(&100).expect("Failed to query legal key"));
}

mod delete_all {
    use super::*;

    #[tokio::test]
    async fn deletes_every_entry() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<i32, String> = open_map(tmp_dir.path(), None);

        let mut batch = db.batch();
        batch
            .insert_batch(&db, (0..101).map(|i| (i, i.to_string())))
            .expect("Failed to batch insert");
        batch.write().expect("Failed to execute batch");

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
        assert_eq!(get_iter(&db).count(), 0);

        // The tombstone must not shadow entries written after it, including one
        // at the key it ended on.
        db.insert(&100, &"100".to_owned())
            .expect("Failed to insert");
        assert_eq!(
            vec![(100, "100".to_owned())],
            get_iter(&db).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn deletes_a_single_entry() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<i32, String> = open_map(tmp_dir.path(), None);

        db.insert(&1, &"1".to_owned()).expect("Failed to insert");

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn deletes_an_all_ones_last_key() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<u64, String> = open_map(tmp_dir.path(), None);

        // The greatest key serializes to all ones, so no key of the same length
        // sorts above it.
        for k in [0, 1, u64::MAX] {
            db.insert(&k, &k.to_string()).expect("Failed to insert");
        }

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn deletes_an_empty_key() {
        let tmp_dir = iota_common::tempdir();
        // A unit key serializes to no bytes at all, so the last key is the
        // empty one.
        let db: DBMap<(), String> = open_map(tmp_dir.path(), None);

        db.insert(&(), &"value".to_owned())
            .expect("Failed to insert");

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn deletes_signed_keys() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<i32, String> = open_map(tmp_dir.path(), None);

        // Negative keys serialize above the positive ones, so the last key in
        // the table is -1 rather than 7.
        for k in [-5, -1, 0, 7] {
            db.insert(&k, &k.to_string()).expect("Failed to insert");
        }

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn deletes_variable_length_keys() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<String, String> = open_map(tmp_dir.path(), None);

        for k in ["a", "bb", "ccc"] {
            db.insert(&k.to_owned(), &k.to_uppercase())
                .expect("Failed to insert");
        }

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn deletes_entries_already_on_disk() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<i32, String> = open_map(tmp_dir.path(), None);

        for i in 0..10 {
            db.insert(&i, &i.to_string()).expect("Failed to insert");
        }
        // Move the entries out of the memtable, so the tombstone has to cover
        // entries already written to SST files.
        db.flush().expect("Failed to flush");

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn succeeds_on_an_empty_map() {
        let tmp_dir = iota_common::tempdir();
        let db: DBMap<i32, String> = open_map(tmp_dir.path(), None);

        db.schedule_delete_all().expect("Failed to delete all");

        assert!(db.is_empty());
    }

    #[tokio::test]
    async fn leaves_other_column_families_intact() {
        let tmp_dir = iota_common::tempdir();
        let rocks = open_rocksdb(tmp_dir.path(), &["First_CF", "Second_CF"]);
        let options = ReadWriteOptions::default();
        let db_cf_1: DBMap<i32, String> = DBMap::reopen(&rocks, Some("First_CF"), &options, false)
            .expect("Failed to open storage");
        let db_cf_2: DBMap<i32, String> = DBMap::reopen(&rocks, Some("Second_CF"), &options, false)
            .expect("Failed to open storage");

        let keys_vals_2 = (0..10).map(|i| (i, i.to_string())).collect::<Vec<_>>();
        let mut batch = db_cf_1.batch();
        batch
            .insert_batch(&db_cf_1, (0..10).map(|i| (i, i.to_string())))
            .expect("Failed to batch insert")
            .insert_batch(&db_cf_2, keys_vals_2.clone())
            .expect("Failed to batch insert");
        batch.write().expect("Failed to execute batch");

        db_cf_1.schedule_delete_all().expect("Failed to delete all");

        assert!(db_cf_1.is_empty());
        assert_eq!(keys_vals_2, get_iter(&db_cf_2).collect::<Vec<_>>());
    }
}

#[tokio::test]
async fn test_delete_range_across_databases_is_rejected() {
    let first_dir = iota_common::tempdir();
    let second_dir = iota_common::tempdir();
    let first_db: DBMap<i32, String> = open_map(first_dir.path(), None);
    let second_db: DBMap<i32, String> = open_map(second_dir.path(), None);

    let mut batch = first_db.batch();
    let err = batch
        .schedule_delete_range(&second_db, &0, &10)
        .expect_err("Deleting a range in another database should be rejected");

    assert!(matches!(err, TypedStoreError::CrossDBBatch));
}

#[tokio::test]
async fn test_iter_with_bounds() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    // Add [1, 50) and (50, 100) in the db
    for i in 1..100 {
        if i != 50 {
            db.insert(&i, &i.to_string()).unwrap();
        }
    }

    // Tests basic bounded scan.
    let db_iter = get_iter_with_bounds(&db, Some(20), Some(90));
    assert_eq!(
        (20..50)
            .chain(51..90)
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Don't specify upper bound.
    let db_iter = get_iter_with_bounds(&db, Some(20), None);
    assert_eq!(
        (20..50)
            .chain(51..100)
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Don't specify lower bound.
    let db_iter = get_iter_with_bounds(&db, None, Some(90));
    assert_eq!(
        (1..50)
            .chain(51..90)
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Don't specify any bounds.
    let db_iter = get_iter_with_bounds(&db, None, None);
    assert_eq!(
        (1..50)
            .chain(51..100)
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Specify a bound outside of dataset.
    let db_iter = db.safe_iter_with_bounds(Some(200), Some(300));
    assert!(db_iter.collect::<Vec<_>>().is_empty());

    // Skip to first key in the bound (bound is [1, 50))
    let db_iter = get_iter_with_bounds(&db, Some(1), Some(50));
    assert_eq!(
        (1..50).map(|i| (i, i.to_string())).collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );
}

#[rstest]
#[tokio::test]
async fn test_range_iter() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);

    // Add [1, 50) and (50, 100) in the db
    for i in 1..100 {
        if i != 50 {
            db.insert(&i, &i.to_string()).unwrap();
        }
    }

    // Tests basic range iterating with inclusive end.
    let db_iter = get_range_iter(&db, 10..=20);
    assert_eq!(
        (10..21).map(|i| (i, i.to_string())).collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Tests range with min start and exclusive end.
    let db_iter = get_range_iter(&db, ..20);
    assert_eq!(
        (1..20).map(|i| (i, i.to_string())).collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Tests range with max end.
    let db_iter = get_range_iter(&db, 60..);
    assert_eq!(
        (60..100).map(|i| (i, i.to_string())).collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );

    // Skip to first key in the bound (bound is [1, 49))
    let db_iter = get_range_iter(&db, 1..49);
    assert_eq!(
        (1..49).map(|i| (i, i.to_string())).collect::<Vec<_>>(),
        db_iter.collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_safe_range_iter_inclusive_upper_bound_at_max() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u8, String> = open_map(tmp_dir.path(), None);
    db.insert(&100u8, &"100".to_string()).unwrap();
    db.insert(&u8::MAX, &"max".to_string()).unwrap();

    let results: Vec<_> = get_range_iter(&db, 100u8..=u8::MAX).collect();
    assert_eq!(
        vec![(100u8, "100".to_string()), (u8::MAX, "max".to_string())],
        results,
        "Range ..=u8::MAX must include the entry at u8::MAX",
    );
}

#[tokio::test]
async fn test_reversed_safe_iter_inclusive_upper_bound_at_max() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u8, String> = open_map(tmp_dir.path(), None);
    db.insert(&100u8, &"100".to_string()).unwrap();
    db.insert(&u8::MAX, &"max".to_string()).unwrap();

    let results: Vec<_> = get_reverse_iter(&db, ..=u8::MAX)
        .map(|item| item.unwrap())
        .collect();
    assert_eq!(
        vec![(u8::MAX, "max".to_string()), (100u8, "100".to_string())],
        results,
        "safe_range_iter_reversed with ..=u8::MAX must include the entry at u8::MAX",
    );
}

#[tokio::test]
async fn test_safe_range_iter_exclusive_lower_bound_at_max() {
    use std::ops::Bound;

    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u8, String> = open_map(tmp_dir.path(), None);
    db.insert(&100u8, &"100".to_string()).unwrap();
    db.insert(&u8::MAX, &"max".to_string()).unwrap();

    let results: Vec<_> =
        get_range_iter(&db, (Bound::Excluded(u8::MAX), Bound::Unbounded)).collect();
    assert_eq!(
        Vec::<(u8, String)>::new(),
        results,
        "Range (Excluded(u8::MAX), Unbounded) must yield no entries -- there is no key strictly greater than u8::MAX",
    );
}

#[tokio::test]
async fn test_safe_range_iter_exclusive_lower_bound_at_max_with_inclusive_upper() {
    use std::ops::Bound;

    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u8, String> = open_map(tmp_dir.path(), None);
    db.insert(&100u8, &"100".to_string()).unwrap();
    db.insert(&u8::MAX, &"max".to_string()).unwrap();

    let results: Vec<_> =
        get_range_iter(&db, (Bound::Excluded(u8::MAX), Bound::Included(u8::MAX))).collect();
    assert_eq!(
        Vec::<(u8, String)>::new(),
        results,
        "Range (Excluded(u8::MAX), Included(u8::MAX)) must yield no entries -- the lower bound excludes the only candidate",
    );
}

#[tokio::test]
async fn test_safe_range_iter_reversed_matches_forward() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u32, String> = open_map(tmp_dir.path(), None);
    fill_for_range_symmetry(&db);
    assert_reversed_matches_forward(&db);
}

/// A tagged map owes the same symmetry, and owes it with the neighbouring tags
/// populated across the whole key space: its bounds are computed by a different
/// function from the plain map's, and it is the reverse scan that carries its
/// upper bound in the seek rather than in the read options.
#[tokio::test]
async fn tagged_reversed_scan_matches_forward() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let open = |tag: u8| {
        TaggedDBMap::<u32, String>::reopen(&db, "shared", tag, &ReadWriteOptions::default(), false)
            .expect("failed to open the map")
    };
    let below = open(0);
    let map = open(1);
    let above = open(2);

    for neighbour in [&below, &above] {
        neighbour
            .multi_insert([(0, "noise".to_string()), (u32::MAX, "noise".to_string())])
            .unwrap();
    }
    fill_for_range_symmetry(&map);

    assert_reversed_matches_forward(&map);
}

type RangeOfKeys = (std::ops::Bound<u32>, std::ops::Bound<u32>);

/// Fills a map with `[1, 100)`, so that bounds like 20 and 50 land on existing
/// keys and exercise the "skip the boundary key" path of the reverse seek.
fn fill_for_range_symmetry<'a, M: Map<'a, u32, String>>(map: &M)
where
    M::Error: std::fmt::Debug,
{
    for i in 1..100u32 {
        map.insert(&i, &i.to_string()).unwrap();
    }
}

/// A reverse scan yields exactly what the forward one does, reversed, for every
/// shape a range can take. Written for any map, so that a tagged map is held to
/// what a plain one does even though it computes its bounds elsewhere.
fn assert_reversed_matches_forward<'a, M: Map<'a, u32, String>>(map: &'a M) {
    use std::ops::Bound::{Excluded, Included, Unbounded};

    let check = |range: RangeOfKeys| {
        let forward: Vec<_> = map.safe_range_iter(range).map(|r| r.unwrap()).collect();
        let mut reversed: Vec<_> = map
            .safe_range_iter_reversed(range)
            .map(|r| r.unwrap())
            .collect();
        reversed.reverse();
        assert_eq!(
            forward, reversed,
            "reversed(range) must equal forward(range) reversed; range = {range:?}",
        );
    };

    check((Included(10), Excluded(20))); // 10..20, boundary key 20 exists
    check((Included(10), Included(20))); // 10..=20
    check((Excluded(10), Excluded(20))); // (10, 20)
    check((Unbounded, Excluded(20))); // ..20
    check((Unbounded, Included(20))); // ..=20
    check((Included(50), Unbounded)); // 50..
    check((Excluded(50), Unbounded)); // (50, ..)
    check((Unbounded, Unbounded)); // full table
    check((Included(40), Excluded(40))); // empty
    check((Included(50), Included(50))); // single element
    check((Included(0), Included(u32::MAX))); // the whole key space
    check((Excluded(0), Excluded(u32::MAX)));
}

#[tokio::test]
async fn test_safe_iter_with_prefix() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u64, u64), String> = open_map(tmp_dir.path(), None);
    for (a, b) in [(1u64, 1u64), (1, 2), (1, 3), (2, 1), (2, 2)] {
        db.insert(&(a, b), &format!("{a}-{b}")).unwrap();
    }

    let forward: Vec<_> = db
        .safe_iter_with_prefix(&1u64)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        vec![
            ((1, 1), "1-1".to_string()),
            ((1, 2), "1-2".to_string()),
            ((1, 3), "1-3".to_string()),
        ],
        forward,
        "prefix scan must yield exactly the entries under the prefix",
    );

    let reversed: Vec<_> = db
        .safe_iter_with_prefix_reversed(&1u64)
        .map(|r| r.unwrap())
        .collect();
    let mut expected = forward;
    expected.reverse();
    assert_eq!(
        expected, reversed,
        "reversed prefix scan must be forward reversed"
    );

    // The neighbouring prefix must not leak in.
    let other: Vec<_> = db
        .safe_iter_with_prefix(&2u64)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        vec![((2, 1), "2-1".to_string()), ((2, 2), "2-2".to_string())],
        other,
    );
}

#[tokio::test]
async fn test_safe_iter_with_prefix_at_max() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u8, u8), String> = open_map(tmp_dir.path(), None);
    for (a, b) in [(254u8, 9u8), (255, 1), (255, 2)] {
        db.insert(&(a, b), &format!("{a}-{b}")).unwrap();
    }

    // Prefix 0xFF has no representable upper bound; the scan runs to the end of
    // the column family and must still exclude the lower neighbour.
    let got: Vec<_> = db
        .safe_iter_with_prefix(&u8::MAX)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        vec![
            ((255, 1), "255-1".to_string()),
            ((255, 2), "255-2".to_string()),
        ],
        got,
    );
}

#[tokio::test]
async fn test_safe_iter_with_prefix_multi_field() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u64, u64, u64), String> = open_map(tmp_dir.path(), None);
    for (a, b, c) in [
        (1u64, 1u64, 9u64), // different second field
        (1, 2, 0),
        (1, 2, 7),
        (1, 2, u64::MAX), // boundary at the third field's max
        (1, 3, 0),        // next second field
        (2, 2, 0),        // different first field
    ] {
        db.insert(&(a, b, c), &format!("{a}-{b}-{c}")).unwrap();
    }

    // A two-field prefix must select exactly the keys whose first two fields
    // match, equivalent to the closed range over the whole third-field space.
    let by_prefix: Vec<_> = db
        .safe_iter_with_prefix(&(1u64, 2u64))
        .map(|r| r.unwrap())
        .collect();
    let by_range: Vec<_> = db
        .safe_range_iter((1u64, 2u64, u64::MIN)..=(1u64, 2u64, u64::MAX))
        .map(|r| r.unwrap())
        .collect();

    assert_eq!(by_prefix, by_range);
    assert_eq!(
        vec![(1, 2, 0), (1, 2, 7), (1, 2, u64::MAX)],
        by_prefix.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
    );
}

#[tokio::test]
async fn test_safe_iter_surfaces_deserialization_error() {
    // A bad VALUE: store <u32, u8>, reopen with a wider value type. The stored
    // 1-byte values cannot deserialize into (u64, u64). Forward and reverse
    // iteration share `SafeIter::next`, so both must surface the error rather
    // than silently ending the scan.
    {
        let tmp_dir = iota_common::tempdir();
        let arc = {
            let db = open_map::<_, u32, u8>(tmp_dir.path(), None);
            db.insert(&1, &7).unwrap();
            db.insert(&2, &8).unwrap();
            db
        };
        let db =
            DBMap::<u32, (u64, u64)>::reopen(&arc.db, None, &ReadWriteOptions::default(), false)
                .expect("failed to reopen");

        let forward = db.safe_iter().next();
        assert!(
            matches!(forward, Some(Err(TypedStoreError::Serialization(_)))),
            "forward iteration must yield Some(Err(..)) on a bad value; got {forward:?}",
        );
        let reverse = db.safe_range_iter_reversed(..).next();
        assert!(
            matches!(reverse, Some(Err(TypedStoreError::Serialization(_)))),
            "reverse iteration must yield Some(Err(..)) on a bad value; got {reverse:?}",
        );
    }

    // A bad KEY: store <u8, u32>, reopen with a wider key type so the key itself
    // fails to deserialize (exercises the other error arm of `SafeIter::next`).
    {
        let tmp_dir = iota_common::tempdir();
        let arc = {
            let db = open_map::<_, u8, u32>(tmp_dir.path(), None);
            db.insert(&1, &7).unwrap();
            db
        };
        let db =
            DBMap::<(u64, u64), u32>::reopen(&arc.db, None, &ReadWriteOptions::default(), false)
                .expect("failed to reopen");

        let first = db.safe_iter().next();
        assert!(
            matches!(first, Some(Err(TypedStoreError::Serialization(_)))),
            "a key that fails to deserialize must yield Some(Err(..)); got {first:?}",
        );
    }
}

#[tokio::test]
async fn test_prefix_from_matches_old_bounded_scan() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u64, u64), String> = open_map(tmp_dir.path(), None);
    for (a, b) in [(1u64, 10u64), (1, 20), (1, 30), (2, 5)] {
        db.insert(&(a, b), &format!("{a}-{b}")).unwrap();
    }

    // Old approach: explicit bounds [(1, cursor), (1, u64::MAX)) -- upper
    // EXCLUSIVE.
    let old = |cursor: Option<u64>| -> Vec<(u64, u64)> {
        db.safe_iter_with_bounds(Some((1u64, cursor.unwrap_or(0))), Some((1u64, u64::MAX)))
            .skip(usize::from(cursor.is_some()))
            .map(|r| r.unwrap().0)
            .collect()
    };
    // New approach: prefix-from with the same cursor as the key remainder.
    let new = |cursor: Option<u64>| -> Vec<(u64, u64)> {
        db.safe_iter_with_prefix_from(&1u64, Bound::Included(&cursor.unwrap_or(0)))
            .skip(usize::from(cursor.is_some()))
            .map(|r| r.unwrap().0)
            .collect()
    };

    // For all realistic data the prefix scan is equivalent to the old bounds.
    for cursor in [None, Some(10u64), Some(20), Some(30)] {
        assert_eq!(old(cursor), new(cursor), "cursor {cursor:?}");
    }

    // The only divergence: the old exclusive `(1, u64::MAX)` upper bound dropped
    // an entry sitting exactly at that tail; the prefix scan correctly keeps it.
    db.insert(&(1u64, u64::MAX), &"max".to_string()).unwrap();
    assert!(!old(None).contains(&(1, u64::MAX)));
    assert!(new(None).contains(&(1, u64::MAX)));
}

#[tokio::test]
async fn test_safe_iter_with_prefix_from() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u64, u64), String> = open_map(tmp_dir.path(), None);
    for (a, b) in [(1u64, 1u64), (1, 2), (1, 3), (1, u64::MAX), (2, 1)] {
        db.insert(&(a, b), &format!("{a}-{b}")).unwrap();
    }
    let keys = |lower: Bound<&u64>| -> Vec<(u64, u64)> {
        db.safe_iter_with_prefix_from(&1u64, lower)
            .map(|r| r.unwrap().0)
            .collect()
    };

    // Resume the prefix-1 scan from cursor 2 (inclusive); the upper bound is still
    // the end of prefix 1, so (1, 1) and the whole prefix 2 are excluded.
    let got: Vec<_> = db
        .safe_iter_with_prefix_from(&1u64, Bound::Included(&2u64))
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        vec![
            ((1, 2), "1-2".to_string()),
            ((1, 3), "1-3".to_string()),
            ((1, u64::MAX), format!("1-{}", u64::MAX)),
        ],
        got,
    );

    // An exclusive bound resumes strictly after the cursor, also when the
    // cursor's row does not exist.
    assert_eq!(keys(Bound::Excluded(&2)), [(1, 3), (1, u64::MAX)]);
    db.remove(&(1, 2)).unwrap();
    assert_eq!(keys(Bound::Excluded(&2)), [(1, 3), (1, u64::MAX)]);

    // Excluding the maximum remainder (an all-0xFF tail) yields an empty
    // scan rather than the next prefix's keys.
    assert!(keys(Bound::Excluded(&u64::MAX)).is_empty());

    // An unbounded lower bound covers the whole prefix.
    assert_eq!(keys(Bound::Unbounded), [(1, 1), (1, 3), (1, u64::MAX)]);

    // `safe_iter_with_prefix_after` is the exclusive form: strictly after the
    // cursor, or the whole prefix without one.
    let after = |cursor: Option<&u64>| -> Vec<(u64, u64)> {
        db.safe_iter_with_prefix_after(&1u64, cursor)
            .map(|r| r.unwrap().0)
            .collect()
    };
    assert_eq!(after(Some(&2)), keys(Bound::Excluded(&2)));
    assert_eq!(after(None), keys(Bound::Unbounded));
}

#[tokio::test]
async fn test_safe_iter_with_prefix_from_multi_field() {
    // The bound is the *entire* remainder after the prefix, i.e. both
    // trailing fields here, not just the one nearest the prefix.
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u8, u64, u8), String> = open_map(tmp_dir.path(), None);
    for (a, b, c) in [
        (1u8, 2u64, 0u8),
        (1, 2, u8::MAX),
        (1, 3, 0),
        (1, u64::MAX, u8::MAX),
        (2, 0, 0),
    ] {
        db.insert(&(a, b, c), &format!("{a}-{b}-{c}")).unwrap();
    }
    let keys = |lower: Bound<&(u64, u8)>| -> Vec<(u8, u64, u8)> {
        db.safe_iter_with_prefix_from(&1u8, lower)
            .map(|r| r.unwrap().0)
            .collect()
    };

    // A carry within the tail (`(2, 0xFF)` rolls over to `(3, 0)`) drops every
    // `(1, 2, _)` entry, not just the one at the excluded value.
    assert_eq!(
        keys(Bound::Excluded(&(2u64, u8::MAX))),
        [(1, 3, 0), (1, u64::MAX, u8::MAX)],
    );
    assert_eq!(
        keys(Bound::Excluded(&(2u64, 0u8))),
        [(1, 2, u8::MAX), (1, 3, 0), (1, u64::MAX, u8::MAX)],
    );
    // The all-0xFF tail is the true end of the prefix's key space; excluding
    // it must not spill into prefix 2.
    assert!(keys(Bound::Excluded(&(u64::MAX, u8::MAX))).is_empty());
    assert_eq!(
        keys(Bound::Included(&(3u64, 0u8))),
        [(1, 3, 0), (1, u64::MAX, u8::MAX)],
    );
    assert_eq!(
        keys(Bound::Unbounded),
        [
            (1, 2, 0),
            (1, 2, u8::MAX),
            (1, 3, 0),
            (1, u64::MAX, u8::MAX)
        ],
    );
}

#[tokio::test]
async fn test_safe_iter_with_prefix_from_unsized_tail() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<(u8, String), String> = open_map(tmp_dir.path(), None);
    for (a, b) in [(1u8, "a"), (1, "b"), (1, "c"), (2, "a")] {
        db.insert(&(a, b.to_string()), &format!("{a}-{b}")).unwrap();
    }
    let keys = |lower: Bound<&str>| -> Vec<(u8, String)> {
        db.safe_iter_with_prefix_from(&1u8, lower)
            .map(|r| r.unwrap().0)
            .collect()
    };

    assert_eq!(keys(Bound::Excluded("b")), [(1, "c".to_string())]);
    assert_eq!(
        keys(Bound::Included("b")),
        [(1, "b".to_string()), (1, "c".to_string())],
    );
}

#[tokio::test]
async fn test_safe_range_iter_reversed_inclusive_ranges() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<u32, String> = open_map(tmp_dir.path(), None);
    for i in 1..100u32 {
        db.insert(&i, &i.to_string()).unwrap();
    }

    // Closed range: [10, 20] in descending order.
    let got: Vec<_> = db
        .safe_range_iter_reversed(10..=20)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        (10..=20)
            .rev()
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        got,
    );

    // Upper-only inclusive range: [.., 20] in descending order.
    let got: Vec<_> = db
        .safe_range_iter_reversed(..=20)
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        (1..=20)
            .rev()
            .map(|i| (i, i.to_string()))
            .collect::<Vec<_>>(),
        got,
    );
}

#[tokio::test]
async fn test_is_empty() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<i32, String> = open_map(tmp_dir.path(), Some("table"));
    // Test empty map is truly empty
    assert!(db.is_empty());

    let keys_vals = (0..101).map(|i| (i, i.to_string()));
    let mut insert_batch = db.batch();
    insert_batch
        .insert_batch(&db, keys_vals)
        .expect("Failed to batch insert");

    insert_batch.write().expect("Failed to execute batch");

    // Check we have multiple entries and not empty
    assert!(db.safe_iter().count() > 1);
    assert!(!db.is_empty());
}

#[tokio::test]
async fn test_multi_insert() {
    // Init a DB
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<i32, String> = open_map(tmp_dir.path(), Some("table"));
    // Create kv pairs
    let keys_vals = (0..101).map(|i| (i, i.to_string()));

    db.multi_insert(keys_vals.clone())
        .expect("Failed to multi-insert");

    for (k, v) in keys_vals {
        let val = db.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }
}

/// A snapshot keeps reading the state it was taken at: rows written,
/// overwritten or deleted afterwards are invisible to a scan through it,
/// while a plain scan sees them.
#[tokio::test]
async fn a_snapshot_scan_ignores_later_writes() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);
    db.insert(&1, &"one".to_string()).unwrap();
    db.insert(&2, &"two".to_string()).unwrap();

    let snapshot = db.db.snapshot();

    db.insert(&2, &"two changed".to_string()).unwrap();
    db.insert(&3, &"three".to_string()).unwrap();
    db.remove(&1).unwrap();

    let at_view: Vec<_> = db
        .safe_iter_at_snapshot(&snapshot)
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        at_view,
        vec![(1, "one".to_string()), (2, "two".to_string())],
        "the scan must see the state the snapshot was taken at",
    );

    let now: Vec<_> = db.safe_iter().map(Result::unwrap).collect();
    assert_eq!(
        now,
        vec![(2, "two changed".to_string()), (3, "three".to_string())],
        "a plain scan must see the writes the snapshot is holding back",
    );
}

/// A shared snapshot reads like a borrowed one, and its iterators keep it
/// alive after the caller has dropped its own handle.
#[tokio::test]
async fn a_shared_snapshot_reads_ignore_later_writes() {
    let tmp_dir = iota_common::tempdir();
    let db = open_map(tmp_dir.path(), None);
    db.insert(&1, &"one".to_string()).unwrap();
    db.insert(&2, &"two".to_string()).unwrap();

    let snapshot = Arc::new(db.db.shared_snapshot());

    db.insert(&2, &"two changed".to_string()).unwrap();
    db.insert(&3, &"three".to_string()).unwrap();
    db.remove(&1).unwrap();

    assert_eq!(
        db.get_at_shared_snapshot(&snapshot, &1).unwrap(),
        Some("one".to_string())
    );
    assert_eq!(db.get_at_shared_snapshot(&snapshot, &3).unwrap(), None);

    let iter = db.safe_range_iter_at_shared_snapshot(snapshot.clone(), 2..);
    drop(snapshot);
    assert_eq!(
        iter.map(Result::unwrap).collect::<Vec<_>>(),
        vec![(2, "two".to_string())],
    );
}

/// A table cannot be read through a snapshot of another database.
#[tokio::test]
async fn a_shared_snapshot_of_another_database_is_rejected() {
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<i32, String> = open_map(tmp_dir.path().join("a"), None);
    let other: DBMap<i32, String> = open_map(tmp_dir.path().join("b"), None);
    let snapshot = Arc::new(other.db.shared_snapshot());

    assert!(db.get_at_shared_snapshot(&snapshot, &1).is_err());
    let mut iter = db.safe_range_iter_at_shared_snapshot(snapshot, ..);
    assert!(iter.next().unwrap().is_err());
}

#[tokio::test]
async fn test_multi_remove() {
    // Init a DB
    let tmp_dir = iota_common::tempdir();
    let db: DBMap<i32, String> = open_map(tmp_dir.path(), Some("table"));

    // Create kv pairs
    let keys_vals = (0..101).map(|i| (i, i.to_string()));

    db.multi_insert(keys_vals.clone())
        .expect("Failed to multi-insert");

    // Check insertion
    for (k, v) in keys_vals.clone() {
        let val = db.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }

    // Remove 50 items
    db.multi_remove(keys_vals.clone().map(|kv| kv.0).take(50))
        .expect("Failed to multi-remove");
    assert_eq!(db.safe_iter().count(), 101 - 50);

    // Check that the remaining are present
    for (k, v) in keys_vals.skip(50) {
        let val = db.get(&k).expect("Failed to get inserted key");
        assert_eq!(Some(v), val);
    }
}

#[tokio::test]
async fn open_as_secondary_test() {
    let tmp_dir = iota_common::tempdir();
    let primary_path = tmp_dir.path();

    // Init a DB
    let primary_db: DBMap<i32, String> = open_map(primary_path, Some("table"));
    // Create kv pairs
    let keys_vals = (0..101).map(|i| (i, i.to_string()));

    primary_db
        .multi_insert(keys_vals.clone())
        .expect("Failed to multi-insert");

    let opt = rocksdb::Options::default();
    let secondary_store = open_cf_opts_secondary(
        primary_path,
        None,
        None,
        MetricConf::default(),
        &[("table", opt)],
    )
    .unwrap();
    let secondary_db = DBMap::<i32, String>::reopen(
        &secondary_store,
        Some("table"),
        &ReadWriteOptions::default(),
        false,
    )
    .unwrap();

    secondary_db.try_catch_up_with_primary().unwrap();
    // Check secondary
    for (k, v) in keys_vals {
        assert_eq!(secondary_db.get(&k).unwrap(), Some(v));
    }

    // Update the value from 0 to 10
    primary_db.insert(&0, &"10".to_string()).unwrap();

    // This should still be stale since secondary is behind
    assert_eq!(secondary_db.get(&0).unwrap(), Some("0".to_string()));

    // Try force catchup
    secondary_db.try_catch_up_with_primary().unwrap();

    // New value should be present
    assert_eq!(secondary_db.get(&0).unwrap(), Some("10".to_string()));
}

#[tokio::test]
async fn a_column_family_can_be_created_at_runtime() {
    let tmp_dir = iota_common::tempdir();
    let path = tmp_dir.path();
    {
        let db = open_rocksdb(path, &["static_cf"]);
        assert!(db.cf_handle("dynamic_cf").is_none());
        db.create_cf("dynamic_cf", &rocksdb::Options::default())
            .expect("Failed to create column family");
        assert!(db.cf_handle("dynamic_cf").is_some());

        // Creating an already-existing column family must fail.
        assert!(
            db.create_cf("dynamic_cf", &rocksdb::Options::default())
                .is_err()
        );

        let map = DBMap::<u32, String>::reopen(
            &db,
            Some("dynamic_cf"),
            &ReadWriteOptions::default(),
            false,
        )
        .expect("Failed to open map on dynamic column family");
        map.insert(&1, &"one".to_string())
            .expect("Failed to insert");
        assert_eq!(map.get(&1).unwrap(), Some("one".to_string()));

        // The dynamically created column family must be covered by flush_all:
        // its memtable reaches disk as an SST file of that column family.
        let sst_files = || {
            db.live_files()
                .expect("Failed to list live files")
                .into_iter()
                .filter(|file| file.column_family_name == "dynamic_cf")
                .count()
        };
        assert_eq!(sst_files(), 0, "the row must still be in the memtable");
        db.flush_all().expect("Failed to flush");
        assert_eq!(sst_files(), 1, "flush_all must cover the column family");
    }
    {
        // The column family is rediscovered when reopening the database from
        // disk without declaring it.
        let db = open_rocksdb(path, &["static_cf"]);
        assert!(db.cf_handle("dynamic_cf").is_some());
        let map = DBMap::<u32, String>::reopen(
            &db,
            Some("dynamic_cf"),
            &ReadWriteOptions::default(),
            false,
        )
        .expect("Failed to open map on rediscovered column family");
        assert_eq!(map.get(&1).unwrap(), Some("one".to_string()));

        db.drop_cf("dynamic_cf")
            .expect("Failed to drop column family");
        assert!(db.cf_handle("dynamic_cf").is_none());
    }
    {
        // A dropped column family stays gone after reopening.
        let db = open_rocksdb(path, &["static_cf"]);
        assert!(db.cf_handle("dynamic_cf").is_none());
    }
}

/// Differently-typed [`TaggedDBMap`]s share one column family without their
/// rows surfacing in each other: gets, full scans in both directions,
/// bounded ranges, single-key writes, and deletes all stay within their
/// map's tag.
#[tokio::test]
async fn tagged_dbmaps_share_a_column_family() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let numbers: TaggedDBMap<u32, String> =
        TaggedDBMap::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the numbers map");
    let words: TaggedDBMap<String, u64> =
        TaggedDBMap::reopen(&db, "shared", 1, &ReadWriteOptions::default(), false)
            .expect("failed to open the words map");

    let mut batch = numbers.batch();
    batch
        .insert_batch_tagged(&numbers, [(1, "one".to_string()), (2, "two".to_string())])
        .unwrap()
        .insert_batch_tagged(&words, [("one".to_string(), 1), ("two".to_string(), 2)])
        .unwrap();
    batch.write().unwrap();

    // The rows are in the named column family, under the tagged keys, and not
    // in the default one the maps would fall back to if the name were ignored.
    let shared = DBMap::<(u8, u32), String>::reopen(
        &db,
        Some("shared"),
        &ReadWriteOptions::default(),
        false,
    )
    .expect("failed to open the shared column family");
    assert_eq!(shared.get(&(0, 1)).unwrap(), Some("one".to_string()));
    assert_eq!(shared.safe_iter().count(), 4);

    // Point lookups stay within the tag.
    assert_eq!(numbers.get(&1).unwrap(), Some("one".to_string()));
    assert_eq!(words.get(&"two".to_string()).unwrap(), Some(2));
    assert_eq!(
        numbers.multi_get([1, 2, 3]).unwrap(),
        vec![Some("one".to_string()), Some("two".to_string()), None]
    );
    assert_eq!(
        numbers.multi_contains_keys([1, 3]).unwrap(),
        vec![true, false]
    );
    assert!(words.contains_key(&"one".to_string()).unwrap());

    // Full scans in both directions yield only the map's own rows.
    let rows: Vec<_> = numbers.safe_iter().collect::<Result<_, _>>().unwrap();
    assert_eq!(rows, vec![(1, "one".to_string()), (2, "two".to_string())]);
    let rows: Vec<_> = numbers
        .safe_range_iter_reversed(..)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(2, "two".to_string()), (1, "one".to_string())]);
    let rows: Vec<_> = words.safe_iter().collect::<Result<_, _>>().unwrap();
    assert_eq!(rows, vec![("one".to_string(), 1), ("two".to_string(), 2)]);

    // Bounded ranges honour their own inclusivity, in both directions.
    let rows: Vec<_> = numbers
        .safe_range_iter(2..=u32::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(2, "two".to_string())]);
    let rows: Vec<_> = numbers
        .safe_iter_with_bounds(None, Some(2))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, "one".to_string())]);
    let rows: Vec<_> = numbers
        .safe_range_iter(1..2)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, "one".to_string())]);
    let rows: Vec<_> = numbers
        .safe_range_iter((Bound::Excluded(1), Bound::Included(2)))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(2, "two".to_string())]);
    let rows: Vec<_> = numbers
        .safe_range_iter_reversed(u32::MIN..=1)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, "one".to_string())]);
    let rows: Vec<_> = numbers
        .safe_range_iter_reversed(..2)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, "one".to_string())]);

    // Single-key writes stay within the tag as well.
    numbers.insert(&3, &"three".to_string()).unwrap();
    assert_eq!(numbers.get(&3).unwrap(), Some("three".to_string()));
    numbers.remove(&3).unwrap();
    assert_eq!(numbers.get(&3).unwrap(), None);

    // Deletes stay within the tag.
    let mut batch = numbers.batch();
    batch.delete_batch_tagged(&numbers, [1, 2]).unwrap();
    batch.write().unwrap();
    assert!(numbers.is_empty());
    assert!(!words.is_empty());
    assert_eq!(words.get(&"one".to_string()).unwrap(), Some(1));
}

/// Ranges are bounded by the serialized keys, so for a key type whose encoding
/// does not order the way `Ord` does they cover something else. Pinned here
/// because it surprises callers; a plain `DBMap` behaves the same way.
#[tokio::test]
async fn tagged_ranges_follow_the_key_encoding_rather_than_ord() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let words: TaggedDBMap<String, u32> =
        TaggedDBMap::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the words map");
    let signed: TaggedDBMap<i32, u32> =
        TaggedDBMap::reopen(&db, "shared", 1, &ReadWriteOptions::default(), false)
            .expect("failed to open the signed map");

    // A string is serialized with its length first, so the order is by length.
    words
        .multi_insert([
            ("b".to_string(), 0),
            ("aa".to_string(), 0),
            ("aaa".to_string(), 0),
        ])
        .unwrap();
    let keys: Vec<_> = words
        .safe_iter()
        .map(|row| row.unwrap().0)
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        ["b", "aa", "aaa"],
        "Ord would order these differently"
    );
    assert!(
        words
            .safe_range_iter("aa".to_string().."b".to_string())
            .next()
            .is_none(),
        "the upper bound serializes below the lower one"
    );

    // A negative integer is two's complement, so it sorts above the positives.
    signed.multi_insert([(0, 0), (1, 0), (-1, 0)]).unwrap();
    let keys: Vec<_> = signed.safe_iter().map(|row| row.unwrap().0).collect();
    assert_eq!(keys, [0, 1, -1], "Ord would order these differently");
    assert!(signed.safe_range_iter(-1..=1).next().is_none());
}

/// Clearing a map that holds nothing writes nothing, whatever its tag: a
/// tombstone would be read past by every iterator of the column family until
/// compaction drops it.
#[tokio::test]
async fn clearing_an_empty_tagged_map_writes_nothing() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let writes_so_far = || match &db.storage {
        crate::database::Storage::Rocks(rocks) => rocks.underlying.latest_sequence_number(),
        _ => unreachable!("the database is rocksdb"),
    };
    let open = |tag| {
        TaggedDBMap::<u32, String>::reopen(&db, "shared", tag, &ReadWriteOptions::default(), false)
            .expect("failed to open the map")
    };

    // The maximum tag ends its range on the last entry, the others on the tag
    // that follows, so each takes its own path to the same answer.
    for tag in [0, u8::MAX] {
        let map = open(tag);
        let before = writes_so_far();
        map.schedule_delete_all().expect("failed to clear the map");
        assert_eq!(writes_so_far(), before, "tag {tag} wrote over nothing");
    }

    // And a map that does hold rows still writes its tombstone.
    let map = open(0);
    map.insert(&1, &"one".to_string()).unwrap();
    let before = writes_so_far();
    map.schedule_delete_all().expect("failed to clear the map");
    assert!(writes_so_far() > before);
    assert!(map.is_empty());
}

/// A tag belongs to its column family, so the same one is free in another.
#[tokio::test]
async fn a_tag_is_free_in_another_column_family() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared", "other"]);

    let numbers =
        TaggedDBMap::<u32, String>::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the numbers map");
    let words =
        TaggedDBMap::<String, u64>::reopen(&db, "other", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the words map");

    numbers.insert(&1, &"one".to_string()).unwrap();
    words.insert(&"one".to_string(), &1).unwrap();
    assert_eq!(numbers.get(&1).unwrap(), Some("one".to_string()));
    assert_eq!(words.get(&"one".to_string()).unwrap(), Some(1));
}

/// Reads `key` from the `[CFOptions "cf_name"]` section of the database's
/// current OPTIONS file.
fn cf_option(path: &Path, cf_name: &str, key: &str) -> String {
    let current = std::fs::read_dir(path)
        .expect("Failed to read the database directory")
        .filter_map(|entry| {
            let name = entry.expect("Failed to read a directory entry").file_name();
            name.to_str()?.starts_with("OPTIONS-").then_some(name)
        })
        .max()
        .expect("The database has no OPTIONS file");
    let options = std::fs::read_to_string(path.join(current)).expect("Failed to read the options");

    options
        .split(&format!("[CFOptions \"{cf_name}\"]"))
        .nth(1)
        .expect("The options name no such column family")
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("The column family has no {key} option"))
        .to_owned()
}

/// A column family created at runtime keeps its options when the database is
/// reopened without declaring it, instead of falling back to the rocksdb
/// defaults.
#[tokio::test]
async fn a_rediscovered_column_family_keeps_its_options() {
    let tmp_dir = iota_common::tempdir();
    let path = tmp_dir.path();
    let declared = |cf: &'static str| {
        open_cf_opts(
            path,
            None,
            MetricConf::default(),
            &[(cf, default_db_options().options)],
        )
        .expect("Failed to open rocksdb")
    };
    {
        let db = declared("static_cf");
        db.create_cf("dynamic_cf", &default_db_options().options)
            .expect("Failed to create column family");
    }

    // Reopened without naming the runtime column family, so it is rediscovered.
    let _db = declared("static_cf");
    assert_eq!(
        cf_option(path, "dynamic_cf", "bottommost_compression"),
        cf_option(path, "static_cf", "bottommost_compression"),
    );
}

/// The default column family is opened with the crate's options from the start,
/// rather than with the rocksdb defaults its wrapper would otherwise give it.
#[tokio::test]
async fn the_default_column_family_keeps_the_crate_s_options() {
    let tmp_dir = iota_common::tempdir();
    let path = tmp_dir.path();
    let declared = || {
        open_cf_opts(
            path,
            None,
            MetricConf::default(),
            &[("static_cf", default_db_options().options)],
        )
        .expect("Failed to open rocksdb")
    };

    // The database is new, so nothing is there to rediscover.
    let db = declared();
    let expected = cf_option(path, "static_cf", "bottommost_compression");
    assert_eq!(
        cf_option(
            path,
            rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
            "bottommost_compression"
        ),
        expected,
    );

    // And the options do not change when it is rediscovered on the next open.
    drop(db);
    let _db = declared();
    assert_eq!(
        cf_option(
            path,
            rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
            "bottommost_compression"
        ),
        expected,
    );
}

/// Opening a map on a column family the database does not have is refused,
/// rather than yielding a map whose every operation panics.
#[tokio::test]
async fn opening_a_map_on_a_missing_column_family_fails() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["static_cf"]);

    assert!(matches!(
        DBMap::<u32, String>::reopen(&db, Some("absent"), &ReadWriteOptions::default(), false),
        Err(TypedStoreError::UnregisteredColumn(cf)) if cf == "absent"
    ));
}

/// Dropping the default column family is refused before rocksdb is asked,
/// because its wrapper would lose the handle on the way to being refused.
#[tokio::test]
async fn the_default_column_family_cannot_be_dropped() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["static_cf"]);
    let map = DBMap::<u32, String>::reopen(&db, None, &ReadWriteOptions::default(), false)
        .expect("Failed to open map on the default column family");

    assert!(db.drop_cf(rocksdb::DEFAULT_COLUMN_FAMILY_NAME).is_err());

    // The column family is still there, and still usable.
    assert!(db.cf_handle(rocksdb::DEFAULT_COLUMN_FAMILY_NAME).is_some());
    map.insert(&1, &"one".to_string())
        .expect("Failed to insert");
    assert_eq!(map.get(&1).unwrap(), Some("one".to_string()));
}

/// A column family can be dropped and created again on one database handle,
/// and comes back empty.
#[tokio::test]
async fn a_dropped_column_family_can_be_created_again() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["static_cf"]);
    let options = rocksdb::Options::default();
    db.create_cf("cycled", &options)
        .expect("Failed to create column family");
    {
        let map =
            DBMap::<u32, String>::reopen(&db, Some("cycled"), &ReadWriteOptions::default(), false)
                .expect("Failed to open map");
        map.insert(&1, &"one".to_string())
            .expect("Failed to insert");
    }

    db.drop_cf("cycled").expect("Failed to drop column family");
    assert!(
        DBMap::<u32, String>::reopen(&db, Some("cycled"), &ReadWriteOptions::default(), false)
            .is_err()
    );

    db.create_cf("cycled", &options)
        .expect("Failed to create column family again");
    let map =
        DBMap::<u32, String>::reopen(&db, Some("cycled"), &ReadWriteOptions::default(), false)
            .expect("Failed to open map on the recreated column family");
    assert_eq!(map.get(&1).unwrap(), None);
}

/// `flush_all` covers the `default` column family, which rocksdb opens for
/// every database and which no caller declares.
#[tokio::test]
async fn flush_all_covers_the_default_column_family() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["static_cf"]);
    let map = DBMap::<u32, String>::reopen(&db, None, &ReadWriteOptions::default(), false)
        .expect("Failed to open map on the default column family");
    map.insert(&1, &"one".to_string())
        .expect("Failed to insert");

    let sst_files = || {
        db.live_files()
            .expect("Failed to list live files")
            .into_iter()
            .filter(|file| file.column_family_name == "default")
            .count()
    };
    assert_eq!(sst_files(), 0, "the row must still be in the memtable");
    db.flush_all().expect("Failed to flush");
    assert_eq!(
        sst_files(),
        1,
        "flush_all must cover the default column family"
    );
}

/// A tagged batch write refuses a map from another database, as an untagged
/// one does.
#[tokio::test]
async fn tagged_batch_rejects_a_map_from_another_database() {
    let tmp_dirs = [iota_common::tempdir(), iota_common::tempdir()];
    let dbs = tmp_dirs.each_ref().map(|dir| {
        let db = open_rocksdb(dir.path(), &["shared"]);
        TaggedDBMap::<u32, String>::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the map")
    });
    let [map, other] = &dbs;

    let mut batch = map.batch();
    assert!(matches!(
        batch.insert_batch_tagged(other, [(1, "one".to_string())]),
        Err(TypedStoreError::CrossDBBatch)
    ));
    assert!(matches!(
        batch.delete_batch_tagged(other, [1]),
        Err(TypedStoreError::CrossDBBatch)
    ));
}

/// A bounded range stays within its own tag even when the upper bound is the
/// maximum key, where making the exclusive rocksdb bound would otherwise carry
/// into the next tag's key range — while still yielding that maximum key.
#[tokio::test]
async fn tagged_range_iter_stays_within_its_tag() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    // The neighbouring tag's key must serialize to fewer, all-zero bytes: the
    // escaped bound is tag 1 followed by zeros, and only a shorter all-zero key
    // sorts below it.
    let wide: TaggedDBMap<u64, String> =
        TaggedDBMap::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false)
            .expect("failed to open the wide map");
    let narrow: TaggedDBMap<u8, String> =
        TaggedDBMap::reopen(&db, "shared", 1, &ReadWriteOptions::default(), false)
            .expect("failed to open the narrow map");

    let mut batch = wide.batch();
    batch
        .insert_batch_tagged(
            &wide,
            [(1, "one".to_string()), (u64::MAX, "max".to_string())],
        )
        .unwrap()
        .insert_batch_tagged(&narrow, [(0, "zero".to_string())])
        .unwrap();
    batch.write().unwrap();

    let rows: Vec<_> = wide
        .safe_range_iter(0..=u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![(1, "one".to_string()), (u64::MAX, "max".to_string())]
    );
    let rows: Vec<_> = wide
        .safe_range_iter_reversed(0..=u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![(u64::MAX, "max".to_string()), (1, "one".to_string())]
    );

    // The neighbouring tag keeps its row and reaches it through its own range.
    let rows: Vec<_> = narrow
        .safe_range_iter(0..=u8::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(0, "zero".to_string())]);
}

/// Clearing a tagged map removes all of its own entries and none of the
/// entries the other tags keep in the same column family.
#[tokio::test]
async fn tagged_schedule_delete_all_clears_only_its_own_tag() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let open = |tag: u8| {
        TaggedDBMap::<u32, String>::reopen(&db, "shared", tag, &ReadWriteOptions::default(), false)
            .expect("failed to open the map")
    };
    // The cleared tag has an immediate neighbour on either side, and the
    // maximum tag has no following tag to bound its own range against.
    let below = open(0);
    let cleared = open(1);
    let above = open(2);
    let last = open(u8::MAX);

    let mut batch = cleared.batch();
    for map in [&below, &cleared, &above, &last] {
        batch
            .insert_batch_tagged(
                map,
                [(0, "zero".to_string()), (u32::MAX, "max".to_string())],
            )
            .unwrap();
    }
    batch.write().unwrap();

    let entries = |map: &TaggedDBMap<u32, String>| -> Vec<(u32, String)> {
        map.safe_iter().collect::<Result<_, _>>().unwrap()
    };
    let expected = vec![(0, "zero".to_string()), (u32::MAX, "max".to_string())];

    cleared.schedule_delete_all().unwrap();
    assert!(entries(&cleared).is_empty());
    assert_eq!(entries(&below), expected);
    assert_eq!(entries(&above), expected);
    assert_eq!(entries(&last), expected);

    // The maximum tag takes the bound from its own last key.
    last.schedule_delete_all().unwrap();
    assert!(entries(&last).is_empty());
    assert_eq!(entries(&below), expected);
    assert_eq!(entries(&above), expected);

    // Clearing an already empty map is a no-op, at the maximum tag too.
    cleared.schedule_delete_all().unwrap();
    last.schedule_delete_all().unwrap();
    assert_eq!(entries(&below), expected);
}

/// Operations on a column family dropped at runtime must report
/// [`TypedStoreError::UnregisteredColumn`] rather than panicking.
#[tokio::test]
async fn operations_on_a_dropped_column_family_report_an_error() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["doomed"]);
    let map =
        DBMap::<u32, String>::reopen(&db, Some("doomed"), &ReadWriteOptions::default(), false)
            .expect("the map should open");
    map.insert(&1, &"one".to_string())
        .expect("the row should insert");

    let tagged: TaggedDBMap<u32, String> =
        TaggedDBMap::reopen(&db, "doomed", 0, &ReadWriteOptions::default(), false)
            .expect("the tagged map should open");

    db.drop_cf("doomed").expect("the column family should drop");

    let assert_unregistered = |op: &str, error: TypedStoreError| {
        assert!(
            matches!(&error, TypedStoreError::UnregisteredColumn(cf) if cf == "doomed"),
            "{op}: unexpected error: {error}"
        );
    };

    assert_unregistered("get", map.get(&1).unwrap_err());
    assert_unregistered("contains_key", map.contains_key(&1).unwrap_err());
    assert_unregistered("multi_get", map.multi_get([1, 2, 3]).unwrap_err());
    assert_unregistered("insert", map.insert(&2, &"two".to_string()).unwrap_err());
    assert_unregistered("remove", map.remove(&1).unwrap_err());

    // A batch resolves the handle when the operation is staged, not at write.
    let mut batch = map.batch();
    assert_unregistered(
        "insert_batch",
        batch
            .insert_batch(&map, [(3u32, "three".to_string())])
            .map(drop)
            .unwrap_err(),
    );
    assert_unregistered(
        "delete_batch",
        batch.delete_batch(&map, [1u32]).map(drop).unwrap_err(),
    );
    assert_unregistered(
        "schedule_delete_range",
        batch
            .schedule_delete_range(&map, &0, &9)
            .map(drop)
            .unwrap_err(),
    );

    // A scan reports the error as its first item, having no fallible
    // constructor.
    for (op, mut scan) in [
        ("safe_iter", map.safe_iter()),
        ("safe_range_iter", map.safe_range_iter(..)),
        ("safe_range_iter_reversed", map.safe_range_iter_reversed(..)),
    ] {
        assert_unregistered(
            op,
            scan.next()
                .expect("the scan should yield an item")
                .unwrap_err(),
        );
    }

    // `is_empty` has no error channel; a dropped column family reads as
    // non-empty rather than empty.
    assert!(!map.is_empty());

    // A tagged map opened before the drop reports the same errors.
    assert_unregistered("tagged get", tagged.get(&1).unwrap_err());
    assert_unregistered(
        "tagged multi_get",
        tagged.multi_get([1]).map(drop).unwrap_err(),
    );
    let mut batch = tagged.batch();
    assert_unregistered(
        "tagged insert_batch",
        batch
            .insert_batch_tagged(&tagged, [(1u32, "one".to_string())])
            .map(drop)
            .unwrap_err(),
    );
    assert_unregistered(
        "tagged scan",
        tagged
            .safe_range_iter(..)
            .next()
            .expect("the scan should yield an item")
            .unwrap_err(),
    );

    assert_unregistered(
        "compact_range",
        map.compact_range(&0u32, &9u32).unwrap_err(),
    );
    // The one deliberate exception: flushing a dropped column family is a
    // no-op, not an error.
    map.flush()
        .expect("a flush of a dropped column family is a no-op");
}

/// With `ignore_missing_column_families`, a batch staged before its column
/// family is dropped still writes: the dropped entries are discarded and the
/// other column family's entries land.
#[tokio::test]
async fn a_batch_staged_before_a_drop_still_writes() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["doomed", "kept"]);
    let doomed =
        DBMap::<u32, String>::reopen(&db, Some("doomed"), &ReadWriteOptions::default(), false)
            .expect("the doomed map should open");
    let kept = DBMap::<u32, String>::reopen(&db, Some("kept"), &ReadWriteOptions::default(), false)
        .expect("the kept map should open");

    let mut batch = doomed.batch();
    batch
        .insert_batch(&doomed, [(1u32, "one".to_string())])
        .unwrap();
    batch
        .insert_batch(&kept, [(1u32, "one".to_string())])
        .unwrap();

    db.drop_cf("doomed").expect("the column family should drop");

    batch
        .write_opt(&drop_tolerant_write_options())
        .expect("the batch should write");
    assert_eq!(kept.get(&1).unwrap(), Some("one".to_string()));

    kept.insert(&2, &"two".to_string())
        .expect("the kept column family should still accept writes");
    assert_eq!(kept.safe_iter().count(), 2);
    assert!(db.cf_handle("doomed").is_none());
}

/// Without `ignore_missing_column_families`, a write fails when an entry's
/// column family was dropped after staging.
#[tokio::test]
async fn a_dropped_column_family_fails_a_batch_write_by_default() {
    let tmp_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["doomed", "kept"]);
    let doomed =
        DBMap::<u32, String>::reopen(&db, Some("doomed"), &ReadWriteOptions::default(), false)
            .expect("the doomed map should open");
    let kept = DBMap::<u32, String>::reopen(&db, Some("kept"), &ReadWriteOptions::default(), false)
        .expect("the kept map should open");

    let mut batch = doomed.batch();
    batch
        .insert_batch(&doomed, [(1u32, "one".to_string())])
        .unwrap();
    batch
        .insert_batch(&kept, [(1u32, "one".to_string())])
        .unwrap();

    db.drop_cf("doomed").expect("the column family should drop");
    assert!(
        batch.write().is_err(),
        "the default write options should not discard the dropped entry"
    );
}

/// Rows written through SST files read back as if inserted directly: sorted,
/// with a repeated key keeping its last value, across files whose key ranges
/// overlap.
#[tokio::test]
async fn sst_files_ingest_into_the_table() {
    let tmp_dir = iota_common::tempdir();
    let files_dir = iota_common::tempdir();
    let db = open_map::<_, u32, String>(tmp_dir.path(), Some("table"));
    let options = rocksdb::Options::default();

    let mut first = SstFileBuffer::<u32, String>::new();
    for key in [5, 1, 9, 3] {
        first.insert(&key, &format!("first {key}")).unwrap();
    }
    first.insert(&1, &"first 1 again".to_string()).unwrap();
    let mut second = SstFileBuffer::<u32, String>::new();
    for key in [4, 2, 8] {
        second.insert(&key, &format!("second {key}")).unwrap();
    }
    let paths = [
        files_dir.path().join("1.sst"),
        files_dir.path().join("2.sst"),
    ];
    first.write_file(&paths[0], &options).unwrap();
    second.write_file(&paths[1], &options).unwrap();
    assert!(first.is_empty(), "writing a file must empty the buffer");

    db.ingest_sst_files(&paths).unwrap();

    assert_eq!(
        get_iter(&db).collect::<Vec<_>>(),
        vec![
            (1, "first 1 again".to_string()),
            (2, "second 2".to_string()),
            (3, "first 3".to_string()),
            (4, "second 4".to_string()),
            (5, "first 5".to_string()),
            (8, "second 8".to_string()),
            (9, "first 9".to_string()),
        ]
    );
    assert!(
        paths.iter().all(|path| !path.exists()),
        "ingestion must move the files into the database"
    );
}

/// Rows of tagged tables sharing a column family, written to one SST file
/// per table and ingested together, read back through each table alone.
#[tokio::test]
async fn tagged_sst_files_ingest_into_their_tables() {
    let tmp_dir = iota_common::tempdir();
    let files_dir = iota_common::tempdir();
    let db = open_rocksdb(tmp_dir.path(), &["shared"]);
    let numbers: TaggedDBMap<u32, String> =
        TaggedDBMap::reopen(&db, "shared", 0, &ReadWriteOptions::default(), false).unwrap();
    let words: TaggedDBMap<String, u64> =
        TaggedDBMap::reopen(&db, "shared", 1, &ReadWriteOptions::default(), false).unwrap();
    let options = rocksdb::Options::default();

    let mut number_rows = SstFileBuffer::new();
    for key in [3, 1, 2] {
        number_rows
            .insert_tagged(&numbers, &key, &format!("number {key}"))
            .unwrap();
    }
    let mut word_rows = SstFileBuffer::new();
    word_rows
        .insert_tagged(&words, &"two".to_string(), &2)
        .unwrap();
    word_rows
        .insert_tagged(&words, &"one".to_string(), &1)
        .unwrap();
    let paths = [
        files_dir.path().join("numbers.sst"),
        files_dir.path().join("words.sst"),
    ];
    number_rows.write_file(&paths[0], &options).unwrap();
    word_rows.write_file(&paths[1], &options).unwrap();

    numbers.ingest_sst_files(&paths).unwrap();

    assert_eq!(
        numbers.safe_iter().map(Result::unwrap).collect::<Vec<_>>(),
        vec![
            (1, "number 1".to_string()),
            (2, "number 2".to_string()),
            (3, "number 3".to_string()),
        ]
    );
    assert_eq!(
        words.safe_iter().map(Result::unwrap).collect::<Vec<_>>(),
        vec![("one".to_string(), 1), ("two".to_string(), 2)]
    );
}

fn open_map<P: AsRef<Path>, K, V>(path: P, opt_cf: Option<&str>) -> DBMap<K, V> {
    let cf_key = opt_cf.unwrap_or(rocksdb::DEFAULT_COLUMN_FAMILY_NAME);
    DBMap::<K, V>::reopen(
        &open_rocksdb(path, &[cf_key]),
        opt_cf,
        &ReadWriteOptions::default(),
        false,
    )
    .expect("failed to open rocksdb")
}

fn open_rocksdb<P: AsRef<Path>>(path: P, opt_cfs: &[&str]) -> Arc<Database> {
    let opts = rocksdb::Options::default();
    open_cf_opts(
        path,
        None,
        MetricConf::default(),
        &opt_cfs
            .iter()
            .map(|cf| (*cf, opts.clone()))
            .collect::<Vec<_>>(),
    )
    .expect("failed to open rocksdb")
}

/// A directory not created yet reports the free space of the file system it
/// will be created on.
#[test]
fn a_directory_still_to_be_created_reports_its_file_systems_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("historic").join("ledger");
    assert!(!missing.exists());

    let free = available_disk_space(&missing).expect("the parent directory exists");
    assert!(free > 0);
    let parent_free = available_disk_space(dir.path()).unwrap();
    // Other processes write meanwhile, so the two only agree roughly.
    assert!(
        free.abs_diff(parent_free) < 1 << 30,
        "{free} vs {parent_free}"
    );
}

/// A map labelled with [`DBMap::with_metrics_label`] reports its operations
/// under that label instead of its column family name.
#[tokio::test]
async fn a_relabelled_map_reports_its_operations_under_the_label() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_map::<_, u64, u64>(dir.path(), Some("relabelled_cf"))
        .with_metrics_label("relabelled_label");
    db.insert(&1, &1).unwrap();
    assert_eq!(db.get(&1).unwrap(), Some(1));

    let gets = &crate::DBMetrics::get()
        .op_metrics
        .rocksdb_get_latency_seconds;
    assert!(
        gets.with_label_values(&["relabelled_label"])
            .get_sample_count()
            > 0
    );
    assert_eq!(
        gets.with_label_values(&["relabelled_cf"])
            .get_sample_count(),
        0
    );
}

/// Keys shaped like an `(ObjectId, Version)` key: a 32-byte prefix followed
/// by a big-endian `u64`.
type PrefixedKey = ([u8; 32], u64);

const PREFIX_LEN: usize = 32;

fn prefixed_id(i: u8) -> [u8; 32] {
    let mut id = [0u8; 32];
    id[0] = i.wrapping_mul(37);
    id[31] = i;
    id
}

fn open_prefixed_map(path: &Path) -> DBMap<PrefixedKey, u64> {
    let options = default_db_options().with_fixed_prefix_extractor(PREFIX_LEN);
    let db = open_cf_opts(
        path,
        None,
        MetricConf::default(),
        &[("prefixed", options.options.clone())],
    )
    .expect("Failed to open rocksdb");
    DBMap::reopen(&db, Some("prefixed"), &options.rw_options, true).expect("Failed to open storage")
}

fn insert_row(
    db: &DBMap<PrefixedKey, u64>,
    reference: &mut BTreeMap<PrefixedKey, u64>,
    key: PrefixedKey,
) {
    let value = key.1 * 1000 + u64::from(key.0[31]);
    db.insert(&key, &value).unwrap();
    reference.insert(key, value);
}

/// Rows for the even ids at versions 1, 5 and 9, and for the all-`0xFF` id,
/// which has no next prefix. The caller flushes them to a file.
fn insert_file_rows(db: &DBMap<PrefixedKey, u64>, reference: &mut BTreeMap<PrefixedKey, u64>) {
    for i in (0..64u8).step_by(2) {
        for version in [1, 5, 9] {
            insert_row(db, reference, (prefixed_id(i), version));
        }
    }
    insert_row(db, reference, ([0xFF; 32], 7));
}

/// Rows for the odd ids at versions 2, 6 and 10, a row at version 20 for the
/// ids divisible by four, which then have rows in the file and in the
/// memtable, and one more for the all-`0xFF` id.
fn insert_memtable_rows(db: &DBMap<PrefixedKey, u64>, reference: &mut BTreeMap<PrefixedKey, u64>) {
    for i in (1..64u8).step_by(2) {
        for version in [2, 6, 10] {
            insert_row(db, reference, (prefixed_id(i), version));
        }
    }
    for i in (0..64u8).step_by(4) {
        insert_row(db, reference, (prefixed_id(i), 20));
    }
    insert_row(db, reference, ([0xFF; 32], 11));
}

/// Rows for 64 ids, the even ids' rows in a file and the odd ids' rows in
/// the memtable. Returns the rows as the reference.
fn populate_prefixed_map(db: &DBMap<PrefixedKey, u64>) -> BTreeMap<PrefixedKey, u64> {
    let mut reference = BTreeMap::new();
    insert_file_rows(db, &mut reference);
    db.flush().unwrap();
    insert_memtable_rows(db, &mut reference);
    reference
}

fn rows<K, V>(iter: DbIterator<'_, (K, V)>) -> Vec<(K, V)> {
    iter.map(|row| row.unwrap()).collect()
}

/// Every kind of scan returns what `reference` holds: scans that stay within
/// one prefix in both directions, scans that cross prefixes and point reads.
fn assert_every_scan_exact(db: &DBMap<PrefixedKey, u64>, reference: &BTreeMap<PrefixedKey, u64>) {
    let versions = [0u64, 1, 2, 5, 6, 9, 10, 11, 20, 30, u64::MAX - 1, u64::MAX];

    for id in (0..70u8).map(prefixed_id).chain([[0xFF; 32]]) {
        let expected: Vec<_> = reference
            .range((id, 0)..=(id, u64::MAX))
            .map(|(key, value)| (*key, *value))
            .collect();
        assert_eq!(rows(db.safe_iter_with_prefix(&id)), expected, "{id:?}");
        let mut reversed = expected.clone();
        reversed.reverse();
        assert_eq!(
            rows(db.safe_iter_with_prefix_reversed(&id)),
            reversed,
            "{id:?}"
        );
        for version in versions {
            let above: Vec<_> = expected
                .iter()
                .filter(|(key, _)| key.1 > version)
                .copied()
                .collect();
            assert_eq!(
                rows(db.safe_iter_with_prefix_from(&id, Bound::Excluded(&version))),
                above,
                "{id:?} above {version}"
            );
            let from: Vec<_> = expected
                .iter()
                .filter(|(key, _)| key.1 >= version)
                .copied()
                .collect();
            assert_eq!(
                rows(db.safe_iter_with_prefix_from(&id, Bound::Included(&version))),
                from,
                "{id:?} from {version}"
            );
            let below: Vec<_> = expected
                .iter()
                .filter(|(key, _)| key.1 < version)
                .copied()
                .collect();
            assert_eq!(
                rows(db.safe_range_iter((id, 0)..(id, version))),
                below,
                "{id:?} below {version}"
            );
            let mut below_reversed = below;
            below_reversed.reverse();
            assert_eq!(
                rows(db.safe_range_iter_reversed((id, 0)..(id, version))),
                below_reversed,
                "{id:?} below {version} reversed"
            );
            assert_eq!(
                db.get(&(id, version)).unwrap(),
                reference.get(&(id, version)).copied(),
                "{id:?} at {version}"
            );
        }
    }

    let all: Vec<_> = reference
        .iter()
        .map(|(key, value)| (*key, *value))
        .collect();
    assert_eq!(rows(db.safe_iter()), all);
    // The ids rise with `i` only while `i * 37` does not wrap.
    let range = (prefixed_id(1), 5)..(prefixed_id(4), 6);
    let expected: Vec<_> = reference
        .range(range.clone())
        .map(|(key, value)| (*key, *value))
        .collect();
    assert_eq!(rows(db.safe_range_iter(range.clone())), expected);
    let mut reversed = expected;
    reversed.reverse();
    assert_eq!(rows(db.safe_range_iter_reversed(range)), reversed);
    let keys: Vec<_> = versions
        .iter()
        .flat_map(|version| {
            [
                (prefixed_id(4), *version),
                (prefixed_id(5), *version),
                (prefixed_id(66), *version),
            ]
        })
        .collect();
    assert_eq!(
        db.multi_contains_keys(keys.iter()).unwrap(),
        keys.iter()
            .map(|key| reference.contains_key(key))
            .collect::<Vec<_>>()
    );
}

/// With a prefix extractor, every kind of scan returns what a plain table
/// returns: rows in the memtable, in a file or in both.
#[tokio::test]
async fn a_prefix_extractor_keeps_every_scan_exact() {
    let tmp_dir = iota_common::tempdir();
    let db = open_prefixed_map(tmp_dir.path());
    let reference = populate_prefixed_map(&db);
    assert_every_scan_exact(&db, &reference);
}

/// A file written before the extractor is installed has no prefix filter.
/// Reopened with the extractor, scans over that file, over the rows written
/// since and over a file written with the extractor return what a plain
/// table returns.
#[tokio::test]
async fn a_prefix_extractor_installed_on_reopen_keeps_every_scan_exact() {
    let tmp_dir = iota_common::tempdir();
    let mut reference = BTreeMap::new();
    {
        let plain = default_db_options();
        let db = open_cf_opts(
            tmp_dir.path(),
            None,
            MetricConf::default(),
            &[("prefixed", plain.options.clone())],
        )
        .expect("Failed to open rocksdb");
        let map: DBMap<PrefixedKey, u64> =
            DBMap::reopen(&db, Some("prefixed"), &plain.rw_options, true)
                .expect("Failed to open storage");
        insert_file_rows(&map, &mut reference);
        map.flush().unwrap();
    }

    let db = open_prefixed_map(tmp_dir.path());
    insert_memtable_rows(&db, &mut reference);
    assert_every_scan_exact(&db, &reference);

    db.flush().unwrap();
    insert_row(&db, &mut reference, (prefixed_id(1), 30));
    insert_row(&db, &mut reference, (prefixed_id(2), 30));
    assert_every_scan_exact(&db, &reference);
}

/// A table whose extractor was installed on the RocksDB options directly, so
/// its read options hold no prefix length, still returns every row from every
/// kind of scan.
#[tokio::test]
async fn a_prefix_extractor_without_a_prefix_length_keeps_every_scan_exact() {
    let tmp_dir = iota_common::tempdir();
    let mut options = default_db_options();
    options
        .options
        .set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(PREFIX_LEN));
    assert_eq!(options.rw_options.prefix_len, None);
    let db = open_cf_opts(
        tmp_dir.path(),
        None,
        MetricConf::default(),
        &[("prefixed", options.options.clone())],
    )
    .expect("Failed to open rocksdb");
    let map: DBMap<PrefixedKey, u64> =
        DBMap::reopen(&db, Some("prefixed"), &options.rw_options, true)
            .expect("Failed to open storage");
    let reference = populate_prefixed_map(&map);
    assert_every_scan_exact(&map, &reference);
}

/// A forward prefix scan consults a file's prefix bloom filter: the file is
/// skipped when it holds no row of the id and read when it does. A reverse
/// prefix scan seeks to the next prefix, so it consults no file's filter.
#[tokio::test]
async fn prefix_scans_let_a_files_filter_reject_files_without_the_id() {
    use rocksdb::statistics::Ticker;

    let tmp_dir = iota_common::tempdir();
    let options = default_db_options().with_fixed_prefix_extractor(PREFIX_LEN);
    let mut db_options = options.options.clone();
    db_options.enable_statistics();
    let db = open_cf_opts(
        tmp_dir.path(),
        Some(db_options.clone()),
        MetricConf::default(),
        &[("prefixed", db_options.clone())],
    )
    .expect("Failed to open rocksdb");
    let map: DBMap<PrefixedKey, u64> =
        DBMap::reopen(&db, Some("prefixed"), &options.rw_options, true)
            .expect("Failed to open storage");
    let in_file = prefixed_id(1);
    let in_memtable = prefixed_id(2);
    map.insert(&(in_file, 1), &1).unwrap();
    map.flush().unwrap();
    map.insert(&(in_memtable, 1), &2).unwrap();
    let skipped = || {
        db_options.get_ticker_count(Ticker::NonLastLevelSeekFiltered)
            + db_options.get_ticker_count(Ticker::LastLevelSeekFiltered)
    };
    let read = || {
        db_options.get_ticker_count(Ticker::NonLastLevelSeekFilterMatch)
            + db_options.get_ticker_count(Ticker::LastLevelSeekFilterMatch)
    };

    let (skipped_before, read_before) = (skipped(), read());
    assert_eq!(
        rows(map.safe_iter_with_prefix_from(&in_memtable, Bound::Excluded(&0u64))),
        vec![((in_memtable, 1), 2)]
    );
    assert_eq!(skipped() - skipped_before, 1);
    assert_eq!(read(), read_before);

    let (skipped_before, read_before) = (skipped(), read());
    assert_eq!(
        rows(map.safe_iter_with_prefix_from(&in_file, Bound::Excluded(&0u64))),
        vec![((in_file, 1), 1)]
    );
    assert_eq!(skipped(), skipped_before);
    assert_eq!(read() - read_before, 1);

    let (skipped_before, read_before) = (skipped(), read());
    assert_eq!(
        rows(map.safe_iter_with_prefix_reversed(&in_memtable)),
        vec![((in_memtable, 1), 2)]
    );
    assert_eq!(skipped(), skipped_before);
    assert_eq!(read(), read_before);
}

/// A scan within one prefix consults the memtable's prefix bloom filter. A
/// reverse prefix scan seeks to the next prefix, so it must not, or the
/// filter could reject the seek key's prefix and hide the rows.
#[tokio::test]
async fn prefix_scans_use_the_bloom_filter_only_within_a_prefix() {
    use rocksdb::perf::{PerfContext, PerfMetric, PerfStatsLevel, set_perf_stats};

    let tmp_dir = iota_common::tempdir();
    let db = open_prefixed_map(tmp_dir.path());
    populate_prefixed_map(&db);
    // Rows of this id are in the file only, so the memtable's filter rejects
    // its prefix.
    let id = prefixed_id(2);
    let mut perf = PerfContext::default();

    set_perf_stats(PerfStatsLevel::EnableCount);
    perf.reset();
    let above = rows(db.safe_iter_with_prefix_from(&id, Bound::Excluded(&1u64)));
    let memtable_misses = perf.metric(PerfMetric::BloomMemtableMissCount);
    assert_eq!(above, vec![((id, 5), 5002), ((id, 9), 9002)]);
    assert!(memtable_misses >= 1, "{memtable_misses}");

    set_perf_stats(PerfStatsLevel::EnableCount);
    perf.reset();
    let highest = rows(db.safe_iter_with_prefix_reversed(&id))
        .first()
        .map(|(key, _)| *key);
    let memtable_misses = perf.metric(PerfMetric::BloomMemtableMissCount);
    set_perf_stats(PerfStatsLevel::Disable);
    assert_eq!(highest, Some((id, 9)));
    assert_eq!(memtable_misses, 0);
}

/// The seek mode decision for the bounds the prefix helpers produce.
#[test]
fn a_scan_seeks_within_a_prefix_only_when_its_bounds_stay_there() {
    use crate::{
        rocks::rocks_util::scan_stays_within_prefix,
        util::{prefix_iterator_bounds, prefix_iterator_bounds_with_range},
    };

    let id = prefixed_id(7);
    let within = |lower: &Option<Vec<u8>>, upper: &Option<Vec<u8>>, reverse| {
        scan_stays_within_prefix(PREFIX_LEN, lower.as_deref(), upper.as_deref(), reverse)
    };

    // A forward prefix scan ends at the next prefix. A reverse one seeks to it.
    let (lower, upper) = prefix_iterator_bounds(&id);
    assert!(within(&lower, &upper, false));
    assert!(!within(&lower, &upper, true));
    let (lower, upper) = prefix_iterator_bounds_with_range::<_, u64>(
        &id,
        (Bound::Excluded(&3u64), Bound::Unbounded),
    );
    assert!(within(&lower, &upper, false));
    assert!(!within(&lower, &upper, true));

    // Both bounds in the prefix: either direction.
    let (lower, upper) = prefix_iterator_bounds_with_range(&id, 2u64..9);
    assert!(within(&lower, &upper, false));
    assert!(within(&lower, &upper, true));

    // The all-0xFF prefix has no next prefix and no upper bound.
    let (lower, upper) = prefix_iterator_bounds(&[0xFF_u8; 32]);
    assert!(upper.is_none());
    assert!(!within(&lower, &upper, false));

    // Scans across prefixes, and unbounded ones.
    let other = prefixed_id(8);
    let lower = Some(be_fix_int_ser(&(id, 5u64)));
    let upper = Some(be_fix_int_ser(&(other, 6u64)));
    assert!(!within(&lower, &upper, false));
    assert!(!within(&lower, &upper, true));
    assert!(!within(&None, &upper, false));
    assert!(!within(&lower, &None, false));
}
