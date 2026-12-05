//! Many threads on one `Arc<Database>`: readers while a writer commits, with
//! and without compactions running.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use bson::{Document, doc};
use segmentum_core::{Database, WriteBatch};
use tempfile::tempdir;

const KEYS: usize = 10;

/// The document a writer stores as version `n` of key `k`: everything in it
/// follows from the two numbers, so a reader can tell a document that was
/// really committed from one that was torn, mixed or invented.
fn version(k: usize, n: i64) -> Document {
    doc! {
        "_id": format!("ws/repo/{k}"),
        "k": k as i64,
        "n": n,
        "check": n * 31 + k as i64,
        "pad": "p".repeat((n % 50) as usize),
    }
}

fn assert_committed(doc: &Document, k: usize) -> i64 {
    assert_eq!(doc.get_i64("k").unwrap(), k as i64);
    let n = doc.get_i64("n").unwrap();
    assert_eq!(doc.get_i64("check").unwrap(), n * 31 + k as i64, "{doc}");
    assert_eq!(doc.get_str("pad").unwrap().len(), (n % 50) as usize);
    n
}

/// Readers hammer `find` while the writer moves every key through `commits`
/// versions in batches; `compactor` adds compactions on a third thread.
fn run(readers: usize, commits: i64, sync: bool, compactor: bool) {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.set_sync_on_write(sync);
    let mut batch = WriteBatch::new();
    for k in 0..KEYS {
        batch.insert(version(k, 0)).unwrap();
    }
    db.commit(batch).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for r in 0..readers {
        let (db, done, reads) = (Arc::clone(&db), Arc::clone(&done), Arc::clone(&reads));
        threads.push(thread::spawn(move || {
            // Per key, the versions this reader has seen never go backwards.
            let mut seen = [0i64; KEYS];
            let mut k = r % KEYS;
            while !done.load(Ordering::Relaxed) {
                let doc = db.find(&format!("ws/repo/{k}")).unwrap().unwrap();
                let n = assert_committed(&doc, k);
                assert!(n >= seen[k], "key {k} went back from {} to {n}", seen[k]);
                seen[k] = n;
                reads.fetch_add(1, Ordering::Relaxed);
                k = (k + 1) % KEYS;
            }
        }));
    }
    if compactor {
        let (db, done) = (Arc::clone(&db), Arc::clone(&done));
        threads.push(thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                db.compact().unwrap();
                // The writer mutex is not fair: a thread that takes it again at
                // once can keep every other writer out for a long time.
                thread::sleep(Duration::from_micros(500));
            }
        }));
    }

    // Commit at least `commits` versions, and go on until the readers have
    // read a fair number of documents, so the two really overlap.
    let wanted = readers * 200;
    let mut n = 0;
    while n < commits || (reads.load(Ordering::Relaxed) < wanted && n < commits * 100) {
        n += 1;
        let mut batch = WriteBatch::new();
        for k in 0..KEYS {
            batch.update(version(k, n));
        }
        db.commit(batch).unwrap();
    }
    assert!(
        reads.load(Ordering::Relaxed) >= wanted,
        "the readers did not get to run: {} reads in {n} commits",
        reads.load(Ordering::Relaxed)
    );
    done.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }

    for k in 0..KEYS {
        let doc = db.find(&format!("ws/repo/{k}")).unwrap().unwrap();
        assert_eq!(assert_committed(&doc, k), n);
    }
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    assert_eq!(db.count(), KEYS);
}

#[test]
fn readers_see_only_committed_documents_while_a_writer_commits() {
    run(6, 400, false, false);
}

#[test]
fn readers_see_only_committed_documents_with_fsync_on() {
    run(4, 40, true, false);
}

#[test]
fn readers_see_only_committed_documents_while_compactions_run() {
    run(6, 300, false, true);
}

#[test]
fn many_threads_inserting_and_reading_lose_nothing() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.set_sync_on_write(false);
    let writers = 4;
    let per_writer = 200;
    let threads: Vec<_> = (0..writers)
        .map(|w| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for i in 0..per_writer {
                    let id = format!("w{w}/{i}");
                    db.insert(doc! { "_id": &id, "w": w as i64, "i": i as i64 })
                        .unwrap();
                    // A thread sees its own commit as soon as insert returns.
                    let doc = db.find(&id).unwrap().unwrap();
                    assert_eq!(doc.get_i64("i").unwrap(), i as i64);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(db.count(), writers * per_writer);
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    assert_eq!(db.count(), writers * per_writer);
}
