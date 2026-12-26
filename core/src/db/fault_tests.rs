//! Fault injection: every file operation of an open, of a commit and of a
//! compaction is made to fail, one at a time and in neighbouring pairs, with and without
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
use std::sync::atomic::Ordering;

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
        stopped(db.update_with("k1", |_| {}).map(|_| ()), "update_with");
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

/// The zeros ahead of the log could not be written: the commit does not need
/// them and succeeds, and they do not stay in the file.
fn check_after_failed_preallocation(
    what: &str,
    result: Result<()>,
    after: &State,
    db: &Database,
    path: &Path,
) {
    result.unwrap_or_else(|e| panic!("{what}: the commit failed: {e}"));
    assert!(db.stopped().is_none(), "{what}");
    assert_eq!(&state_of(db), after, "{what}");
    db.trim_preallocation();
    let log_end = db.info().unwrap().file_size_bytes;
    assert_eq!(fs::metadata(path).unwrap().len(), log_end, "{what}");
}

/// Walks every point of `op` for both sync settings.
fn walk_commit(name: &str, op: impl Fn(&Database) -> Result<()>) {
    for sync in [true, false] {
        let base = base(sync);

        // The run without faults: how many points there are, and what the
        // state is afterwards.
        let (_dir, _path, db) = base.fresh(sync);
        let feed = db.subscribe();
        db.io.reset();
        op(&db).unwrap();
        assert!(
            feed.try_recv().is_ok(),
            "{name}: the commit was not reported"
        );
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
            let feed = db.subscribe();
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = op(&db);
            db.io.stop_failing();
            let log = db.io.log();
            if log[set[0]] == "preallocate" {
                check_after_failed_preallocation(&what, result, &after, &db, &path);
                drop(db);
                runs += 1;
                continue;
            }
            assert!(result.is_err(), "{what}: the failure was swallowed");
            // A failed commit is never reported to the change feed.
            assert!(
                feed.try_recv().is_err(),
                "{what}: a failed commit was reported"
            );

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
fn every_point_of_an_update_with() {
    walk_commit("update_with", |db| {
        assert!(db.update_with("k3", |doc| {
            doc.insert("v", 333);
        })?);
        Ok(())
    });
}

#[test]
fn every_point_of_a_delete() {
    walk_commit("delete", |db| db.delete("k1").map(|_| ()));
}

#[test]
fn every_point_of_a_put() {
    walk_commit("put of a new id", |db| {
        db.put(doc! { "_id": "fresh", "v": 1 }).map(|_| ())
    });
    walk_commit("put of an existing id", |db| {
        db.put(doc! { "_id": "k3", "v": 333 }).map(|_| ())
    });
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
    db.io.fail_at(&[2], false); // zeros ahead, write, then sync_data
    let err = db.insert(doc! { "_id": "x" }).unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    assert!(db.stopped().unwrap().contains("fsync failed"));
    assert_eq!(
        db.io.log(),
        ["preallocate", "write frame", "sync_data", "set_len"]
    );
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
    db.io.fail_at(&[1], true); // half a frame, then the error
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
    db.io.fail_at(&[1, 2], true); // half a frame, then the cut-back fails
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
    // The points after the directory sync belong to the snapshot that
    // compaction writes for the new file; failing one does not fail the
    // compaction (the snapshot is a cache), but a failed fsync of the log
    // there still stops the database.
    let core = ok_log.iter().position(|n| *n == "sync directory").unwrap() + 1;
    assert!(n > core, "{ok_log:?}");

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
        let failed = names_at(&log, &set);
        let in_snapshot = set[0] >= core;
        assert_eq!(result.is_err(), !in_snapshot, "{what}: {result:?}");

        // Whatever failed, the data is the same.
        assert_eq!(state_of(&db), base.state, "{what}");
        let after_swap = failed.contains(&"sync directory");
        if in_snapshot {
            // Compaction is done; only its snapshot may be missing, and a
            // failed fsync of the log stops writes.
            assert_ne!(db.database_id(), id_before, "{what}");
            assert_eq!(
                db.stopped().is_some(),
                failed.contains(&"sync_data"),
                "{what}"
            );
            assert!(db.verify().unwrap().is_clean(), "{what}");
        } else if after_swap {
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

/// Every point of writing a snapshot, with and without an older snapshot in
/// place: the files left behind at each point (what a crash there would leave)
/// open to exactly the database a full walk gives, and the snapshot file is
/// either the old one, the new one, or missing, never anything in between.
#[test]
fn every_point_of_a_checkpoint() {
    for with_old in [false, true] {
        let base = base(true);
        let setup = |db: &Database| {
            if with_old {
                db.checkpoint().unwrap();
            }
            db.insert(doc! { "_id": "after-old-snapshot", "v": 1 })
                .unwrap();
        };

        // The faultless run: the points and the bytes of the old and new files.
        let (dir, _path, db) = base.fresh(true);
        setup(&db);
        let index_path = dir.path().join("db.sdb.index");
        let old_bytes = fs::read(&index_path).ok();
        db.io.reset();
        db.checkpoint().unwrap();
        let n = db.io.seen();
        let ok_log = db.io.log();
        let new_bytes = fs::read(&index_path).unwrap();
        let state_after = state_of(&db);
        drop(db);
        assert_eq!(old_bytes.is_some(), with_old);
        assert_ne!(old_bytes.as_ref(), Some(&new_bytes));

        let mut runs = 0;
        for (set, partial) in fault_plans(n) {
            let what = format!("checkpoint (old: {with_old}) fail {set:?} partial {partial}");
            let (dir, path, db) = base.fresh(true);
            setup(&db);
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = db.checkpoint();
            db.io.stop_failing();
            let failed = names_at(&db.io.log(), &set);
            assert!(result.is_err(), "{what}: the failure was swallowed");
            assert_eq!(
                db.stopped().is_some(),
                failed.contains(&"sync_data"),
                "{what}"
            );

            assert!(
                !snapshot::temp_path_of(&path).exists(),
                "{what}: a temporary file stayed"
            );

            // The state of the files right now is what a crash would leave.
            let crash = tempdir().unwrap();
            fs::copy(&path, crash.path().join("db.sdb")).unwrap();
            let left = dir.path().join("db.sdb.index");
            if left.exists() {
                let bytes = fs::read(&left).unwrap();
                assert!(
                    Some(&bytes) == old_bytes.as_ref() || bytes == new_bytes,
                    "{what}: the snapshot file is neither the old nor the new one"
                );
                fs::write(crash.path().join("db.sdb.index"), bytes).unwrap();
            } else {
                assert!(!with_old, "{what}: the old snapshot disappeared");
            }
            let walked = {
                let dir2 = tempdir().unwrap();
                fs::copy(crash.path().join("db.sdb"), dir2.path().join("db.sdb")).unwrap();
                let db =
                    Database::open_with(dir2.path().join("db.sdb"), Options::new().full_walk(true))
                        .unwrap();
                state_of(&db)
            };
            let opened = Database::open(crash.path().join("db.sdb")).unwrap();
            assert_eq!(state_of(&opened), walked, "{what}");
            assert_eq!(walked, state_after, "{what}");
            drop(opened);

            // A database that did not stop writes a good snapshot next time.
            if db.stopped().is_none() {
                db.checkpoint().unwrap();
                assert_eq!(fs::read(&left).unwrap(), new_bytes, "{what}");
            }
            runs += 1;
        }
        println!("checkpoint (old: {with_old}): {n} points {ok_log:?}, {runs} fault runs");
    }
}

/// Every point of a backup fails in turn, with and without an older backup at
/// the destination. The database is never stopped or changed by it and goes on
/// writing; what is left at the destination at each point (what a crash there
/// would leave) is the old copy, or none, or the complete new one, never part
/// of one, and opens to the state that copy holds, with or without its
/// snapshot; and the next backup succeeds.
#[test]
fn every_point_of_a_backup() {
    for with_old in [false, true] {
        let base = base(true);
        let setup = |db: &Database, dest: &Path| {
            if with_old {
                db.backup(dest).unwrap();
            }
            db.insert(doc! { "_id": "after-old-backup", "v": 1 })
                .unwrap();
        };
        let opened_state = |dir: &Path| -> State {
            let crash = tempdir().unwrap();
            fs::copy(dir.join("copy.sdb"), crash.path().join("copy.sdb")).unwrap();
            if dir.join("copy.sdb.index").exists() {
                fs::copy(
                    dir.join("copy.sdb.index"),
                    crash.path().join("copy.sdb.index"),
                )
                .unwrap();
            }
            let walked = {
                let walk = tempdir().unwrap();
                fs::copy(dir.join("copy.sdb"), walk.path().join("copy.sdb")).unwrap();
                let db = Database::open_with(
                    walk.path().join("copy.sdb"),
                    Options::new().full_walk(true),
                )
                .unwrap();
                state_of(&db)
            };
            let db = Database::open(crash.path().join("copy.sdb")).unwrap();
            assert_eq!(state_of(&db), walked);
            walked
        };

        // The faultless run.
        let (dir, _path, db) = base.fresh(true);
        let dest = dir.path().join("copy.sdb");
        setup(&db, &dest);
        let old_state = with_old.then(|| opened_state(dir.path()));
        let old_bytes = fs::read(&dest).ok();
        db.io.reset();
        db.backup(&dest).unwrap();
        let n = db.io.seen();
        let ok_log = db.io.log();
        let new_bytes = fs::read(&dest).unwrap();
        let new_state = state_of(&db);
        assert_eq!(opened_state(dir.path()), new_state);
        assert_ne!(old_state.as_ref(), Some(&new_state));
        drop(db);

        let mut runs = 0;
        for (set, partial) in fault_plans(n) {
            let what = format!("backup (old: {with_old}) fail {set:?} partial {partial}");
            let (dir, path, db) = base.fresh(true);
            let dest = dir.path().join("copy.sdb");
            setup(&db, &dest);
            let source_bytes = fs::read(&path).unwrap();
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = db.backup(&dest);
            db.io.stop_failing();
            assert!(result.is_err(), "{what}: the failure was swallowed");
            assert!(
                db.stopped().is_none(),
                "{what}: a backup stopped the database"
            );
            assert_eq!(fs::read(&path).unwrap(), source_bytes, "{what}");
            assert_eq!(state_of(&db), new_state, "{what}");

            if dest.exists() {
                let bytes = fs::read(&dest).unwrap();
                if bytes == new_bytes {
                    assert_eq!(opened_state(dir.path()), new_state, "{what}");
                } else {
                    assert_eq!(Some(&bytes), old_bytes.as_ref(), "{what}: a partial copy");
                    assert_eq!(Some(opened_state(dir.path())), old_state, "{what}");
                }
            } else {
                assert!(!with_old, "{what}: the old backup disappeared");
            }

            db.insert(doc! { "_id": "still-writes" }).unwrap();
            db.backup(&dest).unwrap();
            assert_eq!(opened_state(dir.path()), state_of(&db), "{what}");
            runs += 1;
        }
        println!("backup (old: {with_old}): {n} points {ok_log:?}, {runs} fault runs");
    }
}

/// A backup of a database with an index that fails at any one point leaves at
/// most one state with the new data and no definitions beside it, the one in
/// which the rename of the definitions itself fails: the definitions are
/// written before the data replaces the old copy, not after.
#[test]
fn a_failed_backup_leaves_the_new_data_with_its_definitions() {
    let base = base(true);
    let prepare = || {
        let (dir, _path, db) = base.fresh(true);
        db.create_index("by_v", IndexSpec::field("v")).unwrap();
        let dest = dir.path().join("copy.sdb");
        (dir, db, dest)
    };
    let (dir, db, dest) = prepare();
    db.io.reset();
    db.backup(&dest).unwrap();
    let n = db.io.seen();
    let new_bytes = fs::read(&dest).unwrap();
    assert!(secondary::path_of(&dest).exists());
    drop((dir, db));

    let mut bare = Vec::new();
    for point in 0..n {
        let (_dir, db, dest) = prepare();
        db.io.reset();
        db.io.fail_at(&[point], false);
        let result = db.backup(&dest);
        db.io.stop_failing();
        assert!(result.is_err(), "point {point}: the failure was swallowed");
        if dest.exists()
            && fs::read(&dest).unwrap() == new_bytes
            && !secondary::path_of(&dest).exists()
        {
            bare.push(point);
        }
    }
    assert!(
        bare.len() <= 1,
        "new data without its definitions after a failure at points {bare:?} of {n}"
    );
}

/// A database that stopped accepting writes can still be backed up, and the
/// copy holds everything that was committed.
#[test]
fn a_stopped_database_can_be_backed_up() {
    let base = base(true);
    let (dir, _path, db) = base.fresh(true);
    db.io.reset();
    db.io.fail_at(&[2], false); // the fsync of the next commit
    assert!(db.insert(doc! { "_id": "lost" }).is_err());
    db.io.stop_failing();
    assert!(db.stopped().is_some());
    let dest = dir.path().join("copy.sdb");
    db.backup(&dest).unwrap();
    let copy = Database::open(&dest).unwrap();
    assert_eq!(state_of(&copy), base.state);
}

/// While a snapshot is being written (after the index has been copied), readers
/// and writers are not held up: no lock is held.
#[test]
fn writing_a_snapshot_holds_no_lock_readers_or_writers_need() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    for i in 0..50 {
        db.insert(doc! { "_id": format!("k{i}"), "v": i }).unwrap();
    }
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    *db.hooks.after_snapshot_copy.lock().unwrap() = Some(Arc::new(move || {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let checkpointer = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.checkpoint().unwrap())
    };
    entered_rx.recv_timeout(Duration::from_secs(60)).unwrap();
    *db.hooks.after_snapshot_copy.lock().unwrap() = None;

    // The checkpoint holds the checkpoint lock and nothing else.
    let (done_tx, done_rx) = mpsc::channel();
    {
        let db = Arc::clone(&db);
        std::thread::spawn(move || {
            assert!(db.find("k1").unwrap().is_some());
            assert_eq!(db.get_all_documents().unwrap().len(), 50);
            db.insert(doc! { "_id": "during", "v": 1 }).unwrap();
            assert!(db.delete("k2").unwrap());
            assert_eq!(db.count(), 50);
            db.sync().unwrap();
            assert!(db.verify().unwrap().is_clean());
            done_tx.send(()).unwrap();
        });
    }
    done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("readers or a writer waited for the snapshot being written");

    release_tx.send(()).unwrap();
    checkpointer.join().unwrap();
    // The snapshot is of the state at the copy: before the commits above.
    let report = db.verify().unwrap();
    match report.snapshot {
        SnapshotStatus::Agrees { entries, .. } => assert_eq!(entries, 50),
        other => panic!("{other:?}"),
    }
}

/// `delete_prefix` in frames of three over ten keys: every point of the four
/// commits fails in turn. Whatever happens, the keys that are gone are the
/// first ones in key order, a whole number of frames of them, and the others
/// are untouched.
#[test]
fn every_point_of_a_delete_prefix() {
    for sync in [true, false] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("base.sdb");
        let db = Database::open(&path).unwrap();
        for i in 0..10 {
            db.insert(doc! { "_id": format!("j/{i:02}"), "n": i })
                .unwrap();
        }
        db.insert(doc! { "_id": "keep", "n": 99 }).unwrap();
        drop(db);
        let bytes = fs::read(&path).unwrap();
        let open = |bytes: &[u8]| {
            let dir = tempdir().unwrap();
            let path = dir.path().join("db.sdb");
            fs::write(&path, bytes).unwrap();
            let db = Database::open(&path).unwrap();
            db.set_sync_on_write(sync);
            db.delete_chunk.store(3, Ordering::Relaxed);
            (dir, path, db)
        };

        let (_d, _p, db) = open(&bytes);
        let before = state_of(&db);
        db.io.reset();
        assert_eq!(db.delete_prefix("j/").unwrap(), 10);
        let n = db.io.seen();
        let ok_log = db.io.log();
        let frames_deleted = ok_log.iter().filter(|n| **n == "write frame").count();
        assert_eq!(frames_deleted, 4, "10 keys in frames of 3");
        drop(db);

        // The states that are allowed: the first k frames of the deletion done.
        let allowed: Vec<State> = (0..=4)
            .map(|k| {
                let mut state = before.clone();
                for i in 0..(3 * k).min(10) {
                    state.remove(&format!("j/{i:02}"));
                }
                state
            })
            .collect();

        let mut runs = 0;
        for (set, partial) in fault_plans(n) {
            let what = format!("delete_prefix (sync {sync}) fail {set:?} partial {partial}");
            let (dir, path, db) = open(&bytes);
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = db.delete_prefix("j/");
            db.io.stop_failing();
            let swallowed = db.io.log()[set[0]] == "preallocate";
            assert_eq!(result.is_ok(), swallowed, "{what}: {result:?}");
            let visible = state_of(&db);
            assert!(allowed.contains(&visible), "{what}: visible state");
            assert!(visible.contains_key("keep"), "{what}");

            // Finishing the job, if the database can still write.
            if db.stopped().is_none() {
                assert_eq!(
                    db.delete_prefix("j/").unwrap(),
                    visible.keys().filter(|k| k.starts_with("j/")).count(),
                    "{what}"
                );
                assert_eq!(db.ids(), ["keep"], "{what}");
            }
            drop(db);
            let reopened = Database::open(&path).unwrap();
            let state = state_of(&reopened);
            assert!(
                state.keys().eq(["keep"]) || allowed.contains(&state),
                "{what}: reopened state"
            );
            assert!(reopened.verify().unwrap().is_clean(), "{what}");
            drop(dir);
            runs += 1;
        }
        println!("delete_prefix (sync {sync}): {n} points, {runs} fault runs");
    }
}

/// An automatic compaction that fails does not fail the commit that triggered
/// it, and does not stop the database.
#[test]
fn a_failing_automatic_compaction_does_not_fail_the_commit() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_auto_compaction(Some(CompactionPolicy {
        min_dead_share: 0.5,
        min_dead_bytes: 2000,
    }));
    db.insert(doc! { "_id": "hot", "v": 0, "pad": "p".repeat(100) })
        .unwrap();
    // Find out where the compaction's rename is among the points of the
    // commit that triggers it: update until the id changes, noting the log.
    let id = db.database_id();
    let mut n = 0;
    while db.database_id() == id {
        n += 1;
        db.io.reset();
        db.update(doc! { "_id": "hot", "v": n, "pad": "p".repeat(100) })
            .unwrap();
        assert!(n < 1000, "the policy never compacted");
    }
    let log = db.io.log();
    let rename = log.iter().position(|name| *name == "rename").unwrap();

    // Do it again with that rename failing.
    let id = db.database_id();
    while db.database_id() == id {
        n += 1;
        db.io.reset();
        // The commit's own two points come first; the compaction follows.
        db.io.fail_at(&[rename], false);
        let result = db.update(doc! { "_id": "hot", "v": n, "pad": "p".repeat(100) });
        db.io.stop_failing();
        result.unwrap();
        if db.io.log().contains(&"rename") {
            // The failed rename: the id is unchanged, the commit succeeded,
            // and the database still writes.
            assert_eq!(db.database_id(), id);
            assert!(db.stopped().is_none());
            db.io.reset();
            db.update(doc! { "_id": "hot", "v": -1 }).unwrap();
            assert_eq!(db.find("hot").unwrap().unwrap().get_i32("v").unwrap(), -1);
            return;
        }
        assert!(n < 2000, "the policy never compacted the second time");
    }
    panic!("the compaction was not made to fail");
}

/// An automatic snapshot that fails is not tried again after every commit:
/// the next try waits until the log has grown by the threshold once more.
#[test]
fn a_failing_automatic_snapshot_is_not_retried_on_every_commit() {
    use std::sync::atomic::AtomicUsize;

    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open_with(&path, Options::new().checkpoint_every_bytes(Some(4096))).unwrap();
    // The snapshot cannot be renamed into place over a directory.
    let target = snapshot::path_of(&path);
    fs::create_dir(&target).unwrap();
    fs::write(target.join("blocker"), b"x").unwrap();

    let tries = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&tries);
    *db.hooks.after_snapshot_copy.lock().unwrap() = Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    // About 200 bytes a commit: 100 commits are some 20 KiB, five thresholds.
    for i in 0..100 {
        db.insert(doc! { "_id": format!("k{i:03}"), "pad": "x".repeat(150) })
            .unwrap();
    }
    let n = tries.load(Ordering::Relaxed);
    assert!(
        (1..=6).contains(&n),
        "{n} tries for about five thresholds of log"
    );

    // Once the directory is gone, the next threshold writes the snapshot.
    fs::remove_dir_all(&target).unwrap();
    for i in 0..30 {
        db.insert(doc! { "_id": format!("m{i:03}"), "pad": "x".repeat(150) })
            .unwrap();
    }
    assert!(target.is_file());
}

/// A checkpoint that copied the index before a compaction replaced the file,
/// and finishes after it, does not leave its length in the old file as the
/// snapshot mark of the new one. (If the compaction's own snapshot then
/// failed, a mark past the end of the new file would hold automatic snapshots
/// back until the log had grown past it.)
#[test]
fn a_checkpoint_overtaken_by_a_compaction_leaves_the_new_file_unmarked() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    for i in 0..200 {
        db.insert(doc! { "_id": format!("k{i:03}"), "pad": "x".repeat(200) })
            .unwrap();
    }
    for i in 0..150 {
        db.delete(&format!("k{i:03}")).unwrap();
    }
    let old_files = Arc::clone(&db.read_state().files);

    // The first snapshot to get past its copy is the checkpoint's, the second
    // the compaction's; each waits for its own release.
    let (entered_tx, entered_rx) = mpsc::channel::<usize>();
    let releases: Vec<_> = (0..2).map(|_| mpsc::channel::<()>()).collect();
    let (release_txs, release_rxs): (Vec<_>, Vec<_>) = releases.into_iter().unzip();
    let release_rxs = Mutex::new(release_rxs.into_iter().map(Some).collect::<Vec<_>>());
    let calls = AtomicUsize::new(0);
    *db.hooks.after_snapshot_copy.lock().unwrap() = Some(Arc::new(move || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        let rx = release_rxs.lock().unwrap()[n].take().unwrap();
        entered_tx.send(n).unwrap();
        rx.recv().unwrap();
    }));

    let checkpoint = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.checkpoint().unwrap())
    };
    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(60)).unwrap(), 0);
    let compaction = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.compact().unwrap())
    };
    // The compaction swaps the file, then waits for the checkpoint lock.
    let start = std::time::Instant::now();
    while Arc::ptr_eq(&db.read_state().files, &old_files) {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::yield_now();
    }

    release_txs[0].send(()).unwrap();
    checkpoint.join().unwrap();
    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(60)).unwrap(), 1);
    // Between the two snapshots: the checkpoint wrote about the old file and
    // must not have marked the new one.
    assert_eq!(db.snapshot_covered.load(Ordering::Relaxed), 0);

    release_txs[1].send(()).unwrap();
    compaction.join().unwrap();
    *db.hooks.after_snapshot_copy.lock().unwrap() = None;
    assert_eq!(
        db.snapshot_covered.load(Ordering::Relaxed),
        db.read_state().len
    );
}

/// Creating and dropping a secondary index replace the file of definitions:
/// whichever file operation fails, the index is not created or dropped in
/// memory, the file on disk is the old one or the new one, no temporary file
/// stays, and trying again works. The database keeps writing, unless it is the
/// last operation that fails, the directory sync: the new file is in place then,
/// and a write that the indexes in memory allow could break it.
#[test]
fn every_point_of_saving_index_definitions() {
    let base = base(true);
    let names =
        |db: &Database| -> Vec<String> { db.indexes().into_iter().map(|i| i.name).collect() };
    let on_disk = |dir: &Path| -> Vec<String> {
        let copy = tempdir().unwrap();
        fs::copy(dir.join("db.sdb"), copy.path().join("db.sdb")).unwrap();
        let sidecar = dir.join("db.sdb.secondary");
        if sidecar.exists() {
            fs::copy(&sidecar, copy.path().join("db.sdb.secondary")).unwrap();
        }
        names(&Database::open(copy.path().join("db.sdb")).unwrap())
    };
    for creating in [true, false] {
        let operate = |db: &Database| {
            if creating {
                db.create_index("new", IndexSpec::field("w").unique())
            } else {
                db.drop_index("old").map(|_| ())
            }
        };
        let (dir, _path, db) = base.fresh(true);
        db.create_index("old", IndexSpec::field("v").unique())
            .unwrap();
        let before = names(&db);
        db.io.reset();
        operate(&db).unwrap();
        let n = db.io.seen();
        let ok_log = db.io.log();
        let after = names(&db);
        assert_ne!(before, after);
        assert_eq!(on_disk(dir.path()), after);
        drop(db);

        let mut runs = 0;
        for (set, partial) in fault_plans(n) {
            let what = format!("creating: {creating} fail {set:?} partial {partial}");
            let (dir, _path, db) = base.fresh(true);
            db.create_index("old", IndexSpec::field("v").unique())
                .unwrap();
            db.io.reset();
            db.io.fail_at(&set, partial);
            let result = operate(&db);
            db.io.stop_failing();
            assert!(result.is_err(), "{what}: the failure was swallowed");
            assert_eq!(names(&db), before, "{what}: the index changed in memory");
            let disk = on_disk(dir.path());
            assert!(disk == before || disk == after, "{what}: {disk:?}");
            assert!(
                !dir.path().join("db.sdb.secondary.tmp").exists(),
                "{what}: a temporary file stayed"
            );
            let failed = names_at(&db.io.log(), &set);
            let stops = ["sync_data", "sync directory"];
            assert_eq!(
                db.stopped().is_some(),
                failed.iter().any(|name| stops.contains(name)),
                "{what}"
            );
            // Two documents that a new unique index would refuse.
            for id in ["still-writes-1", "still-writes-2"] {
                let result = db.insert(doc! { "_id": id, "v": id, "w": 1 });
                assert_eq!(result.is_ok(), db.stopped().is_none(), "{what}");
            }
            assert!(
                [&before, &after].contains(&&on_disk(dir.path())),
                "{what}: the database no longer opens as it was or as it was to be"
            );
            if db.stopped().is_some() {
                runs += 1;
                continue;
            }
            assert!(db.delete("still-writes-2").unwrap());
            operate(&db).unwrap();
            assert_eq!(names(&db), after, "{what}");
            assert_eq!(on_disk(dir.path()), after, "{what}");
            runs += 1;
        }
        println!(
            "index definitions (creating: {creating}): {n} points {ok_log:?}, {runs} fault runs"
        );
    }
}

/// An older backup at the destination had a unique index, the database has
/// dropped it since and holds documents that break it: whichever point of the
/// new backup fails, the destination opens (never the new data with the old
/// definitions).
#[test]
fn a_failed_backup_never_pairs_new_data_with_old_index_definitions() {
    let base = base(true);
    let setup = |db: &Database, dest: &Path| {
        db.create_index("u", IndexSpec::field("v").unique())
            .unwrap();
        db.backup(dest).unwrap();
        assert!(db.drop_index("u").unwrap());
        db.insert(doc! { "_id": "dup", "v": 0 }).unwrap();
    };
    let opens = |dir: &Path, what: &str| {
        let crash = tempdir().unwrap();
        for name in ["copy.sdb", "copy.sdb.index", "copy.sdb.secondary"] {
            if dir.join(name).exists() {
                fs::copy(dir.join(name), crash.path().join(name)).unwrap();
            }
        }
        if crash.path().join("copy.sdb").exists() {
            Database::open(crash.path().join("copy.sdb"))
                .unwrap_or_else(|e| panic!("{what}: the copy does not open: {e}"));
        }
    };
    let (dir, _path, db) = base.fresh(true);
    let dest = dir.path().join("copy.sdb");
    setup(&db, &dest);
    db.io.reset();
    db.backup(&dest).unwrap();
    let n = db.io.seen();
    opens(dir.path(), "faultless");
    drop(db);
    for (set, partial) in fault_plans(n) {
        let what = format!("fail {set:?} partial {partial}");
        let (dir, _path, db) = base.fresh(true);
        let dest = dir.path().join("copy.sdb");
        setup(&db, &dest);
        db.io.reset();
        db.io.fail_at(&set, partial);
        let _ = db.backup(&dest);
        db.io.stop_failing();
        opens(dir.path(), &what);
    }
}

/// With syncing off, the commit that made two documents differ may still be
/// lost to a power failure when the unique index over them is created: it is
/// flushed before the definition is saved, or the database would come back
/// without the commit and with an index that its documents break.
#[test]
fn a_unique_index_is_saved_after_the_commits_it_rests_on() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "x": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "x": 1 }).unwrap();
    db.set_sync_on_write(false);
    db.update(doc! { "_id": "b", "x": 2 }).unwrap();

    db.io.reset();
    db.create_index("u", IndexSpec::field("x").unique())
        .unwrap();
    let log = db.io.log();
    let at = |name| log.iter().position(|n| *n == name);
    assert!(
        at("sync_data").is_some_and(|sync| Some(sync) < at("write index definitions")),
        "{log:?}"
    );

    // When that flush fails, no index is made and nothing is saved.
    db.drop_index("u").unwrap();
    db.io.reset();
    db.io.fail_at(&[0], false);
    assert!(
        db.create_index("u", IndexSpec::field("x").unique())
            .is_err()
    );
    db.io.stop_failing();
    assert!(db.stopped().unwrap().contains("fsync failed"));
    assert!(db.indexes().is_empty());
    drop(db);
    assert!(Database::open(&path).unwrap().indexes().is_empty());
}

/// A disk that is nearly full takes a commit and not the zeros ahead of it. The
/// zeros that did fit are given back before the frame is written, which may
/// need their space, and the next commits do not write them again and again.
#[test]
fn zeros_that_do_not_fit_are_given_back_before_the_frame_is_written() {
    let base = base(true);
    let (_dir, path, db) = base.fresh(true);
    let len = fs::metadata(&path).unwrap().len();
    db.io.reset();
    db.io.fail_at(&[0], true); // half of the zeros, then the error
    db.insert(doc! { "_id": "first" }).unwrap();
    assert_eq!(
        db.io.log(),
        ["preallocate", "set_len", "write frame", "sync_data"]
    );
    let end = db.info().unwrap().file_size_bytes;
    assert!(end > len);
    assert_eq!(fs::metadata(&path).unwrap().len(), end);

    db.io.reset();
    db.insert(doc! { "_id": "second" }).unwrap();
    assert_eq!(db.io.log(), ["write frame", "sync_data"]);
    // Once the log has grown by a step the zeros are tried again.
    let step = preallocation_step(end);
    while db.info().unwrap().file_size_bytes < end + step {
        assert!(!db.io.log().contains(&"preallocate"));
        db.put(doc! { "_id": "grow", "pad": "x".repeat(5000) })
            .unwrap();
    }
    db.put(doc! { "_id": "grow", "pad": "x" }).unwrap();
    assert!(db.io.log().contains(&"preallocate"));

    // Nothing is left for the next open to recover.
    drop(db);
    assert!(Database::open(&path).unwrap().recovery().is_none());
}

/// Every point of opening a file with a torn tail: the bytes that do not verify
/// are in the file until a complete copy of them is in the sidecar, and the
/// next open finishes the job.
#[test]
fn every_point_of_cutting_a_torn_tail() {
    let base = base(true);
    let tail: Vec<u8> = (1..=200).collect();
    let torn = || {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, [&base.bytes[..], &tail].concat()).unwrap();
        fs::write(sidecar_path(&path), "of an older crash").unwrap();
        (dir, path)
    };
    let (_dir, path) = torn();
    let io = Io::default();
    drop(Database::open_through(io.clone(), &path, Options::new()).unwrap());
    let n = io.seen();
    let ok_log = io.log();
    assert!(n >= 7, "{ok_log:?}");

    let mut runs = 0;
    for (set, partial) in fault_plans(n) {
        let what = format!("cut a torn tail, fail {set:?} partial {partial}");
        let (_dir, path) = torn();
        let io = Io::default();
        io.fail_at(&set, partial);
        let result = Database::open_through(io.clone(), &path, Options::new());
        assert!(result.is_err(), "{what}: the failure was swallowed");

        let bytes = fs::read(&path).unwrap();
        let saved = fs::read(sidecar_path(&path)).ok();
        let whole = saved.as_ref() == Some(&tail);
        assert!(
            bytes == [&base.bytes[..], &tail].concat() || (bytes == base.bytes && whole),
            "{what}: the tail is neither in the file nor saved"
        );
        assert!(
            whole || saved.is_none_or(|old| old == b"of an older crash"),
            "{what}: a part of the tail stayed in the sidecar"
        );
        let db = Database::open(&path).unwrap_or_else(|e| panic!("{what}: reopen: {e}"));
        assert_eq!(state_of(&db), base.state, "{what}");
        assert_eq!(fs::read(sidecar_path(&path)).unwrap(), tail, "{what}");
        db.insert(doc! { "_id": "reopened" }).unwrap();
        runs += 1;
    }
    println!("torn tail: {n} points {ok_log:?}, {runs} fault runs");
}

/// Every point of creating a database: an error leaves a file that the next open
/// makes a database of.
#[test]
fn every_point_of_creating_a_database() {
    let create = |io: &Io, path: &Path| Database::open_through(io.clone(), path, Options::new());
    let dir = tempdir().unwrap();
    let io = Io::default();
    drop(create(&io, &dir.path().join("db.sdb")).unwrap());
    let n = io.seen();
    let ok_log = io.log();
    assert!(n >= 5, "{ok_log:?}");

    let mut runs = 0;
    for (set, partial) in fault_plans(n) {
        let what = format!("create, fail {set:?} partial {partial}");
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        let io = Io::default();
        io.fail_at(&set, partial);
        assert!(create(&io, &path).is_err(), "{what}: swallowed");
        let db = Database::open(&path).unwrap_or_else(|e| panic!("{what}: reopen: {e}"));
        assert_eq!(db.count(), 0, "{what}");
        db.insert(doc! { "_id": "a" }).unwrap();
        drop(db);
        assert_eq!(Database::open(&path).unwrap().count(), 1, "{what}");
        runs += 1;
    }
    println!("create: {n} points {ok_log:?}, {runs} fault runs");
}

/// A snapshot that open did not use has to go before the log can grow back to
/// the length it covers; a removal that fails must therefore be tried again.
#[test]
fn a_snapshot_that_could_not_be_removed_is_removed_by_a_later_commit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let snapshot = snapshot::path_of(&path);

    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    db.close().unwrap();
    let earlier = fs::read(&path).unwrap();

    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "b" }).unwrap();
    db.close().unwrap();
    let kept = fs::read(&snapshot).unwrap();

    // The file of the earlier state, with the snapshot of the later one.
    fs::write(&path, &earlier).unwrap();
    let io = Io::default();
    let db = Database::open_through(io.clone(), &path, Options::new()).unwrap();
    assert!(db.open_report().snapshot_offset.is_none());
    assert_eq!(fs::read(&snapshot).unwrap(), kept);

    // The removal is the first file operation of the first commit.
    db.io.reset();
    db.io.fail_at(&[0], false);
    db.insert(doc! { "_id": "c" }).unwrap();
    assert_eq!(db.io.log().first().copied(), Some("remove"));
    assert_eq!(
        fs::read(&snapshot).unwrap(),
        kept,
        "the removal was made to fail, so the file is still there"
    );

    db.io.stop_failing();
    db.insert(doc! { "_id": "d" }).unwrap();
    assert!(
        !snapshot.exists(),
        "a later commit has to remove the snapshot the first one could not"
    );
    drop(db);
    assert_eq!(Database::open(&path).unwrap().ids(), ["a", "c", "d"]);
}
