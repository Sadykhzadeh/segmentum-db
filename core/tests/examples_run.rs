//! The programs of `core/examples/` that the README and GUIDE.md show or name run to the end and
//! succeed, so that what they show works as well as compiles.

use std::path::PathBuf;
use std::process::Command;

use tempfile::tempdir;

#[test]
fn the_programs_the_documents_show_run_and_succeed() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    for name in [
        "first_steps",
        "quickstart",
        "batch_usage",
        "scan_usage",
        "feed_usage",
        "secondary_usage",
        "read_only_usage",
        "job_queue",
    ] {
        // The programs write their database in the working directory.
        let dir = tempdir().unwrap();
        let out = Command::new(&cargo)
            .args([
                "run",
                "--quiet",
                "--locked",
                "--example",
                name,
                "--manifest-path",
            ])
            .arg(&manifest)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
