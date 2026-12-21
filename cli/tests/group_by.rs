//! `group by <field>` and `distinct by <field>`.

use bson::{Bson, doc};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

fn open() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("g.sdb")).unwrap();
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

/// The cells of the rows of a table, header left out.
fn rows(output: &str) -> Vec<Vec<String>> {
    output
        .lines()
        .filter(|l| l.starts_with('│'))
        .skip(1)
        .map(|l| {
            let cells: Vec<&str> = l.split('│').collect();
            cells[1..cells.len() - 1]
                .iter()
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect()
}

fn cities(db: &Database) {
    for (n, city) in ["Baku", "Ganja", "Baku", "Sumqayit", "Baku", "Ganja"]
        .iter()
        .enumerate()
    {
        db.put(doc! { "_id": format!("u{n}"), "address": { "city": *city }, "age": n as i32 * 10 })
            .unwrap();
    }
    db.put(doc! { "_id": "nocity", "age": 5 }).unwrap();
}

#[test]
fn group_by_counts_each_value_in_the_order_by_order() {
    let (db, _dir) = open();
    cities(&db);
    let out = run(&db, "group by address.city");
    assert_eq!(
        rows(&out),
        [
            ["\"Baku\"", "3"],
            ["\"Ganja\"", "2"],
            ["\"Sumqayit\"", "1"],
            ["(missing)", "1"]
        ]
    );
    assert!(out.ends_with("Groups: 4"), "{out}");
}

#[test]
fn group_by_takes_where_and_limit() {
    let (db, _dir) = open();
    cities(&db);
    let out = run(&db, "group by address.city where age >= 20");
    assert_eq!(
        rows(&out),
        [["\"Baku\"", "2"], ["\"Ganja\"", "1"], ["\"Sumqayit\"", "1"]]
    );
    let out = run(&db, "group by address.city limit 2");
    assert_eq!(rows(&out), [["\"Baku\"", "3"], ["\"Ganja\"", "2"]]);
    assert!(out.ends_with("Showing 2 of 4 groups."), "{out}");
    assert_eq!(
        run(&db, "group by age where age > 1000"),
        "No matching documents."
    );
}

#[test]
fn values_group_as_equal_does_and_sort_as_order_by_does() {
    let (db, _dir) = open();
    let values: Vec<Bson> = vec![
        Bson::Boolean(true),
        Bson::Int32(1),
        Bson::Double(1.0),
        Bson::Int64(1),
        Bson::String("a".into()),
        Bson::Null,
        Bson::Array(vec![Bson::Int32(1)]),
        Bson::Array(vec![Bson::Int32(2)]),
        Bson::Array(vec![Bson::Int32(1)]),
        Bson::Document(doc! { "x": 1 }),
    ];
    for (n, v) in values.into_iter().enumerate() {
        db.put(doc! { "_id": format!("d{n}"), "v": v }).unwrap();
    }
    db.put(doc! { "_id": "none" }).unwrap();
    let out = run(&db, "group by v");
    let shown: Vec<(String, String)> = rows(&out)
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
    let counts: Vec<&str> = shown.iter().map(|(_, n)| n.as_str()).collect();
    // null, the number 1 three ways, a string, a document, two arrays (one
    // twice), a boolean, then the document without the field.
    assert_eq!(counts, ["1", "3", "1", "1", "2", "1", "1", "1"]);
    assert_eq!(shown[0].0, "null");
    assert_eq!(shown[7].0, "(missing)");
}

#[test]
fn distinct_lists_the_values_alone() {
    let (db, _dir) = open();
    cities(&db);
    let out = run(&db, "distinct by address.city where age < 40");
    assert_eq!(
        rows(&out),
        [["\"Baku\""], ["\"Ganja\""], ["\"Sumqayit\""], ["(missing)"]]
    );
    assert!(out.ends_with("Distinct values: 4"), "{out}");
    let out = run(&db, "distinct by address.city limit 1");
    assert_eq!(rows(&out), [["\"Baku\""]]);
    assert!(out.ends_with("Showing 1 of 4 distinct values."), "{out}");
}

#[test]
fn the_counts_add_up_to_what_count_says() {
    let (db, _dir) = open();
    cities(&db);
    let total: usize = rows(&run(&db, "group by age"))
        .iter()
        .map(|r| r[1].parse::<usize>().unwrap())
        .sum();
    assert_eq!(total, 7);
}

#[test]
fn group_and_distinct_refuse_what_they_do_not_take() {
    let (db, _dir) = open();
    cities(&db);
    for line in [
        "group",
        "group age",
        "group by age order by age",
        "group by age fields age",
        "distinct by age fields age",
        "distinct age",
    ] {
        assert!(error(&db, line).contains("by <field>"), "{line}");
    }
    assert!(error(&db, "group by age where").contains("Invalid condition"));
    assert!(error(&db, "group by").contains("expected a field name"));
}

#[test]
fn read_only_may_group() {
    let (db, dir) = open();
    cities(&db);
    drop(db);
    let db = Database::open_read_only(dir.path().join("g.sdb")).unwrap();
    assert_eq!(rows(&run(&db, "group by age limit 1")), [["0", "1"]]);
}
