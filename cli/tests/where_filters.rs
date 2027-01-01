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
        out.contains("Showing 50 of 59 matching documents. Use 'select * ...' with the same clauses to show all."),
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
        out.contains("Showing 50 of 57 matching documents with prefix 'u'. Use 'scan u * ...' with the same clauses to show all."),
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
        ("select where age = 1 xor age = 2", "unexpected 'xor'"),
        ("select where age = 1 and", "field name"),
        ("select where age > null", "compare a number"),
        ("select where age prefix 1", "takes a string"),
        ("select where age = 12345678901234567890123", "does not fit"),
        ("select limit 0", "at least 1"),
        ("select where age = 1 limit x", "at least 1"),
        ("scan u where age", "operator"),
        ("count where age ~ 1", "unknown operator"),
        ("select u01 where age = 1", "only fields goes with an id"),
        ("select u01 limit 1", "only fields goes with an id"),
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

#[test]
fn or_not_and_parentheses_use_the_usual_precedence() {
    let (db, _dir) = people();
    // and binds tighter than or.
    let out = run(
        &db,
        "select where age = 1 or age = 2 and age = 3 or age = 4",
    );
    assert_eq!(ids(&out), ["u01", "u04"]);
    let out = run(&db, "select where (age = 1 or age = 2) and age < 2");
    assert_eq!(ids(&out), ["u01"]);
    let out = run(&db, "select where not age >= 3 and age exists");
    // A string and a null are not >= 3, so `not` takes them.
    assert_eq!(ids(&out), ["u01", "u02", "u07", "u08"]);
    let out = run(&db, "select where not (age >= 3 or age = 1) and age exists");
    assert_eq!(ids(&out), ["u02", "u07", "u08"]);
    assert_eq!(
        run(&db, "count where age = 40 or _id prefix \"w/\""),
        "3 matching documents"
    );
    // The position of the problem is in the message.
    let e = error(&db, "select where (age = 1 or age = 2");
    assert!(
        e.contains("this '(' is never closed (at character 7 of"),
        "{e}"
    );
    let e = error(&db, "select where age = 1 or");
    assert!(e.contains("expected a field name"), "{e}");
    let e = error(&db, "select where age = 1) or age = 2");
    assert!(
        e.contains("this ')' has no '(' before it (at character 14 of"),
        "{e}"
    );
}

#[test]
fn contains_looks_for_an_item_of_an_array() {
    let (db, _dir) = people();
    db.put(doc! { "_id": "t1", "tags": ["red", 5, 2.5] })
        .unwrap();
    db.put(doc! { "_id": "t2", "tags": ["blue", 5.0] }).unwrap();
    db.put(doc! { "_id": "t3", "tags": "red" }).unwrap();
    assert_eq!(
        ids(&run(&db, r#"select where tags contains "red""#)),
        ["t1"]
    );
    assert_eq!(ids(&run(&db, "select where tags contains 5")), ["t1", "t2"]);
    assert_eq!(ids(&run(&db, "select where tags contains 2.5")), ["t1"]);
    assert_eq!(
        ids(&run(
            &db,
            r#"select where tags contains "a" or tags.0 = "blue""#
        )),
        ["t2", "u10"]
    );
    assert_eq!(
        run(
            &db,
            r#"count where not tags contains "red" and tags exists"#
        ),
        "3 matching documents"
    );
}

#[test]
fn order_by_sorts_the_matches_and_limit_cuts_after_it() {
    let (db, _dir) = people();
    let out = run(&db, "select where age >= 56 order by age desc");
    assert_eq!(ids(&out), ["u60", "u59", "u58", "u57", "u56"]);
    let out = run(&db, "select where age >= 56 order by age desc limit 2");
    assert_eq!(ids(&out), ["u60", "u59"]);
    assert!(out.contains("Showing 2 of 5 matching documents."), "{out}");
    // Ascending is the default; ties keep their key order; missing last.
    let out = run(
        &db,
        r#"select where _id prefix "u0" order by address.city limit 4"#,
    );
    assert_eq!(ids(&out), ["u02", "u04", "u06", "u08"]);
    let out = run(&db, "scan u0 order by age limit 9");
    // u07 is a string, u08 null and u09 has no age: after the numbers, in that kind order.
    assert_eq!(
        ids(&out),
        [
            "u08", "u01", "u02", "u03", "u04", "u05", "u06", "u07", "u09"
        ]
    );
    assert!(error(&db, "count order by age").contains("count"));
}

#[test]
fn fields_choose_what_the_table_and_the_json_show() {
    let (db, _dir) = people();
    let out = run(&db, "select where age = 2 fields name, address.city");
    assert!(
        out.contains(r#"name: "Person 2", address.city: "Baku""#),
        "{out}"
    );
    assert!(!out.contains("age"), "{out}");
    let json = run(&db, "select u02 fields age, address.city, nope");
    assert_eq!(json, r#"{"_id":"u02","age":2,"address.city":"Baku"}"#);
    assert_eq!(
        run(&db, r#"select "u02" fields name"#),
        r#"{"_id":"u02","name":"Person 2"}"#
    );
    assert!(error(&db, "select u02 where age = 2").contains("only fields goes with an id"));
    assert!(error(&db, "select nope fields age").contains("not found"));
    // A quoted segment names a field with a dot or a space.
    db.put(doc! { "_id": "q", "a.b": { "c d": 1 }, "plain": 2 })
        .unwrap();
    assert_eq!(ids(&run(&db, r#"select where "a.b"."c d" = 1"#)), ["q"]);
    assert_eq!(
        run(&db, r#"select q fields "a.b"."c d", plain"#),
        r#"{"_id":"q","a.b.c d":1,"plain":2}"#
    );
}

#[test]
fn export_writes_only_the_documents_that_match() {
    let (db, dir) = people();
    let lines = |name: &str| -> Vec<String> {
        std::fs::read_to_string(dir.path().join(name))
            .unwrap()
            .lines()
            .map(|l| {
                let json: serde_json::Value = serde_json::from_str(l).unwrap();
                json["_id"].as_str().unwrap().to_string()
            })
            .collect()
    };
    let path = |name: &str| dir.path().join(name).display().to_string();

    let out = run(
        &db,
        &format!(
            "export {} where age >= 59 or _id prefix \"w/\"",
            path("a.jsonl")
        ),
    );
    assert!(out.starts_with("Exported 4 documents to "), "{out}");
    assert_eq!(lines("a.jsonl"), ["u59", "u60", "w/1", "w/2"]);

    let out = run(&db, &format!("export {} limit 2", path("b.jsonl")));
    assert!(out.starts_with("Exported 2 documents"), "{out}");
    assert_eq!(lines("b.jsonl"), ["u01", "u02"]);

    // A quoted path with a space, then the clause.
    let quoted = dir.path().join("my dump.jsonl");
    let out = run(
        &db,
        &format!("export \"{}\" where age = 40 limit 1", quoted.display()),
    );
    assert!(out.starts_with("Exported 1 document to "), "{out}");
    assert_eq!(lines("my dump.jsonl"), ["u40"]);

    // Nothing matching writes an empty file; a bad clause writes none.
    run(
        &db,
        &format!("export {} where age > 1000", path("none.jsonl")),
    );
    assert_eq!(lines("none.jsonl"), Vec::<String>::new());
    let e = error(&db, &format!("export {} where age ~ 1", path("bad.jsonl")));
    assert!(e.starts_with("Invalid condition"), "{e}");
    assert!(!dir.path().join("bad.jsonl").exists());
    let e = error(&db, &format!("export {} order by age", path("bad2.jsonl")));
    assert!(e.contains("export <path>"), "{e}");
    assert!(!dir.path().join("bad2.jsonl").exists());

    // What was exported imports back.
    let other = Database::open(dir.path().join("other.sdb")).unwrap();
    run(&other, &format!("import {}", path("a.jsonl")));
    assert_eq!(other.count(), 4);
}

#[test]
fn a_limited_order_by_keeps_the_first_rows_of_the_full_ordering() {
    let dir = tempfile::tempdir().unwrap();
    let db = segmentum::Database::open(dir.path().join("o.sdb")).unwrap();
    // Many ties, and more documents than the buffer holds before it is cut.
    for i in 0..700 {
        db.put(bson::doc! { "_id": format!("r{i:04}"), "k": (i * 37) % 9, "j": i })
            .unwrap();
    }
    db.put(bson::doc! { "_id": "none" }).unwrap();
    let rows = |line: &str| -> Vec<String> {
        let out = execute_command(&db, line).unwrap();
        out.lines()
            .filter(|l| l.starts_with("│ r") || l.starts_with("│ none"))
            .map(|l| l.split('│').nth(1).unwrap().trim().to_string())
            .collect()
    };
    for order in ["k", "k desc", "j desc", "nope"] {
        let all = rows(&format!("select * where j >= 0 order by {order}"));
        assert_eq!(all.len(), 700);
        for n in [1, 3, 64, 65, 200] {
            let first = rows(&format!("select * where j >= 0 order by {order} limit {n}"));
            assert_eq!(first, all[..n], "order by {order} limit {n}");
        }
        assert_eq!(
            rows(&format!("select where j >= 0 order by {order}")),
            all[..50]
        );
    }
}

#[test]
fn any_matches_an_item_of_an_array_of_documents() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("orders.sdb")).unwrap();
    for d in [
        doc! { "_id": "o1", "items": [{ "sku": "a", "qty": 1 }, { "sku": "b", "qty": 5 }] },
        doc! { "_id": "o2", "items": [{ "sku": "a", "qty": 9 }] },
        doc! { "_id": "o3", "items": [3, "x"] },
        doc! { "_id": "o4" },
        doc! { "_id": "o5", "items": [] },
        doc! { "_id": "o6", "items": { "sku": "a", "qty": 9 } },
        doc! { "_id": "o7", "items": [[{ "sku": "a", "qty": 9 }]] },
        doc! { "_id": "o8", "items": [{ "sub": [{ "x": 1 }] }] },
    ] {
        db.put(d).unwrap();
    }
    let found = |cond: &str| ids(&run(&db, &format!("select * where {cond}")));

    // Both tests on the same item: o1 has an "a" and a quantity of 5, in two items.
    assert_eq!(found(r#"items any (sku = "a" and qty >= 5)"#), ["o2"]);
    assert_eq!(
        found(r#"items any (sku = "a") and items any (qty >= 5)"#),
        ["o1", "o2"]
    );
    assert_eq!(found(r#"items any (sku = "b")"#), ["o1"]);
    assert_eq!(found(r#"items any (qty > 100 or sku = "b")"#), ["o1"]);
    assert_eq!(found(r#"items any (sku exists)"#), ["o1", "o2"]);
    // Not an array of documents: nothing to match, and `not` is the opposite.
    assert_eq!(
        found(r#"not items any (sku = "a")"#),
        ["o3", "o4", "o5", "o6", "o7", "o8"]
    );
    assert_eq!(found("items any (sub any (x = 1))"), ["o8"]);
    assert_eq!(found(r#"items any (not sku = "a")"#), ["o1", "o8"]);
    assert_eq!(
        run(&db, r#"count where items any (qty >= 1)"#),
        "2 matching documents"
    );

    let e = error(&db, r#"select where items any sku = "a""#);
    assert!(e.contains("expected '('"), "{e}");
    let e = error(&db, r#"select where items any (sku = "a""#);
    assert!(e.contains("never closed"), "{e}");
    let e = error(&db, "select where items any ()");
    assert!(e.contains("Invalid condition"), "{e}");
}

/// `==`, `<>` and `=>` are read by their first character, which left the rest
/// to be reported as a value that is not JSON.
#[test]
fn an_operator_of_another_language_is_named_as_the_unknown_one() {
    let (db, _dir) = people();
    for operator in ["==", "<>", "=<", "=>", "=~", "!=="] {
        for line in [
            format!("count where age {operator} 30"),
            format!("count where age{operator}30"),
        ] {
            let message = error(&db, &line);
            assert!(
                message.contains(&format!("unknown operator '{operator}'")),
                "{line}: {message}"
            );
        }
    }
}
