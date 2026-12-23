//! Who may read a database decides who may read what the library writes from it.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use bson::doc;
use segmentum::{CompactionPolicy, Database, IndexSpec};
use tempfile::tempdir;

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A compaction puts a new file in the place of the database. One that only its
/// owner could read became readable by everybody, and nobody has to ask for a
/// compaction: a commit can start one.
#[test]
fn a_compaction_keeps_the_permissions_of_the_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    for permissions in [0o600, 0o640, 0o664, 0o666] {
        let db = Database::open(&path).unwrap();
        db.put(doc! { "_id": "a", "n": 1 }).unwrap();
        set_mode(&path, permissions);
        let id = db.database_id();
        db.compact().unwrap();
        assert_ne!(db.database_id(), id);
        assert_eq!(mode(&path), permissions, "after compact()");

        let id = db.database_id();
        db.set_auto_compaction(Some(CompactionPolicy::new(0.5, 1000)));
        while db.database_id() == id {
            db.put(doc! { "_id": "a", "pad": "x".repeat(200) }).unwrap();
        }
        assert_eq!(mode(&path), permissions, "after an automatic compaction");
    }
}

/// The side files hold ids, field names and the bytes of commits that were cut
/// off, and a backup holds everything.
#[test]
fn side_files_and_backups_have_the_permissions_of_the_database() {
    for permissions in [0o600, 0o664] {
        let dir = tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let path = at("db.sdb");
        drop(Database::open(&path).unwrap());
        set_mode(&path, permissions);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"a torn commit")
            .unwrap();

        // A handle on an older file, which everybody could read, shows nothing
        // of the new one.
        fs::write(at("db.sdb.torn"), "older").unwrap();
        set_mode(&at("db.sdb.torn"), 0o644);
        let mut held = fs::File::open(at("db.sdb.torn")).unwrap();

        let db = Database::open(&path).unwrap();
        assert!(db.recovery().is_some());
        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "older");
        db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
        db.create_index("by_n", IndexSpec::field("n")).unwrap();
        db.checkpoint().unwrap();
        // An older copy that everybody can read does not decide.
        fs::write(at("copy.sdb"), "").unwrap();
        set_mode(&at("copy.sdb"), 0o644);
        db.backup(at("copy.sdb")).unwrap();
        for name in [
            "db.sdb.torn",
            "db.sdb.index",
            "db.sdb.secondary",
            "copy.sdb",
            "copy.sdb.index",
            "copy.sdb.secondary",
        ] {
            assert_eq!(mode(&at(name)), permissions, "{name}");
        }
    }
}

/// A backup of a database that nobody may write to can be written to.
#[test]
fn a_backup_of_a_read_only_file_belongs_to_its_owner() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    drop(Database::open(&path).unwrap());
    set_mode(&path, 0o444);
    let copy = dir.path().join("copy.sdb");
    Database::open_read_only(&path)
        .unwrap()
        .backup(&copy)
        .unwrap();
    assert_eq!(mode(&copy), 0o644);
    Database::open(&copy)
        .unwrap()
        .insert(doc! { "_id": "a" })
        .unwrap();
}
