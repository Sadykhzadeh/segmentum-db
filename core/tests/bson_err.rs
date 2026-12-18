//! `DbError::Bson`: a record whose checksums verify but whose document is not
//! valid BSON is reported by decoding reads, and is left alone by raw reads and
//! compaction.

use segmentum::{Database, DbError};
use tempfile::tempdir;

fn crc(b: &[u8]) -> [u8; 4] {
    crc32c::crc32c(b).to_le_bytes()
}

/// A file whose one record, "a", has good checksums and a document that is not
/// valid BSON.
fn file_with_a_bad_document() -> Vec<u8> {
    // header
    let mut f = Vec::new();
    f.extend_from_slice(&[0x89, 0x53, 0x45, 0x47, 0x0d, 0x0a, 0x1a, 0x00]);
    f.extend_from_slice(&1u32.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&7u64.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    let h = crc(&f);
    f.extend_from_slice(&h);
    // put "a" with a document that is framed right but has element type 0xFF
    let doc = [8u8, 0, 0, 0, 0x20, b'a', 0, 0];
    let mut op = vec![1u8, 1, 0, b'a'];
    op.extend_from_slice(&(doc.len() as u32).to_le_bytes());
    op.extend_from_slice(&doc);
    let oc = crc(&op);
    op.extend_from_slice(&oc);
    let mut fh = Vec::new();
    fh.extend_from_slice(&(op.len() as u32).to_le_bytes());
    fh.extend_from_slice(&1u32.to_le_bytes());
    let hc = crc(&fh);
    fh.extend_from_slice(&hc);
    let mut chain = fh.clone();
    chain.extend_from_slice(&oc);
    f.extend_from_slice(&fh);
    f.extend_from_slice(&op);
    f.extend_from_slice(&crc(&chain));
    f
}

#[test]
fn a_record_with_good_checksums_and_bad_bson_is_a_bson_error_on_decode() {
    let f = file_with_a_bad_document();
    let dir = tempdir().unwrap();
    let path = dir.path().join("b.sdb");
    std::fs::write(&path, &f).unwrap();
    assert!(Database::verify_file(&path).unwrap().is_clean());
    let db = Database::open(&path).unwrap();
    let e = db.find("a").unwrap_err();
    assert!(matches!(e, DbError::Bson(_)), "{e:?}");
    // The raw read and compaction only check the record, which is intact.
    assert!(db.find_raw("a").unwrap().is_some());
    let scanned = db.scan_prefix("").next().unwrap();
    assert!(matches!(scanned, Err(DbError::Bson(_))));
    db.compact().unwrap();
    assert!(db.find_raw("a").unwrap().is_some());
}

#[test]
fn an_index_that_cannot_read_a_document_names_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("b.sdb");
    std::fs::write(&path, file_with_a_bad_document()).unwrap();
    let db = Database::open(&path).unwrap();
    let e = db
        .create_index("by_z", segmentum::IndexSpec::field("z"))
        .unwrap_err();
    assert!(matches!(e, DbError::InvalidDocument(_)), "{e:?}");
    assert!(e.to_string().contains("the document 'a'"), "{e}");
}
