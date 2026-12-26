//! The file an export names is a whole export or is not there.

use bson::doc;
use segmentum::{Database, WriteBatch};
use segmentum_cli::commands::{CommandError, execute_command};
use std::path::Path;
use tempfile::tempdir;

/// `count` documents of about a kilobyte.
fn fill(path: &Path, count: usize) {
    let db = Database::open(path).unwrap();
    let ids: Vec<usize> = (0..count).collect();
    for chunk in ids.chunks(1000) {
        let mut batch = WriteBatch::new();
        for i in chunk {
            let doc = doc! { "_id": format!("doc/{i:06}"), "text": "x".repeat(1000) };
            batch.insert(doc).unwrap();
        }
        db.commit(batch).unwrap();
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Every line of a part of an export is a whole document, so it would import
/// without a word about the ones that are missing.
#[test]
fn a_killed_export_leaves_nothing_under_the_name() {
    const COUNT: usize = 20_000;
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sdb");
    fill(&db, COUNT);
    let script = dir.path().join("export.sdbl");
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let file = out.join("dump.jsonl");
    std::fs::write(&script, format!("export \"{}\"\n", file.display())).unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_segmentum"))
        .arg("--file")
        .arg(&db)
        .arg("--script")
        .arg(&script)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Killed as soon as it has written something, whatever the name.
    let started = std::time::Instant::now();
    while !std::fs::read_dir(&out)
        .unwrap()
        .any(|entry| entry.unwrap().metadata().is_ok_and(|m| m.len() > 0))
    {
        assert!(started.elapsed().as_secs() < 120, "nothing was exported");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    if let Ok(text) = std::fs::read_to_string(&file) {
        // The export was faster than the kill.
        assert_eq!(text.lines().count(), COUNT);
        return;
    }

    // What it left does not stand in the way of the next one.
    let db = Database::open(&db).unwrap();
    execute_command(&db, &format!("export \"{}\"", file.display())).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), COUNT);
}

#[test]
fn an_export_that_fails_leaves_no_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fill(&path, 200);
    let db = Database::open(&path).unwrap();
    // Damage in a document in the middle, after open has read the file.
    let mut bytes = std::fs::read(&path).unwrap();
    let id = b"doc/000100";
    let at = bytes.windows(id.len()).rposition(|w| w == id).unwrap();
    bytes[at + 200] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let file = out.join("dump.jsonl");
    let e = execute_command(&db, &format!("export \"{}\"", file.display())).unwrap_err();
    assert!(matches!(e, CommandError::Db(_)), "{e}");
    assert_eq!(names(&out), Vec::<String>::new());
}

#[test]
fn an_export_leaves_only_its_file_and_keeps_partial_files_it_did_not_write() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fill(&path, 3);
    let db = Database::open(&path).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let export = |name: &str| {
        let file = out.join(name);
        execute_command(&db, &format!("export \"{}\"", file.display())).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap().lines().count(), 3);
    };
    export("a.jsonl");
    assert_eq!(names(&out), ["a.jsonl"]);
    std::fs::write(out.join("b.jsonl.partial"), "mine").unwrap();
    export("b.jsonl");
    assert_eq!(names(&out), ["a.jsonl", "b.jsonl", "b.jsonl.partial"]);
    assert_eq!(
        std::fs::read_to_string(out.join("b.jsonl.partial")).unwrap(),
        "mine"
    );
}

/// The longest name a file can have leaves no room for the ending of the file
/// that is written first.
#[test]
fn an_export_to_the_longest_name_succeeds() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fill(&path, 3);
    let db = Database::open(&path).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let name = format!("{}.jsonl", "n".repeat(249));
    let file = out.join(&name);
    // A directory this deep and a system with short paths would not take it.
    if std::fs::write(&file, "").is_err() {
        return;
    }
    std::fs::remove_file(&file).unwrap();
    execute_command(&db, &format!("export \"{}\"", file.display())).unwrap();
    assert_eq!(names(&out), [name]);
}

/// A directory that may be written and not read cannot be synced, and an
/// export into it is still an export.
#[cfg(unix)]
#[test]
fn an_export_into_a_directory_that_cannot_be_read_succeeds() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    fill(&path, 3);
    let db = Database::open(&path).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mode = |mode| std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode));
    mode(0o300).unwrap();
    let file = out.join("dump.jsonl");
    let done = execute_command(&db, &format!("export \"{}\"", file.display()));
    mode(0o700).unwrap();
    done.unwrap();
    assert_eq!(names(&out), ["dump.jsonl"]);
}
