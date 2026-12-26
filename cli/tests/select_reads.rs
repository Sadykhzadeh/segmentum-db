//! `select` reads the documents it shows, and no others.

use std::io::{Seek, SeekFrom, Write};

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

/// A record that is damaged beyond the first fifty does not stop `select`,
/// while `select *` reads every document and reports the damage.
#[test]
fn a_damaged_record_beyond_the_fifty_shown_is_not_read() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("select.sdb");
    let db = Database::open(&path).unwrap();
    for i in 0..60 {
        execute_command(&db, &format!(r#"insert {{"_id": "d{i:02}", "n": {i}}}"#)).unwrap();
    }

    // Flip a bit in the document of d59, the last one: after the key come the
    // four bytes of the document's length, then the document.
    let bytes = std::fs::read(&path).unwrap();
    let key = b"d59";
    let at = bytes
        .windows(key.len())
        .position(|w| w == key)
        .expect("the key is in the file") as u64
        + key.len() as u64
        + 4
        + 6;
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&[0xAB]).unwrap();
    drop(file);
    assert!(db.find("d59").is_err());

    let out = execute_command(&db, "select").unwrap();
    assert!(out.contains("Showing 50 of 60 documents"), "{out}");
    assert!(out.contains("d49") && !out.contains("d50"), "{out}");
    assert!(execute_command(&db, "select *").is_err());

    // Nor does it stop one that only says which fields to show.
    for (line, footer) in [
        ("select fields n", "Showing 50 of 60 documents."),
        (
            "scan d fields n",
            "Showing 50 of 60 documents with prefix 'd'.",
        ),
        (
            "scan d5 * limit 9",
            "Documents: 9 (limit 9 reached; there may be more)",
        ),
        ("scan d4 fields n limit 20", "Documents: 10"),
    ] {
        let out = execute_command(&db, line).unwrap();
        assert!(out.contains(footer), "{line}: {out}");
    }
    assert!(execute_command(&db, "select * fields n").is_err());
}

/// `scan` and `count` take a quoted prefix, which keeps a space at its end.
#[test]
fn a_quoted_prefix_keeps_its_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let db = segmentum::Database::open(dir.path().join("db.sdb")).unwrap();
    for id in ["user 1", "user 12", "user1"] {
        db.put(bson::doc! { "_id": id }).unwrap();
    }
    let run = |line: &str| segmentum_cli::commands::execute_command(&db, line).unwrap();
    assert!(run("count user").starts_with("3 documents"));
    assert!(run(r#"count "user ""#).starts_with("2 documents"));
    assert!(run(r#"count "user 1""#).starts_with("2 documents"));
    let out = run(r#"scan "user " *"#);
    assert!(out.contains("Documents: 2"), "{out}");
    assert!(!out.contains("user1"), "{out}");
}
