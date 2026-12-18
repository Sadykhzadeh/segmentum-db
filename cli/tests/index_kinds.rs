//! Compound and multikey indexes, made with the library, give the same
//! answers to `where` as a full scan does.

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

fn pair(dir: &std::path::Path) -> (Database, Database) {
    (
        Database::open(dir.join("with.sdb")).unwrap(),
        Database::open(dir.join("without.sdb")).unwrap(),
    )
}

fn same(with: &Database, without: &Database, lines: &[&str]) {
    for line in lines {
        assert_eq!(run(with, line), run(without, line), "{line}");
    }
}

#[test]
fn a_compound_index_does_not_hide_documents_without_the_second_field() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path());
    for n in 0..60 {
        let mut d = doc! { "_id": format!("c{n:02}"), "a": n % 6 };
        if n % 3 != 0 {
            d.insert("b", n);
        }
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ab", IndexSpec::fields(["a", "b"]))
        .unwrap();
    same(
        &with,
        &without,
        &[
            "count where a = 1",
            "count where a = 0",
            "count where a >= 5",
            "select * where a < 1",
            "count where a = 2 and b exists",
            "count where a = 2 and not b exists",
        ],
    );
}

#[test]
fn a_multikey_index_gives_what_a_scan_gives() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path());
    let docs = [
        doc! { "_id": "m1", "m": [1, 2, 3] },
        doc! { "_id": "m2", "m": 2 },
        doc! { "_id": "m3", "m": [2, 2] },
        doc! { "_id": "m4", "m": Vec::<Bson>::new() },
        doc! { "_id": "m5", "m": ["a", "b"] },
        doc! { "_id": "m6", "m": [[2]] },
        doc! { "_id": "m7", "m": [{ "k": 2 }] },
        doc! { "_id": "m8" },
        doc! { "_id": "m9", "m": Bson::Null },
        doc! { "_id": "m10", "m": [Bson::Null, 5] },
    ];
    for d in docs {
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    for n in 0..40 {
        let d = doc! { "_id": format!("pad{n:02}"), "m": 100 + n };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("im", IndexSpec::field("m").multikey())
        .unwrap();
    same(
        &with,
        &without,
        &[
            "select * where m = 2",
            "select * where m = null",
            "select * where m > 1 and m < 4",
            "select * where m >= 5 and m < 6",
            "select * where m = \"a\"",
            "select * where m < 3",
            "select * where m.0 = 1",
            "count where m = 2",
            "count where m = 5",
            "count where m exists",
        ],
    );
}
