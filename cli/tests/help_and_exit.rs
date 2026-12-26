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

#[test]
fn help_with_a_command_prints_the_part_about_it() {
    let (db, _dir) = open();
    let help = |line: &str| execute_command(&db, line).unwrap();
    let all = help("help");
    assert!(
        all.starts_with("Available commands:\n  insert <JSON>"),
        "{all}"
    );
    for command in [
        "insert",
        "put",
        "update",
        "delete",
        "compact",
        "checkpoint",
        "backup",
        "export",
        "import",
        "index",
        "indexes",
        "explain",
        "select",
        "scan",
        "count",
        "group",
        "csv",
        "distinct",
        "info",
        "verify",
        "help",
        "exit",
    ] {
        let part = help(&format!("help {command}"));
        assert!(
            part.starts_with(&format!("  {command}")),
            "{command}: {part}"
        );
        let entry = part.split("\n\n").next().unwrap();
        assert!(all.contains(entry), "{command}: {part}");
        assert!(part.lines().count() < 30, "{command}: {part}");
    }
    assert!(!help("help index").contains("Show the indexes"));
    assert!(help("HELP Select").ends_with("Type 'help where' for the clauses."));
    assert!(!help("help info").contains("help where"));
    for word in ["where", "order by", "limit", "clauses"] {
        let part = help(&format!("help {word}"));
        assert!(part.starts_with("  Clauses of select"), "{part}");
    }
    assert_eq!(
        error(&db, "help selct"),
        "Unknown command 'selct'; did you mean 'select'? Type 'help' for the list"
    );
}
