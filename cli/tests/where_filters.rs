//! `where` and `limit` on `select`, `scan` and `count`.

use bson::doc;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

/// Sixty people, `u01` to `u60`: the age is the number, the city alternates,
/// and a few have fields the others do not.
fn people() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("people.sdb")).unwrap();
    for n in 1..=60i32 {
        let mut person = doc! {
            "_id": format!("u{n:02}"),
            "name": format!("Person {n}"),
            "age": n,
            "address": { "city": if n % 2 == 0 { "Baku" } else { "Ganja" } },
        };
        match n {
            // The same number in the other numeric types.
            5 => person.insert("age", 5i64),
            6 => person.insert("age", 6.0),
            7 => person.insert("age", "7"),
            8 => person.insert("age", bson::Bson::Null),
            9 => person.remove("age"),
            10 => person.insert("tags", vec!["a", "b"]),
            _ => None,
        };
        db.put(person).unwrap();
    }
    db.put(doc! { "_id": "w/1", "age": 40 }).unwrap();
    db.put(doc! { "_id": "w/2", "age": 20 }).unwrap();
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

/// The ids in the first column of a table, in order.
fn ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.starts_with('│'))
        .skip(1)
        .map(|l| l.split('│').nth(1).unwrap().trim().to_string())
        .collect()
}

#[test]
fn select_where_lists_what_matches_in_key_order() {
    let (db, _dir) = people();
    let out = run(&db, "select where age >= 56 and age < 60");
    assert_eq!(ids(&out), ["u56", "u57", "u58", "u59"]);
    assert!(out.ends_with("Documents: 4"), "{out}");

    // A dotted path, a string, and the order of the conditions.
    let out = run(&db, r#"select where address.city = "Baku" and age <= 12"#);
    // u08's age is null, which no order takes in.
    assert_eq!(ids(&out), ["u02", "u04", "u06", "u10", "u12"]);
}

#[test]
fn numbers_match_by_value_whatever_their_type() {
    let (db, _dir) = people();
    // u05 is an Int64, u06 a double, u07 a string, u08 null, u09 has no age.
    let out = run(&db, "select where age > 4 and age < 7");
    assert_eq!(ids(&out), ["u05", "u06"]);
    assert_eq!(ids(&run(&db, "select where age = 5")), ["u05"]);
    assert_eq!(ids(&run(&db, "select where age = 6")), ["u06"]);
    assert_eq!(ids(&run(&db, "select where age = 6.0")), ["u06"]);
    // A string never takes part in an order, and `!=` is `not =`.
    let out = run(&db, "select where age < 100 and age >= 7");
    assert!(!ids(&out).contains(&"u07".to_string()), "{out}");
    assert!(!ids(&out).contains(&"u08".to_string()), "{out}");
    assert!(!ids(&out).contains(&"u09".to_string()), "{out}");
    let out = run(&db, "select where age != 7 and age != 8 limit 100");
    assert!(ids(&out).contains(&"u09".to_string()), "{out}");
    assert_eq!(ids(&run(&db, "select where age = \"7\"")), ["u07"]);
    assert_eq!(ids(&run(&db, "select where age = null")), ["u08"]);
}

#[test]
fn exists_prefix_and_array_positions() {
    let (db, _dir) = people();
    let out = run(
        &db,
        "select * where age exists and name prefix \"Person \" and age > 4 and age < 7",
    );
    assert_eq!(ids(&out), ["u05", "u06"]);
    assert_eq!(ids(&run(&db, "select where tags exists")), ["u10"]);
    assert_eq!(ids(&run(&db, "select where tags.1 = \"b\"")), ["u10"]);
    assert_eq!(
        ids(&run(&db, "select where tags = [\"a\", \"b\"]")),
        ["u10"]
    );
    assert_eq!(ids(&run(&db, "select where age exists limit 1")), ["u01"]);
    // `_id` is a field like another.
    assert_eq!(
        ids(&run(&db, "select where _id prefix \"w/\"")),
        ["w/1", "w/2"]
    );
    assert_eq!(
        ids(&run(&db, "select where _id > \"u59\" and _id < \"w\"")),
        ["u60"]
    );
}

#[test]
fn the_first_fifty_are_shown_unless_there_is_a_star_or_a_limit() {
    let (db, _dir) = people();
    let out = run(&db, "select where age >= 1");
    assert_eq!(ids(&out).len(), 50);
    assert!(
        out.contains("Showing 50 of 59 matching documents. Use 'select * where ...' to show all."),
        "{out}"
    );
    assert_eq!(ids(&run(&db, "select * where age >= 1")).len(), 59);
    let out = run(&db, "select where age >= 1 limit 55");
    assert_eq!(ids(&out).len(), 55);
    assert!(
        out.contains("Documents: 55 (limit 55 reached; there may be more)"),
        "{out}"
    );
    // A limit larger than what matches is not reached.
    let out = run(&db, "select where age >= 58 limit 10");
    assert!(out.ends_with("Documents: 3"), "{out}");
    assert_eq!(ids(&run(&db, "select limit 2")), ["u01", "u02"]);
    assert_eq!(ids(&run(&db, "select * limit 2")), ["u01", "u02"]);
}

#[test]
fn nothing_matching_says_so() {
    let (db, _dir) = people();
    assert_eq!(
        run(&db, "select where age > 1000"),
        "No matching documents."
    );
    assert_eq!(
        run(&db, "scan w/ where age > 1000"),
        "No matching documents with prefix 'w/'."
    );
    assert_eq!(run(&db, "count where age > 1000"), "0 matching documents");
}

#[test]
fn scan_filters_inside_its_prefix() {
    let (db, _dir) = people();
    let out = run(&db, "scan w/ where age > 30");
    assert_eq!(ids(&out), ["w/1"]);
    assert!(out.ends_with("Documents: 1"), "{out}");
    assert_eq!(
        ids(&run(&db, "scan u5 where age >= 55")),
        ["u55", "u56", "u57", "u58", "u59"]
    );
    assert_eq!(ids(&run(&db, "scan u limit 3")), ["u01", "u02", "u03"]);
    let out = run(&db, "scan u where age > 0");
    assert!(
        out.contains("Showing 50 of 57 matching documents with prefix 'u'. Use 'scan u * where ...' to show all."),
        "{out}"
    );
    assert_eq!(ids(&run(&db, "scan u * where age > 0")).len(), 57);
    // A quoted prefix, with spaces and the words in it.
    db.put(doc! { "_id": "a where b", "age": 1 }).unwrap();
    db.put(doc! { "_id": "a where c", "age": 2 }).unwrap();
    let out = run(&db, r#"scan "a where " where age > 1"#);
    assert_eq!(ids(&out), ["a where c"]);
    let out = run(&db, r#"scan "a where " * limit 5"#);
    assert_eq!(ids(&out), ["a where b", "a where c"]);
    // The old forms are as they were.
    assert!(run(&db, "scan w/").contains("Documents: 2"));
    assert_eq!(
        run(&db, "scan nowhere"),
        "No documents with prefix 'nowhere'."
    );
}

#[test]
fn count_with_conditions_and_a_limit() {
    let (db, _dir) = people();
    assert_eq!(run(&db, "count where age >= 50"), "11 matching documents");
    assert_eq!(
        run(&db, "count u where age >= 50"),
        "11 matching documents with prefix 'u'"
    );
    assert_eq!(
        run(&db, "count w/ where age >= 50"),
        "0 matching documents with prefix 'w/'"
    );
    assert_eq!(run(&db, "count where age = 40"), "2 matching documents");
    assert_eq!(
        run(&db, r#"count where address.city = "Baku""#),
        "30 matching documents"
    );
    assert_eq!(
        run(&db, "count where age >= 50 limit 3"),
        "3 matching documents (limit 3 reached; there may be more)"
    );
    assert_eq!(
        run(&db, "count where age >= 50 limit 30"),
        "11 matching documents"
    );
    assert_eq!(
        run(&db, "count u limit 4"),
        "4 documents with prefix 'u' (limit 4 reached; there may be more)"
    );
    assert_eq!(run(&db, "count"), "62 documents");
    assert_eq!(run(&db, "count u"), "60 documents with prefix 'u'");
}

#[test]
fn a_word_that_stands_alone_is_an_id_or_a_prefix_as_before() {
    let (db, _dir) = people();
    db.put(doc! { "_id": "where", "age": 1 }).unwrap();
    db.put(doc! { "_id": "limit 5", "age": 1 }).unwrap();
    assert!(run(&db, "select where").contains(r#""_id":"where""#));
    assert_eq!(run(&db, "count where"), "1 document with prefix 'where'");
    assert_eq!(
        run(&db, r#"count "limit 5""#),
        "1 document with prefix 'limit 5'"
    );
    assert!(run(&db, r#"scan "limit 5""#).contains("Documents: 1"));
    // As the first word with more after it, it is the clause.
    assert_eq!(
        run(&db, "count limit 5"),
        "5 documents (limit 5 reached; there may be more)"
    );
    assert!(run(&db, r#"select "limit 5""#).contains(r#""_id":"limit 5""#));
}

#[test]
fn bad_clauses_are_errors_that_say_why_and_change_nothing() {
    let (db, _dir) = people();
    for (line, said) in [
        ("select where age", "operator"),
        ("select where age ~ 1", "unknown operator '~'"),
        ("select where age >", "value"),
        ("select where name = Alice", "in quotes"),
        ("select where age = 1 or age = 2", "found 'or'"),
        ("select where age = 1 and", "field name"),
        ("select where age > null", "compare a number"),
        ("select where age prefix 1", "takes a string"),
        ("select where age = 12345678901234567890123", "does not fit"),
        ("select limit 0", "at least 1"),
        ("select where age = 1 limit x", "at least 1"),
        ("scan u where age", "operator"),
        ("count where age ~ 1", "unknown operator"),
        ("select u01 where age = 1", "do not go with an id"),
        ("select u01 limit 1", "do not go with an id"),
        ("scan where age = 1", "scan <prefix>"),
    ] {
        let e = error(&db, line);
        assert!(e.contains(said), "{line}: {e}");
    }
    assert!(error(&db, "select where age ~ 1").starts_with("Invalid condition: "));
    assert_eq!(db.count(), 62);
}

#[test]
fn it_works_on_a_database_open_read_only() {
    let (db, dir) = people();
    drop(db);
    let db = Database::open_read_only(dir.path().join("people.sdb")).unwrap();
    assert_eq!(run(&db, "count where age >= 50"), "11 matching documents");
    assert_eq!(ids(&run(&db, "select where age > 58 limit 1")), ["u59"]);
}

#[test]
fn a_damaged_record_that_is_read_is_an_error_not_a_skipped_row() {
    use std::io::{Seek, SeekFrom, Write};

    let (db, dir) = people();
    let path = dir.path().join("people.sdb");
    let bytes = std::fs::read(&path).unwrap();
    let key = b"u60";
    let at = bytes.windows(3).position(|w| w == key).unwrap() as u64 + 3 + 4 + 6;
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&[0xAB]).unwrap();
    drop(file);
    assert!(execute_command(&db, "count where age > 0").is_err());
    // A limit that stops before the damage does not read it.
    assert_eq!(
        ids(&run(&db, "select where age > 0 limit 2")),
        ["u01", "u02"]
    );
}

#[test]
fn a_lone_where_selects_the_document_of_that_id() {
    let (db, _dir) = people();
    assert!(error(&db, "select where").contains("not found"));
}
