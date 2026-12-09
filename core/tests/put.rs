//! `put`: insert or replace without a read first, alone and in batches.

mod common;

use std::fs;

use bson::{doc, oid::ObjectId};
use common::{bytes_of, state_of};
use segmentum::{Database, DbError, MAX_DOCUMENT_SIZE, MAX_ID_LENGTH, WriteBatch};
use tempfile::tempdir;

#[test]
fn put_inserts_a_new_id_and_replaces_an_existing_one() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();

    assert_eq!(db.put(doc! { "_id": "k", "v": 1 }).unwrap(), "k");
    assert_eq!(db.find("k").unwrap().unwrap().get_i32("v").unwrap(), 1);
    assert_eq!(db.put(doc! { "_id": "k", "v": 2 }).unwrap(), "k");
    assert_eq!(db.find("k").unwrap().unwrap().get_i32("v").unwrap(), 2);
    assert_eq!(db.count(), 1);

    // Each put is one frame, and it survives a reopen.
    let report = db.verify().unwrap();
    assert_eq!((report.frames, report.operations), (2, 2));
    let before = state_of(&mut db);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), before);
}

#[test]
fn put_without_an_id_generates_an_objectid() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let id = db.put(doc! { "n": 1 }).unwrap();
    let stored = db.find(&id).unwrap().unwrap();
    assert_eq!(stored.get_object_id("_id").unwrap().to_hex(), id);

    let oid = ObjectId::new();
    assert_eq!(db.put(doc! { "_id": oid, "n": 2 }).unwrap(), oid.to_hex());
    assert_eq!(db.count(), 2);
}

#[test]
fn put_refuses_what_insert_refuses_and_writes_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.put(doc! { "_id": "a" }).unwrap();
    let len = fs::metadata(&path).unwrap().len();

    assert!(matches!(
        db.put(doc! { "_id": 7 }),
        Err(DbError::UnsupportedIdType { .. })
    ));
    assert!(matches!(db.put(doc! { "_id": "" }), Err(DbError::EmptyId)));
    assert!(matches!(
        db.put(doc! { "_id": "x".repeat(MAX_ID_LENGTH + 1) }),
        Err(DbError::IdTooLong { .. })
    ));
    let big = "x".repeat(MAX_DOCUMENT_SIZE as usize);
    assert!(matches!(
        db.put(doc! { "_id": "a", "big": big }),
        Err(DbError::DocumentTooLarge { .. })
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    assert_eq!(db.count(), 1);

    // In a batch, an unsupported id is refused on the spot and the batch is
    // left as it was.
    let mut batch = WriteBatch::new();
    assert!(batch.put(doc! { "_id": 1.5 }).is_err());
    assert!(batch.is_empty());
}

#[test]
fn puts_in_a_batch_mix_with_the_other_operations_in_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "old", "v": 0 }).unwrap();

    let mut batch = WriteBatch::new();
    batch.put(doc! { "_id": "old", "v": 1 }).unwrap(); // replaces
    batch.put(doc! { "_id": "new", "v": 1 }).unwrap(); // inserts
    batch.update(doc! { "_id": "new", "v": 2 }); // sees the put before it
    batch.put(doc! { "_id": "new", "v": 3 }).unwrap();
    batch.delete("old");
    batch.put(doc! { "_id": "old", "v": 4 }).unwrap(); // after the delete
    batch.insert(doc! { "_id": "third" }).unwrap();
    db.commit(batch).unwrap();

    let state = state_of(&mut db);
    assert_eq!(state.len(), 3);
    assert_eq!(state["new"], bytes_of(&doc! { "_id": "new", "v": 3 }));
    assert_eq!(state["old"], bytes_of(&doc! { "_id": "old", "v": 4 }));
    assert_eq!(db.verify().unwrap().frames, 2);

    // An insert after a put of the same id fails, naming its operation, and
    // nothing of the batch is written.
    let len = fs::metadata(&path).unwrap().len();
    let mut batch = WriteBatch::new();
    batch.put(doc! { "_id": "fresh" }).unwrap();
    batch.insert(doc! { "_id": "fresh" }).unwrap();
    match db.commit(batch) {
        Err(DbError::BatchOperation {
            index: 1,
            operation: "insert",
            ..
        }) => {}
        other => panic!("expected the insert to fail, got {other:?}"),
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    assert!(db.find("fresh").unwrap().is_none());

    // A failing put is named as one.
    let mut batch = WriteBatch::new();
    batch.put(doc! { "_id": "ok" }).unwrap();
    batch.put(doc! { "_id": "" }).unwrap();
    match db.commit(batch) {
        Err(DbError::BatchOperation {
            index: 1,
            operation: "put",
            ..
        }) => {}
        other => panic!("expected the put to fail, got {other:?}"),
    }
}

#[test]
fn replacing_by_put_leaves_dead_bytes_that_compaction_reclaims() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    for v in 0..200 {
        db.put(doc! { "_id": "hot", "v": v, "pad": "p".repeat(100) })
            .unwrap();
    }
    let info = db.info().unwrap();
    assert_eq!(info.document_count, 1);
    assert!(info.fragmentation_percent > 90.0, "{info:?}");
    let before = state_of(&mut db);
    db.compact().unwrap();
    assert_eq!(state_of(&mut db), before);
    assert!(db.info().unwrap().file_size_bytes < info.file_size_bytes / 10);
}
