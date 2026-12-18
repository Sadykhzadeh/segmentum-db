//! An index scan that takes a large part of the database returns the same
//! documents, in the same order, as one that takes a few: by value, then by id,
//! each document as it is now, with deletions and updates in between.

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec, WriteBatch};
use tempfile::tempdir;

const DOCS: usize = 3000;

fn ids(scan: segmentum::Scan) -> Vec<String> {
    scan.map(|item| item.unwrap().0).collect()
}

#[test]
fn a_scan_of_a_large_part_of_the_database_is_in_order_and_current() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("dense.sdb")).unwrap();
    db.create_index("by_group", IndexSpec::field("g")).unwrap();
    db.create_index("by_tag", IndexSpec::field("tags").multikey())
        .unwrap();
    let mut batch = WriteBatch::new();
    for i in 0..DOCS {
        // Three groups with interleaved ids, and every document in one tag
        // shared by all of them.
        batch
            .insert(doc! { "_id": format!("d{i:05}"), "g": (i % 3) as i32, "n": 0, "tags": ["all", format!("t{}", i % 7)] })
            .unwrap();
    }
    db.commit(batch).unwrap();
    // Deletions and updates after the build, so that the index and the
    // documents have both moved on.
    for i in (0..DOCS).step_by(10) {
        db.delete(&format!("d{i:05}")).unwrap();
    }
    for i in (1..DOCS).step_by(10) {
        db.update_with(&format!("d{i:05}"), |d| {
            d.insert("n", 7);
        })
        .unwrap();
    }
    db.put(doc! { "_id": "d00000", "g": 1, "n": 9, "tags": ["all"] })
        .unwrap();

    let mut expected: [Vec<String>; 3] = Default::default();
    for item in db.scan_prefix("") {
        let (id, d) = item.unwrap();
        expected[d.get_i32("g").unwrap() as usize].push(id);
    }
    for g in 0..3 {
        let got = ids(db.find_by("by_group", &Bson::Int32(g)).unwrap());
        assert_eq!(got, expected[g as usize], "group {g}");
    }

    // A range over all the groups: group by group, each in order of id.
    let all = db.scan_index("by_group", ..).unwrap();
    assert_eq!(all.len(), db.count());
    let mut want = expected[0].clone();
    want.extend(expected[1].iter().cloned());
    want.extend(expected[2].iter().cloned());
    let mut seen = Vec::new();
    for item in all {
        let (id, d) = item.unwrap();
        // Each document is read as it is now, not as it was when indexed.
        let now = db.find(&id).unwrap().unwrap();
        assert_eq!(d, now, "{id}");
        seen.push(id);
    }
    assert_eq!(seen, want);

    // A multikey index puts every document under "all": one run of all ids.
    let tagged = ids(db.find_by("by_tag", &Bson::from("all")).unwrap());
    assert_eq!(tagged, db.ids());
    // Reading from both ends and by raw bytes gives the same ones.
    let scan = db.find_by("by_tag", &Bson::from("all")).unwrap();
    let mut backwards: Vec<String> = scan.rev().map(|item| item.unwrap().0).collect();
    backwards.reverse();
    assert_eq!(backwards, tagged);
    let raw: Vec<String> = db
        .find_by("by_tag", &Bson::from("all"))
        .unwrap()
        .raw()
        .map(|item| item.unwrap().0)
        .collect();
    assert_eq!(raw, tagged);
    // A few of them, by one tag: the same documents as the dense scans give.
    let t3 = ids(db.find_by("by_tag", &Bson::from("t3")).unwrap());
    let want_t3: Vec<String> = db
        .scan_prefix("")
        .map(|item| item.unwrap())
        .filter(|(_, d)| d.get_array("tags").unwrap().contains(&Bson::from("t3")))
        .map(|(id, _)| id)
        .collect();
    assert_eq!(t3, want_t3);
}
