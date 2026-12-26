//! `cli --file <path> --verify` checks a database file without opening it as a
//! database, so it works on a file that `open` refuses and changes nothing.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use bson::doc;
use segmentum::Database;
use tempfile::tempdir;

/// The tests run one at a time: a child process started while another test holds
/// the database's lock inherits the lock until it executes, which makes its release
/// late and a test that checks the file right after the release flaky.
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

fn verify(path: &Path) -> Output {
    cli(&["--file", path.to_str().unwrap(), "--verify"])
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A database with three documents, one per frame.
fn database(path: &Path) {
    let db = Database::open(path).unwrap();
    for id in ["first", "second", "third"] {
        db.insert(doc! { "_id": id, "v": 1 }).unwrap();
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_clean_file_verifies() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    database(&path);
    let before = fs::read(&path).unwrap();

    let out = verify(&path);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("Frames: 3 (3 operations: 3 puts, 0 deletes)"),
        "{text}"
    );
    assert!(text.contains("Every checksum verified"), "{text}");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn a_file_that_open_refuses_can_still_be_verified() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    database(&path);

    // Damage the first frame: later frames are valid, so open refuses.
    let mut bytes = fs::read(&path).unwrap();
    bytes[40] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();
    assert!(Database::open(&path).is_err());

    let out = verify(&path);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("refuses"), "{err}");
    assert!(err.contains("offset 32"), "{err}");
    assert!(err.contains("valid frame follows"), "{err}");
    // Nothing was repaired, cut or created (the lock file is from the
    // database that made the file).
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(
        names_in(dir.path()),
        vec!["db.sdb".to_string(), "db.sdb.lock".to_string()]
    );
}

#[test]
fn a_torn_tail_is_reported_and_not_cut() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    database(&path);
    let mut bytes = fs::read(&path).unwrap();
    let good = bytes.len() as u64;
    bytes.extend_from_slice(&[9, 9, 9, 9, 9]);
    fs::write(&path, &bytes).unwrap();

    let out = verify(&path);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("torn tail"), "{err}");
    assert!(err.contains(&format!("offset {good}")), "{err}");
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "verify must not cut the tail"
    );
    assert_eq!(
        names_in(dir.path()),
        vec!["db.sdb".to_string(), "db.sdb.lock".to_string()]
    );
}

#[test]
fn a_file_that_is_not_a_database_is_reported() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    fs::write(
        &path,
        b"this is not a database, but it is longer than a header",
    )
    .unwrap();

    let out = verify(&path);
    assert!(!out.status.success());
    // The message names the file, as an I/O error does.
    let err = stderr(&out);
    assert!(
        err.contains(&format!("Error: {}: ", path.display())),
        "{err}"
    );
    assert!(err.contains("Not a segmentum database"), "{err}");
    assert_eq!(names_in(dir.path()), vec!["notes.txt".to_string()]);
}

#[test]
fn a_missing_file_is_an_error_and_is_not_created() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("absent.sdb");

    let out = verify(&path);
    assert!(!out.status.success());
    assert!(names_in(dir.path()).is_empty());
}

#[test]
fn verify_cannot_be_combined_with_a_script() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    database(&path);
    let script = dir.path().join("s.sdbl");
    fs::write(&script, "info\n").unwrap();

    let out = cli(&[
        "--file",
        path.to_str().unwrap(),
        "--verify",
        "--script",
        script.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
}

/// A file that `open` finishes (an interrupted creation) is not described as
/// damage that `open` refuses.
#[test]
fn an_unfinished_header_is_not_said_to_be_refused() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    for bytes in [vec![], vec![0u8; 20], vec![0u8; 32]] {
        let path = dir.path().join("short.sdb");
        fs::write(&path, &bytes).unwrap();
        let out = verify(&path);
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(!err.contains("refuses"), "{err}");
        assert!(!err.contains("cuts"), "{err}");
        assert!(err.contains("writes the header again"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

/// A snapshot that `open` takes for that of this log and that holds other
/// documents: the one of a copy of the database that went another way and
/// then committed the same bytes at the same place.
#[test]
fn a_snapshot_that_disagrees_with_the_log_is_a_problem() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let copy = dir.path().join("copy.sdb");
    database(&path);
    fs::copy(&path, &copy).unwrap();
    for (path, id) in [(&path, "here"), (&copy, "away")] {
        let db = Database::open(path).unwrap();
        db.insert(doc! { "_id": id, "v": 1 }).unwrap();
        db.insert(doc! { "_id": "last", "v": 1 }).unwrap();
        db.close().unwrap();
    }
    let out = verify(&path);
    assert!(
        stdout(&out).contains("Index snapshot: agrees with the log (5 ids)"),
        "{}",
        stdout(&out)
    );
    let index = dir.path().join("db.sdb.index");
    fs::copy(dir.path().join("copy.sdb.index"), &index).unwrap();

    // The snapshot is used, and a document that is in the log is not found.
    let db = Database::open(&path).unwrap();
    assert!(!db.contains("here"));
    let in_session = segmentum_cli::commands::execute_command(&db, "verify");
    drop(db);
    let out = verify(&path);
    assert!(!out.status.success(), "{}", stdout(&out));
    for err in [stderr(&out), in_session.unwrap_err().to_string()] {
        assert!(err.contains("does not agree with the log"), "{err}");
        // The first difference in the order of the ids.
        assert!(err.contains("'away'"), "{err}");
        assert!(err.contains("delete the .index file"), "{err}");
    }

    // What the message says to do gives the documents of the log.
    fs::remove_file(&index).unwrap();
    let out = verify(&path);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Index snapshot: none"),
        "{}",
        stdout(&out)
    );
    let db = Database::open(&path).unwrap();
    assert!(db.contains("here") && !db.contains("away"));
}
