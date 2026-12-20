//! `and`, `or` and `not` where a field name is expected are named as such,
//! not reported as the unknown operator that follows them.

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn error(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Err(e) => e.to_string(),
        Ok(out) => panic!("{line} succeeded: {out}"),
    }
}

#[test]
fn a_keyword_in_the_place_of_a_field_is_named() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("k.sdb")).unwrap();
    db.put(doc! { "_id": "a", "n": 1, "and": 2 }).unwrap();

    for (line, keyword, column) in [
        ("select where n = 0 or or n = 1", "or", 16),
        ("select where and n = 1", "and", 7),
        ("select where n = 0 and AND n = 1", "AND", 17),
        ("select where n = 0 or and n = 1", "and", 16),
    ] {
        let e = error(&db, line);
        assert!(
            e.contains(&format!("'{keyword}' is not a field")),
            "{line}: {e}"
        );
        assert!(
            e.contains(&format!("at character {column} of")),
            "{line}: {e}"
        );
        assert!(!e.contains("unknown operator"), "{line}: {e}");
    }

    // A field with that name is written in quotes, and still works.
    let out = execute_command(&db, r#"select where "and" = 2"#).unwrap();
    assert!(out.ends_with("Documents: 1"), "{out}");
    // A quoted name with a bad operator is still an unknown operator.
    let e = error(&db, r#"select where "and" ~ 1"#);
    assert!(e.contains("unknown operator '~'"), "{e}");
}
