//! Writers, a compaction loop and an index reader run on one database while
//! the whole file set is copied at random moments, file by file in a random
//! order (what a crash could have left on disk, whichever of the files had
//! reached it). Each copy must open, hold every commit acknowledged before the
//! copying began, and hold no batch in part, with its index agreeing.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec, Options, WriteBatch};
use tempfile::tempdir;

const WRITERS: usize = 2;
const DOCS: usize = 4;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Copies what is in `from` into `to` in a random order, skipping the lock
/// file, and not minding a file that is replaced as it is copied.
fn copy_set(from: &Path, to: &Path, rng: &mut Rng) {
    let mut names: Vec<_> = fs::read_dir(from)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| !n.to_string_lossy().ends_with(".lock"))
        .collect();
    for i in (1..names.len()).rev() {
        names.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for name in names {
        let _ = fs::copy(from.join(&name), to.join(&name));
    }
}

fn check_copy(dir: &Path, acked: &[u64; WRITERS], label: &str) {
    let db = Database::open(dir.join("w.sdb"))
        .unwrap_or_else(|e| panic!("{label}: the copy does not open: {e}"));
    for (w, floor) in acked.iter().enumerate() {
        let seqs: Vec<Option<i64>> = (0..DOCS)
            .map(|k| {
                db.find(&format!("w{w}/{k}"))
                    .unwrap()
                    .map(|d| d.get_i64("seq").unwrap())
            })
            .collect();
        assert!(
            seqs.iter().all(|s| *s == seqs[0]),
            "{label}: writer {w} has a batch in part: {seqs:?}"
        );
        if *floor > 0 {
            let seq = seqs[0].unwrap_or_else(|| panic!("{label}: writer {w} lost everything"));
            assert!(
                seq as u64 >= *floor,
                "{label}: writer {w} has {seq}, {floor} was acknowledged"
            );
        }
        if let Some(seq) = seqs[0] {
            let mut ids = db.ids_by("by_seq", &Bson::Int64(seq)).unwrap();
            ids.retain(|id| id.starts_with(&format!("w{w}/")));
            assert_eq!(ids.len(), DOCS, "{label}: the index of writer {w} at {seq}");
        }
    }
}

fn round(seed: u64) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("w.sdb");
    let db = Arc::new(
        Database::open_with(&path, Options::new().checkpoint_every_bytes(Some(20_000))).unwrap(),
    );
    db.create_index("by_seq", IndexSpec::field("seq")).unwrap();
    let acked: Arc<Vec<AtomicU64>> = Arc::new((0..WRITERS).map(|_| AtomicU64::new(0)).collect());
    let stop = Arc::new(AtomicBool::new(false));

    let mut threads = Vec::new();
    for w in 0..WRITERS {
        let (db, acked, stop) = (db.clone(), acked.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            let mut seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                let mut batch = WriteBatch::new();
                for k in 0..DOCS {
                    batch
                        .put(doc! { "_id": format!("w{w}/{k}"), "seq": seq as i64,
                        "pad": "x".repeat(200 + (seq as usize % 7) * 300) })
                        .unwrap();
                }
                db.commit(batch).unwrap();
                acked[w].store(seq, Ordering::SeqCst);
            }
        }));
    }
    {
        let (db, stop) = (db.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                db.compact().unwrap();
                thread::sleep(Duration::from_millis(3));
            }
        }));
    }
    {
        let (db, stop) = (db.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let ids = db.ids_by("by_seq", &Bson::Int64(n % 50 + 1)).unwrap();
                assert!(ids.len() <= WRITERS * DOCS);
            }
        }));
    }

    let mut rng = Rng(seed * 2_654_435_761 + 1);
    let mut copies = 0;
    for i in 0..40 {
        thread::sleep(Duration::from_millis(rng.below(15)));
        let mut floor = [0u64; WRITERS];
        for (w, f) in floor.iter_mut().enumerate() {
            *f = acked[w].load(Ordering::SeqCst);
        }
        let copy = tempdir().unwrap();
        copy_set(dir.path(), copy.path(), &mut rng);
        if copy.path().join("w.sdb").exists() {
            check_copy(copy.path(), &floor, &format!("seed {seed} copy {i}"));
            copies += 1;
        }
    }
    assert!(copies > 10);
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let last: Vec<u64> = acked.iter().map(|a| a.load(Ordering::SeqCst)).collect();
    Arc::try_unwrap(db).ok().unwrap().close().unwrap();
    let db = Database::open(&path).unwrap();
    for (w, seq) in last.iter().enumerate() {
        for k in 0..DOCS {
            let d = db.find(&format!("w{w}/{k}")).unwrap().unwrap();
            assert_eq!(d.get_i64("seq").unwrap() as u64, *seq);
        }
    }
}

#[test]
fn copies_of_the_file_set_taken_while_it_runs_hold_what_was_acknowledged_and_no_batch_in_part() {
    for seed in 1..=3 {
        round(seed);
    }
}
