//! Integration tests for script execution behavior.

use segmentum::Database;
use segmentum_cli::repl::{read_script, run_text};
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

/// Reading a script and running it, which `main` does in two steps so that a
/// script it cannot read leaves the database alone.
fn run_script(db: &Database, path: &PathBuf) -> Result<(), Box<dyn Error>> {
    run_text(db, &read_script(path)?)
}

#[test]
fn test_script_stops_on_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("script_error.sdb");
    let script_path = dir.path().join("error_script.sdbl");

    // Create a script with an error in the middle
    let script_content = r#"
insert {"_id": "doc1", "value": 1}
insert {"_id": "doc1", "value": 2}
insert {"_id": "doc2", "value": 3}
select
"#;

    fs::write(&script_path, script_content).unwrap();

    let db = Database::open(&db_path).unwrap();
    let result = run_script(&db, &script_path);

    // Script should fail
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Script execution stopped")
    );

    // Only the first document should be inserted
    assert_eq!(db.count(), 1);

    // doc1 should exist, doc2 should not
    assert!(db.find("doc1").unwrap().is_some());
    assert!(db.find("doc2").unwrap().is_none());
}

#[test]
fn test_script_succeeds_with_valid_commands() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("script_success.sdb");
    let script_path = dir.path().join("success_script.sdbl");

    // Create a valid script
    let script_content = r#"
insert {"_id": "user1", "name": "Alice"}
insert {"_id": "user2", "name": "Bob"}
insert {"_id": "user3", "name": "Charlie"}
"#;

    fs::write(&script_path, script_content).unwrap();

    let db = Database::open(&db_path).unwrap();
    let result = run_script(&db, &script_path);

    // Script should succeed
    assert!(result.is_ok());

    // All documents should be inserted
    assert_eq!(db.count(), 3);
    assert!(db.find("user1").unwrap().is_some());
    assert!(db.find("user2").unwrap().is_some());
    assert!(db.find("user3").unwrap().is_some());
}

#[test]
fn test_script_with_comments_and_empty_lines() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("script_comments.sdb");
    let script_path = dir.path().join("comments_script.sdbl");

    // Create a script with comments and empty lines
    let script_content = r#"
# This is a comment
insert {"_id": "test1", "data": "value1"}

# Another comment

insert {"_id": "test2", "data": "value2"}
# Final comment
"#;

    fs::write(&script_path, script_content).unwrap();

    let db = Database::open(&db_path).unwrap();
    let result = run_script(&db, &script_path);

    // Script should succeed
    assert!(result.is_ok());

    // Both documents should be inserted
    assert_eq!(db.count(), 2);
}

#[test]
fn test_script_stops_on_validation_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("script_validation.sdb");
    let script_path = dir.path().join("validation_script.sdbl");

    // Create a script with a validation error (empty ID)
    let script_content = r#"
insert {"_id": "valid1", "value": 1}
insert {"_id": "", "value": 2}
insert {"_id": "valid2", "value": 3}
"#;

    fs::write(&script_path, script_content).unwrap();

    let db = Database::open(&db_path).unwrap();
    let result = run_script(&db, &script_path);

    // Script should fail
    assert!(result.is_err());

    // Only the first document should be inserted
    assert_eq!(db.count(), 1);
    assert!(db.find("valid1").unwrap().is_some());
    assert!(db.find("valid2").unwrap().is_none());
}

#[test]
fn test_script_stops_on_select_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("script_select_error.sdb");
    let script_path = dir.path().join("select_error_script.sdbl");

    // Create a script that tries to select a non-existent document
    let script_content = r#"
insert {"_id": "exists", "value": 1}
select nonexistent
insert {"_id": "should-not-insert", "value": 2}
"#;

    fs::write(&script_path, script_content).unwrap();

    let db = Database::open(&db_path).unwrap();
    let result = run_script(&db, &script_path);

    // Script should fail
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("not found"));

    // Only the first document should exist
    assert_eq!(db.count(), 1);
    assert!(db.find("exists").unwrap().is_some());
    assert!(db.find("should-not-insert").unwrap().is_none());
}

/// A script saved with a byte order mark (Notepad's "UTF-8 with BOM",
/// PowerShell 5.1's Out-File) runs from its first line, whether that is a
/// command or a comment.
#[test]
fn a_byte_order_mark_does_not_hide_the_first_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("bom.sdb")).unwrap();
    for (name, first) in [
        ("command.sdbl", r#"insert {"_id": "first"}"#),
        ("comment.sdbl", "# a comment"),
    ] {
        let path = dir.path().join(name);
        let script = format!("\u{feff}{first}\ninsert {{\"_id\": \"{name}\"}}\n");
        fs::write(&path, script).unwrap();
        run_script(&db, &path).unwrap();
        assert!(db.contains(name));
    }
    assert!(db.contains("first"));
}

/// What is pasted at the prompt runs line by line as a script would, comments
/// and blank lines skipped, and `exit` stops before the lines after it.
#[test]
fn pasted_lines_run_like_a_script() {
    use segmentum_cli::repl::{Flow, run_lines};

    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("paste.sdb")).unwrap();
    let pasted =
        "# setup\n\ninsert {\"_id\": \"a\"}\n  # indented comment\ninsert {\"_id\": \"b\"}\n";
    assert_eq!(run_lines(&db, pasted).unwrap(), Flow::Continue);
    assert_eq!(db.count(), 2);

    // A failing line is reported and the rest still runs, as at the prompt.
    let pasted =
        "insert {\"_id\": \"a\"}\ninsert {\"_id\": \"c\"}\nEXIT\ninsert {\"_id\": \"d\"}\n";
    assert_eq!(run_lines(&db, pasted).unwrap(), Flow::Exit);
    assert!(db.contains("c"));
    assert!(!db.contains("d"));
}

/// `--script -` reads the script from standard input, with the same rules as a
/// file: it stops at the first failing command with a non-zero exit code.
#[test]
fn a_script_can_come_from_standard_input() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = tempdir().unwrap();
    let path = dir.path().join("stdin.sdb");
    let run = |script: &str| {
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
            .write_all(script.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let out = run("# from a pipe\nput {\"_id\": \"a\"}\nput {\"_id\": \"b\"}\ncount\n");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("2 documents"));

    let out = run("insert {\"_id\": \"a\"}\nput {\"_id\": \"c\"}\n");
    assert!(!out.status.success());
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.count(),
        2,
        "the command after the failing one did not run"
    );
}

/// `exit` in a script stops it there, successfully, as it leaves the REPL.
#[test]
fn exit_ends_a_script_without_an_error() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("exit.sdb")).unwrap();
    let script = dir.path().join("exit.sdbl");
    fs::write(
        &script,
        "put {\"_id\": \"a\"}\n  Exit  \nput {\"_id\": \"b\"}\n",
    )
    .unwrap();
    run_script(&db, &script).unwrap();
    assert!(db.contains("a"));
    assert!(!db.contains("b"));
}

/// A script saved as UTF-16 (Windows PowerShell 5.1's `>` and `Out-File`)
/// runs as its UTF-8 version would.
#[test]
fn a_utf16_script_runs() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("utf16.sdb")).unwrap();
    let mut bytes = vec![0xFF, 0xFE];
    for unit in "put {\"_id\": \"a\"}\r\nput {\"_id\": \"b\"}\r\n".encode_utf16() {
        bytes.extend(unit.to_le_bytes());
    }
    let script = dir.path().join("utf16.sdbl");
    fs::write(&script, bytes).unwrap();
    run_script(&db, &script).unwrap();
    assert_eq!(db.count(), 2);
}

/// A failing command is reported once, with the line it was on.
#[test]
fn a_failing_line_is_named_once() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("fails.sdbl");
    fs::write(
        &script,
        "# setup\nput {\"_id\": \"a\"}\n\ninsert {\"_id\": \"a\"}\ncount\n",
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(dir.path().join("db.sdb"))
        .arg("--script")
        .arg(&script)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.matches("already exists").count(), 1, "{err}");
    assert!(err.contains("Script execution stopped at line 4"), "{err}");
}

/// A reader that goes away (`| head -1`) stops the script with an error
/// instead of a panic.
#[cfg(unix)]
#[test]
fn a_closed_output_stops_the_script_without_a_panic() {
    use std::process::{Command, Stdio};
    let dir = tempdir().unwrap();
    let script = dir.path().join("long.sdbl");
    let lines: String = (0..2000)
        .map(|i| format!("put {{\"_id\": \"k{i}\"}}\n"))
        .collect();
    fs::write(&script, lines).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(dir.path().join("db.sdb"))
        .arg("--script")
        .arg(&script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(!err.contains("panicked"), "{err}");
    assert!(err.contains("Script execution stopped at line"), "{err}");
}

/// The same for the prompt: with the reader of standard output gone, the
/// banner does not panic, and the session ends as it does at the end of input.
#[test]
fn a_closed_output_does_not_panic_the_repl() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let dir = tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(dir.path().join("db.sdb"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(b"count\ncount\n");
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert_eq!(out.status.code(), Some(0), "{err}");
}

/// A script with bytes that are not UTF-8 is refused, and the error says where
/// they are.
#[test]
fn a_script_that_is_not_utf8_names_the_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("latin1.sdb")).unwrap();
    let path = dir.path().join("latin1.sdbl");
    fs::write(
        &path,
        b"insert {\"_id\": \"a\"}\r\n\r\nput {\"_id\": \"caf\xe9\"}\r\n",
    )
    .unwrap();
    let err = run_script(&db, &path).unwrap_err().to_string();
    assert!(err.contains("line 3"), "{err}");
    assert_eq!(db.count(), 0);
}

/// With nobody reading standard error, a warning, a usage error and a command
/// error are dropped and the documented exit code is returned: writing them
/// panicked, so a full or closed log took the command down with exit code 101
/// before it had run.
#[test]
fn a_closed_error_output_does_not_panic_the_tool() {
    use std::process::{Command, Stdio};
    let dir = tempdir().unwrap();
    // A few zero bytes: open logs one warning and writes the header again.
    let started = dir.path().join("started.sdb");
    fs::write(&started, [0u8; 16]).unwrap();
    let cases: [(&[&str], i32); 3] = [
        (&["--file", "started.sdb", "--script", "-"], 0),
        (&["--nosuch"], 2),
        (&["--file", "started.sdb", "--script", "missing.sdbl"], 1),
    ];
    for (args, code) in cases {
        let mut child = Command::new(env!("CARGO_BIN_EXE_segmentum"))
            .args(args)
            .current_dir(dir.path())
            .env("SEGMENTUM_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stderr.take());
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        let shown = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {shown}");
    }
}

/// Commands piped into the prompt whose answers cannot be written: the ones
/// after the failure never run, so the session must not end as a success.
#[cfg(target_os = "linux")]
#[test]
fn a_full_standard_output_stops_piped_commands_with_an_error() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(full) = fs::File::options().write(true).open("/dev/full") else {
        return;
    };
    let dir = tempdir().unwrap();
    let path = dir.path().join("piped.sdb");
    let mut child = Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(full))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for id in ["a", "b", "c"] {
        let _ = writeln!(stdin, "put {{\"_id\": \"{id}\"}}");
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("standard output"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
    assert_eq!(Database::open(&path).unwrap().ids(), ["a"]);
}

/// A script whose answers cannot be written says which stream failed and
/// whether the line it stopped at had been carried out.
#[cfg(target_os = "linux")]
#[test]
fn a_script_that_cannot_be_answered_names_standard_output() {
    use std::process::{Command, Stdio};
    if fs::File::options().write(true).open("/dev/full").is_err() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("script.sdb");
    let script = dir.path().join("two.sdbl");
    fs::write(&script, "put {\"_id\": \"a\"}\nput {\"_id\": \"b\"}\n").unwrap();
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(&path)
        .arg("--script")
        .arg(&script)
        .stdout(Stdio::from(full))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("standard output"), "{err}");
    assert!(err.contains("Script execution stopped at line 1"), "{err}");
    assert!(err.contains("was not run"), "{err}");
    assert_eq!(Database::open(&path).unwrap().count(), 0);
}

/// A script that is not there, or is not text, changes nothing: it left a new,
/// empty database and its lock file behind, and an existing database was
/// opened for writing, which takes its lock and cuts a torn tail off it.
#[test]
fn a_script_that_cannot_be_read_leaves_the_database_alone() {
    use std::process::Command;
    let dir = tempdir().unwrap();
    let not_text = dir.path().join("latin1.sdbl");
    fs::write(&not_text, b"put {\"_id\": \"caf\xe9\"}\n").unwrap();
    let files = dir.path().join("files");
    fs::create_dir(&files).unwrap();
    for script in [dir.path().join("missing.sdbl"), not_text] {
        let out = Command::new(env!("CARGO_BIN_EXE_segmentum"))
            .arg("--file")
            .arg(files.join("new.sdb"))
            .arg("--script")
            .arg(&script)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("sdbl"), "{err}");
        assert_eq!(fs::read_dir(&files).unwrap().count(), 0, "{err}");
    }
}
