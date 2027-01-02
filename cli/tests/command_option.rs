//! `-c` runs commands given on the command line and prints their answers alone.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn run(db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn commands_run_in_order_and_only_their_answers_are_printed() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("c.sdb");
    let out = run(
        &db,
        &[
            "-c",
            r#"insert {"_id": "a", "n": 1}"#,
            "--command=count",
            "-ccsv select",
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "Inserted with id: a\n1 document\n_id,n\na,1\n"
    );
    assert_eq!(text(&out.stderr), "");

    let out = run(&db, &["--read-only", "-c", "select a"]);
    assert_eq!(text(&out.stdout), "{\"_id\":\"a\",\"n\":1}\n");
}

#[test]
fn a_failing_command_stops_the_run() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("f.sdb");
    let out = run(
        &db,
        &["-c", "count", "-c", "selct", "-c", r#"insert {"_id": "x"}"#],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "0 documents\n");
    assert!(
        text(&out.stderr).starts_with("Error: Unknown command 'selct'"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(text(&run(&db, &["-c", "count"]).stdout), "0 documents\n");
}

#[test]
fn a_value_of_several_lines_is_read_as_a_script_is() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("l.sdb");
    let out = run(
        &db,
        &["-c", "# a comment\n\ncount\nexit\ncount", "-c", "count"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "0 documents\n");
}

#[test]
fn a_command_goes_with_neither_a_script_nor_verify() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("n.sdb");
    for other in [&["--script", "-"][..], &["--verify"]] {
        let out = run(&db, &[&["-c", "count"][..], other].concat());
        assert_eq!(out.status.code(), Some(2));
        assert!(
            text(&out.stderr).contains("'--command <COMMAND>' cannot be used with"),
            "{}",
            text(&out.stderr)
        );
    }
    assert_eq!(run(&db, &["-c"]).status.code(), Some(2));
    assert!(!db.exists());
}
