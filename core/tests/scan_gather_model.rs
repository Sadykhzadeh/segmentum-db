//! Scans that read ahead are checked against `find` over random layouts: sizes
//! from a few bytes to more than the bytes a read ahead holds, ids written in
//! any order and rewritten, scans by prefix and by index, and the two ends of
//! one scan taken in any order.

use bson::{Bson, Document, doc};
use segmentum::{Database, IndexSpec, Scan};
use tempfile::tempdir;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn pad_for(rng: &mut Rng) -> usize {
    match rng.below(20) {
        0 => 1_200_000,
        1 => 2_300_000,
        2 => 900_000,
        3 | 4 => 60_000 + rng.below(100_000) as usize,
        _ => rng.below(400) as usize,
    }
}

fn expected(db: &Database, ids: &[String]) -> Vec<(String, Document)> {
    ids.iter()
        .map(|id| (id.clone(), db.find(id).unwrap().unwrap()))
        .collect()
}

/// Takes the whole scan, each item from the end `rng` picks, and returns the
/// items in the order of the scan.
fn drain_in_turns(mut scan: Scan, rng: &mut Rng) -> Vec<(String, Document)> {
    let (mut front, mut rear) = (Vec::new(), Vec::new());
    loop {
        let item = if rng.below(3) == 0 {
            scan.next_back().map(|item| rear.push(item.unwrap()))
        } else {
            scan.next().map(|item| front.push(item.unwrap()))
        };
        if item.is_none() {
            break;
        }
    }
    rear.reverse();
    front.extend(rear);
    front
}

#[test]
fn scans_return_what_find_returns_whatever_the_sizes_and_the_order_of_the_ends() {
    for seed in 1..=6u64 {
        let mut rng = Rng(seed * 104_729 + 7);
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("g.sdb")).unwrap();
        db.create_index("ik", IndexSpec::field("k")).unwrap();
        let count = 60 + rng.below(60);
        let mut order: Vec<u64> = (0..count).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i as u64 + 1) as usize);
        }
        for n in order {
            let pad = pad_for(&mut rng);
            let d =
                doc! { "_id": format!("p/{n:03}"), "k": (n % 7) as i32, "pad": "x".repeat(pad) };
            db.insert(d).unwrap();
        }
        // Some rewritten, so that the file holds old copies in between.
        for _ in 0..count / 4 {
            let n = rng.below(count);
            let pad = pad_for(&mut rng);
            db.put(
                doc! { "_id": format!("p/{n:03}"), "k": (n % 7) as i32, "pad": "y".repeat(pad) },
            )
            .unwrap();
        }
        let ids: Vec<String> = (0..count).map(|n| format!("p/{n:03}")).collect();
        let want = expected(&db, &ids);

        for _ in 0..3 {
            let got = drain_in_turns(db.scan_prefix("p/"), &mut rng);
            assert_eq!(got, want, "prefix, seed {seed}");
        }
        let mut back: Vec<_> = db.scan_prefix("p/").rev().map(|i| i.unwrap()).collect();
        back.reverse();
        assert_eq!(back, want, "prefix reversed, seed {seed}");

        // By the index: in order of k, then id.
        let mut by_k = want.clone();
        by_k.sort_by_key(|(id, d)| (d.get_i32("k").unwrap(), id.clone()));
        for _ in 0..3 {
            let scan = db.scan_index("ik", ..).unwrap();
            assert_eq!(drain_in_turns(scan, &mut rng), by_k, "index, seed {seed}");
        }
        let part: Vec<_> = by_k
            .iter()
            .filter(|(_, d)| (2..5).contains(&d.get_i32("k").unwrap()))
            .cloned()
            .collect();
        let scan = db.scan_index("ik", Bson::Int32(2)..Bson::Int32(5)).unwrap();
        assert_eq!(
            drain_in_turns(scan, &mut rng),
            part,
            "index range, seed {seed}"
        );

        // The last few, as `.rev().take(n)` takes them.
        let tail: Vec<_> = db
            .scan_prefix("p/")
            .rev()
            .take(5)
            .map(|i| i.unwrap())
            .collect();
        let tail_want: Vec<_> = want.iter().rev().take(5).cloned().collect();
        assert_eq!(tail, tail_want, "tail, seed {seed}");
    }
}

#[test]
fn a_damaged_large_document_fails_alone_in_a_scan_of_large_ones() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("big.sdb");
    let db = Database::open(&path).unwrap();
    for i in 0..9 {
        let fill = if i == 4 { "q" } else { "x" };
        db.insert(doc! { "_id": format!("b/{i}"), "pad": fill.repeat(1_100_000 + i * 10) })
            .unwrap();
    }
    db.close().unwrap();
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "zz" }).unwrap();
    db.close().unwrap();

    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(1000)
        .position(|w| w.iter().all(|&b| b == b'q'))
        .unwrap();
    bytes[at + 500_000] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();

    let db = Database::open(&path).unwrap();
    let oks: Vec<bool> = db.scan_prefix("b/").map(|i| i.is_ok()).collect();
    assert_eq!(oks.len(), 9);
    for (i, ok) in oks.iter().enumerate() {
        assert_eq!(*ok, i != 4, "forward {i}");
    }
    let oks: Vec<bool> = db.scan_prefix("b/").rev().map(|i| i.is_ok()).collect();
    for (i, ok) in oks.iter().enumerate() {
        assert_eq!(*ok, i != 4, "backward {i}");
    }
}

#[test]
fn a_file_cut_short_under_an_open_scan_fails_the_documents_it_lost_and_no_others() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("cut.sdb");
    let db = Database::open(&path).unwrap();
    for i in 0..40 {
        db.insert(doc! { "_id": format!("c/{i:02}"), "pad": "x".repeat(20_000) })
            .unwrap();
    }
    let mut scan = db.scan_prefix("c/");
    let first = scan.next().unwrap().unwrap();
    assert_eq!(first.0, "c/00");
    let len = std::fs::metadata(&path).unwrap().len();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    // Cut away the last quarter of the documents.
    if file.set_len(len - len / 4).is_err() {
        return;
    }
    let mut seen = 0;
    let mut failed = false;
    for item in scan {
        match item {
            Ok((id, d)) => {
                assert!(!failed, "{id} came back after a failure");
                assert_eq!(d.get_str("pad").unwrap().len(), 20_000);
                seen += 1;
            }
            Err(_) => failed = true,
        }
    }
    assert!(failed, "the lost documents did not fail");
    assert!(seen >= 1);
}
