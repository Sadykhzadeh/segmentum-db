//! A unique index that cannot be built names the document that came first in
//! the file, whatever the order of the ids.

use bson::doc;
use segmentum::{Database, DbError, IndexSpec};
use tempfile::tempdir;

#[test]
fn the_holder_is_the_first_document_in_the_file_when_three_share_a_value() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("t.sdb")).unwrap();
    // File order c, a, b; id order a, b, c.
    for id in ["c", "a", "b"] {
        db.insert(doc! { "_id": id, "v": 1 }).unwrap();
    }
    match db.create_index("u", IndexSpec::field("v").unique()) {
        Err(DbError::UniqueViolation { id, .. }) => assert_eq!(id, "c"),
        other => panic!("{other:?}"),
    }
}
