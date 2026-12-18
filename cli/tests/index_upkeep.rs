//! Indexes stay right after writes, and a unique index treats equal numbers
//! of different types as one value.

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn a_symbol_is_not_found_by_a_string_condition_with_or_without_an_index() {
    let dir = tempdir().unwrap();
    let with = Database::open(dir.path().join("a.sdb")).unwrap();
    let without = Database::open(dir.path().join("b.sdb")).unwrap();
    for n in 0..200 {
        let v = match n % 10 {
            0 => Bson::Symbol(format!("s{}", n % 7)),
            1 => Bson::String(format!("s{}", n % 7)),
            _ => Bson::Int32(n),
        };
        let d = doc! { "_id": format!("y{n:03}"), "s": v };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("is", IndexSpec::field("s")).unwrap();
    for line in [
        "select * where s = \"s3\"",
        "count where s >= \"s0\" and s <= \"s9\"",
        "count where s > \"s2\"",
        "count where s < \"t\"",
        "count where s prefix \"s\"",
        "select * where s = \"s3\" order by s",
    ] {
        assert_eq!(run(&with, line), run(&without, line), "{line}");
    }
}

#[test]
fn an_index_follows_delete_update_and_import_after_an_index_backed_where() {
    let dir = tempdir().unwrap();
    let with = Database::open(dir.path().join("a.sdb")).unwrap();
    let without = Database::open(dir.path().join("b.sdb")).unwrap();
    for n in 0..200 {
        let d = doc! { "_id": format!("u{n:03}"), "n": n % 50, "k": n };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("in", IndexSpec::field("n")).unwrap();
    let file = dir.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"_id\":\"u001\",\"n\":7}\n{\"_id\":\"new\",\"n\":3}\n{\"n\":7}\n",
    )
    .unwrap();
    let steps = [
        "count where n = 3".to_string(),
        "delete u003".to_string(),
        "count where n = 3".to_string(),
        "update u053 {\"n\": 9, \"k\": 0}".to_string(),
        "count where n = 3".to_string(),
        "count where n = 9".to_string(),
        format!("import {}", file.display()),
        "select * where n = 7 order by k".to_string(),
        "count where n >= 3 and n <= 4".to_string(),
        "put {\"_id\": \"u100\", \"n\": \"x\"}".to_string(),
        "count where n = 0".to_string(),
        "select * where n = 9".to_string(),
    ];
    for line in &steps {
        let a = run(&with, line);
        let b = run(&without, line);
        // Ids that the import generates differ between the two runs.
        if !line.starts_with("import") && !line.contains("order by") {
            assert_eq!(a, b, "{line}");
        }
    }
    for line in [
        "count where n = 7",
        "count where n = 3",
        "count where n = 9",
        "count",
    ] {
        assert_eq!(run(&with, line), run(&without, line), "{line}");
    }
    let n = with
        .count_index("in", Bson::Int32(7)..=Bson::Int32(7))
        .unwrap();
    assert_eq!(n, 6, "entries for 7");
}

#[test]
fn a_unique_index_sees_equal_numbers_of_different_types_as_one_value() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("u.sdb")).unwrap();
    db.put(doc! { "_id": "i", "v": 5i32 }).unwrap();
    db.put(doc! { "_id": "d", "v": 5.0f64 }).unwrap();
    let out = run(&db, "index create uv on v unique");
    assert_eq!(
        out,
        "error: the unique index 'uv' cannot be created: documents 'i' and 'd' have the same value in 'v'"
    );
    db.delete("d").unwrap();
    assert!(run(&db, "index create uv on v unique").starts_with("Index 'uv' created"));
    let out = run(&db, "put {\"_id\": \"l\", \"v\": {\"$numberLong\": \"5\"}}");
    assert!(
        out.starts_with("error:") && out.contains("unique index 'uv'"),
        "{out}"
    );
    assert_eq!(run(&db, "count"), "1 document");
}
