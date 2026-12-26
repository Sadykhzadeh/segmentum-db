//! A snapshot of a history that the log no longer has.

use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use segmentum::{Database, Options};
use tempfile::tempdir;

fn snapshot_of(db: &Path) -> PathBuf {
    db.with_extension("sdb.index")
}

/// A database is put back to an earlier copy of its file, with the snapshot of
/// the later state left beside it, and then goes another way that is as long
/// and ends with the same commit. The two histories have the same id, the same
/// length and the same last frame, and the snapshot of the first must not be
/// taken for one of the second.
fn restore_and_go_another_way(options: Options) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let work = |db: &Database, job: &str| {
        db.insert(doc! { "_id": job, "state": "done" }).unwrap();
        db.put(doc! { "_id": "worker", "state": "idle" }).unwrap();
    };
    let db = Database::open(&path).unwrap();
    work(&db, "job/0");
    drop(db);
    let earlier = fs::read(&path).unwrap();

    let db = Database::open(&path).unwrap();
    work(&db, "job/1");
    db.close().unwrap();
    let later = fs::read(&path).unwrap();
    let snapshot = fs::read(snapshot_of(&path)).unwrap();

    fs::write(&path, &earlier).unwrap();
    let db = Database::open_with(&path, options).unwrap();
    assert!(db.open_report().snapshot_offset.is_none());
    // As long as nothing is written it may be the snapshot of a file that is
    // only missing.
    assert_eq!(fs::read(snapshot_of(&path)).unwrap(), snapshot);
    work(&db, "job/2");
    drop(db);
    let other = fs::read(&path).unwrap();
    assert!(other.len() == later.len() && other != later);

    let db = Database::open(&path).unwrap();
    assert_eq!(db.ids(), ["job/0", "job/2", "worker"]);
    assert!(db.find("job/2").unwrap().is_some());
}

#[test]
fn the_snapshot_of_a_later_state_is_not_used_after_a_restore() {
    restore_and_go_another_way(Options::new());
}

#[test]
fn nor_after_one_that_was_opened_without_looking_at_the_snapshot() {
    restore_and_go_another_way(Options::new().full_walk(true));
}
