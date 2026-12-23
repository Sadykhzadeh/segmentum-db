//! Who may read a database decides who may read what the library writes from it.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use bson::doc;
use segmentum::{CompactionPolicy, Database};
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
