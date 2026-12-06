//! The recovery search has a time bound: opening or verifying any file takes
//! time linear in its size, however the file was built.
//!
//! Each test builds a file made to make a naive search quadratic, in the
//! sense that deciding whether an offset starts a frame costs time
//! proportional to what the offset claims, and checks that open and
//! `verify_file` finish within a stated time. The sizes are chosen so that an
//! implementation that verifies every plausible candidate in full would need
//! hours, not seconds: the 16 MiB files below have half a million candidates
//! that each claim to run for megabytes.

mod common;

use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bson::doc;
use common::{TEST_ID, header_bytes};
use crc32c::crc32c;
use segmentum_core::{Database, DbError, HEADER_SIZE, ProblemKind};
use tempfile::tempdir;

const MIB: usize = 1024 * 1024;

/// A frame header (payload length, operation count, header CRC) the way the
/// format specifies it, built here independently of the library.
fn frame_header(payload: u32, count: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0..4].copy_from_slice(&payload.to_le_bytes());
    h[4..8].copy_from_slice(&count.to_le_bytes());
    let crc = crc32c(&h[..8]);
    h[8..12].copy_from_slice(&crc.to_le_bytes());
    h
}

fn database_header() -> [u8; HEADER_SIZE] {
    header_bytes(1, 0, TEST_ID, [0; 4])
}

/// Runs `f` on its own thread and fails the test if it takes longer than
/// `limit`. A search that is quadratic never returns, so the test must not
/// wait for it.
fn within<T: Send + 'static>(
    limit: Duration,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let start = Instant::now();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    let out = rx
        .recv_timeout(limit)
        .unwrap_or_else(|_| panic!("{what} took longer than {limit:?}"));
    println!("{what}: {:?} (bound {limit:?})", start.elapsed());
    out
}

/// Opens and verifies `bytes` as a database file and checks that both finish
/// within `limit`, that open refuses the file without changing it, and that
/// `verify_file` calls it corruption. Returns the open error.
fn refused_within(limit: Duration, name: &str, bytes: Vec<u8>) -> DbError {
    let dir = tempdir().unwrap();
    let path = dir.path().join("crafted.sdb");
    fs::write(&path, &bytes).unwrap();

    let open_path = path.clone();
    let err = within(limit, &format!("{name}: open"), move || {
        Database::open(&open_path).err()
    })
    .unwrap_or_else(|| panic!("{name}: open accepted a crafted file"));
    assert!(
        matches!(err, DbError::CorruptedData { .. }),
        "{name}: unexpected error {err}"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes, "{name}: file was changed");
    assert!(!dir.path().join("crafted.sdb.torn").exists());

    let verify_path = path.clone();
    let report = within(limit, &format!("{name}: verify_file"), move || {
        Database::verify_file(&verify_path).unwrap()
    });
    let problem = report.problem.expect("verify found nothing wrong");
    assert_eq!(problem.kind, ProblemKind::Corruption, "{name}");
    err
}

/// `HEADER_SIZE` bytes of database header followed by `body` repeated to fill
/// `total` bytes.
fn file_of(total: usize, pattern: impl Fn(usize, &mut [u8])) -> Vec<u8> {
    let mut bytes = vec![0u8; total];
    bytes[..HEADER_SIZE].copy_from_slice(&database_header());
    pattern(HEADER_SIZE, &mut bytes[HEADER_SIZE..]);
    bytes
}

#[test]
fn a_valid_frame_header_every_few_bytes_cannot_stall_open_or_verify() {
    // Every 16 bytes: a header that passes its checksum, claims 8 MiB of
    // payload (so it fits in the file for the first half), and a kind byte of
    // a put. That is what hung the search of the previous format.
    let bytes = file_of(16 * MIB, |_, body| {
        let header = frame_header((8 * MIB) as u32, 1);
        for chunk in body.chunks_mut(16) {
            let n = chunk.len().min(13);
            chunk[..n].copy_from_slice(&[&header[..], &[1u8]].concat()[..n]);
        }
    });
    let err = refused_within(
        Duration::from_secs(20),
        "plausible header every 16 bytes",
        bytes,
    );
    assert!(err.to_string().contains("plausible frame headers"), "{err}");
}

#[test]
fn frames_that_claim_the_maximum_size_cannot_stall_open_or_verify() {
    // 72 MiB, a header at every 16 bytes claiming a 64 MiB payload: the first
    // 8 MiB of offsets are candidates that fit in the file, and each would cost
    // a read of 64 MiB.
    let bytes = file_of(72 * MIB, |_, body| {
        let header = frame_header((64 * MIB) as u32, 1);
        for chunk in body.chunks_mut(16) {
            let n = chunk.len().min(13);
            chunk[..n].copy_from_slice(&[&header[..], &[2u8]].concat()[..n]);
        }
    });
    refused_within(Duration::from_secs(40), "maximum-size claims", bytes);
}

#[test]
fn nested_plausible_frames_cannot_stall_open_or_verify() {
    // A frame header at every 32 bytes, each claiming to end exactly at the end
    // of the file, so that every later one sits inside the payload of every
    // earlier one. The first operation of each is a put whose declared document
    // fills the rest of the frame, so verifying one reads all of it before the
    // checksum fails.
    let total = 16 * MIB;
    let step = 32;
    let mut bytes = vec![0u8; total];
    bytes[..HEADER_SIZE].copy_from_slice(&database_header());
    let mut at = HEADER_SIZE;
    while at + 64 < total {
        let frame_len = total - at;
        let payload = frame_len - 16;
        bytes[at..at + 12].copy_from_slice(&frame_header(payload as u32, 1));
        let op = at + 12;
        bytes[op] = 1; // put
        bytes[op + 1..op + 3].copy_from_slice(&1u16.to_le_bytes());
        bytes[op + 3] = b'a';
        // The document length may not exceed what is left of the payload.
        let doc_len = (payload - 11).min(16 * MIB - 1) as u32;
        bytes[op + 4..op + 8].copy_from_slice(&doc_len.to_le_bytes());
        at += step;
    }
    refused_within(Duration::from_secs(20), "nested frames", bytes);
}

#[test]
fn a_header_shaped_pattern_at_every_offset_is_rejected_quickly() {
    // Twelve bytes that satisfy every range check of a frame header but not its
    // checksum, repeated so that every offset sees a rotation of them. Nothing
    // here is a frame, so this is a torn tail: the search must end, find
    // nothing, and open cuts the tail, in time linear in its size.
    let header = {
        let mut h = [0u8; 12];
        h[0..4].copy_from_slice(&100u32.to_le_bytes());
        h[4..8].copy_from_slice(&1u32.to_le_bytes());
        h[8..12].copy_from_slice(&0u32.to_le_bytes()); // wrong CRC (crc of the rest is not 0)
        assert_ne!(crc32c(&h[..8]), 0);
        h
    };
    let bytes = file_of(16 * MIB, |_, body| {
        for (i, b) in body.iter_mut().enumerate() {
            *b = header[i % 12];
        }
    });
    let dir = tempdir().unwrap();
    let path = dir.path().join("pattern.sdb");
    fs::write(&path, &bytes).unwrap();

    let p = path.clone();
    let report = within(Duration::from_secs(20), "pattern: verify_file", move || {
        Database::verify_file(&p).unwrap()
    });
    assert_eq!(report.problem.unwrap().kind, ProblemKind::TornTail);

    let p = path.clone();
    let db = within(Duration::from_secs(20), "pattern: open", move || {
        Database::open(&p).unwrap()
    });
    let recovery = db.recovery().expect("the tail was not cut");
    assert_eq!(recovery.offset, HEADER_SIZE as u64);
    assert_eq!(recovery.bytes_cut as usize, 16 * MIB - HEADER_SIZE);
    drop(db);
    assert_eq!(fs::metadata(&path).unwrap().len(), HEADER_SIZE as u64);
}

/// A database of many small frames, written by the library.
fn big_honest_file(dir: &Path, frames: usize) -> Vec<u8> {
    let path = dir.join("honest.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..frames {
        db.insert(doc! { "_id": format!("k{i:07}"), "pad": "x".repeat(100) })
            .unwrap();
    }
    drop(db);
    fs::read(&path).unwrap()
}

#[test]
fn an_honest_file_still_finds_the_frame_behind_damage_and_cuts_a_real_torn_tail() {
    let dir = tempdir().unwrap();
    let good = big_honest_file(dir.path(), 80_000);
    assert!(good.len() > 10 * MIB);

    // Damage near the start: the first valid frame behind it is found at once,
    // and the 10 MiB behind that are not read at all.
    let mut damaged = good.clone();
    damaged[HEADER_SIZE + 3] ^= 0x40;
    let err = refused_within(Duration::from_secs(5), "honest damage", damaged);
    assert!(err.to_string().contains("valid frame follows"), "{err}");

    // A torn last frame of a file of that size is cut, and the search over the
    // few bytes of the tail costs nothing.
    let path = dir.path().join("torn.sdb");
    fs::write(&path, &good[..good.len() - 5]).unwrap();
    let p = path.clone();
    let db = within(
        Duration::from_secs(20),
        "honest torn tail: open",
        move || Database::open(&p).unwrap(),
    );
    assert_eq!(db.count(), 79_999);
    assert!(db.recovery().is_some());
}
