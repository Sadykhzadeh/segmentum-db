//! A date after the year 9999 is shown as the instant it is, not as the last
//! one an RFC 3339 string can name.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

const LAST_PLAIN: i64 = 253_402_300_799_999;

fn put_date(db: &Database, id: &str, millis: i64) {
    execute_command(
        db,
        &format!(r#"put {{"_id": "{id}", "when": {{"$date": {{"$numberLong": "{millis}"}}}}, "list": [{{"$date": {{"$numberLong": "{millis}"}}}}]}}"#),
    )
    .unwrap();
}

#[test]
fn select_by_id_keeps_a_date_past_9999_in_canonical_form() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("far.sdb")).unwrap();
    put_date(&db, "last", LAST_PLAIN);
    put_date(&db, "far", LAST_PLAIN + 1);
    put_date(&db, "max", i64::MAX);

    let last = execute_command(&db, "select last").unwrap();
    assert!(
        last.contains(r#""when":{"$date":"9999-12-31T23:59:59.999Z"}"#),
        "{last}"
    );
    for (id, millis) in [("far", LAST_PLAIN + 1), ("max", i64::MAX)] {
        let out = execute_command(&db, &format!("select {id}")).unwrap();
        let canonical = format!(r#"{{"$date":{{"$numberLong":"{millis}"}}}}"#);
        assert!(out.contains(&format!(r#""when":{canonical}"#)), "{out}");
        assert!(out.contains(&format!(r#""list":[{canonical}]"#)), "{out}");
        // What select prints, put takes back as the same document.
        let line = format!("put {out}");
        execute_command(&db, &line).unwrap();
        assert_eq!(execute_command(&db, &format!("select {id}")).unwrap(), out);
    }
}

#[test]
fn the_table_does_not_clamp_a_date_past_9999() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("far.sdb")).unwrap();
    put_date(&db, "far", LAST_PLAIN + 1);
    let out = execute_command(&db, "select").unwrap();
    assert!(
        out.contains(&format!("when: DateTime({})", LAST_PLAIN + 1)),
        "{out}"
    );
    assert!(!out.contains("9999-12-31T23:59:59.999999999Z"), "{out}");
}
