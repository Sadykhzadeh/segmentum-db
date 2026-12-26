//! `index create` and `index drop` take a name or a field in quotes, as the
//! conditions do, for one with a space in it.

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

#[test]
fn a_field_with_a_space_is_indexed_in_quotes() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("q.sdb")).unwrap();
    db.put(doc! { "_id": "a", "home city": "Baku", "n": 1 })
        .unwrap();
    db.put(doc! { "_id": "b", "n": 2 }).unwrap();

    assert_eq!(
        run(&db, r#"index create by_city on "home city""#),
        "Index 'by_city' created on home city: 1 document in it"
    );
    assert_eq!(db.indexes()[0].spec.path(), "home city");
}

#[test]
fn a_name_in_quotes_is_the_name_without_them() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("q.sdb")).unwrap();
    db.put(doc! { "_id": "a", "n": 1 }).unwrap();

    run(&db, r#"index create "by n" on "n" unique"#);
    let indexes = db.indexes();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].name, "by n");
    assert_eq!(indexes[0].spec.path(), "n");
    assert_eq!(indexes[0].entries, 1);
    assert_eq!(run(&db, r#"index drop "by n""#), "Index 'by n' dropped");
    assert!(db.indexes().is_empty());
}

#[test]
fn a_quote_that_is_not_closed_is_an_error() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("q.sdb")).unwrap();
    let e = execute_command(&db, r#"index create by_n on "n"#).unwrap_err();
    assert!(e.to_string().contains("quoted"), "{e}");
    assert!(db.indexes().is_empty());
}

/// A name with a dot in it cannot be indexed, as the README says. In quotes it
/// is one such name, and the command said it had made an index on it: the
/// index was on the path instead, so it held the field of an embedded
/// document, and `unique` enforced nothing on the field that was named.
#[test]
fn a_quoted_field_with_a_dot_is_refused_and_nothing_is_created() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("q.sdb")).unwrap();
    db.put(doc! { "_id": "a", "a.b": 1 }).unwrap();
    db.put(doc! { "_id": "b", "a.b": 1 }).unwrap();

    for line in [
        r#"index create u on "a.b" unique"#,
        r#"index create u on "a.b""#,
        r#"index create "u.1" on "x.y.z""#,
    ] {
        let e = execute_command(&db, line).unwrap_err();
        assert!(e.to_string().contains("cannot be indexed"), "{line}: {e}");
        assert!(db.indexes().is_empty(), "{line}");
    }
    // The path a, then b, is what it always was, and a dot in a name is fine.
    run(&db, "index create by_path on a.b");
    assert_eq!(db.indexes()[0].spec.path(), "a.b");
    assert_eq!(db.indexes()[0].entries, 0);
    run(&db, r#"index drop by_path"#);
    run(&db, r#"index create "by.name" on n"#);
    assert_eq!(db.indexes()[0].name, "by.name");
}
