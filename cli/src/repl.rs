use segmentum_core::Database;
use std::fs;
use std::path::PathBuf;

use crate::commands::execute_command;

/// Runs commands from a script file.
/// Stops execution on the first error.
pub fn run_script(db: &mut Database, path: &PathBuf) -> anyhow::Result<()> {
    let script_content = fs::read_to_string(path)?;
    for line in script_content.lines() {
        let trimmed = line.trim();
        // Skip empty lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        println!("> {}", trimmed);
        match execute_command(db, trimmed) {
            Ok(response) => println!("{}", response),
            Err(e) => {
                eprintln!("Error: {}", e);
                return Err(anyhow::anyhow!(
                    "Script execution stopped due to error: {}",
                    e
                ));
            }
        }
    }
    Ok(())
}

/// Runs the interactive REPL mode.
pub fn run_repl(db: &mut Database) -> anyhow::Result<()> {
    let mut rl = rustyline::DefaultEditor::new()?;
    println!("Segmentum DB REPL. Type 'exit' to quit.");

    loop {
        let readline = rl.readline(">> ");
        match readline {
            Ok(line) => {
                let _ = rl.add_history_entry(line.as_str());

                // Support multi-line paste by processing each line separately
                for cmd_line in line.lines() {
                    let trimmed = cmd_line.trim();

                    // Skip empty lines
                    if trimmed.is_empty() {
                        continue;
                    }

                    if trimmed.eq_ignore_ascii_case("exit") {
                        return Ok(());
                    }

                    match execute_command(db, trimmed) {
                        Ok(response) => println!("{}", response),
                        Err(e) => eprintln!("Error: {}", e),
                    }
                }
            }
            Err(_) => break, // Ctrl-D or other error
        }
    }
    Ok(())
}
