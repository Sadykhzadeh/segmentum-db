use bson::{Bson, doc, oid::ObjectId};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

#[test]
fn a_merge_that_breaks_a_unique_index_changes_nothing() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("m.sdb")).unwrap();
    run(&db, "index create iu on u unique");
    db.insert(doc! { "_id": "a", "u": 1, "k": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "u": 2, "k": 1 }).unwrap();
    let e = execute_command(&db, r#"update merge {"u": 5} where k = 1"#)
        .unwrap_err()
        .to_string();
    assert!(e.contains("iu"), "{e}");
    assert_eq!(db.find("a").unwrap().unwrap().get_i32("u").unwrap(), 1);
    assert_eq!(db.find("b").unwrap().unwrap().get_i32("u").unwrap(), 2);
    assert_eq!(db.count_by("iu", &Bson::Int32(5)).unwrap(), 0);
    assert_eq!(db.count_by("iu", &Bson::Int32(1)).unwrap(), 1);
}

#[test]
fn a_merge_keeps_object_ids_and_takes_the_last_duplicate_key() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("m.sdb")).unwrap();
    let oid = ObjectId::new();
    db.insert(doc! { "_id": oid, "k": 1, "keep": "x" }).unwrap();
    run(&db, r#"update merge {"v": 1, "v": 2} where k = 1"#);
    let d = db.find(&oid.to_hex()).unwrap().unwrap();
    assert_eq!(d.get_object_id("_id").unwrap(), oid);
    assert_eq!(d.get_i32("v").unwrap(), 2);
    assert_eq!(d.get_str("keep").unwrap(), "x");
}

#[test]
fn a_limit_with_an_index_takes_the_first_ids_and_the_index_follows() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("m.sdb")).unwrap();
    run(&db, "index create ik on k");
    for n in 0..30 {
        db.insert(
            doc! { "_id": format!("d{n:02}"), "k": if n % 10 == 0 { 7 } else { n + 100 }, "v": 0 },
        )
        .unwrap();
    }
    let out = run(&db, r#"update merge {"v": 1, "k": 99} where k = 7 limit 2"#);
    assert_eq!(out, "Updated 2 documents");
    assert_eq!(db.ids_by("ik", &Bson::Int32(99)).unwrap(), ["d00", "d10"]);
    assert_eq!(db.ids_by("ik", &Bson::Int32(7)).unwrap(), ["d20"]);
    assert_eq!(db.find("d20").unwrap().unwrap().get_i32("v").unwrap(), 0);
}

#[test]
fn a_dotted_key_sets_a_field_with_that_name() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("m.sdb")).unwrap();
    db.insert(doc! { "_id": "a", "k": 1, "a": { "b": 0 } })
        .unwrap();
    run(&db, r#"update merge {"a.b": 1} where k = 1"#);
    let d = db.find("a").unwrap().unwrap();
    assert_eq!(d.get_i32("a.b").unwrap(), 1);
    assert_eq!(d.get_document("a").unwrap().get_i32("b").unwrap(), 0);
    assert_eq!(run(&db, r#"count where a.b = 1"#), "0 matching documents");
    assert_eq!(run(&db, r#"count where "a.b" = 1"#), "1 matching document");
}
