//! `order by` an indexed field with a limit reads the index, and gives what
//! the sort gives.

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn value(rng: &mut Rng, wild: bool) -> Bson {
    match rng.below(if wild { 15 } else { 12 }) {
        0 => Bson::Null,
        1 | 2 => Bson::Int32(rng.below(10) as i32 - 5),
        3 => Bson::Int64(rng.below(10) as i64 - 5),
        4 => Bson::Double(rng.below(10) as f64 - 5.0),
        5 => Bson::Double(rng.below(10) as f64 - 5.5),
        6 => Bson::Double(if rng.below(2) == 0 { f64::NAN } else { -0.0 }),
        7 | 8 => Bson::String(format!("s{}", rng.below(8))),
        9 => Bson::Boolean(rng.below(2) == 0),
        10 => Bson::DateTime(bson::DateTime::from_millis(rng.below(5) as i64 * 1000)),
        11 => Bson::ObjectId(bson::oid::ObjectId::from_bytes([rng.below(4) as u8; 12])),
        12 => Bson::Array(vec![Bson::Int32(rng.below(3) as i32)]),
        13 => Bson::Document(doc! { "k": rng.below(3) as i32 }),
        _ => Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![rng.below(3) as u8],
        }),
    }
}

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

fn pair(dir: &std::path::Path, tag: &str) -> (Database, Database) {
    (
        Database::open(dir.join(format!("{tag}-with.sdb"))).unwrap(),
        Database::open(dir.join(format!("{tag}-without.sdb"))).unwrap(),
    )
}

/// Documents with random values (`wild` adds arrays, documents and binary data,
/// where the index and the sort disagree), the index on `a` in the first
/// database only, and the same lines run on both.
fn compare(wild: bool, seed: u64, docs: u64) -> usize {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path(), "x");
    let mut rng = Rng(seed);
    for n in 0..docs {
        let mut d = doc! { "_id": format!("d{:04}", (n * 7) % docs) };
        if rng.below(12) != 0 {
            d.insert("a", value(&mut rng, wild));
        }
        d.insert("j", n as i32);
        // The same value, or none, in an embedded document; and a field that
        // has no document in it to look into.
        match d.get("a").cloned() {
            Some(a) => d.insert("in", doc! { "a": a }),
            None => d.insert("in", rng.below(2) as i32),
        };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ia", IndexSpec::field("a")).unwrap();
    with.create_index("inner", IndexSpec::field("in.a"))
        .unwrap();
    if !wild {
        // Without arrays, documents and binary data the index gives the order,
        // so the comparison below is of the index path and not of two sorts.
        let said = run(&with, "explain select * order by a limit 5");
        assert!(said.starts_with("index ia, order by a"), "{said}");
        let said = run(&with, "explain select * order by in.a desc limit 5");
        assert!(
            said.starts_with("index inner, order by in.a desc"),
            "{said}"
        );
    }
    let mut from_index = 0;
    for limit in [1, 2, 3, 5, 9, 20, 60, 1000] {
        for dir in ["", " desc", " asc"] {
            for head in ["select *", "select", "select where j >= 0", "scan d00"] {
                let line = format!("{head} order by a{dir} limit {limit}");
                assert_eq!(run(&with, &line), run(&without, &line), "{line}");
            }
            // A `where` on the ordered field; the index is not used for more
            // than a fifth of the documents.
            for head in [
                "select * where a >= -2",
                "select * where (a > -3.5) and a < 3",
                "select * where a = 1",
                "select * where a <= {\"$date\": 3000}",
                "select * where a = true",
                "select * where a > \"s2\"",
                "select * where a >= 0 and a <= 2 and a >= 1",
                "select * where a >= 0 and a < true",
                "select * where a >= {\"$numberDouble\": \"NaN\"}",
                "select * where a > 1 and j >= 40",
            ] {
                if limit > 20 {
                    break;
                }
                let line = format!("{head} order by a{dir} limit {limit}");
                assert_eq!(run(&with, &line), run(&without, &line), "{line}");
            }
            for line in [
                format!("select order by a{dir}"),
                format!("select * order by in.a{dir} limit {limit}"),
            ] {
                assert_eq!(run(&with, &line), run(&without, &line), "{line}");
            }
            from_index += 1;
        }
    }
    from_index
}

#[test]
fn the_index_and_the_sort_give_the_same_rows_on_random_documents() {
    for seed in 1..=12u64 {
        compare(false, seed.wrapping_mul(0x9e3779b97f4a7c15), 120);
        compare(true, seed.wrapping_mul(0xd1b54a32d192ed03), 120);
    }
}

#[test]
fn a_database_with_tied_values_keeps_the_ids_in_order() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path(), "t");
    for n in 0..300 {
        let d = doc! { "_id": format!("t{:03}", (n * 7) % 300), "a": n % 4, "b": "x" };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ia", IndexSpec::field("a")).unwrap();
    for line in [
        "select * order by a limit 100",
        "select * order by a desc limit 100",
        "select * order by a limit 75",
        "select * order by a desc limit 76",
        "select order by a desc",
        // A limit equal to the number of entries.
        "select * order by a limit 300",
        "select * order by a desc limit 300",
    ] {
        assert_eq!(run(&with, line), run(&without, line), "{line}");
    }
}

#[test]
fn a_binary_value_in_the_index_is_left_to_the_sort() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path(), "o");
    for n in 0..100 {
        let a: Bson = match n {
            50 => Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![1],
            }),
            51..=60 => Bson::DateTime(bson::DateTime::from_millis(i64::from(n))),
            _ => Bson::Int32(n),
        };
        let d = doc! { "_id": format!("o{n:03}"), "a": a };
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ia", IndexSpec::field("a")).unwrap();
    for line in [
        "select * order by a limit 5",
        "select * order by a desc limit 5",
    ] {
        assert_eq!(run(&with, line), run(&without, line), "{line}");
    }
}

#[test]
fn explain_says_when_the_index_gives_the_order() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("x.sdb")).unwrap();
    for n in 0..100 {
        db.put(doc! { "_id": format!("e{n:03}"), "a": n % 10, "b": n })
            .unwrap();
    }
    assert_eq!(run(&db, "explain select * order by a limit 5"), "full scan");
    db.create_index("ia", IndexSpec::field("a")).unwrap();
    let said = "index ia, order by a (on a): the first documents are read from the index in order, without sorting";
    assert_eq!(run(&db, "explain select * order by a limit 5"), said);
    assert_eq!(run(&db, "explain select order by a"), said);
    assert_eq!(
        run(&db, "explain select order by a desc limit 5"),
        said.replace("order by a", "order by a desc")
    );
    // A range of the same field.
    for (cond, what) in [
        ("a >= 3", "range >= 3"),
        ("a < 8 and a > 3", "range < 8 and > 3"),
        ("a = 4", "= 4"),
    ] {
        assert_eq!(
            run(
                &db,
                &format!("explain select where {cond} order by a desc limit 5")
            ),
            said.replace("order by a", &format!("order by a desc, {what}"))
        );
    }
    assert!(
        run(&db, "select where a >= 3 order by a limit 5")
            .contains("Showing 5 of 70 matching documents.")
    );
    for cond in [
        "a >= 3 and b > 5",
        "a >= 3 or a = 1",
        "a != 3",
        "not a = 3",
        "a > 1 and a > 2",
    ] {
        assert!(
            !run(
                &db,
                &format!("explain select where {cond} order by a limit 5")
            )
            .contains("order by"),
            "{cond}"
        );
    }
    // Nothing to cut, a filter, another field, or all the rows: sorted.
    assert_eq!(run(&db, "explain select * order by a"), "full scan");
    assert_eq!(
        run(&db, "explain select * order by a limit 500"),
        "full scan"
    );
    assert_eq!(run(&db, "explain select * order by b limit 5"), "full scan");
    assert_eq!(
        run(&db, "explain select * where b > 5 order by a limit 5"),
        "full scan"
    );
    assert_eq!(run(&db, "explain scan e0 order by a limit 5"), "full scan");
}
