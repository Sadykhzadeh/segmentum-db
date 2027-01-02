//! `Database::take`: a delete that returns the document it removed.

use std::collections::{BTreeMap, HashSet};
use std::thread;

use bson::{Bson, Document, doc};
use segmentum::{Changed, Database, DbError, IndexSpec};
use tempfile::tempdir;

#[test]
fn take_returns_the_document_and_removes_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("take.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    let feed = db.subscribe();

    assert_eq!(db.take("a").unwrap(), Some(doc! { "_id": "a", "v": 1 }));
    assert_eq!(feed.try_recv().unwrap(), [Changed::Deleted("a".into())]);
    assert!(!db.contains("a"));

    let len = db.info().unwrap().file_size_bytes;
    assert_eq!(db.take("a").unwrap(), None);
    assert_eq!(db.info().unwrap().file_size_bytes, len);
    assert!(feed.try_recv().is_err());
}

#[test]
fn take_on_a_read_only_handle_is_refused_even_for_a_missing_id() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("ro.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    db.close().unwrap();

    let db = Database::open_read_only(&path).unwrap();
    assert!(matches!(db.take("a"), Err(DbError::ReadOnly)));
    assert!(matches!(db.take("b"), Err(DbError::ReadOnly)));
    assert!(db.contains("a"));
}

/// Random inserts, puts and takes against a map, with a unique and a plain
/// index, across reopens.
#[test]
fn take_agrees_with_a_map_and_keeps_the_indexes_across_reopens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("model.sdb");
    let mut db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    db.create_index("by_serial", IndexSpec::field("serial").unique())
        .unwrap();
    db.create_index("by_group", IndexSpec::field("group"))
        .unwrap();

    let mut model: BTreeMap<String, Document> = BTreeMap::new();
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for step in 0..3000_i64 {
        let id = format!("id{:02}", next(20));
        match next(3) {
            0 => assert_eq!(db.take(&id).unwrap(), model.remove(&id), "step {step}"),
            _ => {
                let doc = doc! { "_id": &id, "serial": step, "group": next(4) as i32 };
                db.put(doc.clone()).unwrap();
                model.insert(id, doc);
            }
        }
        if step % 500 == 499 {
            db.close().unwrap();
            db = Database::open(&path).unwrap();
            db.set_sync_on_write(false);
        }
        if step % 100 == 99 {
            assert_eq!(db.ids(), model.keys().cloned().collect::<Vec<_>>());
            assert_eq!(db.count_index("by_serial", ..).unwrap(), model.len());
            for group in 0..4 {
                let want: Vec<&String> = model
                    .iter()
                    .filter(|(_, d)| d.get_i32("group").unwrap() == group)
                    .map(|(id, _)| id)
                    .collect();
                let got = db.ids_by("by_group", &Bson::Int32(group)).unwrap();
                assert_eq!(got.iter().collect::<Vec<_>>(), want, "step {step}");
            }
        }
    }
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn a_taken_unique_value_is_free_again() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("unique.sdb")).unwrap();
    db.create_index("by_email", IndexSpec::field("email").unique())
        .unwrap();
    db.insert(doc! { "_id": "a", "email": "x@y" }).unwrap();
    db.take("a").unwrap().unwrap();
    db.insert(doc! { "_id": "b", "email": "x@y" }).unwrap();
}

#[test]
fn threads_that_take_the_same_ids_get_each_document_once() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("jobs.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..200 {
        db.insert(doc! { "_id": format!("job/{n:03}") }).unwrap();
    }
    let ids = db.ids();
    let taken: Vec<Document> = thread::scope(|s| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    ids.iter()
                        .filter_map(|id| db.take(id).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    let distinct: HashSet<&str> = taken.iter().map(|d| d.get_str("_id").unwrap()).collect();
    assert_eq!((taken.len(), distinct.len()), (200, 200));
    assert_eq!(db.count(), 0);
}
