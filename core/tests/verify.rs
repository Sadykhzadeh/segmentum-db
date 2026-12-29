//! `Database::verify` and `Database::verify_file` on clean and damaged files.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use common::{TEST_ID, header_bytes};
use segmentum::{Database, DbError, HEADER_SIZE, IndexSpec, ProblemKind, VerifyReport, WriteBatch};
use tempfile::tempdir;

/// Builds a database with single writes, a batch, a delete and an update.
/// Returns the file path and the offset where each frame ends (the first
/// entry is the end of the header).
fn build(dir: &Path) -> (PathBuf, Vec<u64>) {
    let path = dir.join("db.sdb");
    let db = Database::open(&path).unwrap();
    let mut ends = vec![HEADER_SIZE as u64];
    let mut mark = || ends.push(db.info().unwrap().file_size_bytes);

    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    mark();
    let mut batch = WriteBatch::new();
    batch
        .insert(doc! { "_id": "b", "v": 2, "pad": "y".repeat(30) })
        .unwrap();
    batch.insert(doc! { "_id": "c", "v": 3 }).unwrap();
    batch.update(doc! { "_id": "a", "v": 10 });
    db.commit(batch).unwrap();
    mark();
    assert!(db.delete("c").unwrap());
    mark();
    db.update(doc! { "_id": "b", "v": 20 }).unwrap();
    mark();
    (path, ends)
}

#[test]
fn clean_file_reports_what_it_contains() {
    let dir = tempdir().unwrap();
    let (path, ends) = build(dir.path());
    let len = *ends.last().unwrap();

    let db = Database::open(&path).unwrap();
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!(report.format_version, 1);
    assert_eq!(report.file_size_bytes, len);
    assert_eq!(report.verified_bytes, len);
    assert_eq!(report.frames, 4);
    assert_eq!(report.operations, 6);
    assert_eq!((report.puts, report.deletes), (5, 1));
    assert_eq!(report.problem, None);
    drop(db);

    assert_eq!(Database::verify_file(&path).unwrap(), report);
}

#[test]
fn empty_database_verifies() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!(report.frames, 0);
    assert_eq!(report.verified_bytes, HEADER_SIZE as u64);
}

#[test]
fn verify_does_not_change_the_file() {
    let dir = tempdir().unwrap();
    let (path, _) = build(dir.path());
    let before = fs::read(&path).unwrap();

    let db = Database::open(&path).unwrap();
    db.verify().unwrap();
    db.verify().unwrap();
    drop(db);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn verify_stays_clean_through_writes_and_compaction() {
    let dir = tempdir().unwrap();
    let (path, _) = build(dir.path());
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "z" }).unwrap();
    assert!(db.verify().unwrap().is_clean());
    db.compact().unwrap();
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!(report.frames, 1);
    assert_eq!(report.deletes, 0);
    assert_eq!(report.puts as usize, db.count());
}

#[test]
fn torn_tail_is_reported_as_such_and_left_in_place() {
    let dir = tempdir().unwrap();
    let (path, ends) = build(dir.path());
    let bytes = fs::read(&path).unwrap();

    // Cut the last frame at several places.
    let last_start = ends[ends.len() - 2];
    for cut in [
        last_start + 1,
        last_start + 5,
        last_start + 9,
        bytes.len() as u64 - 1,
    ] {
        fs::write(&path, &bytes[..cut as usize]).unwrap();
        let report = Database::verify_file(&path).unwrap();
        let problem = report.problem.as_ref().expect("a torn tail is a problem");
        assert_eq!(problem.kind, ProblemKind::TornTail, "cut at {cut}");
        assert_eq!(problem.offset, last_start, "cut at {cut}");
        assert_eq!(report.verified_bytes, last_start);
        assert_eq!(report.frames, 3);
        assert!(!report.is_clean());
        // Nothing was repaired.
        assert_eq!(fs::read(&path).unwrap(), &bytes[..cut as usize]);
    }

    // Open, in contrast, cuts the file back to the last good frame.
    drop(Database::open(&path).unwrap());
    assert_eq!(fs::metadata(&path).unwrap().len(), last_start);
}

#[test]
fn zero_filled_tail_is_a_torn_tail() {
    let dir = tempdir().unwrap();
    let (path, ends) = build(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(&[0u8; 4096]);
    fs::write(&path, &bytes).unwrap();

    let report = Database::verify_file(&path).unwrap();
    let problem = report.problem.unwrap();
    assert_eq!(problem.kind, ProblemKind::TornTail);
    assert_eq!(problem.offset, *ends.last().unwrap());
    assert!(problem.reason.contains("4096"), "{}", problem.reason);
}

#[test]
fn damage_in_the_middle_is_corruption_and_names_the_offset() {
    let dir = tempdir().unwrap();
    let (path, ends) = build(dir.path());
    let good = fs::read(&path).unwrap();

    // One flipped bit inside each frame that is followed by other frames.
    for frame in 0..ends.len() - 2 {
        let start = ends[frame];
        let mut bytes = good.clone();
        bytes[start as usize + 12] ^= 0x04;
        fs::write(&path, &bytes).unwrap();

        let report = Database::verify_file(&path).unwrap();
        let problem = report.problem.as_ref().expect("damage must be found");
        assert_eq!(problem.kind, ProblemKind::Corruption, "frame {frame}");
        assert_eq!(problem.offset, start, "frame {frame}");
        assert_eq!(report.verified_bytes, start);
        assert_eq!(report.frames as usize, frame);
        assert!(
            problem
                .reason
                .contains(&format!("offset {}", ends[frame + 1])),
            "{}",
            problem.reason
        );

        // Open refuses the same file and leaves it alone.
        match Database::open(&path) {
            Err(DbError::CorruptedData { offset, .. }) => assert_eq!(offset, start),
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => panic!("open accepted a file with damage in the middle"),
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn damaged_length_field_is_still_found_by_the_search_for_later_frames() {
    let dir = tempdir().unwrap();
    let (path, ends) = build(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    // Make the first frame claim a payload length far beyond the file.
    let at = ends[0] as usize;
    bytes[at..at + 4].copy_from_slice(&0x0010_0000u32.to_le_bytes());
    fs::write(&path, &bytes).unwrap();

    let problem = Database::verify_file(&path).unwrap().problem.unwrap();
    assert_eq!(problem.kind, ProblemKind::Corruption);
    assert_eq!(problem.offset, ends[0]);
    assert!(Database::open(&path).is_err());
}

#[test]
fn damaged_header_is_reported_at_offset_zero() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");

    let cases: Vec<Vec<u8>> = vec![
        {
            let mut h = header_bytes(1, 0, TEST_ID, [0; 4]).to_vec();
            h[31] ^= 1;
            h
        },
        header_bytes(2, 0, TEST_ID, [0; 4]).to_vec(),
        header_bytes(1, 4, TEST_ID, [0; 4]).to_vec(),
        b"not a database at all, not even close".to_vec(),
    ];
    // A header cut short is not here: it is an interrupted creation that `open`
    // finishes, and `verify_file` says so (see `header.rs`).
    for bytes in cases {
        fs::write(&path, &bytes).unwrap();
        let report = Database::verify_file(&path).unwrap();
        let problem = report.problem.expect("a bad header is a problem");
        assert_eq!(problem.offset, 0);
        assert_eq!(problem.kind, ProblemKind::Corruption);
        assert_eq!(report.format_version, 0);
        assert_eq!(report.verified_bytes, 0);
        assert_eq!(report.frames, 0);
    }
}

#[test]
fn verify_file_refuses_a_file_that_is_open_for_writing() {
    let dir = tempdir().unwrap();
    let (path, _) = build(dir.path());
    let _db = Database::open(&path).unwrap();
    match Database::verify_file(&path) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
        Err(e) => panic!("unexpected error {e}"),
        Ok(_) => panic!("verify_file must not read a file that a writer holds"),
    }
}

/// A path that cannot name a database file is refused as `open` refuses it,
/// with the same kind of error, where opening a directory or a path that ends
/// in a separator gave whatever the operating system said.
#[test]
fn verify_file_refuses_what_is_no_file_name_as_open_does() {
    use std::io::ErrorKind;
    let dir = tempdir().unwrap();
    let (path, _) = build(dir.path());
    let mut with_separator = path.clone().into_os_string();
    with_separator.push(std::path::MAIN_SEPARATOR_STR);
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();

    for (bad, kind) in [
        (folder, ErrorKind::IsADirectory),
        (PathBuf::from(with_separator), ErrorKind::InvalidInput),
        (PathBuf::new(), ErrorKind::InvalidInput),
        (
            dir.path().join("missing").join("a.sdb"),
            ErrorKind::NotFound,
        ),
    ] {
        for result in [
            Database::open_read_only(&bad).map(drop),
            Database::verify_file(&bad).map(drop),
        ] {
            match result {
                Err(DbError::Io(e)) => assert_eq!(e.kind(), kind, "{}: {e}", bad.display()),
                other => panic!("{}: expected {kind:?}, got {other:?}", bad.display()),
            }
        }
    }
}

#[test]
fn verify_file_on_a_missing_path_is_an_io_error() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("nope.sdb");
    assert!(matches!(
        Database::verify_file(&missing),
        Err(DbError::Io(_))
    ));
    assert!(!missing.exists(), "verify_file must not create the file");
}

#[test]
fn report_type_is_comparable_and_cloneable() {
    let dir = tempdir().unwrap();
    let (path, _) = build(dir.path());
    let a: VerifyReport = Database::verify_file(&path).unwrap();
    assert_eq!(a.clone(), a);
}

fn definitions_of(path: &Path) -> PathBuf {
    path.with_file_name("db.sdb.secondary")
}

fn problem_with_the_definitions(report: &VerifyReport) -> &str {
    assert!(!report.is_clean(), "{report:?}");
    let problem = report.problem.as_ref().unwrap();
    assert_eq!(problem.kind, ProblemKind::IndexDefinitions, "{report:?}");
    &problem.reason
}

/// A damaged file of index definitions keeps the database from opening, so
/// verification cannot call it clean.
#[test]
fn damaged_index_definitions_are_a_problem() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    assert!(db.verify().unwrap().is_clean());
    let good = fs::read(definitions_of(&path)).unwrap();
    let mut bad = good.clone();
    bad[10] ^= 1;

    fs::write(definitions_of(&path), &bad).unwrap();
    let report = db.verify().unwrap();
    assert!(problem_with_the_definitions(&report).contains("db.sdb.secondary"));
    drop(db);
    let report = Database::verify_file(&path).unwrap();
    assert!(problem_with_the_definitions(&report).contains("db.sdb.secondary"));
    assert_eq!(report.puts, 1, "the log is reported all the same");
    assert!(Database::open(&path).is_err());

    fs::write(definitions_of(&path), &good).unwrap();
    assert!(Database::verify_file(&path).unwrap().is_clean());
    assert_eq!(Database::open(&path).unwrap().indexes().len(), 1);
}

/// So does a definition that is whole and does not fit the documents: that of
/// a unique index beside a log in which two documents share a value.
#[test]
fn definitions_that_the_documents_break_are_a_problem() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "n": 2 }).unwrap();
    db.create_index("u", IndexSpec::field("n").unique())
        .unwrap();
    let definitions = fs::read(definitions_of(&path)).unwrap();
    assert!(db.drop_index("u").unwrap());
    db.checkpoint().unwrap();
    db.update(doc! { "_id": "b", "n": 1 }).unwrap();
    drop(db);
    fs::write(definitions_of(&path), definitions).unwrap();

    let report = Database::verify_file(&path).unwrap();
    let reason = problem_with_the_definitions(&report);
    assert!(reason.contains("the documents break it"), "{reason}");
    let error = Database::open(&path).map(drop).unwrap_err();
    assert_eq!(error.to_string(), reason);

    // Damage in the log comes first.
    let mut log = fs::read(&path).unwrap();
    let end = log.len();
    log[end - 1] ^= 1;
    fs::write(&path, log).unwrap();
    let problem = Database::verify_file(&path).unwrap().problem.unwrap();
    assert_eq!(problem.kind, ProblemKind::TornTail);
}
