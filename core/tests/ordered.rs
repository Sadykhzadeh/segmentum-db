//! The ordered index and the read API built on it: `scan_prefix`, `range`,
//! `ids`, `ids_with_prefix`, `count_prefix`, and the order of `list` and
//! `get_all_documents`.

use std::ops::Bound::{Excluded, Included, Unbounded};

use bson::{Document, doc};
use segmentum_core::DbError;
use segmentum_core::{Database, Result, Scan, WriteBatch};
use tempfile::{TempDir, tempdir};

/// Ids that exercise byte order: ASCII, a multi-byte character, one beyond the
/// basic plane, ids that are prefixes of each other, and the empty-looking
/// edges around `/`.
const IDS: &[&str] = &[
    "ws/a",
    "ws/a/1",
    "ws/a/10",
    "ws/a/2",
    "ws/ab",
    "ws/b/1",
    "ws/b/2",
    "ws0",
    "ws",
    "z",
    "\u{e9}",
    "\u{20ac}/x",
    "\u{1f980}",
    "~",
    "A",
    "a",
];

fn database(ids: &[&str]) -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    // Insert in a scrambled order: the index must sort, not the writer.
    let mut order: Vec<&&str> = ids.iter().collect();
    order.sort_by_key(|id| id.bytes().rev().collect::<Vec<u8>>());
    for id in order {
        db.insert(doc! { "_id": *id, "len": id.len() as i64 })
            .unwrap();
    }
    (db, dir)
}

fn sorted_ids() -> Vec<String> {
    let mut ids: Vec<String> = IDS.iter().map(|s| s.to_string()).collect();
    // `str` ordering is bytewise, which is what the index must give.
    ids.sort();
    ids
}

fn ids_of(scan: Scan) -> Vec<String> {
    scan.map(|item| item.unwrap().0).collect()
}

fn expect<'a>(ids: &'a [String], keep: impl Fn(&str) -> bool + 'a) -> Vec<String> {
    ids.iter().filter(|id| keep(id)).cloned().collect()
}

#[test]
fn list_ids_and_documents_come_in_bytewise_key_order() {
    let (db, _dir) = database(IDS);
    let expected = sorted_ids();
    // Sanity of the fixture: bytewise order really differs from insertion order
    // and puts the multi-byte characters after the ASCII ones.
    assert_eq!(expected[0], "A");
    assert_eq!(expected.last().unwrap(), "\u{1f980}");

    assert_eq!(db.list(), expected);
    assert_eq!(db.ids(), expected);
    let docs = db.get_all_documents().unwrap();
    let from_docs: Vec<String> = docs
        .iter()
        .map(|d| d.get_str("_id").unwrap().to_string())
        .collect();
    assert_eq!(from_docs, expected);
    assert_eq!(ids_of(db.scan_prefix("")), expected);
}

#[test]
fn scan_prefix_returns_exactly_the_matching_ids_in_order() {
    let (db, _dir) = database(IDS);
    let all = sorted_ids();
    for prefix in [
        "",
        "w",
        "ws",
        "ws/",
        "ws/a",
        "ws/a/",
        "ws/a/1",
        "ws/b",
        "ws/b/2",
        "ws/c",
        "z",
        "zz",
        "\u{e9}",
        "\u{20ac}",
        "\u{20ac}/",
        "\u{1f980}",
        "~",
        "A",
        "a",
        "a ",
        "\u{10ffff}",
        "\0",
    ] {
        let expected = expect(&all, |id| id.starts_with(prefix));
        assert_eq!(ids_of(db.scan_prefix(prefix)), expected, "scan {prefix:?}");
        assert_eq!(db.ids_with_prefix(prefix), expected, "ids {prefix:?}");
        assert_eq!(db.count_prefix(prefix), expected.len(), "count {prefix:?}");
    }
    // The empty prefix is everything; a prefix nothing starts with is empty.
    assert_eq!(db.count_prefix(""), IDS.len());
    assert_eq!(db.scan_prefix("nothing/here/").count(), 0);
    assert!(db.ids_with_prefix("nothing/here/").is_empty());
    assert_eq!(db.count_prefix("nothing/here/"), 0);
    // An id is a prefix of itself.
    assert_eq!(ids_of(db.scan_prefix("ws/a/2")), ["ws/a/2"]);
}

#[test]
fn scan_items_are_the_documents_that_find_returns() {
    let (db, _dir) = database(IDS);
    for item in db.scan_prefix("ws/") {
        let (id, doc) = item.unwrap();
        assert_eq!(db.find(&id).unwrap().unwrap(), doc);
        assert_eq!(doc.get_str("_id").unwrap(), id);
        assert_eq!(doc.get_i64("len").unwrap(), id.len() as i64);
    }
    // An empty database scans to nothing.
    let (empty, _dir) = database(&[]);
    assert_eq!(empty.scan_prefix("").count(), 0);
    assert_eq!(empty.range(..).count(), 0);
    assert!(empty.ids().is_empty());
    assert!(empty.get_all_documents().unwrap().is_empty());
}

#[test]
fn scan_knows_its_length_and_can_be_collected_into_a_result() {
    let (db, _dir) = database(IDS);
    let scan = db.scan_prefix("ws/a");
    assert_eq!(scan.len(), 5);
    let docs: Result<Vec<(String, Document)>> = db.scan_prefix("ws/a").collect();
    assert_eq!(docs.unwrap().len(), 5);
}

#[test]
fn range_accepts_the_standard_forms() {
    let (db, _dir) = database(IDS);
    let all = sorted_ids();
    let inside = |lo: Option<(&str, bool)>, hi: Option<(&str, bool)>| {
        expect(&all, |id| {
            let after = match lo {
                None => true,
                Some((b, true)) => id >= b,
                Some((b, false)) => id > b,
            };
            let before = match hi {
                None => true,
                Some((b, true)) => id <= b,
                Some((b, false)) => id < b,
            };
            after && before
        })
    };

    assert_eq!(
        ids_of(db.range("ws/a".."ws/b")),
        inside(Some(("ws/a", true)), Some(("ws/b", false)))
    );
    assert_eq!(
        ids_of(db.range("ws/a/1"..="ws/a/2")),
        inside(Some(("ws/a/1", true)), Some(("ws/a/2", true)))
    );
    assert_eq!(
        ids_of(db.range("ws/b/1"..)),
        inside(Some(("ws/b/1", true)), None)
    );
    assert_eq!(ids_of(db.range(.."ws")), inside(None, Some(("ws", false))));
    assert_eq!(ids_of(db.range(..="ws")), inside(None, Some(("ws", true))));
    assert_eq!(ids_of(db.range(..)), all);
    assert_eq!(
        ids_of(db.range((Excluded("ws/a"), Included("ws/ab")))),
        inside(Some(("ws/a", false)), Some(("ws/ab", true)))
    );
    assert_eq!(
        ids_of(db.range((Excluded("ws/a"), Unbounded))),
        inside(Some(("ws/a", false)), None)
    );
    assert_eq!(
        ids_of(db.range((Included("ws/a/1"), Excluded("ws/a/2")))),
        ["ws/a/1", "ws/a/10"]
    );
    // Bounds need not be ids.
    assert_eq!(ids_of(db.range("ws/a/15".."ws/a/3")), ["ws/a/2"]);
}

#[test]
fn empty_and_backwards_ranges_are_empty_and_never_panic() {
    let (db, _dir) = database(IDS);
    assert_eq!(db.range("ws/b".."ws/a").count(), 0);
    assert_eq!(db.range("ws/a".."ws/a").count(), 0);
    assert_eq!(db.range("ws/a"..="ws/a").count(), 1);
    assert_eq!(db.range("ws/b"..="ws/a").count(), 0);
    assert_eq!(db.range((Excluded("ws/a"), Excluded("ws/a"))).count(), 0);
    assert_eq!(db.range((Excluded("ws/a"), Included("ws/a"))).count(), 0);
    assert_eq!(db.range((Included("ws/a"), Excluded("ws/a"))).count(), 0);
    assert_eq!(db.range((Excluded("ws/b"), Excluded("ws/a"))).count(), 0);
    assert_eq!(db.range("\u{10ffff}"..).count(), 0);
}

#[test]
fn updates_deletes_and_batches_keep_the_order() {
    let (db, _dir) = database(&["a", "c", "e"]);
    db.insert(doc! { "_id": "b" }).unwrap();
    db.delete("c").unwrap();
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "d" }).unwrap();
    batch.insert(doc! { "_id": "c" }).unwrap();
    batch.delete("a");
    db.commit(batch).unwrap();
    db.update(doc! { "_id": "e", "v": 1 }).unwrap();
    assert_eq!(db.list(), ["b", "c", "d", "e"]);
    assert_eq!(ids_of(db.range("b".."e")), ["b", "c", "d"]);
    db.compact().unwrap();
    assert_eq!(db.list(), ["b", "c", "d", "e"]);
    assert_eq!(db.get_all_documents().unwrap().len(), 4);
}

#[test]
fn the_order_survives_a_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    {
        let db = Database::open(&path).unwrap();
        for id in IDS {
            db.insert(doc! { "_id": *id }).unwrap();
        }
        db.delete("ws/ab").unwrap();
    }
    let db = Database::open(&path).unwrap();
    let mut expected = sorted_ids();
    expected.retain(|id| id != "ws/ab");
    assert_eq!(db.list(), expected);
    assert_eq!(
        ids_of(db.scan_prefix("ws/a")),
        ["ws/a", "ws/a/1", "ws/a/10", "ws/a/2"]
    );
}

#[test]
fn a_scan_is_a_snapshot_and_survives_what_happens_after_it() {
    let (db, _dir) = database(&["k/1", "k/2", "k/3", "other"]);
    let mut scan = db.scan_prefix("k/");
    // Read one, then change everything under the prefix, then compact.
    assert_eq!(scan.next().unwrap().unwrap().0, "k/1");
    db.update(doc! { "_id": "k/2", "v": "new" }).unwrap();
    assert!(db.delete("k/3").unwrap());
    db.insert(doc! { "_id": "k/4" }).unwrap();
    db.compact().unwrap();

    // The snapshot still lists k/2 and k/3, and reads them from the file it
    // was taken from: k/2 as it was, k/3 although it is deleted now.
    let (id, doc) = scan.next().unwrap().unwrap();
    assert_eq!((id.as_str(), doc.get("v")), ("k/2", None));
    let (id, doc) = scan.next().unwrap().unwrap();
    assert_eq!(id, "k/3");
    assert_eq!(doc.get_str("_id").unwrap(), "k/3");
    assert!(scan.next().is_none());

    // A new scan sees the current state.
    assert_eq!(ids_of(db.scan_prefix("k/")), ["k/1", "k/2", "k/4"]);
    assert_eq!(
        db.find("k/2").unwrap().unwrap().get_str("v").unwrap(),
        "new"
    );
}

#[test]
fn a_scan_outlives_the_database_value_and_can_cross_threads() {
    let (db, dir) = database(&["a", "b"]);
    let scan = db.scan_prefix("");
    let handle = std::thread::spawn(move || scan.map(|i| i.unwrap().0).collect::<Vec<_>>());
    assert_eq!(handle.join().unwrap(), ["a", "b"]);

    // A scan that is still alive keeps the file open and locked.
    let scan = db.scan_prefix("");
    drop(db);
    assert!(Database::open(dir.path().join("db.sdb")).is_err());
    assert_eq!(scan.count(), 2);
    assert!(Database::open(dir.path().join("db.sdb")).is_ok());
}

/// Damage that appears after open must be reported by the scan item it hits,
/// and only that item. The data file is not locked (the lock is a separate
/// file), so a second handle can damage it, as a failing disk would.
#[test]
fn a_damaged_document_is_an_error_item_and_the_scan_goes_on() {
    use std::io::{Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    let second_frame = std::fs::metadata(&path).unwrap().len();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
    db.insert(doc! { "_id": "c", "v": 3 }).unwrap();

    // Flip a byte inside the document of "b": frame header, kind, key length,
    // key, document length, then the document.
    let at = second_frame + 8 + 1 + 2 + 1 + 4 + 6;
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[0xAB]).unwrap();
    drop(f);

    let items: Vec<_> = db.scan_prefix("").collect();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].as_ref().unwrap().0, "a");
    assert!(
        matches!(&items[1], Err(DbError::CorruptedData { .. })),
        "{items:?}"
    );
    assert_eq!(items[2].as_ref().unwrap().0, "c");
    // Collecting into a Result stops at the damage.
    let all: Result<Vec<_>> = db.scan_prefix("").collect();
    assert!(matches!(all, Err(DbError::CorruptedData { .. })));
    assert!(matches!(
        db.get_all_documents(),
        Err(DbError::CorruptedData { .. })
    ));
    // Reading only ids touches no document.
    assert_eq!(db.ids(), ["a", "b", "c"]);
}
