//! Integration tests for error handling.

use bson::doc;
use segmentum_core::{Database, DbError};
use tempfile::tempdir;

#[test]
fn test_duplicate_id_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("dup.sdb");
    let mut db = Database::open(&db_path).unwrap();

    db.insert(doc! { "_id": "same", "value": 1 }).unwrap();
    let result = db.insert(doc! { "_id": "same", "value": 2 });

    assert!(result.is_err());
    match result {
        Err(DbError::AlreadyExists(id)) => assert_eq!(id, "same"),
        _ => panic!("Expected AlreadyExists error"),
    }
}

#[test]
fn test_not_found_errors() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("notfound.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Find non-existent returns None (not an error)
    let result = db.find("nonexistent").unwrap();
    assert_eq!(result, None);

    // Update non-existent is an error
    let result = db.update(doc! { "_id": "nonexistent", "value": 42 });
    assert!(result.is_err());
    match result {
        Err(DbError::NotFound(id)) => assert_eq!(id, "nonexistent"),
        _ => panic!("Expected NotFound error"),
    }

    // Delete non-existent returns false (not an error)
    let result = db.delete("nonexistent").unwrap();
    assert!(!result);
}

#[test]
fn test_update_without_id() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("no_id.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Update requires _id field
    let result = db.update(doc! { "value": 42 });
    assert!(result.is_err());
    match result {
        Err(DbError::InvalidCommand) => {}
        _ => panic!("Expected InvalidCommand error"),
    }
}

#[test]
fn test_error_messages_are_descriptive() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("messages.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // AlreadyExists error message
    db.insert(doc! { "_id": "test-id", "value": 1 }).unwrap();
    let err = db
        .insert(doc! { "_id": "test-id", "value": 2 })
        .unwrap_err();
    let err_msg = format!("{}", err);
    assert!(err_msg.contains("test-id"));
    assert!(err_msg.contains("already exists"));

    // NotFound error message
    let err = db
        .update(doc! { "_id": "missing", "value": 42 })
        .unwrap_err();
    let err_msg = format!("{}", err);
    assert!(err_msg.contains("missing"));
    assert!(err_msg.contains("not found"));
}

#[test]
fn test_operations_after_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("after_error.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Insert valid document
    db.insert(doc! { "_id": "doc1", "value": 1 }).unwrap();

    // Try duplicate insert (error)
    let _ = db.insert(doc! { "_id": "doc1", "value": 2 });

    // Database should still work fine after error
    db.insert(doc! { "_id": "doc2", "value": 2 }).unwrap();
    assert_eq!(db.count(), 2);

    // Both documents should be accessible
    assert!(db.find("doc1").unwrap().is_some());
    assert!(db.find("doc2").unwrap().is_some());
}
