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
fn a_line_that_is_not_a_command_or_lacks_an_argument_says_so() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("json.sdb")).unwrap();
    let message = execute_command(&db, "frobnicate").unwrap_err().to_string();
    assert_eq!(
        message,
        "Unknown command 'frobnicate'; type 'help' for the list"
    );
    for (command, usage) in [
        ("insert", "insert <JSON>"),
        ("put", "put <JSON>"),
        ("update a", "update <id> <JSON>"),
        ("delete", "delete <id>"),
        ("backup", "backup <path>"),
        ("scan", "scan <prefix> [*]"),
        ("count", "count <prefix>"),
    ] {
        let message = execute_command(&db, command).unwrap_err().to_string();
        assert_eq!(message, format!("Usage: {usage}"), "{command}");
    }
}
