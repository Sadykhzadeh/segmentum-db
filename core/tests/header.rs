//! The file header: what a new database starts with and what open refuses.

mod common;

use std::fs;
use std::path::Path;

use bson::doc;
use common::{header_bytes, state_of};
use segmentum_core::{Database, DbError, FORMAT_VERSION, HEADER_SIZE};
use tempfile::tempdir;

fn open_err(path: &Path) -> DbError {
    match Database::open(path) {
        Err(e) => e,
        Ok(_) => panic!("open unexpectedly succeeded"),
    }
}

/// Opens a file that must be refused and checks that open neither changed
/// it nor kept it locked.
fn assert_refused(bytes: &[u8]) -> DbError {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fs::write(&path, bytes).unwrap();
    let err = open_err(&path);
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "a refused file must not change"
    );
    // The lock is released: the same error again, not WouldBlock.
    assert_eq!(open_err(&path).to_string(), err.to_string());
    err
}

#[test]
fn new_database_starts_with_the_documented_header() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());

    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len(), HEADER_SIZE);
    assert_eq!(bytes, header_bytes(1, 0, [0; 12]));
    assert_eq!(FORMAT_VERSION, 1);
    // The signature has a byte with the high bit set and a zero byte.
    assert!(bytes[..8].iter().any(|&b| b >= 0x80));
    assert!(bytes[..8].contains(&0));
}

#[test]
fn zero_length_file_becomes_a_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fs::write(&path, b"").unwrap();

    let mut db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    drop(db);

    assert_eq!(
        &fs::read(&path).unwrap()[..HEADER_SIZE],
        &header_bytes(1, 0, [0; 12])
    );
    assert_eq!(Database::open(&path).unwrap().list(), vec!["a".to_string()]);
}

#[test]
fn reopening_keeps_the_header() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());
    drop(Database::open(&path).unwrap());
    assert_eq!(fs::read(&path).unwrap(), header_bytes(1, 0, [0; 12]));
}

#[test]
fn text_file_is_not_a_database() {
    let err = assert_refused(b"This is a plain text file, definitely longer than the header.\n");
    assert!(matches!(err, DbError::NotADatabase), "{err}");
    assert!(err.to_string().contains("0.1"), "{err}");
}

#[test]
fn wrong_signature_with_a_valid_looking_rest_is_refused() {
    let mut header = header_bytes(1, 0, [0; 12]);
    header[1] = b'X';
    let err = assert_refused(&header);
    assert!(matches!(err, DbError::NotADatabase), "{err}");
}

#[test]
fn file_from_version_0_1_is_refused_with_a_clear_message() {
    // Format 0.1: a u32 length followed by that many bytes of BSON, repeated.
    let mut old = Vec::new();
    for i in 0..3 {
        let bson = doc! { "_id": format!("doc-{i}"), "padding": "x".repeat(20) }
            .to_vec()
            .unwrap();
        old.extend_from_slice(&(bson.len() as u32).to_le_bytes());
        old.extend_from_slice(&bson);
    }
    assert!(old.len() > HEADER_SIZE);
    let err = assert_refused(&old);
    assert!(matches!(err, DbError::NotADatabase), "{err}");
    assert!(err.to_string().contains("version 0.1"), "{err}");

    // A tiny old file is shorter than the header and is refused all the same.
    let bson = doc! { "_id": "a" }.to_vec().unwrap();
    let mut tiny = (bson.len() as u32).to_le_bytes().to_vec();
    tiny.extend_from_slice(&bson);
    assert!(tiny.len() < HEADER_SIZE);
    let err = assert_refused(&tiny);
    assert!(matches!(err, DbError::NotADatabase), "{err}");
}

#[test]
fn newer_and_older_version_numbers_are_refused() {
    for version in [0u32, 2, 3, u32::MAX] {
        let err = assert_refused(&header_bytes(version, 0, [0; 12]));
        match err {
            DbError::UnsupportedVersion { found, supported } => {
                assert_eq!(found, version);
                assert_eq!(supported, 1);
            }
            other => panic!("version {version}: unexpected error {other}"),
        }
    }
}

#[test]
fn unknown_feature_flags_are_refused() {
    for flags in [1u32, 2, 0x8000_0000, 0xFFFF_FFFF] {
        let err = assert_refused(&header_bytes(1, flags, [0; 12]));
        match err {
            DbError::UnsupportedFeatures { flags: found } => assert_eq!(found, flags),
            other => panic!("flags {flags:#x}: unexpected error {other}"),
        }
    }
}

#[test]
fn damaged_header_checksum_is_corruption() {
    let mut header = header_bytes(1, 0, [0; 12]);
    header[HEADER_SIZE - 1] ^= 0x01;
    let err = assert_refused(&header);
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("checksum"), "{err}");

    // Damage to a covered field (here a reserved byte, checksum left as it was).
    let mut header = header_bytes(1, 0, [0; 12]);
    header[20] = 0x55;
    let err = assert_refused(&header);
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
}

#[test]
fn nonzero_reserved_bytes_with_a_valid_checksum_are_refused() {
    let mut reserved = [0u8; 12];
    reserved[5] = 1;
    let err = assert_refused(&header_bytes(1, 0, reserved));
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("reserved"), "{err}");
}

#[test]
fn file_shorter_than_the_header_is_refused_unless_it_is_a_torn_creation() {
    let good = header_bytes(1, 0, [0; 12]);
    for len in 1..HEADER_SIZE {
        // Not the start of a real header: refused and left alone.
        let mut other = good[..len].to_vec();
        other[len - 1] ^= 0xFF;
        let err = assert_refused(&other);
        assert!(matches!(err, DbError::NotADatabase), "length {len}: {err}");
    }
}

#[test]
fn interrupted_header_write_is_completed_on_open() {
    let good = header_bytes(1, 0, [0; 12]);
    for len in 1..HEADER_SIZE {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, &good[..len]).unwrap();

        let mut db = Database::open(&path).unwrap();
        assert!(state_of(&mut db).is_empty());
        db.insert(doc! { "_id": "a" }).unwrap();
        drop(db);

        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..HEADER_SIZE], &good[..], "header at length {len}");
        assert_eq!(Database::open(&path).unwrap().count(), 1);
    }
}

#[test]
fn header_without_any_frames_opens_as_an_empty_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fs::write(&path, header_bytes(1, 0, [0; 12])).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 0);
}
