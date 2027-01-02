mod commands;
mod filter;
mod repl;
mod text;
mod transfer;

use commands::{CommandError, verify_path};
use segmentum::Database;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use repl::{read_script, run_commands, run_repl, run_text};

const USAGE: &str = "\
Command-line REPL and script runner for the Segmentum document database

Usage: segmentum [OPTIONS]

Options:
  -f, --file <FILE>      Path to the database file [default: default.sdb]
  -s, --script <SCRIPT>  Path to a script file to execute, or - to read it from standard input
  -c, --command <COMMAND>
                         Run a command, print its answer and exit; give it again to run
                         several in order, up to the first that fails
      --read-only        Open the database for reading only: nothing is written to it or beside it,
                         other read-only sessions can read it at the same time, and a command
                         that writes fails
      --verify           Check the file's header and every checksum and exit, without opening it
                         as a database (works on a file that cannot be opened; changes nothing)
  -h, --help             Print help
  -V, --version          Print version

Set SEGMENTUM_LOG to error, warn, info or debug to see the library's log on stderr (default: warn).";

struct Cli {
    file: PathBuf,
    script: Option<PathBuf>,
    commands: Vec<String>,
    verify: bool,
    read_only: bool,
}

enum Parsed {
    Run(Cli),
    Exit(String),
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Parsed, String> {
    let mut cli = Cli {
        file: PathBuf::from("default.sdb"),
        script: None,
        commands: Vec::new(),
        verify: false,
        read_only: false,
    };
    // A second `--file` would have replaced the first without a word, and a
    // script meant for one database would run on another.
    let mut file_given = false;
    let twice =
        |flag: &str| format!("the argument '{flag}' cannot be used more than once\n\n{USAGE}");
    while let Some(arg) = args.next() {
        // A value may be any OS string (a path need not be UTF-8); a flag, and
        // a value written into the same argument, have to be UTF-8.
        let Some(text) = arg.to_str() else {
            return Err(format!(
                "unexpected argument '{}'\n\n{USAGE}",
                arg.to_string_lossy()
            ));
        };
        let (name, inline) = if let Some((n, v)) = text.split_once('=')
            && n.starts_with("--")
        {
            (n, Some(v))
        } else if let Some(v) = ["-f", "-s", "-c"]
            .iter()
            .find_map(|f| text.strip_prefix(f).filter(|v| !v.is_empty()))
        {
            (&text[..2], Some(v.strip_prefix('=').unwrap_or(v)))
        } else {
            (text, None)
        };
        let mut value = |flag: &str| match inline {
            Some(v) => Ok(PathBuf::from(v)),
            None => args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("a value is required for '{flag}'\n\n{USAGE}")),
        };
        let switch = |flag: &str| match inline {
            Some(_) => Err(format!("'{flag}' takes no value\n\n{USAGE}")),
            None => Ok(()),
        };
        match name {
            "-f" | "--file" => {
                if std::mem::replace(&mut file_given, true) {
                    return Err(twice("--file <FILE>"));
                }
                cli.file = value("--file <FILE>")?;
            }
            "-s" | "--script" => {
                if cli.script.is_some() {
                    return Err(twice("--script <SCRIPT>"));
                }
                cli.script = Some(value("--script <SCRIPT>")?);
            }
            "-c" | "--command" => {
                let command = value("--command <COMMAND>")?.into_os_string();
                cli.commands.push(command.into_string().map_err(|_| {
                    format!("the value of '--command <COMMAND>' is not UTF-8\n\n{USAGE}")
                })?);
            }
            "--verify" => {
                switch("--verify")?;
                cli.verify = true;
            }
            "--read-only" => {
                switch("--read-only")?;
                cli.read_only = true;
            }
            "-h" | "--help" => {
                switch("--help")?;
                return Ok(Parsed::Exit(USAGE.to_string()));
            }
            "-V" | "--version" => {
                switch("--version")?;
                return Ok(Parsed::Exit(format!(
                    "segmentum {}",
                    env!("CARGO_PKG_VERSION")
                )));
            }
            other => return Err(format!("unexpected argument '{other}'\n\n{USAGE}")),
        }
    }
    if cli.verify && cli.script.is_some() {
        return Err(format!(
            "the argument '--verify' cannot be used with '--script <SCRIPT>'\n\n{USAGE}"
        ));
    }
    if !cli.commands.is_empty() && (cli.verify || cli.script.is_some()) {
        let other = if cli.verify {
            "--verify"
        } else {
            "--script <SCRIPT>"
        };
        return Err(format!(
            "the argument '--command <COMMAND>' cannot be used with '{other}'\n\n{USAGE}"
        ));
    }
    Ok(Parsed::Run(cli))
}

/// Prints Segmentum's log records at or above the level in `SEGMENTUM_LOG`.
struct StderrLog;

/// Writes a line to standard error, and does nothing if it cannot be written.
/// `eprintln!` panics then, which turned a warning into exit code 101 and
/// stopped the command whenever the log disk was full or its reader had gone.
macro_rules! to_stderr {
    ($($arg:tt)*) => {
        let _ = writeln!(std::io::stderr(), $($arg)*);
    };
}

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level() && metadata.target().starts_with("segmentum")
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            to_stderr!("[{}] {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

fn main() -> ExitCode {
    let level = std::env::var("SEGMENTUM_LOG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(log::LevelFilter::Warn);
    if log::set_logger(&StderrLog).is_ok() {
        log::set_max_level(level);
    }

    let cli = match parse(std::env::args_os().skip(1)) {
        Ok(Parsed::Run(cli)) => cli,
        Ok(Parsed::Exit(text)) => {
            // `segmentum --help | head -1` must not panic on the closed pipe.
            let _ = writeln!(std::io::stdout(), "{text}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            to_stderr!("error: {message}");
            return ExitCode::from(2);
        }
    };

    let result = if cli.verify {
        // An I/O error already names the file; damage is named here, so that
        // a check of several files says which one failed.
        verify_path(&cli.file)
            .and_then(|report| {
                writeln!(std::io::stdout(), "{report}").map_err(|error| CommandError::File {
                    path: "standard output".to_string(),
                    error,
                })
            })
            .map_err(|e| match e {
                CommandError::File { .. } => e.into(),
                e => format!("{}: {e}", cli.file.display()).into(),
            })
    } else {
        // The script is read first: a name that is not there, or a file that
        // is not text, left behind a new, empty database and its lock file,
        // and took the lock of an existing one and cut a torn tail off it,
        // for a run that did nothing.
        match cli.script.as_ref().map(read_script).transpose() {
            Err(e) => Err(e),
            Ok(script) => {
                let opened = if cli.read_only {
                    Database::open_read_only(&cli.file)
                } else {
                    Database::open(&cli.file)
                };
                match opened {
                    Ok(db) => match script {
                        Some(text) => run_text(&db, &text),
                        None if !cli.commands.is_empty() => {
                            run_commands(&db, &cli.commands.join("\n"))
                        }
                        None => run_repl(&db),
                    },
                    Err(e) => {
                        Err(format!("Failed to open database {}: {e}", cli.file.display()).into())
                    }
                }
            }
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            to_stderr!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Parsed, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn arguments() {
        let Ok(Parsed::Run(c)) = run(&[]) else {
            panic!()
        };
        assert_eq!(c.file, PathBuf::from("default.sdb"));
        let Ok(Parsed::Run(c)) = run(&["-f", "a.sdb", "--script=s.txt"]) else {
            panic!()
        };
        assert_eq!(c.file, PathBuf::from("a.sdb"));
        assert_eq!(c.script, Some(PathBuf::from("s.txt")));
        let Ok(Parsed::Run(c)) = run(&["--file", "b.sdb", "--verify"]) else {
            panic!()
        };
        assert!(c.verify);
        assert!(run(&["--verify", "-s", "x"]).is_err());
        let twice = |args: &[&str]| match run(args) {
            Err(e) => assert!(e.contains("more than once"), "{e}"),
            Ok(_) => panic!("{args:?} was accepted"),
        };
        twice(&["--file", "a.sdb", "-f", "b.sdb"]);
        twice(&["-s", "x", "--script=y"]);
        assert!(run(&["--file"]).is_err());
        assert!(run(&["--bogus"]).is_err());
        assert!(matches!(run(&["-h"]), Ok(Parsed::Exit(t)) if t.contains("Usage")));
        let Ok(Parsed::Run(c)) = run(&["-fx.sdb", "-s=y.txt"]) else {
            panic!()
        };
        assert_eq!(c.file, PathBuf::from("x.sdb"));
        assert_eq!(c.script, Some(PathBuf::from("y.txt")));
        let Ok(Parsed::Run(c)) = run(&["--read-only", "-f", "a.sdb"]) else {
            panic!()
        };
        assert!(c.read_only);
        assert!(run(&["--read-only=yes"]).is_err());
        assert!(run(&["--verify=no"]).is_err());
        assert!(run(&["--help=x"]).is_err());
        assert!(matches!(run(&["-V"]), Ok(Parsed::Exit(t)) if t.starts_with("segmentum 0.")));
    }
}
