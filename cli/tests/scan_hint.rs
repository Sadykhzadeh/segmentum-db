//! The hint that ends a cut-off `scan` can be typed back as it is printed.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn the_hint_quotes_a_prefix_that_needs_it() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    for i in 0..55 {
        execute_command(&db, &format!(r#"put {{"_id": "u {i:02}"}}"#)).unwrap();
        execute_command(&db, &format!(r#"put {{"_id": "\"q {i:02}"}}"#)).unwrap();
    }
    execute_command(&db, r#"put {"_id": "u"}"#).unwrap();

    for (prefix, total) in [("u ", 55), ("\"q ", 55), ("u", 56)] {
        let shown = if prefix == "u" {
            prefix.to_string()
        } else {
            serde_json::to_string(prefix).unwrap()
        };
        let out = execute_command(&db, &format!("scan {shown}")).unwrap();
        assert!(
            out.contains(&format!("Showing 50 of {total} documents")),
            "{out}"
        );
        let hint = out
            .split("Use '")
            .nth(1)
            .and_then(|rest| rest.split("' to show all").next())
            .unwrap_or_else(|| panic!("no hint in {out}"));
        assert!(hint.starts_with("scan "), "{hint}");
        let all = execute_command(&db, hint).unwrap();
        assert!(
            all.ends_with(&format!("Documents: {total}")),
            "{hint}: {all}"
        );
    }
}
