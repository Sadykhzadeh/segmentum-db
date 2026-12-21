//! `delete where <conditions> [limit N]` deletes what `select * where` shows.

use bson::{Bson, doc};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::{TempDir, tempdir};

fn open() -> (Database, TempDir) {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("d.sdb")).unwrap();
    (db, dir)
}

fn run(db: &Database, line: &str) -> String {
    execute_command(db, line).unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn error(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Err(e) => e.to_string(),
        Ok(out) => panic!("{line} succeeded: {out}"),
    }
}

/// The ids in the first column of a table, in order.
fn ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.starts_with('│'))
        .skip(1)
        .map(|l| l.split('│').nth(1).unwrap().trim().to_string())
        .collect()
}

fn all_ids(db: &Database) -> Vec<String> {
    db.list()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

fn random_db(seed: u64, indexed: bool) -> (Database, TempDir) {
    let (db, dir) = open();
    let mut rng = Rng(seed);
    for n in 0..80 {
        let mut d = doc! { "_id": format!("k{n:03}") };
        if rng.next(6) != 0 {
            let v: Bson = match rng.next(6) {
                0 => Bson::Int32(rng.next(10) as i32),
                1 => Bson::Int64(rng.next(10) as i64),
                2 => Bson::Double(rng.next(10) as f64),
                3 => Bson::String(format!("s{}", rng.next(5))),
                4 => Bson::Null,
                _ => Bson::Boolean(rng.next(2) == 0),
            };
            d.insert("a", v);
        }
        d.insert("b", rng.next(4) as i32);
        d.insert("tags", vec![format!("t{}", rng.next(3))]);
        db.put(d).unwrap();
    }
    if indexed {
        run(&db, "index create by_b on b");
    }
    (db, dir)
}

#[test]
fn it_deletes_exactly_what_select_shows_on_random_documents() {
    let wheres = [
        "a = 3",
        "a >= 4 and b < 2",
        "a exists",
        "not a exists",
        "a != 2 or b = 0",
        "a = \"s1\"",
        "a = null",
        "tags contains \"t1\"",
        "b = 2",
        "b >= 1 and b < 3",
        "not (b = 1 or a = true)",
        "a prefix \"s\"",
    ];
    for seed in 1..=6u64 {
        for indexed in [false, true] {
            for w in wheres {
                for limit in ["", " limit 3"] {
                    let (db, _dir) = random_db(seed, indexed);
                    let before = all_ids(&db);
                    let shown = ids(&run(&db, &format!("select * where {w}{limit}")));
                    let out = run(&db, &format!("delete where {w}{limit}"));
                    let mut expected: Vec<String> = before
                        .iter()
                        .filter(|id| !shown.contains(id))
                        .cloned()
                        .collect();
                    expected.sort();
                    let mut after = all_ids(&db);
                    after.sort();
                    assert_eq!(after, expected, "{w}{limit} seed {seed} indexed {indexed}");
                    if shown.is_empty() {
                        assert_eq!(out, "No matching documents.");
                    } else {
                        let noun = if shown.len() == 1 {
                            "document"
                        } else {
                            "documents"
                        };
                        assert_eq!(out, format!("Deleted {} {noun}", shown.len()));
                    }
                    // The indexes follow the deletes.
                    if indexed {
                        let left = ids(&run(&db, "select * where b >= 0"));
                        assert_eq!(left.len(), db.count());
                    }
                }
            }
        }
    }
}

#[test]
fn a_lone_where_is_still_an_id_and_the_clauses_are_checked() {
    let (db, _dir) = open();
    db.put(doc! { "_id": "where", "a": 1 }).unwrap();
    db.put(doc! { "_id": "x", "a": 1 }).unwrap();
    assert_eq!(run(&db, "delete where"), "Deleted doc where");
    for line in [
        "delete limit 1",
        "delete where a = 1 order by a",
        "delete where a = 1 fields a",
    ] {
        assert!(
            error(&db, line).contains("delete where <conditions>"),
            "{line}"
        );
    }
    assert!(error(&db, "delete where a =").contains("Invalid condition"));
    assert_eq!(all_ids(&db), ["x"]);
}

#[test]
fn it_is_refused_read_only() {
    let (db, dir) = open();
    db.put(doc! { "_id": "x", "a": 1 }).unwrap();
    drop(db);
    let db = Database::open_read_only(dir.path().join("d.sdb")).unwrap();
    assert!(error(&db, "delete where a = 1").contains("read-only"));
    assert_eq!(db.count(), 1);
}
