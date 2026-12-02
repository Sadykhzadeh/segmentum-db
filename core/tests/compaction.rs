//! Integration tests for database compaction.

use bson::doc;
use segmentum_core::{Database, HEADER_SIZE};
use tempfile::tempdir;

#[test]
fn test_compaction_reclaims_space() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("compact.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Create fragmentation
    let id1 = db.insert(doc! { "data": "x".repeat(100) }).unwrap();
    let id2 = db.insert(doc! { "data": "y".repeat(100) }).unwrap();
    db.insert(doc! { "data": "z".repeat(100) }).unwrap();

    db.delete(&id1).unwrap();
    db.delete(&id2).unwrap();

    let before = db.info().unwrap();
    assert!(before.fragmentation_percent > 50.0);

    // Compact
    db.compact().unwrap();

    let after = db.info().unwrap();
    assert_eq!(after.fragmentation_percent, 0.0);
    assert!(after.file_size_bytes < before.file_size_bytes);
}

#[test]
fn test_compact_empty_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("compact_empty.sdb");
    let mut db = Database::open(&db_path).unwrap();

    db.compact().unwrap();
    assert_eq!(db.count(), 0);

    let info = db.info().unwrap();
    assert_eq!(info.document_count, 0);
    assert_eq!(info.file_size_bytes, HEADER_SIZE as u64);
}

#[test]
fn test_compact_all_deleted() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("compact_all_del.sdb");
    let mut db = Database::open(&db_path).unwrap();

    let id1 = db.insert(doc! { "value": 1 }).unwrap();
    let id2 = db.insert(doc! { "value": 2 }).unwrap();
    let id3 = db.insert(doc! { "value": 3 }).unwrap();

    db.delete(&id1).unwrap();
    db.delete(&id2).unwrap();
    db.delete(&id3).unwrap();

    let pre_info = db.info().unwrap();
    assert!(pre_info.file_size_bytes > 0);
    assert!(pre_info.fragmentation_percent > 90.0);

    db.compact().unwrap();

    let post_info = db.info().unwrap();
    assert_eq!(post_info.document_count, 0);
    assert_eq!(post_info.file_size_bytes, HEADER_SIZE as u64);
    assert_eq!(post_info.fragmentation_percent, 0.0);
}

#[test]
fn test_fragmentation_scenarios() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("fragmentation.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Scenario 1: Fresh inserts (no fragmentation)
    for i in 0..10 {
        db.insert(doc! { "value": i }).unwrap();
    }
    let info = db.info().unwrap();
    assert!(
        info.fragmentation_percent < 20.0,
        "Fresh inserts should have minimal fragmentation"
    );

    // Scenario 2: Updates create fragmentation
    let ids = db.list();
    for id in &ids {
        db.update(doc! { "_id": id, "value": 999 }).unwrap();
    }
    let info = db.info().unwrap();
    assert!(
        info.fragmentation_percent > 40.0,
        "Updates should create fragmentation"
    );

    // Scenario 3: Deletes increase fragmentation
    for id in ids.iter().take(5) {
        db.delete(id).unwrap();
    }
    let info = db.info().unwrap();
    assert!(
        info.fragmentation_percent > 60.0,
        "Deletes should increase fragmentation"
    );

    // Scenario 4: Compact removes all fragmentation
    db.compact().unwrap();
    let info = db.info().unwrap();
    assert_eq!(
        info.fragmentation_percent, 0.0,
        "Compact should eliminate fragmentation"
    );
    assert_eq!(info.document_count, 5);
}

#[test]
fn test_concurrent_updates_on_same_document() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Simulate concurrent updates (sequential in this test)
    db.insert(doc! { "_id": "counter", "value": 0 }).unwrap();

    for i in 1..=20 {
        db.update(doc! { "_id": "counter", "value": i }).unwrap();
    }

    let final_doc = db.find("counter").unwrap().unwrap();
    assert_eq!(final_doc.get_i32("value").unwrap(), 20);

    // Should have high fragmentation from 20 old versions
    let info = db.info().unwrap();
    assert!(info.fragmentation_percent > 90.0);

    // After compact, should be clean
    db.compact().unwrap();
    let info = db.info().unwrap();
    assert_eq!(info.fragmentation_percent, 0.0);
    assert_eq!(info.document_count, 1);
}
