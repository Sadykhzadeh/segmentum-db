//! An index on `_id` itself, and indexes whose keys and ids are very long.

use bson::{Bson, doc};
use segmentum::{Database, DbError, IndexSpec, WriteBatch};
use tempfile::tempdir;

fn ids(db: &Database, name: &str, value: &Bson) -> Vec<String> {
    db.find_by(name, value)
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect()
}

#[test]
fn an_index_on_the_id_follows_every_kind_of_write() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("id.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("by_id", IndexSpec::field("_id").unique())
        .unwrap();
    db.create_index("by_id_v", IndexSpec::fields(["_id", "v"]))
        .unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 1 }).unwrap();
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.insert(doc! { "_id": "c" }).unwrap();
    batch.update(doc! { "_id": "b", "v": 2 });
    db.commit(batch).unwrap();
    assert!(
        db.update_with("b", |d| {
            d.insert("v", 3);
        })
        .unwrap()
    );
    // The stored `_id` stays whatever the closure does to it.
    assert!(
        db.update_with("b", |d| {
            d.insert("_id", "zzz");
        })
        .unwrap()
    );
    assert_eq!(ids(&db, "by_id", &"a".into()), Vec::<String>::new());
    assert_eq!(ids(&db, "by_id", &"b".into()), ["b"]);
    assert_eq!(ids(&db, "by_id", &"zzz".into()), Vec::<String>::new());
    assert_eq!(db.count_index("by_id", ..).unwrap(), 2);
    let both: Vec<String> = db
        .find_by_values("by_id_v", &["b".into(), 3.into()])
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect();
    assert_eq!(both, ["b"]);
    assert_eq!(
        db.indexes().iter().map(|i| i.entries).collect::<Vec<_>>(),
        [2, 1]
    );
    assert!(db.delete_prefix("b").unwrap() == 1);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.ids(), ["c"]);
    assert_eq!(ids(&db, "by_id", &"c".into()), ["c"]);
    assert_eq!(db.count_index("by_id_v", ..).unwrap(), 0);
}

#[test]
fn very_long_keys_and_ids_work_through_writes_reopen_and_unique_checks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("long.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    db.create_index("by_s", IndexSpec::field("s").unique())
        .unwrap();
    db.create_index("by_t", IndexSpec::field("t").multikey())
        .unwrap();
    let long = |c: char, n: usize| c.to_string().repeat(n);
    let id1 = long('i', 250);
    let id2 = format!("{}2", long('i', 250));
    // Keys that share a very long prefix and differ in the last byte.
    let s1 = format!("{}1", long('s', 300_000));
    let s2 = format!("{}2", long('s', 300_000));
    db.insert(doc! { "_id": id1.as_str(), "s": s1.as_str(), "t": [s1.as_str(), s2.as_str()] })
        .unwrap();
    db.insert(doc! { "_id": id2.as_str(), "s": s2.as_str(), "t": [s2.as_str()] })
        .unwrap();
    assert!(matches!(
        db.insert(doc! { "_id": "x", "s": s1.as_str() }),
        Err(DbError::UniqueViolation { .. })
    ));
    assert_eq!(
        ids(&db, "by_s", &s1.as_str().into()),
        std::slice::from_ref(&id1)
    );
    assert_eq!(
        ids(&db, "by_t", &s2.as_str().into()),
        [id1.clone(), id2.clone()]
    );
    // Swap through a free value inside update_with, then reopen.
    assert!(
        db.update_with(&id1, |d| {
            d.insert("s", long('f', 10));
        })
        .unwrap()
    );
    db.insert(doc! { "_id": "x", "s": s1.as_str() }).unwrap();
    assert_eq!(ids(&db, "by_s", &s1.as_str().into()), ["x"]);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.open_report().indexes_built, 2);
    assert_eq!(ids(&db, "by_s", &s1.as_str().into()), ["x"]);
    assert_eq!(
        ids(&db, "by_s", &long('f', 10).into()),
        std::slice::from_ref(&id1)
    );
    assert_eq!(ids(&db, "by_t", &s2.as_str().into()), [id1, id2]);
    assert_eq!(db.count_index("by_s", ..).unwrap(), 3);
}
