//! A process that writes is killed at random moments, with no chance to clean
//! up. What it had said was committed is there when the database is opened
//! again, in this process and then by the next writer to be killed.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use bson::{Bson, doc};
use segmentum::{CompactionPolicy, Database, IndexSpec, Options, WriteBatch};
use tempfile::tempdir;

const PATH: &str = "SEGMENTUM_KILL_PATH";
const FROM: &str = "SEGMENTUM_KILL_FROM";

/// Documents that every commit writes, all with its number.
const DOCS: i64 = 4;

fn options() -> Options {
    // Small enough that snapshots and compactions are among what is killed.
    Options::new()
        .checkpoint_every_bytes(Some(10_000))
        .auto_compaction(Some(CompactionPolicy::new(0.5, 20_000)))
}

/// The writer: commits batches numbered from `FROM` until it is killed, and
/// says each number once the commit has returned.
#[test]
fn child_writes_until_it_is_killed() {
    let Some(path) = std::env::var_os(PATH) else {
        return;
    };
    let from: i64 = std::env::var(FROM).unwrap().parse().unwrap();
    let db = Database::open_with(&path, options()).unwrap();
    if from == 1 {
        db.create_index("by_seq", IndexSpec::field("seq")).unwrap();
    }
    let mut out = std::io::stdout();
    let mut seq = from;
    loop {
        let mut batch = WriteBatch::new();
        for k in 0..DOCS {
            let pad = "x".repeat((seq as usize % 7) * 200);
            batch
                .put(doc! { "_id": format!("doc/{k}"), "seq": seq, "pad": pad })
                .unwrap();
        }
        db.commit(batch).unwrap();
        writeln!(out, "\ncommitted {seq}").unwrap();
        out.flush().unwrap();
        seq += 1;
    }
}

/// Lets a writer that starts at number `from` run for about `time` after its
/// first commit, kills it, and returns the last number it said was committed.
fn run_and_kill(path: &Path, from: i64, time: Duration) -> i64 {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_writes_until_it_is_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PATH, path)
        .env(FROM, from.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let number = |line: String| line.strip_prefix("committed ")?.parse::<i64>().ok();
    let first = lines
        .by_ref()
        .map(|line| line.unwrap())
        .find_map(number)
        .expect("the writer ended before its first commit");
    assert_eq!(first, from);
    std::thread::sleep(time);
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    // What it had written to the pipe is still in it. A last line may be cut
    // short, and is of no use then.
    let rest: Vec<String> = lines.map_while(|line| line.ok()).collect();
    let whole = rest.iter().rposition(|line| line.is_empty()).unwrap_or(0);
    rest.into_iter()
        .take(whole)
        .rev()
        .find_map(number)
        .unwrap_or(first)
}

#[test]
fn a_writer_that_is_killed_loses_no_commit_that_returned() {
    if std::env::var_os(PATH).is_some() {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("killed.sdb");
    let mut from = 1;
    for round in 0..12u64 {
        let said = run_and_kill(&path, from, Duration::from_millis(round * 37 % 100));
        let what = format!("round {round}, {said} committed");

        let db = Database::open_with(&path, options())
            .unwrap_or_else(|e| panic!("{what}: the database does not open: {e}"));
        let seqs: Vec<i64> = (0..DOCS)
            .map(|k| db.find(&format!("doc/{k}")).unwrap().unwrap())
            .map(|doc| doc.get_i64("seq").unwrap())
            .collect();
        // The commit after the last one that was said may have been done too.
        assert!(
            seqs.iter().all(|seq| *seq == seqs[0]) && (said..=said + 2).contains(&seqs[0]),
            "{what}: found {seqs:?}"
        );
        assert_eq!(db.count() as i64, DOCS, "{what}");
        let ids = db.ids_by("by_seq", &Bson::Int64(seqs[0])).unwrap();
        assert_eq!(ids.len() as i64, DOCS, "{what}");
        let report = db.verify().unwrap();
        assert!(report.is_clean(), "{what}: {report:?}");
        drop(db);
        from = seqs[0] + 1;
    }
}
