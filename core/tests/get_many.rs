//! `Database::contains` and `Database::get_many`.

use bson::doc;
use segmentum::{Database, DbError, HEADER_SIZE};
use tempfile::tempdir;

#[test]
fn contains_looks_at_the_index_only() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("contains.sdb")).unwrap();
    assert!(!db.contains("a"));
    db.insert(doc! { "_id": "a" }).unwrap();
    assert!(db.contains("a"));
    assert!(!db.contains("ab"));
    assert!(!db.contains(""));
    db.delete("a").unwrap();
    assert!(!db.contains("a"));
}

#[test]
fn get_many_answers_in_the_order_asked_with_repeats_and_gaps() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("many.sdb")).unwrap();
    for i in 0..50 {
        db.insert(doc! { "_id": format!("k{i:02}"), "n": i })
            .unwrap();
    }
    db.update(doc! { "_id": "k10", "n": 1000 }).unwrap();

    let asked = ["k40", "nope", "k10", "k00", "k40", "k49", ""];
    let found = db.get_many(&asked).unwrap();
    assert_eq!(found.len(), asked.len());
    let numbers: Vec<Option<i32>> = found
        .iter()
        .map(|doc| doc.as_ref().map(|d| d.get_i32("n").unwrap()))
        .collect();
    assert_eq!(
        numbers,
        [
            Some(40),
            None,
            Some(1000),
            Some(0),
            Some(40),
            Some(49),
            None
        ]
    );

    // The raw reads give the same documents, as their stored bytes.
    let raw = db.get_many_raw(&asked).unwrap();
    for (doc, raw) in found.iter().zip(&raw) {
        assert_eq!(
            doc.as_ref(),
            raw.as_ref()
                .map(|raw| bson::Document::try_from(raw).unwrap())
                .as_ref()
        );
    }

    // Owned strings work as well as `&str`.
    let owned: Vec<String> = vec!["k01".into(), "k02".into()];
    assert_eq!(db.get_many(&owned).unwrap().len(), 2);
    assert!(db.get_many::<String>(&[]).unwrap().is_empty());
}

#[test]
fn get_many_fails_on_a_record_that_does_not_verify() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("damaged.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "good", "n": 1 }).unwrap();
    db.insert(doc! { "_id": "bad", "n": 2 }).unwrap();
    db.sync().unwrap();

    // Damage a byte inside the second record, behind the open database's back
    // (the index is in memory, so open does not notice).
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(3)
        .position(|w| w == b"bad")
        .expect("the key is in the file")
        + 10;
    assert!(at > HEADER_SIZE);
    bytes[at] ^= 0xFF;
    std::fs::write(&path, bytes).unwrap();

    assert!(db.get_many(&["good"]).is_ok());
    match db.get_many(&["good", "bad"]) {
        Err(DbError::CorruptedData { .. }) => {}
        other => panic!("expected CorruptedData, got {other:?}"),
    }
}
