//! A multi-threaded variant of the model test. Several threads each own a key
//! prefix and run a seeded sequence of batches against it, mirrored in a
//! `BTreeMap`; every step compares the thread's own prefix scans and ranges
//! with its model. What the other threads do, and how their commits and the
//! compactions interleave, cannot change that answer, so any difference is a
//! bug. Meanwhile a watcher scans the whole database and checks, in every
//! snapshot, the invariant each thread keeps across its keys.

mod common;

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bson::doc;
use common::{Rng, bytes_of};
use segmentum_core::{Database, WriteBatch};
use tempfile::tempdir;

const KEY_POOL: u64 = 14;

/// A thread's model: item id to the stored bytes, and the `n` of each item.
#[derive(Default)]
struct Mirror {
    items: BTreeMap<String, (Vec<u8>, i64)>,
}

impl Mirror {
    fn sum(&self) -> i64 {
        self.items.values().map(|(_, n)| n).sum()
    }
}

fn item_doc(prefix: &str, key: u64, n: i64) -> bson::Document {
    doc! { "_id": format!("{prefix}item/{key}"), "n": n, "pad": "p".repeat((n % 40) as usize) }
}

fn sum_doc(prefix: &str, sum: i64) -> bson::Document {
    doc! { "_id": format!("{prefix}sum"), "sum": sum }
}

/// Compares everything the database says about `prefix` with the mirror.
fn check_prefix(db: &Database, prefix: &str, mirror: &Mirror, step: usize) {
    let sum_id = format!("{prefix}sum");
    let mut want: Vec<(String, Vec<u8>)> = mirror
        .items
        .iter()
        .map(|(id, (bytes, _))| (id.clone(), bytes.clone()))
        .collect();
    want.push((sum_id.clone(), bytes_of(&sum_doc(prefix, mirror.sum()))));
    want.sort();

    let got: Vec<(String, Vec<u8>)> = db
        .scan_prefix(prefix)
        .map(|item| {
            let (id, doc) = item.unwrap();
            (id, bytes_of(&doc))
        })
        .collect();
    assert_eq!(got, want, "scan {prefix}, step {step}");
    let ids: Vec<String> = want.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(db.ids_with_prefix(prefix), ids, "ids {prefix}, step {step}");
    assert_eq!(
        db.count_prefix(prefix),
        ids.len(),
        "count {prefix}, step {step}"
    );

    // A range over the items only: `t0/item/` up to but excluding `t0/item0`
    // (`0` is the byte after `/`).
    let low = format!("{prefix}item/");
    let high = format!("{prefix}item0");
    let items: Vec<String> = db
        .range(low.as_str()..high.as_str())
        .map(|item| item.unwrap().0)
        .collect();
    let want_items: Vec<String> = mirror.items.keys().cloned().collect();
    assert_eq!(items, want_items, "range {prefix}, step {step}");
}

fn worker(db: Arc<Database>, index: usize, seed: u64, steps: usize) -> Mirror {
    let prefix = format!("t{index}/");
    let mut rng = Rng::new(seed);
    let mut mirror = Mirror::default();
    db.insert(sum_doc(&prefix, 0)).unwrap();
    let mut counter = 0i64;

    for step in 0..steps {
        let mut batch = WriteBatch::new();
        let mut touched = Vec::new();
        let mut next = mirror.items.clone();
        for _ in 0..1 + rng.below(3) {
            let key = rng.below(KEY_POOL);
            if touched.contains(&key) {
                continue;
            }
            touched.push(key);
            let id = format!("{prefix}item/{key}");
            counter += 1;
            let doc = item_doc(&prefix, key, counter);
            match next.entry(id.clone()) {
                Entry::Occupied(slot) if rng.below(3) == 0 => {
                    batch.delete(id);
                    slot.remove();
                }
                Entry::Occupied(mut slot) => {
                    batch.update(doc.clone());
                    slot.insert((bytes_of(&doc), counter));
                }
                Entry::Vacant(slot) => {
                    batch.insert(doc.clone()).unwrap();
                    slot.insert((bytes_of(&doc), counter));
                }
            }
        }
        // The invariant: the sum document changes in the same batch.
        let sum: i64 = next.values().map(|(_, n)| n).sum();
        batch.update(sum_doc(&prefix, sum));
        db.commit(batch).unwrap();
        mirror.items = next;

        check_prefix(&db, &prefix, &mirror, step);
        if index == 0 && step % 40 == 39 {
            db.compact().unwrap();
            check_prefix(&db, &prefix, &mirror, step);
        }
        // Snapshots are written all the time: by the small threshold set in
        // `run`, by this explicit call, and by the compactions above, while
        // the other threads commit.
        if index == 1 && step % 25 == 24 {
            db.checkpoint().unwrap();
            check_prefix(&db, &prefix, &mirror, step);
        }
    }
    mirror
}

/// Every snapshot of the whole database: for each thread's prefix the sum
/// document must equal the total of the items in the same snapshot.
fn watch(db: &Database, threads: usize) {
    let mut by_prefix: Vec<(i64, Option<i64>)> = vec![(0, None); threads];
    let mut previous: Option<String> = None;
    for item in db.scan_prefix("") {
        let (id, doc) = item.unwrap();
        if let Some(prev) = &previous {
            assert!(prev < &id, "scan out of order: {prev} then {id}");
        }
        let (prefix, rest) = id.split_once('/').unwrap();
        let thread: usize = prefix[1..].parse().unwrap();
        if rest == "sum" {
            by_prefix[thread].1 = Some(doc.get_i64("sum").unwrap());
        } else {
            by_prefix[thread].0 += doc.get_i64("n").unwrap();
        }
        previous = Some(id);
    }
    for (thread, (items, sum)) in by_prefix.into_iter().enumerate() {
        // A thread may not have written its sum document yet.
        if let Some(sum) = sum {
            assert_eq!(
                items, sum,
                "thread {thread}: items and sum differ in one snapshot"
            );
        }
    }
}

fn run(seed: u64, threads: usize, steps: usize, sync: bool) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Arc::new(Database::open(&path).unwrap());
    db.set_sync_on_write(sync);
    db.set_checkpoint_every_bytes(Some(4096));

    let done = Arc::new(AtomicBool::new(false));
    let watchers: Vec<_> = (0..2)
        .map(|_| {
            let (db, done) = (Arc::clone(&db), Arc::clone(&done));
            thread::spawn(move || {
                // At least one round, however quickly the workers finish.
                let mut rounds = 0;
                loop {
                    watch(&db, threads);
                    rounds += 1;
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                }
                rounds
            })
        })
        .collect();
    let workers: Vec<_> = (0..threads)
        .map(|i| {
            let db = Arc::clone(&db);
            thread::spawn(move || worker(db, i, seed + i as u64 * 1_000_003, steps))
        })
        .collect();
    let mirrors: Vec<Mirror> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    done.store(true, Ordering::Relaxed);
    for watcher in watchers {
        assert!(watcher.join().unwrap() > 0);
    }

    // The final state, in this process and after a reopen.
    for (i, mirror) in mirrors.iter().enumerate() {
        check_prefix(&db, &format!("t{i}/"), mirror, steps);
    }
    watch(&db, threads);
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    // After a reopen, through the snapshot and without it.
    let db = Database::open(&path).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    for (i, mirror) in mirrors.iter().enumerate() {
        check_prefix(&db, &format!("t{i}/"), mirror, steps + 1);
    }
    watch(&db, threads);
    drop(db);
    let db = Database::open_with(&path, segmentum_core::Options::new().full_walk(true)).unwrap();
    for (i, mirror) in mirrors.iter().enumerate() {
        check_prefix(&db, &format!("t{i}/"), mirror, steps + 2);
    }
    watch(&db, threads);
}

#[test]
fn threads_with_their_own_prefixes_match_their_models() {
    run(1, 4, 400, false);
}

#[test]
fn threads_with_their_own_prefixes_match_their_models_with_another_seed() {
    run(0x9E37_79B9_7F4A_7C15, 3, 400, false);
}

#[test]
fn threads_match_their_models_with_fsync_on() {
    run(77, 3, 40, true);
}
