//! Integration tests for document and ID validation.

use bson::{Document, doc};
use segmentum::{Database, DbError, MAX_DOCUMENT_SIZE, MAX_ID_LENGTH, WriteBatch};
use tempfile::tempdir;

#[test]
fn test_empty_id_rejected() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("empty_id.sdb");
    let db = Database::open(&db_path).unwrap();

    // Insert with empty ID should fail
    let result = db.insert(doc! { "_id": "", "value": 42 });
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), DbError::EmptyId));

    // Update with empty ID should also fail
    db.insert(doc! { "_id": "valid", "value": 1 }).unwrap();
    let result = db.update(doc! { "_id": "", "value": 2 });
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), DbError::EmptyId));
}

#[test]
fn test_id_length_limits() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("id_length.sdb");
    let db = Database::open(&db_path).unwrap();

    // ID at exactly the limit should work
    let id_at_limit = "a".repeat(MAX_ID_LENGTH);
    let result = db.insert(doc! { "_id": &id_at_limit, "value": 1 });
    assert!(result.is_ok());

    // ID over the limit should fail
    let id_over_limit = "b".repeat(MAX_ID_LENGTH + 1);
    let result = db.insert(doc! { "_id": &id_over_limit, "value": 2 });
    assert!(result.is_err());
    match result.unwrap_err() {
        DbError::IdTooLong { length, max, .. } => {
            assert_eq!(length, MAX_ID_LENGTH + 1);
            assert_eq!(max, MAX_ID_LENGTH);
        }
        _ => panic!("Expected IdTooLong error"),
    }
}

#[test]
fn test_very_long_id_error_message_truncated() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("long_id_msg.sdb");
    let db = Database::open(&db_path).unwrap();

    // Create a very long ID (1000 chars)
    let very_long_id = "x".repeat(1000);
    let result = db.insert(doc! { "_id": &very_long_id, "value": 1 });

    assert!(result.is_err());
    let err_msg = format!("{}", result.unwrap_err());

    // Error message should contain truncated ID (not full 1000 chars)
    assert!(err_msg.contains("..."));
    assert!(err_msg.contains("1000"));
    assert!(err_msg.len() < 200); // Message should be reasonably short
}

#[test]
fn test_document_size_limits() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("doc_size.sdb");
    let db = Database::open(&db_path).unwrap();

    // Small document should work
    let small_doc = doc! { "_id": "small", "data": "x".repeat(1000) };
    assert!(db.insert(small_doc).is_ok());

    // Document at ~1MB should work
    let medium_doc = doc! { "_id": "medium", "data": "x".repeat(1024 * 1024) };
    assert!(db.insert(medium_doc).is_ok());

    // Document over 16MB should fail
    let huge_string = "x".repeat((MAX_DOCUMENT_SIZE as usize) + 1024);
    let huge_doc = doc! { "_id": "huge", "data": huge_string };
    let result = db.insert(huge_doc);

    assert!(result.is_err());
    match result.unwrap_err() {
        DbError::DocumentTooLarge { size, max } => {
            assert!(size > max as usize);
            assert_eq!(max, MAX_DOCUMENT_SIZE);
        }
        _ => panic!("Expected DocumentTooLarge error"),
    }
}

#[test]
fn test_update_validates_document_size() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("update_size.sdb");
    let db = Database::open(&db_path).unwrap();

    // Insert small document
    db.insert(doc! { "_id": "doc", "data": "small" }).unwrap();

    // Try to update with huge document
    let huge_string = "x".repeat((MAX_DOCUMENT_SIZE as usize) + 1024);
    let result = db.update(doc! { "_id": "doc", "data": huge_string });

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        DbError::DocumentTooLarge { .. }
    ));

    // Original document should still be accessible
    let doc = db.find("doc").unwrap().unwrap();
    assert_eq!(doc.get_str("data").unwrap(), "small");
}

#[test]
fn test_validation_error_messages_are_helpful() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("helpful_errors.sdb");
    let db = Database::open(&db_path).unwrap();

    // Empty ID error
    let err = db.insert(doc! { "_id": "", "value": 1 }).unwrap_err();
    let msg = format!("{}", err);
    assert!(msg.contains("cannot be empty") || msg.contains("Empty"));

    // Long ID error
    let long_id = "x".repeat(300);
    let err = db.insert(doc! { "_id": &long_id, "value": 1 }).unwrap_err();
    let msg = format!("{}", err);
    assert!(msg.contains("300"));
    assert!(msg.contains("256") || msg.contains(&MAX_ID_LENGTH.to_string()));
    assert!(msg.contains("too long") || msg.contains("Maximum"));

    // Large document error
    let huge = "x".repeat(20 * 1024 * 1024);
    let err = db.insert(doc! { "_id": "test", "data": huge }).unwrap_err();
    let msg = format!("{}", err);
    assert!(msg.contains("exceeds") || msg.contains("too large"));
}

#[test]
fn test_multiple_validation_errors_in_sequence() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("multi_errors.sdb");
    let db = Database::open(&db_path).unwrap();

    // First: empty ID
    let result1 = db.insert(doc! { "_id": "", "value": 1 });
    assert!(matches!(result1.unwrap_err(), DbError::EmptyId));

    // Second: long ID
    let long_id = "x".repeat(500);
    let result2 = db.insert(doc! { "_id": &long_id, "value": 2 });
    assert!(matches!(result2.unwrap_err(), DbError::IdTooLong { .. }));

    // Third: huge document
    let huge = "x".repeat(20 * 1024 * 1024);
    let result3 = db.insert(doc! { "_id": "test", "data": huge });
    assert!(matches!(
        result3.unwrap_err(),
        DbError::DocumentTooLarge { .. }
    ));

    // Database should still work after validation errors
    db.insert(doc! { "_id": "valid", "value": 42 }).unwrap();
    assert_eq!(db.count(), 1);
}

#[test]
fn test_valid_ids_at_boundary() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boundary.sdb");
    let db = Database::open(&db_path).unwrap();

    // Test IDs at and near the boundary
    for len in [1usize, 100, 255, 256] {
        let id = format!("id-{}-{}", len, "x".repeat(len.saturating_sub(10)));
        let truncated_id = if id.len() > MAX_ID_LENGTH {
            &id[..MAX_ID_LENGTH]
        } else {
            &id
        };

        let result = db.insert(doc! { "_id": truncated_id, "value": len as i32 });
        assert!(result.is_ok(), "ID of length {} should be valid", len);
    }
}

#[test]
fn test_valid_document_sizes_at_boundary() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("doc_boundary.sdb");
    let db = Database::open(&db_path).unwrap();

    // Test documents at various sizes
    let sizes = [
        1024,             // 1KB
        1024 * 1024,      // 1MB
        10 * 1024 * 1024, // 10MB
    ];

    for (i, size) in sizes.iter().enumerate() {
        let data = "x".repeat(*size);
        let result = db.insert(doc! { "_id": format!("doc{}", i), "data": data });
        assert!(result.is_ok(), "Document of size {} should be valid", size);
    }
}

#[test]
fn test_validation_persists_across_reopens() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("persist_val.sdb");

    // First session: insert valid document
    {
        let db = Database::open(&db_path).unwrap();
        db.insert(doc! { "_id": "valid", "value": 42 }).unwrap();
    }

    // Second session: validation should still work
    {
        let db = Database::open(&db_path).unwrap();

        // Empty ID should fail
        let result = db.insert(doc! { "_id": "", "value": 1 });
        assert!(matches!(result.unwrap_err(), DbError::EmptyId));

        // Valid document should succeed
        db.insert(doc! { "_id": "another", "value": 100 }).unwrap();
        assert_eq!(db.count(), 2);
    }
}

#[test]
fn a_document_that_cannot_be_encoded_is_invalid_and_writes_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("invalid.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "kept" }).unwrap();
    let len = std::fs::metadata(&path).unwrap().len();

    // A field name cannot contain a NUL byte.
    let mut bad = Document::new();
    bad.insert("_id", "bad");
    bad.insert("a\0b", 1);
    assert!(matches!(
        db.insert(bad.clone()),
        Err(DbError::InvalidDocument(_))
    ));
    assert!(matches!(
        db.put(bad.clone()),
        Err(DbError::InvalidDocument(_))
    ));
    assert!(matches!(
        db.update(doc! { "_id": "kept", "a\0b": 1 }),
        Err(DbError::InvalidDocument(_))
    ));

    // In a batch the error names the operation, and the good ones before it
    // are not written either.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "fine" }).unwrap();
    batch.insert(bad).unwrap();
    match db.commit(batch) {
        Err(DbError::BatchOperation {
            index: 1, source, ..
        }) => assert!(matches!(*source, DbError::InvalidDocument(_))),
        other => panic!("expected the batch to fail at operation 1, got {other:?}"),
    }

    assert_eq!(db.ids(), ["kept"]);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
}
