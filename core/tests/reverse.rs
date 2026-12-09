//! Reverse scans, and the last n of a prefix or range.

use std::ops::Bound;

use bson::doc;
use segmentum::{Database, Result};
use tempfile::tempdir;

fn ids(scan: impl Iterator<Item = Result<(String, bson::Document)>>) -> Vec<String> {
    scan.map(|item| item.unwrap().0).collect()
}

fn journal(n: usize) -> (tempfile::TempDir, Database) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a/1" }).unwrap();
    for i in 0..n {
        db.insert(doc! { "_id": format!("op/{i:04}"), "i": i as i64 })
            .unwrap();
    }
    db.insert(doc! { "_id": "op0" }).unwrap(); // after "op/" bytewise, not in it
    db.insert(doc! { "_id": "z" }).unwrap();
    (dir, db)
}

#[test]
fn a_scan_reads_from_either_end() {
    let (_dir, db) = journal(5);
    assert_eq!(
        ids(db.scan_prefix("op/").rev()),
        ["op/0004", "op/0003", "op/0002", "op/0001", "op/0000"]
    );

    // Both ends of one scan meet in the middle and nothing is returned twice.
    let mut scan = db.scan_prefix("op/");
    assert_eq!(scan.len(), 5);
    assert_eq!(scan.next().unwrap().unwrap().0, "op/0000");
    assert_eq!(scan.next_back().unwrap().unwrap().0, "op/0004");
    assert_eq!(scan.len(), 3);
    assert_eq!(ids(scan.by_ref().rev()), ["op/0003", "op/0002", "op/0001"]);
    assert!(scan.next().is_none() && scan.next_back().is_none());

    assert_eq!(
        ids(db.range("op/0001".."op/0003").rev()),
        ["op/0002", "op/0001"]
    );
}

#[test]
fn the_last_n_of_a_prefix() {
    let (_dir, db) = journal(50);
    assert_eq!(
        ids(db.scan_prefix_last("op/", 3)),
        ["op/0047", "op/0048", "op/0049"]
    );
    assert_eq!(
        ids(db.scan_prefix_last("op/", 3).rev()),
        ["op/0049", "op/0048", "op/0047"]
    );
    assert_eq!(db.scan_prefix_last("op/", 0).len(), 0);
    assert_eq!(db.scan_prefix_last("op/", 1000).len(), 50);
    assert_eq!(db.scan_prefix_last("nothing/", 3).len(), 0);
    assert_eq!(ids(db.scan_prefix_last("", 2)), ["op0", "z"]);
    // The documents are read and verified like any scan's.
    let (_, last) = db.scan_prefix_last("op/", 1).next().unwrap().unwrap();
    assert_eq!(last.get_i64("i").unwrap(), 49);
}

#[test]
fn the_last_n_of_a_range() {
    let (_dir, db) = journal(10);
    assert_eq!(
        ids(db.range_last("op/0002".."op/0006", 2)),
        ["op/0004", "op/0005"]
    );
    assert_eq!(
        ids(db.range_last("op/0002"..="op/0006", 2)),
        ["op/0005", "op/0006"]
    );
    assert_eq!(ids(db.range_last(.."b", 5)), ["a/1"]);
    assert_eq!(ids(db.range_last("op0".., 5)), ["op0", "z"]);
    // Backwards and empty ranges are empty, not a panic.
    assert_eq!(db.range_last("z".."a", 5).len(), 0);
    assert_eq!(
        db.range_last((Bound::Excluded("k"), Bound::Excluded("k")), 5)
            .len(),
        0
    );
}

/// The end of a prefix is found by code point, so prefixes that end in the
/// last character before the surrogate gap, in the last character of all, or
/// in multi-byte characters bound their run of keys exactly.
#[test]
fn the_last_n_of_a_prefix_with_awkward_last_characters() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let keys = [
        "a\u{D7FF}",
        "a\u{D7FF}x",
        "a\u{E000}",
        "a\u{10FFFF}",
        "a\u{10FFFF}\u{10FFFF}",
        "a\u{10FFFF}z",
        "b",
        "é",
        "éa",
        "ê",
    ];
    for key in keys {
        db.insert(doc! { "_id": key }).unwrap();
    }
    for prefix in ["a", "a\u{D7FF}", "a\u{10FFFF}", "\u{10FFFF}", "é", "b", ""] {
        let mut want: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|k| k.starts_with(prefix))
            .collect();
        want.sort();
        for n in 0..=want.len() + 1 {
            let expected: Vec<&str> = want[want.len().saturating_sub(n)..].to_vec();
            assert_eq!(
                ids(db.scan_prefix_last(prefix, n)),
                expected,
                "{prefix:?} {n}"
            );
        }
        assert_eq!(ids(db.scan_prefix(prefix)), want, "{prefix:?}");
    }
}
