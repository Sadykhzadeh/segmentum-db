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
