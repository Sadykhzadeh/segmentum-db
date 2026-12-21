//! `update merge <JSON> where <conditions> [limit N]`.

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

fn open() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("m.sdb")).unwrap();
    (db, dir)
}

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn error(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Err(e) => e.to_string(),
        Ok(out) => panic!("{line} succeeded: {out}"),
    }
}

fn ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.starts_with('│'))
        .skip(1)
        .map(|l| l.split('│').nth(1).unwrap().trim().to_string())
        .collect()
}

fn people() -> (Database, TempDir) {
    let (db, dir) = open();
    for n in 0..40i32 {
        let mut d = doc! { "_id": format!("p{n:02}"), "age": n, "city": if n % 3 == 0 { "Baku" } else { "Ganja" }, "keep": n * 2 };
        if n % 7 == 0 {
            d.remove("age");
        }
        if n % 5 == 0 {
            d.insert("age", "old");
        }
        db.put(d).unwrap();
    }
    (db, dir)
}

#[test]
fn it_changes_exactly_what_select_shows_and_keeps_the_other_fields() {
    for (w, limit) in [
        ("age >= 30", ""),
        ("city = \"Baku\"", ""),
        ("age exists", " limit 4"),
        ("not age exists", ""),
        ("age = 99", ""),
        ("age != 3 or city = \"Baku\"", " limit 7"),
    ] {
        let (db, _dir) = people();
        let before: Vec<_> = db
            .list()
            .iter()
            .map(|i| db.find(i).unwrap().unwrap())
            .collect();
        let shown = ids(&run(&db, &format!("select * where {w}{limit}")));
        let out = run(
            &db,
            &format!("update merge {{\"flag\": true, \"city\": \"X\"}} where {w}{limit}"),
        );
        if shown.is_empty() {
            assert_eq!(out, "No matching documents.");
        } else {
            let noun = if shown.len() == 1 {
                "document"
            } else {
                "documents"
            };
            assert_eq!(out, format!("Updated {} {noun}", shown.len()));
        }
        for old in before {
            let id = old.get_str("_id").unwrap().to_string();
            let now = db.find(&id).unwrap().unwrap();
            if shown.contains(&id) {
                let mut want = old.clone();
                want.insert("flag", true);
                want.insert("city", "X");
                assert_eq!(now, want, "{id}");
            } else {
                assert_eq!(now, old, "{id}");
            }
        }
    }
}

#[test]
fn it_is_all_or_none_and_refuses_what_it_cannot_do() {
    let (db, _dir) = people();
    run(&db, "index create by_keep on keep unique");
    let before: Vec<_> = db
        .list()
        .iter()
        .map(|i| db.find(i).unwrap().unwrap())
        .collect();
    let e = error(&db, "update merge {\"keep\": 1} where age >= 30");
    assert!(e.contains("unique"), "{e}");
    let after: Vec<_> = db
        .list()
        .iter()
        .map(|i| db.find(i).unwrap().unwrap())
        .collect();
    assert_eq!(before, after);
    for line in [
        "update merge {\"a\": 1} where",
        "update merge {} where age = 1",
        "update merge {\"_id\": \"x\", \"a\": 1} where age = 1",
        "update merge {\"a\": 1} where age = 1 order by age",
        "update merge {\"a\": 1} where age = 1 fields age",
    ] {
        let e = error(&db, line);
        assert!(!e.is_empty(), "{line}");
    }
    let still: Vec<_> = db
        .list()
        .iter()
        .map(|i| db.find(i).unwrap().unwrap())
        .collect();
    assert_eq!(before, still);
}

#[test]
fn without_a_where_it_is_an_update_of_the_id_merge() {
    let (db, _dir) = open();
    db.put(doc! { "_id": "merge", "a": 1 }).unwrap();
    assert_eq!(run(&db, "update merge {\"b\": 2}"), "Updated doc merge");
    assert_eq!(
        db.find("merge").unwrap().unwrap(),
        doc! { "_id": "merge", "b": 2 }
    );
}

#[test]
fn a_where_inside_the_document_is_part_of_the_document() {
    let (db, _dir) = open();
    db.put(doc! { "_id": "merge", "a": 1 }).unwrap();
    assert_eq!(
        run(&db, "update merge {\"t\": \"x where y\"}"),
        "Updated doc merge"
    );
}

#[test]
fn it_is_refused_read_only() {
    let (db, dir) = people();
    drop(db);
    let db = Database::open_read_only(dir.path().join("m.sdb")).unwrap();
    assert!(error(&db, "update merge {\"a\": 1} where age = 1").contains("read-only"));
}
