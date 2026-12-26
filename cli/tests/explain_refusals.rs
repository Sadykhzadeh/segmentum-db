//! `explain` refuses what the command it explains refuses, with the same message.

use bson::doc;
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn explain_gives_the_error_of_the_command_when_there_is_one() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("e.sdb")).unwrap();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..10 {
        db.insert(doc! { "_id": format!("d{n}"), "n": n }).unwrap();
    }
    for line in [
        "scan where n = 1",
        "scan limit 3",
        "select d1 where n = 1",
        "select d1 order by n",
        "count order by n",
        "count d where n = 1 fields n",
        "count \"unclosed where n = 1",
        "select * where n =",
        "select \"unclosed",
        "csv",
        "csv info",
        "csv select d1 where n = 1",
        "csv scan where n = 1",
        "csv group n",
        "group n",
        "group by n order by n",
        "distinct by",
        "delete where n = 1 fields n",
        "delete limit 3",
        "delete where n =",
        "update merge {} where n = 1",
        "update merge {\"_id\": 1} where n = 1",
        "update merge {\"a\": 1} where n = 1 order by n",
    ] {
        let real = execute_command(&db, line);
        let explained = execute_command(&db, &format!("explain {line}"));
        assert!(real.is_err(), "{line} should fail: {real:?}");
        assert_eq!(
            explained.map_err(|e| e.to_string()),
            real.map_err(|e| e.to_string()),
            "{line}"
        );
    }
    // What the command accepts, explain describes.
    for line in [
        "scan d where n = 1",
        "count where n = 1",
        "select * where n = 1",
    ] {
        assert!(execute_command(&db, line).is_ok());
        assert!(
            execute_command(&db, &format!("explain {line}")).is_ok(),
            "{line}"
        );
    }
}

#[test]
fn explain_takes_every_line_that_looks_for_documents() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("l.sdb")).unwrap();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..20 {
        db.insert(doc! { "_id": format!("d{n:02}"), "n": n })
            .unwrap();
    }
    let explain = |line: &str| execute_command(&db, &format!("explain {line}")).unwrap();
    for command in [
        "select",
        "scan d",
        "count",
        "group by m",
        "distinct by m",
        "csv select",
        "csv scan d *",
        "csv group by m",
        "CSV Distinct by m",
        "delete",
        "update merge {\"m\": 1}",
    ] {
        assert!(
            explain(&format!("{command} where n = 3"))
                .starts_with("index by_n, = 3 (on n): 1 of 20"),
            "{command}"
        );
        assert_eq!(explain(&format!("{command} where m = 3")), "full scan");
        // A prefix that every id has leaves nothing out, so it is not named;
        // together with the condition on `_id` it is the range that is read.
        let range = if command.contains("scan d") {
            "primary index, the ids that start with 'd' and < \"d05\" (on _id): 5 of 20"
        } else {
            "primary index, < \"d05\" (on _id): 5 of 20"
        };
        assert!(
            explain(&format!("{command} where _id < \"d05\"")).starts_with(range),
            "{command}"
        );
    }
    assert_eq!(explain("select d01"), "one document, by its id");
    assert_eq!(explain("select d01 fields n"), "one document, by its id");
    let ordered = "index by_n, order by n (on n): ";
    assert!(explain("csv select order by n limit 3").starts_with(ordered));
    // Without a limit csv lists every row, and there is nothing to cut.
    assert_eq!(explain("csv select order by n"), "full scan");
    // Nothing was deleted or changed.
    assert_eq!(db.count(), 20);
    assert!(db.find("d03").unwrap().unwrap().get("m").is_none());
    for line in ["insert {}", "delete d01", "update d01 {}", "compact", ""] {
        assert!(execute_command(&db, &format!("explain {line}")).is_err());
    }
}
