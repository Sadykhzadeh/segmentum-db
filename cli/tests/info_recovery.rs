//! `info` says what `open` cut off the end of the file.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn append(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn info(db: &Database) -> String {
    execute_command(db, "info").unwrap()
}

#[test]
fn info_shows_what_open_cut_off() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    assert!(info(&db).ends_with("Database is in good shape"));
    db.close().unwrap();
    append(&path, &[7; 200]);

    // Read-only, the bytes stay where they are.
    let db = Database::open_read_only(&path).unwrap();
    let out = info(&db);
    assert!(
        out.contains("200 bytes at the end of the file ignored by this open\n"),
        "{out}"
    );
    assert!(!out.contains("good shape"), "{out}");
    drop(db);

    let db = Database::open(&path).unwrap();
    let out = info(&db);
    assert!(
        out.contains("200 bytes at the end of the file cut off by this open and saved to "),
        "{out}"
    );
    assert!(out.contains("db.sdb.torn\n"), "{out}");
    assert!(!out.contains("good shape"), "{out}");
    db.close().unwrap();

    // The next open has nothing to cut.
    let db = Database::open(&path).unwrap();
    assert!(info(&db).ends_with("Database is in good shape"));
    db.close().unwrap();

    // Zeros are reserved space that a killed process did not give back.
    append(&path, &[0; 100]);
    let db = Database::open(&path).unwrap();
    let out = info(&db);
    assert!(
        out.contains("100 zero bytes at the end of the file cut off by this open\n"),
        "{out}"
    );
    assert!(out.ends_with("Database is in good shape"), "{out}");
}
