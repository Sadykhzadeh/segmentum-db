//! A unique index that cannot be built (over documents written before it
//! existed) names the same document as the writes that would have met the clash
//! one document at a time.

mod common;

use bson::{Document, doc};
use common::Rng;
use segmentum::{Database, DbError, IndexSpec};
use tempfile::tempdir;

fn random_doc(rng: &mut Rng, n: usize) -> Document {
    let mut d = doc! { "_id": format!("d{n:03}") };
    if rng.below(8) != 0 {
        d.insert("a", rng.below(25) as i32);
    }
    if rng.below(4) != 0 {
        d.insert("b", i64::from(rng.below(3) as i32));
    }
    let len = rng.below(4);
    let tags: Vec<i32> = (0..len).map(|_| rng.below(40) as i32).collect();
    d.insert("t", tags);
    d
}

fn specs() -> Vec<IndexSpec> {
    vec![
        IndexSpec::field("a").unique(),
        IndexSpec::fields(["a", "b"]).unique(),
        IndexSpec::field("t").multikey().unique(),
    ]
}

#[test]
fn the_build_and_the_writes_one_at_a_time_name_the_same_document() {
    let mut checked = 0;
    for seed in 1..=40u64 {
        for spec in specs() {
            let mut rng = Rng::new(seed);
            let count = 3 + rng.below(30) as usize;
            let docs: Vec<Document> = (0..count).map(|n| random_doc(&mut rng, n)).collect();

            let dir = tempdir().unwrap();
            let plain = Database::open(dir.path().join("plain.sdb")).unwrap();
            plain.set_sync_on_write(false);
            for d in &docs {
                plain.insert(d.clone()).unwrap();
            }
            let built = plain.create_index("u", spec.clone());

            let live = Database::open(dir.path().join("live.sdb")).unwrap();
            live.set_sync_on_write(false);
            live.create_index("u", spec.clone()).unwrap();
            let mut met = None;
            for d in &docs {
                match live.insert(d.clone()) {
                    Ok(_) => {}
                    Err(DbError::UniqueViolation { id, .. }) => {
                        met = Some(id);
                        break;
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            match (built, met) {
                (Ok(()), None) => {}
                (Err(DbError::UniqueViolation { id, .. }), Some(holder)) => {
                    assert_eq!(id, holder, "seed {seed}, {spec:?}");
                    checked += 1;
                }
                (built, met) => panic!("seed {seed}, {spec:?}: {built:?} against {met:?}"),
            }
        }
    }
    assert!(checked > 20, "only {checked} clashes");
}

/// At open, with enough documents for the indexes to be built on several
/// threads, the error is the one a build on one thread gives: the first index
/// (by name) that has a clash, and in it the holder of the clash that the
/// second document completes first.
#[test]
fn a_build_at_open_over_many_documents_names_the_same_document_whatever_the_threads() {
    for clash_in_first in [true, false] {
        let dir = tempdir().unwrap();
        // The definitions of three indexes, made over an empty database.
        let small = dir.path().join("small.sdb");
        {
            let db = Database::open(&small).unwrap();
            db.create_index("ia", IndexSpec::field("a").unique())
                .unwrap();
            db.create_index("ib", IndexSpec::field("b").unique())
                .unwrap();
            db.create_index("ic", IndexSpec::field("c")).unwrap();
        }
        let big = dir.path().join("big.sdb");
        {
            let db = Database::open(&big).unwrap();
            db.set_sync_on_write(false);
            let mut batch = segmentum::WriteBatch::new();
            for n in 0..25_000i32 {
                let a = match n {
                    20_000 if clash_in_first => 5,
                    22_000 if clash_in_first => 7,
                    _ => n,
                };
                let b = match n {
                    24_000 => 100,
                    12_000 => 3,
                    _ => n,
                };
                batch
                    .insert(doc! { "_id": format!("d{n:06}"), "a": a, "b": b, "c": n % 10 })
                    .unwrap();
                if batch.len() == 1000 {
                    db.commit(std::mem::take(&mut batch)).unwrap();
                }
            }
            db.commit(batch).unwrap();
        }
        std::fs::copy(
            dir.path().join("small.sdb.secondary"),
            dir.path().join("big.sdb.secondary"),
        )
        .unwrap();
        let error = Database::open(&big).expect_err("the documents break a unique index");
        let DbError::InvalidIndex { name, reason } = error else {
            panic!("{error:?}");
        };
        let (want_name, want_id) = if clash_in_first {
            ("ia", "d000005")
        } else {
            ("ib", "d000003")
        };
        assert_eq!(name, want_name);
        assert!(reason.contains(&format!("'{want_id}'")), "{reason}");
    }
}
