//! A document that is not valid JSON is refused with the parser's own words.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn bad_json_reports_what_and_where() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("json.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "a"}"#).unwrap();

    for command in [
        "insert {invalid json}",
        r#"insert {"a": 1,}"#,
        r#"put {"a": }"#,
        r#"update a {"b" 2}"#,
    ] {
        let message = execute_command(&db, command).unwrap_err().to_string();
        assert!(message.contains("line 1 column"), "{command}: {message}");
        assert_ne!(message, "Invalid command format");
    }
    // The document was not touched by the refused update.
    assert_eq!(db.find("a").unwrap().unwrap().len(), 1);
}

#[test]
fn json_that_is_not_an_object_is_explained() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("json.sdb")).unwrap();
    let message = execute_command(&db, "insert [1, 2]")
        .unwrap_err()
        .to_string();
    assert!(message.contains("expected"), "{message}");
}

#[test]
fn lines_that_are_not_commands_keep_the_short_message() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("json.sdb")).unwrap();
    for command in ["frobnicate", "insert", "update a"] {
        let message = execute_command(&db, command).unwrap_err().to_string();
        assert_eq!(message, "Invalid command format", "{command}");
    }
}
