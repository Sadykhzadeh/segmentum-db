//! Writers on several threads while another thread creates and drops indexes.
//! At the end of each round, when every thread has stopped, each index that
//! exists holds exactly the documents there are, however the creations,
//! drops and writes interleaved.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use bson::{Bson, Document, doc};
use common::Rng;
use segmentum::{Database, IndexSpec};
use tempfile::tempdir;

type Model = BTreeMap<String, Document>;

fn writer(db: &Database, thread_id: u64, seed: u64) -> Model {
    let mut rng = Rng::new(seed);
    let mut mine = Model::new();
    for _ in 0..300 {
        let id = format!("t{thread_id}-{}", rng.below(15));
        // The unique value is made from the id and a counter of the thread, so
        // two writers never want the same one.
        let doc = doc! {
            "_id": id.as_str(),
            "v": rng.below(6) as i32,
            "u": format!("{id}/{}", rng.below(1_000_000)),
            "tags": [rng.below(4) as i32, rng.below(4) as i32],
        };
        match rng.below(4) {
            0 => {
                db.delete(&id).unwrap();
                mine.remove(&id);
            }
            1 if mine.contains_key(&id) => {
                db.update(doc.clone()).unwrap();
                mine.insert(id, doc);
            }
            _ => {
                db.put(doc.clone()).unwrap();
                mine.insert(id, doc);
            }
        }
    }
    mine
}

fn ids(db: &Database, name: &str, values: &[Bson]) -> Vec<String> {
    db.find_by_values(name, values)
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect()
}

fn round(seed: u64) {
    let dir = tempdir().unwrap();
    let db = Arc::new(Database::open(dir.path().join("c.sdb")).unwrap());
    db.set_sync_on_write(false);
    db.create_index("by_v", IndexSpec::field("v")).unwrap();
    let specs = [
        ("by_u", IndexSpec::field("u").unique()),
        ("by_vu", IndexSpec::fields(["v", "u"])),
        ("by_tags", IndexSpec::field("tags").multikey()),
    ];
    let writers: Vec<_> = (0..3)
        .map(|t| {
            let db = Arc::clone(&db);
            thread::spawn(move || writer(&db, t, seed * 10 + t))
        })
        .collect();
    let indexer = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            let mut rng = Rng::new(seed);
            for _ in 0..40 {
                let (name, spec) = &specs[rng.below(specs.len() as u64) as usize];
                if rng.below(2) == 0 {
                    // Another round of the loop may have created it already.
                    let _ = db.create_index(name, spec.clone());
                } else {
                    db.drop_index(name).unwrap();
                }
            }
        })
    };
    let mut model = Model::new();
    for w in writers {
        model.extend(w.join().unwrap());
    }
    indexer.join().unwrap();

    assert_eq!(db.count(), model.len());
    let by_v = ids(&db, "by_v", &[]);
    let mut want: Vec<(i32, &String)> = model
        .iter()
        .map(|(id, d)| (d.get_i32("v").unwrap(), id))
        .collect();
    want.sort();
    assert_eq!(
        by_v,
        want.iter().map(|(_, id)| (*id).clone()).collect::<Vec<_>>()
    );
    for info in db.indexes() {
        let found = ids(&db, &info.name, &[]);
        match info.name.as_str() {
            "by_v" => {}
            "by_u" | "by_vu" => {
                assert_eq!(found.len(), model.len(), "{}", info.name);
                assert_eq!(info.entries, model.len());
                let mut sorted = found.clone();
                sorted.sort();
                sorted.dedup();
                assert_eq!(sorted.len(), model.len());
            }
            "by_tags" => {
                let mut entries = 0;
                for d in model.values() {
                    let mut tags: Vec<i32> = d
                        .get_array("tags")
                        .unwrap()
                        .iter()
                        .map(|t| t.as_i32().unwrap())
                        .collect();
                    tags.sort();
                    tags.dedup();
                    entries += tags.len();
                }
                assert_eq!(found.len(), entries);
                assert_eq!(info.entries, entries);
                for tag in 0..4 {
                    let has: Vec<&String> = model
                        .iter()
                        .filter(|(_, d)| {
                            d.get_array("tags")
                                .unwrap()
                                .iter()
                                .any(|t| t.as_i32() == Some(tag))
                        })
                        .map(|(id, _)| id)
                        .collect();
                    let mut got = db.ids_by("by_tags", &Bson::Int32(tag)).unwrap();
                    got.sort();
                    assert_eq!(got.iter().collect::<Vec<_>>(), has, "tag {tag}");
                }
            }
            other => panic!("{other}"),
        }
    }
    // Reopened, the indexes that were left are built from the documents alone.
    let names: Vec<String> = db.indexes().into_iter().map(|i| i.name).collect();
    let before: Vec<(String, usize)> = db
        .indexes()
        .into_iter()
        .map(|i| (i.name, i.entries))
        .collect();
    let path = dir.path().join("c.sdb");
    drop(db);
    let db = Database::open(&path).unwrap();
    let after: Vec<(String, usize)> = db
        .indexes()
        .into_iter()
        .map(|i| (i.name, i.entries))
        .collect();
    assert_eq!(before, after, "{names:?}");
}

#[test]
fn indexes_hold_exactly_the_documents_after_writers_and_index_changes_race() {
    for seed in 1..=6 {
        round(seed);
    }
}
