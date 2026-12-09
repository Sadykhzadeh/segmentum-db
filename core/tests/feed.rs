//! The change feed: what a subscriber is told about each commit.

use std::sync::Arc;
use std::sync::mpsc::TryRecvError;
use std::thread;

use bson::doc;
use segmentum::{Changed, Database, WriteBatch};
use tempfile::tempdir;

fn put(id: &str) -> Changed {
    Changed::Put(id.to_string())
}

fn deleted(id: &str) -> Changed {
    Changed::Deleted(id.to_string())
}

#[test]
fn every_kind_of_commit_is_reported_in_order() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "before" }).unwrap(); // before subscribing: not sent
    let feed = db.subscribe();

    db.insert(doc! { "_id": "a" }).unwrap();
    db.update(doc! { "_id": "a", "v": 2 }).unwrap();
    db.put(doc! { "_id": "b" }).unwrap();
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "c/1" }).unwrap();
    batch.insert(doc! { "_id": "c/2" }).unwrap();
    batch.delete("a");
    db.commit(batch).unwrap();
    assert!(db.delete("b").unwrap());
    assert_eq!(db.delete_prefix("c/").unwrap(), 2);

    let got: Vec<Vec<Changed>> = feed.try_iter().collect();
    assert_eq!(
        got,
        [
            vec![put("a")],
            vec![put("a")],
            vec![put("b")],
            vec![put("c/1"), put("c/2"), deleted("a")],
            vec![deleted("b")],
            vec![deleted("c/1"), deleted("c/2")],
        ]
    );
}

#[test]
fn failed_commits_compactions_and_empty_batches_send_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let feed = db.subscribe();

    assert!(db.insert(doc! { "_id": "a" }).is_err()); // exists
    assert!(db.update(doc! { "_id": "missing" }).is_err());
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "fine" }).unwrap();
    batch.insert(doc! { "_id": "a" }).unwrap(); // fails the whole batch
    assert!(db.commit(batch).is_err());
    db.commit(WriteBatch::new()).unwrap();
    assert!(!db.delete("missing").unwrap());
    assert_eq!(db.delete_prefix("none/").unwrap(), 0);
    db.compact().unwrap();

    assert_eq!(feed.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn several_subscribers_each_get_everything_and_a_dropped_one_is_forgotten() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let first = db.subscribe();
    let second = db.subscribe();
    db.insert(doc! { "_id": "a" }).unwrap();
    drop(second);
    db.insert(doc! { "_id": "b" }).unwrap();
    assert_eq!(first.try_iter().count(), 2);

    drop(first);
    db.insert(doc! { "_id": "c" }).unwrap(); // nobody listens; nothing breaks
    let third = db.subscribe();
    db.insert(doc! { "_id": "d" }).unwrap();
    assert_eq!(third.try_iter().collect::<Vec<_>>(), [vec![put("d")]]);
}

#[test]
fn a_reported_commit_is_visible_and_commits_arrive_in_commit_order() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.set_sync_on_write(false);
    let feed = db.subscribe();

    let writers: Vec<_> = (0..4)
        .map(|t| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for i in 0..200 {
                    db.put(doc! { "_id": format!("t{t}/{i:03}"), "i": i })
                        .unwrap();
                }
            })
        })
        .collect();
    let reader = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            let mut next = [0usize; 4];
            for _ in 0..800 {
                let event = feed.recv().unwrap();
                let [Changed::Put(id)] = &event[..] else {
                    panic!("unexpected {event:?}");
                };
                assert!(db.find(id).unwrap().is_some(), "{id} not visible yet");
                // Each writer's own commits come in the order it made them.
                let t: usize = id[1..2].parse().unwrap();
                assert_eq!(id, &format!("t{t}/{:03}", next[t]));
                next[t] += 1;
            }
            next
        })
    };
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(reader.join().unwrap(), [200; 4]);
}
