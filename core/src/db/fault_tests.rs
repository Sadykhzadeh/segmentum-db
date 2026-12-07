//! Fault injection: every file operation of a commit and of a compaction is
//! made to fail, one at a time and in neighbouring pairs, with and without
//! half of a write left behind, and the database has to end up in a state a
//! user can rely on:
//!
//! - what readers see never includes a commit that returned an error;
//! - either the database is still fully usable and its file is back at the
//!   last good end, or it has stopped accepting writes, says so on every
//!   write, and still reads;
//! - after a reopen the state is one that the failed call could really have
//!   produced (the state before it, or the state after it when the frame had
//!   reached the file), never anything else, and the file verifies;
//! - the reopened database accepts writes again.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use tempfile::tempdir;

use super::*;

type State = BTreeMap<String, Vec<u8>>;

fn state_of(db: &Database) -> State {
    db.ids()
        .into_iter()
        .map(|id| {
            let doc = db.find(&id).unwrap().expect("listed id must be found");
            (id, doc.to_vec().unwrap())
        })
        .collect()
}

/// A file with some history in it, plus the state it holds.
struct Base {
    dir: tempfile::TempDir,
    bytes: Vec<u8>,
    state: State,
}

fn base(sync: bool) -> Base {
    let dir = tempdir().unwrap();
    let path = dir.path().join("base.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(sync);
    for i in 0..8 {
        db.insert(doc! { "_id": format!("k{i}"), "v": i, "pad": "x".repeat(30 + i as usize) })
            .unwrap();
    }
    db.update(doc! { "_id": "k2", "v": 200 }).unwrap();
    assert!(db.delete("k5").unwrap());
    let state = state_of(&db);
    drop(db);
    let bytes = fs::read(&path).unwrap();
    Base { dir, bytes, state }
}

impl Base {
    /// A new database on a copy of the base file, in its own directory.
    fn fresh(&self, sync: bool) -> (tempfile::TempDir, PathBuf, Database) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, &self.bytes).unwrap();
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(sync);
        (dir, path, db)
    }
}

/// The failure sets to try for an operation that has `n` points: every single
/// point, and every pair of neighbouring points (the second is where the
/// recovery from the first goes wrong), each with whole and with half writes.
fn fault_plans(n: usize) -> Vec<(Vec<usize>, bool)> {
    let mut plans = Vec::new();
    for partial in [false, true] {
        for k in 0..n {
            plans.push((vec![k], partial));
            plans.push((vec![k, k + 1], partial));
        }
    }
    plans
}

fn names_at(log: &[&'static str], set: &[usize]) -> Vec<&'static str> {
    set.iter().filter_map(|&k| log.get(k).copied()).collect()
}

/// After a failed write: the invariants that hold whatever failed.
fn check_after_failed_write(
    what: &str,
    base: &Base,
    after: &State,
    db: Database,
    path: &Path,
    expect_stopped: bool,
    len_before: u64,
) {
    // Readers never see the failed commit.
    assert_eq!(state_of(&db), base.state, "{what}: visible state changed");
    assert_eq!(db.count(), base.state.len(), "{what}");

    if expect_stopped {
        let cause = db
            .stopped()
            .unwrap_or_else(|| panic!("{what}: the database kept accepting writes"));
        assert!(!cause.is_empty());
        // Every kind of write now says why it will not happen.
        let stopped = |r: Result<()>, op: &str| match r {
            Err(DbError::WriteStopped { .. }) => {}
            other => panic!("{what}: {op} after a stop returned {other:?}"),
        };
        stopped(db.insert(doc! { "_id": "new" }).map(|_| ()), "insert");
        stopped(db.update(doc! { "_id": "k1", "v": 9 }), "update");
        stopped(db.delete("k1").map(|_| ()), "delete");
        stopped(
            db.delete("no-such-id").map(|_| ()),
            "delete of a missing id",
        );
        let mut batch = WriteBatch::new();
        batch.insert(doc! { "_id": "b1" }).unwrap();
        stopped(db.commit(batch), "commit");
        stopped(db.commit(WriteBatch::new()), "empty commit");
        stopped(db.compact(), "compact");
        stopped(db.sync(), "sync");
        // And it still reads, scans and verifies.
        assert_eq!(state_of(&db), base.state, "{what}");
        assert_eq!(db.get_all_documents().unwrap().len(), base.state.len());
        db.verify().unwrap();
        let message = DbError::WriteStopped {
            cause: cause.to_string(),
        }
        .to_string();
        assert!(message.contains("open it again"), "{message}");
    } else {
        assert!(db.stopped().is_none(), "{what}: stopped without need");
        // The file is back at its last good end, so it verifies and holds
        // exactly the old state, and the next commit goes where the last one
        // would have.
        assert_eq!(fs::metadata(path).unwrap().len(), len_before, "{what}");
        assert!(db.verify().unwrap().is_clean(), "{what}");
        db.insert(doc! { "_id": "after-error", "v": 1 })
            .unwrap_or_else(|e| panic!("{what}: a write after a recoverable error failed: {e}"));
        assert!(db.verify().unwrap().is_clean(), "{what}");
    }

    drop(db);

    // Whatever happened, the file opens, to a state the call could have left.
    let reopened = Database::open(path).unwrap_or_else(|e| panic!("{what}: reopen failed: {e}"));
    let mut got = state_of(&reopened);
    if !expect_stopped {
        let extra = got.remove("after-error");
        assert!(extra.is_some(), "{what}: the later write was lost");
        assert_eq!(got, base.state, "{what}: reopened state");
    } else {
        assert!(
            got == base.state || got == *after,
            "{what}: reopened state is neither the state before nor after the call: {:?}",
            got.keys().collect::<Vec<_>>()
        );
    }
    assert!(reopened.verify().unwrap().is_clean(), "{what}");
    reopened
        .insert(doc! { "_id": "reopened" })
        .unwrap_or_else(|e| panic!("{what}: reopened database cannot write: {e}"));
}

/// Walks every point of `op` for both sync settings.
fn walk_commit(name: &str, op: impl Fn(&Database) -> Result<()>) {
    for sync in [true, false] {
        let base = base(sync);

        // The run without faults: how many points there are, and what the
        // state is afterwards.
        let (_dir, _path, db) = base.fresh(sync);
        db.io.reset();
        op(&db).unwrap();
        let n = db.io.seen();
        let ok_log = db.io.log();
        let after = state_of(&db);
        assert_ne!(after, base.state, "{name}: the operation changes nothing");
        drop(db);
        assert!(n >= 1);

        let mut runs = 0;
        for (set, partial) in fault_plans(n) {
            let what = format!("{name} (sync {sync}) fail {set:?} partial {partial}");
            let (dir, path, db) = base.fresh(sync);
            let len_before = fs::metadata(&path).unwrap().len();
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = op(&db);
            db.io.stop_failing();
            let log = db.io.log();
            assert!(result.is_err(), "{what}: the failure was swallowed");

            // The database stops iff an fsync failed, or a cut-back did.
            let failed = names_at(&log, &set);
            let expect_stopped = failed.iter().any(|&n| n == "sync_data" || n == "set_len");
            check_after_failed_write(&what, &base, &after, db, &path, expect_stopped, len_before);
            drop(dir);
            runs += 1;
        }
        println!("{name} (sync {sync}): {n} points {ok_log:?}, {runs} fault runs");
    }
}

#[test]
fn every_point_of_a_single_insert() {
    walk_commit("insert", |db| {
        db.insert(doc! { "_id": "fresh", "v": 1, "pad": "y".repeat(50) })
            .map(|_| ())
    });
}

#[test]
fn every_point_of_an_update() {
    walk_commit("update", |db| db.update(doc! { "_id": "k3", "v": 333 }));
}

#[test]
fn every_point_of_a_delete() {
    walk_commit("delete", |db| db.delete("k1").map(|_| ()));
}

#[test]
fn every_point_of_a_batch() {
    walk_commit("batch", |db| {
        let mut batch = WriteBatch::new();
        batch.insert(doc! { "_id": "n1", "v": 1 }).unwrap();
        batch.insert(doc! { "_id": "n2", "v": 2 }).unwrap();
        batch.update(doc! { "_id": "k0", "v": 100 });
        batch.delete("k4");
        db.commit(batch)
    });
}

#[test]
fn a_failed_sync_stops_the_database_even_when_the_frame_is_cut_off() {
    // The one case where the cut-back works and the database stops anyway.
    let base = base(true);
    let (_dir, path, db) = base.fresh(true);
    db.io.reset();
    db.io.fail_at(&[1], false); // write, then sync_data
    let err = db.insert(doc! { "_id": "x" }).unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    assert!(db.stopped().unwrap().contains("fsync failed"));
    assert_eq!(db.io.log(), ["write frame", "sync_data", "set_len"]);
    // The frame was cut off, so a reopen sees the old state.
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(state_of(&db), base.state);
}

#[test]
fn a_failed_write_that_is_cut_back_does_not_stop_the_database() {
    let base = base(true);
    let (_dir, path, db) = base.fresh(true);
    let len = fs::metadata(&path).unwrap().len();
    db.io.reset();
    db.io.fail_at(&[0], true); // half a frame, then the error
    db.insert(doc! { "_id": "x", "pad": "z".repeat(200) })
        .unwrap_err();
    assert!(db.stopped().is_none());
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    db.io.stop_failing();
    db.insert(doc! { "_id": "x", "pad": "z".repeat(200) })
        .unwrap();
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn a_failed_cut_back_stops_the_database_and_reads_keep_working() {
    let base = base(true);
    let (_dir, path, db) = base.fresh(true);
    db.io.reset();
    db.io.fail_at(&[0, 1], true); // half a frame, then the cut-back fails
    db.insert(doc! { "_id": "x", "pad": "z".repeat(200) })
        .unwrap_err();
    let cause = db.stopped().expect("not stopped");
    assert!(cause.contains("could not be cut off"), "{cause}");
    // The garbage is still in the file, past the end the writer knows.
    assert!(fs::metadata(&path).unwrap().len() > db.read_state().len);
    assert_eq!(state_of(&db), base.state);
    // The stop is permanent.
    db.io.stop_failing();
    assert!(matches!(
        db.insert(doc! { "_id": "y" }),
        Err(DbError::WriteStopped { .. })
    ));
    // The garbage is a torn write to recovery: cut, reported, reopened.
    drop(db);
    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_some());
    assert_eq!(state_of(&db), base.state);
}

#[test]
fn every_point_of_an_explicit_sync() {
    let base = base(false);
    let (_dir, path, db) = base.fresh(false);
    db.insert(doc! { "_id": "unsynced", "v": 1 }).unwrap();
    let state = state_of(&db);
    db.io.reset();
    db.io.fail_at(&[0], false);
    assert!(db.sync().is_err());
    assert!(db.stopped().unwrap().contains("fsync failed"));
    assert!(matches!(db.sync(), Err(DbError::WriteStopped { .. })));
    assert_eq!(state_of(&db), state);
    drop(db);
    // Nothing was lost in the file: the process did not crash.
    assert_eq!(state_of(&Database::open(&path).unwrap()), state);
}

/// A base with garbage in it, so that compaction has something to do.
fn churned_base(sync: bool) -> Base {
    let mut base = base(sync);
    let path = base.dir.path().join("base.sdb");
    let db = Database::open(&path).unwrap();
    for round in 0..3 {
        for i in 0..8 {
            if db.find(&format!("k{i}")).unwrap().is_some() {
                db.update(doc! { "_id": format!("k{i}"), "v": 1000 * round + i })
                    .unwrap();
            }
        }
    }
    base.state = state_of(&db);
    drop(db);
    base.bytes = fs::read(&path).unwrap();
    base
}

#[test]
fn every_point_of_a_compaction() {
    let base = churned_base(true);
    let (_dir, _path, db) = base.fresh(true);
    db.io.reset();
    db.compact().unwrap();
    let n = db.io.seen();
    let ok_log = db.io.log();
    drop(db);
    assert!(n >= 8, "{ok_log:?}");

    let mut runs = 0;
    for (set, partial) in fault_plans(n) {
        let what = format!("compact fail {set:?} partial {partial}");
        let (dir, path, db) = base.fresh(true);
        let len_before = fs::metadata(&path).unwrap().len();
        let id_before = db.database_id();
        db.io.reset();
        db.io.fail_at(&set, partial);
        let result = db.compact();
        db.io.stop_failing();
        let log = db.io.log();
        assert!(result.is_err(), "{what}: the failure was swallowed");

        // Whatever failed, the data is the same.
        assert_eq!(state_of(&db), base.state, "{what}");
        let failed = names_at(&log, &set);
        let after_swap = failed.contains(&"sync directory");
        if after_swap {
            // The new file is already the database; writes stop.
            assert!(db.stopped().unwrap().contains("directory"), "{what}");
            assert_ne!(db.database_id(), id_before, "{what}");
            assert!(matches!(
                db.insert(doc! { "_id": "x" }),
                Err(DbError::WriteStopped { .. })
            ));
        } else {
            // The old file is untouched, nothing is left behind, and the
            // database goes on as before, compaction included.
            assert!(db.stopped().is_none(), "{what}");
            assert_eq!(fs::metadata(&path).unwrap().len(), len_before, "{what}");
            assert_eq!(db.database_id(), id_before, "{what}");
            assert!(!dir.path().join("db.sdb.compact").exists(), "{what}");
            db.insert(doc! { "_id": "after-error" }).unwrap();
            db.compact().unwrap();
            assert!(db.verify().unwrap().is_clean(), "{what}");
        }
        drop(db);

        let reopened = Database::open(&path).unwrap_or_else(|e| panic!("{what}: reopen: {e}"));
        let mut got = state_of(&reopened);
        got.remove("after-error");
        assert_eq!(got, base.state, "{what}: reopened state");
        assert!(reopened.verify().unwrap().is_clean(), "{what}");
        reopened.insert(doc! { "_id": "reopened" }).unwrap();
        runs += 1;
    }
    println!("compaction: {n} points {ok_log:?}, {runs} fault runs");
}
