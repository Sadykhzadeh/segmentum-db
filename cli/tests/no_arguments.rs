//! `info`, `verify`, `compact` and `checkpoint` take no argument; one
//! that is given is an error, not ignored: `verify other.sdb` would otherwise
//! report on the open database as if it were the other file.

use segmentum::Database;
use segmentum_cli::commands::{CommandError, execute_command};
use tempfile::tempdir;

#[test]
fn a_command_without_arguments_refuses_one() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    for command in ["info", "verify", "compact", "checkpoint"] {
        assert!(execute_command(&db, command).is_ok());
        let err = execute_command(&db, &format!("{command} other.sdb")).unwrap_err();
        assert!(matches!(err, CommandError::Usage(_)), "{command}: {err}");
        assert_eq!(err.to_string(), format!("Usage: {command}"));
    }
}
