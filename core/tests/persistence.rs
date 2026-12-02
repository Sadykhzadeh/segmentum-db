//! Integration tests for database persistence and reopening.

use bson::doc;
use segmentum_core::{Database, HEADER_SIZE};
use tempfile::tempdir;

#[test]
fn test_database_lifecycle() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("lifecycle.sdb");

    // Create database and insert documents
    {
        let mut db = Database::open(&db_path).unwrap();

        let id1 = db.insert(doc! { "name": "Alice", "age": 30 }).unwrap();
        let id2 = db.insert(doc! { "name": "Bob", "age": 25 }).unwrap();

        assert_eq!(db.count(), 2);

        // Verify data
        let alice = db.find(&id1).unwrap().unwrap();
        assert_eq!(alice.get_str("name").unwrap(), "Alice");

        let bob = db.find(&id2).unwrap().unwrap();
        assert_eq!(bob.get_str("name").unwrap(), "Bob");
    }

    // Reopen and verify persistence
    {
        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.count(), 2);

        let ids = db.list();
        assert_eq!(ids.len(), 2);
    }
}

#[test]
fn test_reopen_database_multiple_times() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("reopen.sdb");

    // First session: insert data
    {
        let mut db = Database::open(&db_path).unwrap();
        db.insert(doc! { "_id": "doc1", "session": 1 }).unwrap();
        db.insert(doc! { "_id": "doc2", "session": 1 }).unwrap();
    }

    // Second session: update and add more
    {
        let mut db = Database::open(&db_path).unwrap();
        assert_eq!(db.count(), 2);
        db.update(doc! { "_id": "doc1", "session": 2 }).unwrap();
        db.insert(doc! { "_id": "doc3", "session": 2 }).unwrap();
    }

    // Third session: delete and compact
    {
        let mut db = Database::open(&db_path).unwrap();
        assert_eq!(db.count(), 3);
        db.delete("doc2").unwrap();
        assert_eq!(db.count(), 2);
        // Compact to reclaim the space of the deleted document
        db.compact().unwrap();
    }

    // Fourth session: verify final state persisted
    {
        let mut db = Database::open(&db_path).unwrap();
        assert_eq!(db.count(), 2);

        let doc1 = db.find("doc1").unwrap().unwrap();
        assert_eq!(doc1.get_i32("session").unwrap(), 2);

        assert!(db.find("doc2").unwrap().is_none());
        assert!(db.find("doc3").unwrap().is_some());
    }
}

#[test]
fn test_rebuild_index_after_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("rebuild.sdb");

    let mut ids = Vec::new();
    {
        let mut db = Database::open(&db_path).unwrap();
        for i in 0..10 {
            let id = db.insert(doc! { "value": i }).unwrap();
            ids.push(id);
        }
        assert_eq!(db.count(), 10);
    }

    // Reopen and verify index is rebuilt correctly
    {
        let mut db = Database::open(&db_path).unwrap();
        assert_eq!(db.count(), 10);

        for id in &ids {
            assert!(db.find(id).unwrap().is_some());
        }
    }
}

#[test]
fn test_empty_database_operations() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("empty.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // All operations on empty database should work correctly
    assert_eq!(db.count(), 0);
    assert_eq!(db.list().len(), 0);

    let info = db.info().unwrap();
    assert_eq!(info.document_count, 0);
    assert_eq!(info.file_size_bytes, HEADER_SIZE as u64);

    assert_eq!(db.find("anything").unwrap(), None);
    assert!(!db.delete("anything").unwrap());

    // Compact on empty should work
    db.compact().unwrap();
    assert_eq!(db.count(), 0);
}
