//! Online backup: a consistent copy of an open database, with its own snapshot.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bson::doc;
use common::{State, state_of};
use segmentum::{Database, Options, SnapshotStatus, WriteBatch};
use tempfile::tempdir;

#[test]
fn a_backup_is_the_committed_state_and_opens_from_its_own_snapshot() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let copy = dir.path().join("copy.sdb");
    let mut db = Database::open(&path).unwrap();
    for i in 0..300 {
        db.insert(doc! { "_id": format!("k/{i:04}"), "v": i })
            .unwrap();
    }
    db.delete_prefix("k/01").unwrap();
    db.put(doc! { "_id": "k/0005", "v": "replaced" }).unwrap();
    let state = state_of(&mut db);

    let len = db.backup(&copy).unwrap();
    // The copy is the log; the live file may go on with preallocated zeros.
    assert_eq!(len, db.info().unwrap().file_size_bytes);
    let live = fs::read(&path).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), live[..len as usize]);
    assert!(live[len as usize..].iter().all(|&b| b == 0));
    assert!(!dir.path().join("copy.sdb.partial").exists());
    assert!(!dir.path().join("copy.sdb.index.tmp").exists());

    let report = Database::verify_file(&copy).unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert!(
        matches!(report.snapshot, SnapshotStatus::Agrees { .. }),
        "{:?}",
        report.snapshot
    );

    // The source is unchanged and still writes.
    db.insert(doc! { "_id": "after" }).unwrap();
    let mut opened = Database::open(&copy).unwrap();
    assert_eq!(opened.open_report().snapshot_offset, Some(len));
    assert_eq!(opened.open_report().frames_replayed, 0);
    assert_eq!(opened.database_id(), db.database_id());
    assert_eq!(state_of(&mut opened), state);
    drop(opened);
    let mut walked = Database::open_with(&copy, Options::new().full_walk(true)).unwrap();
    assert_eq!(state_of(&mut walked), state);
}

#[test]
fn a_backup_replaces_an_older_one_and_the_copy_is_a_working_database() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let copy = dir.path().join("copy.sdb");
    db.insert(doc! { "_id": "a" }).unwrap();
    db.backup(&copy).unwrap();
    db.insert(doc! { "_id": "b" }).unwrap();
    db.compact().unwrap(); // a new file with a new id
    db.insert(doc! { "_id": "c" }).unwrap();
    db.backup(&copy).unwrap();

    let opened = Database::open(&copy).unwrap();
    assert_eq!(opened.ids(), ["a", "b", "c"]);
    assert_eq!(opened.database_id(), db.database_id());
    assert_eq!(opened.open_report().frames_replayed, 0);
    // The copy is a database of its own: it writes without touching the source.
    opened.insert(doc! { "_id": "only-in-copy" }).unwrap();
    assert!(db.find("only-in-copy").unwrap().is_none());
}

#[test]
fn a_backup_of_an_empty_database() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let copy = dir.path().join("copy.sdb");
    assert_eq!(db.backup(&copy).unwrap(), segmentum::HEADER_SIZE as u64);
    let opened = Database::open(&copy).unwrap();
    assert_eq!(opened.count(), 0);
}

#[test]
fn a_backup_never_overwrites_an_open_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let bytes = fs::read(&path).unwrap();

    // Not itself, under its own name or another spelling of it.
    for target in [path.clone(), dir.path().join(".").join("db.sdb")] {
        let err = db.backup(&target).unwrap_err();
        assert!(
            matches!(&err, segmentum::DbError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "{err:?}"
        );
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
    db.insert(doc! { "_id": "b" }).unwrap();

    // Not another open database either.
    let other_path = dir.path().join("other.sdb");
    let other = Database::open(&other_path).unwrap();
    other.insert(doc! { "_id": "mine" }).unwrap();
    assert!(db.backup(&other_path).is_err());
    assert_eq!(other.ids(), ["mine"]);
    drop(other);
    // Once it is closed, a backup may replace it.
    db.backup(&other_path).unwrap();
    assert_eq!(Database::open(&other_path).unwrap().ids(), ["a", "b"]);
}

#[test]
fn a_backup_into_a_missing_directory_is_an_error_and_changes_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    assert!(
        db.backup(dir.path().join("no-such-dir").join("copy.sdb"))
            .is_err()
    );
    assert!(db.stopped().is_none());
    db.insert(doc! { "_id": "b" }).unwrap();
}

/// Backups taken while a writer commits and compacts are each a state the
/// database passed through: the writer commits `n/0`, `n/1`, ... one at a
/// time, and every copy holds `n/0` to `n/(m-1)` for some `m` and nothing else,
/// with each batch of two (`pair/i/a`, `pair/i/b`) whole or absent.
#[test]
fn backups_during_commits_and_compactions_are_consistent() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.set_sync_on_write(false);
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut i = 0u32;
            while !done.load(Ordering::Relaxed) || i < 50 {
                let mut batch = WriteBatch::new();
                batch.insert(doc! { "_id": format!("n/{i:06}") }).unwrap();
                batch
                    .insert(doc! { "_id": format!("pair/{i:06}/a") })
                    .unwrap();
                batch
                    .insert(doc! { "_id": format!("pair/{i:06}/b") })
                    .unwrap();
                db.commit(batch).unwrap();
                if i.is_multiple_of(3) {
                    let mut batch = WriteBatch::new();
                    batch.delete(format!("pair/{i:06}/a"));
                    batch.delete(format!("pair/{i:06}/b"));
                    db.commit(batch).unwrap();
                }
                if i % 40 == 39 {
                    db.compact().unwrap();
                }
                i += 1;
            }
            i
        })
    };

    let mut sizes = Vec::new();
    for round in 0..30 {
        let copy = dir.path().join(format!("copy-{}.sdb", round % 3));
        db.backup(&copy).unwrap();
        let mut opened = Database::open(&copy).unwrap();
        let state: State = state_of(&mut opened);
        let ns: Vec<&String> = state.keys().filter(|k| k.starts_with("n/")).collect();
        for (i, id) in ns.iter().enumerate() {
            assert_eq!(**id, format!("n/{i:06}"), "round {round}: a gap");
        }
        for i in 0..ns.len() {
            let a = state.contains_key(&format!("pair/{i:06}/a"));
            let b = state.contains_key(&format!("pair/{i:06}/b"));
            assert_eq!(a, b, "round {round}: half of a batch");
        }
        assert_eq!(
            state.len() - ns.len(),
            2 * state.keys().filter(|k| k.ends_with("/a")).count()
        );
        sizes.push(ns.len());
        drop(opened);
        assert!(Database::verify_file(&copy).unwrap().is_clean());
    }
    done.store(true, Ordering::Relaxed);
    let total = writer.join().unwrap();
    assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "{sizes:?}");
    assert!(*sizes.last().unwrap() as u32 <= total);
}

/// A link to the open database is the open database: a backup there is
/// refused, as one under the database's own name is.
#[cfg(unix)]
#[test]
fn a_backup_to_a_link_to_an_open_database_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let link = dir.path().join("link.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();

    let err = db.backup(&link).unwrap_err();
    assert!(
        matches!(&err, segmentum::DbError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "{err:?}"
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn a_backup_with_indexes_opens_with_the_same_indexes_from_its_snapshot_or_a_full_walk() {
    use bson::Bson;
    use segmentum::IndexSpec;

    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let copy = dir.path().join("copy.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("by_a", IndexSpec::field("a")).unwrap();
    db.create_index("by_ab", IndexSpec::fields(["a", "b"]).unique())
        .unwrap();
    for i in 0..400 {
        db.insert(doc! { "_id": format!("k{i:04}"), "a": i % 7, "b": i, "t": [i % 3, i % 5] })
            .unwrap();
    }
    db.create_index("by_t", IndexSpec::field("t").multikey())
        .unwrap();
    db.delete_prefix("k01").unwrap();
    db.put(doc! { "_id": "k0005", "a": 99, "b": 5, "t": [1] })
        .unwrap();
    db.checkpoint().unwrap();
    db.put(doc! { "_id": "k0006", "a": 98, "b": 6, "t": [2, 2] })
        .unwrap();
    db.backup(&copy).unwrap();

    let snapshot = Database::open(&copy).unwrap();
    assert_eq!(snapshot.open_report().frames_replayed, 0);
    drop(snapshot);
    for full_walk in [false, true] {
        let opened = Database::open_with(&copy, Options::new().full_walk(full_walk)).unwrap();
        assert_eq!(opened.indexes(), db.indexes(), "full_walk {full_walk}");
        for (name, value) in [
            ("by_a", Bson::Int32(3)),
            ("by_a", Bson::Int32(99)),
            ("by_t", Bson::Int32(2)),
            ("by_t", Bson::Int32(1)),
            ("by_ab", Bson::Int32(98)),
        ] {
            let ours: Vec<_> = opened
                .find_by(name, &value)
                .unwrap()
                .map(|item| item.unwrap())
                .collect();
            let theirs: Vec<_> = db
                .find_by(name, &value)
                .unwrap()
                .map(|item| item.unwrap())
                .collect();
            assert_eq!(ours, theirs, "{name} {value:?} full_walk {full_walk}");
        }
        assert!(matches!(
            opened.insert(doc! { "_id": "dup", "a": 98, "b": 6 }),
            Err(segmentum::DbError::UniqueViolation { .. })
        ));
    }
}

/// Backups while writers commit and another thread creates and drops indexes:
/// every copy has indexes that hold exactly its own documents, opened from
/// its snapshot or by a full walk.
#[test]
fn backups_while_indexes_are_created_and_dropped_have_indexes_that_match_their_documents() {
    use segmentum::IndexSpec;

    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("db.sdb")).unwrap());
    db.set_sync_on_write(false);
    let specs = [
        ("by_v", IndexSpec::field("v")),
        ("by_u", IndexSpec::field("u").unique()),
        ("by_vu", IndexSpec::fields(["v", "u"]).unique()),
        ("by_tags", IndexSpec::field("tags").multikey()),
    ];
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut i = 0u32;
            while !done.load(Ordering::Relaxed) || i < 200 {
                let id = format!("w{}", i % 40);
                let doc = doc! {
                    "_id": id.as_str(),
                    "v": (i % 5) as i32,
                    "u": format!("{id}/{i}"),
                    "tags": [(i % 4) as i32, (i % 3) as i32],
                };
                if i % 7 == 6 {
                    db.delete(&id).unwrap();
                } else {
                    db.put(doc).unwrap();
                }
                if i % 150 == 149 {
                    db.compact().unwrap();
                }
                i += 1;
            }
        })
    };
    let indexer = {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut n = 0usize;
            while !done.load(Ordering::Relaxed) {
                let (name, spec) = &specs[n % specs.len()];
                if n % 3 == 2 {
                    db.drop_index(name).unwrap();
                } else {
                    let _ = db.create_index(name, spec.clone());
                }
                n += 1;
            }
        })
    };

    let mut with_indexes = 0;
    for round in 0..40 {
        let copy = dir.path().join(format!("copy-{}.sdb", round % 3));
        db.backup(&copy).unwrap();
        for full_walk in [false, true] {
            let opened = Database::open_with(&copy, Options::new().full_walk(full_walk)).unwrap();
            let docs = opened.get_all_documents().unwrap();
            for info in opened.indexes() {
                with_indexes += 1;
                let want = match info.name.as_str() {
                    "by_tags" => docs
                        .iter()
                        .map(|d| {
                            let mut t: Vec<i32> = d
                                .get_array("tags")
                                .unwrap()
                                .iter()
                                .map(|x| x.as_i32().unwrap())
                                .collect();
                            t.sort();
                            t.dedup();
                            t.len()
                        })
                        .sum(),
                    _ => docs.len(),
                };
                assert_eq!(info.entries, want, "round {round} {}", info.name);
                let found = opened.find_by_values(&info.name, &[]).unwrap().count();
                assert_eq!(found, want, "round {round} {}", info.name);
            }
        }
        assert!(Database::verify_file(&copy).unwrap().is_clean());
    }
    done.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    indexer.join().unwrap();
    assert!(
        with_indexes > 20,
        "only {with_indexes} indexes in the copies"
    );
}

/// The names of the files a database keeps beside it.
const SIDE_FILES: [&str; 8] = [
    "lock",
    "index",
    "index.tmp",
    "secondary",
    "secondary.tmp",
    "compact",
    "torn",
    "partial",
];

fn refused_as_a_side_file(result: Result<u64, segmentum::DbError>, what: &str) {
    match result {
        Err(segmentum::DbError::Io(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{what}: {e}");
            assert!(e.to_string().contains("keeps beside it"), "{what}: {e}");
        }
        other => panic!("{what}: {other:?}"),
    }
}

fn files_of(dir: &Path) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            let name = path.file_name().unwrap().to_os_string();
            // Windows lets nobody read a file another handle has locked, so
            // there an open database's lock file counts by its name alone.
            let locked = cfg!(windows) && path.extension().is_some_and(|e| e == "lock");
            let bytes = if locked {
                Vec::new()
            } else {
                fs::read(path).unwrap()
            };
            (name, bytes)
        })
        .collect()
}

/// A backup over the lock file let a second writer in, and one over the index
/// definitions lost them: no side file of a database is a destination, this
/// database's or another's, open or not, and nothing is written.
#[test]
fn a_backup_to_a_side_file_of_a_database_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
    db.create_index("by_n", segmentum::IndexSpec::field("n"))
        .unwrap();
    let other = dir.path().join("other.sdb");
    db.backup(&other).unwrap();

    fs::create_dir(dir.path().join("sub")).unwrap();
    let before = files_of(dir.path());
    for name in SIDE_FILES {
        for owner in ["db.sdb", "other.sdb", "sub/../db.sdb"] {
            let dest = dir.path().join(format!("{owner}.{name}"));
            refused_as_a_side_file(db.backup(&dest), &format!("{owner}.{name}"));
        }
    }
    assert_eq!(files_of(dir.path()), before);
    let second = Database::open(&path);
    assert!(second.is_err(), "a second writer opened the database");
    drop(db);
    assert_eq!(Database::open(&path).unwrap().indexes().len(), 1);

    // The names mean nothing without a database that they belong to.
    let db = Database::open(&path).unwrap();
    fs::write(dir.path().join("notes"), "not a database").unwrap();
    for free in ["free.lock", "notes.lock", "a.tmp", "db.sdb.old.index"] {
        db.backup(dir.path().join(free)).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_backup_to_a_link_to_a_side_file_is_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    // One side file that is there and one that is not yet.
    for name in ["lock", "secondary"] {
        let link = dir.path().join(format!("link-to-{name}"));
        std::os::unix::fs::symlink(format!("db.sdb.{name}"), &link).unwrap();
        refused_as_a_side_file(db.backup(&link), name);
    }
    assert!(Database::open(&path).is_err());
}

/// The other way round: a database named like a file that the copy gets beside
/// it was truncated or replaced by its own backup.
#[test]
fn a_backup_whose_side_files_would_replace_the_database_is_refused() {
    for name in SIDE_FILES
        .iter()
        .filter(|name| !["compact", "torn"].contains(name))
    {
        let dir = tempdir().unwrap();
        let path = dir.path().join(format!("db.{name}"));
        let db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "a" }).unwrap();
        let before = files_of(dir.path());
        refused_as_a_side_file(db.backup(dir.path().join("db")), name);
        assert_eq!(files_of(dir.path()), before, "{name}");
        drop(db);
        assert_eq!(Database::open(&path).unwrap().count(), 1, "{name}");
    }
}

/// The open handles still read a database whose file was deleted: a backup is
/// the way to save it.
#[cfg(unix)]
#[test]
fn a_database_whose_file_was_deleted_can_still_be_backed_up() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
    fs::remove_file(&path).unwrap();
    let copy = dir.path().join("saved.sdb");
    db.backup(&copy).unwrap();
    let mut saved = Database::open(&copy).unwrap();
    assert_eq!(state_of(&mut saved), state_of(&mut db));
}

/// A directory is refused before the database is copied, and before a lock file
/// is left beside it; so is a path without a name.
#[test]
fn a_backup_to_a_directory_is_refused_before_anything_is_written() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let sub = dir.path().join("backups");
    fs::create_dir(&sub).unwrap();
    let before = files_of(dir.path());
    match db.backup(&sub) {
        Err(segmentum::DbError::Io(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::IsADirectory, "{e}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(files_of(dir.path()), before);
    match db.backup("") {
        Err(segmentum::DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
        other => panic!("{other:?}"),
    }
    assert!(!Path::new(".lock").exists());
}
