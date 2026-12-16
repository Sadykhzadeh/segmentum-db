//! A failing `backup` names the path, as `export` and `import` do.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn a_backup_that_cannot_be_written_names_its_destination() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("a.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "x"}"#).unwrap();

    let missing = dir.path().join("no-such-dir").join("copy.sdb");
    let missing = missing.to_str().unwrap();
    let error = execute_command(&db, &format!("backup {missing}")).unwrap_err();
    assert!(
        error.to_string().starts_with(&format!("{missing}: ")),
        "{error}"
    );

    let own = dir.path().join("a.sdb");
    let own = own.to_str().unwrap();
    let error = execute_command(&db, &format!("backup {own}")).unwrap_err();
    assert!(
        error.to_string().starts_with(&format!("{own}: ")),
        "{error}"
    );
}
