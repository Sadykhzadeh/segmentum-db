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
