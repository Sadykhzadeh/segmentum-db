//! The file header: what a new database starts with and what open refuses.

mod common;

use std::fs;
use std::path::Path;

use bson::doc;
use common::{TEST_ID, header_bytes, id_in_file, state_of};
use segmentum::{Database, DbError, FORMAT_VERSION, HEADER_SIZE};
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
    let db = Database::open(&path).unwrap();
    let id = db.database_id();
    drop(db);

    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len(), HEADER_SIZE);
    // Everything but the random id is fixed, and the id is the one reported.
    assert_eq!(bytes, header_bytes(1, 0, id, [0; 4]));
    assert_eq!(id_in_file(&path), id);
    assert_ne!(id, 0);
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

    let db = Database::open(&path).unwrap();
    let id = db.database_id();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    drop(db);

    assert_eq!(
        &fs::read(&path).unwrap()[..HEADER_SIZE],
        &header_bytes(1, 0, id, [0; 4])
    );
    assert_eq!(Database::open(&path).unwrap().list(), vec!["a".to_string()]);
}

#[test]
fn reopening_keeps_the_header() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());
    let before = fs::read(&path).unwrap();
    drop(Database::open(&path).unwrap());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn text_file_is_not_a_database() {
    let err = assert_refused(b"This is a plain text file, definitely longer than the header.\n");
    assert!(matches!(err, DbError::NotADatabase), "{err}");
    assert!(err.to_string().contains("0.1"), "{err}");
}

#[test]
fn wrong_signature_with_a_valid_looking_rest_is_refused() {
    let mut header = header_bytes(1, 0, TEST_ID, [0; 4]);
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
        let err = assert_refused(&header_bytes(version, 0, TEST_ID, [0; 4]));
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
        let err = assert_refused(&header_bytes(1, flags, TEST_ID, [0; 4]));
        match err {
            DbError::UnsupportedFeatures { flags: found } => assert_eq!(found, flags),
            other => panic!("flags {flags:#x}: unexpected error {other}"),
        }
    }
}

#[test]
fn damaged_header_checksum_is_corruption() {
    let mut header = header_bytes(1, 0, TEST_ID, [0; 4]);
    header[HEADER_SIZE - 1] ^= 0x01;
    let err = assert_refused(&header);
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("checksum"), "{err}");

    // Damage to a covered field (here a reserved byte, checksum left as it was).
    let mut header = header_bytes(1, 0, TEST_ID, [0; 4]);
    header[20] = 0x55;
    let err = assert_refused(&header);
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
}

#[test]
fn nonzero_reserved_bytes_with_a_valid_checksum_are_refused() {
    let mut reserved = [0u8; 4];
    reserved[2] = 1;
    let err = assert_refused(&header_bytes(1, 0, TEST_ID, reserved));
    assert!(
        matches!(err, DbError::CorruptedData { offset: 0, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("reserved"), "{err}");
}

#[test]
fn file_shorter_than_the_header_is_refused_unless_it_is_a_torn_creation() {
    let good = header_bytes(1, 0, TEST_ID, [0; 4]);
    for len in 1..HEADER_SIZE {
        // The last byte of a cut-off header that lies in the id could be
        // anything, so such a file is a torn creation whatever it says.
        if (16..24).contains(&(len - 1)) {
            continue;
        }
        // Not the start of a real header: refused and left alone.
        let mut other = good[..len].to_vec();
        other[len - 1] ^= 0xFF;
        let err = assert_refused(&other);
        assert!(matches!(err, DbError::NotADatabase), "length {len}: {err}");
    }
}

#[test]
fn interrupted_header_write_is_completed_on_open() {
    let good = header_bytes(1, 0, TEST_ID, [0; 4]);
    for len in 1..HEADER_SIZE {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, &good[..len]).unwrap();

        let mut db = Database::open(&path).unwrap();
        assert!(state_of(&mut db).is_empty());
        db.insert(doc! { "_id": "a" }).unwrap();
        drop(db);

        // The header is written again whole, with a new id.
        let bytes = fs::read(&path).unwrap();
        let id = id_in_file(&path);
        assert_eq!(
            &bytes[..HEADER_SIZE],
            &header_bytes(1, 0, id, [0; 4])[..],
            "header at length {len}"
        );
        assert_eq!(Database::open(&path).unwrap().count(), 1);
    }
}

#[test]
fn a_header_cut_off_inside_the_id_is_a_torn_creation_whatever_the_id_bytes_say() {
    let good = header_bytes(1, 0, TEST_ID, [0; 4]);
    for len in 17..=24 {
        let mut cut = good[..len].to_vec();
        cut[len - 1] ^= 0xFF;
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, &cut).unwrap();
        let db = Database::open(&path).unwrap();
        assert_eq!(db.count(), 0, "length {len}");
        assert_ne!(db.database_id(), 0);
    }
}

#[test]
fn every_new_database_gets_its_own_id() {
    let dir = tempdir().unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for i in 0..200 {
        let db = Database::open(dir.path().join(format!("db-{i}.sdb"))).unwrap();
        ids.insert(db.database_id());
    }
    assert_eq!(ids.len(), 200);
}

#[test]
fn the_id_survives_appends_and_reopening() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    let id = db.database_id();
    for i in 0..20 {
        db.insert(doc! { "_id": format!("k{i}") }).unwrap();
    }
    assert!(db.delete("k3").unwrap());
    assert_eq!(db.database_id(), id);
    drop(db);
    assert_eq!(id_in_file(&path), id);

    assert_eq!(Database::verify_file(&path).unwrap().database_id, Some(id));
    let db = Database::open(&path).unwrap();
    assert_eq!(db.database_id(), id);
    assert_eq!(db.verify().unwrap().database_id, Some(id));
}

#[test]
fn compaction_gives_the_file_a_new_id_each_time() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.update(doc! { "_id": "a", "v": 2 }).unwrap();

    let mut seen = vec![db.database_id()];
    for _ in 0..5 {
        db.compact().unwrap();
        let id = db.database_id();
        assert!(!seen.contains(&id), "compaction kept or repeated an id");
        assert_eq!(db.verify().unwrap().database_id, Some(id));
        seen.push(id);
        // Appends after a compaction keep the new id.
        db.update(doc! { "_id": "a", "v": 3 }).unwrap();
        assert_eq!(db.database_id(), id);
    }
    drop(db);
    assert_eq!(id_in_file(&path), *seen.last().unwrap());
    assert_eq!(
        Database::open(&path).unwrap().database_id(),
        *seen.last().unwrap()
    );
}

#[test]
fn a_copy_of_the_file_has_the_same_id_and_a_diverged_copy_is_still_recognisable() {
    // The id says which file a side file was made for; a byte-for-byte copy is
    // the same file until one of them is compacted.
    let dir = tempdir().unwrap();
    let a = dir.path().join("a.sdb");
    let db = Database::open(&a).unwrap();
    db.insert(doc! { "_id": "x" }).unwrap();
    drop(db);
    let b = dir.path().join("b.sdb");
    fs::copy(&a, &b).unwrap();
    let (da, db_) = (Database::open(&a).unwrap(), Database::open(&b).unwrap());
    assert_eq!(da.database_id(), db_.database_id());
    da.compact().unwrap();
    assert_ne!(da.database_id(), db_.database_id());
}

#[test]
fn header_without_any_frames_opens_as_an_empty_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fs::write(&path, header_bytes(1, 0, TEST_ID, [0; 4])).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 0);
}

#[test]
fn a_zero_filled_file_no_longer_than_the_header_is_an_interrupted_creation() {
    for len in 1..=HEADER_SIZE {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, vec![0u8; len]).unwrap();

        let mut db = Database::open(&path).unwrap();
        assert!(state_of(&mut db).is_empty(), "length {len}");
        assert!(db.recovery().is_none(), "length {len}");
        db.insert(doc! { "_id": "a" }).unwrap();
        let id = db.database_id();
        drop(db);

        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            &bytes[..HEADER_SIZE],
            &header_bytes(1, 0, id, [0; 4])[..],
            "length {len}"
        );
        assert_ne!(id, 0);
        assert_eq!(Database::open(&path).unwrap().count(), 1, "length {len}");
    }
}

#[test]
fn every_other_short_file_is_still_refused() {
    // Zeros with one byte that is not zero, at every position and length: not
    // a header prefix either (the signature does not match).
    for len in 1..=HEADER_SIZE {
        for at in 0..len {
            let mut bytes = vec![0u8; len];
            bytes[at] = 1;
            let err = assert_refused(&bytes);
            assert!(matches!(err, DbError::NotADatabase), "{len}/{at}: {err}");
        }
    }
    // More than a header's worth of zeros is not an interrupted creation.
    for len in [HEADER_SIZE + 1, 64, 4096] {
        let err = assert_refused(&vec![0u8; len]);
        assert!(matches!(err, DbError::NotADatabase), "length {len}: {err}");
    }
}

#[test]
fn a_zeroed_header_in_front_of_data_is_refused_and_the_file_is_left_alone() {
    // The zero-file rule is for files with nothing in them: a file that has
    // frames behind a zeroed header holds data that must not be overwritten.
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    drop(db);
    let mut bytes = fs::read(&path).unwrap();
    bytes[..HEADER_SIZE].fill(0);
    let err = assert_refused(&bytes);
    assert!(matches!(err, DbError::NotADatabase), "{err}");
}

/// What `open` would finish, `verify_file` reports as the interrupted creation
/// it is (a torn tail at offset 0), not as damage that `open` refuses; what
/// `open` refuses stays corruption.
#[test]
fn verify_file_agrees_with_open_about_short_files() {
    use segmentum::ProblemKind;
    let good = header_bytes(1, 0, TEST_ID, [0; 4]);
    let mut accepted: Vec<Vec<u8>> = (0..HEADER_SIZE).map(|len| good[..len].to_vec()).collect();
    accepted.extend((1..=HEADER_SIZE).map(|len| vec![0u8; len]));
    let mut refused = vec![b"x".to_vec(), vec![0, 0, 1], vec![1u8; HEADER_SIZE]];
    refused.push({
        let mut other = good[..10].to_vec();
        other[9] ^= 0xFF;
        other
    });
    for (bytes, accepts) in accepted
        .iter()
        .map(|b| (b, true))
        .chain(refused.iter().map(|b| (b, false)))
    {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        fs::write(&path, bytes).unwrap();
        let report = Database::verify_file(&path).unwrap();
        let problem = report.problem.as_ref().expect("a problem");
        let what = format!("{} bytes {:?}", bytes.len(), &bytes[..bytes.len().min(4)]);
        assert_eq!(problem.offset, 0, "{what}");
        assert!(!report.is_clean(), "{what}");
        let expected = if accepts {
            ProblemKind::TornTail
        } else {
            ProblemKind::Corruption
        };
        assert_eq!(problem.kind, expected, "{what}: {}", problem.reason);
        assert_eq!(fs::read(&path).unwrap(), *bytes, "verify changed the file");
        assert_eq!(Database::open(&path).is_ok(), accepts, "{what}");
    }
}
