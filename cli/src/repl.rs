use segmentum::Database;
use std::error::Error;
use std::fs;
use std::io::Read;
use std::path::PathBuf;

use crate::commands::execute_command;
use crate::text::decode;

/// Runs commands from a script file, or from standard input if the path is
/// `-`. Stops execution on the first error, or without one at `exit`.
pub fn run_script(db: &Database, path: &PathBuf) -> Result<(), Box<dyn Error>> {
    // UTF-8 with or without a byte order mark, or UTF-16 as Windows
    // PowerShell 5.1 writes it; see `text::decode`.
    let script_content = if path.as_os_str() == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .and_then(|_| decode(bytes))
            .map_err(|e| format!("standard input: {e}"))?
    } else {
        fs::read(path)
            .and_then(decode)
            .map_err(|e| format!("{}: {e}", path.display()))?
    };
    for line in script_content.lines() {
        let trimmed = line.trim();
        // Skip empty lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // As at the prompt: the rest of the script is not run.
        if trimmed.eq_ignore_ascii_case("exit") {
            break;
        }

        println!("> {}", trimmed);
        match execute_command(db, trimmed) {
            Ok(response) => println!("{}", response),
            Err(e) => {
                eprintln!("Error: {}", e);
                return Err(format!("Script execution stopped due to error: {e}").into());
            }
        }
    }
    Ok(())
}

/// Runs the interactive REPL mode. Ctrl-C drops the line being typed and
/// Ctrl-D (or `exit`) leaves.
pub fn run_repl(db: &Database) -> Result<(), Box<dyn Error>> {
    let mut rl = rustyline::DefaultEditor::new()?;
    println!("Segmentum DB REPL. Type 'exit' or press Ctrl-D to quit.");

    loop {
        match rl.readline(">> ") {
            Ok(line) => {
                let _ = rl.add_history_entry(line.as_str());
                if run_lines(db, &line) == Flow::Exit {
                    return Ok(());
                }
            }
            Err(rustyline::error::ReadlineError::Interrupted) => continue,
            Err(rustyline::error::ReadlineError::Eof) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// Whether the REPL goes on after a line.
#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Exit,
}

/// Runs what was typed or pasted at the prompt: each line a command, as in a
/// script, with empty lines and `#` comments skipped. `exit` stops at once.
pub fn run_lines(db: &Database, input: &str) -> Flow {
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("exit") {
            return Flow::Exit;
        }
        match execute_command(db, trimmed) {
            Ok(response) => println!("{}", response),
            Err(e) => eprintln!("Error: {}", e),
        }
    }
    Flow::Continue
}
