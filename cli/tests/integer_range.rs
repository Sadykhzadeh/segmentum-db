//! A whole number that does not fit in 64 bits is refused, not stored as a
//! rounded double, wherever the command takes JSON.

use segmentum::Database;
use segmentum_cli::commands::{CommandError, execute_command};
use tempfile::tempdir;

const TOO_BIG: [&str; 3] = [
    "-9223372036854775809",
    "18446744073709551616",
    "123456789012345678901234567890",
];

#[test]
fn put_insert_and_update_refuse_an_integer_outside_i64() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "k"}"#).unwrap();
    for n in TOO_BIG {
        for line in [
            format!(r#"put {{"_id": "a", "n": {n}}}"#),
            format!(r#"insert {{"_id": "a", "list": [{{"n": {n}}}]}}"#),
            format!(r#"update k {{"n": {n}}}"#),
        ] {
            match execute_command(&db, &line) {
                Err(e) => assert!(e.to_string().contains(n), "{line}: {e}"),
                Ok(out) => panic!("{line} was accepted: {out}"),
            }
        }
    }
    assert_eq!(db.count(), 1);
}

#[test]
fn the_edges_of_i64_and_numbers_that_are_not_integers_are_kept() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    execute_command(
        &db,
        r#"put {"_id": "ok", "lo": -9223372036854775808, "hi": 9223372036854775807, "f": 123456789012345678901234567890.0, "e": 1e30, "s": "123456789012345678901234567890 \" 99999999999999999999"}"#,
    )
    .unwrap();
    let doc = db.find("ok").unwrap().unwrap();
    assert_eq!(doc.get_i64("lo").unwrap(), i64::MIN);
    assert_eq!(doc.get_i64("hi").unwrap(), i64::MAX);
    assert!(doc.get_f64("f").is_ok() && doc.get_f64("e").is_ok());
}

#[test]
fn import_refuses_an_integer_outside_i64_with_its_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    for n in TOO_BIG {
        let file = dir.path().join("big.jsonl");
        std::fs::write(
            &file,
            format!("{{\"_id\": \"a\"}}\n{{\"_id\": \"b\", \"n\": [{n}]}}\n"),
        )
        .unwrap();
        match execute_command(&db, &format!("import {}", file.display())) {
            Err(CommandError::Import { line: 2, reason }) => {
                assert!(reason.contains(n), "{reason}")
            }
            other => panic!("expected an error on line 2, got {other:?}"),
        }
    }
    assert_eq!(db.count(), 0);
}
