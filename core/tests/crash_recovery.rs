use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use bson::{Document, doc};
use segmentum_core::{Database, DbError, HEADER_SIZE};
use tempfile::tempdir;

type State = BTreeMap<String, Document>;

fn state_of(db: &mut Database) -> State {
    let mut state = State::new();
    for id in db.list() {
        let d = db.find(&id).unwrap().unwrap();
        state.insert(id, d);
    }
    state
}

/// Builds a log with inserts, updates and deletes. Returns the logical state
/// and the file length after every operation (index 0 is the empty file).
fn build_log(path: &Path) -> Vec<(u64, State)> {
    let mut db = Database::open(path).unwrap();
    let mut points = vec![(0u64, State::new())];
    let mut mark = |db: &mut Database| {
        let len = fs::metadata(path).unwrap().len();
        points.push((len, state_of(db)));
    };

    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    mark(&mut db);
    db.insert(doc! { "_id": "b", "v": 2, "pad": "x".repeat(40) })
        .unwrap();
    mark(&mut db);
    db.update(doc! { "_id": "a", "v": 10 }).unwrap();
    mark(&mut db);
    assert!(db.delete("b").unwrap());
    mark(&mut db);
    db.insert(doc! { "_id": "c", "v": 3 }).unwrap();
    mark(&mut db);
    db.insert(doc! { "_id": "b", "v": 20 }).unwrap();
    mark(&mut db);
    assert!(db.delete("a").unwrap());
    mark(&mut db);
    points
}

fn expected_for_len(points: &[(u64, State)], len: u64) -> &State {
    &points.iter().rfind(|(l, _)| *l <= len).unwrap().1
}

#[test]
fn truncation_at_every_byte_recovers_last_complete_operation() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.sdb");
    let points = build_log(&src);
    let bytes = fs::read(&src).unwrap();

    for cut in 0..=bytes.len() {
        let path = dir.path().join(format!("cut-{cut}.sdb"));
        fs::write(&path, &bytes[..cut]).unwrap();

        let mut db = Database::open(&path)
            .unwrap_or_else(|e| panic!("open failed for file cut at {cut}: {e}"));
        let expected = expected_for_len(&points, cut as u64);
        assert_eq!(&state_of(&mut db), expected, "state after cut at {cut}");

        // The log must stay appendable and readable after recovery.
        db.insert(doc! { "_id": "after-crash", "v": 99 }).unwrap();
        drop(db);
        let mut db = Database::open(&path).unwrap();
        let mut want = expected.clone();
        want.insert("after-crash".into(), doc! { "_id": "after-crash", "v": 99 });
        assert_eq!(&state_of(&mut db), &want, "reopen after append, cut {cut}");
    }
}

#[test]
fn bad_frame_header_at_tail_is_discarded() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "keep", "v": 1 }).unwrap();
    }
    let good_len = fs::metadata(&path).unwrap().len();

    // A frame header claiming almost 4 GiB of payload, followed by a few stray bytes.
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 2, 3]);
    fs::write(&path, bytes).unwrap();

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.list(), vec!["keep".to_string()]);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
    db.insert(doc! { "_id": "next" }).unwrap();
    drop(db);
    assert_eq!(Database::open(&path).unwrap().count(), 2);
}

#[test]
fn garbage_in_final_complete_frame_is_discarded() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "keep", "v": 1 }).unwrap();
    }
    let good_len = fs::metadata(&path).unwrap().len();

    // A frame whose header is plausible and whose bytes are all there, but
    // whose content fails every checksum (e.g. zero-filled pages after power loss).
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 40 + 4]);
    fs::write(&path, bytes).unwrap();

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.list(), vec!["keep".to_string()]);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
    db.insert(doc! { "_id": "next" }).unwrap();
    drop(db);
    assert_eq!(Database::open(&path).unwrap().count(), 2);
}

#[test]
fn corruption_in_the_middle_is_reported_not_dropped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "first", "v": 1 }).unwrap();
        db.insert(doc! { "_id": "second", "v": 2 }).unwrap();
        db.insert(doc! { "_id": "third", "v": 3 }).unwrap();
    }
    let mut bytes = fs::read(&path).unwrap();
    // Wreck the operations of the first frame (keep its header valid).
    let first_payload =
        u32::from_le_bytes(bytes[HEADER_SIZE..HEADER_SIZE + 4].try_into().unwrap()) as usize;
    let body = HEADER_SIZE + 8;
    for b in &mut bytes[body..body + first_payload] {
        *b = 0xFF;
    }
    fs::write(&path, &bytes).unwrap();

    match Database::open(&path) {
        Err(DbError::CorruptedData { offset, .. }) => assert_eq!(offset, HEADER_SIZE as u64),
        Err(e) => panic!("expected CorruptedData, got {e}"),
        Ok(_) => panic!("open must not silently accept a corrupted middle record"),
    }
    // Nothing was truncated: the later frames are still on disk.
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn zero_filled_tail_is_discarded() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "keep", "v": 1 }).unwrap();
    }
    let good_len = fs::metadata(&path).unwrap().len();

    // File size was extended but the data never reached the disk.
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(&[0u8; 4096]);
    fs::write(&path, bytes).unwrap();

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.list(), vec!["keep".to_string()]);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
    db.insert(doc! { "_id": "next" }).unwrap();
    drop(db);
    assert_eq!(Database::open(&path).unwrap().count(), 2);
}

#[test]
fn unsynced_mode_still_persists_and_can_be_flushed_explicitly() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let mut db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for i in 0..100 {
            db.insert(doc! { "_id": format!("d{i}"), "v": i }).unwrap();
        }
        db.sync().unwrap();
    }
    assert_eq!(Database::open(&path).unwrap().count(), 100);
}

#[test]
fn second_open_of_the_same_file_is_refused_while_the_first_is_alive() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut first = Database::open(&path).unwrap();
    first.insert(doc! { "_id": "a" }).unwrap();

    match Database::open(&path) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => panic!("two writers on one log would corrupt it"),
    }

    drop(first);
    assert_eq!(Database::open(&path).unwrap().count(), 1);
}

#[test]
fn compaction_keeps_the_file_locked() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    db.compact().unwrap();
    assert!(Database::open(&path).is_err());
}
