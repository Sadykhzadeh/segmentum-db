//! Integration tests for database info and statistics.

use bson::doc;
use segmentum::{Database, FORMAT_VERSION, HEADER_SIZE};
use tempfile::tempdir;

#[test]
fn test_info_on_empty_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("empty_info.sdb");
    let db = Database::open(&db_path).unwrap();

    let info = db.info().unwrap();
    assert_eq!(info.document_count, 0);
    assert_eq!(info.format_version, FORMAT_VERSION);
    assert_eq!(info.file_size_bytes, HEADER_SIZE as u64);
    assert_eq!(info.estimated_compacted_size, HEADER_SIZE as u64);
    assert_eq!(info.fragmentation_percent, 0.0);
}

#[test]
fn test_info_after_inserts() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("info_inserts.sdb");
    let db = Database::open(&db_path).unwrap();

    db.insert(doc! { "value": 1 }).unwrap();
    db.insert(doc! { "value": 2 }).unwrap();

    let info = db.info().unwrap();
    assert_eq!(info.document_count, 2);
    assert!(info.file_size_bytes > HEADER_SIZE as u64);
    // Single inserts leave only the frame bytes that compaction would merge.
    assert!(info.fragmentation_percent < 20.0);
}

#[test]
fn test_info_shows_fragmentation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("info_frag.sdb");
    let db = Database::open(&db_path).unwrap();

    // Insert and update to create fragmentation
    db.insert(doc! { "_id": "doc1", "value": 1 }).unwrap();
    db.insert(doc! { "_id": "doc2", "value": 2 }).unwrap();

    db.update(doc! { "_id": "doc1", "value": 100 }).unwrap();
    db.update(doc! { "_id": "doc2", "value": 200 }).unwrap();

    let info = db.info().unwrap();
    assert_eq!(info.document_count, 2);
    assert!(info.fragmentation_percent > 30.0);
    assert!(info.estimated_compacted_size < info.file_size_bytes);
}

#[test]
fn test_info_after_compaction() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("info_compact.sdb");
    let db = Database::open(&db_path).unwrap();

    // Create fragmentation
    for i in 0..5 {
        db.insert(doc! { "_id": format!("doc{}", i), "value": i })
            .unwrap();
    }
    for i in 0..5 {
        db.update(doc! { "_id": format!("doc{}", i), "value": i * 10 })
            .unwrap();
    }

    let before = db.info().unwrap();
    assert!(before.fragmentation_percent > 40.0);

    // Compact
    db.compact().unwrap();

    let after = db.info().unwrap();
    assert_eq!(after.fragmentation_percent, 0.0);
    assert_eq!(after.file_size_bytes, after.estimated_compacted_size);
}

#[test]
fn test_list_empty_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("list_empty.sdb");
    let db = Database::open(&db_path).unwrap();

    let ids = db.list();
    assert_eq!(ids.len(), 0);
}

#[test]
fn test_list_returns_sorted_ids() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("list_sorted.sdb");
    let db = Database::open(&db_path).unwrap();

    db.insert(doc! { "_id": "zebra", "value": 1 }).unwrap();
    db.insert(doc! { "_id": "alpha", "value": 2 }).unwrap();
    db.insert(doc! { "_id": "charlie", "value": 3 }).unwrap();
    db.insert(doc! { "_id": "beta", "value": 4 }).unwrap();

    let ids = db.list();
    assert_eq!(ids, vec!["alpha", "beta", "charlie", "zebra"]);
}

#[test]
fn test_list_after_delete() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("list_delete.sdb");
    let db = Database::open(&db_path).unwrap();

    db.insert(doc! { "_id": "doc1", "value": 1 }).unwrap();
    db.insert(doc! { "_id": "doc2", "value": 2 }).unwrap();
    db.insert(doc! { "_id": "doc3", "value": 3 }).unwrap();

    let ids = db.list();
    assert_eq!(ids.len(), 3);

    db.delete("doc2").unwrap();

    let ids = db.list();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"doc1".to_string()));
    assert!(ids.contains(&"doc3".to_string()));
    assert!(!ids.contains(&"doc2".to_string()));
}

#[test]
fn test_count_accuracy() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("count.sdb");
    let db = Database::open(&db_path).unwrap();

    assert_eq!(db.count(), 0);

    let id1 = db.insert(doc! { "value": 1 }).unwrap();
    assert_eq!(db.count(), 1);

    let id2 = db.insert(doc! { "value": 2 }).unwrap();
    assert_eq!(db.count(), 2);

    db.delete(&id1).unwrap();
    assert_eq!(db.count(), 1);

    db.update(doc! { "_id": &id2, "value": 3 }).unwrap();
    assert_eq!(db.count(), 1); // Update shouldn't change count

    db.delete(&id2).unwrap();
    assert_eq!(db.count(), 0);
}

#[test]
fn test_info_estimated_size_calculation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("estimated.sdb");
    let db = Database::open(&db_path).unwrap();

    // Insert 3 documents
    db.insert(doc! { "_id": "doc1", "data": "test1" }).unwrap();
    db.insert(doc! { "_id": "doc2", "data": "test2" }).unwrap();
    db.insert(doc! { "_id": "doc3", "data": "test3" }).unwrap();

    let info = db.info().unwrap();

    // Estimated size should account for the header and all live documents
    assert!(info.estimated_compacted_size > HEADER_SIZE as u64);
    assert!(info.estimated_compacted_size <= info.file_size_bytes);

    // With no garbage the only difference is framing: the three single
    // inserts are three frames, compaction would write one (16 bytes each).
    assert_eq!(info.file_size_bytes - info.estimated_compacted_size, 2 * 16);

    // After compaction the estimate is exact.
    db.compact().unwrap();
    let info = db.info().unwrap();
    assert_eq!(info.file_size_bytes, info.estimated_compacted_size);
}

/// `Database`, `Scan` and `RawScan` print something useful with `{:?}`, so a
/// struct that holds one can derive `Debug`.
#[test]
fn database_and_scans_implement_debug() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("debug.sdb");
    let db = segmentum::Database::open(&path).unwrap();
    for id in ["a", "b", "c"] {
        db.insert(bson::doc! { "_id": id }).unwrap();
    }

    let shown = format!("{db:?}");
    assert!(shown.starts_with("Database {"), "{shown}");
    assert!(shown.contains("debug.sdb"), "{shown}");
    assert!(shown.contains("stopped: None"), "{shown}");

    let mut scan = db.scan_prefix("");
    scan.next();
    assert_eq!(format!("{scan:?}"), "Scan { remaining: 2, .. }");
    assert_eq!(
        format!("{:?}", db.scan_prefix("").raw()),
        "RawScan(Scan { remaining: 3, .. })"
    );
}

/// Scans are fused iterators: after the end they keep returning `None`.
#[test]
fn scans_are_fused() {
    fn fused<I: std::iter::FusedIterator>(_: &I) {}
    let dir = tempfile::tempdir().unwrap();
    let db = segmentum::Database::open(dir.path().join("fused.sdb")).unwrap();
    db.insert(bson::doc! { "_id": "a" }).unwrap();
    let mut scan = db.scan_prefix("");
    fused(&scan);
    assert!(scan.next().is_some());
    for _ in 0..3 {
        assert!(scan.next().is_none());
        assert!(scan.next_back().is_none());
    }
    let mut raw = db.scan_prefix("").raw();
    fused(&raw);
    assert!(raw.next_back().is_some());
    assert!(raw.next().is_none());
    assert!(raw.next().is_none());
}
