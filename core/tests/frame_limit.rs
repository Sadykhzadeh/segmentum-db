//! The arithmetic of FORMAT.md on the largest frame: with one-byte keys three
//! documents of 16 MiB and a fourth 48 bytes smaller fill the 64 MiB payload
//! exactly, and one byte more does not fit.

use bson::{Document, doc};
use segmentum::{Database, WriteBatch};
use tempfile::tempdir;

const MAX_DOC: usize = 16 * 1024 * 1024;

/// A document with the given id and exactly `len` bytes of BSON.
fn sized(id: &str, len: usize) -> Document {
    let base = doc! { "_id": id, "p": "" }.to_vec().unwrap().len();
    doc! { "_id": id, "p": "x".repeat(len - base) }
}

fn batch(last: usize) -> WriteBatch {
    let mut batch = WriteBatch::new();
    for id in ["a", "b", "c"] {
        batch.insert(sized(id, MAX_DOC)).unwrap();
    }
    batch.insert(sized("d", last)).unwrap();
    batch
}

#[test]
fn three_maximal_documents_and_a_fourth_48_bytes_smaller_fit_in_one_frame() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("f.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    assert_eq!(sized("a", MAX_DOC).to_vec().unwrap().len(), MAX_DOC);

    assert!(db.commit(batch(MAX_DOC - 48 + 1)).is_err());
    assert_eq!(db.count(), 0);
    db.commit(batch(MAX_DOC - 48)).unwrap();
    assert_eq!(db.count(), 4);
    // One frame of exactly the limit: header 12, payload 64 MiB, trailer 4.
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        32 + 12 + 64 * 1024 * 1024 + 4
    );
}
