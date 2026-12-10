//! `WriteBatch::remove`: a delete that does not mind a missing id.

use bson::doc;
use segmentum::{Changed, Database, WriteBatch};
use tempfile::tempdir;

fn log_len(db: &Database) -> u64 {
    db.info().unwrap().file_size_bytes
}

#[test]
fn remove_of_an_existing_id_deletes_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("remove.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();

    let mut batch = WriteBatch::new();
    batch.remove("a");
    db.commit(batch).unwrap();

    assert!(db.find("a").unwrap().is_none());
    assert_eq!(db.ids(), ["b"]);
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!((report.puts, report.deletes), (2, 1));

    // The removal is in the log like any delete.
    db.close().unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.ids(), ["b"]);
}

#[test]
fn remove_of_a_missing_id_writes_nothing_and_is_not_an_error() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("missing.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let feed = db.subscribe();
    let before = log_len(&db);

    let mut batch = WriteBatch::new();
    batch.remove("nope").remove("neither");
    db.commit(batch).unwrap();

    assert_eq!(log_len(&db), before);
    assert_eq!(db.ids(), ["a"]);
    assert!(feed.try_recv().is_err(), "nothing changed, nothing is sent");
    assert_eq!(db.verify().unwrap().frames, 1);
}

#[test]
fn a_missing_id_does_not_hold_back_the_rest_of_the_batch() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("mixed.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let feed = db.subscribe();

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "n" }).unwrap();
    batch.remove("nope").remove("a");
    db.commit(batch).unwrap();

    assert_eq!(db.ids(), ["n"]);
    assert_eq!(
        feed.try_recv().unwrap(),
        [Changed::Put("n".into()), Changed::Deleted("a".into())]
    );
    let report = db.verify().unwrap();
    assert_eq!((report.frames, report.puts, report.deletes), (2, 2, 1));
}

#[test]
fn remove_sees_the_earlier_operations_of_its_batch() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("order.sdb")).unwrap();
    db.insert(doc! { "_id": "kept" }).unwrap();
    db.insert(doc! { "_id": "old", "v": 1 }).unwrap();

    let mut batch = WriteBatch::new();
    // Inserted and removed again in one batch.
    batch.insert(doc! { "_id": "t" }).unwrap();
    batch.remove("t");
    // Removed twice, and after a delete: the second one finds nothing.
    batch.remove("old").remove("old");
    batch.delete("kept").remove("kept");
    // An insert after a removal is an insert of a free id.
    batch.insert(doc! { "_id": "old", "v": 2 }).unwrap();
    db.commit(batch).unwrap();

    assert_eq!(db.ids(), ["old"]);
    assert_eq!(db.find("old").unwrap().unwrap().get_i32("v").unwrap(), 2);
}

#[test]
fn a_rejected_batch_with_a_removal_changes_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("rejected.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let before = log_len(&db);

    let mut batch = WriteBatch::new();
    batch.remove("a").delete("nope");
    let err = db.commit(batch).unwrap_err();
    assert!(err.to_string().contains("operation 1 (delete)"), "{err}");

    assert_eq!(log_len(&db), before);
    assert_eq!(db.ids(), ["a"]);
}
