//! Integration tests for edge cases and special scenarios.

use bson::doc;
use segmentum_core::Database;
use tempfile::tempdir;

#[test]
fn test_database_with_mixed_id_types() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mixed_ids.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // String IDs
    db.insert(doc! { "_id": "string-id", "type": "string" })
        .unwrap();

    // Auto-generated ObjectId
    let oid = db.insert(doc! { "type": "objectid" }).unwrap();
    assert_eq!(oid.len(), 24); // ObjectId hex is 24 chars

    // Numeric-looking string ID
    db.insert(doc! { "_id": "12345", "type": "numeric-string" })
        .unwrap();

    assert_eq!(db.count(), 3);

    // All should be retrievable
    assert!(db.find("string-id").unwrap().is_some());
    assert!(db.find(&oid).unwrap().is_some());
    assert!(db.find("12345").unwrap().is_some());
}

#[test]
fn test_special_characters_in_id() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("special.sdb");
    let mut db = Database::open(&db_path).unwrap();

    let special_ids = vec![
        "id-with-dashes",
        "id_with_underscores",
        "id.with.dots",
        "id:with:colons",
        "id@with@symbols",
        "id with spaces",
    ];

    for special_id in &special_ids {
        db.insert(doc! { "_id": special_id, "value": "test" })
            .unwrap();
    }

    for special_id in &special_ids {
        assert!(db.find(special_id).unwrap().is_some());
    }

    assert_eq!(db.count(), special_ids.len());
}

#[test]
fn test_large_document_insert() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("large.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Create a large document with 1000 fields
    let mut large_doc = doc! { "_id": "large-doc" };
    for i in 0..1000 {
        large_doc.insert(format!("field_{}", i), format!("value_{}", i));
    }

    let id = db.insert(large_doc.clone()).unwrap();
    let retrieved = db.find(&id).unwrap().unwrap();

    assert_eq!(retrieved.get_str("field_0").unwrap(), "value_0");
    assert_eq!(retrieved.get_str("field_999").unwrap(), "value_999");
}

#[test]
fn test_document_with_nested_structures() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("nested.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Insert document with nested objects and arrays
    let complex_doc = doc! {
        "_id": "complex",
        "user": {
            "name": "Alice",
            "age": 30,
            "address": {
                "city": "NYC",
                "country": "USA"
            }
        },
        "tags": ["rust", "database", "nosql"],
        "scores": [100, 200, 300],
        "metadata": {
            "created": "2024-01-01",
            "updated": "2024-01-02"
        }
    };

    db.insert(complex_doc).unwrap();

    // Retrieve and verify nested structure
    let retrieved = db.find("complex").unwrap().unwrap();

    let user = retrieved.get_document("user").unwrap();
    assert_eq!(user.get_str("name").unwrap(), "Alice");

    let address = user.get_document("address").unwrap();
    assert_eq!(address.get_str("city").unwrap(), "NYC");

    let tags = retrieved.get_array("tags").unwrap();
    assert_eq!(tags.len(), 3);
}

#[test]
fn test_large_batch_operations() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("batch.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Insert 500 documents
    let mut inserted_ids = Vec::new();
    for i in 0..500 {
        let id = db
            .insert(doc! {
                "index": i,
                "name": format!("item-{}", i),
                "data": format!("data-{}", i % 10),
            })
            .unwrap();
        inserted_ids.push(id);
    }

    assert_eq!(db.count(), 500);

    // Update every 10th document
    for (i, id) in inserted_ids.iter().enumerate() {
        if i % 10 == 0 {
            db.update(doc! {
                "_id": id,
                "index": i as i32,
                "name": format!("updated-{}", i),
                "data": format!("updated-data-{}", i),
            })
            .unwrap();
        }
    }

    // Delete every 5th document
    let mut deleted_count = 0;
    for (i, id) in inserted_ids.iter().enumerate() {
        if i % 5 == 0 {
            db.delete(id).unwrap();
            deleted_count += 1;
        }
    }

    assert_eq!(db.count(), 500 - deleted_count);

    // Verify some data
    let remaining_ids: Vec<_> = inserted_ids
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 5 != 0)
        .map(|(_, id)| id)
        .collect();

    for id in remaining_ids.iter().take(10) {
        assert!(db.find(id).unwrap().is_some());
    }
}
