//! A `delete where` or an `update merge` that matches more documents than one
//! commit takes changes nothing and says to use `limit N`.

use bson::doc;
use segmentum::{Database, WriteBatch};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn too_many_matches_for_one_commit_are_refused_with_a_hint() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("d.sdb")).unwrap();
    db.set_sync_on_write(false);
    let total = segmentum::MAX_BATCH_OPERATIONS + 1;
    let mut batch = WriteBatch::new();
    for n in 0..total {
        batch.put(doc! { "_id": format!("d{n}"), "x": 1 }).unwrap();
        if batch.len() == 50_000 {
            db.commit(std::mem::take(&mut batch)).unwrap();
        }
    }
    db.commit(batch).unwrap();
    for line in ["delete where x = 1", r#"update merge {"y": 2} where x = 1"#] {
        let error = execute_command(&db, line).unwrap_err().to_string();
        assert!(error.contains("limit N"), "{line}: {error}");
        assert!(error.contains("nothing was changed"), "{line}: {error}");
    }
    assert_eq!(db.count(), total);
    let out = execute_command(&db, "delete where x = 1 limit 10").unwrap();
    assert_eq!(out, "Deleted 10 documents");
    assert_eq!(db.count(), total - 10);
    let out = execute_command(&db, "count where y exists").unwrap();
    assert_eq!(out, "0 matching documents");
}
