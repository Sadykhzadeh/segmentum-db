//! What `open` does with the bytes it cuts off the end of a file: it keeps
//! them in a sidecar file and says what happened through `Database::recovery`.

use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use segmentum::{Database, DbError};
use tempfile::tempdir;

fn sidecar_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(".torn");
    path.with_file_name(name)
}

/// A database with two committed documents; returns the file length.
fn committed(path: &Path) -> u64 {
    let db = Database::open(path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
    drop(db);
    fs::metadata(path).unwrap().len()
}

fn append(path: &Path, tail: &[u8]) {
    let mut bytes = fs::read(path).unwrap();
    bytes.extend_from_slice(tail);
    fs::write(path, bytes).unwrap();
}

#[test]
fn a_clean_open_reports_nothing_and_writes_no_sidecar() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);

    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_none());
    assert!(!sidecar_of(&path).exists());
}

#[test]
fn a_new_database_reports_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_none());
    assert!(!sidecar_of(&path).exists());
}

#[test]
fn a_torn_tail_is_kept_in_a_sidecar_byte_for_byte() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let good_len = committed(&path);

    // The start of a frame header that promises more than the file holds.
    let mut tail = Vec::new();
    tail.extend_from_slice(&40u32.to_le_bytes());
    tail.extend_from_slice(&1u32.to_le_bytes());
    tail.extend_from_slice(&[1, 1, 0, b'z', 9, 9, 9]);
    append(&path, &tail);

    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 2);
    let recovery = db.recovery().expect("a cut must be reported");
    assert_eq!(recovery.offset, good_len);
    assert_eq!(recovery.bytes_cut, tail.len() as u64);
    assert!(!recovery.all_zero);
    assert_eq!(
        recovery.sidecar.as_deref(),
        Some(sidecar_of(&path).as_path())
    );
    assert_eq!(fs::read(sidecar_of(&path)).unwrap(), tail);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
    drop(db);

    // The second open has nothing left to cut, and the sidecar stays.
    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_none());
    assert_eq!(fs::read(sidecar_of(&path)).unwrap(), tail);
}

#[test]
fn a_complete_frame_that_fails_its_checksum_is_kept_whole() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);

    // Flip a bit in the last frame: it can no longer be told from a torn write.
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 6;
    bytes[last] ^= 0x10;
    fs::write(&path, &bytes).unwrap();
    let verdict = Database::verify_file(&path).unwrap();
    let cut_at = verdict.problem.unwrap().offset;

    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 1, "the damaged last frame is not applied");
    let recovery = db.recovery().unwrap();
    assert_eq!(recovery.offset, cut_at);
    assert_eq!(recovery.bytes_cut, bytes.len() as u64 - cut_at);
    assert_eq!(
        fs::read(sidecar_of(&path)).unwrap(),
        &bytes[cut_at as usize..]
    );
}

#[test]
fn a_zero_tail_is_cut_without_a_sidecar() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let good_len = committed(&path);
    append(&path, &[0u8; 4096]);

    let db = Database::open(&path).unwrap();
    let recovery = db.recovery().expect("a cut must be reported");
    assert_eq!(recovery.offset, good_len);
    assert_eq!(recovery.bytes_cut, 4096);
    assert!(recovery.all_zero);
    assert!(recovery.sidecar.is_none());
    assert!(!sidecar_of(&path).exists());
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
}

#[test]
fn a_tail_with_one_nonzero_byte_among_zeros_is_kept() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);
    // Longer than one read buffer of the copy, with the single nonzero byte
    // at the very end.
    let mut tail = vec![0u8; 600_000];
    *tail.last_mut().unwrap() = 7;
    append(&path, &tail);

    let db = Database::open(&path).unwrap();
    let recovery = db.recovery().unwrap();
    assert!(!recovery.all_zero);
    assert_eq!(recovery.bytes_cut, tail.len() as u64);
    assert_eq!(fs::read(sidecar_of(&path)).unwrap(), tail);
}

#[test]
fn an_older_sidecar_is_replaced() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);
    fs::write(sidecar_of(&path), vec![0xEE; 5000]).unwrap();
    append(&path, &[7, 7, 7]);

    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_some());
    assert_eq!(fs::read(sidecar_of(&path)).unwrap(), vec![7, 7, 7]);
}

#[test]
fn if_the_sidecar_cannot_be_written_open_fails_and_cuts_nothing() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);
    append(&path, &[7, 7, 7]);
    let before = fs::read(&path).unwrap();

    // A directory where the sidecar belongs makes creating it fail.
    fs::create_dir(sidecar_of(&path)).unwrap();
    match Database::open(&path) {
        Err(DbError::Io(_)) => {}
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => panic!("the tail was cut although it could not be saved"),
    }
    assert_eq!(
        fs::read(&path).unwrap(),
        before,
        "the file must be untouched"
    );

    // Once the sidecar can be written the same file opens and keeps the bytes.
    fs::remove_dir(sidecar_of(&path)).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.recovery().unwrap().bytes_cut, 3);
    assert_eq!(fs::read(sidecar_of(&path)).unwrap(), vec![7, 7, 7]);
}

#[test]
fn damage_in_the_middle_still_refuses_and_writes_no_sidecar() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);
    let mut bytes = fs::read(&path).unwrap();
    bytes[40] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();

    assert!(matches!(
        Database::open(&path),
        Err(DbError::CorruptedData { .. })
    ));
    assert!(!sidecar_of(&path).exists());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

/// The temporary files of a compaction, a snapshot or a change of the index
/// definitions that a crash cut short go away at the next open for writing, and
/// only then: not when the database is only read, and not when it does not open
/// and a leftover may be the better copy.
#[test]
fn temporary_files_of_a_crash_are_removed_by_the_next_writer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    committed(&path);
    let leftovers = ["compact", "index.tmp", "secondary.tmp"]
        .map(|name| dir.path().join(format!("db.sdb.{name}")));
    for file in &leftovers {
        fs::write(file, "half of something").unwrap();
    }
    let there = |what: &str, expected: bool| {
        for file in &leftovers {
            assert_eq!(file.exists(), expected, "{what}: {}", file.display());
        }
    };
    drop(Database::open_read_only(&path).unwrap());
    there("after a reader", true);

    let good = fs::read(&path).unwrap();
    let mut bad = good.clone();
    bad[0] ^= 1;
    fs::write(&path, bad).unwrap();
    assert!(Database::open(&path).is_err());
    there("after an open that failed", true);

    fs::write(&path, good).unwrap();
    // Files of the user's, and of a backup to this name, are left alone.
    let others = ["partial", "bak"].map(|name| dir.path().join(format!("db.sdb.{name}")));
    for file in &others {
        fs::write(file, "mine").unwrap();
    }
    drop(Database::open(&path).unwrap());
    there("after a writer", false);
    assert!(others.iter().all(|file| file.exists()));

    // A database that somebody gave such a name has a lock file.
    let named = dir.path().join("db.sdb.compact");
    fs::copy(&path, &named).unwrap();
    drop(Database::open(&named).unwrap());
    drop(Database::open(&path).unwrap());
    assert!(named.exists());
}
