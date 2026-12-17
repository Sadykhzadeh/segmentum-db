//! A database opened by a relative path is still the same file after the
//! process changes its working directory. This file holds one test because the
//! working directory belongs to the whole process.

use std::fs;

use bson::doc;
use segmentum::Database;
use tempfile::tempdir;

#[test]
fn a_relative_path_still_names_the_database_after_a_change_of_directory() {
    let first = tempdir().unwrap();
    let second = tempdir().unwrap();
    std::env::set_current_dir(first.path()).unwrap();

    let db = Database::open("rel.sdb").unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    std::env::set_current_dir(second.path()).unwrap();
    for n in 0..10 {
        db.put(doc! { "_id": "b", "n": n }).unwrap();
    }
    db.compact().unwrap();
    db.checkpoint().unwrap();
    db.close().unwrap();

    assert_eq!(fs::read_dir(second.path()).unwrap().count(), 0);
    let db = Database::open(first.path().join("rel.sdb")).unwrap();
    assert_eq!(db.ids(), ["a", "b"]);
    assert_eq!(db.open_report().frames_replayed, 0);
}
