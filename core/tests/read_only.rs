//! Opening a database read-only: shared between any number of readers, and
//! nothing written.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bson::doc;
use segmentum::{Database, DbError, Options, WriteBatch};
use tempfile::tempdir;

/// The tests that start child processes run one at a time, for the reason
/// given in `lockfile.rs`.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(".lock");
    path.with_file_name(name)
}

/// A database with three documents, closed.
fn sample(dir: &Path) -> PathBuf {
    let path = dir.join("shop.sdb");
    let db = Database::open(&path).unwrap();
    for (id, n) in [("a", 1), ("b", 2), ("c", 3)] {
        db.insert(doc! { "_id": id, "n": n }).unwrap();
    }
    db.close().unwrap();
    path
}

/// Every file in `dir` with its bytes, to compare before and after.
fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn would_block(error: DbError) -> bool {
    matches!(error, DbError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[test]
fn a_read_only_database_reads_everything() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.count(), 3);
    assert_eq!(db.ids(), ["a", "b", "c"]);
    assert_eq!(db.find("b").unwrap().unwrap().get_i32("n").unwrap(), 2);
    assert!(db.find_raw("c").unwrap().is_some());
    assert!(db.contains("a"));
    assert_eq!(db.get_many(&["a", "zz"]).unwrap().len(), 2);
    assert_eq!(db.count_prefix(""), 3);
    assert_eq!(db.scan_prefix("").count(), 3);
    assert_eq!(db.range("a".."c").count(), 2);
    assert_eq!(db.scan_prefix_last("", 2).count(), 2);
    assert_eq!(db.get_all_documents().unwrap().len(), 3);
    assert_eq!(db.info().unwrap().document_count, 3);
    assert!(db.verify().unwrap().is_clean());
    assert!(db.recovery().is_none());
    assert!(db.stopped().is_none());
}

#[test]
fn options_and_open_read_only_are_the_same() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let db = Database::open_with(&path, Options::new().read_only(true)).unwrap();
    assert!(db.is_read_only());
    assert!(matches!(
        db.insert(doc! { "_id": "x" }),
        Err(DbError::ReadOnly)
    ));
    assert_eq!(db.count(), 3);
}

#[test]
fn any_number_of_read_only_handles_coexist() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let handles: Vec<Database> = (0..5)
        .map(|_| Database::open_read_only(&path).unwrap())
        .collect();
    std::thread::scope(|scope| {
        for db in &handles {
            scope.spawn(move || {
                for _ in 0..50 {
                    assert_eq!(db.scan_prefix("").count(), 3);
                    assert!(db.find("a").unwrap().is_some());
                }
            });
        }
    });
}

#[test]
fn readers_keep_a_writer_out_and_a_writer_keeps_readers_out() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());

    let first = Database::open_read_only(&path).unwrap();
    let second = Database::open_read_only(&path).unwrap();
    match Database::open(&path) {
        Err(e) => assert!(would_block(e), "a writer opened beside readers"),
        Ok(_) => panic!("a writer opened beside readers"),
    }
    drop(first);
    // One reader is still enough.
    assert!(Database::open(&path).is_err());
    drop(second);

    let writer = Database::open(&path).unwrap();
    match Database::open_read_only(&path) {
        Err(e) => assert!(would_block(e), "a reader opened beside a writer"),
        Ok(_) => panic!("a reader opened beside a writer"),
    }
    writer.insert(doc! { "_id": "d" }).unwrap();
    drop(writer);

    // The lock is released, and the reader sees what the writer committed.
    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.count(), 4);
    drop(db);
    Database::open(&path).unwrap();
}

#[test]
fn every_method_that_writes_is_refused() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let before = contents(dir.path());
    let db = Database::open_read_only(&path).unwrap();

    macro_rules! refused {
        ($call:expr) => {
            assert!(
                matches!($call, Err(DbError::ReadOnly)),
                "{} was not refused",
                stringify!($call)
            )
        };
    }
    refused!(db.insert(doc! { "_id": "x" }));
    refused!(db.insert(doc! { "name": "no id" }));
    refused!(db.update(doc! { "_id": "a", "n": 9 }));
    refused!(db.put(doc! { "_id": "a", "n": 9 }));
    refused!(db.update_with("a", |d| {
        d.insert("n", 9);
    }));
    refused!(db.update_with("missing", |_| {}));
    refused!(db.delete("a"));
    refused!(db.delete("missing"));
    refused!(db.delete_prefix("a"));
    refused!(db.delete_prefix("zzz"));
    refused!(db.delete_range("a".."c"));
    let mut batch = WriteBatch::new();
    batch.put(doc! { "_id": "x" }).unwrap();
    refused!(db.commit(batch));
    refused!(db.commit(WriteBatch::new()));
    refused!(db.compact());
    refused!(db.checkpoint());
    refused!(db.sync());

    // Settings that only matter to a writer have nothing to change.
    db.set_sync_on_write(false);
    db.set_auto_compaction(None);
    db.set_checkpoint_every_bytes(None);

    assert_eq!(db.count(), 3);
    db.close().unwrap();
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn nothing_on_disk_changes() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    // A snapshot is there (close wrote it), and so is the lock file.
    let before = contents(dir.path());
    assert!(before.contains_key("shop.sdb.index"));
    assert!(before.contains_key("shop.sdb.lock"));

    {
        let db = Database::open_read_only(&path).unwrap();
        assert!(db.open_report().snapshot_offset.is_some());
        for _ in db.scan_prefix("") {}
        db.verify().unwrap();
        db.info().unwrap();
        assert_eq!(contents(dir.path()), before, "changed while open");
    }
    assert_eq!(contents(dir.path()), before, "changed by dropping it");

    // The same without a snapshot: a reader does not write one, however
    // much log it had to read, and not when it is dropped.
    fs::remove_file(dir.path().join("shop.sdb.index")).unwrap();
    let before = contents(dir.path());
    let db = Database::open_read_only(&path).unwrap();
    assert!(db.open_report().frames_replayed > 0);
    db.close().unwrap();
    assert_eq!(contents(dir.path()), before);
    drop(Database::open_read_only(&path).unwrap());
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn a_torn_tail_is_ignored_in_memory_and_left_on_disk() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    // Cut the last frame short, as a crash during its write would.
    let len = fs::metadata(&path).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(len - 3).unwrap();
    drop(file);
    let before = contents(dir.path());

    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.ids(), ["a", "b"]);
    let recovery = db.recovery().expect("the tail did not verify");
    assert!(recovery.bytes_cut > 0);
    assert_eq!(recovery.sidecar, None);
    assert!(!recovery.all_zero);
    assert!(db.verify().unwrap().is_clean());
    assert_eq!(db.info().unwrap().file_size_bytes, recovery.offset);
    drop(db);

    assert_eq!(contents(dir.path()), before);
    assert!(!dir.path().join("shop.sdb.torn").exists());

    // A writer cuts it, saves it, and then the readers see the same two.
    let writer = Database::open(&path).unwrap();
    assert_eq!(writer.ids(), ["a", "b"]);
    assert!(writer.recovery().unwrap().sidecar.is_some());
    drop(writer);
    let db = Database::open_read_only(&path).unwrap();
    assert!(db.recovery().is_none());
    assert_eq!(db.ids(), ["a", "b"]);
}

#[test]
fn a_zero_tail_is_ignored_and_kept_too() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&[0u8; 100]).unwrap();
    drop(file);
    let before = contents(dir.path());
    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.count(), 3);
    let recovery = db.recovery().unwrap();
    assert!(recovery.all_zero);
    assert_eq!(recovery.bytes_cut, 100);
    drop(db);
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn a_missing_file_is_an_error_and_is_not_created() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("none.sdb");
    match Database::open_read_only(&path) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("expected NotFound, got {:?}", other.map(drop)),
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_file_without_a_complete_header_is_not_finished_by_a_reader() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    for (name, bytes) in [("empty.sdb", 0usize), ("zeros.sdb", 32), ("short.sdb", 10)] {
        let path = dir.path().join(name);
        fs::write(&path, vec![0u8; bytes]).unwrap();
        assert!(
            matches!(Database::open_read_only(&path), Err(DbError::NotADatabase)),
            "{name}"
        );
        assert_eq!(fs::read(&path).unwrap().len(), bytes, "{name} was changed");
    }
    // A file that is not a database at all is refused as it is by open.
    let path = dir.path().join("text.sdb");
    fs::write(&path, vec![b'x'; 100]).unwrap();
    assert!(Database::open_read_only(&path).is_err());
}

#[test]
fn a_read_only_database_can_be_backed_up() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let copy = dir.path().join("copy.sdb");
    let db = Database::open_read_only(&path).unwrap();
    db.backup(&copy).unwrap();
    drop(db);
    assert_eq!(Database::open(&copy).unwrap().count(), 3);
}

#[test]
fn a_missing_lock_file_is_made_so_that_a_writer_is_kept_out() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    fs::remove_file(lock_of(&path)).unwrap();
    let db = Database::open_read_only(&path).unwrap();
    assert!(lock_of(&path).exists());
    assert!(Database::open(&path).is_err());
    drop(db);
}

#[cfg(unix)]
fn frozen(sub: &Path, files: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let mode = |m| fs::Permissions::from_mode(m);
    for entry in fs::read_dir(sub).unwrap() {
        fs::set_permissions(entry.unwrap().path(), mode(files)).unwrap();
    }
    fs::set_permissions(sub, mode(0o555)).unwrap();
    // The superuser ignores the modes, and then there is nothing to test.
    fs::OpenOptions::new()
        .append(true)
        .open(sub.join("shop.sdb"))
        .is_err()
}

#[cfg(unix)]
fn thaw(sub: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(sub, fs::Permissions::from_mode(0o755)).unwrap();
    for entry in fs::read_dir(sub).unwrap() {
        fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_file_and_a_directory_without_write_permission_can_be_read() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let sub = dir.path().join("frozen");
    fs::create_dir(&sub).unwrap();
    let path = sample(&sub);
    let before = contents(&sub);
    frozen(&sub, 0o444);

    let result = (|| {
        let a = Database::open_read_only(&path)?;
        let b = Database::open_read_only(&path)?;
        assert_eq!(a.count(), 3);
        assert_eq!(b.find("c")?.unwrap().get_i32("n").unwrap(), 3);
        assert!(a.verify()?.is_clean());
        assert!(matches!(a.delete("a"), Err(DbError::ReadOnly)));
        // Writers are still kept out.
        assert!(Database::open(&path).is_err());
        Ok::<_, DbError>(())
    })();
    thaw(&sub);
    result.unwrap();
    assert_eq!(contents(&sub), before);
}

/// A directory that cannot take a lock file: the database is read without one.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_take_a_lock_file_is_read_without_one() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let sub = dir.path().join("frozen");
    fs::create_dir(&sub).unwrap();
    let path = sample(&sub);
    fs::remove_file(lock_of(&path)).unwrap();
    let before = contents(&sub);
    let enforced = frozen(&sub, 0o444);

    let result = Database::open_read_only(&path).map(|db| (db.count(), db.verify().unwrap()));
    let lock_made = lock_of(&path).exists();
    thaw(&sub);
    let (count, report) = result.unwrap();
    assert_eq!(count, 3);
    assert!(report.is_clean());
    if enforced {
        assert!(!lock_made, "a lock file appeared");
        assert_eq!(contents(&sub), before);
    }
}

/// Runs this test binary again with only `test` selected, so that it can act
/// as another process.
fn child(test: &str, path: &Path) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("SEGMENTUM_RO_PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    cmd
}

const READY: &str = "child-ready";

fn wait_for_ready(child: &mut std::process::Child) {
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for line in lines.by_ref() {
        if line.unwrap().contains(READY) {
            std::thread::spawn(move || for _ in lines {});
            return;
        }
    }
    panic!("the child exited without getting ready");
}

#[test]
fn readers_in_two_processes_share_the_database() {
    let _serial = serial();
    if std::env::var_os("SEGMENTUM_RO_PATH").is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = sample(dir.path());

    let mut holder = child("child_holds_a_reader", &path).spawn().unwrap();
    wait_for_ready(&mut holder);

    // The child is reading; so can this process, and nobody can write.
    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.count(), 3);
    assert!(Database::open(&path).is_err());
    drop(db);
    assert!(
        matches!(Database::open(&path), Err(ref e) if would_block_ref(e)),
        "a writer opened while another process was reading"
    );

    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
    Database::open(&path).unwrap();
}

fn would_block_ref(error: &DbError) -> bool {
    matches!(error, DbError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[test]
fn child_holds_a_reader() {
    let Some(path) = std::env::var_os("SEGMENTUM_RO_PATH") else {
        return;
    };
    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.count(), 3);
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut sink = String::new();
    let _ = std::io::stdin().read_line(&mut sink);
}

#[test]
fn a_reader_cannot_open_while_another_process_writes() {
    let _serial = serial();
    if std::env::var_os("SEGMENTUM_RO_PATH").is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let mut holder = child("child_holds_a_writer", &path).spawn().unwrap();
    wait_for_ready(&mut holder);

    match Database::open_read_only(&path) {
        Err(e) => assert!(would_block(e)),
        Ok(_) => panic!("a reader opened beside a writer in another process"),
    }

    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
    // What the writer committed is there for the reader.
    assert_eq!(Database::open_read_only(&path).unwrap().count(), 4);
}

#[test]
fn child_holds_a_writer() {
    let Some(path) = std::env::var_os("SEGMENTUM_RO_PATH") else {
        return;
    };
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "from-child" }).unwrap();
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    let mut sink = String::new();
    let _ = std::io::stdin().read_line(&mut sink);
    drop(db);
}

#[test]
fn is_read_only_tells_the_two_apart() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    assert!(Database::open_read_only(&path).unwrap().is_read_only());
    assert!(!Database::open(&path).unwrap().is_read_only());
}

#[test]
fn indexes_are_read_and_never_written_by_a_reader() {
    use bson::Bson;
    use segmentum::IndexSpec;
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_n", IndexSpec::field("n").unique())
            .unwrap();
    }
    let before = contents(dir.path());
    assert!(before.contains_key("shop.sdb.secondary"));

    let db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.open_report().indexes_built, 1);
    assert_eq!(db.indexes().len(), 1);
    let found: Vec<String> = db
        .find_by("by_n", &Bson::Int32(2))
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect();
    assert_eq!(found, ["b"]);
    assert_eq!(db.scan_index("by_n", ..).unwrap().count(), 3);

    assert!(matches!(
        db.create_index("other", IndexSpec::field("n")),
        Err(DbError::ReadOnly)
    ));
    assert!(matches!(db.drop_index("by_n"), Err(DbError::ReadOnly)));
    assert!(matches!(db.drop_index("nope"), Err(DbError::ReadOnly)));
    assert_eq!(db.indexes().len(), 1);
    assert_eq!(contents(dir.path()), before, "changed while open");
    drop(db);
    assert_eq!(contents(dir.path()), before, "changed by dropping it");
}

#[test]
fn a_damaged_definitions_file_stops_a_reader_and_is_left_alone() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    fs::write(dir.path().join("shop.sdb.secondary"), b"damaged").unwrap();
    let before = contents(dir.path());
    let error = Database::open_read_only(&path).unwrap_err();
    assert!(matches!(error, DbError::CorruptedData { .. }), "{error:?}");
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn an_empty_range_is_refused_too() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = sample(dir.path());
    let db = Database::open_read_only(&path).unwrap();
    assert!(matches!(db.delete_range("c".."a"), Err(DbError::ReadOnly)));
    assert!(matches!(db.delete_range("b".."b"), Err(DbError::ReadOnly)));
}
