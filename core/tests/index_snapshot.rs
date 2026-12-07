//! The index snapshot side file: what it holds, when it is used, and that no
//! way of getting it wrong changes what the database returns.
//!
//! The format is implemented a second time here, from FORMAT.md alone (a log
//! parser and a snapshot encoder), so that the library is checked against the
//! specification and not only against itself.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use common::{State, state_of};
use crc32c::crc32c;
use segmentum_core::{
    Database, DbError, HEADER_SIZE, OpenReport, Options, SnapshotStatus, WriteBatch,
};
use tempfile::{TempDir, tempdir};

// ---- the specification, implemented independently ----

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// What a snapshot of a log has to say, read off the log's bytes.
#[derive(Clone, Debug)]
struct Snap {
    id: u64,
    covered: u64,
    last_frame_start: u64,
    anchor: u32,
    /// Key, offset of the put operation, document length.
    entries: Vec<(String, u64, u32)>,
}

/// Parses a log file that is known to be clean and describes it.
fn parse_log(bytes: &[u8]) -> Snap {
    let mut entries: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    let mut pos = HEADER_SIZE;
    let mut last_frame_start = 0;
    let mut anchor = le32(bytes, 28);
    while pos < bytes.len() {
        let payload = le32(bytes, pos) as usize;
        let count = le32(bytes, pos + 4);
        let total = 12 + payload + 4;
        let mut p = pos + 12;
        for _ in 0..count {
            let kind = bytes[p];
            let key_len = u16::from_le_bytes([bytes[p + 1], bytes[p + 2]]) as usize;
            let key = String::from_utf8(bytes[p + 3..p + 3 + key_len].to_vec()).unwrap();
            let after_key = p + 3 + key_len;
            if kind == 1 {
                let doc_len = le32(bytes, after_key);
                entries.insert(key, (p as u64, doc_len));
                p = after_key + 4 + doc_len as usize + 4;
            } else {
                assert_eq!(kind, 2);
                entries.remove(&key);
                p = after_key + 4;
            }
        }
        assert_eq!(p, pos + total - 4, "operations must fill the frame");
        anchor = le32(bytes, pos + total - 4);
        last_frame_start = pos as u64;
        pos += total;
    }
    Snap {
        id: le64(bytes, 16),
        covered: bytes.len() as u64,
        last_frame_start,
        anchor,
        entries: entries.into_iter().map(|(k, (o, s))| (k, o, s)).collect(),
    }
}

impl Snap {
    /// The bytes FORMAT.md says this snapshot has.
    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'S', b'E', b'X', 0x0D, 0x0A, 0x1A, 0x00]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&self.id.to_le_bytes());
        out.extend_from_slice(&self.covered.to_le_bytes());
        out.extend_from_slice(&self.last_frame_start.to_le_bytes());
        out.extend_from_slice(&self.anchor.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(out.len(), 56);
        for (key, offset, size) in &self.entries {
            out.extend_from_slice(&(key.len() as u16).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }
}

// ---- helpers ----

const DB: &str = "db.sdb";

fn snapshot_of(dir: &Path) -> PathBuf {
    dir.join("db.sdb.index")
}

/// A log with inserts, updates, deletes and batches in it, in `dir`.
fn build(dir: &Path, docs: usize) {
    let db = Database::open(dir.join(DB)).unwrap();
    db.set_sync_on_write(false);
    for i in 0..docs {
        db.insert(doc! { "_id": format!("k{i:04}"), "v": i as i64, "pad": "x".repeat(i % 40) })
            .unwrap();
    }
    for i in (0..docs).step_by(3) {
        db.update(doc! { "_id": format!("k{i:04}"), "v": -(i as i64) })
            .unwrap();
    }
    for i in (0..docs).step_by(7) {
        assert!(db.delete(&format!("k{i:04}")).unwrap());
    }
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "batch-a", "v": 1 }).unwrap();
    batch.insert(doc! { "_id": "batch-b", "v": 2 }).unwrap();
    batch.delete("k0001");
    db.commit(batch).unwrap();
    db.close().unwrap();
}

/// Copies the database files of `src` (not the lock file) to a new directory.
fn copy_files(src: &Path) -> TempDir {
    let dir = tempdir().unwrap();
    for name in [DB, "db.sdb.index"] {
        if src.join(name).exists() {
            fs::copy(src.join(name), dir.path().join(name)).unwrap();
        }
    }
    dir
}

/// Everything a user can observe of a database, for comparing two ways of
/// opening the same files.
#[derive(Debug, PartialEq)]
struct Observed {
    id: u64,
    ids: Vec<String>,
    state: State,
    scan: Vec<(String, Vec<u8>)>,
    info: (usize, u64, u64),
    verify_clean: bool,
}

fn observe(db: &mut Database) -> Observed {
    let info = db.info().unwrap();
    Observed {
        id: db.database_id(),
        ids: db.ids(),
        state: state_of(db),
        scan: db
            .scan_prefix("")
            .map(|item| {
                let (id, doc) = item.unwrap();
                (id, doc.to_vec().unwrap())
            })
            .collect(),
        info: (
            info.document_count,
            info.file_size_bytes,
            info.estimated_compacted_size,
        ),
        verify_clean: db.verify().unwrap().is_clean(),
    }
}

/// Opens a copy of the files in `src` the default way and the full-walk way
/// and checks that the two are identical in everything observable. Returns how
/// the default open went.
fn same_as_full_walk(src: &Path) -> OpenReport {
    let dir = copy_files(src);
    let mut a = Database::open(dir.path().join(DB)).unwrap();
    let report = a.open_report().clone();
    let observed = observe(&mut a);
    drop(a);
    let dir2 = copy_files(src);
    let mut b = Database::open_with(dir2.path().join(DB), Options::new().full_walk(true)).unwrap();
    assert!(b.open_report().snapshot_offset.is_none());
    assert_eq!(observed, observe(&mut b));
    report
}

fn data_bytes(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(DB)).unwrap()
}

// ---- tests ----

#[test]
fn close_writes_a_snapshot_that_matches_the_specification_byte_for_byte() {
    let dir = tempdir().unwrap();
    build(dir.path(), 60);
    let expected = parse_log(&data_bytes(dir.path())).to_bytes();
    assert_eq!(fs::read(snapshot_of(dir.path())).unwrap(), expected);

    let report = same_as_full_walk(dir.path());
    assert_eq!(
        report.snapshot_offset,
        Some(data_bytes(dir.path()).len() as u64)
    );
    assert_eq!(report.frames_replayed, 0);
    assert_eq!(report.bytes_replayed, 0);
    assert!(report.snapshot_entries > 40);
    assert!(report.snapshot_ignored.is_none());
}

#[test]
fn a_snapshot_written_by_hand_from_the_specification_is_used() {
    let dir = tempdir().unwrap();
    build(dir.path(), 30);
    fs::remove_file(snapshot_of(dir.path())).unwrap();
    // No snapshot: a full walk, all frames.
    let report = same_as_full_walk(dir.path());
    assert!(report.snapshot_offset.is_none() && report.snapshot_ignored.is_none());
    assert!(report.frames_replayed > 30);

    fs::write(
        snapshot_of(dir.path()),
        parse_log(&data_bytes(dir.path())).to_bytes(),
    )
    .unwrap();
    let report = same_as_full_walk(dir.path());
    assert!(report.snapshot_offset.is_some(), "{report:?}");
    assert_eq!(report.frames_replayed, 0);
}

#[test]
fn only_the_frames_after_the_snapshot_are_read() {
    let dir = tempdir().unwrap();
    build(dir.path(), 40);
    let covered = data_bytes(dir.path()).len() as u64;
    // More commits after the snapshot: inserts, an update and a delete.
    let db = Database::open(dir.path().join(DB)).unwrap();
    db.set_sync_on_write(false);
    db.insert(doc! { "_id": "late-1" }).unwrap();
    db.insert(doc! { "_id": "late-2" }).unwrap();
    db.update(doc! { "_id": "late-1", "v": 2 }).unwrap();
    assert!(db.delete("k0002").unwrap());
    // Dropping a database that has grown so little writes no snapshot, so
    // the one from `close` above is the newest.
    drop(db);
    assert_eq!(
        fs::read(snapshot_of(dir.path())).unwrap().len(),
        parse_log(&data_bytes(dir.path())[..covered as usize])
            .to_bytes()
            .len()
    );
    let report = same_as_full_walk(dir.path());
    assert_eq!(report.snapshot_offset, Some(covered));
    assert_eq!(report.frames_replayed, 4);
    assert_eq!(
        report.bytes_replayed,
        data_bytes(dir.path()).len() as u64 - covered
    );
}

#[test]
fn a_torn_tail_after_the_snapshot_is_cut_exactly_as_without_one() {
    let dir = tempdir().unwrap();
    build(dir.path(), 25);
    let covered = data_bytes(dir.path()).len();
    {
        let db = Database::open(dir.path().join(DB)).unwrap();
        db.insert(doc! { "_id": "tail" }).unwrap();
    }
    let all = data_bytes(dir.path());
    let full = all.len();
    for cut in covered..=full {
        let work = tempdir().unwrap();
        fs::write(work.path().join(DB), &all[..cut]).unwrap();
        fs::copy(snapshot_of(dir.path()), snapshot_of(work.path())).unwrap();
        let report = same_as_full_walk(work.path());
        assert_eq!(report.snapshot_offset, Some(covered as u64), "cut {cut}");
        // Both ways of opening cut the same bytes: nothing of "tail" survives
        // unless it is whole.
        let db = Database::open(work.path().join(DB)).unwrap();
        assert_eq!(db.find("tail").unwrap().is_some(), cut == full, "cut {cut}");
    }
}

#[test]
fn every_bit_flip_and_every_truncation_of_the_snapshot_gives_the_same_database() {
    let dir = tempdir().unwrap();
    build(dir.path(), 12);
    let good = fs::read(snapshot_of(dir.path())).unwrap();
    let (expected, _) = {
        let mut db =
            Database::open_with(dir.path().join(DB), Options::new().full_walk(true)).unwrap();
        (observe(&mut db), ())
    };

    let work = tempdir().unwrap();
    fs::copy(dir.path().join(DB), work.path().join(DB)).unwrap();
    let mut tried = 0;
    let mut check = |bytes: &[u8], what: &str| {
        fs::write(snapshot_of(work.path()), bytes).unwrap();
        let mut db = Database::open(work.path().join(DB)).unwrap();
        let report = db.open_report().clone();
        assert!(
            report.snapshot_offset.is_none(),
            "{what}: a damaged snapshot was used"
        );
        assert!(report.snapshot_ignored.is_some(), "{what}");
        assert!(report.frames_replayed > 0, "{what}");
        assert_eq!(observe(&mut db), expected, "{what}");
        tried += 1;
    };
    for bit in 0..good.len() * 8 {
        let mut bad = good.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        check(&bad, &format!("bit {bit}"));
    }
    for len in 0..good.len() {
        // A zero-length file is a snapshot that was created and never written.
        check(&good[..len], &format!("length {len}"));
    }
    let mut longer = good.clone();
    longer.extend_from_slice(b"trailing bytes");
    check(&longer, "trailing bytes");
    println!("{tried} damaged snapshots, none changed the database");
    assert_eq!(tried, good.len() * 9 + 1);
}

#[test]
fn snapshots_that_do_not_belong_to_this_log_state_are_ignored() {
    let dir = tempdir().unwrap();
    build(dir.path(), 30);
    let good_log = data_bytes(dir.path());
    let good = parse_log(&good_log);

    let ignored = |snap: &[u8], log: &[u8], why: &str| {
        let work = tempdir().unwrap();
        fs::write(work.path().join(DB), log).unwrap();
        fs::write(snapshot_of(work.path()), snap).unwrap();
        let report = same_as_full_walk(work.path());
        assert!(
            report.snapshot_offset.is_none(),
            "{why}: the snapshot was used"
        );
        let reason = report.snapshot_ignored.clone().unwrap_or_default();
        assert!(!reason.is_empty(), "{why}: no reason given");
        // And verify says so too, without calling it damage.
        let report = Database::verify_file(work.path().join(DB)).unwrap();
        assert!(report.is_clean(), "{why}");
        assert!(
            matches!(report.snapshot, SnapshotStatus::Ignored { .. }),
            "{why}: {:?}",
            report.snapshot
        );
        reason
    };

    // From before a compaction (same keys, other offsets, other id).
    let other = tempdir().unwrap();
    fs::copy(dir.path().join(DB), other.path().join(DB)).unwrap();
    {
        let db = Database::open(other.path().join(DB)).unwrap();
        db.compact().unwrap();
        db.close().unwrap();
    }
    let compacted = data_bytes(other.path());
    let r = ignored(
        &good.to_bytes(),
        &compacted,
        "snapshot from before a compaction",
    );
    assert!(r.contains("another database"), "{r}");

    // And the other way round: the snapshot of the compacted file with the old log.
    let r = ignored(
        &fs::read(snapshot_of(other.path())).unwrap(),
        &good_log,
        "snapshot of the compacted file with the log from before",
    );
    assert!(r.contains("another database"), "{r}");

    // From another database altogether.
    let foreign = tempdir().unwrap();
    build(foreign.path(), 30);
    ignored(
        &fs::read(snapshot_of(foreign.path())).unwrap(),
        &good_log,
        "snapshot of another database",
    );

    // From a later state of the same file: the file was cut back to an earlier
    // frame boundary after the snapshot was taken.
    let mut bounds = vec![];
    let mut pos = HEADER_SIZE;
    while pos < good_log.len() {
        bounds.push(pos);
        pos += 12 + le32(&good_log, pos) as usize + 4;
    }
    let earlier = bounds[bounds.len() / 2];
    let r = ignored(&good.to_bytes(), &good_log[..earlier], "file cut back");
    assert!(r.contains("covers more"), "{r}");

    // ...and then grew again with different frames, past the old covered end.
    let regrown = tempdir().unwrap();
    fs::write(regrown.path().join(DB), &good_log[..earlier]).unwrap();
    {
        let db = Database::open(regrown.path().join(DB)).unwrap();
        db.set_sync_on_write(false);
        let mut i = 0;
        while data_bytes_len_open(&db, regrown.path()) <= good_log.len() as u64 {
            db.insert(doc! { "_id": format!("other-{i}"), "pad": "y".repeat(20) })
                .unwrap();
            i += 1;
        }
    }
    ignored(
        &good.to_bytes(),
        &data_bytes(regrown.path()),
        "file grew again with other frames",
    );

    // Covered end past the end of the file, and at every offset that is not a
    // frame boundary, with every checksum right.
    let mut past = good.clone();
    past.covered = good_log.len() as u64 + 100;
    ignored(&past.to_bytes(), &good_log, "covered end past the file");
    let mut tried = 0;
    for covered in HEADER_SIZE as u64 + 1..good_log.len() as u64 {
        if bounds.contains(&(covered as usize)) {
            continue;
        }
        // Describe the log as if it ended here: the entries that fit, the
        // anchor and start of the last frame of the real log.
        let mut shifted = good.clone();
        shifted.covered = covered;
        shifted
            .entries
            .retain(|(k, o, s)| *o + 11 + k.len() as u64 + *s as u64 <= covered);
        tried += 1;
        if tried % 5 != 0 {
            continue; // every fifth offset is enough to keep the run short
        }
        let r = ignored(
            &shifted.to_bytes(),
            &good_log,
            &format!("covered {covered}"),
        );
        assert!(!r.is_empty());
    }

    // A wrong anchor, a wrong last frame start, a covered end that is a
    // boundary but not where the last frame ends.
    let mut wrong = good.clone();
    wrong.anchor ^= 1;
    ignored(&wrong.to_bytes(), &good_log, "wrong anchor");
    let mut wrong = good.clone();
    wrong.last_frame_start = bounds[bounds.len() - 2] as u64;
    ignored(&wrong.to_bytes(), &good_log, "wrong last frame");
    let mut wrong = good.clone();
    wrong.covered = bounds[bounds.len() - 1] as u64;
    ignored(
        &wrong.to_bytes(),
        &good_log,
        "boundary but not the last frame's end",
    );

    // Structurally broken in ways the checksum cannot catch (it is computed
    // over whatever was written).
    let mut unsorted = good.clone();
    unsorted.entries.swap(0, 1);
    ignored(&unsorted.to_bytes(), &good_log, "keys out of order");
    let mut dup = good.clone();
    dup.entries[1] = dup.entries[0].clone();
    ignored(&dup.to_bytes(), &good_log, "duplicate key");
    let mut outside = good.clone();
    outside.entries[0].1 = good_log.len() as u64;
    ignored(&outside.to_bytes(), &good_log, "entry outside the log");
    let mut zero = good.clone();
    zero.entries[0].0 = String::new();
    ignored(&zero.to_bytes(), &good_log, "empty key");
}

fn data_bytes_len_open(db: &Database, dir: &Path) -> u64 {
    let _ = db;
    fs::metadata(dir.join(DB)).unwrap().len()
}

#[test]
fn a_snapshot_that_agrees_with_nothing_is_reported_by_verify_and_never_returns_wrong_bytes() {
    let dir = tempdir().unwrap();
    build(dir.path(), 30);
    let log = data_bytes(dir.path());
    let mut lie = parse_log(&log);
    // Valid in every checksum and every structural rule, but "k0004" points at
    // the record of another key.
    let other = lie.entries.iter().find(|e| e.0 == "k0010").unwrap().clone();
    let at = lie.entries.iter().position(|e| e.0 == "k0004").unwrap();
    lie.entries[at].1 = other.1;
    lie.entries[at].2 = other.2;
    fs::write(snapshot_of(dir.path()), lie.to_bytes()).unwrap();

    // Open cannot know: it uses the snapshot...
    let work = copy_files(dir.path());
    let db = Database::open(work.path().join(DB)).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    // ...but the record does not match the key it is looked up under, so the
    // lookup is an error and not another document's bytes.
    assert!(matches!(
        db.find("k0004"),
        Err(DbError::CorruptedData { .. })
    ));
    assert!(db.find("k0005").unwrap().is_some());
    // verify walks everything and says that the snapshot lies.
    let report = db.verify().unwrap();
    assert!(report.is_clean(), "the data itself is fine");
    match report.snapshot {
        SnapshotStatus::Disagrees { reason } => assert!(reason.contains("k0004"), "{reason}"),
        other => panic!("unexpected {other:?}"),
    }
    drop(db);
    // The snapshot is also not an excuse to skip verification for the CLI path.
    let report = Database::verify_file(dir.path().join(DB)).unwrap();
    assert!(matches!(report.snapshot, SnapshotStatus::Disagrees { .. }));
}

#[test]
fn verify_reports_the_snapshot_state() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(DB);
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    assert_eq!(db.verify().unwrap().snapshot, SnapshotStatus::Absent);
    db.checkpoint().unwrap();
    let len = db.verify().unwrap().file_size_bytes;
    assert_eq!(
        db.verify().unwrap().snapshot,
        SnapshotStatus::Agrees {
            covered_offset: len,
            entries: 1
        }
    );
    // A commit after the checkpoint: the snapshot is older than the log, which
    // is normal and still agrees at the offset it covers.
    db.insert(doc! { "_id": "b" }).unwrap();
    let report = db.verify().unwrap();
    assert_eq!(
        report.snapshot,
        SnapshotStatus::Agrees {
            covered_offset: len,
            entries: 1
        }
    );
    // A compaction replaces the snapshot with one for the new file.
    db.compact().unwrap();
    let report = db.verify().unwrap();
    assert!(
        matches!(report.snapshot, SnapshotStatus::Agrees { entries: 2, .. }),
        "{report:?}"
    );
    // A snapshot that is a plain text file.
    fs::write(snapshot_of(dir.path()), b"not a snapshot").unwrap();
    assert!(matches!(
        db.verify().unwrap().snapshot,
        SnapshotStatus::Ignored { .. }
    ));
    // The state of an empty log.
    let empty = tempdir().unwrap();
    let db = Database::open(empty.path().join(DB)).unwrap();
    db.checkpoint().unwrap();
    assert_eq!(
        db.verify().unwrap().snapshot,
        SnapshotStatus::Agrees {
            covered_offset: HEADER_SIZE as u64,
            entries: 0
        }
    );
    let report = same_as_full_walk(empty.path());
    assert_eq!(report.snapshot_offset, Some(HEADER_SIZE as u64));
}

#[test]
fn compaction_writes_the_snapshot_of_the_new_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(DB);
    let db = Database::open(&path).unwrap();
    for i in 0..50 {
        db.insert(doc! { "_id": format!("k{i}"), "v": i }).unwrap();
    }
    for i in 0..25 {
        db.delete(&format!("k{i}")).unwrap();
    }
    db.checkpoint().unwrap();
    let old = fs::read(snapshot_of(dir.path())).unwrap();
    db.compact().unwrap();
    let new = fs::read(snapshot_of(dir.path())).unwrap();
    assert_ne!(old, new);
    let id = db.database_id();
    drop(db);
    let log = data_bytes(dir.path());
    assert_eq!(new, parse_log(&log).to_bytes());
    assert_eq!(parse_log(&log).id, id);
    let report = same_as_full_walk(dir.path());
    assert_eq!(report.snapshot_offset, Some(log.len() as u64));
}

#[test]
fn drop_and_the_threshold_decide_when_a_snapshot_is_written() {
    let big = "z".repeat(900);
    // A small log is not worth a snapshot when the database is dropped.
    let dir = tempdir().unwrap();
    {
        let db = Database::open(dir.path().join(DB)).unwrap();
        db.insert(doc! { "_id": "a" }).unwrap();
    }
    assert!(!snapshot_of(dir.path()).exists());

    // A log that has grown by 64 KiB since the last snapshot is.
    {
        let db = Database::open(dir.path().join(DB)).unwrap();
        db.set_checkpoint_every_bytes(None);
        for i in 0..100 {
            db.insert(doc! { "_id": format!("big-{i}"), "pad": &big })
                .unwrap();
        }
    }
    assert!(snapshot_of(dir.path()).exists());
    let report = same_as_full_walk(dir.path());
    assert!(report.snapshot_offset.is_some());

    // Automatic snapshots: off, then on with a small threshold.
    let dir = tempdir().unwrap();
    let off = Options::new().checkpoint_every_bytes(None);
    let db = Database::open_with(dir.path().join(DB), off).unwrap();
    for i in 0..100 {
        db.insert(doc! { "_id": format!("k{i}"), "pad": &big })
            .unwrap();
    }
    assert!(!snapshot_of(dir.path()).exists(), "off means off");
    db.set_checkpoint_every_bytes(Some(20_000));
    let mut seen_at = None;
    for i in 100..130 {
        db.insert(doc! { "_id": format!("k{i}"), "pad": &big })
            .unwrap();
        if seen_at.is_none() && snapshot_of(dir.path()).exists() {
            seen_at = Some(i);
        }
    }
    let first = seen_at.expect("no automatic snapshot");
    assert!(first <= 125, "first snapshot after commit {first}");
    // It was kept up to date: the log never got more than the threshold ahead
    // of the newest snapshot by much.
    let work = copy_files(dir.path());
    let reopened = Database::open(work.path().join(DB)).unwrap();
    let report = reopened.open_report();
    assert!(report.snapshot_offset.is_some());
    assert!(report.bytes_replayed < 30_000, "{report:?}");
}

#[test]
fn close_leaves_a_current_snapshot_alone() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join(DB)).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    db.close().unwrap();
    // Closing twice is not possible (close takes the database); closing a
    // database that already has a current snapshot is a no-op.
    let db = Database::open(dir.path().join(DB)).unwrap();
    let before = fs::read(snapshot_of(dir.path())).unwrap();
    db.close().unwrap();
    assert_eq!(fs::read(snapshot_of(dir.path())).unwrap(), before);
}

#[test]
fn a_database_with_a_snapshot_is_the_same_database_after_every_kind_of_history() {
    // Many small histories, each checked with a snapshot at every commit
    // boundary in turn.
    let mut rng = common::Rng::new(99);
    for round in 0..6 {
        let dir = tempdir().unwrap();
        let path = dir.path().join(DB);
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        db.set_checkpoint_every_bytes(None);
        let mut snapshots: Vec<(Vec<u8>, usize)> = Vec::new();
        for step in 0..60 {
            let id = format!("id-{}", rng.below(12));
            match rng.below(4) {
                0 | 1 => {
                    let _ = db.insert(doc! { "_id": &id, "n": step as i64 });
                }
                2 => {
                    let _ = db.update(doc! { "_id": &id, "n": -(step as i64) });
                }
                _ => {
                    let _ = db.delete(&id);
                }
            }
            if step % 7 == 0 {
                db.checkpoint().unwrap();
                snapshots.push((fs::read(snapshot_of(dir.path())).unwrap(), step));
            }
        }
        let log_len = db.verify().unwrap().file_size_bytes;
        drop(db);
        // Every snapshot taken along the way, applied to the final log.
        let log = data_bytes(dir.path());
        assert_eq!(log.len() as u64, log_len);
        for (bytes, step) in snapshots {
            let work = tempdir().unwrap();
            fs::write(work.path().join(DB), &log).unwrap();
            fs::write(snapshot_of(work.path()), &bytes).unwrap();
            let report = same_as_full_walk(work.path());
            assert!(
                report.snapshot_offset.is_some(),
                "round {round}, snapshot of step {step}: {report:?}"
            );
        }
    }
}
