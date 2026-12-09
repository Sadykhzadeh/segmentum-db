//! Ids with document sizes, read without reading any document.

use bson::doc;
use segmentum::Database;
use tempfile::tempdir;

fn journal(n: usize) -> (tempfile::TempDir, Database) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a/1" }).unwrap();
    for i in 0..n {
        db.insert(doc! { "_id": format!("op/{i:04}"), "i": i as i64 })
            .unwrap();
    }
    db.insert(doc! { "_id": "z" }).unwrap();
    (dir, db)
}

#[test]
fn ids_and_sizes_read_no_document_and_match_the_stored_bytes() {
    let (dir, db) = journal(20);
    db.insert(doc! { "_id": "op/big", "pad": "p".repeat(5000) })
        .unwrap();
    let want: Vec<(String, u32)> = db
        .scan_prefix("op/")
        .map(|item| {
            let (id, doc) = item.unwrap();
            (id, doc.to_vec().unwrap().len() as u32)
        })
        .collect();
    assert_eq!(want.len(), 21);
    assert_eq!(
        db.scan_prefix("op/").ids_and_sizes().collect::<Vec<_>>(),
        want
    );
    let mut back: Vec<_> = db.scan_prefix("op/").ids_and_sizes().rev().collect();
    back.reverse();
    assert_eq!(back, want);
    assert_eq!(
        db.scan_prefix_last("op/", 1)
            .ids_and_sizes()
            .collect::<Vec<_>>(),
        [want[20].clone()]
    );
    // What a partly read scan has left.
    let mut scan = db.scan_prefix("op/");
    scan.next();
    assert_eq!(scan.ids_and_sizes().len(), 20);

    // Proof that no document is read: damage a document that an index
    // snapshot covers (open does not read that part of the log), and its size
    // is still there while reading it fails.
    let path = dir.path().join("db.sdb");
    db.insert(doc! { "_id": "zz/after" }).unwrap();
    db.close().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(100)
        .position(|w| w.iter().all(|&b| b == b'p'))
        .unwrap();
    bytes[at + 50] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    let db = Database::open(&path).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    assert!(db.find("op/big").is_err());
    assert_eq!(
        db.scan_prefix("op/").ids_and_sizes().collect::<Vec<_>>(),
        want
    );
}
