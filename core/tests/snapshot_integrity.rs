//! The exhaustive damage tests of `integrity.rs`, run with an index snapshot
//! next to the log.
//!
//! With a snapshot, open no longer reads the part of the log the snapshot
//! covers, so a flipped bit there can now go unnoticed at open. What must
//! still hold: no read ever returns wrong bytes (a damaged record is a
//! checksum error), no commit is invented, and `verify` finds the damage.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use bson::doc;
use common::{State, state_of};
use segmentum_core::{Database, DbError, HEADER_SIZE, ProblemKind, WriteBatch};
use tempfile::tempdir;

struct History {
    log: Vec<u8>,
    snapshot: Vec<u8>,
    /// The state after each commit, the first being empty.
    states: Vec<State>,
}

fn build(dir: &Path) -> History {
    let path = dir.join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    let mut states = vec![State::new()];
    let mut mark = |db: &mut Database| states.push(state_of(db));

    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    mark(&mut db);
    db.insert(doc! { "_id": "b", "v": 2, "pad": "x".repeat(40) })
        .unwrap();
    mark(&mut db);
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "c", "v": 3 }).unwrap();
    batch
        .insert(doc! { "_id": "d", "v": 4, "pad": "y".repeat(25) })
        .unwrap();
    batch.update(doc! { "_id": "a", "v": 10 });
    batch.delete("b");
    db.commit(batch).unwrap();
    mark(&mut db);
    db.update(doc! { "_id": "c", "v": 30, "tag": "updated" })
        .unwrap();
    mark(&mut db);
    assert!(db.delete("d").unwrap());
    mark(&mut db);
    db.insert(doc! { "_id": "e", "v": 5 }).unwrap();
    mark(&mut db);
    let mut batch = WriteBatch::new();
    batch
        .insert(doc! { "_id": "b", "v": 200, "again": true })
        .unwrap();
    batch.update(doc! { "_id": "e", "v": 50 });
    batch
        .insert(doc! { "_id": "f", "blob": "z".repeat(150) })
        .unwrap();
    db.commit(batch).unwrap();
    mark(&mut db);
    db.close().unwrap();
    History {
        log: fs::read(&path).unwrap(),
        snapshot: fs::read(dir.join("db.sdb.index")).unwrap(),
        states,
    }
}

fn open_pair(log: &[u8], snapshot: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fs::write(&path, log).unwrap();
    fs::write(dir.path().join("db.sdb.index"), snapshot).unwrap();
    (dir, path)
}

#[test]
fn every_bit_flip_with_a_snapshot_present_is_an_error_a_lost_tail_or_a_detected_record() {
    let dir = tempdir().unwrap();
    let h = build(dir.path());
    let final_state = h.states.last().unwrap().clone();
    let committed: BTreeSet<(String, Vec<u8>)> = h
        .states
        .iter()
        .flat_map(|s| s.iter().map(|(k, v)| (k.clone(), v.clone())))
        .collect();

    let (mut refused, mut cut, mut via_snapshot, mut record_errors, mut silent) = (0, 0, 0, 0, 0);
    for bit in 0..h.log.len() * 8 {
        let mut log = h.log.clone();
        log[bit / 8] ^= 1 << (bit % 8);
        let (_dir, path) = open_pair(&log, &h.snapshot);
        let what = format!("bit {bit}");
        let mut db = match Database::open(&path) {
            Err(e) => {
                assert!(
                    matches!(
                        e,
                        DbError::CorruptedData { .. }
                            | DbError::NotADatabase
                            | DbError::UnsupportedVersion { .. }
                            | DbError::UnsupportedFeatures { .. }
                    ),
                    "{what}: {e}"
                );
                assert_eq!(
                    fs::read(&path).unwrap(),
                    log,
                    "{what}: a refused file changed"
                );
                refused += 1;
                continue;
            }
            Ok(db) => db,
        };
        assert!(
            bit / 8 >= HEADER_SIZE,
            "{what}: a damaged header was accepted"
        );

        if db.open_report().snapshot_offset.is_none() {
            // The snapshot was not used (the last frame is part of what it
            // checks, and so is the id): this is the old behaviour. The state
            // is one the database really had.
            let state = state_of(&mut db);
            assert!(
                h.states.contains(&state),
                "{what}: not a state it passed through"
            );
            cut += 1;
            continue;
        }

        // The snapshot was used, so the covered log was not read. Everything
        // the index says exists is there, and every read is right or an error.
        via_snapshot += 1;
        assert_eq!(
            db.ids(),
            final_state.keys().cloned().collect::<Vec<_>>(),
            "{what}"
        );
        let mut damaged_records = 0;
        for id in db.ids() {
            match db.find(&id) {
                Ok(Some(doc)) => {
                    let bytes = doc.to_vec().unwrap();
                    assert_eq!(&bytes, &final_state[&id], "{what}: wrong bytes for {id}");
                    assert!(committed.contains(&(id.clone(), bytes)), "{what}");
                }
                Ok(None) => panic!("{what}: {id} is listed but not found"),
                Err(DbError::CorruptedData { .. }) => damaged_records += 1,
                Err(e) => panic!("{what}: {id}: {e}"),
            }
        }
        for item in db.scan_prefix("") {
            match item {
                Ok((id, doc)) => assert_eq!(doc.to_vec().unwrap(), final_state[&id], "{what}"),
                Err(DbError::CorruptedData { .. }) => {}
                Err(e) => panic!("{what}: {e}"),
            }
        }
        record_errors += damaged_records;
        if damaged_records == 0 {
            silent += 1;
        }

        // verify always walks everything, so it always sees the damage.
        let report = db.verify().unwrap();
        let problem = report
            .problem
            .unwrap_or_else(|| panic!("{what}: verify found nothing wrong"));
        assert!(matches!(
            problem.kind,
            ProblemKind::Corruption | ProblemKind::TornTail
        ));

        // Compaction copies only records that verify: it either refuses or
        // produces the right database.
        if via_snapshot % 4 == 0 {
            match db.compact() {
                Ok(()) => assert_eq!(state_of(&mut db), final_state, "{what}: compaction"),
                Err(DbError::CorruptedData { .. }) => {}
                Err(e) => panic!("{what}: compaction: {e}"),
            }
        }
    }
    println!(
        "{} bit flips with a snapshot: {refused} refused, {cut} opened without the snapshot, \
         {via_snapshot} opened through it ({record_errors} damaged records reported by find, \
         {silent} flips in no live record)",
        h.log.len() * 8
    );
    assert!(refused > 0 && cut > 0 && via_snapshot > 0 && record_errors > 0);
    assert_eq!(refused + cut + via_snapshot, h.log.len() * 8);
}

#[test]
fn every_truncation_with_a_snapshot_present_opens_as_without_one() {
    let dir = tempdir().unwrap();
    let h = build(dir.path());
    for len in 0..=h.log.len() {
        let (_d1, with) = open_pair(&h.log[..len], &h.snapshot);
        let dir2 = tempdir().unwrap();
        let without = dir2.path().join("db.sdb");
        fs::write(&without, &h.log[..len]).unwrap();

        let a = Database::open(&with);
        let b = Database::open(&without);
        match (a, b) {
            (Ok(mut a), Ok(mut b)) => {
                assert_eq!(state_of(&mut a), state_of(&mut b), "length {len}");
                assert_eq!(
                    a.recovery().map(|r| (r.offset, r.bytes_cut)),
                    b.recovery().map(|r| (r.offset, r.bytes_cut)),
                    "length {len}"
                );
                // Only the complete file can use the snapshot.
                assert_eq!(
                    a.open_report().snapshot_offset.is_some(),
                    len == h.log.len(),
                    "length {len}"
                );
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "length {len}"),
            (a, b) => panic!("length {len}: {:?} against {:?}", a.err(), b.err()),
        }
    }
}
