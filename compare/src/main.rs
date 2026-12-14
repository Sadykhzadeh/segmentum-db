//! The same workloads on Segmentum and on SQLite, on the same disk.
//!
//! SQLite stores the same BSON bytes in `docs (id TEXT PRIMARY KEY, doc BLOB)
//! WITHOUT ROWID`, in WAL mode. Durable commits use `synchronous = FULL` (each
//! commit is on stable storage when it returns, as with Segmentum's default);
//! the rows marked "no fsync" use `synchronous = OFF` against Segmentum's
//! `set_sync_on_write(false)`. Both sides decode every document they read
//! into a `bson::Document`, so reads compare like with like.
//!
//! ```text
//! cargo run --release -- [--dir PATH] [--docs N] [--runs N]
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use bson::{Document, RawDocument, doc};
use rusqlite::{Connection, OptionalExtension, params};
use segmentum::{Database, WriteBatch};

struct Args {
    dir: Option<PathBuf>,
    docs: u64,
    runs: usize,
}

fn args() -> Args {
    let mut args = Args {
        dir: None,
        docs: 100_000,
        runs: 3,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let value = it.next().unwrap_or_else(|| panic!("{arg} needs a value"));
        match arg.as_str() {
            "--dir" => args.dir = Some(PathBuf::from(value)),
            "--docs" => args.docs = value.parse().expect("--docs N"),
            "--runs" => args.runs = value.parse().expect("--runs N"),
            other => panic!("unknown argument {other}"),
        }
    }
    args
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Ids in ten prefixes, `ws/<n>/<16 hex>`, in random order.
fn ids(n: u64) -> Vec<String> {
    let mut state = 7;
    (0..n)
        .map(|i| format!("ws/{}/{:016x}", i % 10, splitmix(&mut state)))
        .collect()
}

fn document(id: &str, i: u64) -> Document {
    doc! { "_id": id, "n": i as i64, "name": format!("item {i}"), "tags": ["a", "b"], "body": "x".repeat(80) }
}

fn median(runs: usize, mut f: impl FnMut() -> f64) -> f64 {
    let mut v: Vec<f64> = (0..runs).map(|_| f()).collect();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// A fresh directory on the disk under test.
fn scratch(dir: &Option<PathBuf>) -> tempfile::TempDir {
    match dir {
        Some(d) => tempfile::tempdir_in(d).unwrap(),
        None => tempfile::tempdir().unwrap(),
    }
}

fn sqlite(path: &Path, durable: bool) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "synchronous", if durable { "FULL" } else { "OFF" })
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS docs (id TEXT PRIMARY KEY, doc BLOB NOT NULL) WITHOUT ROWID",
    )
    .unwrap();
    conn
}

fn sqlite_insert_batch(conn: &mut Connection, ids: &[String], from: u64) {
    let tx = conn.transaction().unwrap();
    {
        let mut stmt = tx
            .prepare_cached("INSERT INTO docs (id, doc) VALUES (?1, ?2)")
            .unwrap();
        for (k, id) in ids.iter().enumerate() {
            let bytes = document(id, from + k as u64).to_vec().unwrap();
            stmt.execute(params![id, bytes]).unwrap();
        }
    }
    tx.commit().unwrap();
}

fn fill_segmentum(path: &Path, ids: &[String]) -> Database {
    let db = Database::open(path).unwrap();
    db.set_sync_on_write(false);
    for (c, chunk) in ids.chunks(1000).enumerate() {
        let mut batch = WriteBatch::new();
        for (k, id) in chunk.iter().enumerate() {
            batch.insert(document(id, (c * 1000 + k) as u64)).unwrap();
        }
        db.commit(batch).unwrap();
    }
    db.sync().unwrap();
    db
}

fn fill_sqlite(path: &Path, ids: &[String]) -> Connection {
    let mut conn = sqlite(path, false);
    for (c, chunk) in ids.chunks(1000).enumerate() {
        sqlite_insert_batch(&mut conn, chunk, (c * 1000) as u64);
    }
    conn
}

fn row(name: &str, seg: f64, sql: f64, unit: &str) {
    let ratio = if seg <= sql {
        format!("Segmentum {:.1}x faster", sql / seg)
    } else {
        format!("SQLite {:.1}x faster", seg / sql)
    };
    println!("| {name} | {seg:.3} {unit} | {sql:.3} {unit} | {ratio} |");
}

fn main() {
    let args = args();
    let n = args.docs;
    let all = ids(n);
    println!(
        "{n} documents of about 150 bytes, median of {} runs; SQLite {}\n",
        args.runs,
        rusqlite::version()
    );
    println!("| workload | Segmentum | SQLite (WAL) | |");
    println!("|---|---:|---:|---|");

    // Durable single-document commits.
    let singles = 1000.min(n as usize);
    let seg = median(args.runs, || {
        let dir = scratch(&args.dir);
        let db = Database::open(dir.path().join("s.sdb")).unwrap();
        let t = Instant::now();
        for (i, id) in all[..singles].iter().enumerate() {
            db.insert(document(id, i as u64)).unwrap();
        }
        t.elapsed().as_secs_f64() * 1e3 / singles as f64
    });
    let sql = median(args.runs, || {
        let dir = scratch(&args.dir);
        let mut conn = sqlite(&dir.path().join("s.db"), true);
        let t = Instant::now();
        for (i, id) in all[..singles].iter().enumerate() {
            sqlite_insert_batch(&mut conn, std::slice::from_ref(id), i as u64);
        }
        t.elapsed().as_secs_f64() * 1e3 / singles as f64
    });
    row("insert, one per durable commit", seg, sql, "ms");

    // Bulk load: 1,000 documents per durable commit.
    let seg = median(args.runs, || {
        let dir = scratch(&args.dir);
        let db = Database::open(dir.path().join("s.sdb")).unwrap();
        let t = Instant::now();
        for (c, chunk) in all.chunks(1000).enumerate() {
            let mut batch = WriteBatch::new();
            for (k, id) in chunk.iter().enumerate() {
                batch.insert(document(id, (c * 1000 + k) as u64)).unwrap();
            }
            db.commit(batch).unwrap();
        }
        t.elapsed().as_secs_f64() * 1e3
    });
    let sql = median(args.runs, || {
        let dir = scratch(&args.dir);
        let mut conn = sqlite(&dir.path().join("s.db"), true);
        let t = Instant::now();
        for (c, chunk) in all.chunks(1000).enumerate() {
            sqlite_insert_batch(&mut conn, chunk, (c * 1000) as u64);
        }
        t.elapsed().as_secs_f64() * 1e3
    });
    row(
        &format!("load {n}, 1,000 per durable commit"),
        seg,
        sql,
        "ms",
    );

    // Reads on filled databases.
    let dir = scratch(&args.dir);
    let seg_path = dir.path().join("r.sdb");
    let sql_path = dir.path().join("r.db");
    let db = fill_segmentum(&seg_path, &all);
    let conn = fill_sqlite(&sql_path, &all);
    let mut state = 99;
    let probes: Vec<&String> = (0..20_000)
        .map(|_| &all[(splitmix(&mut state) % n) as usize])
        .collect();

    let seg = median(args.runs, || {
        let t = Instant::now();
        for id in &probes {
            assert!(db.find(id).unwrap().is_some());
        }
        t.elapsed().as_secs_f64() * 1e6 / probes.len() as f64
    });
    let sql = median(args.runs, || {
        let mut stmt = conn
            .prepare_cached("SELECT doc FROM docs WHERE id = ?1")
            .unwrap();
        let t = Instant::now();
        for id in &probes {
            let bytes: Vec<u8> = stmt
                .query_row(params![id], |r| r.get(0))
                .optional()
                .unwrap()
                .unwrap();
            Document::from_reader(&bytes[..]).unwrap();
        }
        t.elapsed().as_secs_f64() * 1e6 / probes.len() as f64
    });
    row("lookup by id, random", seg, sql, "us");

    let prefix_len = all.iter().filter(|id| id.starts_with("ws/3/")).count();
    let seg = median(args.runs, || {
        let t = Instant::now();
        let mut k = 0;
        for item in db.scan_prefix("ws/3/") {
            item.unwrap();
            k += 1;
        }
        assert_eq!(k, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    let sql = median(args.runs, || {
        let mut stmt = conn
            .prepare_cached("SELECT id, doc FROM docs WHERE id >= ?1 AND id < ?2 ORDER BY id")
            .unwrap();
        let t = Instant::now();
        let mut rows = stmt.query(params!["ws/3/", "ws/30"]).unwrap();
        let mut k = 0;
        while let Some(r) = rows.next().unwrap() {
            let _id: String = r.get(0).unwrap();
            let bytes: Vec<u8> = r.get(1).unwrap();
            Document::from_reader(&bytes[..]).unwrap();
            k += 1;
        }
        assert_eq!(k, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    row(
        &format!("prefix scan of {prefix_len} documents"),
        seg,
        sql,
        "ms",
    );

    // The same scan reading one field from each document's bytes, without
    // decoding the document: Segmentum's raw scan, and SQLite's blob as a
    // RawDocument.
    let seg = median(args.runs, || {
        let t = Instant::now();
        let mut sum = 0i64;
        for item in db.scan_prefix("ws/3/").raw() {
            let (_id, raw) = item.unwrap();
            sum += raw.get_i64("n").unwrap();
        }
        assert!(sum > 0);
        t.elapsed().as_secs_f64() * 1e3
    });
    let sql = median(args.runs, || {
        let mut stmt = conn
            .prepare_cached("SELECT id, doc FROM docs WHERE id >= ?1 AND id < ?2 ORDER BY id")
            .unwrap();
        let t = Instant::now();
        let mut rows = stmt.query(params!["ws/3/", "ws/30"]).unwrap();
        let mut sum = 0i64;
        while let Some(r) = rows.next().unwrap() {
            let _id: String = r.get(0).unwrap();
            let bytes: Vec<u8> = r.get(1).unwrap();
            sum += RawDocument::from_bytes(&bytes).unwrap().get_i64("n").unwrap();
        }
        assert!(sum > 0);
        t.elapsed().as_secs_f64() * 1e3
    });
    row(
        &format!("prefix scan of {prefix_len}, one field, raw"),
        seg,
        sql,
        "ms",
    );

    let seg = median(args.runs, || {
        let t = Instant::now();
        let count = db.count_prefix("ws/3/");
        assert_eq!(count, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    let sql = median(args.runs, || {
        let t = Instant::now();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs WHERE id >= ?1 AND id < ?2",
                params!["ws/3/", "ws/30"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count as usize, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    row("count a prefix", seg, sql, "ms");

    // Open: Segmentum from its index snapshot, SQLite opening and running a
    // first query (it reads pages on demand).
    db.close().unwrap();
    drop(conn);
    let seg = median(args.runs, || {
        let t = Instant::now();
        let db = Database::open(&seg_path).unwrap();
        assert!(db.find(&all[0]).unwrap().is_some());
        let ms = t.elapsed().as_secs_f64() * 1e3;
        drop(db);
        ms
    });
    let sql = median(args.runs, || {
        let t = Instant::now();
        let conn = Connection::open(&sql_path).unwrap();
        let bytes: Vec<u8> = conn
            .query_row("SELECT doc FROM docs WHERE id = ?1", params![all[0]], |r| {
                r.get(0)
            })
            .unwrap();
        Document::from_reader(&bytes[..]).unwrap();
        t.elapsed().as_secs_f64() * 1e3
    });
    row("open, then one lookup", seg, sql, "ms");

    // After a compaction, which writes Segmentum's documents in key order;
    // SQLite after VACUUM, which rebuilds its file the same way.
    let db = Database::open(&seg_path).unwrap();
    db.compact().unwrap();
    let conn = Connection::open(&sql_path).unwrap();
    conn.execute_batch("VACUUM").unwrap();
    let seg = median(args.runs, || {
        let t = Instant::now();
        let k = db.scan_prefix("ws/3/").filter(Result::is_ok).count();
        assert_eq!(k, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    let sql = median(args.runs, || {
        let mut stmt = conn
            .prepare_cached("SELECT id, doc FROM docs WHERE id >= ?1 AND id < ?2 ORDER BY id")
            .unwrap();
        let t = Instant::now();
        let mut rows = stmt.query(params!["ws/3/", "ws/30"]).unwrap();
        let mut k = 0;
        while let Some(r) = rows.next().unwrap() {
            let _id: String = r.get(0).unwrap();
            let bytes: Vec<u8> = r.get(1).unwrap();
            Document::from_reader(&bytes[..]).unwrap();
            k += 1;
        }
        assert_eq!(k, prefix_len);
        t.elapsed().as_secs_f64() * 1e3
    });
    row(
        &format!("prefix scan of {prefix_len}, after compact / VACUUM"),
        seg,
        sql,
        "ms",
    );
    drop(db);
    drop(conn);

    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let wal = sql_path.with_extension("db-wal");
    let index = PathBuf::from(format!("{}.index", seg_path.display()));
    println!(
        "\nOn disk: Segmentum {:.1} MB log + {:.1} MB index snapshot; SQLite {:.1} MB (+ {:.1} MB WAL)",
        size(&seg_path) as f64 / 1e6,
        size(&index) as f64 / 1e6,
        size(&sql_path) as f64 / 1e6,
        size(&wal) as f64 / 1e6,
    );
}
