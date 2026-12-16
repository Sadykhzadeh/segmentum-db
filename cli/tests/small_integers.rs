//! A plain whole number that fits in 32 bits is an Int32 whichever command
//! reads it and whichever its sign; `$numberLong` stays an Int64.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn put_insert_update_and_import_agree_on_negative_integers() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"_id\": \"imported\", \"n\": -5, \"m\": [-2147483648]}\n",
    )
    .unwrap();
    execute_command(&db, &format!("import {}", file.display())).unwrap();
    execute_command(&db, r#"put {"_id": "put", "n": -5, "m": [-2147483648]}"#).unwrap();
    execute_command(
        &db,
        r#"insert {"_id": "insert", "n": -5, "m": [-2147483648]}"#,
    )
    .unwrap();
    execute_command(&db, r#"put {"_id": "update"}"#).unwrap();
    execute_command(&db, r#"update update {"n": -5, "m": [-2147483648]}"#).unwrap();

    let imported = db.find("imported").unwrap().unwrap();
    assert_eq!(imported.get_i32("n").unwrap(), -5);
    for id in ["put", "insert", "update"] {
        let mut doc = db.find(id).unwrap().unwrap();
        doc.insert("_id", "imported");
        assert_eq!(doc, imported, "{id}");
    }

    execute_command(&db, r#"put {"_id": "long", "n": {"$numberLong": "-5"}}"#).unwrap();
    assert_eq!(db.find("long").unwrap().unwrap().get_i64("n").unwrap(), -5);
}
