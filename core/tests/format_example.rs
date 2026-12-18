//! The worked example in FORMAT.md, byte for byte.

use std::fs;

use bson::doc;
use segmentum::Database;
use tempfile::tempdir;

/// The 100 bytes listed in FORMAT.md: the header, an insert of `{ _id: "a" }`
/// and a delete of `a`.
const EXAMPLE: [u8; 100] = [
    0x89, 0x53, 0x45, 0x47, 0x0d, 0x0a, 0x1a, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01, 0x00, 0x00, 0x00, 0x00, 0x43, 0x6e, 0xba, 0x4d,
    0x1c, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x31, 0x97, 0x3d, 0xb6, 0x01, 0x01, 0x00, 0x61,
    0x10, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x02, 0x5f, 0x69, 0x64, 0x00, 0x02, 0x00, 0x00,
    0x00, 0x61, 0x00, 0x00, 0xdc, 0x7c, 0xb2, 0xd0, 0xdd, 0x62, 0x3b, 0xae, 0x08, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0xe8, 0x1c, 0x56, 0x13, 0x02, 0x01, 0x00, 0x61, 0x59, 0xea, 0xec, 0xc1,
    0x14, 0x2d, 0xf4, 0xa6,
];

/// The id in the example, `0x0123456789abcdef` (bytes 16 to 23).
const EXAMPLE_ID: u64 = 0x0123_4567_89AB_CDEF;

/// The example with another database id: the id and the header checksum
/// change, nothing else (the frames do not depend on the id).
fn example_with_id(id: u64) -> [u8; 100] {
    let mut bytes = EXAMPLE;
    bytes[16..24].copy_from_slice(&id.to_le_bytes());
    let crc = crc32c::crc32c(&bytes[..28]);
    bytes[28..32].copy_from_slice(&crc.to_le_bytes());
    bytes
}

#[test]
fn library_writes_exactly_the_documented_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("example.sdb");
    let db = Database::open(&path).unwrap();
    let id = db.database_id();
    db.insert(doc! { "_id": "a" }).unwrap();
    assert!(db.delete("a").unwrap());
    drop(db);
    // The id is random; with the documented id the file is the example.
    assert_eq!(fs::read(&path).unwrap(), example_with_id(id));
    assert_eq!(example_with_id(EXAMPLE_ID), EXAMPLE);
}

#[test]
fn documented_bytes_open_and_verify() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("example.sdb");

    // Only the first frame: the document is there.
    fs::write(&path, &EXAMPLE[..76]).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.database_id(), EXAMPLE_ID);
    assert_eq!(db.find("a").unwrap().unwrap(), doc! { "_id": "a" });
    drop(db);

    fs::write(&path, EXAMPLE).unwrap();
    let report = Database::verify_file(&path).unwrap();
    assert!(report.is_clean());
    assert_eq!(report.database_id, Some(EXAMPLE_ID));
    assert_eq!((report.frames, report.puts, report.deletes), (2, 1, 1));
    assert_eq!(Database::open(&path).unwrap().count(), 0);
}

/// The snapshot of the example in FORMAT.md: no entries, the log covered to its
/// end (100), the second frame starting at 76 and its trailer CRC as the anchor.
#[test]
fn the_documented_snapshot_of_the_example() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("example.sdb");
    fs::write(&path, EXAMPLE).unwrap();
    let db = Database::open(&path).unwrap();
    db.checkpoint().unwrap();
    drop(db);

    let snapshot = fs::read(dir.path().join("example.sdb.index")).unwrap();
    assert_eq!(snapshot.len(), 60);
    assert_eq!(
        &snapshot[..8],
        &[0x89, b'S', b'E', b'X', 0x0d, 0x0a, 0x1a, 0]
    );
    assert_eq!(&snapshot[8..12], &1u32.to_le_bytes());
    assert_eq!(&snapshot[12..16], &0u32.to_le_bytes());
    assert_eq!(&snapshot[16..24], &EXAMPLE_ID.to_le_bytes());
    assert_eq!(&snapshot[24..32], &100u64.to_le_bytes());
    assert_eq!(&snapshot[32..40], &76u64.to_le_bytes());
    assert_eq!(&snapshot[40..44], &[0x14, 0x2d, 0xf4, 0xa6]);
    assert_eq!(&snapshot[44..52], &0u64.to_le_bytes());
    assert_eq!(
        &snapshot[52..56],
        &crc32c::crc32c(&snapshot[..52]).to_le_bytes()
    );
    assert_eq!(
        &snapshot[56..],
        &crc32c::crc32c(&snapshot[..56]).to_le_bytes()
    );
}
