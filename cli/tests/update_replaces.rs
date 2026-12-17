//! What `help` says `update` does: it replaces the document, and an `_id` in
//! the JSON is ignored.

use segmentum::Database;
use segmentum_cli::commands::{CommandError, execute_command};
use tempfile::tempdir;

#[test]
fn update_replaces_the_whole_document_and_ignores_an_id_in_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("update.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "a", "old": 1, "kept": 2}"#).unwrap();

    execute_command(&db, r#"update a {"_id": "other", "kept": 3}"#).unwrap();

    let doc = db.find("a").unwrap().unwrap();
    assert_eq!(doc, bson::doc! { "_id": "a", "kept": 3 });
    assert!(db.find("other").unwrap().is_none());
}

#[test]
fn update_of_a_missing_document_is_a_database_error() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("update.sdb")).unwrap();
    let err = execute_command(&db, r#"update nope {"x": 1}"#).unwrap_err();
    assert!(matches!(err, CommandError::Db(_)), "{err}");
}

/// An id with a space that is not in quotes is cut at the space; what is left
/// is not a document, and the error says how to write the id.
#[test]
fn an_unquoted_id_with_a_space_says_to_quote_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("update.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "user 1", "n": 1}"#).unwrap();
    let err = execute_command(&db, r#"update user 1 {"n": 2}"#).unwrap_err();
    assert!(matches!(err, CommandError::Usage(_)), "{err}");
    assert!(err.to_string().contains(r#"update "my doc""#), "{err}");
    assert_eq!(db.find("user 1").unwrap().unwrap().get_i32("n").unwrap(), 1);
    execute_command(&db, r#"update "user 1" {"n": 2}"#).unwrap();
}
