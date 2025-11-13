//! Integration tests for basic CRUD operations.

use bson::doc;
use segmentum_core::Database;
use tempfile::tempdir;

#[test]
fn test_create_and_read() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crud.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Create with custom ID
    let id = db
        .insert(doc! { "_id": "user-1", "name": "John", "score": 100 })
        .unwrap();
    assert_eq!(id, "user-1");

    // Read
    let doc = db.find("user-1").unwrap().unwrap();
    assert_eq!(doc.get_str("name").unwrap(), "John");
    assert_eq!(doc.get_i32("score").unwrap(), 100);
}

#[test]
fn test_update_document() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("update.sdb");
    let mut db = Database::open(&db_path).unwrap();

    let id = db
        .insert(doc! { "_id": "test", "name": "Alice", "age": 30 })
        .unwrap();

    let original = db.find(&id).unwrap().unwrap();
    assert_eq!(original.get_str("name").unwrap(), "Alice");
    assert_eq!(original.get_i32("age").unwrap(), 30);

    db.update(doc! { "_id": "test", "name": "Bob", "age": 25, "city": "NYC" })
        .unwrap();

    let updated = db.find(&id).unwrap().unwrap();
    assert_eq!(updated.get_str("name").unwrap(), "Bob");
    assert_eq!(updated.get_i32("age").unwrap(), 25);
    assert_eq!(updated.get_str("city").unwrap(), "NYC");
}

#[test]
fn test_delete_document() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("delete.sdb");
    let mut db = Database::open(&db_path).unwrap();

    let id = db.insert(doc! { "value": 42 }).unwrap();
    assert!(db.find(&id).unwrap().is_some());

    let deleted = db.delete(&id).unwrap();
    assert!(deleted);
    assert_eq!(db.find(&id).unwrap(), None);
}

#[test]
fn test_multiple_updates_same_document() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("multi_update.sdb");
    let mut db = Database::open(&db_path).unwrap();

    db.insert(doc! { "_id": "doc", "counter": 0 }).unwrap();

    for i in 1..=10 {
        db.update(doc! { "_id": "doc", "counter": i }).unwrap();
    }

    let final_doc = db.find("doc").unwrap().unwrap();
    assert_eq!(final_doc.get_i32("counter").unwrap(), 10);

    // Should have high fragmentation from old versions
    let info = db.info().unwrap();
    assert!(info.fragmentation_percent > 80.0);
}

#[test]
fn test_insert_without_id_generates_objectid() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("gen_id.sdb");
    let mut db = Database::open(&db_path).unwrap();

    let id = db.insert(doc! { "name": "test" }).unwrap();

    // Should be a valid ObjectId hex string (24 characters)
    assert_eq!(id.len(), 24);

    let doc = db.find(&id).unwrap().unwrap();
    assert_eq!(doc.get_str("name").unwrap(), "test");
}
