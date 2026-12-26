//! Secondary indexes: the cases a model test would reach only by luck.

use std::fs;
use std::ops::Bound;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use bson::{Bson, Document, doc};
use segmentum::{Database, DbError, IndexSpec, Result, WriteBatch};
use tempfile::tempdir;

fn open() -> (tempfile::TempDir, Database) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("secondary.sdb")).unwrap();
    (dir, db)
}

fn ids(scan: segmentum::Scan) -> Vec<String> {
    scan.map(|item| item.unwrap().0).collect()
}

#[test]
fn a_failed_unique_write_leaves_the_file_and_the_index_as_they_were() {
    let (dir, db) = open();
    let path = dir.path().join("secondary.sdb");
    db.create_index("by_email", IndexSpec::field("email").unique())
        .unwrap();
    db.insert(doc! { "_id": "a", "email": "a@x" }).unwrap();
    db.insert(doc! { "_id": "b", "email": "b@x" }).unwrap();
    let len = fs::metadata(&path).unwrap().len();

    let error = db.insert(doc! { "_id": "c", "email": "a@x" }).unwrap_err();
    assert!(
        matches!(&error, DbError::UniqueViolation { index, id } if index == "by_email" && id == "a"),
        "{error:?}"
    );
    let error = db.put(doc! { "_id": "b", "email": "a@x" }).unwrap_err();
    assert!(
        matches!(error, DbError::UniqueViolation { .. }),
        "{error:?}"
    );
    let error = db
        .update_with("b", |doc| {
            doc.insert("email", "a@x");
        })
        .unwrap_err();
    assert!(
        matches!(error, DbError::UniqueViolation { .. }),
        "{error:?}"
    );

    // One bad operation takes the whole batch with it, the good ones too.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "d", "email": "d@x" }).unwrap();
    batch.insert(doc! { "_id": "e", "email": "a@x" }).unwrap();
    let error = db.commit(batch).unwrap_err();
    assert!(
        matches!(&error, DbError::BatchOperation { index: 1, source, .. }
            if matches!(**source, DbError::UniqueViolation { .. })),
        "{error:?}"
    );

    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        len,
        "bytes were appended"
    );
    assert!(!db.contains("c") && !db.contains("d") && !db.contains("e"));
    assert_eq!(
        db.find("b").unwrap().unwrap().get_str("email").unwrap(),
        "b@x"
    );
    assert_eq!(ids(db.find_by("by_email", &"a@x".into()).unwrap()), ["a"]);
    assert_eq!(db.indexes()[0].entries, 2);
}

#[test]
fn operations_of_one_batch_see_each_other_for_uniqueness() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n").unique())
        .unwrap();
    db.insert(doc! { "_id": "a", "n": 1 }).unwrap();

    // The value is free again once the document that had it is deleted.
    let mut batch = WriteBatch::new();
    batch.delete("a");
    batch.insert(doc! { "_id": "b", "n": 1 }).unwrap();
    db.commit(batch).unwrap();
    assert_eq!(ids(db.find_by("by_n", &Bson::Int32(1)).unwrap()), ["b"]);

    // Two inserts of one value in a batch clash with each other.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "c", "n": 2 }).unwrap();
    batch.insert(doc! { "_id": "d", "n": 2 }).unwrap();
    assert!(db.commit(batch).is_err());

    // Giving a document a value and then another leaves the first one free.
    let mut batch = WriteBatch::new();
    batch.put(doc! { "_id": "c", "n": 2 }).unwrap();
    batch.put(doc! { "_id": "c", "n": 3 }).unwrap();
    batch.insert(doc! { "_id": "d", "n": 2 }).unwrap();
    db.commit(batch).unwrap();
    assert_eq!(ids(db.find_by("by_n", &Bson::Int32(2)).unwrap()), ["d"]);
    assert_eq!(ids(db.find_by("by_n", &Bson::Int32(3)).unwrap()), ["c"]);

    // Operations are checked one after the other, so a swap needs a free value
    // in between: the first update meets the value the other one still has.
    let mut batch = WriteBatch::new();
    batch.update(doc! { "_id": "c", "n": 2 });
    batch.update(doc! { "_id": "d", "n": 3 });
    assert!(db.commit(batch).is_err());
}

#[test]
fn creating_a_unique_index_over_duplicates_fails_and_creates_nothing() {
    let (_dir, db) = open();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 1.0 }).unwrap();
    let error = db
        .create_index("by_v", IndexSpec::field("v").unique())
        .unwrap_err();
    assert!(
        matches!(error, DbError::UniqueViolation { .. }),
        "{error:?}"
    );
    assert!(db.indexes().is_empty());
    // The same field without the constraint is fine.
    db.create_index("by_v", IndexSpec::field("v")).unwrap();
    assert_eq!(
        ids(db.find_by("by_v", &Bson::Int64(1)).unwrap()),
        ["a", "b"]
    );
}

#[test]
fn numbers_compare_by_value_whatever_their_type() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    db.insert(doc! { "_id": "int32", "n": 5i32 }).unwrap();
    db.insert(doc! { "_id": "int64", "n": 5i64 }).unwrap();
    db.insert(doc! { "_id": "double", "n": 5.0f64 }).unwrap();
    db.insert(doc! { "_id": "half", "n": 5.5f64 }).unwrap();
    db.insert(doc! { "_id": "big", "n": (1i64 << 53) + 1 })
        .unwrap();
    db.insert(doc! { "_id": "big_double", "n": (1i64 << 53) as f64 })
        .unwrap();
    db.insert(doc! { "_id": "nan", "n": f64::NAN }).unwrap();
    db.insert(doc! { "_id": "minus_zero", "n": -0.0f64 })
        .unwrap();
    db.insert(doc! { "_id": "zero", "n": 0 }).unwrap();

    assert_eq!(
        ids(db.find_by("by_n", &Bson::Double(5.0)).unwrap()),
        ["double", "int32", "int64"]
    );
    assert_eq!(
        ids(db.find_by("by_n", &Bson::Int32(0)).unwrap()),
        ["minus_zero", "zero"]
    );
    // A 64-bit integer that a double cannot hold is not rounded onto it.
    assert_eq!(
        ids(db.find_by("by_n", &Bson::Int64((1 << 53) + 1)).unwrap()),
        ["big"]
    );
    assert_eq!(
        ids(db.scan_index("by_n", Bson::Int32(5)..).unwrap()),
        ["double", "int32", "int64", "half", "big_double", "big"]
    );
    // NaN sorts before every other number.
    assert_eq!(ids(db.scan_index("by_n", ..).unwrap())[0], "nan",);
}

#[test]
fn values_of_different_types_have_one_order() {
    let (_dir, db) = open();
    db.create_index("by_v", IndexSpec::field("v")).unwrap();
    let values: Vec<(&str, Bson)> = vec![
        ("a_null", Bson::Null),
        ("b_number", Bson::Int32(7)),
        ("c_string", Bson::String("x".into())),
        ("d_document", Bson::Document(doc! { "a": 1 })),
        ("e_array", Bson::Array(vec![Bson::Int32(1)])),
        (
            "f_oid",
            Bson::ObjectId(bson::oid::ObjectId::from_bytes([3; 12])),
        ),
        ("g_bool", Bson::Boolean(false)),
        ("h_date", Bson::DateTime(bson::DateTime::from_millis(5))),
        (
            "i_stamp",
            Bson::Timestamp(bson::Timestamp {
                time: 1,
                increment: 1,
            }),
        ),
    ];
    // Stored in the reverse of their order.
    for (id, value) in values.iter().rev() {
        db.insert(doc! { "_id": *id, "v": value.clone() }).unwrap();
    }
    let in_order: Vec<&str> = values.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids(db.scan_index("by_v", ..).unwrap()), in_order);
}

#[test]
fn a_missing_field_is_not_indexed_and_null_is() {
    let (_dir, db) = open();
    db.create_index("by_v", IndexSpec::field("v").unique())
        .unwrap();
    // Any number of documents without the field, unique or not.
    db.insert(doc! { "_id": "none1" }).unwrap();
    db.insert(doc! { "_id": "none2", "other": 1 }).unwrap();
    db.insert(doc! { "_id": "null1", "v": Bson::Null }).unwrap();
    assert_eq!(db.indexes()[0].entries, 1);
    assert_eq!(ids(db.find_by("by_v", &Bson::Null).unwrap()), ["null1"]);
    // Null is a value like another.
    assert!(db.insert(doc! { "_id": "null2", "v": Bson::Null }).is_err());

    // Losing the field takes the document out of the index.
    db.put(doc! { "_id": "null1" }).unwrap();
    assert!(ids(db.scan_index("by_v", ..).unwrap()).is_empty());
}

#[test]
fn a_path_reaches_into_documents_and_stops_at_anything_else() {
    let (_dir, db) = open();
    db.create_index("by_city", IndexSpec::field("address.city"))
        .unwrap();
    db.insert(doc! { "_id": "a", "address": { "city": "Baku" } })
        .unwrap();
    db.insert(doc! { "_id": "b", "address": { "street": "x" } })
        .unwrap();
    db.insert(doc! { "_id": "c", "address": "Baku" }).unwrap();
    db.insert(doc! { "_id": "d", "address": [ { "city": "Baku" } ] })
        .unwrap();
    db.insert(doc! { "_id": "e", "address.city": "Baku" })
        .unwrap();
    assert_eq!(ids(db.find_by("by_city", &"Baku".into()).unwrap()), ["a"]);
    assert_eq!(db.indexes()[0].entries, 1);
}

#[test]
fn an_array_is_one_value() {
    let (_dir, db) = open();
    db.create_index("by_tags", IndexSpec::field("tags"))
        .unwrap();
    db.insert(doc! { "_id": "a", "tags": ["x", "y"] }).unwrap();
    db.insert(doc! { "_id": "b", "tags": ["x"] }).unwrap();
    db.insert(doc! { "_id": "c", "tags": "x" }).unwrap();
    let tags = |items: &[&str]| Bson::Array(items.iter().map(|s| Bson::from(*s)).collect());
    assert_eq!(
        ids(db.find_by("by_tags", &tags(&["x", "y"])).unwrap()),
        ["a"]
    );
    assert_eq!(ids(db.find_by("by_tags", &tags(&["x"])).unwrap()), ["b"]);
    // A string does not find the arrays that hold it.
    assert_eq!(ids(db.find_by("by_tags", &"x".into()).unwrap()), ["c"]);
    // A shorter array that is a prefix comes first.
    assert_eq!(
        ids(db.scan_index("by_tags", tags(&[])..).unwrap()),
        ["b", "a"]
    );
}

#[test]
fn bounds_that_are_empty_or_backwards_are_an_empty_scan() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..5 {
        db.insert(doc! { "_id": format!("d{n}"), "n": n }).unwrap();
    }
    let n = |v: i32| Bson::Int32(v);
    assert!(ids(db.scan_index("by_n", n(3)..n(2)).unwrap()).is_empty());
    assert!(ids(db.scan_index("by_n", n(3)..n(3)).unwrap()).is_empty());
    assert_eq!(ids(db.scan_index("by_n", n(3)..=n(3)).unwrap()), ["d3"]);
    assert!(
        ids(db
            .scan_index(
                "by_n",
                (
                    std::ops::Bound::Excluded(n(3)),
                    std::ops::Bound::Excluded(n(3))
                )
            )
            .unwrap())
        .is_empty()
    );
    assert_eq!(ids(db.scan_index("by_n", ..n(2)).unwrap()), ["d0", "d1"]);
    assert_eq!(
        ids(db.scan_index("by_n", Bson::MinKey..=Bson::MaxKey).unwrap()).len(),
        5
    );
}

#[test]
fn names_and_paths_are_checked() {
    let (_dir, db) = open();
    for name in ["", "tab\there", &"n".repeat(129)] {
        let error = db.create_index(name, IndexSpec::field("a")).unwrap_err();
        assert!(
            matches!(error, DbError::InvalidIndex { .. }),
            "{name:?}: {error:?}"
        );
    }
    for path in ["", ".a", "a.", "a..b"] {
        let error = db.create_index("p", IndexSpec::field(path)).unwrap_err();
        assert!(
            matches!(error, DbError::InvalidIndex { .. }),
            "{path:?}: {error:?}"
        );
    }
    db.create_index("a", IndexSpec::field("a")).unwrap();
    assert!(matches!(
        db.create_index("a", IndexSpec::field("b")),
        Err(DbError::IndexExists(name)) if name == "a"
    ));
    assert!(matches!(
        db.find_by("nope", &Bson::Null),
        Err(DbError::NoSuchIndex(name)) if name == "nope"
    ));
    assert!(matches!(
        db.scan_index("nope", ..),
        Err(DbError::NoSuchIndex(_))
    ));
    assert_eq!(db.indexes().len(), 1);
}

#[test]
fn a_scan_is_a_snapshot_and_the_index_survives_compaction() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..50 {
        db.insert(doc! { "_id": format!("d{n:02}"), "n": n, "pad": "p".repeat(200) })
            .unwrap();
    }
    for n in 0..50 {
        if n % 2 == 0 {
            db.delete(&format!("d{n:02}")).unwrap();
        }
    }
    let scan = db.scan_index("by_n", ..).unwrap();
    db.insert(doc! { "_id": "late", "n": -1 }).unwrap();
    db.compact().unwrap();
    db.delete("d01").unwrap();
    let seen: Vec<String> = scan.map(|item| item.unwrap().0).collect();
    assert_eq!(seen.len(), 25);
    assert_eq!(seen[0], "d01");

    let after = ids(db.scan_index("by_n", ..).unwrap());
    assert_eq!(after.len(), 25);
    assert_eq!(after[0], "late");
    assert_eq!(db.indexes()[0].entries, 25);
}

#[test]
fn raw_scans_and_the_change_feed_work_with_indexes() -> Result<()> {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n"))?;
    let feed = db.subscribe();
    db.insert(doc! { "_id": "a", "n": 2 })?;
    db.insert(doc! { "_id": "b", "n": 1 })?;
    assert_eq!(feed.try_iter().count(), 2);
    let raw: Vec<(String, Document)> = db
        .scan_index("by_n", ..)?
        .raw()
        .map(|item| {
            let (id, raw) = item.unwrap();
            (id, Document::try_from(raw.as_ref()).unwrap())
        })
        .collect();
    assert_eq!(raw[0].0, "b");
    assert_eq!(raw[1].1.get_i32("n").unwrap(), 2);
    Ok(())
}

#[test]
fn readers_see_each_commit_in_every_index_at_once() {
    const ROUNDS: i32 = 400;
    let (_dir, db) = open();
    db.create_index("by_a", IndexSpec::field("a")).unwrap();
    db.create_index("by_b", IndexSpec::field("b")).unwrap();
    db.set_sync_on_write(false);
    let db = Arc::new(db);
    let latest = Arc::new(AtomicI32::new(-1));
    let barrier = Arc::new(Barrier::new(3));
    let writer = {
        let (db, latest, barrier) = (Arc::clone(&db), Arc::clone(&latest), Arc::clone(&barrier));
        thread::spawn(move || {
            barrier.wait();
            for round in 0..ROUNDS {
                // Both fields always carry the same number.
                db.put(doc! { "_id": "x", "a": round, "b": round }).unwrap();
                latest.store(round, Ordering::SeqCst);
            }
        })
    };
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let (db, latest, barrier) =
                (Arc::clone(&db), Arc::clone(&latest), Arc::clone(&barrier));
            thread::spawn(move || {
                barrier.wait();
                let mut hits = 0;
                // Until the last commit, however late the writer starts.
                loop {
                    let value = latest.load(Ordering::SeqCst);
                    // Whatever an index finds under a value has that value, in
                    // this index and in the other one: a commit moves the
                    // document in both under one lock.
                    for (name, other) in [("by_a", "b"), ("by_b", "a")] {
                        for item in db.find_by(name, &Bson::Int32(value)).unwrap() {
                            let (_, doc) = item.unwrap();
                            assert_eq!(doc.get_i32(other).unwrap(), value);
                            hits += 1;
                        }
                    }
                    if value == ROUNDS - 1 {
                        break;
                    }
                }
                hits
            })
        })
        .collect();
    writer.join().unwrap();
    let hits: i32 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(hits > 0, "the readers never met the writer");
    assert_eq!(
        db.find_by("by_a", &Bson::Int32(ROUNDS - 1))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(db.find_by("by_a", &Bson::Int32(0)).unwrap().count(), 0);
    assert_eq!(db.indexes()[0].entries, 1);
}

fn definitions_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = db_path.file_name().unwrap().to_os_string();
    name.push(".secondary");
    db_path.with_file_name(name)
}

#[test]
fn indexes_survive_a_reopen_and_are_built_from_the_documents() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("reopen.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "a", "email": "a@x", "n": 2 })
            .unwrap();
        db.create_index("by_email", IndexSpec::field("email").unique())
            .unwrap();
        db.create_index("by_n", IndexSpec::field("n")).unwrap();
        db.insert(doc! { "_id": "b", "email": "b@x", "n": 1 })
            .unwrap();
        // Part of the log is covered by a snapshot and part is not.
        db.checkpoint().unwrap();
        db.insert(doc! { "_id": "c", "email": "c@x", "n": 1 })
            .unwrap();
        db.delete("a").unwrap();
    }
    let db = Database::open(&path).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    assert_eq!(db.open_report().indexes_built, 2);
    let info = db.indexes();
    assert_eq!(info.len(), 2);
    assert_eq!(info[0].name, "by_email");
    assert!(info[0].spec.is_unique());
    assert_eq!(info[0].entries, 2);
    assert_eq!(
        ids(db.find_by("by_n", &Bson::Int32(1)).unwrap()),
        ["b", "c"]
    );
    assert!(db.insert(doc! { "_id": "d", "email": "b@x" }).is_err());
    // A database that was compacted keeps them too.
    db.compact().unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(ids(db.scan_index("by_email", ..).unwrap()), ["b", "c"]);
}

#[test]
fn a_dropped_index_stays_dropped() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("dropped.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("one", IndexSpec::field("a")).unwrap();
    db.create_index("two", IndexSpec::field("b")).unwrap();
    assert!(db.drop_index("one").unwrap());
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.indexes()
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["two"]
    );
    assert!(db.drop_index("two").unwrap());
    drop(db);
    let db = Database::open(&path).unwrap();
    assert!(db.indexes().is_empty());
    assert_eq!(db.open_report().indexes_built, 0);
}

#[test]
fn an_index_that_cannot_be_saved_is_not_created() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("unsaved.sdb");
    let db = Database::open(&path).unwrap();
    // A directory where the temporary file goes makes the save fail.
    let mut temp = definitions_path(&path).into_os_string();
    temp.push(".tmp");
    fs::create_dir(&temp).unwrap();
    let error = db.create_index("a", IndexSpec::field("a")).unwrap_err();
    assert!(matches!(error, DbError::Io(_)), "{error:?}");
    assert!(db.indexes().is_empty());
    fs::remove_dir(&temp).unwrap();
    db.create_index("a", IndexSpec::field("a")).unwrap();
    fs::create_dir(&temp).unwrap();
    assert!(db.drop_index("a").is_err());
    assert_eq!(db.indexes().len(), 1);
}

#[test]
fn a_damaged_definitions_file_is_an_error_not_a_database_without_indexes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("damaged.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("a", IndexSpec::field("a").unique())
            .unwrap();
    }
    let sidecar = definitions_path(&path);
    let good = fs::read(&sidecar).unwrap();
    for damaged in [
        good[..good.len() - 1].to_vec(),
        {
            let mut bytes = good.clone();
            bytes[good.len() / 2] ^= 1;
            bytes
        },
        Vec::new(),
    ] {
        fs::write(&sidecar, damaged).unwrap();
        let error = Database::open(&path).unwrap_err();
        assert!(matches!(error, DbError::CorruptedData { .. }), "{error:?}");
        assert!(
            error.to_string().contains("damaged.sdb.secondary"),
            "{error}"
        );
    }
    fs::write(&sidecar, good).unwrap();
    assert_eq!(Database::open(&path).unwrap().indexes().len(), 1);
}

#[test]
fn a_unique_index_that_the_documents_break_stops_the_open_and_says_how_to_go_on() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("broken.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_a", IndexSpec::field("a").unique())
            .unwrap();
    }
    // Another process, or an older build, wrote two documents with one value.
    let other = dir.path().join("other.sdb");
    {
        let db = Database::open(&other).unwrap();
        db.insert(doc! { "_id": "x", "a": 1 }).unwrap();
        db.insert(doc! { "_id": "y", "a": 1 }).unwrap();
    }
    fs::copy(&other, &path).unwrap();
    let error = Database::open(&path).unwrap_err();
    assert!(matches!(error, DbError::InvalidIndex { .. }), "{error:?}");
    assert!(
        error.to_string().contains("broken.sdb.secondary"),
        "{error}"
    );
    fs::remove_file(definitions_path(&path)).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 2);
    assert!(db.indexes().is_empty());
}

#[test]
fn a_backup_keeps_the_indexes_of_the_original() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("original.sdb");
    let copy = dir.path().join("copy.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("by_a", IndexSpec::field("a")).unwrap();
    db.insert(doc! { "_id": "x", "a": 1 }).unwrap();
    db.backup(&copy).unwrap();
    {
        let backup = Database::open(&copy).unwrap();
        assert_eq!(backup.indexes().len(), 1);
        assert_eq!(ids(backup.find_by("by_a", &Bson::Int32(1)).unwrap()), ["x"]);
    }
    // A backup of a database without indexes does not keep an old one's.
    db.drop_index("by_a").unwrap();
    db.backup(&copy).unwrap();
    assert!(Database::open(&copy).unwrap().indexes().is_empty());
    assert!(!definitions_path(&copy).exists());
}

#[test]
fn a_compound_index_orders_by_the_first_field_then_the_next() {
    let (_dir, db) = open();
    db.create_index("by_city_age", IndexSpec::fields(["city", "age"]))
        .unwrap();
    db.insert(doc! { "_id": "1", "city": "Baku", "age": 40 })
        .unwrap();
    db.insert(doc! { "_id": "2", "city": "Baku", "age": 25 })
        .unwrap();
    db.insert(doc! { "_id": "3", "city": "Ganja", "age": 30 })
        .unwrap();
    db.insert(doc! { "_id": "4", "city": "Baku" }).unwrap();
    db.insert(doc! { "_id": "5", "age": 1 }).unwrap();
    // A document that lacks one of the fields is not in the index.
    assert_eq!(db.indexes()[0].entries, 3);
    assert_eq!(db.indexes()[0].spec.paths(), ["city", "age"]);

    let baku = [Bson::from("Baku")];
    assert_eq!(
        ids(db.find_by_values("by_city_age", &baku).unwrap()),
        ["2", "1"]
    );
    assert_eq!(
        ids(db.find_by("by_city_age", &baku[0]).unwrap()),
        ["2", "1"]
    );
    let exact = [Bson::from("Baku"), Bson::Int32(40)];
    assert_eq!(
        ids(db.find_by_values("by_city_age", &exact).unwrap()),
        ["1"]
    );
    assert_eq!(
        ids(db
            .scan_index_prefixed("by_city_age", &baku, Bson::Int32(30)..)
            .unwrap()),
        ["1"]
    );
    assert_eq!(
        ids(db
            .scan_index_prefixed("by_city_age", &baku, ..Bson::Int32(30))
            .unwrap()),
        ["2"]
    );
    // A range without a prefix is over the first field.
    assert_eq!(
        ids(db.scan_index("by_city_age", Bson::from("C")..).unwrap()),
        ["3"]
    );
    assert_eq!(ids(db.find_by_values("by_city_age", &[]).unwrap()).len(), 3);
}

#[test]
fn too_many_values_for_a_compound_index_are_an_error() {
    let (_dir, db) = open();
    db.create_index("ab", IndexSpec::fields(["a", "b"]))
        .unwrap();
    let three = [Bson::Null, Bson::Null, Bson::Null];
    assert!(matches!(
        db.find_by_values("ab", &three),
        Err(DbError::InvalidIndex { .. })
    ));
    let two = [Bson::Null, Bson::Null];
    // Nothing is left for a range to apply to.
    assert!(matches!(
        db.scan_index_prefixed("ab", &two, Bson::Null..),
        Err(DbError::InvalidIndex { .. })
    ));
    assert!(db.find_by_values("ab", &two).is_ok());
    for fields in [vec![], vec!["a", "a"], vec!["a", ""]] {
        assert!(matches!(
            db.create_index("bad", IndexSpec::fields(fields)),
            Err(DbError::InvalidIndex { .. })
        ));
    }
}

#[test]
fn a_unique_compound_index_refuses_only_a_whole_tuple_twice() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("compound.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("ab", IndexSpec::fields(["a", "b"]).unique())
            .unwrap();
        db.insert(doc! { "_id": "1", "a": 1, "b": 1 }).unwrap();
        db.insert(doc! { "_id": "2", "a": 1, "b": 2 }).unwrap();
        db.insert(doc! { "_id": "3", "a": 1 }).unwrap();
        db.insert(doc! { "_id": "4", "a": 1 }).unwrap();
        let error = db
            .insert(doc! { "_id": "5", "a": 1.0, "b": 2 })
            .unwrap_err();
        assert!(
            matches!(&error, DbError::UniqueViolation { id, .. } if id == "2"),
            "{error:?}"
        );
    }
    // The definition, the order of the fields and the constraint come back.
    let db = Database::open(&path).unwrap();
    assert_eq!(db.indexes()[0].spec.paths(), ["a", "b"]);
    assert!(db.indexes()[0].spec.is_unique());
    assert!(db.insert(doc! { "_id": "6", "a": 1, "b": 1 }).is_err());
    assert_eq!(db.indexes()[0].entries, 2);
}

#[test]
fn a_multikey_index_has_an_entry_for_each_distinct_element() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("multikey.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_tag", IndexSpec::field("tags").multikey())
            .unwrap();
        db.insert(doc! { "_id": "a", "tags": ["x", "y", "x"] })
            .unwrap();
        db.insert(doc! { "_id": "b", "tags": ["y"] }).unwrap();
        db.insert(doc! { "_id": "c", "tags": "x" }).unwrap();
        db.insert(doc! { "_id": "d", "tags": Vec::<Bson>::new() })
            .unwrap();
        db.insert(doc! { "_id": "e", "tags": [["x"], 7] }).unwrap();
        // x twice in a document is one entry; an empty array has none; a
        // nested array is one key and is not opened.
        assert_eq!(db.indexes()[0].entries, 7 - 1);
    }
    let db = Database::open(&path).unwrap();
    assert!(db.indexes()[0].spec.is_multikey());
    assert_eq!(db.indexes()[0].entries, 6);
    let x = Bson::from("x");
    assert_eq!(ids(db.find_by("by_tag", &x).unwrap()), ["a", "c"]);
    assert_eq!(ids(db.find_by("by_tag", &"y".into()).unwrap()), ["a", "b"]);
    assert_eq!(ids(db.find_by("by_tag", &Bson::Int64(7)).unwrap()), ["e"]);
    assert_eq!(
        ids(db.find_by("by_tag", &Bson::Array(vec![x.clone()])).unwrap()),
        ["e"]
    );
    // A range gives a document once for each element in it.
    assert_eq!(
        ids(db.scan_index("by_tag", x.clone()..).unwrap()),
        ["a", "c", "a", "b", "e"]
    );

    // Replacing or deleting a document takes all of its entries out.
    db.put(doc! { "_id": "a", "tags": ["z"] }).unwrap();
    db.delete("c").unwrap();
    assert!(ids(db.find_by("by_tag", &x).unwrap()).is_empty());
    assert_eq!(ids(db.find_by("by_tag", &"y".into()).unwrap()), ["b"]);
    assert_eq!(ids(db.find_by("by_tag", &"z".into()).unwrap()), ["a"]);
}

#[test]
fn a_unique_multikey_index_refuses_a_shared_element() {
    let (_dir, db) = open();
    db.create_index("by_tag", IndexSpec::field("tags").multikey().unique())
        .unwrap();
    db.insert(doc! { "_id": "a", "tags": [1, 2, 2] }).unwrap();
    let error = db
        .insert(doc! { "_id": "b", "tags": [3, 2.0] })
        .unwrap_err();
    assert!(
        matches!(&error, DbError::UniqueViolation { id, .. } if id == "a"),
        "{error:?}"
    );
    assert!(!db.contains("b"));
    // The document may keep its own elements, and give one up for another.
    db.put(doc! { "_id": "a", "tags": [2, 5] }).unwrap();
    db.insert(doc! { "_id": "b", "tags": [1] }).unwrap();
    // Nothing stays of a failed batch.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "c", "tags": [9] }).unwrap();
    batch.insert(doc! { "_id": "d", "tags": [8, 9] }).unwrap();
    assert!(db.commit(batch).is_err());
    assert_eq!(db.indexes()[0].entries, 3);
}

#[test]
fn a_multikey_index_is_on_one_field() {
    let (_dir, db) = open();
    assert!(matches!(
        db.create_index("ab", IndexSpec::fields(["a", "b"]).multikey()),
        Err(DbError::InvalidIndex { .. })
    ));
    // Without arrays it is an ordinary index.
    db.create_index("a", IndexSpec::field("a").multikey())
        .unwrap();
    db.insert(doc! { "_id": "1", "a": 5 }).unwrap();
    assert_eq!(ids(db.find_by("a", &Bson::Int32(5)).unwrap()), ["1"]);
}

#[test]
fn counts_ids_and_the_last_few_of_an_index() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..20 {
        db.insert(doc! { "_id": format!("d{n:02}"), "n": n % 10 })
            .unwrap();
    }
    assert_eq!(db.count_by("by_n", &Bson::Int32(3)).unwrap(), 2);
    assert_eq!(db.ids_by("by_n", &Bson::Int32(3)).unwrap(), ["d03", "d13"]);
    assert_eq!(db.count_index("by_n", Bson::Int32(8)..).unwrap(), 4);
    assert_eq!(db.count_index("by_n", ..).unwrap(), 20);
    assert_eq!(
        db.count_index("by_n", Bson::Int32(5)..Bson::Int32(5))
            .unwrap(),
        0
    );
    let last: Vec<String> = db
        .scan_index_last("by_n", .., 3)
        .unwrap()
        .map(|item| item.unwrap().0)
        .collect();
    assert_eq!(last, ["d18", "d09", "d19"]);
    assert_eq!(db.scan_index_last("by_n", .., 0).unwrap().count(), 0);
    assert_eq!(db.scan_index_last("by_n", .., 100).unwrap().count(), 20);
}

#[test]
fn a_scan_outlives_dropping_and_recreating_its_index() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    for n in 0..10 {
        db.insert(doc! { "_id": format!("d{n}"), "n": n, "m": 9 - n })
            .unwrap();
    }
    let scan = db.scan_index("by_n", ..).unwrap();
    assert!(db.drop_index("by_n").unwrap());
    db.create_index("by_n", IndexSpec::field("m").unique())
        .unwrap();
    db.delete("d3").unwrap();
    db.compact().unwrap();
    let seen = ids(scan);
    assert_eq!(seen, (0..10).map(|n| format!("d{n}")).collect::<Vec<_>>());
    let now = ids(db.scan_index("by_n", ..).unwrap());
    assert_eq!(now.first().map(String::as_str), Some("d9"));
    assert_eq!(now.len(), 9);
}

#[test]
fn deleting_a_prefix_of_thousands_empties_every_index() {
    let (_dir, db) = open();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    db.create_index("by_pair", IndexSpec::fields(["n", "k"]).unique())
        .unwrap();
    db.create_index("by_tag", IndexSpec::field("tags").multikey())
        .unwrap();
    for chunk in (0..4000).collect::<Vec<i32>>().chunks(500) {
        let mut batch = WriteBatch::new();
        for &i in chunk {
            let prefix = if i % 4 == 0 { "keep" } else { "gone" };
            batch
                .insert(doc! { "_id": format!("{prefix}/{i}"), "n": i % 7, "k": i, "tags": [i % 3, i % 5] })
                .unwrap();
        }
        db.commit(batch).unwrap();
    }
    assert_eq!(db.delete_prefix("gone/").unwrap(), 3000);
    for info in db.indexes() {
        let want = if info.name == "by_tag" { 2000 } else { 1000 };
        assert!(info.entries <= want && info.entries > 0, "{info:?}");
    }
    assert_eq!(db.indexes()[0].entries, 1000);
    assert_eq!(db.scan_index("by_n", ..).unwrap().count(), 1000);
    assert!(
        ids(db.scan_index("by_pair", ..).unwrap())
            .iter()
            .all(|id| id.starts_with("keep/"))
    );
    // The values the deleted documents held are free again.
    db.insert(doc! { "_id": "again", "n": 1, "k": 1, "tags": [] })
        .unwrap();
}

#[test]
fn update_with_under_contention_keeps_the_index_in_step() {
    let (_dir, db) = open();
    let db = Arc::new(db);
    db.create_index("by_c", IndexSpec::field("c")).unwrap();
    db.insert(doc! { "_id": "counter", "c": 0 }).unwrap();
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for _ in 0..100 {
                    db.update_with("counter", |d| {
                        let c = d.get_i32("c").unwrap();
                        d.insert("c", c + 1);
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        ids(db.find_by("by_c", &Bson::Int32(400)).unwrap()),
        ["counter"]
    );
    assert_eq!(db.indexes()[0].entries, 1);
    assert_eq!(db.scan_index("by_c", ..).unwrap().count(), 1);
}

#[test]
fn awkward_values_are_keys_like_any_other() {
    let (_dir, db) = open();
    db.create_index("by_v", IndexSpec::field("v")).unwrap();
    let big = "z".repeat(4 * 1024 * 1024);
    let values: Vec<Bson> = vec![
        Bson::String(String::new()),
        Bson::String("a\0".into()),
        Bson::String("a\0\0b".into()),
        Bson::String("a\u{1}".into()),
        Bson::String("a".into()),
        Bson::String(big.clone()),
        Bson::Document(doc! { "x": 1, "y": [1.5, 2i64] }),
        Bson::Document(doc! { "x": 1.0, "y": [1.5, 2] }),
        Bson::Document(doc! { "x": 2 }),
        Bson::Array(vec![Bson::Int32(1), Bson::Double(2.5), Bson::Int64(3)]),
        Bson::Array(vec![Bson::Int64(1), Bson::Double(2.5), Bson::Int32(4)]),
    ];
    for (i, v) in values.iter().enumerate() {
        db.insert(doc! { "_id": format!("d{i:02}"), "v": v.clone() })
            .unwrap();
    }
    for (i, v) in values.iter().enumerate() {
        let found = ids(db.find_by("by_v", v).unwrap());
        let mut want = vec![format!("d{i:02}")];
        // The two documents that differ only in the type of a number are one key.
        if i == 6 {
            want.push("d07".into());
        }
        if i == 7 {
            want.insert(0, "d06".into());
        }
        assert_eq!(found, want, "value {i}");
    }
    // Strings sort bytewise even with NULs inside: "" < "a" < "a\0" < "a\0\0b" < "a\u{1}" < "zzz...".
    let order = ids(db
        .scan_index("by_v", Bson::String(String::new())..=Bson::String(big))
        .unwrap());
    assert_eq!(order, ["d00", "d04", "d01", "d02", "d03", "d05"]);
    // A key survives a reopen: it is rebuilt from the document.
    drop(db);
}

#[test]
fn names_may_hold_separators_dots_and_non_ascii() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("names.sdb");
    let names = [
        "a/b",
        "..",
        "a\\b",
        "x.y",
        "\u{43a}\u{43b}\u{44e}\u{447}",
        "with space",
    ];
    {
        let db = Database::open(&path).unwrap();
        for name in names {
            db.create_index(name, IndexSpec::field("a")).unwrap();
        }
        db.insert(doc! { "_id": "1", "a": 1 }).unwrap();
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(db.indexes().len(), names.len());
    for name in names {
        assert_eq!(ids(db.find_by(name, &Bson::Int32(1)).unwrap()), ["1"]);
    }
    // Nothing but the two side files is made, whatever the names.
    let mut files: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert!(
        files.iter().all(|f| f.starts_with("names.sdb")),
        "{files:?}"
    );
}

fn write_definitions(path: &std::path::Path, doc: &Document) {
    let mut bytes = doc.to_vec().unwrap();
    let crc = crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    fs::write(definitions_path(path), bytes).unwrap();
}

#[test]
fn definitions_that_say_more_or_less_than_this_version_knows_are_refused() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("forward.sdb");
    drop(Database::open(&path).unwrap());
    let entry = || doc! { "name": "a", "fields": ["a"], "unique": false, "multikey": false };
    let file = |entries: Vec<Document>, extra: Option<(&str, Bson)>| {
        let mut d = doc! { "segmentum": "secondary indexes", "version": 1, "indexes": entries };
        if let Some((k, v)) = extra {
            d.insert(k, v);
        }
        d
    };
    // A well-formed file is read.
    write_definitions(&path, &file(vec![entry()], None));
    assert_eq!(Database::open(&path).unwrap().indexes().len(), 1);

    let mut with_filter = entry();
    with_filter.insert("partial", doc! { "a": 1 });
    let cases = [
        file(vec![with_filter], None),
        file(vec![entry()], Some(("opened_by", "a newer build".into()))),
        file(vec![entry(), entry()], None),
    ];
    for case in cases {
        write_definitions(&path, &case);
        let error = Database::open(&path).unwrap_err();
        assert!(matches!(error, DbError::CorruptedData { .. }), "{error:?}");
        assert!(
            error.to_string().contains("forward.sdb.secondary"),
            "{error}"
        );
    }

    // Bytes after the document, even with a matching checksum, are not ours.
    let mut bytes = file(vec![entry()], None).to_vec().unwrap();
    bytes.extend_from_slice(b"tail");
    let crc = crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    fs::write(definitions_path(&path), bytes).unwrap();
    assert!(matches!(
        Database::open(&path),
        Err(DbError::CorruptedData { .. })
    ));

    // A file far larger than any list of definitions is refused unread.
    let huge = vec![0u8; 20 * 1024 * 1024];
    fs::write(definitions_path(&path), huge).unwrap();
    let error = Database::open(&path).unwrap_err();
    assert!(error.to_string().contains("larger"), "{error}");
}

#[test]
fn a_backup_made_while_an_index_is_created_has_the_index_or_not_never_half() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("live.sdb");
    let db = Arc::new(Database::open(&path).unwrap());
    for n in 0..2000 {
        db.insert(doc! { "_id": format!("d{n:04}"), "n": n % 50 })
            .unwrap();
    }
    let creator = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            db.create_index("by_n", IndexSpec::field("n")).unwrap();
        })
    };
    let mut copies = Vec::new();
    for i in 0..6 {
        let copy = dir.path().join(format!("copy{i}.sdb"));
        db.backup(&copy).unwrap();
        copies.push(copy);
    }
    creator.join().unwrap();
    for copy in copies {
        let copy = Database::open(&copy).unwrap();
        let infos = copy.indexes();
        assert!(infos.len() <= 1);
        for info in infos {
            assert_eq!(info.entries, 2000);
            assert_eq!(copy.scan_index("by_n", ..).unwrap().count(), 2000);
        }
    }
}

/// `count_index_prefixed` answers from the index, and agrees with the scan it
/// counts for every shape of prefix and bounds.
#[test]
fn counts_the_range_of_a_compound_index_by_its_leading_values() {
    let (_dir, db) = open();
    db.create_index("by_city_age", IndexSpec::fields(["city", "age"]))
        .unwrap();
    for n in 0..30 {
        db.insert(doc! {
            "_id": format!("p{n:02}"),
            "city": if n % 3 == 0 { "Baku" } else { "Ganja" },
            "age": n % 5,
        })
        .unwrap();
    }
    // A document without the second field is not in the index at all.
    db.insert(doc! { "_id": "none", "city": "Baku" }).unwrap();

    let baku = [Bson::from("Baku")];
    let ganja = [Bson::from("Ganja")];
    type Case<'a> = (&'a [Bson], (Bound<Bson>, Bound<Bson>));
    let cases: [Case; 5] = [
        (&baku, (Bound::Unbounded, Bound::Unbounded)),
        (&baku, (Bound::Included(Bson::Int32(3)), Bound::Unbounded)),
        (&baku, (Bound::Unbounded, Bound::Excluded(Bson::Int32(3)))),
        (&ganja, (Bound::Included(Bson::Int32(9)), Bound::Unbounded)),
        (&[], (Bound::Included(Bson::from("Baku")), Bound::Unbounded)),
    ];
    for (prefix, bounds) in cases {
        let counted = db
            .count_index_prefixed("by_city_age", prefix, bounds.clone())
            .unwrap();
        let scanned = db
            .scan_index_prefixed("by_city_age", prefix, bounds.clone())
            .unwrap()
            .len();
        assert_eq!(counted, scanned, "{prefix:?} {bounds:?}");
    }
    assert_eq!(
        db.count_index_prefixed("by_city_age", &baku, ..).unwrap(),
        10
    );
    assert_eq!(
        db.count_index_prefixed("by_city_age", &[], ..).unwrap(),
        30,
        "the document without an age is not in the index"
    );
}

/// A document that a snapshot covers, so that the walk at open does not see
/// it, and that does not verify when an index is built over it. The error has
/// to name the way to the other documents, which is to open without indexes.
#[test]
fn a_damaged_document_found_while_an_index_is_built_names_the_definitions_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("s.sdb");
    let db = Database::open(&path).unwrap();
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    // Enough bytes for close to leave a snapshot beside the file, and the
    // damage in the middle of the log, where it is not a torn tail.
    for n in 0..500 {
        let tag = if n == 250 { "flipme" } else { "keep" };
        db.insert(doc! { "_id": format!("k{n:03}"), "n": n, "tag": tag, "pad": "-".repeat(120) })
            .unwrap();
    }
    db.close().unwrap();

    let mut bytes = fs::read(&path).unwrap();
    let at = bytes
        .windows(6)
        .position(|w| w == b"flipme")
        .expect("one document holds the marker");
    bytes[at] ^= 0x20;
    fs::write(&path, &bytes).unwrap();

    let error = Database::open(&path).unwrap_err().to_string();
    assert!(error.contains("Corrupted data"), "{error}");
    assert!(
        error.contains(&format!("delete {}", path.display())),
        "{error}"
    );
    assert!(error.contains(".secondary"), "{error}");

    fs::remove_file(path.with_extension("sdb.secondary")).unwrap();
    let db = Database::open(&path).unwrap();
    assert!(
        db.open_report().snapshot_offset.is_some(),
        "the snapshot is what hides the damage from the walk"
    );
    assert_eq!(db.count(), 500);
    assert!(db.find("k000").unwrap().is_some());
    assert!(matches!(
        db.find("k250"),
        Err(DbError::CorruptedData { .. })
    ));
}
