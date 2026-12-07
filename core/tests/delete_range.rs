//! `delete_prefix` and `delete_range`.

use std::sync::Arc;

use bson::doc;
use segmentum_core::Database;
use tempfile::tempdir;

fn journal(n: usize) -> (tempfile::TempDir, Database) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_sync_on_write(false);
    for i in 0..n {
        db.insert(doc! { "_id": format!("journal/{i:06}"), "op": "step" })
            .unwrap();
    }
    db.insert(doc! { "_id": "registry/a" }).unwrap();
    db.insert(doc! { "_id": "areas/north" }).unwrap();
    (dir, db)
}

#[test]
fn a_prefix_goes_in_frames_of_at_most_a_thousand_and_the_rest_stays() {
    let (dir, db) = journal(2500);
    let frames_before = db.verify().unwrap().frames;
    assert_eq!(db.delete_prefix("journal/").unwrap(), 2500);
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    // 2500 deletions: three frames, 1000 + 1000 + 500.
    assert_eq!(report.frames - frames_before, 3);
    assert_eq!(report.deletes, 2500);
    assert_eq!(db.ids(), ["areas/north", "registry/a"]);
    assert_eq!(db.count_prefix("journal/"), 0);
    // Nothing left to delete: no frame is written.
    assert_eq!(db.delete_prefix("journal/").unwrap(), 0);
    assert_eq!(db.verify().unwrap().frames, report.frames);
    drop(db);
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    assert_eq!(db.ids(), ["areas/north", "registry/a"]);
}

#[test]
fn a_prefix_that_matches_nothing_writes_nothing() {
    let (dir, db) = journal(10);
    let len = std::fs::metadata(dir.path().join("db.sdb")).unwrap().len();
    assert_eq!(db.delete_prefix("zzz/").unwrap(), 0);
    assert_eq!(db.delete_prefix("journal/9").unwrap(), 0);
    assert_eq!(
        std::fs::metadata(dir.path().join("db.sdb")).unwrap().len(),
        len
    );
}

#[test]
fn the_empty_prefix_deletes_everything() {
    let (_dir, db) = journal(30);
    assert_eq!(db.delete_prefix("").unwrap(), 32);
    assert_eq!(db.count(), 0);
}

#[test]
fn ranges_take_the_standard_forms_and_backwards_ranges_delete_nothing() {
    let (_dir, db) = journal(100);
    // Everything before a cut-off (exclusive).
    assert_eq!(db.delete_range("journal/".."journal/000040").unwrap(), 40);
    assert_eq!(db.count_prefix("journal/"), 60);
    // Inclusive end.
    assert_eq!(
        db.delete_range("journal/000040"..="journal/000044")
            .unwrap(),
        5
    );
    // Open ends.
    assert_eq!(db.delete_range(.."areas/z").unwrap(), 1);
    assert!(db.find("areas/north").unwrap().is_none());
    // 000090..000099 are ten journal entries, and registry/a sorts after them.
    assert_eq!(db.delete_range("journal/000090"..).unwrap(), 10 + 1);
    // Backwards and empty.
    assert_eq!(db.delete_range("z".."a").unwrap(), 0);
    assert_eq!(db.delete_range("m".."m").unwrap(), 0);
    assert_eq!(db.count(), 45);
    assert_eq!(db.delete_range::<std::ops::RangeFull>(..).unwrap(), 45);
    assert_eq!(db.count(), 0);
}

#[test]
fn bounds_compare_bytewise_with_multibyte_ids() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    for id in [
        "a",
        "b",
        "\u{00e9}",
        "\u{00e9}x",
        "\u{20ac}",
        "\u{1f600}",
        "z",
    ] {
        db.insert(doc! { "_id": id }).unwrap();
    }
    assert_eq!(db.delete_prefix("\u{00e9}").unwrap(), 2);
    // z and the euro sign, which sorts after "c" and before the emoji.
    assert_eq!(db.delete_range("c"..="\u{20ac}").unwrap(), 2);
    assert_eq!(db.ids(), ["a", "b", "\u{1f600}"]);
}

#[test]
fn writers_are_not_held_up_for_the_whole_deletion_and_nothing_is_lost() {
    // Another thread inserts outside the prefix while it is deleted.
    let (dir, db) = journal(5000);
    let db = Arc::new(db);
    let writer = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || {
            for i in 0..300 {
                db.insert(doc! { "_id": format!("other/{i:04}") }).unwrap();
            }
        })
    };
    let deleted = db.delete_prefix("journal/").unwrap();
    writer.join().unwrap();
    assert_eq!(deleted, 5000);
    assert_eq!(db.count_prefix("other/"), 300);
    assert_eq!(db.count_prefix("journal/"), 0);
    assert!(db.verify().unwrap().is_clean());
    drop(db);
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    assert_eq!(db.count(), 302);
}
