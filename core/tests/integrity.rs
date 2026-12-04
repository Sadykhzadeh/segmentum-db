//! No silent wrong answers: every single-bit flip, every damaged byte and
//! every truncation point of a small database is applied to a copy of the
//! file, and the outcome has to be an error or a state the database really
//! passed through.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use common::{State, bytes_of, state_of};
use segmentum_core::{Database, DbError, HEADER_SIZE, ProblemKind, WriteBatch};
use tempfile::tempdir;

/// A file together with the commit history that produced it.
struct History {
    bytes: Vec<u8>,
    /// Offset where each frame ends; `ends[0]` is the end of the header.
    ends: Vec<u64>,
    /// `states[k]` is the state after the first `k` commits.
    states: Vec<State>,
}

impl History {
    /// Every document that was ever committed, by id.
    fn committed_documents(&self) -> BTreeSet<(String, Vec<u8>)> {
        self.states
            .iter()
            .flat_map(|s| s.iter().map(|(id, d)| (id.clone(), d.clone())))
            .collect()
    }
}

/// Runs `commits` against a fresh database and records the file length and
/// the state after each one.
fn record(
    dir: &Path,
    commits: impl FnOnce(&mut Database, &mut dyn FnMut(&mut Database)),
) -> History {
    let path = dir.join("source.sdb");
    let mut db = Database::open(&path).unwrap();
    let mut ends = vec![HEADER_SIZE as u64];
    let mut states = vec![State::new()];
    let mut mark = |db: &mut Database| {
        ends.push(fs::metadata(&path).unwrap().len());
        states.push(state_of(db));
    };
    commits(&mut db, &mut mark);
    drop(db);
    History {
        bytes: fs::read(&path).unwrap(),
        ends,
        states,
    }
}

/// Single writes, a multi-operation batch that updates and deletes, a second
/// batch that resurrects a deleted id, deletes and an update.
fn mixed_history(dir: &Path) -> History {
    record(dir, |db, mark| {
        db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
        mark(db);
        db.insert(doc! { "_id": "b", "v": 2, "pad": "x".repeat(40) })
            .unwrap();
        mark(db);

        let mut batch = WriteBatch::new();
        batch.insert(doc! { "_id": "c", "v": 3 }).unwrap();
        batch
            .insert(doc! { "_id": "d", "v": 4, "pad": "y".repeat(25) })
            .unwrap();
        batch.update(doc! { "_id": "a", "v": 10 });
        batch.delete("b");
        db.commit(batch).unwrap();
        mark(db);

        db.update(doc! { "_id": "c", "v": 30, "tag": "updated" })
            .unwrap();
        mark(db);
        assert!(db.delete("d").unwrap());
        mark(db);
        db.insert(doc! { "_id": "e", "v": 5 }).unwrap();
        mark(db);

        let mut batch = WriteBatch::new();
        batch
            .insert(doc! { "_id": "b", "v": 200, "again": true })
            .unwrap();
        batch.update(doc! { "_id": "e", "v": 50 });
        batch.delete("a");
        batch
            .insert(doc! { "_id": "f", "blob": "z".repeat(150) })
            .unwrap();
        db.commit(batch).unwrap();
        mark(db);

        assert!(db.delete("c").unwrap());
        mark(db);
        db.update(doc! { "_id": "f", "blob": "w".repeat(10) })
            .unwrap();
        mark(db);
    })
}

/// A database that was compacted, then written to once more.
fn compacted_history(dir: &Path) -> History {
    record(dir, |db, mark| {
        for i in 0..6 {
            db.insert(doc! { "_id": format!("k{i}"), "v": i }).unwrap();
        }
        db.update(doc! { "_id": "k1", "v": 100 }).unwrap();
        db.delete("k4").unwrap();
        db.compact().unwrap();
        // Everything so far is one frame now; record it as one commit.
        mark(db);
        db.insert(doc! { "_id": "after", "v": 1 }).unwrap();
        mark(db);
    })
}

fn write_copy(dir: &Path, bytes: &[u8]) -> PathBuf {
    let path = dir.join("copy.sdb");
    fs::write(&path, bytes).unwrap();
    path
}

/// The frame a byte offset belongs to, or `None` for the header.
fn frame_of(history: &History, offset: usize) -> Option<usize> {
    if offset < HEADER_SIZE {
        return None;
    }
    Some(history.ends.partition_point(|&end| end <= offset as u64) - 1)
}

#[derive(Default, Debug)]
struct Tally {
    errors: usize,
    recovered_prefix: usize,
}

/// Opens `bytes` as a database and checks the outcome against the history.
/// `frame` is the frame holding the damage (`None` for the header).
fn check_damaged(
    history: &History,
    bytes: &[u8],
    frame: Option<usize>,
    what: &str,
    tally: &mut Tally,
) {
    let dir = tempdir().unwrap();
    let path = write_copy(dir.path(), bytes);
    let last_frame = history.ends.len() - 2;
    let committed = history.committed_documents();

    match Database::open(&path) {
        Err(e) => {
            // The only acceptable failures are format and corruption errors.
            assert!(
                matches!(
                    e,
                    DbError::CorruptedData { .. }
                        | DbError::NotADatabase
                        | DbError::UnsupportedVersion { .. }
                        | DbError::UnsupportedFeatures { .. }
                ),
                "{what}: unexpected error {e}"
            );
            // A refused file is left exactly as it was.
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "{what}: a refused file changed"
            );
            tally.errors += 1;
        }
        Ok(mut db) => {
            let frame = frame.unwrap_or_else(|| panic!("{what}: a damaged header was accepted"));
            assert_eq!(
                frame, last_frame,
                "{what}: damage in frame {frame} of {last_frame} was silently cut off"
            );
            let state = state_of(&mut db);
            // Never invent, alter or resurrect: only really committed documents...
            for (id, doc) in &state {
                assert!(
                    committed.contains(&(id.clone(), doc.clone())),
                    "{what}: returned a document that was never committed ({id})"
                );
            }
            // ...and a state the database passed through: here exactly the
            // state before the damaged (last) frame.
            assert!(
                history.states.contains(&state),
                "{what}: not a prefix state"
            );
            assert_eq!(state, history.states[frame], "{what}: wrong prefix");
            assert_eq!(db.get_all_documents().unwrap().len(), state.len());

            // What was cut is reported and kept: the sidecar holds exactly the
            // bytes that were removed (unless they were all zero).
            let cut_from = history.ends[frame] as usize;
            let recovery = db
                .recovery()
                .unwrap_or_else(|| panic!("{what}: cut not reported"));
            assert_eq!(recovery.offset, history.ends[frame], "{what}");
            assert_eq!(
                recovery.bytes_cut as usize,
                bytes.len() - cut_from,
                "{what}"
            );
            let tail = &bytes[cut_from..];
            assert_eq!(recovery.all_zero, tail.iter().all(|&b| b == 0), "{what}");
            match &recovery.sidecar {
                Some(sidecar) => assert_eq!(fs::read(sidecar).unwrap(), tail, "{what}"),
                None => assert!(recovery.all_zero, "{what}"),
            }
            drop(db);

            // The file was cut at the damaged frame, verifies, and stays appendable.
            assert_eq!(
                fs::metadata(&path).unwrap().len(),
                history.ends[frame],
                "{what}"
            );
            assert!(Database::verify_file(&path).unwrap().is_clean(), "{what}");
            let mut db = Database::open(&path).unwrap();
            db.insert(doc! { "_id": "after-recovery" }).unwrap();
            drop(db);
            let mut db = Database::open(&path).unwrap();
            assert!(db.find("after-recovery").unwrap().is_some(), "{what}");
            tally.recovered_prefix += 1;
        }
    }
}

fn flip_every_bit(history: &History) -> Tally {
    let mut tally = Tally::default();
    for bit in 0..history.bytes.len() * 8 {
        let mut bytes = history.bytes.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        let frame = frame_of(history, bit / 8);
        check_damaged(history, &bytes, frame, &format!("bit {bit}"), &mut tally);
    }
    tally
}

fn overwrite_every_byte(history: &History) -> Tally {
    let mut tally = Tally::default();
    for at in 0..history.bytes.len() {
        for value in [0x00u8, 0xFF] {
            if history.bytes[at] == value {
                continue;
            }
            let mut bytes = history.bytes.clone();
            bytes[at] = value;
            let frame = frame_of(history, at);
            check_damaged(
                history,
                &bytes,
                frame,
                &format!("byte {at} set to {value:#04x}"),
                &mut tally,
            );
        }
    }
    tally
}

#[test]
fn every_single_bit_flip_is_an_error_or_a_lost_tail() {
    let dir = tempdir().unwrap();
    let history = mixed_history(dir.path());
    let total_bits = history.bytes.len() * 8;
    let tally = flip_every_bit(&history);
    println!(
        "mixed history: {} bytes, {} bit flips: {} refused, {} recovered a prefix",
        history.bytes.len(),
        total_bits,
        tally.errors,
        tally.recovered_prefix
    );
    assert_eq!(tally.errors + tally.recovered_prefix, total_bits);

    // Only a flip in the last frame may cost data; everything before it is
    // protected by the rule that a valid frame behind the damage means corruption.
    let last_start = history.ends[history.ends.len() - 2] as usize;
    let last_frame_bits = (history.bytes.len() - last_start) * 8;
    assert_eq!(tally.recovered_prefix, last_frame_bits);
}

#[test]
fn every_single_bit_flip_of_a_compacted_file_is_an_error_or_a_lost_tail() {
    let dir = tempdir().unwrap();
    let history = compacted_history(dir.path());
    let total_bits = history.bytes.len() * 8;
    let tally = flip_every_bit(&history);
    println!(
        "compacted history: {} bytes, {} bit flips: {} refused, {} recovered a prefix",
        history.bytes.len(),
        total_bits,
        tally.errors,
        tally.recovered_prefix
    );
    assert_eq!(tally.errors + tally.recovered_prefix, total_bits);
}

#[test]
fn every_damaged_byte_is_an_error_or_a_lost_tail() {
    let dir = tempdir().unwrap();
    let history = mixed_history(dir.path());
    let tally = overwrite_every_byte(&history);
    println!(
        "mixed history: {} byte overwrites: {} refused, {} recovered a prefix",
        tally.errors + tally.recovered_prefix,
        tally.errors,
        tally.recovered_prefix
    );
    assert!(tally.errors > 0 && tally.recovered_prefix > 0);
}

#[test]
fn truncation_at_every_length_keeps_exactly_the_complete_frames() {
    for build in [mixed_history, compacted_history] {
        let dir = tempdir().unwrap();
        let history = build(dir.path());
        let mut cuts = 0;

        for cut in 0..=history.bytes.len() {
            let work = tempdir().unwrap();
            let path = write_copy(work.path(), &history.bytes[..cut]);
            let mut db = Database::open(&path)
                .unwrap_or_else(|e| panic!("open failed for a file cut at {cut}: {e}"));

            // The state after the last frame that fits completely; a batch is
            // wholly there or wholly absent.
            let complete = history.ends.partition_point(|&end| end <= cut as u64);
            let complete = complete.saturating_sub(1);
            assert_eq!(state_of(&mut db), history.states[complete], "cut at {cut}");

            // A cut that removed bytes reports them, and the sidecar has them.
            let cut_from = history.ends[complete] as usize;
            if cut > cut_from && cut >= HEADER_SIZE {
                let recovery = db.recovery().expect("cut not reported");
                assert_eq!(recovery.offset, cut_from as u64, "cut at {cut}");
                assert_eq!(recovery.bytes_cut as usize, cut - cut_from, "cut at {cut}");
                let tail = &history.bytes[cut_from..cut];
                match &recovery.sidecar {
                    Some(sidecar) => assert_eq!(fs::read(sidecar).unwrap(), tail),
                    None => assert!(tail.iter().all(|&b| b == 0)),
                }
            } else {
                assert!(db.recovery().is_none(), "cut at {cut}");
            }
            drop(db);

            // The file is cut back to that frame, verifies, and stays appendable.
            let expected_len = history.ends[complete];
            assert_eq!(
                fs::metadata(&path).unwrap().len(),
                expected_len,
                "cut at {cut}"
            );
            assert!(
                Database::verify_file(&path).unwrap().is_clean(),
                "cut at {cut}"
            );
            let mut db = Database::open(&path).unwrap();
            db.insert(doc! { "_id": "after-crash" }).unwrap();
            drop(db);
            let mut db = Database::open(&path).unwrap();
            let mut want = history.states[complete].clone();
            want.insert(
                "after-crash".into(),
                bytes_of(&doc! { "_id": "after-crash" }),
            );
            assert_eq!(state_of(&mut db), want, "append after cut at {cut}");
            cuts += 1;
        }
        println!("truncation: {cuts} cut points exercised, none gave a wrong state");
        assert_eq!(cuts, history.bytes.len() + 1);
    }
}

#[test]
fn damage_in_the_middle_never_drops_later_commits() {
    // Damage every frame but the last, one at a time, with several kinds of
    // damage; open must refuse and name the frame.
    let dir = tempdir().unwrap();
    let history = mixed_history(dir.path());
    let frames = history.ends.len() - 1;
    let mut cases = 0;
    for frame in 0..frames - 1 {
        let start = history.ends[frame] as usize;
        let end = history.ends[frame + 1] as usize;
        for kind in 0..4 {
            let mut bytes = history.bytes.clone();
            match kind {
                0 => bytes[start..end].fill(0),
                1 => bytes[start..end].fill(0xFF),
                2 => bytes[start..start + 4].copy_from_slice(&u32::MAX.to_le_bytes()),
                _ => bytes[end - 1] ^= 0x80,
            }
            let work = tempdir().unwrap();
            let path = write_copy(work.path(), &bytes);
            match Database::open(&path) {
                Err(DbError::CorruptedData { offset, reason }) => {
                    assert_eq!(offset, start as u64, "frame {frame}, damage {kind}");
                    assert!(reason.contains("valid frame follows"), "{reason}");
                }
                Err(e) => panic!("frame {frame}, damage {kind}: unexpected error {e}"),
                Ok(_) => {
                    panic!("frame {frame}, damage {kind}: later commits were dropped silently")
                }
            }
            assert_eq!(fs::read(&path).unwrap(), bytes);
            let report = Database::verify_file(&path).unwrap();
            let problem = report.problem.unwrap();
            assert_eq!(problem.kind, ProblemKind::Corruption);
            assert_eq!(problem.offset, start as u64);
            cases += 1;
        }
    }
    assert_eq!(cases, (frames - 1) * 4);
}
