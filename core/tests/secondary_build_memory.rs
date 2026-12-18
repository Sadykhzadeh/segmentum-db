//! Building the indexes at open reads the documents a few at a time: the memory
//! it needs does not grow with the size of the documents.

#![cfg(target_os = "linux")]

use bson::doc;
use segmentum::{Database, IndexSpec};
use tempfile::tempdir;

fn peak_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[test]
fn open_with_an_index_does_not_hold_every_large_document_at_once() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("big.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_n", IndexSpec::field("n")).unwrap();
        let blob = "x".repeat(4 * 1024 * 1024);
        for n in 0..40 {
            db.insert(doc! { "_id": format!("d{n:02}"), "n": n, "blob": blob.as_str() })
                .unwrap();
        }
    }
    // Forget the peak of the writes above (160 MB of documents went through).
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = peak_kib();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.indexes()[0].entries, 40);
    let grown = peak_kib().saturating_sub(before);
    assert!(
        grown < 64 * 1024,
        "open grew the peak by {} MiB for 160 MiB of documents",
        grown / 1024
    );
}
