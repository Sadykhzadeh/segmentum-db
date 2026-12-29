//! The single-process lock lives in `<name>.lock`, not in the data file.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bson::doc;
use segmentum::{Database, DbError, IndexSpec};
use tempfile::tempdir;

/// The tests of this file run one at a time. Two of them start child
/// processes, and a process that is forked while another test holds a lock
/// inherits the lock's file until it executes, which makes the release of that
/// lock late and a test that checks the release flaky.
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

fn assert_would_block(result: Result<Database, DbError>) {
    match result {
        Err(DbError::Io(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
            assert!(
                e.to_string().contains("already open"),
                "the message changed: {e}"
            );
        }
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => panic!("a second open succeeded"),
    }
}

#[test]
fn the_lock_file_is_created_next_to_the_database_and_stays() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("shop.sdb");
    assert!(!lock_of(&path).exists());
    let db = Database::open(&path).unwrap();
    assert_eq!(lock_of(&path), dir.path().join("shop.sdb.lock"));
    assert!(lock_of(&path).exists());
    // Nothing is ever written to it.
    assert_eq!(fs::metadata(lock_of(&path)).unwrap().len(), 0);
    drop(db);
    assert!(lock_of(&path).exists(), "the lock file is never deleted");
    // A closed database can be opened again, with the lock file in place.
    drop(Database::open(&path).unwrap());
}

#[test]
fn a_second_open_is_refused_with_the_same_error_as_before() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let first = Database::open(&path).unwrap();
    first.insert(doc! { "_id": "a" }).unwrap();
    assert_would_block(Database::open(&path));
    // Also after compaction swapped the data file.
    first.compact().unwrap();
    assert_would_block(Database::open(&path));
    drop(first);
    assert_eq!(Database::open(&path).unwrap().count(), 1);
}

#[test]
fn the_data_file_itself_is_not_locked() {
    let _serial = serial();
    // This is what lets every reader have a handle of its own. It also means
    // that the lock protects only against programs that take it. (On Unix there
    // is a lock on it for other openers of this library, which stops nobody
    // else.)
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();

    // The file can be read by anyone while the database is open...
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64, fs::metadata(&path).unwrap().len());
    // ...and opened for writing by a program that ignores the lock file.
    let mut intruder = fs::OpenOptions::new().write(true).open(&path).unwrap();
    // (Writing nothing: the point is that nothing stops it, not to damage the file.)
    intruder.write_all(b"").unwrap();
    drop(intruder);

    assert!(db.find("a").unwrap().is_some());
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn verify_file_needs_no_lock_file_and_does_not_create_one() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    drop(db);
    // A copy of the data file alone, as from a backup.
    let copy = dir.path().join("copy.sdb");
    fs::copy(&path, &copy).unwrap();
    assert!(Database::verify_file(&copy).unwrap().is_clean());
    assert!(!lock_of(&copy).exists());
}

#[test]
fn verify_file_coexists_with_shared_holders_but_blocks_open() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());
    // Shared locks coexist.
    let first = fs::File::open(lock_of(&path)).unwrap();
    first.lock_shared().unwrap();
    assert!(Database::verify_file(&path).unwrap().is_clean());
    // But an open database needs the exclusive lock, so it is refused.
    assert_would_block(Database::open(&path));
    drop(first);
    drop(Database::open(&path).unwrap());
}

/// Runs this test binary again with only `test` selected and `SEGMENTUM_LOCK_PATH`
/// set, so that the test can act as a second process.
fn child(test: &str, path: &Path) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("SEGMENTUM_LOCK_PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    cmd
}

/// Marker the child prints once it has done what the parent waits for.
const READY: &str = "child-ready";

fn wait_for_ready(child: &mut std::process::Child) {
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for line in lines.by_ref() {
        if line.unwrap().contains(READY) {
            // Keep draining so that the child never blocks on a full pipe.
            std::thread::spawn(move || for _ in lines {});
            return;
        }
    }
    panic!("the child exited without getting ready");
}

#[test]
fn another_process_cannot_open_a_database_this_process_holds() {
    let _serial = serial();
    if std::env::var_os("SEGMENTUM_LOCK_PATH").is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();

    let status = child("child_tries_to_open", &path).status().unwrap();
    assert!(status.success(), "the child could open a locked database");
    drop(db);
}

#[test]
fn child_tries_to_open() {
    let Some(path) = std::env::var_os("SEGMENTUM_LOCK_PATH") else {
        return;
    };
    assert_would_block(Database::open(&path));
}

#[test]
fn this_process_cannot_open_a_database_another_process_holds() {
    let _serial = serial();
    if std::env::var_os("SEGMENTUM_LOCK_PATH").is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut holder = child("child_holds_the_database", &path).spawn().unwrap();
    wait_for_ready(&mut holder);

    assert_would_block(Database::open(&path));
    assert!(matches!(
        Database::verify_file(&path),
        Err(DbError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock
    ));

    // Closing the child's stdin tells it to exit and release the lock.
    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
    assert_eq!(Database::open(&path).unwrap().count(), 1);
}

#[test]
fn child_holds_the_database() {
    let Some(path) = std::env::var_os("SEGMENTUM_LOCK_PATH") else {
        return;
    };
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "from-child" }).unwrap();
    println!("{READY}");
    std::io::stdout().flush().unwrap();
    // Hold the database until the parent closes our stdin.
    let mut sink = String::new();
    let _ = std::io::stdin().read_line(&mut sink);
    drop(db);
}

/// A directory is refused before anything is created next to it: on Windows
/// opening it would fail only as "access is denied", with a lock file left.
#[test]
fn a_directory_is_refused_and_no_lock_file_is_left() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("folder");
    fs::create_dir(&path).unwrap();
    match Database::open(&path) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::IsADirectory),
        other => panic!("expected IsADirectory, got {:?}", other.map(drop)),
    }
    assert!(!lock_of(&path).exists());
}

/// A path that ends in a separator names a directory, so it is no database
/// file: it is refused before a lock file is made, and a backup to such a path
/// leaves the backup of that name, its index definitions included, as it was.
#[test]
fn a_path_that_ends_in_a_separator_is_refused_and_nothing_is_touched() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let refused = |result: segmentum::Result<()>| match result {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}"),
        other => panic!("expected InvalidInput, got {other:?}"),
    };
    let with_separator = |path: &Path| {
        let mut path = path.as_os_str().to_owned();
        path.push(std::path::MAIN_SEPARATOR_STR);
        PathBuf::from(path)
    };

    let new = dir.path().join("new.sdb");
    refused(Database::open(with_separator(&new)).map(drop));
    assert!(!lock_of(&new).exists());

    let path = dir.path().join("a.sdb");
    let copy = dir.path().join("copy.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    db.backup(&copy).unwrap();
    refused(db.backup(with_separator(&copy)).map(drop));
    // `copy.sdb/.` is looked past in the same way.
    refused(db.backup(with_separator(&copy).join(".")).map(drop));
    drop(db);
    refused(Database::open(with_separator(&path)).map(drop));
    refused(Database::open_read_only(with_separator(&path)).map(drop));
    assert_eq!(Database::open(&copy).unwrap().indexes().len(), 1);
}

/// A database reached through a symbolic link is the file the link points to:
/// opening it by both names is refused, and a compaction rewrites the target
/// instead of replacing the link with a regular file.
#[cfg(unix)]
#[test]
fn a_symbolic_link_to_a_database_is_the_same_database() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let real = dir.path().join("real.sdb");
    let link = dir.path().join("link.sdb");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let db = Database::open(&real).unwrap();
    assert_would_block(Database::open(&link));
    match Database::verify_file(&link) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
        other => panic!("verify_file through the link ran beside a writer: {other:?}"),
    }
    drop(db);

    let db = Database::open(&link).unwrap();
    assert_would_block(Database::open(&real));
    for n in 0..20 {
        db.put(doc! { "_id": "k", "n": n }).unwrap();
    }
    db.compact().unwrap();
    drop(db);

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "compaction replaced the link with a file"
    );
    let db = Database::open(&real).unwrap();
    assert_eq!(db.find("k").unwrap().unwrap().get_i32("n").unwrap(), 19);
}

/// A link whose target does not exist yet is the database it will create: the
/// lock is the target's from the start, through a chain of links as well.
#[cfg(unix)]
#[test]
fn a_symbolic_link_to_a_database_that_does_not_exist_yet_is_the_same_database() {
    use std::os::unix::fs::symlink;

    let _serial = serial();
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("data")).unwrap();
    let real = dir.path().join("data").join("real.sdb");
    let link = dir.path().join("link.sdb");
    let chain = dir.path().join("chain.sdb");
    symlink("data/real.sdb", &link).unwrap();
    symlink("link.sdb", &chain).unwrap();

    let db = Database::open(&chain).unwrap();
    for name in [&real, &link, &chain] {
        assert_would_block(Database::open(name));
    }
    assert!(lock_of(&real).exists());
    assert!(!lock_of(&link).exists() && !lock_of(&chain).exists());
    db.put(doc! { "_id": "k", "n": 1 }).unwrap();
    db.compact().unwrap();
    drop(db);

    for name in [&link, &chain] {
        let kind = fs::symlink_metadata(name).unwrap().file_type();
        assert!(
            kind.is_symlink(),
            "compaction replaced {name:?} with a file"
        );
    }
    assert_eq!(Database::open(&real).unwrap().count(), 1);
}

/// Links that lead in a circle are an error, not a hang.
#[cfg(unix)]
#[test]
fn a_circle_of_symbolic_links_is_refused() {
    use std::os::unix::fs::symlink;

    let _serial = serial();
    let dir = tempdir().unwrap();
    let (a, b) = (dir.path().join("a.sdb"), dir.path().join("b.sdb"));
    symlink(&b, &a).unwrap();
    symlink(&a, &b).unwrap();
    assert!(matches!(Database::open(&a), Err(DbError::Io(_))));
}

/// A lock file is empty, as a new database is: opened as one, it was written
/// to, and its first compaction replaced it, which let a second writer in.
#[test]
fn a_side_file_of_a_database_is_not_made_a_database() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("shop.sdb");
    let db = Database::open(&path).unwrap();
    for name in ["lock", "index", "compact", "torn", "secondary.tmp"] {
        let side = dir.path().join(format!("shop.sdb.{name}"));
        match Database::open(&side) {
            Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
            other => panic!("{name}: {:?}", other.map(drop)),
        }
        assert!(!lock_of(&side).exists(), "{name}: a lock file was made");
    }
    assert_eq!(fs::metadata(lock_of(&path)).unwrap().len(), 0);
    assert_would_block(Database::open(&path));
    drop(db);

    // A name like that is as good as any where there is no such database, and
    // a database that has one already goes on opening.
    let odd = dir.path().join("odd.lock");
    drop(Database::open(&odd).unwrap());
    fs::copy(&path, dir.path().join("odd")).unwrap();
    drop(Database::open(&odd).unwrap());
}

/// A hard link is another name for the same file, with a lock file of its own.
/// The lock on the data file itself keeps the two names apart.
#[cfg(unix)]
#[test]
fn a_database_open_by_one_hard_link_cannot_be_opened_by_another() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let other = dir.path().join("other.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    fs::hard_link(&path, &other).unwrap();
    assert_would_block(Database::open(&other));
    assert_would_block(Database::open_read_only(&other));
    match Database::verify_file(&other) {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
        other => panic!("verify_file ran beside a writer: {other:?}"),
    }

    // A compaction moves the database to a new file, whose lock comes with it,
    // and the other name keeps the old one.
    db.compact().unwrap();
    db.insert(doc! { "_id": "b" }).unwrap();
    assert_eq!(Database::open(&other).unwrap().count(), 1);
    let third = dir.path().join("third.sdb");
    fs::hard_link(&path, &third).unwrap();
    assert_would_block(Database::open(&third));
    drop(db);

    // Readers share the file by both names, and keep a writer out.
    let first = Database::open_read_only(&path).unwrap();
    let second = Database::open_read_only(&third).unwrap();
    assert_eq!(first.count(), second.count());
    drop(first);
    assert_would_block(Database::open(&path));
    drop(second);
    assert_eq!(Database::open(&path).unwrap().count(), 2);
}

/// Deleting the lock file of an open database does not let a second one in.
#[cfg(unix)]
#[test]
fn a_new_lock_file_does_not_let_a_second_writer_in() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    fs::remove_file(lock_of(&path)).unwrap();
    assert_would_block(Database::open(&path));
    db.compact().unwrap();
    fs::remove_file(lock_of(&path)).unwrap();
    assert_would_block(Database::open(&path));
    drop(db);
    drop(Database::open(&path).unwrap());
}

#[test]
fn an_empty_path_is_refused_and_no_lock_file_is_left() {
    match Database::open("") {
        Err(DbError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
        other => panic!("expected InvalidInput, got {:?}", other.map(drop)),
    }
    assert!(!Path::new(".lock").exists());
}

/// The lock file belongs to whoever opened the database first. Another user who
/// may write the database may often only read that file, and that is enough.
#[test]
fn a_lock_file_that_can_only_be_read_is_locked() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());
    let set_read_only = |read_only: bool| {
        let mut permissions = fs::metadata(lock_of(&path)).unwrap().permissions();
        permissions.set_readonly(read_only);
        fs::set_permissions(lock_of(&path), permissions).unwrap();
    };
    set_read_only(true);

    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    assert_would_block(Database::open(&path));
    assert_would_block(Database::open_read_only(&path));
    drop(db);
    assert_eq!(Database::open_read_only(&path).unwrap().count(), 1);

    // Windows does not delete a read-only file with its directory.
    set_read_only(false);
}
