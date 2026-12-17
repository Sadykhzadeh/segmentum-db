//! What the commands print about an id or a string never carries a control
//! character raw: a terminal would act on an escape sequence in an id that came
//! from an imported file.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn clean(what: &str, text: &str) {
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "{what}: {text:?}"
    );
}

#[test]
fn ids_and_strings_are_escaped_in_every_message() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    // The id is `a ESC [2J b`, the prefix `a ESC`.
    let id = r#""a\u001b[2Jb""#;
    let raw = "a\u{1b}[2Jb";
    let mut seen = Vec::new();
    let mut run = |line: String| {
        let result = execute_command(&db, &line);
        seen.push((
            line.clone(),
            match result {
                Ok(text) => text,
                Err(e) => e.to_string(),
            },
        ));
    };
    run(format!(r#"put {{"_id": {id}, "s": "x\u001by"}}"#));
    run(format!(r#"insert {{"_id": {id}}}"#));
    run(format!(r#"update {id} {{"s": "x\u001b[0my"}}"#));
    run(r#"update "no\u001b" {"s": 1}"#.to_string());
    run(format!("select {id}"));
    run("select \"no\u{1b}\"".to_string());
    run("select no\u{1b}".to_string());
    run("scan a\u{1b}".to_string());
    run("scan zz\u{1b}".to_string());
    run("count zz\u{1b}".to_string());
    run("bogus\u{1b}".to_string());
    run("select".to_string());
    run(format!("delete {id}"));
    run(format!("delete {id}"));
    run(format!("export \"{}/o\u{1b}.jsonl\"", dir.path().display()));
    run(format!("import \"{}/i\u{1b}.jsonl\"", dir.path().display()));
    run("put {\"_id\": \"x\u{1b}".to_string());
    for (line, out) in &seen {
        clean(line, out);
    }
    // Still the id that was typed: the document is stored under the raw one.
    assert!(!db.contains(raw), "deleted");
    let _ = &seen;
}

/// A script echoes each line before it runs it; the line is the script's, which
/// may come from anywhere, so it is escaped too, and so is a table.
#[test]
fn a_script_does_not_echo_a_control_character_raw() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = tempdir().unwrap();
    let path = dir.path().join("echo.sdb");
    let mut child = Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .args(["--file", path.to_str().unwrap(), "--script", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            "put {\"_id\": \"a\\u001b[2Jb\", \"k\\u001b\": \"v\\u001b\"}\nselect\nscan a\nselect \u{1b}[2J\n"
                .as_bytes(),
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    clean("stdout", &String::from_utf8_lossy(&out.stdout));
    clean("stderr", &String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("\\u{1b}"));
}
