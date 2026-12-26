//! `export` writes every document as extended JSON and `import` reads it back
//! with the same types, in one go or not at all.

use bson::{Bson, DateTime, Document, binary::Binary, doc, oid::ObjectId, spec::BinarySubtype};
use segmentum::Database;
use segmentum_cli::commands::{CommandError, execute_command};
use tempfile::tempdir;

fn typed(i: i64) -> Document {
    doc! {
        "_id": format!("doc/{i:05}"),
        "int32": i as i32,
        "int64": i * 10_000_000_000,
        "double": i as f64 + 0.5,
        "string": format!("value {i}"),
        "bool": i % 2 == 0,
        "null": Bson::Null,
        "date": DateTime::from_millis(1_700_000_000_000 + i),
        "oid": ObjectId::from_bytes([i as u8; 12]),
        "binary": Binary { subtype: BinarySubtype::Generic, bytes: vec![i as u8, 0, 255] },
        "nested": { "list": [1, "two", { "three": 3.0 }] },
    }
}

/// Every document as its bytes, so that the order of the fields counts too
/// (two `Document`s with the same fields in another order compare equal).
fn all(db: &Database) -> Vec<(String, Vec<u8>)> {
    db.scan_prefix("")
        .raw()
        .map(|item| {
            let (id, raw) = item.unwrap();
            (id, raw.into_bytes())
        })
        .collect()
}

#[test]
fn export_then_import_gives_back_the_same_documents() {
    let dir = tempdir().unwrap();
    let from = Database::open(dir.path().join("from.sdb")).unwrap();
    // More than one import batch.
    for i in 0..2_500 {
        from.insert(typed(i)).unwrap();
    }
    // An ObjectId _id, as insert gives a document without one.
    let generated = from.insert(doc! { "plain": true }).unwrap();

    let file = dir.path().join("dump.jsonl");
    let out = execute_command(&from, &format!("export {}", file.display())).unwrap();
    assert_eq!(
        out,
        format!("Exported 2501 documents to {}", file.display())
    );
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), 2501);
    assert!(text.contains(r#""int64":{"$numberLong":"10000000000"}"#));

    let to = Database::open(dir.path().join("to.sdb")).unwrap();
    let out = execute_command(&to, &format!("import {}", file.display())).unwrap();
    assert_eq!(
        out,
        format!("Imported 2501 documents from {}", file.display())
    );
    assert_eq!(all(&to), all(&from));
    assert!(
        to.find(&generated)
            .unwrap()
            .unwrap()
            .get_object_id("_id")
            .is_ok()
    );
}

#[test]
fn a_bad_line_imports_nothing_and_names_the_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"_id\": \"a\", \"n\": 1}\n\n{\"_id\": \"b\", \"n\": 2}\n[1, 2]\n{\"_id\": \"c\"}\n",
    )
    .unwrap();
    let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
    assert!(matches!(err, CommandError::Import { line: 4, .. }), "{err}");
    assert_eq!(db.count(), 0);

    // Lines that are objects but not documents a commit takes: found before
    // anything is written, even after more than one batch of good lines.
    let good: String = (0..2_500)
        .map(|i| format!("{{\"_id\": \"g{i}\"}}\n"))
        .collect();
    let long_id = "x".repeat(300);
    for (bad, what) in [
        ("{\"_id\": 5}".to_string(), "an integer _id"),
        ("{\"_id\": \"\"}".to_string(), "an empty _id"),
        (format!("{{\"_id\": \"{long_id}\"}}"), "a 300-byte _id"),
        (
            format!("{{\"big\": \"{}\"}}", "y".repeat(17 * 1024 * 1024)),
            "a document over 16 MiB",
        ),
    ] {
        std::fs::write(&file, format!("{good}{bad}\n")).unwrap();
        let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
        assert!(
            matches!(err, CommandError::Rejected { line: 2501, .. }),
            "{what}: {err}"
        );
        // The line is JSON and an object: it is the document that is refused.
        let said = err.to_string();
        assert!(
            said.starts_with(
                "Line 2501 is a document that cannot be stored, nothing was imported:"
            ),
            "{what}: {said}"
        );
        assert_eq!(db.count(), 0, "{what}");
    }

    std::fs::write(&file, "{\"_id\": \"a\"}\nnot json\n").unwrap();
    let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
    assert!(matches!(err, CommandError::Import { line: 2, .. }), "{err}");
    assert_eq!(db.count(), 0);
}

#[test]
fn import_replaces_by_id_and_skips_blank_lines() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "old": true }).unwrap();
    let file = dir.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"_id\": \"a\", \"n\": 1}\n   \n{\"n\": 2}\n{\"_id\": \"b\", \"n\": {\"$numberLong\": \"3\"}}\n",
    )
    .unwrap();
    let out = execute_command(&db, &format!("import {}", file.display())).unwrap();
    assert!(out.starts_with("Imported 3 documents"), "{out}");
    assert_eq!(db.count(), 3);
    assert_eq!(
        db.find_raw("a").unwrap().unwrap().into_bytes(),
        doc! { "_id": "a", "n": 1 }.to_vec().unwrap()
    );
    assert_eq!(db.find("b").unwrap().unwrap().get_i64("n").unwrap(), 3);
}

/// The number is of the documents that are there afterwards, not of the lines.
#[test]
fn import_says_when_a_line_replaces_another() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.insert(doc! { "_id": "b", "n": 0 }).unwrap();
    let file = dir.path().join("in.jsonl");
    let import = |text: &str| {
        std::fs::write(&file, text).unwrap();
        let out = execute_command(&db, &format!("import {}", file.display())).unwrap();
        out.replace(&file.display().to_string(), "FILE")
    };
    assert_eq!(
        import("{\"_id\": \"a\", \"n\": 1}\n{\"_id\": \"a\", \"n\": 2}\n"),
        "Imported 1 document from FILE; 1 line was replaced by a later one with the same _id"
    );
    assert_eq!(db.count(), 2);
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("n").unwrap(), 2);
    // An ObjectId is stored under its digits, so it is the same as a string of
    // them. One that is replaced twice, a new id for each line without one,
    // and a document that was in the database before.
    let oid = "507f1f77bcf86cd799439011";
    assert_eq!(
        import(&format!(
            "{{\"_id\": \"{oid}\"}}\n{{\"_id\": {{\"$oid\": \"{oid}\"}}}}\n{{\"_id\": \"{oid}\"}}\n{{}}\n{{}}\n{{\"_id\": \"b\"}}\n"
        )),
        "Imported 4 documents from FILE; 2 lines were replaced by a later one with the same _id"
    );
    assert_eq!(db.count(), 5);
}

#[test]
fn export_never_overwrites_a_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();
    let before = std::fs::read(&path).unwrap();

    // The database's own file: refused, and left as it was.
    let err = execute_command(&db, &format!("export {}", path.display())).unwrap_err();
    assert!(matches!(err, CommandError::Exists(_)), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("n").unwrap(), 1);

    let other = dir.path().join("notes.txt");
    std::fs::write(&other, "keep me").unwrap();
    let err = execute_command(&db, &format!("export {}", other.display())).unwrap_err();
    assert!(matches!(err, CommandError::Exists(_)), "{err}");
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep me");
}

/// An export under the name of a side file would be read as that file, or
/// written over: `.secondary` made every later open fail.
#[test]
fn export_refuses_the_names_of_the_files_beside_a_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let other = dir.path().join("other.sdb");
    drop(Database::open(&other).unwrap());
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    for name in [
        "db.sdb.secondary",
        "db.sdb.SECONDARY",
        "db.sdb.secondary.tmp",
        "db.sdb.index",
        "db.sdb.index.tmp",
        "db.sdb.torn",
        "db.sdb.compact",
        "db.sdb.partial",
        "other.sdb.secondary",
    ] {
        let file = dir.path().join(name);
        let _ = std::fs::remove_file(&file);
        let err = execute_command(&db, &format!("export {}", file.display())).unwrap_err();
        assert!(
            matches!(err, CommandError::File { .. }) && err.to_string().contains("keeps beside"),
            "{name}: {err}"
        );
        assert!(!file.exists(), "{name}");
    }
    // The same ending without a database it could belong to is only a name.
    let file = dir.path().join("notes.index");
    execute_command(&db, &format!("export {}", file.display())).unwrap();
    assert!(file.exists());
    drop(db);
    Database::open(&path).unwrap();
    Database::open(&other).unwrap();
}

/// A closed database whose lock file has been tidied away is still a database,
/// and an export must not be written under the name of a side file it does not
/// have yet: the library reads `<database>.secondary` as its index definitions,
/// and anything else there stops every later open.
#[test]
fn export_refuses_the_side_files_of_a_database_whose_lock_file_was_deleted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let other = dir.path().join("other.sdb");
    let closed = Database::open(&other).unwrap();
    closed.insert(doc! { "_id": "kept", "n": 1 }).unwrap();
    closed.close().unwrap();
    // What a user who tidies away what looks like a leftover is left with.
    std::fs::remove_file(other.with_extension("sdb.lock")).unwrap();
    assert!(other.with_extension("sdb.index").is_file());

    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let definitions = dir.path().join("other.sdb.secondary");
    let err = execute_command(&db, &format!("export {}", definitions.display())).unwrap_err();
    assert!(err.to_string().contains("keeps beside"), "{err}");
    assert!(!definitions.exists());
    drop(db);

    let reopened = Database::open(&other).unwrap();
    let kept = reopened
        .find("kept")
        .unwrap()
        .expect("the document is still there");
    assert_eq!(kept.get_i32("n").unwrap(), 1);
}

#[test]
fn both_need_a_path() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    for command in ["export", "import"] {
        let err = execute_command(&db, command).unwrap_err();
        assert!(matches!(err, CommandError::Usage(_)), "{err}");
    }
    // An error with a file names the file.
    let err = execute_command(&db, "import /no/such/file.jsonl").unwrap_err();
    assert!(matches!(err, CommandError::File { .. }), "{err}");
    assert!(
        err.to_string().starts_with("/no/such/file.jsonl: "),
        "{err}"
    );
    let err = execute_command(&db, "export /no/such/dir/out.jsonl").unwrap_err();
    assert!(
        err.to_string().starts_with("/no/such/dir/out.jsonl: "),
        "{err}"
    );
}

/// Other tools write one array of documents (`mongoexport --jsonArray`), or a
/// document over several lines. The parser's words alone do not say that it is
/// the layout of the file that is not taken.
#[test]
fn an_array_and_a_document_over_several_lines_are_explained() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("in.jsonl");
    let import = |text: &str| {
        std::fs::write(&file, text).unwrap();
        let e = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
        assert!(matches!(e, CommandError::Import { line: 1, .. }), "{e}");
        e.to_string()
    };
    for array in [
        "[{\"_id\": \"a\"}, {\"_id\": \"b\"}]\n",
        "[{\"_id\": {\"$oid\": \"507f1f77bcf86cd799439011\"}}]\n",
        "[\n  {\"_id\": \"a\"},\n  {\"_id\": \"b\"}\n]\n",
        "[{\"_id\": \"a\"},\n{\"_id\": \"b\"}]\n",
        "  [\n",
    ] {
        let e = import(array);
        assert!(e.contains("one document on each line, not an array"), "{e}");
    }
    let e = import("{\n  \"_id\": \"a\"\n}\n");
    assert!(e.ends_with("a document has to be on one line"), "{e}");
    let e = import("{\"_id\": a}\n");
    assert!(e.ends_with("at line 1 column 9"), "{e}");
    assert_eq!(db.count(), 0);
}

/// A file saved on Windows with a byte order mark and CRLF line ends imports
/// as the same file without them would.
#[test]
fn a_byte_order_mark_and_crlf_line_ends_are_accepted() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("windows.jsonl");
    std::fs::write(
        &file,
        "\u{feff}{\"_id\": \"a\", \"n\": 1}\r\n\r\n{\"_id\": \"b\", \"n\": 2}\r\n",
    )
    .unwrap();
    let out = execute_command(&db, &format!("import {}", file.display())).unwrap();
    assert!(out.starts_with("Imported 2 documents"), "{out}");
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("n").unwrap(), 1);

    // A mark anywhere but at the start is still an error, on its line.
    let file = dir.path().join("late.jsonl");
    std::fs::write(&file, "{\"_id\": \"c\"}\n\u{feff}{\"_id\": \"d\"}\n").unwrap();
    assert!(matches!(
        execute_command(&db, &format!("import {}", file.display())),
        Err(CommandError::Import { line: 2, .. })
    ));
}

/// Windows PowerShell 5.1 writes `>` and `Out-File` as UTF-16 with a byte
/// order mark; such a file imports as its UTF-8 version would.
#[test]
fn a_utf16_file_imports() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let text = "{\"_id\": \"é\", \"n\": 1}\r\n{\"_id\": \"b\", \"n\": 2}\r\n";
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend(unit.to_le_bytes());
    }
    let file = dir.path().join("utf16.jsonl");
    std::fs::write(&file, bytes).unwrap();
    let out = execute_command(&db, &format!("import {}", file.display())).unwrap();
    assert!(out.starts_with("Imported 2 documents"), "{out}");
    assert_eq!(db.find("é").unwrap().unwrap().get_i32("n").unwrap(), 1);
}

/// An integer that only an unsigned 64-bit type holds is refused with its
/// line, as `put` refuses it, instead of being stored as a rounded double.
#[test]
fn an_integer_above_i64_max_is_refused() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("big.jsonl");
    std::fs::write(
        &file,
        "{\"_id\": \"a\", \"n\": 9223372036854775807}\n{\"_id\": \"b\", \"n\": [18446744073709551615]}\n",
    )
    .unwrap();
    match execute_command(&db, &format!("import {}", file.display())) {
        Err(CommandError::Import { line: 2, reason }) => {
            assert!(reason.contains("18446744073709551615"), "{reason}")
        }
        other => panic!("expected an error on line 2, got {other:?}"),
    }
    assert_eq!(db.count(), 0);
    assert!(execute_command(&db, r#"put {"_id": "c", "n": 18446744073709551615}"#).is_err());
}

/// Bytes that are not UTF-8 are reported on their line, as any other bad line
/// is, not as a failure of the whole file.
#[test]
fn a_line_that_is_not_utf8_names_its_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("latin1.jsonl");
    std::fs::write(
        &file,
        b"{\"_id\": \"a\"}\n\n{\"_id\": \"caf\xe9\"}\n{\"_id\": \"c\"}\n",
    )
    .unwrap();
    let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
    assert!(matches!(err, CommandError::Import { line: 3, .. }), "{err}");
    assert_eq!(db.count(), 0);
}

/// `import` reads its file twice, to check it and then to store it, so a pipe
/// or a device would give it nothing the second time and report a success.
#[cfg(unix)]
#[test]
fn a_file_that_is_not_a_regular_file_is_refused() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let err = execute_command(&db, "import /dev/null").unwrap_err();
    assert!(
        matches!(err, CommandError::File { .. }) && err.to_string().contains("regular file"),
        "{err}"
    );
}
