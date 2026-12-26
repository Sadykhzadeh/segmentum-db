//! Writes that the operating system refuses in the middle, for real: a child
//! process runs under a limit on the size of a file, which a write meets the way
//! it meets a full disk, with the part that fits written.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Command;

use bson::doc;
use segmentum::{Database, DbError};
use tempfile::tempdir;

const PATH: &str = "SEGMENTUM_NO_ROOM_PATH";

/// Runs `test` of this binary as a process that can make no file larger than
/// about 200 KiB, and is told so by an error and not by a signal.
fn run_with_a_limit(test: &str, path: &Path) {
    let status = Command::new("sh")
        .arg("-c")
        .arg(r#"trap "" XFSZ; ulimit -f 400; exec "$0" "$@""#)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(PATH, path)
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed");
}

fn insert(db: &Database, n: usize) -> Result<String, DbError> {
    db.insert(doc! { "_id": format!("doc/{n:05}"), "pad": "x".repeat(900) })
}

/// Inserts from number `from` on until there is no room, checks what the error
/// left, and returns the number that did not fit.
fn fill(db: &Database, from: usize) -> usize {
    let mut n = from;
    let error = loop {
        match insert(db, n) {
            Ok(_) => n += 1,
            Err(e) => break e,
        }
        assert!(n < 10_000, "the limit was never met");
    };
    match &error {
        DbError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::FileTooLarge, "{e}"),
        e => panic!("unexpected error: {e}"),
    }
    assert!(db.stopped().is_none(), "stopped: {:?}", db.stopped());
    assert!(db.verify().unwrap().is_clean());
    n
}

#[test]
fn child_fills_the_file() {
    let Some(path) = std::env::var_os(PATH) else {
        return;
    };
    let db = Database::open(&path).unwrap();
    // Bytes that compaction can give back later, while there is room to delete.
    for n in 0..100 {
        insert(&db, n).unwrap();
    }
    assert_eq!(db.delete_prefix("doc/").unwrap(), 100);
    let full = fill(&db, 100);
    assert_eq!(db.count(), full - 100);
    for n in 100..full {
        assert!(db.find(&format!("doc/{n:05}")).unwrap().is_some());
    }
    // Once compaction has made room, writing goes on.
    db.compact().unwrap();
    let more = fill(&db, full);
    assert!(more > full + 50, "{full} documents, then {more}");
    assert_eq!(db.count(), more - 100);
    drop(db);

    // Nothing of the failed writes is in the file, zeros ahead of the log
    // included.
    let db = Database::open(&path).unwrap();
    assert_eq!(db.recovery(), None);
    assert_eq!(db.count(), more - 100);
}

#[test]
fn a_write_that_does_not_fit_leaves_the_database_as_it_was() {
    if std::env::var_os(PATH).is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    run_with_a_limit("child_fills_the_file", &path);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.recovery(), None);
    insert(&db, 99_999).unwrap();
    assert!(!dir.path().join("db.sdb.compact").exists());
    assert_eq!(fs::read(&path).unwrap()[..4], *b"\x89SEG");
}

/// A compaction and a backup that do not fit fail, leave nothing behind and
/// change nothing.
#[test]
fn child_copies_what_does_not_fit() {
    let Some(path) = std::env::var_os(PATH) else {
        return;
    };
    let path = Path::new(&path);
    let db = Database::open(path).unwrap();
    let count = db.count();
    let names = || {
        let mut names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let copy = path.with_file_name("copy.sdb");
    fs::write(lock_of(&copy), "").unwrap();
    let before = names();
    for result in [db.compact(), db.backup(&copy).map(drop)] {
        match result {
            Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::FileTooLarge, "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(names(), before);
        assert!(db.stopped().is_none());
        assert_eq!(db.count(), count);
        assert!(db.verify().unwrap().is_clean());
    }
}

fn lock_of(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    name.into()
}

#[test]
fn a_copy_that_does_not_fit_leaves_nothing_behind() {
    if std::env::var_os(PATH).is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    for n in 0..400 {
        insert(&db, n).unwrap();
    }
    drop(db);
    run_with_a_limit("child_copies_what_does_not_fit", &path);
    assert_eq!(Database::open(&path).unwrap().count(), 400);
}
