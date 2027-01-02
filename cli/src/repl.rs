use segmentum::Database;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;

use crate::commands::{CommandError, execute_command, one_line};
use crate::text::decode;

/// Reads a script file, or standard input for the path `-`, as text. It is
/// read before the database is opened, so that a script that is not there,
/// or not text, leaves no new database and does not touch an existing one.
pub fn read_script(path: &PathBuf) -> Result<String, Box<dyn Error>> {
    // UTF-8 with or without a byte order mark, or UTF-16 as Windows
    // PowerShell 5.1 writes it; see `text::decode`.
    if path.as_os_str() == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .and_then(|_| decode(bytes))
            .map_err(|e| format!("standard input: {e}").into())
    } else {
        fs::read(path)
            .and_then(decode)
            .map_err(|e| format!("{}: {e}", path.display()).into())
    }
}

/// Runs the lines of a script that has been read.
pub fn run_text(db: &Database, script_content: &str) -> Result<(), Box<dyn Error>> {
    run(db, script_content, true)
}

/// Runs the lines of `--command` values: as a script, but only the answers are
/// printed, so that the output can be piped or kept in a file.
pub fn run_commands(db: &Database, commands: &str) -> Result<(), Box<dyn Error>> {
    run(db, commands, false)
}

fn run(db: &Database, script_content: &str, script: bool) -> Result<(), Box<dyn Error>> {
    // Written with `writeln!`, not `println!`, which panics when the reader
    // of a pipe has gone (`segmentum -s dump.sdbl | head`): the script then
    // stops with an error like any other.
    let mut out = std::io::stdout().lock();
    for (number, line) in script_content.lines().enumerate() {
        let trimmed = line.trim();
        // Skip empty lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // As at the prompt: the rest of the script is not run.
        if trimmed.eq_ignore_ascii_case("exit") {
            break;
        }

        let stopped = |e: &dyn std::fmt::Display| match script {
            true => format!("{e}\nScript execution stopped at line {}", number + 1),
            false => e.to_string(),
        };
        // Which stream failed, and whether the line was carried out before it
        // did: a bare "No space left on device" read as if the database had
        // run out of room, and as if the line could be run again.
        let unwritten = |error: std::io::Error, ran: bool| {
            let what = if ran {
                "; the command was carried out and its answer could not be written"
            } else {
                "; the command was not run"
            };
            format!("{}{what}", stopped(&output(error)))
        };
        if script {
            writeln!(out, "> {}", one_line(trimmed)).map_err(|e| unwritten(e, false))?;
        }
        let response = execute_command(db, trimmed).map_err(|e| stopped(&e))?;
        writeln!(out, "{response}").map_err(|e| unwritten(e, true))?;
    }
    out.flush().map_err(output)?;
    Ok(())
}

/// A failure of standard output, which names it as the file it is.
fn output(error: std::io::Error) -> CommandError {
    CommandError::File {
        path: "standard output".to_string(),
        error,
    }
}

/// Runs the interactive REPL mode. Ctrl-C drops the line being typed and
/// Ctrl-D (or `exit`) leaves.
pub fn run_repl(db: &Database) -> Result<(), Box<dyn Error>> {
    let mut rl = rustyline::DefaultEditor::new()?;
    // Not `println!`, which panics when the reader of a pipe has gone; the
    // first response then ends the session, as `run_lines` does.
    let _ = writeln!(
        std::io::stdout(),
        "Segmentum DB REPL. Type 'exit' or press Ctrl-D to quit."
    );

    loop {
        match rl.readline(">> ") {
            Ok(line) => {
                let _ = rl.add_history_entry(line.as_str());
                if run_lines(db, &line)? == Flow::Exit {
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
///
/// A response that cannot be written because its reader has gone
/// (`segmentum -f shop.sdb < commands | head -1`) ends the session as the end
/// of input does. Any other failure of standard output, a full disk above all,
/// is returned: the lines after it never run, and a session that dropped them
/// quietly and exited 0 looked like one that had carried them all out.
pub fn run_lines(db: &Database, input: &str) -> Result<Flow, CommandError> {
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("exit") {
            return Ok(Flow::Exit);
        }
        match execute_command(db, trimmed) {
            Ok(response) => {
                if let Err(error) = writeln!(std::io::stdout(), "{response}") {
                    return match error.kind() {
                        std::io::ErrorKind::BrokenPipe => Ok(Flow::Exit),
                        _ => Err(output(error)),
                    };
                }
            }
            // The command's own error is a line of the log, and a session
            // whose log cannot be written still does its work.
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Error: {e}");
            }
        }
    }
    Ok(Flow::Continue)
}
