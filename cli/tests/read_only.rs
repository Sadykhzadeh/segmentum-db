//! `--read-only` opens the database for reading only: commands that write
//! fail, the others work, and nothing on disk changes.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

/// The tests run one at a time: a child process started while another test holds
/// a lock inherits the lock until it executes, which makes its release late.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .args(args)
        .output()
        .unwrap()
}

fn sample(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("shop.sdb");
    let db = Database::open(&path).unwrap();
    for n in 1..=3 {
        db.put(doc! { "_id": format!("user-{n}"), "n": n }).unwrap();
    }
    db.close().unwrap();
    path
}

fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn commands_that_write_are_refused_and_the_others_work() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let before = contents(dir.path());
    let db = Database::open_read_only(&path).unwrap();

    for line in [
        r#"insert {"_id": "x"}"#,
        r#"put {"_id": "x"}"#,
        r#"update user-1 {"n": 9}"#,
        "delete user-1",
        "compact",
        "checkpoint",
        "import nothing.jsonl",
        "insert {not json",
    ] {
        let error = execute_command(&db, line).unwrap_err().to_string();
        assert!(error.contains("open read-only"), "{line}: {error}");
    }

    assert!(
        execute_command(&db, "select user-2")
            .unwrap()
            .contains(r#""n":2"#)
    );
    assert!(
        execute_command(&db, "scan user-")
            .unwrap()
            .contains("Documents: 3")
    );
    assert!(
        execute_command(&db, "count")
            .unwrap()
            .starts_with("3 documents")
    );
    assert!(execute_command(&db, "verify").is_ok());
    let info = execute_command(&db, "info").unwrap();
    assert!(info.contains("Open read-only"), "{info}");
    let export = dir.path().join("dump.jsonl");
    execute_command(&db, &format!("export {}", export.display())).unwrap();
    assert_eq!(fs::read_to_string(&export).unwrap().lines().count(), 3);
    let copy = dir.path().join("copy.sdb");
    execute_command(&db, &format!("backup {}", copy.display())).unwrap();
    assert_eq!(Database::open(&copy).unwrap().count(), 3);

    drop(db);
    let mut after = contents(dir.path());
    for added in ["dump.jsonl", "copy.sdb", "copy.sdb.index", "copy.sdb.lock"] {
        after.remove(added);
    }
    assert_eq!(after, before);
}

#[test]
fn the_flag_opens_a_script_read_only_and_a_failing_write_is_an_error_exit() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let before = contents(dir.path());
    let file = path.to_str().unwrap();

    let ok = dir.path().join("read.sdbl");
    fs::write(&ok, "count\nselect user-1\n").unwrap();
    let out = cli(&[
        "--read-only",
        "--file",
        file,
        "--script",
        ok.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("3 documents"));

    let bad = dir.path().join("write.sdbl");
    fs::write(&bad, "count\ndelete user-1\ncount\n").unwrap();
    let out = cli(&[
        "--read-only",
        "--file",
        file,
        "--script",
        bad.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("open read-only"), "{stderr}");
    assert!(stderr.contains("stopped at line 2"), "{stderr}");

    fs::remove_file(&ok).unwrap();
    fs::remove_file(&bad).unwrap();
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn two_read_only_sessions_run_together_and_a_writer_is_kept_out() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let held = Database::open_read_only(&path).unwrap();
    let out = cli(&["--read-only", "-f", path.to_str().unwrap(), "-s", "-"]);
    // No script on stdin (it is closed for a child run with output()): fine.
    assert!(out.status.success(), "{out:?}");
    // Without the flag the CLI is a writer and is refused.
    let out = cli(&["-f", path.to_str().unwrap(), "-s", "-"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Failed to open database"));
    drop(held);
}

#[test]
fn a_missing_file_is_not_created() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("none.sdb");
    let out = cli(&["--read-only", "-f", path.to_str().unwrap(), "-s", "-"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Failed to open database"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
