//! Integration tests for complete CLI workflows.
//! These tests verify end-to-end scenarios with multiple commands.

use cli::commands::execute_command;
use segmentum_core::Database;
use tempfile::tempdir;

#[test]
fn test_full_crud_workflow() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("workflow.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Insert multiple documents
    execute_command(
        &mut db,
        r#"insert {"_id": "user-1", "name": "Alice", "role": "admin"}"#,
    )
    .unwrap();

    execute_command(
        &mut db,
        r#"insert {"_id": "user-2", "name": "Bob", "role": "user"}"#,
    )
    .unwrap();

    execute_command(
        &mut db,
        r#"insert {"_id": "user-3", "name": "Charlie", "role": "user"}"#,
    )
    .unwrap();

    // Select all documents
    let result = execute_command(&mut db, "select").unwrap();
    assert!(result.contains("user-1"));
    assert!(result.contains("user-2"));
    assert!(result.contains("user-3"));

    // Update one document
    execute_command(
        &mut db,
        r#"update user-2 {"name": "Bob Updated", "role": "moderator"}"#,
    )
    .unwrap();

    // Find updated document
    let result = execute_command(&mut db, "select user-2").unwrap();
    assert!(result.contains("Bob Updated"));
    assert!(result.contains("moderator"));

    // Delete one document
    execute_command(&mut db, "delete user-3").unwrap();

    // Verify deletion
    let result = execute_command(&mut db, "select user-3");
    assert!(result.is_err());

    // Check info shows correct state
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("Documents: 2"));

    // Compact
    execute_command(&mut db, "compact").unwrap();
}

#[test]
fn test_fragmentation_workflow() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("frag_workflow.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Create documents
    for i in 1..=5 {
        let cmd = format!(r#"insert {{"_id": "doc-{}", "counter": {}}}"#, i, i);
        execute_command(&mut db, &cmd).unwrap();
    }

    // Update all documents multiple times
    for i in 1..=5 {
        let cmd = format!(r#"update doc-{} {{"counter": {}}}"#, i, i * 10);
        execute_command(&mut db, &cmd).unwrap();
    }

    // Delete some documents
    execute_command(&mut db, "delete doc-1").unwrap();
    execute_command(&mut db, "delete doc-2").unwrap();

    // Check info shows fragmentation
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("Fragmentation:"));
    assert!(result.contains("💡 Recommendation") || result.contains("✓ Database is in good shape"));

    // Compact should succeed
    execute_command(&mut db, "compact").unwrap();

    // After compact, fragmentation should be 0
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("0.0%"));
}

#[test]
fn test_multiple_updates_workflow() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("updates.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Fresh database - should be in good shape
    execute_command(&mut db, r#"insert {"_id": "doc1", "value": 1}"#).unwrap();
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("✓ Database is in good shape"));

    // Create heavy fragmentation with multiple updates
    for i in 2..=10 {
        let cmd = format!(r#"update doc1 {{"value": {}}}"#, i);
        execute_command(&mut db, &cmd).unwrap();
    }

    // Should recommend compaction
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("💡 Recommendation"));
    assert!(result.contains("compact"));

    // After compact, should be good again
    execute_command(&mut db, "compact").unwrap();
    let result = execute_command(&mut db, "info").unwrap();
    assert!(result.contains("✓ Database is in good shape"));
}

#[test]
fn test_ecommerce_workflow() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shop.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // Add products
    execute_command(
        &mut db,
        r#"insert {"_id": "prod-1", "name": "Laptop", "price": 999, "stock": 10}"#,
    )
    .unwrap();
    execute_command(
        &mut db,
        r#"insert {"_id": "prod-2", "name": "Mouse", "price": 29, "stock": 50}"#,
    )
    .unwrap();

    // Create order
    execute_command(
        &mut db,
        r#"insert {"_id": "order-1", "items": ["prod-1", "prod-2"], "total": 1028, "status": "pending"}"#,
    )
    .unwrap();

    // Update stock after sale
    execute_command(
        &mut db,
        r#"update prod-1 {"name": "Laptop", "price": 999, "stock": 9}"#,
    )
    .unwrap();

    // Update order status
    execute_command(
        &mut db,
        r#"update order-1 {"items": ["prod-1", "prod-2"], "total": 1028, "status": "shipped"}"#,
    )
    .unwrap();

    // Verify final state
    let result = execute_command(&mut db, "select").unwrap();
    assert!(result.contains("order-1"));
    assert!(result.contains("prod-1"));
    assert!(result.contains("prod-2"));

    let order = execute_command(&mut db, "select order-1").unwrap();
    assert!(order.contains("shipped"));
}

#[test]
fn test_script_stops_on_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("error_stop.sdb");
    let mut db = Database::open(&db_path).unwrap();

    // First insert succeeds
    execute_command(&mut db, r#"insert {"_id": "doc1", "value": 1}"#).unwrap();

    // Second insert should fail (duplicate ID)
    let result = execute_command(&mut db, r#"insert {"_id": "doc1", "value": 2}"#);
    assert!(result.is_err());

    // Verify that only the first document was inserted
    assert_eq!(db.count(), 1);

    // Verify the error is about duplicate ID
    assert!(result.unwrap_err().to_string().contains("already exists"));
}
