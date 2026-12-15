//! Compaction after a commit, by policy.

mod common;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bson::doc;
use common::{State, state_of};
use segmentum::{CompactionPolicy, Database, Options};
use tempfile::tempdir;

fn policy(share: f64, bytes: u64) -> Option<CompactionPolicy> {
    Some(CompactionPolicy::new(share, bytes))
}

fn hot(v: i64) -> bson::Document {
    doc! { "_id": "hot", "v": v, "pad": "p".repeat(100) }
}

#[test]
fn the_defaults_are_half_the_file_and_sixty_four_mebibytes() {
    let p = CompactionPolicy::default();
    assert_eq!(p.min_dead_share, 0.5);
    assert_eq!(p.min_dead_bytes, 64 * 1024 * 1024);
}

#[test]
fn a_hot_document_does_not_grow_the_file_without_bound() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open_with(&path, Options::new().auto_compaction(policy(0.5, 8192))).unwrap();
    db.set_sync_on_write(false);
    db.insert(hot(0)).unwrap();
    let mut ids = std::collections::BTreeSet::new();
    let mut biggest = 0;
    for v in 1..=5000 {
        db.update(hot(v)).unwrap();
        ids.insert(db.database_id());
        biggest = biggest.max(fs::metadata(&path).unwrap().len());
        assert_eq!(db.find("hot").unwrap().unwrap().get_i64("v").unwrap(), v);
    }
    // 5000 updates of about 160 bytes are 800 KB of log; the file never got
    // much past the floor plus what one commit adds on top of it.
    assert!(
        biggest < 8192 * 2 + 1000,
        "the file grew to {biggest} bytes"
    );
    assert!(ids.len() > 50, "only {} compactions", ids.len());
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 1);
    assert_eq!(db.find("hot").unwrap().unwrap().get_i64("v").unwrap(), 5000);
}

#[test]
fn nothing_happens_below_the_absolute_size_or_the_share_or_when_off() {
    let run = |policy: Option<CompactionPolicy>, live: usize, updates: i64| {
        let dir = tempdir().unwrap();
        let db = Database::open_with(
            dir.path().join("db.sdb"),
            Options::new().auto_compaction(policy),
        )
        .unwrap();
        db.set_sync_on_write(false);
        for i in 0..live {
            db.insert(doc! { "_id": format!("live-{i}"), "pad": "x".repeat(200) })
                .unwrap();
        }
        db.insert(hot(0)).unwrap();
        let id = db.database_id();
        for v in 1..=updates {
            db.update(hot(v)).unwrap();
        }
        db.database_id() != id
    };
    // Dead bytes above the share but below the absolute size.
    assert!(!run(policy(0.1, 10_000_000), 0, 200));
    // Dead bytes above the absolute size but below the share: a lot of live
    // data, a few dead updates.
    assert!(!run(policy(0.5, 1000), 300, 20));
    // The same dead bytes with less live data: now it compacts.
    assert!(run(policy(0.5, 1000), 0, 200));
    // Off.
    assert!(!run(None, 0, 2000));
}

#[test]
fn it_cannot_thrash() {
    // A policy that would compact at every commit if it could: any share, and
    // an absolute size of 4 KiB. Each compaction has to be followed by at
    // least 4 KiB of growth before the next, whatever the file looks like.
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open_with(&path, Options::new().auto_compaction(policy(0.0, 4096))).unwrap();
    db.set_sync_on_write(false);
    let mut last_id = db.database_id();
    let mut len_after_compaction = None;
    let mut compactions = 0;
    for i in 0..3000 {
        // All of it live: the dead bytes are only frame overhead.
        db.insert(doc! { "_id": format!("k{i:05}"), "pad": "x".repeat(60) })
            .unwrap();
        let len = fs::metadata(&path).unwrap().len();
        if db.database_id() != last_id {
            last_id = db.database_id();
            if let Some(previous) = len_after_compaction {
                // Growth since the previous compaction ended.
                assert!(
                    len >= previous + 4096 - 400,
                    "compacted again after only {} bytes",
                    len.saturating_sub(previous)
                );
            }
            len_after_compaction = Some(len);
            compactions += 1;
        }
    }
    // 3000 documents are about 300 KB: at most a compaction per 4 KiB.
    assert!(compactions < 3000 / 20, "{compactions} compactions");
    assert_eq!(db.count(), 3000);
}

#[test]
fn a_big_database_with_little_garbage_is_left_alone_by_the_defaults() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_sync_on_write(false);
    let id = db.database_id();
    for i in 0..2000 {
        db.insert(doc! { "_id": format!("k{i}"), "pad": "x".repeat(300) })
            .unwrap();
    }
    for i in 0..2000 {
        db.update(doc! { "_id": format!("k{i}"), "pad": "y".repeat(300) })
            .unwrap();
    }
    assert_eq!(db.database_id(), id, "the default floor is 64 MiB");
}

#[test]
fn readers_and_scans_go_on_while_commits_compact() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Arc::new(
        Database::open_with(&path, Options::new().auto_compaction(policy(0.3, 4096))).unwrap(),
    );
    db.set_sync_on_write(false);
    for i in 0..40 {
        db.insert(doc! { "_id": format!("stable/{i:02}"), "v": i })
            .unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|r| {
            let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut rounds = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let i = (rounds + r) % 40;
                    let id = format!("stable/{i:02}");
                    let doc = db.find(&id).unwrap().unwrap();
                    assert_eq!(doc.get_i32("v").unwrap(), i as i32);
                    // A scan that is alive across compactions still reads
                    // every document of its snapshot.
                    if rounds.is_multiple_of(50) {
                        let items: Vec<_> = db.scan_prefix("stable/").collect();
                        assert_eq!(items.len(), 40);
                        assert!(items.iter().all(|i| i.is_ok()));
                    }
                    rounds += 1;
                }
                rounds
            })
        })
        .collect();
    let id = db.database_id();
    let mut ids = std::collections::BTreeSet::new();
    for v in 0..3000 {
        if v == 0 {
            db.insert(hot(0)).unwrap();
        } else {
            db.update(hot(v)).unwrap();
        }
        ids.insert(db.database_id());
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        assert!(r.join().unwrap() > 0);
    }
    assert!(ids.len() > 3 && db.database_id() != id);
    let mut db = Arc::try_unwrap(db).ok().unwrap();
    let state: State = state_of(&mut db);
    assert_eq!(state.len(), 41);
}

#[test]
fn a_policy_of_zeros_still_cannot_thrash() {
    // No share and no floor: every commit would qualify. The growth since the
    // last compaction still has to be an eighth of what it left, so the bytes
    // compactions copy stay a bounded multiple of the bytes committed.
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open_with(&path, Options::new().auto_compaction(policy(0.0, 0))).unwrap();
    db.set_sync_on_write(false);
    let mut last_id = db.database_id();
    let (mut compactions, mut copied) = (0, 0);
    for i in 0..3000 {
        db.insert(doc! { "_id": format!("k{i:05}"), "pad": "x".repeat(60) })
            .unwrap();
        if db.database_id() != last_id {
            last_id = db.database_id();
            compactions += 1;
            copied += fs::metadata(&path).unwrap().len();
        }
    }
    let committed = fs::metadata(&path).unwrap().len();
    assert!(compactions > 10, "{compactions} compactions");
    assert!(compactions < 150, "{compactions} compactions");
    assert!(
        copied < 10 * committed,
        "{copied} bytes copied for {committed}"
    );
    assert_eq!(db.count(), 3000);
}

#[test]
fn reopening_does_not_reset_the_growth_rule() {
    // A program that opens the database, commits a little and exits, over and
    // over, with a policy that would compact at every commit: the growth since
    // what a compaction would leave still counts from the file as it is.
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for i in 0..500 {
            db.insert(doc! { "_id": format!("k{i:05}"), "pad": "x".repeat(60) })
                .unwrap();
        }
        db.compact().unwrap();
    }
    let mut ids = std::collections::BTreeSet::new();
    for i in 0..40 {
        let db =
            Database::open_with(&path, Options::new().auto_compaction(policy(0.0, 0))).unwrap();
        db.set_sync_on_write(false);
        db.put(doc! { "_id": "counter", "n": i }).unwrap();
        ids.insert(db.database_id());
    }
    // 40 commits of about 40 bytes are far below an eighth of 50 KB.
    assert_eq!(ids.len(), 1, "compacted {} times", ids.len() - 1);
}

#[test]
fn a_file_opened_full_of_dead_bytes_is_still_compacted_at_once() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let db = Database::open_with(&path, Options::new().auto_compaction(None)).unwrap();
        db.set_sync_on_write(false);
        for v in 0..2000 {
            db.put(hot(v)).unwrap();
        }
    }
    let db = Database::open_with(&path, Options::new().auto_compaction(policy(0.5, 4096))).unwrap();
    let id = db.database_id();
    db.put(hot(2000)).unwrap();
    assert_ne!(
        db.database_id(),
        id,
        "the first commit should have compacted"
    );
}
