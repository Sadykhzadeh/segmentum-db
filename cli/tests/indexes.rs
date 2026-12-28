//! `index create`, `index drop` and `indexes`.

use bson::doc;
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn error(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Err(e) => e.to_string(),
        Ok(out) => panic!("{line} succeeded: {out}"),
    }
}

#[test]
fn indexes_are_created_listed_and_dropped() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("i.sdb")).unwrap();
    assert!(run(&db, "indexes").starts_with("No indexes."));
    for (id, age) in [("a", 30), ("b", 25)] {
        db.put(doc! { "_id": id, "age": age, "email": format!("{id}@x") })
            .unwrap();
    }
    db.put(doc! { "_id": "c" }).unwrap();

    assert_eq!(
        run(&db, "index create by_age on age"),
        "Index 'by_age' created on age: 2 documents in it"
    );
    assert_eq!(
        run(&db, "index create by_email on email UNIQUE"),
        "Index 'by_email' created on email (unique): 2 documents in it"
    );
    let out = run(&db, "indexes");
    assert!(out.contains("by_age") && out.contains("by_email"), "{out}");
    assert!(out.contains("yes") && out.contains("no"), "{out}");
    assert!(out.ends_with("2 indexes"), "{out}");

    // The index is kept up to date, and a unique one refuses a clash.
    run(&db, r#"insert {"_id": "d", "age": 1, "email": "d@x"}"#);
    assert!(run(&db, "indexes").contains(" 3 "));
    let e = error(&db, r#"insert {"_id": "e", "email": "a@x"}"#);
    assert!(
        e.contains("unique index 'by_email'") && e.contains("'a'"),
        "{e}"
    );

    assert_eq!(run(&db, "index drop by_age"), "Index 'by_age' dropped");
    assert!(run(&db, "indexes").ends_with("1 index"));
    assert_eq!(db.count(), 4);
}

#[test]
fn mistakes_are_explained() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("i.sdb")).unwrap();
    db.put(doc! { "_id": "a", "k": 1 }).unwrap();
    db.put(doc! { "_id": "b", "k": 1.0 }).unwrap();
    db.put(doc! { "_id": "c", "k": 2 }).unwrap();
    run(&db, "index create k1 on k");
    assert_eq!(
        error(&db, "index create k1 on k"),
        "Index 'k1' already exists"
    );
    assert_eq!(error(&db, "index drop nope"), "Index 'nope' does not exist");
    let e = error(&db, "index create u on k unique");
    assert_eq!(
        e,
        "the unique index 'u' cannot be created: documents 'a' and 'b' have the same value in 'k'"
    );
    assert!(error(&db, "index create bad name on k").contains("Usage"));
    assert!(error(&db, "index create x on a..b").contains("not valid"));
    assert!(error(&db, "index").contains("Usage: index create"));
    assert!(error(&db, "index create x").contains("Usage"));
    assert!(error(&db, "indexes now").contains("Usage: indexes"));
    // Nothing was created by the failures.
    assert!(run(&db, "indexes").ends_with("1 index"));
}

#[test]
fn a_read_only_session_lists_indexes_and_refuses_to_change_them() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("i.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.put(doc! { "_id": "a", "k": 1 }).unwrap();
        run(&db, "index create k1 on k");
    }
    let db = Database::open_read_only(&path).unwrap();
    assert!(run(&db, "indexes").contains("k1"));
    for line in ["index create k2 on k", "index drop k1", "INDEX DROP k1"] {
        assert!(error(&db, line).contains("open read-only"), "{line}");
    }
    assert!(run(&db, "indexes").ends_with("1 index"));
}

#[test]
fn indexes_made_by_the_library_are_shown_as_what_they_are() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("i.sdb")).unwrap();
    db.put(doc! { "_id": "a", "city": "Baku", "age": 30, "tags": ["x", "y"] })
        .unwrap();
    db.create_index("by_place", IndexSpec::fields(["city", "age"]))
        .unwrap();
    db.create_index("by_tag", IndexSpec::field("tags").multikey())
        .unwrap();
    let out = execute_command(&db, "indexes").unwrap();
    let row = |name: &str| {
        let line = out.lines().find(|l| l.contains(name)).unwrap();
        line.split('│').map(str::trim).collect::<Vec<_>>().join("|")
    };
    assert_eq!(row("by_place"), "|by_place|city, age|no|1|");
    assert_eq!(row("by_tag"), "|by_tag|tags (each element)|no|2|");
}

#[test]
fn a_unique_index_that_cannot_be_created_names_the_two_that_clash_in_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("i.sdb")).unwrap();
    // Numbers inside an array or a document are one value to an index
    // whatever their type, and so is a NaN.
    db.put(doc! { "_id": "a", "list": [1], "map": { "k": 1 }, "n": f64::NAN })
        .unwrap();
    db.put(doc! { "_id": "b", "list": [1.0], "map": { "k": 1_i64 }, "n": f64::NAN })
        .unwrap();
    for field in ["list", "map", "n"] {
        assert_eq!(
            error(&db, &format!("index create u on {field} unique")),
            format!(
                "the unique index 'u' cannot be created: documents 'a' and 'b' have the same value in '{field}'"
            )
        );
    }

    // An item of an array is not in an index on `tags.0`, so the document
    // that has it clashes with nothing.
    db.put(doc! { "_id": "c", "tags": ["x"] }).unwrap();
    db.put(doc! { "_id": "d", "tags": { "0": "x" } }).unwrap();
    db.put(doc! { "_id": "e", "tags": { "0": "x" } }).unwrap();
    assert_eq!(
        error(&db, "index create u on tags.0 unique"),
        "the unique index 'u' cannot be created: documents 'd' and 'e' have the same value in 'tags.0'"
    );
}
