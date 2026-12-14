//! `Database::update_with`: a read, a change and a write with no other write
//! in between.

use std::sync::Arc;

use bson::{Bson, doc};
use segmentum::{CompactionPolicy, Database, DbError, Options};
use tempfile::tempdir;

/// Threads that each increment a counter never lose an increment, also while
/// automatic compactions keep replacing the file under them.
#[test]
fn concurrent_increments_are_not_lost() {
    for compaction in [None, Some(CompactionPolicy::new(0.1, 4096))] {
        increment_from_eight_threads(compaction);
    }
}

fn increment_from_eight_threads(compaction: Option<CompactionPolicy>) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("counter.sdb");
    let db =
        Arc::new(Database::open_with(&path, Options::new().auto_compaction(compaction)).unwrap());
    let id = db.database_id();
    db.set_sync_on_write(false);
    db.insert(doc! { "_id": "n", "n": 0_i64 }).unwrap();

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    assert!(
                        db.update_with("n", |doc| {
                            let n = doc.get_i64("n").unwrap();
                            // Give another writer the chance to get in between.
                            std::thread::yield_now();
                            doc.insert("n", n + 1);
                        })
                        .unwrap()
                    );
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(db.find("n").unwrap().unwrap().get_i64("n").unwrap(), 1600);
    if compaction.is_some() {
        assert_ne!(db.database_id(), id, "no compaction ran");
    }
}

/// The `_id` stays, an ObjectId one too, whatever the closure does with it.
#[test]
fn the_id_is_kept() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("id.sdb")).unwrap();
    let oid = db.insert(doc! { "v": 1 }).unwrap();
    db.insert(doc! { "_id": "s", "v": 1 }).unwrap();

    db.update_with(&oid, |doc| {
        doc.remove("_id");
        doc.insert("v", 2);
    })
    .unwrap();
    db.update_with("s", |doc| {
        doc.insert("_id", "other");
    })
    .unwrap();

    let doc = db.find(&oid).unwrap().unwrap();
    assert!(matches!(doc.get("_id"), Some(Bson::ObjectId(_))));
    assert_eq!(doc.keys().next().unwrap(), "_id", "the _id stays first");
    assert_eq!(doc.get_i32("v").unwrap(), 2);
    assert_eq!(db.find("s").unwrap().unwrap().get_str("_id").unwrap(), "s");
    assert!(!db.contains("other"));
    assert_eq!(db.count(), 2);
}

/// A missing id calls nothing and writes nothing; a document the closure makes
/// too large is refused and leaves the stored one; a panic writes nothing and
/// the database goes on working.
#[test]
fn missing_ids_errors_and_panics_write_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("errors.sdb")).unwrap();
    let len = db.info().unwrap().file_size_bytes;
    assert!(!db.update_with("missing", |_| panic!("not called")).unwrap());
    assert_eq!(db.info().unwrap().file_size_bytes, len);

    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    let err = db
        .update_with("a", |doc| {
            doc.insert("big", "x".repeat(17 * 1024 * 1024));
        })
        .unwrap_err();
    assert!(matches!(err, DbError::DocumentTooLarge { .. }), "{err}");
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 1);

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.update_with("a", |doc| {
            doc.insert("v", 2);
            panic!("in the closure");
        })
    }));
    assert!(panicked.is_err());
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 1);
    assert!(
        db.update_with("a", |doc| {
            doc.insert("v", 3);
        })
        .unwrap()
    );
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 3);
}

/// A change made with `update_with` reaches the change feed like an update;
/// a call that finds nothing sends nothing.
#[test]
fn the_change_feed_reports_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("feed.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    let feed = db.subscribe();
    assert!(!db.update_with("missing", |_| {}).unwrap());
    assert!(
        db.update_with("a", |doc| {
            doc.insert("v", 2);
        })
        .unwrap()
    );
    assert_eq!(feed.recv().unwrap(), [segmentum::Changed::Put("a".into())]);
    assert!(feed.try_recv().is_err(), "one message, for the change only");
}
