//! `csv select|scan|group|distinct ...`.

use bson::doc;
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

fn open() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("c.sdb")).unwrap();
    db.put(doc! { "_id": "a/1", "name": "Alice", "age": 30, "ok": true })
        .unwrap();
    db.put(doc! { "_id": "a/2", "name": "Bob, Jr.", "note": "say \"hi\"\nthere", "age": 25 })
        .unwrap();
    db.put(doc! { "_id": "b/1", "name": "Cy", "tags": ["x", "y"], "nothing": bson::Bson::Null, "age": 25 }).unwrap();
    (db, dir)
}

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

#[test]
fn select_gives_a_header_and_every_document() {
    let (db, _dir) = open();
    let out = run(&db, "csv select");
    assert_eq!(
        out,
        "_id,name,age,ok,note,tags,nothing\n\
         a/1,Alice,30,true,,,\n\
         a/2,\"Bob, Jr.\",25,,\"say \"\"hi\"\"\nthere\",,\n\
         b/1,Cy,25,,,\"[\"\"x\"\",\"\"y\"\"]\",\n"
            .trim_end()
    );
}

#[test]
fn clauses_and_scan_work_as_in_the_table_commands() {
    let (db, _dir) = open();
    assert_eq!(
        run(
            &db,
            "csv select where age = 25 order by name desc fields name, age limit 5"
        ),
        "_id,name,age\nb/1,Cy,25\na/2,\"Bob, Jr.\",25"
    );
    assert_eq!(
        run(&db, "csv scan a/ * fields age"),
        "_id,age\na/1,30\na/2,25"
    );
    assert_eq!(run(&db, "csv select where age = 99"), "_id");
    assert_eq!(
        run(&db, "csv scan b/ fields name limit 1"),
        "_id,name\nb/1,Cy"
    );
}

#[test]
fn group_and_distinct_give_the_values() {
    let (db, _dir) = open();
    assert_eq!(run(&db, "csv group by age"), "value,documents\n25,2\n30,1");
    assert_eq!(
        run(&db, "csv group by note"),
        "value,documents\n\"say \"\"hi\"\"\nthere\",1\n,2"
    );
    assert_eq!(run(&db, "csv distinct by age limit 1"), "value\n25");
}

#[test]
fn it_refuses_what_it_cannot_list() {
    let (db, _dir) = open();
    for line in ["csv", "csv info", "csv select a/1", "csv group age"] {
        assert!(execute_command(&db, line).is_err(), "{line}");
    }
}

#[test]
fn an_empty_distinct_value_is_not_a_blank_line() {
    let (db, _dir) = open();
    db.put(doc! { "_id": "c/1", "nothing": "" }).unwrap();
    assert_eq!(
        run(&db, "csv distinct by nothing"),
        "value\n\"\"\n\"\"\n\"\""
    );
    // Beside a count the empty cell is not alone on its line.
    assert_eq!(
        run(&db, "csv group by nothing"),
        "value,documents\n,1\n,1\n,2"
    );
}

#[test]
fn doubles_are_written_as_in_json() {
    let (db, _dir) = open();
    for (i, n) in [
        1e300,
        30.0,
        -0.5,
        1e-7,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ]
    .into_iter()
    .enumerate()
    {
        db.put(doc! { "_id": format!("n/{i}"), "n": n }).unwrap();
    }
    assert_eq!(
        run(&db, "csv scan n/ fields n"),
        "_id,n\nn/0,1e300\nn/1,30.0\nn/2,-0.5\nn/3,1e-7\n\
         n/4,Infinity\nn/5,-Infinity\nn/6,NaN"
    );
}

#[test]
fn an_ordered_listing_has_its_columns_in_the_order_of_its_rows() {
    let (db, _dir) = open();
    db.put(doc! { "_id": "c/1", "in": { "x": 1 }, "age": 99 })
        .unwrap();
    let all = "_id,in,age,name,ok,note,tags,nothing\n\
         c/1,\"{\"\"x\"\":1}\",99,,,,,\n\
         a/1,,30,Alice,true,,,\n\
         a/2,,25,\"Bob, Jr.\",,\"say \"\"hi\"\"\nthere\",,\n\
         b/1,,25,Cy,,,\"[\"\"x\"\",\"\"y\"\"]\",";
    let two = "_id,in.x,name\nc/1,1,\na/1,,Alice";
    for indexed in [false, true] {
        if indexed {
            db.create_index("by_age", IndexSpec::field("age")).unwrap();
        }
        assert_eq!(run(&db, "csv select order by age desc"), all);
        assert_eq!(run(&db, "csv select order by age desc limit 4"), all);
        // A dotted field is shown under the name it was written with.
        assert_eq!(
            run(
                &db,
                "csv select where age > 25 order by age desc fields in.x, name"
            ),
            two
        );
        assert_eq!(
            run(
                &db,
                "csv select order by age desc fields in.x, name limit 2"
            ),
            two
        );
    }
}

#[test]
fn the_fields_clause_gives_the_columns() {
    let (db, _dir) = open();
    // The first row has no `note`, and no document has `gone`.
    let out = "_id,note,age,gone\n\
         a/1,,30,\n\
         a/2,\"say \"\"hi\"\"\nthere\",25,";
    for (order, limit) in [
        ("", ""),
        (" order by _id", ""),
        (" order by _id", " limit 2"),
    ] {
        let line = format!("csv scan a/{order} fields note, age, gone{limit}");
        assert_eq!(run(&db, &line), out, "{line}");
    }
    // The header does not depend on what matched.
    assert_eq!(
        run(&db, "csv select where age = 99 fields name, age"),
        "_id,name,age"
    );
    assert_eq!(
        run(&db, "csv select where name = \"Cy\" fields _id, age, age"),
        "_id,age\nb/1,25"
    );
}
