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
    ] {
        let message = execute_command(&db, command).unwrap_err().to_string();
        assert_eq!(message, format!("Usage: {usage}"), "{command}");
    }
}

#[test]
fn a_mistyped_command_names_the_one_it_is_near() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("t.sdb")).unwrap();
    for (typed, near) in [
        ("selct", "select"),
        ("delet", "delete"),
        ("exprot", "export"),
        ("inde", "index"),
    ] {
        let e = execute_command(&db, &format!("{typed} x"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            format!("Unknown command '{typed}'; did you mean '{near}'? Type 'help' for the list")
        );
    }
    // Too short, or near nothing, or as near to import as to export: no guess.
    for typed in ["sel", "frobnicate", "aeport"] {
        let e = execute_command(&db, typed).unwrap_err().to_string();
        assert!(!e.contains("did you mean"), "{typed}: {e}");
    }
}

/// The parser's own words for these are "expected a Bson at line 1 column 0".
#[test]
fn a_value_that_is_not_an_object_is_named() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("json.sdb")).unwrap();
    execute_command(&db, r#"insert {"_id": "a"}"#).unwrap();
    for (value, kind) in [
        ("[1, 2]", "an array"),
        (r#""text""#, "a string"),
        ("5", "a number"),
        ("true", "a boolean"),
        ("null", "null"),
    ] {
        for line in [
            format!("insert {value}"),
            format!("put {value}"),
            format!("update \"a\" {value}"),
        ] {
            let message = execute_command(&db, &line).unwrap_err().to_string();
            assert_eq!(
                message,
                format!("Invalid document: a JSON object was expected, found {kind}"),
                "{line}"
            );
        }
    }
    assert_eq!(db.count(), 1);
}
