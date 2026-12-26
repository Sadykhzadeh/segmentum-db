//! What the fuzz targets check. The same file is compiled into the fuzz crate in
//! `fuzz/` (under cargo-fuzz) and into the test in `main.rs` next to it, which
//! runs it over mutated copies of valid files with no extra tooling.
//!
//! Both targets take the input as one mode byte and the bytes of a file. Bit 0
//! of the mode asks for the checksums that the bytes still allow to be
//! recomputed first, so that a mutated file gets past them and reaches the
//! checks behind (a fuzzer cannot guess a CRC-32C); without it the bytes are
//! used as they are. Bit 1 makes the first target build indexes over the
//! documents, and mode 3 compact the database too.
#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use crc32c::crc32c;
use segmentum::bson::{Bson, Document, RawDocument, doc};
use segmentum::{
    Database, FORMAT_VERSION, HEADER_SIZE, IndexSpec, MAX_DOCUMENT_DEPTH, Options, WriteBatch,
    decode_document,
};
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
/// torn tail having been cut), and a second open finds the same ids and, where
/// indexes were built, the same entries in them.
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
            assert_same(&decode_document(&raw.unwrap()).unwrap(), doc);
        }
    }
    for (item, raw) in db.scan_prefix("").zip(db.scan_prefix("").raw()) {
        if let Ok((id, doc)) = item {
            let (raw_id, raw) = raw.expect("a scan decodes the document and the raw scan fails");
            assert_eq!(raw_id, id);
            assert_same(&decode_document(&raw).unwrap(), &doc);
        }
    }
    let _ = db.verify();
    if mode & 2 == 2 {
        for (name, spec) in [
            ("by_n", IndexSpec::field("n")),
            ("by_each", IndexSpec::field("a").multikey()),
        ] {
            // A document that is no BSON cannot be indexed, and leaves the
            // database without the index.
            let _ = db.create_index(name, spec);
        }
    }
    let indexed = indexed_ids(&db);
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
    assert_eq!(indexed_ids(&db), indexed, "the second open built others");
}

/// Two decodings of the same bytes. A NaN is not equal to itself, so bytes are
/// what is compared.
fn assert_same(a: &Document, b: &Document) {
    assert_eq!(a.to_vec().unwrap(), b.to_vec().unwrap());
}

/// The ids in each index, in its order.
fn indexed_ids(db: &Database) -> Vec<(String, Vec<String>)> {
    db.indexes()
        .into_iter()
        .map(|info| {
            let ids = db.index_ids(&info.name, ..).unwrap();
            (info.name, ids)
        })
        .collect()
}

/// The BSON of a document with an `_id` and a field `a` that make up `levels`
/// levels, alternately of documents and arrays: written as bytes, since the
/// library refuses the ones beyond its limit.
fn nested_document(id: &str, levels: usize) -> Vec<u8> {
    let id_element = 10 + id.len();
    let inside = |level: usize| 5 + (levels - level) * 8;
    let mut out = ((inside(1) + id_element) as i32).to_le_bytes().to_vec();
    out.extend_from_slice(b"\x02_id\0");
    out.extend_from_slice(&(id.len() as i32 + 1).to_le_bytes());
    out.extend_from_slice(id.as_bytes());
    out.push(0);
    for level in 2..=levels {
        out.push(3 + (level % 2) as u8);
        out.extend_from_slice(b"a\0");
        out.extend_from_slice(&(inside(level) as i32).to_le_bytes());
    }
    out.extend(std::iter::repeat_n(0, levels));
    out
}

/// A valid log of documents nested up to the limit, one level beyond it and far
/// beyond it, among others that are not: a seed of the first target.
pub fn nested_log() -> Vec<u8> {
    let mut log = fixture().log[..HEADER_SIZE].to_vec();
    assert_eq!(log[8..12], FORMAT_VERSION.to_le_bytes());
    for (id, levels) in [
        ("1/flat", 2),
        ("2/limit", MAX_DOCUMENT_DEPTH),
        ("3/beyond", MAX_DOCUMENT_DEPTH + 1),
        ("4/far", 5_000),
        ("5/flat", 3),
    ] {
        let document = nested_document(id, levels);
        let operation = 1 + 2 + id.len() + 4 + document.len() + 4;
        log.extend_from_slice(&(operation as u32).to_le_bytes());
        log.extend_from_slice(&1u32.to_le_bytes());
        log.extend_from_slice(&[0; 4]);
        log.push(1);
        log.extend_from_slice(&(id.len() as u16).to_le_bytes());
        log.extend_from_slice(id.as_bytes());
        log.extend_from_slice(&(document.len() as u32).to_le_bytes());
        log.extend_from_slice(&document);
        log.extend_from_slice(&[0; 8]);
    }
    refresh_log_checksums(&mut log);
    log
}

/// BSON documents whose fields are nested up to the limit and beyond it: a seed
/// of the fourth target.
pub fn nested_values_seed() -> Vec<u8> {
    let mut out = Vec::new();
    for levels in [
        3,
        MAX_DOCUMENT_DEPTH - 1,
        MAX_DOCUMENT_DEPTH,
        MAX_DOCUMENT_DEPTH + 1,
    ] {
        out.extend_from_slice(&nested_document("v", levels));
    }
    out
}

/// The first document of `bytes`, which are left at what follows it.
fn next_document(bytes: &mut &[u8]) -> Option<Document> {
    let length = u32::from_le_bytes(*bytes.first_chunk()?) as usize;
    let (first, rest) = bytes.split_at_checked(length)?;
    *bytes = rest;
    decode_document(RawDocument::from_bytes(first).ok()?).ok()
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

fn definitions_path(db: &Path) -> std::path::PathBuf {
    let mut name = db.file_name().unwrap().to_os_string();
    name.push(".secondary");
    db.with_file_name(name)
}

/// A valid definitions file (a unique, a compound and a multikey index over the
/// fields of the fixture's documents): the seed of the third target.
pub fn definitions_seed() -> &'static [u8] {
    static SEED: OnceLock<Vec<u8>> = OnceLock::new();
    SEED.get_or_init(|| {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("seed.sdb");
        fs::write(&path, &fixture().log).unwrap();
        let db = Database::open(&path).unwrap();
        db.create_index("by_n", IndexSpec::field("n").unique())
            .unwrap();
        db.create_index("by_n_pad", IndexSpec::fields(["n", "pad"]))
            .unwrap();
        db.create_index("by_pad", IndexSpec::field("pad").multikey())
            .unwrap();
        drop(db);
        fs::read(definitions_path(&path)).unwrap()
    })
}

/// Arbitrary bytes as the definitions file of a valid log: open ends in `Ok` or
/// `Err` and never panics. Where it says `Ok`, each index it lists is one that
/// `create_index` accepts, holds as many entries as a scan of it returns, and a
/// second open lists the same indexes.
pub fn check_definitions(input: &[u8]) {
    let (mode, bytes) = split_mode(input);
    let mut bytes = bytes.to_vec();
    if mode & 1 == 1 && bytes.len() >= 4 {
        let end = bytes.len() - 4;
        let crc = crc32c(&bytes[..end]);
        bytes[end..].copy_from_slice(&crc.to_le_bytes());
    }
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fuzz.sdb");
    fs::write(&path, &fixture().log).unwrap();
    fs::write(definitions_path(&path), &bytes).unwrap();
    let Ok(db) = Database::open(&path) else {
        return;
    };
    let listed = db.indexes();
    let other = dir.path().join("other.sdb");
    let fresh = Database::open(&other).unwrap();
    for info in &listed {
        assert!(
            fresh.create_index(&info.name, info.spec.clone()).is_ok(),
            "open accepts an index that create_index refuses: {info:?}"
        );
        let scanned = db.scan_index(&info.name, ..).unwrap().count();
        assert_eq!(scanned, info.entries, "{info:?}");
        assert_eq!(db.count_index(&info.name, ..).unwrap(), info.entries);
    }
    drop(db);
    let again = Database::open(&path).expect("a database that opened once opens again");
    assert_eq!(
        again.indexes(),
        listed,
        "the second open lists other indexes"
    );
}

/// One value of every BSON type, as the fields of a document: the seed of the
/// fourth target.
pub fn values_seed() -> Vec<u8> {
    use segmentum::bson::oid::ObjectId;
    use segmentum::bson::spec::BinarySubtype;
    use segmentum::bson::{Binary, DateTime, JavaScriptCodeWithScope, Regex, Timestamp};
    let mut d = Document::new();
    let values = vec![
        Bson::MinKey,
        Bson::Null,
        Bson::Double(f64::NAN),
        Bson::Double(-0.0),
        Bson::Double(2.5),
        Bson::Int32(2),
        Bson::Int32(-7),
        Bson::Int64((1 << 53) + 1),
        Bson::Int64(i64::MIN),
        Bson::String(String::new()),
        Bson::String("a".into()),
        Bson::String("a\0b".into()),
        Bson::Symbol("a".into()),
        Bson::Document(doc! {}),
        Bson::Document(doc! { "a": 1, "b": "x" }),
        Bson::Array(vec![]),
        Bson::Array(vec![Bson::Int32(1), Bson::String("z".into())]),
        Bson::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![1, 2, 3],
        }),
        Bson::Binary(Binary {
            subtype: BinarySubtype::Uuid,
            bytes: vec![0; 16],
        }),
        Bson::ObjectId(ObjectId::from_bytes([7; 12])),
        Bson::Boolean(false),
        Bson::Boolean(true),
        Bson::DateTime(DateTime::from_millis(-5)),
        Bson::Timestamp(Timestamp {
            time: 9,
            increment: 1,
        }),
        Bson::RegularExpression(Regex {
            pattern: "^a".try_into().unwrap(),
            options: "i".try_into().unwrap(),
        }),
        Bson::Decimal128("1.5".parse().unwrap()),
        Bson::JavaScriptCode("f()".into()),
        Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
            code: "g()".into(),
            scope: doc! { "x": 1 },
        }),
        Bson::Undefined,
        Bson::MaxKey,
    ];
    for (i, v) in values.into_iter().enumerate() {
        d.insert(format!("f{i}"), v);
    }
    d.to_vec().unwrap()
}

/// The ids of a range of an index, in order.
fn range_ids<R: std::ops::RangeBounds<segmentum::bson::Bson>>(
    db: &Database,
    range: R,
) -> Vec<String> {
    let ids = db.index_ids("by_v", range_clone(&range)).unwrap();
    let scanned: Vec<String> = db
        .scan_index("by_v", range_clone(&range))
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect();
    assert_eq!(ids, scanned, "index_ids and scan_index disagree");
    assert_eq!(
        db.count_index("by_v", range_clone(&range)).unwrap(),
        ids.len()
    );
    ids
}

fn range_clone<R: std::ops::RangeBounds<segmentum::bson::Bson>>(
    range: &R,
) -> (
    std::ops::Bound<segmentum::bson::Bson>,
    std::ops::Bound<segmentum::bson::Bson>,
) {
    (range.start_bound().cloned(), range.end_bound().cloned())
}

/// The input is read as BSON documents, and every field of them is a value to
/// index. The order the index gives them must hold together: the ranges below
/// and above any value partition the index in order, a value's own range is
/// the run between them, the index read backwards is the index read forwards
/// reversed, and an index built over the documents is the same as one that was
/// there while they were written.
pub fn check_index_order(input: &[u8]) {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let (_, bytes) = split_mode(input);
    let mut values: Vec<Bson> = Vec::new();
    let mut rest = bytes;
    while values.len() < 40
        && let Some(document) = next_document(&mut rest)
    {
        values.extend(document.into_iter().map(|(_, v)| v));
    }
    if values.is_empty() {
        values = values_from_bytes(bytes);
    }
    values.truncate(40);

    let dir = TempDir::new().unwrap();
    let built = Database::open(dir.path().join("built.sdb")).unwrap();
    let live = Database::open(dir.path().join("live.sdb")).unwrap();
    built.set_sync_on_write(false);
    live.set_sync_on_write(false);
    live.create_index("by_v", IndexSpec::field("v")).unwrap();
    let mut stored = Vec::new();
    for (i, v) in values.iter().enumerate() {
        let document = doc! { "_id": format!("d{i:02}"), "v": v.clone() };
        if built.insert(document.clone()).is_ok() {
            live.insert(document).unwrap();
            stored.push((format!("d{i:02}"), v.clone()));
        }
    }
    built.create_index("by_v", IndexSpec::field("v")).unwrap();

    let all = range_ids(&built, ..);
    assert_eq!(all.len(), stored.len());
    assert_eq!(range_ids(&live, ..), all, "built and live indexes differ");
    let mut backwards: Vec<String> = built
        .scan_index("by_v", ..)
        .unwrap()
        .rev()
        .map(|item| item.unwrap().0)
        .collect();
    backwards.reverse();
    assert_eq!(backwards, all, "the index read backwards");

    for (id, x) in &stored {
        let below = range_ids(&built, (Unbounded, Excluded(x.clone())));
        let from = range_ids(&built, (Included(x.clone()), Unbounded));
        let upto = range_ids(&built, (Unbounded, Included(x.clone())));
        let above = range_ids(&built, (Excluded(x.clone()), Unbounded));
        let equal = range_ids(&built, (Included(x.clone()), Included(x.clone())));
        assert_eq!([&below[..], &from[..]].concat(), all, "split below {x:?}");
        assert_eq!([&upto[..], &above[..]].concat(), all, "split above {x:?}");
        assert_eq!([&below[..], &equal[..], &above[..]].concat(), all, "{x:?}");
        assert_eq!(built.ids_by("by_v", x).unwrap(), equal);
        assert!(equal.contains(id), "{x:?} is not found by its own value");
        let last = built.scan_index_last("by_v", .., 3).unwrap();
        let tail: Vec<String> = last.map(|item| item.unwrap().0).collect();
        assert_eq!(tail, all[all.len().saturating_sub(3)..]);
    }
}

/// Values read straight from bytes, so that an input that is no BSON still
/// gives the fourth target something to order: a type byte, a length and that
/// many bytes of payload, over and over.
fn values_from_bytes(bytes: &[u8]) -> Vec<segmentum::bson::Bson> {
    use segmentum::bson::oid::ObjectId;
    use segmentum::bson::spec::BinarySubtype;
    use segmentum::bson::{Binary, DateTime, Decimal128, Timestamp};
    let mut values = Vec::new();
    let mut rest = bytes;
    while let [kind, len, tail @ ..] = rest {
        let n = (*len as usize % 12).min(tail.len());
        let (payload, next) = tail.split_at(n);
        rest = next;
        let mut eight = [0u8; 8];
        for (to, from) in eight.iter_mut().zip(payload) {
            *to = *from;
        }
        let value = match kind % 17 {
            0 => Bson::Null,
            1 => Bson::MinKey,
            2 => Bson::MaxKey,
            3 => Bson::Int32(i32::from_le_bytes(eight[..4].try_into().unwrap())),
            4 => Bson::Int64(i64::from_le_bytes(eight)),
            5 => Bson::Double(f64::from_bits(u64::from_le_bytes(eight))),
            6 => Bson::String(String::from_utf8_lossy(payload).into_owned()),
            7 => Bson::Boolean(eight[0] & 1 == 1),
            8 => Bson::Binary(Binary {
                subtype: BinarySubtype::from(eight[0] % 3),
                bytes: payload.get(1..).unwrap_or_default().to_vec(),
            }),
            9 => {
                let mut id = [0u8; 12];
                for (to, from) in id.iter_mut().zip(payload) {
                    *to = *from;
                }
                Bson::ObjectId(ObjectId::from_bytes(id))
            }
            10 => Bson::DateTime(DateTime::from_millis(i64::from_le_bytes(eight))),
            11 => Bson::Array(payload.iter().map(|b| Bson::Int32(*b as i32)).collect()),
            12 => Bson::Document(doc! { "a": eight[0] as i32, "b": eight[1] as i32 }),
            13 => Bson::Timestamp(Timestamp {
                time: u32::from_le_bytes(eight[..4].try_into().unwrap()),
                increment: u32::from_le_bytes(eight[4..].try_into().unwrap()),
            }),
            14 => Bson::Symbol(String::from_utf8_lossy(payload).into_owned()),
            15 => {
                let mut sixteen = [0u8; 16];
                for (to, from) in sixteen.iter_mut().zip(payload) {
                    *to = *from;
                }
                Bson::Decimal128(Decimal128::from_bytes(sixteen))
            }
            _ => Bson::Undefined,
        };
        values.push(value);
    }
    values
}
