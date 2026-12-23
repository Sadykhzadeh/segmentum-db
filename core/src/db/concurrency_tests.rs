//! Tests of the locking design that need to look inside the database: they
//! stop a writer inside its fsync, poison the locks and hold on to the file a
//! compaction replaces.

use std::io::{Seek, SeekFrom};
use std::sync::mpsc;
use std::time::Duration;

use bson::doc;
use tempfile::tempdir;

use super::*;

/// Long enough that only a real deadlock can exceed it.
const PATIENCE: Duration = Duration::from_secs(60);

#[test]
fn database_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Database>();
    assert_send_sync::<Arc<Database>>();
}

/// Runs `f` on its own thread and fails the test if it does not finish, which
/// is what waiting on the writer would look like.
fn finishes<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(PATIENCE)
        .unwrap_or_else(|_| panic!("{what} did not finish while a writer was inside its fsync"))
}

#[test]
fn readers_do_not_wait_for_a_writer_that_is_inside_its_fsync() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.insert(doc! { "_id": "ws/a/1", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "ws/a/2", "v": 2 }).unwrap();

    // The next commit stops after it has written its frame and before it syncs.
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    *db.hooks.before_sync.lock().unwrap() = Some(Arc::new(move || {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let writer = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || {
            let mut batch = WriteBatch::new();
            batch.insert(doc! { "_id": "ws/a/3", "v": 3 }).unwrap();
            batch.delete("ws/a/1");
            db.commit(batch).unwrap();
        })
    };
    entered_rx.recv_timeout(PATIENCE).unwrap();
    // The hook has been picked up; later commits must not stop in it.
    *db.hooks.before_sync.lock().unwrap() = None;

    // The writer is now inside its fsync, holding the writer mutex.
    assert!(db.writer.try_lock().is_err());
    {
        let db = Arc::clone(&db);
        finishes("the reads", move || {
            // Nothing of the commit is visible before it is durable...
            assert!(db.find("ws/a/1").unwrap().is_some());
            assert!(db.find("ws/a/3").unwrap().is_none());
            assert_eq!(db.count(), 2);
            assert_eq!(db.list(), vec!["ws/a/1".to_string(), "ws/a/2".to_string()]);
            // ...and everything that is not the commit can be read and checked.
            assert_eq!(db.get_all_documents().unwrap().len(), 2);
            assert!(db.verify().unwrap().is_clean());
            assert_eq!(db.info().unwrap().document_count, 2);
            db.sync().unwrap();
        });
    }

    release_tx.send(()).unwrap();
    writer.join().unwrap();
    // Once the fsync is over, the whole batch appears.
    assert!(db.find("ws/a/1").unwrap().is_none());
    assert!(db.find("ws/a/3").unwrap().is_some());
    assert_eq!(db.count(), 2);
}

#[test]
fn a_writer_inside_its_fsync_blocks_other_writers_and_not_readers() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.insert(doc! { "_id": "seed" }).unwrap();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    *db.hooks.before_sync.lock().unwrap() = Some(Arc::new(move || {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let first = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.insert(doc! { "_id": "first" }).unwrap())
    };
    entered_rx.recv_timeout(PATIENCE).unwrap();
    *db.hooks.before_sync.lock().unwrap() = None;

    let (second_tx, second_rx) = mpsc::channel();
    let second = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || {
            db.insert(doc! { "_id": "second" }).unwrap();
            second_tx.send(()).unwrap();
        })
    };
    // Give the second writer every chance to get in; it must not.
    assert!(second_rx.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(db.find("seed").unwrap().is_some());

    release_tx.send(()).unwrap();
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(db.count(), 3);
}

#[test]
fn a_panic_inside_a_commit_leaves_no_frame_and_later_calls_still_work() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "kept", "v": 1 }).unwrap();
    // The end of the log; the file is longer while zeros are preallocated.
    let len = db.read_state().len;

    // Panic after the frame is written and before it is synced, with the
    // writer mutex held.
    *db.hooks.before_sync.lock().unwrap() = Some(Arc::new(|| panic!("injected panic")));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.insert(doc! { "_id": "lost", "v": 2 })
    }));
    assert!(crashed.is_err());
    *db.hooks.before_sync.lock().unwrap() = None;
    assert!(
        db.writer.is_poisoned(),
        "the panic must have poisoned the mutex"
    );

    // The frame was cut back while unwinding, and the database carries on.
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    assert!(db.find("lost").unwrap().is_none());
    db.insert(doc! { "_id": "after", "v": 3 }).unwrap();
    db.update(doc! { "_id": "kept", "v": 10 }).unwrap();
    assert!(db.delete("after").unwrap());
    db.compact().unwrap();
    assert_eq!(db.list(), vec!["kept".to_string()]);
    assert!(db.verify().unwrap().is_clean());
    drop(db);

    let db = Database::open(&path).unwrap();
    assert!(db.recovery().is_none());
    assert_eq!(db.list(), vec!["kept".to_string()]);
    assert_eq!(db.find("kept").unwrap().unwrap().get_i32("v").unwrap(), 10);
}

#[test]
fn a_poisoned_state_lock_does_not_make_later_calls_panic() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();

    // A thread that panics while it holds the lock for writing, and one that
    // panics while it holds it for reading.
    std::thread::scope(|scope| {
        let write = scope.spawn(|| {
            let _guard = db.write_state();
            panic!("injected panic");
        });
        assert!(write.join().is_err());
    });
    assert!(db.state.is_poisoned());
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            let _guard = db.read_state();
            panic!("injected panic");
        });
        assert!(read.join().is_err());
    });

    assert_eq!(db.find("a").unwrap().unwrap().get_i32("v").unwrap(), 1);
    db.insert(doc! { "_id": "b" }).unwrap();
    assert_eq!(db.count(), 2);
    db.compact().unwrap();
    assert_eq!(db.list(), vec!["a".to_string(), "b".to_string()]);
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn a_poisoned_writer_mutex_does_not_make_later_calls_panic() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    std::thread::scope(|scope| {
        let t = scope.spawn(|| {
            let _guard = db.lock_writer();
            panic!("injected panic");
        });
        assert!(t.join().is_err());
    });
    assert!(db.writer.is_poisoned());
    db.insert(doc! { "_id": "a" }).unwrap();
    assert!(db.delete("a").unwrap());
    db.compact().unwrap();
    assert_eq!(db.count(), 0);
}

#[test]
fn the_file_cursor_does_not_matter() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();

    let files = Arc::clone(&db.read_state().files);
    // Move the cursors of the write handle and of every read handle around:
    // nothing may depend on where they are.
    let mut cursors: Vec<&File> = files.readers.iter().collect();
    cursors.push(&files.write);
    for position in [0, 3, 40, 1 << 20] {
        for mut cursor in cursors.iter().copied() {
            cursor.seek(SeekFrom::Start(position)).unwrap();
        }
        db.insert(doc! { "_id": format!("k{position}"), "v": 2 })
            .unwrap();
        assert!(db.find("a").unwrap().is_some());
        for mut cursor in cursors.iter().copied() {
            cursor.seek(SeekFrom::Start(position)).unwrap();
        }
        assert!(db.find(&format!("k{position}")).unwrap().is_some());
        assert!(db.verify().unwrap().is_clean());
    }
    for mut cursor in cursors.iter().copied() {
        cursor.seek(SeekFrom::End(0)).unwrap();
    }
    db.compact().unwrap();
    drop(cursors);
    drop(files);
    drop(db);

    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 5);
    assert!(db.verify().unwrap().is_clean());
}

/// What the platform does with a file that a compaction replaces while a
/// reader still has it open: the reader keeps the old bytes, the path names
/// the new file, and writes go to the new file.
#[test]
fn the_replaced_file_stays_readable_through_a_handle_taken_before_compaction() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1, "pad": "x".repeat(500) })
        .unwrap();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
    for v in 3..40 {
        db.update(doc! { "_id": "a", "v": v, "pad": "x".repeat(500) })
            .unwrap();
    }
    let (old_files, old_entry, old_len) = {
        let state = db.read_state();
        (
            Arc::clone(&state.files),
            *state.index.get("a").unwrap(),
            state.len,
        )
    };
    let expected = db.find("a").unwrap().unwrap();
    // The log ends at `old_len`; the file can be longer, by preallocated zeros.
    let old_file_len = old_files.write.metadata().unwrap().len();
    assert!(old_file_len >= old_len);

    db.compact().unwrap();

    // The path is the new, smaller file...
    let new_len = std::fs::metadata(&path).unwrap().len();
    assert!(new_len < old_len);
    assert!(!Arc::ptr_eq(&old_files, &db.read_state().files));
    // ...the old handle still reads the old file, the old bytes in full...
    assert_eq!(old_files.write.metadata().unwrap().len(), old_file_len);
    assert_eq!(
        read_checked::<Document>(old_files.reader(), "a", old_entry).unwrap(),
        expected
    );
    assert!(
        verify_handle(old_files.reader(), old_len, &snapshot::path_of(&path), None)
            .unwrap()
            .is_clean()
    );
    // ...and new writes go to the new file only.
    db.insert(doc! { "_id": "c" }).unwrap();
    assert_eq!(old_files.write.metadata().unwrap().len(), old_file_len);
    assert!(std::fs::metadata(&path).unwrap().len() > new_len);

    // The database stays locked.
    assert!(Database::open(&path).is_err());
    drop(db);
    // Whoever still holds the old file holds the lock too (the lock file does
    // not change with the data file): the path can be opened again once the
    // last of them is gone.
    assert!(Database::open(&path).is_err());
    assert_eq!(old_files.write.metadata().unwrap().len(), old_file_len);
    drop(old_files);
    let reopened = Database::open(&path).unwrap();
    assert_eq!(reopened.count(), 3);
}
