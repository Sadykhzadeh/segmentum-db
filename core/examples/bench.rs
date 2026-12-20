//! Plain `std::time` benchmark of the write path, recovery, reads, batches and
//! compaction. Every figure is the median of several runs, with the range.
//!
//! ```text
//! cargo run --release -p segmentum --example bench -- [--quick] [--runs N] [--dir PATH]
//!     [--keys | --concurrent | --scans | --snapshots | --compaction | --starvation | --indexes | --recovery]
//! ```
//!
//! `--dir` chooses where the scratch databases go (default: the system temp
//! directory); fsync cost depends entirely on that disk. `--quick` uses
//! smaller sizes for a smoke run. `--keys` (open time, memory per key and
//! lookups with `ws/...` keys), `--concurrent` (reader threads with and
//! without a committing writer), `--scans` (prefix scans) and `--recovery`
//! (the recovery search on a 1 GB file) run one section only; without a flag
//! everything but `--recovery` runs. Open times are with a warm page cache.
//! `--indexes` measures secondary indexes: building them, opening a database
//! that has them, their memory per entry, writes with them and the last few
//! entries of a large range. `--snapshots` measures open with an index snapshot covering all, 99 % and
//! none of the log, its size and the cost of writing it; `--compaction`
//! measures how long a compaction holds writers and readers; `--starvation`
//! measures what a long `ids()` or an unconsumed scan does to a writer. The
//! plain open-time figures open with the snapshot ignored (`full_walk`), so
//! they stay the cost of walking the whole log.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use bson::{Document, doc};
use segmentum::{Database, HEADER_SIZE, IndexSpec, Options, WriteBatch};
use tempfile::TempDir;

/// A document of about 130 bytes: an id, two numbers and a 64-byte payload.
fn typical(i: usize) -> Document {
    doc! {
        "_id": format!("doc-{i}"),
        "name": format!("name {i}"),
        "n": i as i64,
        "payload": "x".repeat(64),
    }
}

/// A document of about 30 bytes, for the open-time runs at a million documents.
fn small(i: usize) -> Document {
    doc! { "_id": format!("doc-{i}"), "n": i as i64 }
}

// ---- shared by the before/after comparison ----

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// Counts the live heap bytes while `COUNTING` is set, so memory per key can
/// be measured exactly instead of through the operating system's page counts.
struct Counting;
static COUNTING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every method forwards to `System` unchanged and only adds to or
// subtracts from an atomic counter; it never touches the memory it returns.
// This lives in the benchmark only and exists because the standard library has
// no other way to ask how many heap bytes are live.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && COUNTING.load(Ordering::Relaxed) {
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        if COUNTING.load(Ordering::Relaxed) {
            LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        }
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new_size) };
        if !q.is_null() && COUNTING.load(Ordering::Relaxed) {
            LIVE.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            );
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Opens by walking the whole log, ignoring any snapshot.
fn open_full(path: &Path) -> Database {
    Database::open_with(path, Options::new().full_walk(true)).unwrap()
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A key shaped like the ones a daemon would use: `ws/<16 hex>/<26 characters>`.
fn ws_key(repo: u64, n: u64) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut s = repo;
    let hex = splitmix(&mut s);
    let mut s = repo << 32 | n;
    let mut id = String::with_capacity(26);
    while id.len() < 26 {
        let r = splitmix(&mut s);
        for shift in (0..60).step_by(5) {
            if id.len() < 26 {
                id.push(ALPHABET[(r >> shift) as usize & 31] as char);
            }
        }
    }
    format!("ws/{hex:016x}/{id}")
}

/// The (repo, number) pairs of a database of `total` documents in which repo 0
/// has `big` documents, repo 1 has `mid`, repo 2 has 10 and the rest are spread
/// over 1000 other repos, in random order.
fn ws_layout(total: usize, big: usize, mid: usize) -> Vec<(u64, u64)> {
    let mut pairs = Vec::with_capacity(total);
    for (repo, count) in [(0u64, big), (1, mid), (2, 10)] {
        pairs.extend((0..count as u64).map(|n| (repo, n)));
    }
    let rest = total - pairs.len();
    pairs.extend((0..rest as u64).map(|i| (3 + i % 1000, i / 1000)));
    let mut state = 12345u64;
    for i in (1..pairs.len()).rev() {
        let j = (splitmix(&mut state) % (i as u64 + 1)) as usize;
        pairs.swap(i, j);
    }
    pairs
}

fn ws_doc(repo: u64, n: u64) -> Document {
    doc! { "_id": ws_key(repo, n), "n": n as i64, "repo": repo as i64 }
}

struct Stats {
    median: f64,
    min: f64,
    max: f64,
}

/// Runs `f` `runs` times; `f` returns the measured value of one run.
fn measure(runs: usize, mut f: impl FnMut() -> f64) -> Stats {
    let mut values: Vec<f64> = (0..runs).map(|_| f()).collect();
    values.sort_by(|a, b| a.total_cmp(b));
    Stats {
        median: values[values.len() / 2],
        min: values[0],
        max: values[values.len() - 1],
    }
}

fn rate_line(label: &str, n: usize, secs: &Stats) {
    // A shorter time is a higher rate, so the range swaps.
    println!(
        "  {label:<46} {:>12.0} ops/s   (range {:.0} - {:.0})   median {:.1} ms",
        n as f64 / secs.median,
        n as f64 / secs.max,
        n as f64 / secs.min,
        secs.median * 1e3
    );
}

fn time_line(label: &str, secs: &Stats) {
    println!(
        "  {label:<46} {:>10.1} ms   (range {:.1} - {:.1})",
        secs.median * 1e3,
        secs.min * 1e3,
        secs.max * 1e3
    );
}

struct Bench {
    runs: usize,
    quick: bool,
    recovery: bool,
    only: Option<String>,
    dir: Option<PathBuf>,
}

impl Bench {
    fn scratch(&self) -> TempDir {
        match &self.dir {
            Some(base) => {
                fs::create_dir_all(base).expect("create scratch dir");
                tempfile::tempdir_in(base).expect("tempdir")
            }
            None => tempfile::tempdir().expect("tempdir"),
        }
    }

    fn size(&self, full: usize, quick: usize) -> usize {
        if self.quick { quick } else { full }
    }

    fn single_inserts(&self) {
        println!("Single inserts, one commit each (typical documents)");
        for (sync, n) in [
            (true, self.size(1_000, 200)),
            (false, self.size(100_000, 20_000)),
        ] {
            let secs = measure(self.runs, || {
                let dir = self.scratch();
                let db = Database::open(dir.path().join("b.sdb")).unwrap();
                db.set_sync_on_write(sync);
                let t = Instant::now();
                for i in 0..n {
                    db.insert(typical(i)).unwrap();
                }
                t.elapsed().as_secs_f64()
            });
            rate_line(
                &format!(
                    "insert, sync {}  ({n} docs)",
                    if sync { "on " } else { "off" }
                ),
                n,
                &secs,
            );
        }
    }

    /// The same documents committed one by one, in batches of 1000, and as one batch.
    fn commit_granularity(&self) {
        let n = self.size(10_000, 2_000);
        println!("{n} documents with fsync on, by commit size");
        for (label, per_commit) in [
            (format!("{n} single commits"), 1),
            (format!("{} batches of 1000", n / 1000), 1000),
            ("one batch".to_string(), n),
        ] {
            let secs = measure(self.runs, || {
                let dir = self.scratch();
                let db = Database::open(dir.path().join("b.sdb")).unwrap();
                let t = Instant::now();
                if per_commit == 1 {
                    for i in 0..n {
                        db.insert(typical(i)).unwrap();
                    }
                } else {
                    for chunk in (0..n).collect::<Vec<_>>().chunks(per_commit) {
                        let mut batch = WriteBatch::new();
                        for &i in chunk {
                            batch.insert(typical(i)).unwrap();
                        }
                        db.commit(batch).unwrap();
                    }
                }
                t.elapsed().as_secs_f64()
            });
            rate_line(&label, n, &secs);
        }
    }

    /// Builds a file of `n` small documents committed one by one.
    fn build_small(&self, dir: &Path, n: usize) -> PathBuf {
        let path = dir.join("big.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for i in 0..n {
            db.insert(small(i)).unwrap();
        }
        db.sync().unwrap();
        path
    }

    fn open_times(&self) {
        println!("Open (index rebuild), small documents, warm cache");
        for n in [self.size(100_000, 20_000), self.size(1_000_000, 100_000)] {
            let dir = self.scratch();
            let path = self.build_small(dir.path(), n);
            let size = fs::metadata(&path).unwrap().len();
            let secs = measure(self.runs, || {
                let t = Instant::now();
                let db = open_full(&path);
                let secs = t.elapsed().as_secs_f64();
                assert_eq!(db.count(), n);
                secs
            });
            time_line(
                &format!("open {n} docs as single commits ({} MB)", size / 1_000_000),
                &secs,
            );

            open_full(&path).compact().unwrap();
            let size = fs::metadata(&path).unwrap().len();
            let secs = measure(self.runs, || {
                let t = Instant::now();
                let db = open_full(&path);
                let secs = t.elapsed().as_secs_f64();
                assert_eq!(db.count(), n);
                secs
            });
            time_line(
                &format!("open {n} docs after compaction ({} MB)", size / 1_000_000),
                &secs,
            );
        }
    }

    fn find_throughput(&self) {
        let n = self.size(100_000, 20_000);
        let lookups = n * 2;
        let dir = self.scratch();
        let db = Database::open(dir.path().join("b.sdb")).unwrap();
        db.set_sync_on_write(false);
        for i in 0..n {
            db.insert(typical(i)).unwrap();
        }
        println!("Reads");
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..lookups {
                // A fixed stride visits the documents in scattered order.
                let id = format!("doc-{}", (i * 7919) % n);
                assert!(db.find(&id).unwrap().is_some());
            }
            t.elapsed().as_secs_f64()
        });
        rate_line(
            &format!("find, {lookups} lookups over {n} docs"),
            lookups,
            &secs,
        );
    }

    /// Recovery on a large file: the search for a valid frame behind a bad one.
    fn recovery_scan(&self) {
        let target = self.size(1_000_000_000, 64_000_000) as u64;
        println!(
            "Recovery search on a file of about {} MB of frames",
            target / 1_000_000
        );
        let dir = self.scratch();
        let good = dir.path().join("good.sdb");
        let db = Database::open(&good).unwrap();
        db.set_sync_on_write(false);
        let mut i = 0usize;
        while fs::metadata(&good).unwrap().len() < target {
            let mut batch = WriteBatch::new();
            for _ in 0..1000 {
                batch.insert(typical(i)).unwrap();
                i += 1;
            }
            db.commit(batch).unwrap();
        }
        db.sync().unwrap();
        drop(db);
        let src = fs::read(&good).unwrap();
        let first_end = HEADER_SIZE
            + 8
            + u32::from_le_bytes(src[HEADER_SIZE..HEADER_SIZE + 4].try_into().unwrap()) as usize
            + 4;

        let report = |label: &str, path: &Path, opens: bool| {
            let verify = measure(self.runs, || {
                let t = Instant::now();
                Database::verify_file(path).unwrap();
                t.elapsed().as_secs_f64()
            });
            time_line(&format!("{label}: verify_file"), &verify);
            if opens {
                // Open changes the file, so every run gets a fresh copy.
                let copy = path.with_extension("copy");
                let open = measure(self.runs, || {
                    fs::copy(path, &copy).unwrap();
                    let t = Instant::now();
                    let _ = Database::open(&copy);
                    t.elapsed().as_secs_f64()
                });
                time_line(&format!("{label}: open"), &open);
            }
        };

        // A flipped bit near the start, valid frames behind it: found at once.
        let near = dir.path().join("near.sdb");
        let mut bytes = src.clone();
        bytes[100] ^= 4;
        fs::write(&near, &bytes).unwrap();
        report("bit flip at offset 100, valid frames behind", &near, true);

        // A bad frame near the start and nothing valid behind it: the whole
        // rest of the file is searched, then (for open) saved and cut.
        for (label, fill) in [("random bytes", 0u8), ("zero bytes", 1)] {
            let tail = dir.path().join("tail.sdb");
            let mut f = fs::File::create(&tail).unwrap();
            f.write_all(&src[..first_end]).unwrap();
            let mut x = 88_172_645_463_325_252u64;
            let mut chunk = vec![0u8; 1 << 20];
            for _ in 0..target / chunk.len() as u64 {
                for b in chunk.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    *b = if fill == 0 { x as u8 } else { 0 };
                }
                f.write_all(&chunk).unwrap();
            }
            drop(f);
            report(&format!("one frame, then {label} to the end"), &tail, true);
        }

        // Every frame damaged, so no frame verifies anywhere.
        let mut bytes = src.clone();
        let mut pos = HEADER_SIZE;
        while pos < bytes.len() {
            let payload = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            bytes[pos + 20] ^= 4;
            pos += 8 + payload + 4;
        }
        let all = dir.path().join("all.sdb");
        fs::write(&all, &bytes).unwrap();
        report("a bit flipped in every frame", &all, true);
    }

    /// Open time, memory per key and single-thread point lookups on a
    /// database of documents under `ws/<16 hex>/<26 characters>` keys.
    fn keys(&self) {
        let total = self.size(1_000_000, 100_000);
        let (big, mid) = if self.quick {
            (10_000, 100)
        } else {
            (100_000, 1_000)
        };
        println!("Keys shaped ws/<16 hex>/<26 chars>, {total} documents");
        let dir = self.scratch();
        let path = dir.path().join("keys.sdb");
        let pairs = ws_layout(total, big, mid);
        {
            let db = Database::open(&path).unwrap();
            db.set_sync_on_write(false);
            for chunk in pairs.chunks(1000) {
                let mut batch = WriteBatch::new();
                for &(repo, n) in chunk {
                    batch.insert(ws_doc(repo, n)).unwrap();
                }
                db.commit(batch).unwrap();
            }
            db.sync().unwrap();
        }
        let size = fs::metadata(&path).unwrap().len();

        let secs = measure(self.runs, || {
            let t = Instant::now();
            let db = open_full(&path);
            let secs = t.elapsed().as_secs_f64();
            assert_eq!(db.count(), total);
            secs
        });
        time_line(
            &format!("open {total} documents ({} MB)", size / 1_000_000),
            &secs,
        );

        // Heap bytes the open database keeps alive, per key.
        LIVE.store(0, Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        let db = open_full(&path);
        COUNTING.store(false, Ordering::SeqCst);
        let held = LIVE.load(Ordering::SeqCst);
        println!(
            "  {:<46} {:>10.1} bytes per key",
            "heap held by the open database",
            held as f64 / total as f64
        );

        let lookups = total;
        let mut order: Vec<usize> = (0..lookups).collect();
        let mut state = 99u64;
        for i in (1..order.len()).rev() {
            order.swap(i, (splitmix(&mut state) % (i as u64 + 1)) as usize);
        }
        let keys: Vec<String> = order
            .iter()
            .map(|&i| ws_key(pairs[i].0, pairs[i].1))
            .collect();
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for key in &keys {
                assert!(db.find(key).unwrap().is_some());
            }
            t.elapsed().as_secs_f64()
        });
        rate_line(&format!("find, {lookups} random keys"), lookups, &secs);
    }

    /// `find` from several threads on an idle database and while one thread
    /// commits single inserts with fsync on, with the latency of every lookup.
    fn concurrent_reads(&self) {
        let n = self.size(100_000, 20_000);
        let window = Duration::from_millis(if self.quick { 400 } else { 2_000 });
        println!(
            "Concurrent reads, {n} typical documents, {} ms per run",
            window.as_millis()
        );
        let dir = self.scratch();
        let db = Arc::new(Database::open(dir.path().join("b.sdb")).unwrap());
        db.set_sync_on_write(false);
        for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
            let mut batch = WriteBatch::new();
            for &i in chunk {
                batch.insert(typical(i)).unwrap();
            }
            db.commit(batch).unwrap();
        }
        db.set_sync_on_write(true);

        struct Outcome {
            reads_per_sec: f64,
            commits_per_sec: f64,
            latencies: Vec<u32>,
        }
        let run_once = |readers: usize, writer: bool, next_id: &mut usize| -> Outcome {
            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(Barrier::new(readers + 1 + usize::from(writer)));
            let mut handles = Vec::new();
            for r in 0..readers {
                let (db, stop, ready) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&ready));
                handles.push(thread::spawn(move || {
                    let mut state = 17 + r as u64;
                    let mut latencies = Vec::new();
                    ready.wait();
                    while !stop.load(Ordering::Relaxed) {
                        let id = format!("doc-{}", splitmix(&mut state) as usize % n);
                        let t = Instant::now();
                        assert!(db.find(&id).unwrap().is_some());
                        latencies.push(t.elapsed().as_nanos().min(u32::MAX as u128) as u32);
                    }
                    latencies
                }));
            }
            let committer = writer.then(|| {
                let (db, stop, ready) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&ready));
                let first = *next_id;
                thread::spawn(move || {
                    let mut i = first;
                    ready.wait();
                    while !stop.load(Ordering::Relaxed) {
                        db.insert(typical(i)).unwrap();
                        i += 1;
                    }
                    i - first
                })
            });
            ready.wait();
            let start = Instant::now();
            thread::sleep(window);
            stop.store(true, Ordering::Relaxed);
            let secs = start.elapsed().as_secs_f64();
            let mut latencies = Vec::new();
            for h in handles {
                latencies.extend(h.join().unwrap());
            }
            let commits = committer.map_or(0, |c| c.join().unwrap());
            *next_id += commits;
            Outcome {
                reads_per_sec: latencies.len() as f64 / secs,
                commits_per_sec: commits as f64 / secs,
                latencies,
            }
        };

        let mut next_id = n;
        for writer in [false, true] {
            for readers in [1usize, 4, 8] {
                let mut outcomes: Vec<Outcome> = (0..self.runs)
                    .map(|_| run_once(readers, writer, &mut next_id))
                    .collect();
                outcomes.sort_by(|a, b| a.reads_per_sec.total_cmp(&b.reads_per_sec));
                let median = &outcomes[outcomes.len() / 2];
                let mut all: Vec<u32> = outcomes.iter().flat_map(|o| o.latencies.clone()).collect();
                all.sort_unstable();
                let pick = |q: f64| all[((all.len() - 1) as f64 * q) as usize] as f64 / 1e3;
                println!(
                    "  {readers} reader{} {:<18} {:>11.0} reads/s  (range {:.0} - {:.0})  latency us: median {:.1}, p99 {:.1}, p99.9 {:.1}, worst {:.0}{}",
                    if readers == 1 { " " } else { "s" },
                    if writer { "+ writer, fsync on" } else { "idle" },
                    median.reads_per_sec,
                    outcomes[0].reads_per_sec,
                    outcomes[outcomes.len() - 1].reads_per_sec,
                    pick(0.5),
                    pick(0.99),
                    pick(0.999),
                    pick(1.0),
                    if writer {
                        format!("   writer {:.0} commits/s", median.commits_per_sec)
                    } else {
                        String::new()
                    }
                );
            }
        }

        // The writer alone, for comparison with the writer under read load.
        let secs = measure(self.runs, || {
            let t = Instant::now();
            let mut count = 0usize;
            while t.elapsed() < window {
                db.insert(typical(next_id)).unwrap();
                next_id += 1;
                count += 1;
            }
            t.elapsed().as_secs_f64() / count as f64
        });
        println!(
            "  {:<46} {:>11.0} commits/s",
            "writer alone, fsync on",
            1.0 / secs.median
        );
    }

    /// `n` small documents with sequential or random-looking keys, committed in
    /// batches of 1000 with fsync off.
    fn build_keyed(&self, path: &Path, n: usize, random_keys: bool) -> Database {
        let db = Database::open_with(
            path,
            Options::new()
                .checkpoint_every_bytes(None)
                .auto_compaction(None),
        )
        .unwrap();
        db.set_sync_on_write(false);
        self.add_keyed(&db, 0, n, random_keys);
        db
    }

    fn add_keyed(&self, db: &Database, from: usize, to: usize, random_keys: bool) {
        for chunk in (from..to).collect::<Vec<_>>().chunks(1000) {
            let mut batch = WriteBatch::new();
            for &i in chunk {
                let id = if random_keys {
                    ws_key(i as u64 % 1000, i as u64 / 1000)
                } else {
                    format!("doc-{i:08}")
                };
                batch.insert(doc! { "_id": id, "n": i as i64 }).unwrap();
            }
            db.commit(batch).unwrap();
        }
    }

    /// Open time with a snapshot that covers all, 99 % and none of the log; the
    /// size of a snapshot per key; the time to write one; and what writing it
    /// does to a reader and a writer running at the same time.
    fn snapshots(&self) {
        println!("Index snapshots (small documents, warm cache; opens ignore or use the snapshot)");
        for n in [self.size(100_000, 20_000), self.size(1_000_000, 100_000)] {
            for random_keys in [false, true] {
                let kind = if random_keys {
                    "random-looking"
                } else {
                    "sequential"
                };
                let dir = self.scratch();
                let path = dir.path().join("s.sdb");
                let db = self.build_keyed(&path, n - n / 100, random_keys);
                db.checkpoint().unwrap();
                let at_99 = fs::read(dir.path().join("s.sdb.index")).unwrap();
                self.add_keyed(&db, n - n / 100, n, random_keys);
                db.checkpoint().unwrap();
                let at_all = fs::read(dir.path().join("s.sdb.index")).unwrap();
                db.sync().unwrap();
                drop(db);
                let log = fs::read(&path).unwrap();
                let key_bytes: usize = if random_keys { 46 } else { 12 };
                println!(
                    "  {n} {kind} keys: log {} MB, snapshot {} MB ({:.1} bytes per key, {} bytes of that is the key)",
                    log.len() / 1_000_000,
                    at_all.len() / 1_000_000,
                    at_all.len() as f64 / n as f64,
                    key_bytes
                );
                for (label, snapshot) in [
                    ("snapshot covers everything", Some(&at_all)),
                    ("snapshot covers 99 %", Some(&at_99)),
                    ("no snapshot (full walk)", None),
                ] {
                    let secs = measure(self.runs, || {
                        let run = self.scratch();
                        fs::write(run.path().join("s.sdb"), &log).unwrap();
                        if let Some(bytes) = snapshot {
                            fs::write(run.path().join("s.sdb.index"), bytes).unwrap();
                        }
                        let t = Instant::now();
                        let db = Database::open(run.path().join("s.sdb")).unwrap();
                        let secs = t.elapsed().as_secs_f64();
                        assert_eq!(db.count(), n);
                        assert_eq!(
                            db.open_report().snapshot_offset.is_some(),
                            snapshot.is_some()
                        );
                        secs
                    });
                    time_line(&format!("open, {label}"), &secs);
                }
            }
        }

        // The cost of writing one, and who waits for it.
        let n = self.size(1_000_000, 100_000);
        let dir = self.scratch();
        let path = dir.path().join("w.sdb");
        let db = Arc::new(self.build_keyed(&path, n, true));
        db.checkpoint().unwrap();
        let secs = measure(self.runs, || {
            let t = Instant::now();
            db.checkpoint().unwrap();
            t.elapsed().as_secs_f64()
        });
        time_line(
            &format!("checkpoint of {n} keys, nothing else running"),
            &secs,
        );

        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        // (when the call started in ms, how long it took in us)
        let reader = {
            let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
            thread::spawn(move || {
                let mut state = 5u64;
                let mut samples = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let i = splitmix(&mut state) % n as u64;
                    let id = ws_key(i % 1000, i / 1000);
                    let at = started.elapsed();
                    let t = Instant::now();
                    assert!(db.find(&id).unwrap().is_some());
                    samples.push((at, t.elapsed()));
                }
                samples
            })
        };
        let writer = {
            let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
            thread::spawn(move || {
                let mut samples = Vec::new();
                let mut i = n;
                while !stop.load(Ordering::Relaxed) {
                    let at = started.elapsed();
                    let t = Instant::now();
                    db.insert(doc! { "_id": format!("late-{i}"), "n": i as i64 })
                        .unwrap();
                    samples.push((at, t.elapsed()));
                    i += 1;
                }
                samples
            })
        };
        db.set_sync_on_write(false);
        thread::sleep(Duration::from_millis(500));
        let from = started.elapsed();
        db.checkpoint().unwrap();
        let to = started.elapsed();
        thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        let (reads, writes) = (reader.join().unwrap(), writer.join().unwrap());
        let worst = |samples: &[(Duration, Duration)], lo: Duration, hi: Duration| {
            let mut inside: Vec<_> = samples
                .iter()
                .filter(|(at, _)| *at >= lo && *at < hi)
                .map(|(_, d)| d.as_secs_f64() * 1e3)
                .collect();
            inside.sort_by(|a, b| a.total_cmp(b));
            (
                inside.len(),
                inside.get(inside.len() / 2).copied().unwrap_or(0.0),
                inside.last().copied().unwrap_or(0.0),
            )
        };
        println!(
            "  one checkpoint of {n} keys while a reader and a writer (fsync off) run: it took {:.0} ms",
            (to - from).as_secs_f64() * 1e3
        );
        for (who, samples) in [("reader (find)", &reads), ("writer (insert)", &writes)] {
            let (bn, bmed, bmax) = worst(samples, Duration::from_millis(100), from);
            let (cn, cmed, cmax) = worst(samples, from, to);
            println!(
                "    {who:<16} before: {bn} calls, median {bmed:.3} ms, worst {bmax:.2} ms   during: {cn} calls, median {cmed:.3} ms, worst {cmax:.2} ms"
            );
        }
    }

    /// How long a compaction holds writers and readers.
    fn compaction_hold(&self) {
        println!("Compaction hold (half of the documents deleted first)");
        for n in [self.size(100_000, 20_000), self.size(1_000_000, 100_000)] {
            let dir = self.scratch();
            let path = dir.path().join("c.sdb");
            let db = Arc::new(self.build_keyed(&path, n, false));
            for i in (0..n).step_by(2) {
                db.delete(&format!("doc-{i:08}")).unwrap();
            }
            let before = db.info().unwrap().file_size_bytes;
            let stop = Arc::new(AtomicBool::new(false));
            let started = Instant::now();
            let reader = {
                let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
                thread::spawn(move || {
                    let mut samples = Vec::new();
                    let mut i = 1;
                    while !stop.load(Ordering::Relaxed) {
                        let at = started.elapsed();
                        let t = Instant::now();
                        assert!(db.find(&format!("doc-{i:08}")).unwrap().is_some());
                        samples.push((at, t.elapsed()));
                        i = (i + 2) % n;
                    }
                    samples
                })
            };
            let writer = {
                let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
                thread::spawn(move || {
                    let mut samples = Vec::new();
                    let mut i = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let at = started.elapsed();
                        let t = Instant::now();
                        db.insert(doc! { "_id": format!("late-{i}") }).unwrap();
                        samples.push((at, t.elapsed()));
                        i += 1;
                        thread::sleep(Duration::from_millis(1));
                    }
                    samples
                })
            };
            thread::sleep(Duration::from_millis(300));
            let from = started.elapsed();
            db.compact().unwrap();
            let to = started.elapsed();
            thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
            let (reads, writes) = (reader.join().unwrap(), writer.join().unwrap());
            let after = db.info().unwrap().file_size_bytes;
            println!(
                "  {n} docs, {} -> {} MB: compaction took {:.0} ms (writers wait this long)",
                before / 1_000_000,
                after / 1_000_000,
                (to - from).as_secs_f64() * 1e3
            );
            for (who, samples) in [("reader (find)", &reads), ("writer (insert)", &writes)] {
                let during: Vec<f64> = samples
                    .iter()
                    .filter(|(at, _)| *at >= from && *at < to)
                    .map(|(_, d)| d.as_secs_f64() * 1e3)
                    .collect();
                let outside: Vec<f64> = samples
                    .iter()
                    .filter(|(at, _)| *at < from || *at >= to)
                    .map(|(_, d)| d.as_secs_f64() * 1e3)
                    .collect();
                let max = |v: &[f64]| v.iter().copied().fold(0.0, f64::max);
                println!(
                    "    {who:<16} calls that started during it: {}, worst {:.2} ms; the rest: {} calls, worst {:.2} ms",
                    during.len(),
                    max(&during),
                    outside.len(),
                    max(&outside)
                );
            }
            // The compacted file is the database now: its snapshot was written
            // by the compaction itself.
            assert!(dir.path().join("c.sdb.index").exists());
        }
    }

    /// Can a long `ids()` or a scan that copies a million entries starve a
    /// writer? A writer commits (fsync off, so the lock is what is measured)
    /// while other threads take the read lock for as long as they can.
    fn starvation(&self) {
        let n = self.size(1_000_000, 100_000);
        println!("Writer latency under long read-lock holders, {n} keys");
        let dir = self.scratch();
        let path = dir.path().join("t.sdb");
        let db = Arc::new(self.build_keyed(&path, n, true));
        let window = Duration::from_millis(if self.quick { 500 } else { 3_000 });
        for (label, holders) in [
            ("no readers", 0usize),
            ("1 thread calling ids() in a loop", 1),
            ("4 threads calling ids() in a loop", 4),
            ("4 threads opening scan_prefix(\"\") in a loop", 5),
        ] {
            let stop = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::new();
            for _ in 0..holders.min(4) {
                let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
                handles.push(thread::spawn(move || {
                    let mut calls = 0u64;
                    let mut longest = Duration::ZERO;
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        if holders == 5 {
                            let scan = db.scan_prefix("");
                            std::hint::black_box(scan.len());
                        } else {
                            std::hint::black_box(db.ids().len());
                        }
                        longest = longest.max(t.elapsed());
                        calls += 1;
                    }
                    (calls, longest)
                }));
            }
            let writer = {
                let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
                thread::spawn(move || {
                    let mut samples = Vec::new();
                    let mut i = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        db.insert(doc! { "_id": format!("w-{label}-{i}") }).unwrap();
                        samples.push(t.elapsed().as_secs_f64() * 1e3);
                        i += 1;
                    }
                    samples
                })
            };
            thread::sleep(window);
            stop.store(true, Ordering::Relaxed);
            let mut samples = writer.join().unwrap();
            let readers: Vec<(u64, Duration)> =
                handles.into_iter().map(|h| h.join().unwrap()).collect();
            samples.sort_by(|a, b| a.total_cmp(b));
            let pick = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
            println!(
                "  {label:<46} writer: {} commits, median {:.3} ms, p99 {:.2} ms, p99.9 {:.2} ms, worst {:.1} ms{}",
                samples.len(),
                pick(0.5),
                pick(0.99),
                pick(0.999),
                pick(1.0),
                match readers.first() {
                    Some((calls, longest)) => format!(
                        "   (per holder: {} calls, longest {:.0} ms)",
                        calls / readers.len() as u64,
                        longest.as_secs_f64() * 1e3
                    ),
                    None => String::new(),
                }
            );
        }
    }

    /// Prefix scans over a database of `ws/<16 hex>/<26 chars>` keys in which
    /// three prefixes match 10, 1,000 and 100,000 documents.
    fn scans(&self) {
        let total = self.size(1_000_000, 100_000);
        let (big, mid) = if self.quick {
            (10_000, 100)
        } else {
            (100_000, 1_000)
        };
        println!("Prefix scans over {total} documents");
        let dir = self.scratch();
        let path = dir.path().join("scans.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for chunk in ws_layout(total, big, mid).chunks(1000) {
            let mut batch = WriteBatch::new();
            for &(repo, n) in chunk {
                batch.insert(ws_doc(repo, n)).unwrap();
            }
            db.commit(batch).unwrap();
        }
        db.sync().unwrap();
        for (repo, expected) in [(2u64, 10usize), (1, mid), (0, big)] {
            let key = ws_key(repo, 0);
            let prefix = &key[..key.rfind('/').unwrap() + 1];
            assert_eq!(db.count_prefix(prefix), expected);
            let repeats = (200_000 / expected).clamp(1, 20_000);
            let secs = measure(self.runs, || {
                let t = Instant::now();
                for _ in 0..repeats {
                    let mut seen = 0;
                    for item in db.scan_prefix(prefix) {
                        item.unwrap();
                        seen += 1;
                    }
                    assert_eq!(seen, expected);
                }
                t.elapsed().as_secs_f64() / repeats as f64
            });
            println!(
                "  scan_prefix, {expected:>7} documents {:>10.3} ms per scan  {:>10.0} documents/s   (range {:.3} - {:.3} ms)",
                secs.median * 1e3,
                expected as f64 / secs.median,
                secs.min * 1e3,
                secs.max * 1e3
            );
            let ids = measure(self.runs, || {
                let t = Instant::now();
                for _ in 0..repeats {
                    assert_eq!(db.ids_with_prefix(prefix).len(), expected);
                }
                t.elapsed().as_secs_f64() / repeats as f64
            });
            let count = measure(self.runs, || {
                let t = Instant::now();
                for _ in 0..repeats {
                    assert_eq!(db.count_prefix(prefix), expected);
                }
                t.elapsed().as_secs_f64() / repeats as f64
            });
            println!(
                "  ids_with_prefix / count_prefix, same {:>10.3} ms / {:.3} ms per call",
                ids.median * 1e3,
                count.median * 1e3
            );
        }

        // A journal: ids that sort by time, written in that order, as a log
        // of operations is. Its documents lie next to each other in the file.
        let n = big as u64;
        let path = dir.path().join("journal.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
            let mut batch = WriteBatch::new();
            for &i in chunk {
                batch
                    .insert(doc! { "_id": format!("op/{i:012}"), "parent": format!("{i:064x}"), "t": i as i64 })
                    .unwrap();
            }
            db.commit(batch).unwrap();
        }
        db.sync().unwrap();
        for (label, reverse) in [("forward", false), ("reverse", true)] {
            let secs = measure(self.runs, || {
                let t = Instant::now();
                let seen = if reverse {
                    db.scan_prefix("op/").rev().filter(Result::is_ok).count()
                } else {
                    db.scan_prefix("op/").filter(Result::is_ok).count()
                };
                assert_eq!(seen as u64, n);
                t.elapsed().as_secs_f64()
            });
            println!(
                "  journal written in key order, {n} documents, {label}: {:>8.3} ms per scan  {:>10.0} documents/s   (range {:.3} - {:.3} ms)",
                secs.median * 1e3,
                n as f64 / secs.median,
                secs.min * 1e3,
                secs.max * 1e3
            );
        }
        // The same scan reading one field from each document's stored bytes,
        // against decoding each document and reading the same field.
        let decoded = measure(self.runs, || {
            let t = Instant::now();
            let sum: i64 = db
                .scan_prefix("op/")
                .map(|item| item.unwrap().1.get_i64("t").unwrap())
                .sum();
            assert_eq!(sum, (n * (n - 1) / 2) as i64);
            t.elapsed().as_secs_f64()
        });
        let raw = measure(self.runs, || {
            let t = Instant::now();
            let sum: i64 = db
                .scan_prefix("op/")
                .raw()
                .map(|item| item.unwrap().1.get_i64("t").unwrap())
                .sum();
            assert_eq!(sum, (n * (n - 1) / 2) as i64);
            t.elapsed().as_secs_f64()
        });
        println!(
            "  one field of each of them: decoded {:.3} ms, raw {:.3} ms per scan ({:.1}x)",
            decoded.median * 1e3,
            raw.median * 1e3,
            decoded.median / raw.median
        );
        let last = measure(self.runs, || {
            let t = Instant::now();
            for _ in 0..1000 {
                assert_eq!(db.scan_prefix_last("op/", 30).rev().count(), 30);
            }
            t.elapsed().as_secs_f64() / 1000.0
        });
        let rev_take = measure(self.runs, || {
            let t = Instant::now();
            assert_eq!(db.scan_prefix("op/").rev().take(30).count(), 30);
            t.elapsed().as_secs_f64()
        });
        println!(
            "  newest 30 of them: scan_prefix_last {:.3} ms, scan_prefix(..).rev().take(30) {:.3} ms",
            last.median * 1e3,
            rev_take.median * 1e3
        );
    }

    /// Secondary indexes over `user/<n>` documents of about 150 bytes, a unique
    /// one on an e-mail address and one on an age.
    fn indexes(&self) {
        let total = self.size(100_000, 10_000);
        println!("Secondary indexes over {total} documents");
        let dir = self.scratch();
        let path = dir.path().join("indexes.sdb");
        {
            let db = Database::open(&path).unwrap();
            db.set_sync_on_write(false);
            for chunk in (0..total).collect::<Vec<_>>().chunks(1000) {
                let mut batch = WriteBatch::new();
                for &i in chunk {
                    batch
                        .insert(doc! {
                            "_id": format!("user/{i:08}"),
                            "email": format!("user{i}@example.com"),
                            "age": (i % 90) as i32,
                            "name": format!("Name {i}"),
                            "pad": "p".repeat(40),
                        })
                        .unwrap();
                }
                db.commit(batch).unwrap();
            }
            db.checkpoint().unwrap();
        }
        let create = |db: &Database| {
            db.create_index("by_email", IndexSpec::field("email").unique())
                .unwrap();
            db.create_index("by_age", IndexSpec::field("age")).unwrap();
        };
        let mut sidecar = path.clone().into_os_string();
        sidecar.push(".secondary");
        let secs = measure(self.runs, || {
            let db = Database::open(&path).unwrap();
            let t = Instant::now();
            create(&db);
            let secs = t.elapsed().as_secs_f64();
            db.drop_index("by_email").unwrap();
            db.drop_index("by_age").unwrap();
            secs
        });
        time_line("create_index, two indexes", &secs);

        {
            let db = Database::open(&path).unwrap();
            create(&db);
        }
        let secs = measure(self.runs, || {
            let t = Instant::now();
            let db = Database::open(&path).unwrap();
            let secs = t.elapsed().as_secs_f64();
            assert_eq!(db.open_report().indexes_built, 2);
            secs
        });
        time_line("open with the snapshot and two indexes", &secs);
        let secs = measure(self.runs, || {
            let db = Database::open(&path).unwrap();
            let t = Instant::now();
            let seen = db.scan_prefix("").raw().filter(|item| item.is_ok()).count();
            assert_eq!(seen, total);
            t.elapsed().as_secs_f64()
        });
        time_line("raw scan of every document (the floor)", &secs);

        // Heap bytes the two indexes keep alive, per document.
        let plain = {
            let backup = fs::read(&sidecar).unwrap();
            fs::remove_file(&sidecar).unwrap();
            LIVE.store(0, Ordering::SeqCst);
            COUNTING.store(true, Ordering::SeqCst);
            let db = Database::open(&path).unwrap();
            COUNTING.store(false, Ordering::SeqCst);
            let held = LIVE.load(Ordering::SeqCst);
            drop(db);
            fs::write(&sidecar, backup).unwrap();
            held
        };
        LIVE.store(0, Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        let db = Database::open(&path).unwrap();
        COUNTING.store(false, Ordering::SeqCst);
        let held = LIVE.load(Ordering::SeqCst) - plain;
        db.set_sync_on_write(false);
        println!(
            "  {:<46} {:>10.1} bytes per document and index",
            "heap held by two indexes",
            held as f64 / (2 * total) as f64
        );

        let probes = 20_000.min(total);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..probes {
                let email = format!("user{}@example.com", i * (total / probes));
                assert_eq!(db.find_by("by_email", &email.into()).unwrap().count(), 1);
            }
            t.elapsed().as_secs_f64()
        });
        rate_line("find_by one e-mail (ids, no read)", probes, &secs);

        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..probes {
                let email = format!("user{}@example.com", i * (total / probes));
                let found: Vec<_> = db
                    .find_by("by_email", &email.into())
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert_eq!(found.len(), 1);
            }
            t.elapsed().as_secs_f64()
        });
        rate_line("find_by one e-mail and read the document", probes, &secs);

        let secs = measure(self.runs, || {
            let t = Instant::now();
            for _ in 0..20 {
                assert_eq!(
                    db.scan_index("by_age", ..).unwrap().rev().take(10).count(),
                    10
                );
            }
            t.elapsed().as_secs_f64() / 20.0
        });
        time_line("scan_index(..).rev().take(10)", &secs);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for _ in 0..20 {
                assert_eq!(db.scan_index_last("by_age", .., 10).unwrap().count(), 10);
            }
            t.elapsed().as_secs_f64() / 20.0
        });
        time_line("scan_index_last(.., 10)", &secs);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for _ in 0..20 {
                assert_eq!(db.scan_index("by_age", ..).unwrap().take(5).count(), 5);
            }
            t.elapsed().as_secs_f64() / 20.0
        });
        time_line("scan_index(..).take(5)", &secs);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for _ in 0..20 {
                assert_eq!(db.scan_index_first("by_age", .., 5).unwrap().count(), 5);
            }
            t.elapsed().as_secs_f64() / 20.0
        });
        time_line("scan_index_first(.., 5)", &secs);

        let rounds = 20_000.min(total);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..rounds {
                db.put(doc! {
                    "_id": format!("user/{:08}", i % total),
                    "email": format!("user{}@example.com", i % total),
                    "age": (i % 90) as i32 + 1,
                    "name": "n",
                })
                .unwrap();
            }
            t.elapsed().as_secs_f64()
        });
        rate_line("put with two indexes, no fsync", rounds, &secs);
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..rounds {
                db.put(doc! {
                    "_id": format!("user/{:08}", i % total),
                    "email": format!("user{}-{}@example.com", i % total, i),
                    "age": (i * 7 % 1000) as i32,
                    "name": "n",
                })
                .unwrap();
            }
            t.elapsed().as_secs_f64()
        });
        rate_line("put changing both indexed values, no fsync", rounds, &secs);
        db.drop_index("by_email").unwrap();
        db.drop_index("by_age").unwrap();
        let secs = measure(self.runs, || {
            let t = Instant::now();
            for i in 0..rounds {
                db.put(doc! {
                    "_id": format!("user/{:08}", i % total),
                    "email": format!("user{}@example.com", i % total),
                    "age": (i % 90) as i32 + 1,
                    "name": "n",
                })
                .unwrap();
            }
            t.elapsed().as_secs_f64()
        });
        rate_line("put with no index, no fsync", rounds, &secs);
    }

    fn compaction(&self) {
        let n = self.size(100_000, 20_000);
        println!("Compaction");
        let mut sizes = (0, 0);
        let secs = measure(self.runs, || {
            let dir = self.scratch();
            let db = Database::open(dir.path().join("b.sdb")).unwrap();
            db.set_sync_on_write(false);
            for i in 0..n {
                db.insert(typical(i)).unwrap();
            }
            for i in (0..n).step_by(2) {
                db.delete(&format!("doc-{i}")).unwrap();
            }
            let before = db.info().unwrap().file_size_bytes;
            let t = Instant::now();
            db.compact().unwrap();
            let secs = t.elapsed().as_secs_f64();
            sizes = (before, db.info().unwrap().file_size_bytes);
            secs
        });
        time_line(
            &format!(
                "compact {n} docs, half deleted ({} -> {} MB)",
                sizes.0 / 1_000_000,
                sizes.1 / 1_000_000
            ),
            &secs,
        );
    }

    fn file_size(&self) {
        let n = self.size(100_000, 20_000);
        println!("File size per document ({n} typical documents)");
        let bson_bytes: usize = (0..n).map(|i| typical(i).to_vec().unwrap().len()).sum();
        println!(
            "  {:<46} {:>10.2} bytes",
            "BSON per document",
            bson_bytes as f64 / n as f64
        );

        let dir = self.scratch();
        let db = Database::open(dir.path().join("singles.sdb")).unwrap();
        db.set_sync_on_write(false);
        for i in 0..n {
            db.insert(typical(i)).unwrap();
        }
        let singles = db.info().unwrap().file_size_bytes;
        println!(
            "  {:<46} {:>10.2} bytes",
            "file, single commits",
            singles as f64 / n as f64
        );
        db.compact().unwrap();
        let compacted = db.info().unwrap().file_size_bytes;
        println!(
            "  {:<46} {:>10.2} bytes",
            "file, after compaction",
            compacted as f64 / n as f64
        );

        let db = Database::open(dir.path().join("batched.sdb")).unwrap();
        db.set_sync_on_write(false);
        for chunk in (0..n).collect::<Vec<_>>().chunks(1000) {
            let mut batch = WriteBatch::new();
            for &i in chunk {
                batch.insert(typical(i)).unwrap();
            }
            db.commit(batch).unwrap();
        }
        let batched = db.info().unwrap().file_size_bytes;
        println!(
            "  {:<46} {:>10.2} bytes",
            "file, batches of 1000",
            batched as f64 / n as f64
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut bench = Bench {
        runs: 5,
        quick: false,
        recovery: false,
        only: None,
        dir: None,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--quick" => bench.quick = true,
            "--recovery" => bench.recovery = true,
            "--commits" | "--keys" | "--concurrent" | "--scans" | "--snapshots"
            | "--compaction" | "--starvation" | "--indexes" => bench.only = Some(arg.clone()),
            "--runs" => bench.runs = it.next().and_then(|v| v.parse().ok()).expect("--runs N"),
            "--dir" => bench.dir = Some(PathBuf::from(it.next().expect("--dir PATH"))),
            other => panic!("unknown argument {other}"),
        }
    }
    assert!(bench.runs > 0);
    println!(
        "segmentum bench: {} runs per figure, median (range)\n",
        bench.runs
    );
    match bench.only.as_deref() {
        Some("--commits") => {
            bench.single_inserts();
            println!();
            return bench.commit_granularity();
        }
        Some("--keys") => return bench.keys(),
        Some("--concurrent") => return bench.concurrent_reads(),
        Some("--scans") => return bench.scans(),
        Some("--snapshots") => return bench.snapshots(),
        Some("--compaction") => return bench.compaction_hold(),
        Some("--starvation") => return bench.starvation(),
        Some("--indexes") => return bench.indexes(),
        _ => {}
    }
    if bench.recovery {
        // Slow and disk-heavy, so it only runs when asked for.
        return bench.recovery_scan();
    }
    bench.single_inserts();
    println!();
    bench.commit_granularity();
    println!();
    bench.open_times();
    println!();
    bench.find_throughput();
    println!();
    bench.compaction();
    println!();
    bench.file_size();
    println!();
    bench.keys();
    println!();
    bench.concurrent_reads();
    println!();
    bench.scans();
    println!();
    bench.snapshots();
    println!();
    bench.compaction_hold();
    println!();
    bench.starvation();
    println!();
    bench.indexes();
}
