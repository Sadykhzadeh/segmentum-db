//! Snapshots under concurrent commits. One writer keeps an invariant across
//! several keys by changing them only in batches; many readers scan while it
//! runs, with and without compactions, and no snapshot may ever show the
//! invariant broken or a document that was not committed.
//!
//! The keys under `ws/`:
//!
//! - `ws/a` and `ws/b` hold two counters that always add up to 1000;
//! - `ws/set/<seq>` is a single document whose id names the current sequence.
//!
//! Every batch moves some of the counter from one to the other, bumps `seq` in
//! both, deletes the previous `ws/set/<seq - 1>` and inserts `ws/set/<seq>`:
//! an update, an update, a delete and an insert in one frame. A snapshot that
//! saw half of a batch would find two sets, none, or a, b and the set at
//! different sequences.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use bson::{Document, doc};
use segmentum_core::{Database, WriteBatch};
use tempfile::tempdir;

const TOTAL: i64 = 1000;

fn counter(id: &str, seq: i64, value: i64) -> Document {
    doc! { "_id": id, "seq": seq, "v": value, "check": seq * 7 + value }
}

fn set_doc(seq: i64) -> Document {
    doc! { "_id": format!("ws/set/{seq}"), "seq": seq }
}

fn setup(db: &Database) {
    let mut batch = WriteBatch::new();
    batch.insert(counter("ws/a", 0, TOTAL)).unwrap();
    batch.insert(counter("ws/b", 0, 0)).unwrap();
    batch.insert(set_doc(0)).unwrap();
    // Documents outside the prefix, to be sure scans stay inside it.
    batch.insert(doc! { "_id": "other/1" }).unwrap();
    batch.insert(doc! { "_id": "wt" }).unwrap();
    db.commit(batch).unwrap();
}

/// Moves a share of the counter, in one batch. `a` is the value of `ws/a`
/// before it.
fn advance(db: &Database, seq: i64, a: i64) -> i64 {
    let a = if seq % 3 == 0 {
        a + (TOTAL - a) / 2
    } else {
        a - a / 3
    };
    let mut batch = WriteBatch::new();
    batch.update(counter("ws/a", seq, a));
    batch.update(counter("ws/b", seq, TOTAL - a));
    batch.delete(format!("ws/set/{}", seq - 1));
    batch.insert(set_doc(seq)).unwrap();
    db.commit(batch).unwrap();
    a
}

fn check_counter(doc: &Document) -> (i64, i64) {
    let seq = doc.get_i64("seq").unwrap();
    let v = doc.get_i64("v").unwrap();
    assert_eq!(doc.get_i64("check").unwrap(), seq * 7 + v, "{doc}");
    (seq, v)
}

/// What every snapshot of `ws/` must look like, however it was taken.
fn check_snapshot(items: &[(String, Document)]) {
    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        items.len(),
        3,
        "a snapshot must hold a, b and one set: {ids:?}"
    );
    assert_eq!((ids[0], ids[1]), ("ws/a", "ws/b"), "{ids:?}");
    let (seq_a, a) = check_counter(&items[0].1);
    let (seq_b, b) = check_counter(&items[1].1);
    assert_eq!(seq_a, seq_b, "a and b come from different commits");
    assert_eq!(a + b, TOTAL, "the counters stopped adding up");
    let set_seq = items[2].1.get_i64("seq").unwrap();
    assert_eq!(ids[2], format!("ws/set/{set_seq}"));
    assert_eq!(set_seq, seq_a, "the set comes from a different commit");
}

struct Run {
    readers: usize,
    commits: i64,
    sync: bool,
    compactor: bool,
}

fn run(config: Run) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Arc::new(Database::open(&path).unwrap());
    db.set_sync_on_write(config.sync);
    setup(&db);

    let done = Arc::new(AtomicBool::new(false));
    let snapshots = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for r in 0..config.readers {
        let (db, done, snapshots) = (Arc::clone(&db), Arc::clone(&done), Arc::clone(&snapshots));
        threads.push(thread::spawn(move || {
            let mut round = r;
            while !done.load(Ordering::Relaxed) {
                round += 1;
                match round % 6 {
                    // Read everything at once.
                    0 => {
                        let items: Vec<_> = db.scan_prefix("ws/").map(|i| i.unwrap()).collect();
                        check_snapshot(&items);
                    }
                    // Read lazily, with commits and compactions happening
                    // between the items: the snapshot must not change.
                    1 | 2 => {
                        let mut items = Vec::new();
                        for item in db.scan_prefix("ws/") {
                            items.push(item.unwrap());
                            if round % 6 == 2 {
                                thread::sleep(Duration::from_micros(300));
                            } else {
                                thread::yield_now();
                            }
                        }
                        check_snapshot(&items);
                    }
                    // A range over the same keys.
                    3 => {
                        let items: Vec<_> = db
                            .range("ws/a"..="ws/set/99999999")
                            .map(|i| i.unwrap())
                            .collect();
                        check_snapshot(&items);
                    }
                    // Ids and counts read no document, and must agree.
                    4 => {
                        let ids = db.ids_with_prefix("ws/");
                        assert_eq!(ids.len(), 3, "{ids:?}");
                        assert_eq!((ids[0].as_str(), ids[1].as_str()), ("ws/a", "ws/b"));
                        assert!(ids[2].starts_with("ws/set/"), "{ids:?}");
                        assert_eq!(db.count_prefix("ws/set/"), 1);
                        let all = db.ids();
                        assert_eq!(all.len(), 5, "{all:?}");
                    }
                    // Everything, through the old API.
                    _ => {
                        let docs = db.get_all_documents().unwrap();
                        assert_eq!(docs.len(), 5);
                        let single = db.find("ws/a").unwrap().unwrap();
                        check_counter(&single);
                    }
                }
                snapshots.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    if config.compactor {
        let (db, done) = (Arc::clone(&db), Arc::clone(&done));
        threads.push(thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                db.compact().unwrap();
                thread::sleep(Duration::from_micros(500));
            }
        }));
    }

    // Commit at least `commits` batches, and go on until every reader has
    // taken a fair number of snapshots, so the two really overlap.
    let wanted = config.readers * 30;
    let mut a = TOTAL;
    let mut seq = 0;
    while seq < config.commits
        || (snapshots.load(Ordering::Relaxed) < wanted && seq < config.commits * 100)
    {
        seq += 1;
        a = advance(&db, seq, a);
    }
    assert!(
        snapshots.load(Ordering::Relaxed) >= wanted,
        "the readers did not get to run: {} snapshots in {seq} commits",
        snapshots.load(Ordering::Relaxed)
    );
    done.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    assert!(snapshots.load(Ordering::Relaxed) > 0);

    let items: Vec<_> = db.scan_prefix("ws/").map(|i| i.unwrap()).collect();
    check_snapshot(&items);
    assert_eq!(items[0].1.get_i64("seq").unwrap(), seq);
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    let db = Database::open(&path).unwrap();
    let items: Vec<_> = db.scan_prefix("ws/").map(|i| i.unwrap()).collect();
    check_snapshot(&items);
}

#[test]
fn no_snapshot_sees_half_of_a_batch() {
    run(Run {
        readers: 6,
        commits: 600,
        sync: false,
        compactor: false,
    });
}

#[test]
fn no_snapshot_sees_half_of_a_batch_while_compactions_run() {
    run(Run {
        readers: 6,
        commits: 400,
        sync: false,
        compactor: true,
    });
}

#[test]
fn no_snapshot_sees_half_of_a_batch_with_fsync_on() {
    run(Run {
        readers: 4,
        commits: 40,
        sync: true,
        compactor: false,
    });
}

#[test]
fn no_snapshot_sees_half_of_a_batch_with_fsync_on_and_compactions() {
    run(Run {
        readers: 4,
        commits: 30,
        sync: true,
        compactor: true,
    });
}

/// A reader that holds a scan across compactions finishes with the documents
/// of its snapshot, read from the file that compaction has replaced meanwhile.
#[test]
fn a_scan_held_across_compactions_finishes_correctly() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_sync_on_write(false);
    setup(&db);
    let mut a = TOTAL;
    for seq in 1..=20 {
        a = advance(&db, seq, a);
    }

    let mut scan = db.scan_prefix("ws/");
    let mut items = vec![scan.next().unwrap().unwrap()];
    for seq in 21..=60 {
        a = advance(&db, seq, a);
        if seq % 5 == 0 {
            db.compact().unwrap();
        }
        if seq == 40 {
            items.push(scan.next().unwrap().unwrap());
        }
    }
    items.extend(scan.map(|i| i.unwrap()));

    check_snapshot(&items);
    assert_eq!(
        items[0].1.get_i64("seq").unwrap(),
        20,
        "the snapshot's own commit"
    );
    // The database itself has moved on.
    let now: Vec<_> = db.scan_prefix("ws/").map(|i| i.unwrap()).collect();
    check_snapshot(&now);
    assert_eq!(now[0].1.get_i64("seq").unwrap(), 60);
}

/// Several scans taken at different moments each stay on their own commit.
#[test]
fn scans_taken_at_different_moments_each_keep_their_own_commit() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_sync_on_write(false);
    setup(&db);
    let mut a = TOTAL;
    let mut held = Vec::new();
    for seq in 1..=30 {
        a = advance(&db, seq, a);
        if seq % 6 == 0 {
            held.push((seq, db.scan_prefix("ws/")));
        }
        if seq % 10 == 0 {
            db.compact().unwrap();
        }
    }
    for (seq, scan) in held {
        let items: Vec<_> = scan.map(|i| i.unwrap()).collect();
        check_snapshot(&items);
        assert_eq!(items[0].1.get_i64("seq").unwrap(), seq);
    }
}
