//! `export where` reads what the range of an index holds, and writes the file
//! that a full read writes.

use bson::doc;
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use std::path::Path;
use tempfile::tempdir;

fn export(db: &Database, file: &Path, clauses: &str) -> Result<String, String> {
    let _ = std::fs::remove_file(file);
    execute_command(db, &format!("export {} {clauses}", file.display()))
        .map_err(|e| e.to_string())
        .map(|_| std::fs::read_to_string(file).unwrap())
}

#[test]
fn an_index_changes_what_is_read_and_not_what_is_written() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("out.jsonl");
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..300 {
        // Ids in another order than the values.
        let id = format!("d{:03}", (i * 7) % 300);
        db.insert(doc! { "_id": id, "n": i, "text": "x".repeat(300) })
            .unwrap();
    }
    let queries = [
        "where n >= 280",
        "where n = 17",
        "where n < 40 and text contains \"x\"",
        "where n >= 250 limit 3",
        "where n = 1000",
        "where n >= 0",
    ];
    let full = queries.map(|q| export(&db, &file, q).unwrap());
    assert_eq!(full[0].lines().count(), 20);
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for (query, full) in queries.iter().zip(&full) {
        assert_eq!(&export(&db, &file, query).unwrap(), full, "{query}");
    }

    // A damaged document tells which documents are read: it is an error for
    // every read of the whole file, and outside the range of the first query.
    let mut bytes = std::fs::read(&path).unwrap();
    let id = format!("d{:03}", (100 * 7) % 300);
    let at = bytes
        .windows(id.len())
        .rposition(|w| w == id.as_bytes())
        .unwrap();
    bytes[at + 100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert!(export(&db, &file, "").is_err());
    assert_eq!(export(&db, &file, queries[0]).unwrap(), full[0]);
}

#[test]
fn a_condition_on_the_id_reads_only_its_range() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("out.jsonl");
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..300 {
        db.insert(doc! { "_id": format!("d{i:03}"), "n": i, "text": "x".repeat(300) })
            .unwrap();
    }
    let whole = export(&db, &file, "where _id >= \"d150\"").unwrap();
    assert_eq!(whole.lines().count(), 150);

    // A damaged document before the range tells which documents are read: a
    // read of the whole file is an error, the range is not.
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(4).rposition(|w| w == b"d100").unwrap();
    bytes[at + 100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert!(export(&db, &file, "").is_err());
    assert_eq!(export(&db, &file, "where _id >= \"d150\"").unwrap(), whole);
}
