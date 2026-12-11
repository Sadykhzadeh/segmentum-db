//! What `select` and `scan` print for documents whose field names sort in
//! unusual places.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn fields_whose_names_sort_before_the_id_are_shown() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("table.sdb")).unwrap();
    // Upper-case letters and digits sort before `_`, so a field list that
    // assumes `_id` comes first loses the first of these.
    execute_command(
        &db,
        r#"put {"_id": "a", "Name": "Alice", "1st": 1, "name": "al"}"#,
    )
    .unwrap();

    for command in ["select", "select *", "select a", "scan a", "scan a *"] {
        let out = execute_command(&db, command).unwrap();
        for shown in ["Name: \"Alice\"", "1st: 1", "name: \"al\""] {
            if command == "select a" {
                // The document itself, not a table.
                assert!(out.contains(shown.split(':').next().unwrap()), "{out}");
            } else {
                assert!(
                    out.contains(shown),
                    "{command}: {shown} missing from\n{out}"
                );
            }
        }
        if command != "select a" {
            assert!(
                !out.contains("_id: "),
                "{command}: the id is shown as a field\n{out}"
            );
        }
    }
}
