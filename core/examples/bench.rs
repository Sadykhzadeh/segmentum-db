//! Plain `std::time` benchmark: insert / get / update / reopen / compact.
//!
//! Run with `cargo run --release -p segmentum-core --example bench -- [--sync] [doc counts]`.
//! Writes are not fsynced per operation unless `--sync` is given (use small counts then).

use std::time::Instant;

use bson::doc;
use segmentum_core::Database;

fn report(label: &str, n: usize, secs: f64) {
    println!(
        "  {label:<10} {:>9.1} ms  {:>10.0} ops/s  {:>8.2} us/op",
        secs * 1e3,
        n as f64 / secs,
        secs * 1e6 / n as f64
    );
}

fn run(n: usize, sync: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bench.sdb");
    println!("{n} documents, sync_on_write={sync}");

    let mut db = Database::open(&path).expect("open");
    db.set_sync_on_write(sync);
    let t = Instant::now();
    for i in 0..n {
        db.insert(doc! {
            "_id": format!("doc-{i}"),
            "name": format!("name {i}"),
            "n": i as i64,
            "payload": "x".repeat(64),
        })
        .expect("insert");
    }
    report("insert", n, t.elapsed().as_secs_f64());

    let t = Instant::now();
    for i in 0..n {
        let found = db.find(&format!("doc-{i}")).expect("find");
        assert!(found.is_some());
    }
    report("get", n, t.elapsed().as_secs_f64());

    let t = Instant::now();
    for i in 0..n / 2 {
        db.update(doc! { "_id": format!("doc-{i}"), "n": -(i as i64), "payload": "y".repeat(64) })
            .expect("update");
    }
    report("update", n / 2, t.elapsed().as_secs_f64());

    for i in 0..n / 4 {
        db.delete(&format!("doc-{i}")).expect("delete");
    }
    let before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let t = Instant::now();
    db.compact().expect("compact");
    let secs = t.elapsed().as_secs_f64();
    let after = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!(
        "  compact    {:>9.1} ms  ({} -> {} bytes)",
        secs * 1e3,
        before,
        after
    );

    let live = db.count();
    drop(db);
    let t = Instant::now();
    let db = Database::open(&path).expect("reopen");
    let secs = t.elapsed().as_secs_f64();
    assert_eq!(db.count(), live);
    println!("  reopen     {:>9.1} ms  ({live} live docs)", secs * 1e3);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sync = args.iter().any(|a| a == "--sync");
    let sizes: Vec<usize> = args.iter().filter_map(|a| a.parse().ok()).collect();
    let sizes = if sizes.is_empty() {
        vec![10_000, 100_000]
    } else {
        sizes
    };
    for n in sizes {
        run(n, sync);
    }
}
