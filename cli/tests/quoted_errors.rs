//! A quote that is not closed is reported as a quoting mistake, not as an
//! invalid document.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn a_bad_quoted_id_or_prefix_is_not_called_a_document() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("q.sdb")).unwrap();
    for command in [
        r#"count "abc"#,
        r#"select "abc"#,
        r#"delete "abc"#,
        r#"scan "abc"#,
        r#"count "a"b"#,
    ] {
        let message = execute_command(&db, command).unwrap_err().to_string();
        assert!(
            message.starts_with("Invalid quoted"),
            "{command}: {message}"
        );
        assert!(!message.contains("document"), "{command}: {message}");
    }
    // A bad document after a good quoted id is still a bad document.
    let message = execute_command(&db, r#"update "a b" {"x" 1}"#)
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("Invalid document"), "{message}");
}
