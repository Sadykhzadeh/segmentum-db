//! `export`, `import` and `backup` take a path in quotes, as ids are.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn a_quoted_path_is_the_path_without_its_quotes() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("a.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "x", "n": 1}"#).unwrap();
    // Backslashes as Windows writes them: nothing in quotes is an escape.
    let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();

    let out = execute_command(&db, &format!(r#"export "{}""#, at("my file.jsonl"))).unwrap();
    assert!(out.starts_with("Exported 1 document"), "{out}");
    assert!(dir.path().join("my file.jsonl").exists());
    assert!(!dir.path().join("\"my file.jsonl\"").exists());

    let other = Database::open(dir.path().join("b.sdb")).unwrap();
    let out = execute_command(&other, &format!(r#"import "{}""#, at("my file.jsonl"))).unwrap();
    assert!(out.starts_with("Imported 1 document"), "{out}");
    assert_eq!(other.count(), 1);

    execute_command(&db, &format!(r#"backup "{}""#, at("my copy.sdb"))).unwrap();
    assert!(
        Database::verify_file(dir.path().join("my copy.sdb"))
            .unwrap()
            .is_clean()
    );

    // A path that does not start with a quote is the rest of the line, as before.
    let plain = dir.path().join("plain file.jsonl");
    execute_command(&db, &format!("export {}", plain.display())).unwrap();
    assert!(plain.exists());

    // A quote that is not closed is a quoting mistake, and nothing is created.
    let message = execute_command(&db, r#"export "unclosed.jsonl"#)
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("Invalid quoted"), "{message}");
    assert!(!std::path::Path::new("unclosed.jsonl").exists());
}

/// A path in quotes has no escapes: `"C:\temp\new.jsonl"` is that path, not a
/// tab and a newline in it. A path that has a quote inside is still a JSON
/// string, as an id is.
#[cfg(unix)]
#[test]
fn backslashes_in_a_quoted_path_are_kept() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("a.sdb")).unwrap();
    let name = dir.path().join(r"C:\temp\new dump.jsonl");
    let out = execute_command(&db, &format!(r#"export "{}""#, name.display())).unwrap();
    assert!(out.starts_with("Exported 0 documents"), "{out}");
    assert!(name.exists());

    let json = dir.path().join("say \"hi\".jsonl");
    let quoted = json.to_str().unwrap().replace('"', "\\\"");
    execute_command(&db, &format!(r#"export "{quoted}""#)).unwrap();
    assert!(json.exists());
}

#[test]
fn an_empty_path_is_a_usage_error() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("a.sdb")).unwrap();
    for command in ["export", "import", "backup"] {
        let err = execute_command(&db, &format!(r#"{command} """#)).unwrap_err();
        assert_eq!(err.to_string(), format!("Usage: {command} <path>"));
    }
}
