//! The `_id` of a document is either a string or an ObjectId. Anything else is
//! an error that names the type; an id is never replaced by a generated one.

use std::fs;

use bson::{Bson, Document, doc, oid::ObjectId};
use segmentum_core::{Database, DbError, MAX_ID_LENGTH, WriteBatch};
use tempfile::tempdir;

/// One value of every BSON type that is not a valid `_id`, with the name the
/// error is expected to give.
fn unsupported_ids() -> Vec<(Bson, &'static str)> {
    vec![
        (Bson::Int32(7), "Int32"),
        (Bson::Int64(7), "Int64"),
        (Bson::Double(1.5), "Double"),
        (Bson::Boolean(true), "Boolean"),
        (Bson::Null, "Null"),
        (Bson::Array(vec![Bson::Int32(1)]), "Array"),
        (Bson::Document(doc! { "a": 1 }), "EmbeddedDocument"),
        (
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![1, 2, 3],
            }),
            "Binary",
        ),
        (
            Bson::DateTime(bson::DateTime::from_millis(1_000)),
            "DateTime",
        ),
    ]
}

fn assert_unsupported(err: &DbError, name: &str) {
    match err {
        DbError::UnsupportedIdType { found } => assert_eq!(found, name),
        other => panic!("expected UnsupportedIdType({name}), got {other}"),
    }
}

#[test]
fn insert_with_an_unsupported_id_type_is_an_error_that_names_the_type() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    let len = fs::metadata(&path).unwrap().len();

    for (id, name) in unsupported_ids() {
        let mut doc = doc! { "v": 1 };
        doc.insert("_id", id);
        let err = db.insert(doc).unwrap_err();
        assert_unsupported(&err, name);
        let message = err.to_string();
        assert!(message.contains(name), "{message}");
        assert!(
            message.contains("String") && message.contains("ObjectId"),
            "the message must say what is supported: {message}"
        );
    }
    // Nothing was written and nothing was stored under a generated id.
    assert_eq!(db.count(), 0);
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
}

#[test]
fn update_with_an_unsupported_id_type_names_the_type() {
    let dir = tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();

    let err = db.update(doc! { "_id": 5, "v": 2 }).unwrap_err();
    assert_unsupported(&err, "Int32");
    // A missing _id is a different mistake and keeps its own error.
    let err = db.update(doc! { "v": 2 }).unwrap_err();
    assert!(matches!(err, DbError::InvalidCommand), "{err}");
}

#[test]
fn batch_insert_with_an_unsupported_id_type_is_refused_and_queues_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();

    for (id, name) in unsupported_ids() {
        let mut batch = WriteBatch::new();
        batch.insert(doc! { "_id": "ok" }).unwrap();
        let mut doc = doc! { "v": 1 };
        doc.insert("_id", id);
        let err = batch.insert(doc).unwrap_err();
        assert_unsupported(&err, name);
        // The failed call left the batch as it was.
        assert_eq!(batch.len(), 1);
    }
    assert_eq!(db.count(), 0);
}

#[test]
fn batch_update_with_an_unsupported_id_type_names_the_operation_and_the_type() {
    let dir = tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "b" }).unwrap();
    batch.update(doc! { "_id": 5, "v": 2 });
    match db.commit(batch).unwrap_err() {
        DbError::BatchOperation {
            index,
            operation,
            source,
        } => {
            assert_eq!((index, operation), (1, "update"));
            assert_unsupported(&source, "Int32");
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(db.list(), vec!["a".to_string()]);
}

#[test]
fn string_and_objectid_ids_are_stored_as_they_are() {
    let dir = tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db.sdb")).unwrap();

    let oid = ObjectId::new();
    assert_eq!(
        db.insert(doc! { "_id": oid, "k": 1 }).unwrap(),
        oid.to_hex()
    );
    assert_eq!(db.insert(doc! { "_id": "text", "k": 2 }).unwrap(), "text");

    // The stored `_id` keeps its type: an ObjectId stays an ObjectId.
    let stored: Document = db.find(&oid.to_hex()).unwrap().unwrap();
    assert_eq!(stored.get("_id"), Some(&Bson::ObjectId(oid)));
    let stored = db.find("text").unwrap().unwrap();
    assert_eq!(stored.get("_id"), Some(&Bson::String("text".into())));

    // A document without an `_id` still gets a generated ObjectId.
    let id = db.insert(doc! { "k": 3 }).unwrap();
    assert_eq!(id.len(), 24);
    let stored = db.find(&id).unwrap().unwrap();
    assert!(matches!(stored.get("_id"), Some(Bson::ObjectId(_))));

    let mut batch = WriteBatch::new();
    assert_eq!(
        batch.insert(doc! { "_id": "in-batch" }).unwrap(),
        "in-batch"
    );
    assert_eq!(batch.insert(doc! { "k": 4 }).unwrap().len(), 24);
}

#[test]
fn id_limit_messages_count_bytes_and_say_so() {
    let dir = tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db.sdb")).unwrap();

    let err = db
        .insert(doc! { "_id": "x".repeat(MAX_ID_LENGTH + 1) })
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("bytes"), "{message}");
    assert!(!message.contains("chars"), "{message}");
    assert!(
        message.contains("257") && message.contains("256"),
        "{message}"
    );

    // Three-byte characters: 100 of them are 300 bytes, and the message cuts
    // the shown id at a character boundary instead of inside a character.
    let id = "\u{20ac}".repeat(100);
    let err = db.insert(doc! { "_id": &id }).unwrap_err();
    match &err {
        DbError::IdTooLong { length, max, .. } => assert_eq!((*length, *max), (300, 256)),
        other => panic!("unexpected error {other}"),
    }
    assert!(err.to_string().contains("300 bytes"));
}
