//! Batch semantics: validation before writing, ordering, atomicity, limits.

mod common;

use std::fs;
use std::path::Path;

use bson::{Document, doc};
use common::{State, bytes_of, state_of};
use segmentum_core::{
    Database, DbError, MAX_BATCH_BYTES, MAX_BATCH_OPERATIONS, MAX_DOCUMENT_SIZE, WriteBatch,
};
use tempfile::tempdir;

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

/// Commits `batch`, which must fail with a `BatchOperation` error at `index`
/// for `operation`, and checks that nothing was written or changed.
fn assert_rejected(
    db: &mut Database,
    path: &Path,
    batch: WriteBatch,
    index: usize,
    operation: &str,
) -> DbError {
    let len_before = file_len(path);
    let state_before = state_of(db);
    let count_before = db.count();

    let err = db.commit(batch).expect_err("the batch must be rejected");
    let message = err.to_string();
    match &err {
        DbError::BatchOperation {
            index: i,
            operation: op,
            ..
        } => {
            assert_eq!(*i, index, "{message}");
            assert_eq!(*op, operation, "{message}");
        }
        other => panic!("expected BatchOperation, got {other}"),
    }
    assert!(message.contains(&format!("operation {index}")), "{message}");
    assert_eq!(file_len(path), len_before, "a rejected batch wrote bytes");
    assert_eq!(
        state_of(db),
        state_before,
        "a rejected batch changed the index"
    );
    assert_eq!(db.count(), count_before);
    err
}

fn inner(err: &DbError) -> &DbError {
    match err {
        DbError::BatchOperation { source, .. } => source,
        other => other,
    }
}

fn db_with_two_docs(dir: &Path) -> (Database, std::path::PathBuf) {
    let path = dir.join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
    (db, path)
}

#[test]
fn a_batch_is_one_frame_and_single_calls_are_one_frame_each() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();

    db.insert(doc! { "_id": "a" }).unwrap();
    db.update(doc! { "_id": "a", "v": 1 }).unwrap();
    assert!(db.delete("a").unwrap());
    let report = db.verify().unwrap();
    assert_eq!((report.frames, report.operations), (3, 3));

    let mut batch = WriteBatch::new();
    for i in 0..10 {
        batch.insert(doc! { "_id": format!("d{i}") }).unwrap();
    }
    batch.update(doc! { "_id": "d0", "v": 5 });
    batch.delete("d1");
    db.commit(batch).unwrap();

    let report = db.verify().unwrap();
    assert_eq!((report.frames, report.operations), (4, 15));
    assert_eq!((report.puts, report.deletes), (13, 2));
    assert!(report.is_clean());
    assert_eq!(db.count(), 9);
}

#[test]
fn committed_batch_survives_reopen() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "c", "v": 3 }).unwrap();
    batch.update(doc! { "_id": "a", "v": 10 });
    batch.delete("b");
    db.commit(batch).unwrap();
    let expected = state_of(&mut db);
    drop(db);

    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), expected);
    assert_eq!(db.list(), vec!["a".to_string(), "c".to_string()]);
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 10);
}

#[test]
fn operations_apply_in_order_inside_one_batch() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "x", "v": 1 }).unwrap();
    batch.update(doc! { "_id": "x", "v": 2 });
    batch.update(doc! { "_id": "x", "v": 3 });
    batch.insert(doc! { "_id": "y", "v": 1 }).unwrap();
    batch.delete("y");
    batch.insert(doc! { "_id": "y", "v": 9 }).unwrap();
    batch.insert(doc! { "_id": "z", "v": 1 }).unwrap();
    batch.delete("z");
    db.commit(batch).unwrap();

    let expected: State = [
        ("x".to_string(), bytes_of(&doc! { "_id": "x", "v": 3 })),
        ("y".to_string(), bytes_of(&doc! { "_id": "y", "v": 9 })),
    ]
    .into_iter()
    .collect();
    assert_eq!(state_of(&mut db), expected);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), expected);
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn insert_update_delete_of_one_id_in_one_batch_leaves_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "t", "v": 1 }).unwrap();
    batch.update(doc! { "_id": "t", "v": 2 });
    batch.delete("t");
    db.commit(batch).unwrap();
    assert_eq!(db.count(), 0);
    drop(db);
    assert_eq!(Database::open(&path).unwrap().count(), 0);
}

#[test]
fn empty_batch_writes_nothing() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());
    let len = file_len(&path);
    let frames = db.verify().unwrap().frames;

    let batch = WriteBatch::new();
    assert!(batch.is_empty());
    assert_eq!(batch.len(), 0);
    db.commit(batch).unwrap();

    assert_eq!(file_len(&path), len);
    assert_eq!(db.verify().unwrap().frames, frames);
}

#[test]
fn generated_ids_are_returned_and_stored() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();

    let mut batch = WriteBatch::new();
    let id1 = batch.insert(doc! { "name": "one" }).unwrap();
    let id2 = batch.insert(doc! { "name": "two" }).unwrap();
    let id3 = batch
        .insert(doc! { "_id": "fixed", "name": "three" })
        .unwrap();
    assert_eq!(batch.len(), 3);
    assert_eq!(id3, "fixed");
    assert_ne!(id1, id2);
    db.commit(batch).unwrap();

    assert_eq!(
        db.find(&id1).unwrap().unwrap().get_str("name").unwrap(),
        "one"
    );
    assert_eq!(
        db.find(&id2).unwrap().unwrap().get_str("name").unwrap(),
        "two"
    );
    assert_eq!(db.count(), 3);
}

#[test]
fn insert_of_an_existing_id_rejects_the_whole_batch() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "n1" }).unwrap();
    batch.update(doc! { "_id": "a", "v": 100 });
    batch.insert(doc! { "_id": "b", "v": 100 }).unwrap();
    batch.insert(doc! { "_id": "n2" }).unwrap();
    let err = assert_rejected(&mut db, &path, batch, 2, "insert");
    assert!(matches!(inner(&err), DbError::AlreadyExists(id) if id == "b"));
}

#[test]
fn update_of_a_missing_id_rejects_the_whole_batch() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.update(doc! { "_id": "missing", "v": 1 });
    let err = assert_rejected(&mut db, &path, batch, 1, "update");
    assert!(matches!(inner(&err), DbError::NotFound(id) if id == "missing"));
}

#[test]
fn delete_of_a_missing_id_rejects_the_whole_batch() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "n" }).unwrap();
    batch.update(doc! { "_id": "a", "v": 7 });
    batch.delete("nope");
    let err = assert_rejected(&mut db, &path, batch, 2, "delete");
    assert!(matches!(inner(&err), DbError::NotFound(id) if id == "nope"));
}

#[test]
fn ordering_errors_inside_a_batch_are_caught() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    // Two inserts of the same new id.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "n" }).unwrap();
    batch.insert(doc! { "_id": "n" }).unwrap();
    let err = assert_rejected(&mut db, &path, batch, 1, "insert");
    assert!(matches!(inner(&err), DbError::AlreadyExists(_)));

    // Update after delete of the same id.
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.update(doc! { "_id": "a", "v": 2 });
    let err = assert_rejected(&mut db, &path, batch, 1, "update");
    assert!(matches!(inner(&err), DbError::NotFound(_)));

    // Delete twice.
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.delete("a");
    let err = assert_rejected(&mut db, &path, batch, 1, "delete");
    assert!(matches!(inner(&err), DbError::NotFound(_)));

    // Insert of an id that an earlier operation of the batch already deleted
    // is fine, and so is an update of one that it inserted.
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.insert(doc! { "_id": "a", "v": 99 }).unwrap();
    batch.insert(doc! { "_id": "fresh" }).unwrap();
    batch.update(doc! { "_id": "fresh", "v": 1 });
    db.commit(batch).unwrap();
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 99);
}

#[test]
fn invalid_documents_and_ids_reject_the_whole_batch() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    // Document over the size limit.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "ok" }).unwrap();
    batch
        .insert(doc! { "_id": "huge", "data": "x".repeat(MAX_DOCUMENT_SIZE as usize + 1) })
        .unwrap();
    let err = assert_rejected(&mut db, &path, batch, 1, "insert");
    assert!(matches!(inner(&err), DbError::DocumentTooLarge { .. }));

    // The same through an update.
    let mut batch = WriteBatch::new();
    batch.update(doc! { "_id": "a", "data": "x".repeat(MAX_DOCUMENT_SIZE as usize + 1) });
    let err = assert_rejected(&mut db, &path, batch, 0, "update");
    assert!(matches!(inner(&err), DbError::DocumentTooLarge { .. }));

    // Key over the length limit.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "ok" }).unwrap();
    batch.insert(doc! { "_id": "k".repeat(257) }).unwrap();
    let err = assert_rejected(&mut db, &path, batch, 1, "insert");
    assert!(matches!(inner(&err), DbError::IdTooLong { .. }));

    // Empty key.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "" }).unwrap();
    let err = assert_rejected(&mut db, &path, batch, 0, "insert");
    assert!(matches!(inner(&err), DbError::EmptyId));

    // Update without an _id.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "ok" }).unwrap();
    batch.update(doc! { "v": 1 });
    let err = assert_rejected(&mut db, &path, batch, 1, "update");
    assert!(matches!(inner(&err), DbError::InvalidCommand));

    // A key of exactly the maximum length is fine.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "k".repeat(256) }).unwrap();
    db.commit(batch).unwrap();
}

#[test]
fn single_operation_errors_are_not_wrapped() {
    let dir = tempdir().unwrap();
    let (mut db, _path) = db_with_two_docs(dir.path());
    assert!(matches!(
        db.insert(doc! { "_id": "a" }),
        Err(DbError::AlreadyExists(_))
    ));
    assert!(matches!(
        db.update(doc! { "_id": "zz" }),
        Err(DbError::NotFound(_))
    ));
    assert!(!db.delete("zz").unwrap());
}

/// A document of exactly `size` bytes of BSON with the given id.
fn doc_of_size(id: &str, size: usize) -> Document {
    let base = bytes_of(&doc! { "_id": id, "p": "" }).len();
    assert!(size >= base);
    let doc = doc! { "_id": id, "p": "x".repeat(size - base) };
    assert_eq!(bytes_of(&doc).len(), size);
    doc
}

/// Four documents whose operations add up to exactly `payload` bytes
/// (a put costs 11 bytes plus key plus document).
fn four_documents_filling(payload: usize) -> Vec<Document> {
    let max = MAX_DOCUMENT_SIZE as usize;
    let per_op_overhead = 11 + 2;
    let last = payload - 3 * (per_op_overhead + max) - per_op_overhead;
    vec![
        doc_of_size("k0", max),
        doc_of_size("k1", max),
        doc_of_size("k2", max),
        doc_of_size("k3", last),
    ]
}

#[test]
fn batch_exactly_at_the_size_limit_is_committed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    let before = file_len(&path);

    let mut batch = WriteBatch::new();
    for doc in four_documents_filling(MAX_BATCH_BYTES) {
        batch.insert(doc).unwrap();
    }
    db.commit(batch).unwrap();
    // Header and trailer of the frame come on top of the payload.
    assert_eq!(file_len(&path) - before, (MAX_BATCH_BYTES + 12) as u64);
    assert_eq!(db.count(), 4);
    assert_eq!(
        db.find("k2").unwrap().unwrap().to_vec().unwrap().len(),
        MAX_DOCUMENT_SIZE as usize
    );
    drop(db);

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 4);
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!((report.frames, report.puts), (1, 4));
}

#[test]
fn batch_one_byte_over_the_size_limit_is_rejected() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    for doc in four_documents_filling(MAX_BATCH_BYTES + 1) {
        batch.insert(doc).unwrap();
    }
    let err = assert_rejected(&mut db, &path, batch, 3, "insert");
    match inner(&err) {
        DbError::BatchTooLarge { size, max } => {
            assert_eq!(*size, MAX_BATCH_BYTES + 1);
            assert_eq!(*max, MAX_BATCH_BYTES);
        }
        other => panic!("expected BatchTooLarge, got {other}"),
    }
}

#[test]
fn batch_at_and_over_the_operation_limit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);

    let build = |n: usize| {
        let mut batch = WriteBatch::new();
        for i in 0..n {
            batch.insert(doc! { "_id": format!("{i:07}") }).unwrap();
        }
        batch
    };

    let err = assert_rejected(
        &mut db,
        &path,
        build(MAX_BATCH_OPERATIONS + 1),
        MAX_BATCH_OPERATIONS,
        "insert",
    );
    assert!(matches!(
        inner(&err),
        DbError::BatchTooManyOperations { max } if *max == MAX_BATCH_OPERATIONS
    ));

    db.commit(build(MAX_BATCH_OPERATIONS)).unwrap();
    assert_eq!(db.count(), MAX_BATCH_OPERATIONS);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.count(), MAX_BATCH_OPERATIONS);
    assert_eq!(db.verify().unwrap().frames, 1);
}

#[test]
fn rejected_batch_leaves_the_database_writable() {
    let dir = tempdir().unwrap();
    let (mut db, path) = db_with_two_docs(dir.path());

    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.delete("zz");
    assert_rejected(&mut db, &path, batch, 1, "delete");

    db.insert(doc! { "_id": "after" }).unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.list(),
        vec!["a".to_string(), "after".to_string(), "b".to_string()]
    );
}
