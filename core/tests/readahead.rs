//! Scans read documents that lie close together in the file with one read.
//! These check that what comes back is what `find` gives, whatever the layout,
//! the direction and the sizes, and that damage stays with its document.

use bson::{Document, doc};
use segmentum::{Database, WriteBatch};
use tempfile::tempdir;

fn doc_of(i: usize) -> Document {
    // Mostly small documents, with some that fill most of a read-ahead window
    // and some that are larger than one.
    let pad = match i % 17 {
        0 => 40_000,
        5 => 70_000,
        _ => i % 300,
    };
    doc! { "_id": format!("op/{i:05}"), "i": i as i64, "pad": "x".repeat(pad) }
}

fn check_both_ways(db: &Database, n: usize) {
    let want: Vec<(String, Document)> = (0..n)
        .map(|i| {
            let id = format!("op/{i:05}");
            let doc = db.find(&id).unwrap().unwrap();
            (id, doc)
        })
        .collect();
    let forward: Vec<_> = db.scan_prefix("op/").map(|item| item.unwrap()).collect();
    assert_eq!(forward, want);
    let mut back: Vec<_> = db
        .scan_prefix("op/")
        .rev()
        .map(|item| item.unwrap())
        .collect();
    back.reverse();
    assert_eq!(back, want);

    // Both ends of one scan, taken in turns.
    let mut scan = db.scan_prefix("op/");
    let (mut front, mut rear) = (Vec::new(), Vec::new());
    for turn in 0.. {
        let item = if turn % 3 == 0 {
            scan.next_back().map(|item| rear.push(item.unwrap()))
        } else {
            scan.next().map(|item| front.push(item.unwrap()))
        };
        if item.is_none() {
            break;
        }
    }
    rear.reverse();
    front.extend(rear);
    assert_eq!(front, want);

    // The raw scan gives the same documents, as the bytes find_raw gives.
    let raw: Vec<_> = db
        .scan_prefix("op/")
        .raw()
        .map(|item| item.unwrap())
        .collect();
    assert_eq!(raw.len(), n);
    let mut raw_back: Vec<_> = db
        .scan_prefix("op/")
        .raw()
        .rev()
        .map(|item| item.unwrap())
        .collect();
    raw_back.reverse();
    assert_eq!(raw_back, raw);
    for ((id, bytes), (want_id, want_doc)) in raw.iter().zip(&want) {
        assert_eq!(id, want_id);
        assert_eq!(&db.find_raw(id).unwrap().unwrap(), bytes);
        assert_eq!(&Document::try_from(bytes).unwrap(), want_doc);
    }
}

#[test]
fn documents_written_in_key_order_come_back_exactly() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let n = 400;
    for chunk in (0..n).collect::<Vec<_>>().chunks(50) {
        let mut batch = WriteBatch::new();
        for &i in chunk {
            batch.insert(doc_of(i)).unwrap();
            // Another prefix in between, so the documents are near each
            // other but not next to each other.
            batch
                .insert(doc! { "_id": format!("other/{i:05}") })
                .unwrap();
        }
        db.commit(batch).unwrap();
    }
    check_both_ways(&db, n);
}

#[test]
fn documents_spread_over_the_file_come_back_exactly() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let n = 300;
    for i in 0..n {
        db.insert(doc_of(i)).unwrap();
    }
    // Rewrite every third one, out of order, so the documents of the prefix
    // end up in three runs at different places of the file.
    for i in (0..n).rev().filter(|i| i % 3 == 0) {
        db.update(doc! { "_id": format!("op/{i:05}"), "i": -(i as i64) })
            .unwrap();
    }
    check_both_ways(&db, n);
    db.compact().unwrap();
    check_both_ways(&db, n);
}

#[test]
fn a_damaged_document_fails_alone_among_its_neighbours() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    let mut batch = WriteBatch::new();
    for i in 0..20 {
        let pad = if i == 10 {
            "q".repeat(200)
        } else {
            "x".repeat(50)
        };
        batch
            .insert(doc! { "_id": format!("op/{i:02}"), "pad": pad })
            .unwrap();
    }
    db.commit(batch).unwrap();
    // A frame after the snapshot, so that open uses the snapshot and does not
    // read the damaged frame.
    db.close().unwrap();
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "zz" }).unwrap();
    db.close().unwrap();

    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(100)
        .position(|w| w.iter().all(|&b| b == b'q'))
        .unwrap();
    bytes[at + 50] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();

    let db = Database::open(&path).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    let results: Vec<(usize, bool)> = db
        .scan_prefix("op/")
        .enumerate()
        .map(|(i, item)| (i, item.is_ok()))
        .collect();
    assert_eq!(results.len(), 20);
    for (i, ok) in results {
        assert_eq!(ok, i != 10, "document {i}");
    }
    let back: Vec<bool> = db
        .scan_prefix("op/")
        .rev()
        .map(|item| item.is_ok())
        .collect();
    assert_eq!(back.iter().filter(|ok| !**ok).count(), 1);
    assert!(!back[9]);

    let raw: Vec<bool> = db
        .scan_prefix("op/")
        .raw()
        .map(|item| item.is_ok())
        .collect();
    assert_eq!(raw.iter().filter(|ok| !**ok).count(), 1);
    assert!(!raw[10]);
    assert!(db.find_raw("op/10").is_err());
    assert!(db.find_raw("op/09").unwrap().is_some());
}
