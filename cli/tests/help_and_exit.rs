//! What the prompt says to a line that asks for help or tries to leave.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

fn open() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("h.sdb")).unwrap();
    (db, dir)
}

fn error(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_err().to_string()
}

#[test]
fn a_word_that_means_exit_is_answered_with_exit() {
    let (db, _dir) = open();
    for typed in ["quit", "QUIT", "q", ":q", "exti", "exit;"] {
        let e = error(&db, typed);
        assert!(e.contains("did you mean 'exit'?"), "{typed}: {e}");
    }
    assert_eq!(error(&db, "exit now"), "Usage: exit");
}
