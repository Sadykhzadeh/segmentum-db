//! What the fuzz targets check. The same file is compiled into the fuzz crate in
//! `fuzz/` (under cargo-fuzz) and into the test in `main.rs` next to it, which
//! runs it over mutated copies of valid files with no extra tooling.
//!
//! Both targets take the input as one mode byte and the bytes of a file. Bit 0
//! of the mode asks for the checksums that the bytes still allow to be
//! recomputed first, so that a mutated file gets past them and reaches the
//! checks behind (a fuzzer cannot guess a CRC-32C); without it the bytes are
//! used as they are. Mode 3 makes the first target compact the database too.
#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use crc32c::crc32c;
use segmentum::bson::{Document, doc};
use segmentum::{Database, HEADER_SIZE, Options, WriteBatch};
use tempfile::TempDir;

/// The database id of the file the second target starts from, so that a snapshot
/// saved from one run still belongs to the file of the next.
const FIXED_ID: u64 = 0x5EED_0000_0000_0001;

fn le_u32(bytes: &[u8]) -> usize {
    u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize
}

/// Recomputes every checksum of a log that its bytes still allow: the header's,
/// and for each frame that lies in the file whole and whose operations parse,
/// the header, operation and frame checksums. Stops at the first frame that
/// does not.
pub fn refresh_log_checksums(bytes: &mut [u8]) {
    if bytes.len() < HEADER_SIZE {
        return;
    }
    let crc = crc32c(&bytes[..28]);
    bytes[28..32].copy_from_slice(&crc.to_le_bytes());
    let mut pos = HEADER_SIZE;
    while let Some(end) = refresh_frame(bytes, pos) {
        pos = end;
    }
}

fn refresh_frame(bytes: &mut [u8], pos: usize) -> Option<usize> {
    let head = bytes.get(pos..pos.checked_add(12)?)?;
    let payload = le_u32(&head[..4]);
    let count = le_u32(&head[4..8]);
    let body = pos + 12;
    let body_end = body.checked_add(payload)?;
    let end = body_end.checked_add(4)?;
    if end > bytes.len() {
        return None;
    }
    let header_crc = crc32c(&bytes[pos..pos + 8]);
    bytes[pos + 8..pos + 12].copy_from_slice(&header_crc.to_le_bytes());

    let mut frame_crc_input = bytes[pos..pos + 12].to_vec();
    let mut at = body;
    for _ in 0..count.min(payload) {
        let kind = *bytes.get(at)?;
        let key_len = u16::from_le_bytes(bytes.get(at + 1..at + 3)?.try_into().ok()?) as usize;
        let mut op_end = at + 3 + key_len;
        match kind {
            1 => op_end += 4 + le_u32(bytes.get(op_end..op_end + 4)?),
            2 => {}
            _ => return None,
        }
        if op_end + 4 > body_end {
            return None;
        }
        let crc = crc32c(&bytes[at..op_end]).to_le_bytes();
        bytes[op_end..op_end + 4].copy_from_slice(&crc);
        frame_crc_input.extend_from_slice(&crc);
        at = op_end + 4;
    }
    if at != body_end {
        return None;
    }
    let crc = crc32c(&frame_crc_input);
    bytes[body_end..end].copy_from_slice(&crc.to_le_bytes());
    Some(end)
}

/// Recomputes the header checksum and the file checksum of a snapshot.
pub fn refresh_snapshot_checksums(bytes: &mut [u8]) {
    if bytes.len() < 60 {
        return;
    }
    let crc = crc32c(&bytes[..52]);
    bytes[52..56].copy_from_slice(&crc.to_le_bytes());
    let body_end = bytes.len() - 4;
    let crc = crc32c(&bytes[..body_end]);
    bytes[body_end..].copy_from_slice(&crc.to_le_bytes());
}

fn split_mode(input: &[u8]) -> (u8, &[u8]) {
    match input.split_first() {
        Some((mode, rest)) => (*mode, rest),
        None => (0, input),
    }
}

/// Opening and verifying arbitrary bytes as a database file must end in `Ok` or
/// `Err`, and where it says `Ok` the database must hold together: what
/// `verify_file` calls clean opens, what opens verifies clean afterwards (a
/// torn tail having been cut), and a second open finds the same ids.
pub fn check_database_file(input: &[u8]) {
    let (mode, bytes) = split_mode(input);
    let mut bytes = bytes.to_vec();
    if mode & 1 == 1 {
        refresh_log_checksums(&mut bytes);
    }
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fuzz.sdb");
    fs::write(&path, &bytes).unwrap();

    let report = Database::verify_file(&path);
    let clean = matches!(&report, Ok(r) if r.is_clean());
    let db = match Database::open(&path) {
        Ok(db) => db,
        Err(_) => {
            assert!(
                !clean,
                "verify_file calls the file clean and open refuses it"
            );
            return;
        }
    };

    let ids = db.ids();
    assert_eq!(ids.len(), db.count());
    assert_eq!(db.info().unwrap().document_count, ids.len());
    // The raw reads see what the decoded ones see: where a document decodes,
    // its stored bytes are given and decode to it (the raw form only checks
    // the document's framing, so it may also give bytes that do not decode).
    for id in ids.iter().take(16) {
        let decoded = db.find(id);
        let raw = db.find_raw(id);
        if let Ok(Some(doc)) = &decoded {
            let raw = raw.expect("find decodes the document and find_raw fails");
            assert_eq!(&Document::try_from(raw.unwrap()).unwrap(), doc);
        }
    }
    for (item, raw) in db.scan_prefix("").zip(db.scan_prefix("").raw()) {
        if let Ok((id, doc)) = item {
            let (raw_id, raw) = raw.expect("a scan decodes the document and the raw scan fails");
            assert_eq!(raw_id, id);
            assert_eq!(Document::try_from(raw).unwrap(), doc);
        }
    }
    let _ = db.verify();
    if mode == 3 && db.compact().is_ok() {
        assert_eq!(db.ids(), ids, "a compaction changed the ids");
    }
    drop(db);

    let after = Database::verify_file(&path).expect("verify_file of a file that opened");
    assert!(
        after.is_clean(),
        "a file that opened does not verify afterwards: {after:?}"
    );
    let db = Database::open(&path).expect("a file that opened once opens again");
    assert_eq!(db.ids(), ids, "the second open found other ids");
}

/// A valid log with several frames (inserts, a batch, an update and deletes), the
/// state it holds, and the snapshot that covers the first part of it.
pub struct Fixture {
    pub log: Vec<u8>,
    pub snapshot: Vec<u8>,
    pub state: Vec<(String, Vec<u8>)>,
}

fn state_of(db: &Database) -> Vec<(String, Vec<u8>)> {
    db.scan_prefix("")
        .map(|item| {
            let (id, document) = item.expect("a document of the fixture reads");
            (id, document.to_vec().unwrap())
        })
        .collect()
}

pub fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(build_fixture)
}

fn build_fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fixture.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..12 {
        db.insert(doc! { "_id": format!("item/{i:03}"), "n": i, "pad": "x".repeat(i as usize) })
            .unwrap();
    }
    db.checkpoint().unwrap();
    let mut snapshot = fs::read(snapshot_path(&path)).unwrap();

    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "late/1", "v": 1 }).unwrap();
    batch.update(doc! { "_id": "item/003", "n": 300 });
    batch.delete("item/005");
    db.commit(batch).unwrap();
    db.update(doc! { "_id": "item/000", "n": -1 }).unwrap();
    db.delete("item/011").unwrap();
    db.insert(doc! { "_id": "late/2", "v": 2 }).unwrap();
    drop(db);
    let mut log = fs::read(&path).unwrap();

    // Give the log a database id that does not change from one run to the next,
    // and the snapshot the same one.
    log[16..24].copy_from_slice(&FIXED_ID.to_le_bytes());
    refresh_log_checksums(&mut log);
    snapshot[16..24].copy_from_slice(&FIXED_ID.to_le_bytes());
    refresh_snapshot_checksums(&mut snapshot);

    let copy = dir.path().join("walk.sdb");
    fs::write(&copy, &log).unwrap();
    let db = Database::open_with(&copy, Options::new().full_walk(true)).unwrap();
    let state = state_of(&db);
    drop(db);

    // The snapshot has to be one that open really uses, or the second target
    // would test nothing but the refusal of a foreign file.
    fs::write(snapshot_path(&copy), &snapshot).unwrap();
    let db = Database::open(&copy).unwrap();
    assert!(
        db.open_report().snapshot_offset.is_some(),
        "the fixture's snapshot is not used: {:?}",
        db.open_report()
    );
    assert_eq!(state_of(&db), state);
    Fixture {
        log,
        snapshot,
        state,
    }
}

fn snapshot_path(db: &Path) -> std::path::PathBuf {
    let mut name = db.file_name().unwrap().to_os_string();
    name.push(".index");
    db.with_file_name(name)
}

/// A valid log with arbitrary bytes as its snapshot: open never panics and
/// always succeeds, and unless the checksums were recomputed (so that the
/// snapshot can lie, which its checksums are not meant to catch) the documents
/// are those of a full walk of the log.
pub fn check_snapshot(input: &[u8]) {
    let (mode, bytes) = split_mode(input);
    let mut bytes = bytes.to_vec();
    if mode & 1 == 1 {
        refresh_snapshot_checksums(&mut bytes);
    }
    let fixture = fixture();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fuzz.sdb");
    fs::write(&path, &fixture.log).unwrap();
    fs::write(snapshot_path(&path), &bytes).unwrap();

    let db = Database::open(&path).expect("a valid log opens whatever its snapshot holds");
    if mode & 1 == 0 {
        assert_eq!(
            state_of(&db),
            fixture.state,
            "open with a snapshot gave other documents than a full walk"
        );
    } else {
        for item in db.scan_prefix("") {
            let _ = item;
        }
        let _ = db.verify();
    }
}
