mod commands;
mod repl;

use clap::Parser;
use commands::verify_path;
use segmentum_core::Database;
use std::path::PathBuf;

use repl::{run_repl, run_script};

/// A simple log-structured document database CLI
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Path to the database file
    #[arg(short, long, default_value = "default.sdb")]
    file: PathBuf,

    /// Path to a script file to execute
    #[arg(short, long)]
    script: Option<PathBuf>,

    /// Check the file's header and every checksum and exit, without opening it
    /// as a database (works on a file that cannot be opened; changes nothing)
    #[arg(long, conflicts_with = "script")]
    verify: bool,
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let cli = Cli::parse();

    if cli.verify {
        println!("{}", verify_path(&cli.file)?);
        return Ok(());
    }

    let mut db =
        Database::open(&cli.file).map_err(|e| anyhow::anyhow!("Failed to open database: {}", e))?;

    if let Some(script_path) = cli.script {
        run_script(&mut db, &script_path)?;
    } else {
        run_repl(&mut db)?;
    }

    Ok(())
}
