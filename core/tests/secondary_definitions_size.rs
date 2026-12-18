//! A definition that `create_index` accepts is one that `open` reads back: the
//! definitions file may not grow past the size `open` refuses.

use segmentum::{Database, DbError, IndexSpec};
use tempfile::tempdir;

#[test]
fn an_index_whose_definition_open_would_refuse_is_not_created() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("big.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("small", IndexSpec::field("a")).unwrap();

    let huge = "f".repeat(17 * 1024 * 1024);
    let refused = db.create_index("huge", IndexSpec::field(huge));
    assert!(
        matches!(refused, Err(DbError::InvalidIndex { .. })),
        "{refused:?}"
    );
    assert_eq!(db.indexes().len(), 1);
    drop(db);

    // The database still opens, with the index it had.
    let db = Database::open(&path).unwrap();
    assert_eq!(db.indexes().len(), 1);
}
