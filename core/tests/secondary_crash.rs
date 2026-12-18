//! A log cut at any byte, opened with the definitions of its indexes beside it
//! (and with a snapshot of the full log beside it too): the indexes are built from
//! what recovery kept, and answer what filtering those documents answers.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use bson::{Bson, Document, doc};
use segmentum::{Database, IndexSpec, Result, WriteBatch};
use tempfile::tempdir;

type State = BTreeMap<String, Document>;

fn state_of(db: &Database) -> State {
    db.scan_prefix("")
        .map(|item| item.unwrap())
        .collect::<State>()
}

/// The log of the test and, after each commit, its length and the documents.
fn build_log(path: &Path) -> Vec<(u64, State)> {
    let db = Database::open(path).unwrap();
    db.create_index("u", IndexSpec::field("v").unique())
        .unwrap();
    db.create_index("vk", IndexSpec::fields(["v", "k"]))
        .unwrap();
    db.create_index("t", IndexSpec::field("tags").multikey())
        .unwrap();
    let mut points = vec![(db.info().unwrap().file_size_bytes, State::new())];
    let mut mark = |db: &Database| {
        points.push((db.info().unwrap().file_size_bytes, state_of(db)));
    };
    db.insert(doc! { "_id": "a", "v": 1, "k": "x", "tags": ["p", "q"] })
        .unwrap();
    mark(&db);
    db.insert(doc! { "_id": "b", "v": 2, "k": "y", "tags": ["q"] })
        .unwrap();
    mark(&db);
    // Moves a value to another document in one frame: a cut must not keep half.
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch
        .insert(doc! { "_id": "c", "v": 1, "k": "z", "tags": ["r", "p"] })
        .unwrap();
    db.commit(batch).unwrap();
    mark(&db);
    db.update(doc! { "_id": "b", "v": 5, "k": "y", "tags": ["s"] })
        .unwrap();
    mark(&db);
    assert!(db.delete("c").unwrap());
    mark(&db);
    db.insert(doc! { "_id": "a", "v": 1, "tags": ["p", "p"] })
        .unwrap();
    mark(&db);
    db.checkpoint().unwrap();
    points
}

fn expected_ids(state: &State, f: impl Fn(&Document) -> Vec<Bson>) -> Vec<String> {
    let mut found: Vec<(i32, String)> = Vec::new();
    for (id, doc) in state {
        for key in f(doc) {
            let Bson::Int32(n) = key else {
                panic!("{key:?}")
            };
            found.push((n, id.clone()));
        }
    }
    found.sort();
    found.into_iter().map(|(_, id)| id).collect()
}

fn check(db: &Database, state: &State, what: &str) {
    let ids = |name: &str| -> Result<Vec<String>> {
        db.find_by_values(name, &[])?
            .map(|item| item.map(|(id, _)| id))
            .collect()
    };
    let by_v = |d: &Document| d.get("v").cloned().into_iter().collect::<Vec<_>>();
    assert_eq!(ids("u").unwrap(), expected_ids(state, by_v), "{what}: u");
    let vk = |d: &Document| match (d.get("v"), d.get("k")) {
        (Some(Bson::Int32(v)), Some(_)) => vec![Bson::Int32(*v)],
        _ => Vec::new(),
    };
    let got = ids("vk").unwrap();
    assert_eq!(got.len(), expected_ids(state, vk).len(), "{what}: vk");
    for id in &got {
        assert!(state[id].contains_key("k"), "{what}: vk holds {id}");
    }
    let mut want: Vec<String> = Vec::new();
    for tag in ["p", "q", "r", "s"] {
        for (id, doc) in state {
            if doc
                .get_array("tags")
                .is_ok_and(|a| a.iter().any(|t| t == &Bson::from(tag)))
            {
                want.push(id.clone());
            }
        }
    }
    let mut got: Vec<String> = Vec::new();
    for tag in ["p", "q", "r", "s"] {
        got.extend(db.ids_by("t", &Bson::from(tag)).unwrap());
    }
    assert_eq!(got, want, "{what}: t");
    // A value that a recovered document holds is taken; one that it does not is free.
    for v in 1..=5 {
        let held = state
            .values()
            .find(|d| d.get_i32("v").is_ok_and(|n| n == v));
        let result = db.insert(doc! { "_id": "probe", "v": v });
        assert_eq!(result.is_err(), held.is_some(), "{what}: unique {v}");
        if result.is_ok() {
            assert!(db.delete("probe").unwrap());
        }
    }
}

#[test]
fn indexes_follow_whatever_recovery_keeps_of_a_cut_log() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.sdb");
    let points = build_log(&src);
    let bytes = fs::read(&src).unwrap();
    let definitions = fs::read(dir.path().join("src.sdb.secondary")).unwrap();
    let snapshot = fs::read(dir.path().join("src.sdb.index")).ok();

    for with_snapshot in [false, true] {
        for cut in 0..=bytes.len() {
            let path = dir.path().join(format!("cut-{cut}-{with_snapshot}.sdb"));
            fs::write(&path, &bytes[..cut]).unwrap();
            fs::write(
                dir.path()
                    .join(format!("cut-{cut}-{with_snapshot}.sdb.secondary")),
                &definitions,
            )
            .unwrap();
            if let (true, Some(snapshot)) = (with_snapshot, &snapshot) {
                fs::write(
                    dir.path()
                        .join(format!("cut-{cut}-{with_snapshot}.sdb.index")),
                    snapshot,
                )
                .unwrap();
            }
            let db = match Database::open(&path) {
                Ok(db) => db,
                // A cut inside the header is not a database at all.
                Err(_) if cut < segmentum::HEADER_SIZE => continue,
                Err(e) => panic!("cut {cut} (snapshot {with_snapshot}): {e}"),
            };
            db.set_sync_on_write(false);
            let what = format!("cut {cut} (snapshot {with_snapshot})");
            let expected = points
                .iter()
                .rfind(|(len, _)| *len <= cut as u64)
                .map(|(_, state)| state.clone())
                .unwrap_or_default();
            assert_eq!(state_of(&db), expected, "{what}: documents");
            check(&db, &expected, &what);
            drop(db);
            // And again after the probes have been written and the log reopened.
            let db = Database::open(&path).unwrap();
            db.set_sync_on_write(false);
            check(&db, &expected, &format!("{what}, reopened"));
        }
    }
}
