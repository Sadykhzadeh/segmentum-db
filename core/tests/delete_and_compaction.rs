use std::collections::BTreeMap;
use std::fs;

use bson::{Document, doc};
use segmentum_core::Database;
use tempfile::tempdir;

type State = BTreeMap<String, Document>;

fn state_of(db: &mut Database) -> State {
    let mut state = State::new();
    for id in db.list() {
        let d = db.find(&id).unwrap().unwrap();
        state.insert(id, d);
    }
    state
}

#[test]
fn delete_survives_reopen_without_compaction() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "gone", "v": 1 }).unwrap();
        db.insert(doc! { "_id": "stays", "v": 2 }).unwrap();
        assert!(db.delete("gone").unwrap());
    }
    let mut db = Database::open(&path).unwrap();
    assert!(db.find("gone").unwrap().is_none());
    assert_eq!(db.list(), vec!["stays".to_string()]);
}

#[test]
fn delete_then_reinsert_survives_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "x", "v": 1 }).unwrap();
        db.delete("x").unwrap();
        db.insert(doc! { "_id": "x", "v": 2 }).unwrap();
    }
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.find("x").unwrap().unwrap().get_i32("v").unwrap(), 2);
}

#[test]
fn compaction_keeps_latest_version_and_drops_deleted_across_reopens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    for i in 0..50 {
        db.insert(doc! { "_id": format!("d{i}"), "v": 0 }).unwrap();
    }
    for round in 1..=3 {
        for i in 0..50 {
            db.update(doc! { "_id": format!("d{i}"), "v": round })
                .unwrap();
        }
    }
    for i in (0..50).step_by(3) {
        assert!(db.delete(&format!("d{i}")).unwrap());
    }
    let before = state_of(&mut db);

    db.compact().unwrap();
    assert_eq!(state_of(&mut db), before);

    // Writes after compaction must land after the compacted data.
    db.insert(doc! { "_id": "late", "v": 7 }).unwrap();
    db.update(doc! { "_id": "d1", "v": 100 }).unwrap();
    db.delete("d2").unwrap();
    let mut want = before.clone();
    want.insert("late".into(), doc! { "_id": "late", "v": 7 });
    want.insert("d1".into(), doc! { "_id": "d1", "v": 100 });
    want.remove("d2");
    assert_eq!(state_of(&mut db), want);

    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), want);

    // A second compaction on the reopened database is stable too.
    db.compact().unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), want);
    let info = db.info().unwrap();
    assert_eq!(info.fragmentation_percent, 0.0);
}

#[test]
fn stale_compact_file_from_a_crashed_compaction_is_harmless() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
        db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
        db.delete("b").unwrap();
    }
    // Leftover from a compaction that died before the rename.
    fs::write(dir.path().join("db.sdb.compact"), b"\x05\x00\x00\x00junk").unwrap();

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.list(), vec!["a".to_string()]);
    db.compact().unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.list(), vec!["a".to_string()]);
    assert!(!dir.path().join("db.sdb.compact").exists());
}
