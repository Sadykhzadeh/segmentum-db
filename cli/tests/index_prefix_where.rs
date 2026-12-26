//! `scan <prefix> where` and `count <prefix> where` through single, compound
//! and multikey indexes give what the same lines give with no index.

use bson::{Bson, doc};
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn scalar(rng: &mut Rng) -> Bson {
    match rng.below(6) {
        0 => Bson::Null,
        1 | 2 => Bson::Int32(rng.below(8) as i32),
        3 => Bson::Double(rng.below(8) as f64 + 0.5),
        4 => Bson::String(format!("s{}", rng.below(4))),
        _ => Bson::Boolean(rng.below(2) == 0),
    }
}

fn json(v: &Bson) -> String {
    v.clone().into_relaxed_extjson().to_string()
}

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

fn atom(rng: &mut Rng) -> String {
    let ops = ["=", "<", "<=", ">", ">=", "!="];
    match rng.below(6) {
        0 | 1 => format!(
            "{} {} {}",
            ["a", "b"][rng.below(2) as usize],
            ops[rng.below(6) as usize],
            json(&scalar(rng))
        ),
        2 => format!("tags = {}", json(&scalar(rng))),
        3 => format!("tags contains {}", json(&scalar(rng))),
        4 => format!("a > {} and a < {}", rng.below(4), 4 + rng.below(4)),
        _ => format!("{} exists", ["a", "b", "tags"][rng.below(3) as usize]),
    }
}

#[test]
fn a_prefix_with_where_gives_the_same_rows_with_and_without_indexes() {
    let dir = tempdir().unwrap();
    let with = Database::open(dir.path().join("with.sdb")).unwrap();
    let without = Database::open(dir.path().join("without.sdb")).unwrap();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    for n in 0..600 {
        let id = format!("{}{:03}", ["r", "ra", "rb", "s"][n % 4], (n * 7) % 600);
        let mut d = doc! { "_id": id };
        if rng.below(8) != 0 {
            d.insert("a", scalar(&mut rng));
        }
        if rng.below(3) != 0 {
            d.insert("b", scalar(&mut rng));
        }
        match rng.below(4) {
            0 => {}
            1 => {
                d.insert("tags", scalar(&mut rng));
            }
            _ => {
                let items: Vec<Bson> = (0..rng.below(4)).map(|_| scalar(&mut rng)).collect();
                d.insert("tags", items);
            }
        }
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ia", IndexSpec::field("a")).unwrap();
    with.create_index("ib", IndexSpec::field("b")).unwrap();
    with.create_index("it", IndexSpec::field("tags").multikey())
        .unwrap();
    with.create_index("iab", IndexSpec::fields(["a", "b"]))
        .unwrap();
    let prefixes = ["r", "ra", "rb0", "r1", "s", "s5", "zz", "\"r a\""];
    let mut used = 0;
    for _ in 0..1200 {
        let mut cond = atom(&mut rng);
        if rng.below(2) == 0 {
            cond = format!("{cond} and {}", atom(&mut rng));
        }
        let prefix = prefixes[rng.below(prefixes.len() as u64) as usize];
        let tail = ["", " limit 5", " order by a desc limit 7"][rng.below(3) as usize];
        let lines = [
            format!("scan {prefix} where {cond}{tail}"),
            format!("scan {prefix} * where {cond}{tail}"),
            format!("count {prefix} where {cond}"),
        ];
        for line in lines {
            if line.starts_with("count") && !tail.is_empty() {
                continue;
            }
            assert_eq!(run(&with, &line), run(&without, &line), "{line}");
        }
        if run(&with, &format!("explain scan {prefix} where {cond}")).starts_with("index") {
            used += 1;
        }
    }
    assert!(used > 100, "the index was used only {used} times");
}

#[test]
fn an_index_is_not_used_for_a_prefix_that_holds_fewer_documents() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("p.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..400 {
        db.put(doc! { "_id": format!("p{n:03}"), "n": n }).unwrap();
    }
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    // 50 documents in the range: a good start for all 400, a bad one for the
    // 10 that begin with p00, which are read through the ids instead.
    for command in ["scan p00", "count p00"] {
        let out = run(&db, &format!("explain {command} where n < 50"));
        assert_eq!(
            out,
            "primary index, the ids that start with 'p00' (on _id): 10 of 400 documents are read, and the other conditions are tested on each",
            "{command}"
        );
    }
    for command in ["scan p", "count p", "count"] {
        let out = run(&db, &format!("explain {command} where n < 50"));
        assert!(
            out.starts_with("index by_n, range < 50 (on n): 50 of 400"),
            "{out}"
        );
    }
    // The index is weighed against the ten documents of the prefix, not the
    // four hundred of the database.
    let out = run(&db, "explain scan p00 where n = 3");
    assert!(out.starts_with("index by_n, = 3 (on n): 1 of 10"), "{out}");
    assert_eq!(
        run(&db, "count p00 where n < 50"),
        "10 matching documents with prefix 'p00'"
    );
}

/// A damaged document is an error for whoever reads it, which tells what an
/// index range is read for.
#[test]
fn only_the_documents_that_are_asked_for_are_read_from_an_index() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("d.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for n in 0..200 {
        let id = format!("{}{n:03}", ["a", "b"][n % 2]);
        db.put(doc! { "_id": id, "n": n as i32 / 20, "text": format!("text-{n:03}") })
            .unwrap();
    }
    db.create_index("by_n", IndexSpec::field("n")).unwrap();
    // Ids a100 to b119 have n = 5; b111 is one of them.
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(8).position(|w| w == b"text-111").unwrap();
    bytes[at] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    assert!(run(&db, "explain count where n = 5").starts_with("index by_n"));
    assert!(run(&db, "count where n = 5").starts_with("error"));
    assert_eq!(
        run(&db, "count a where n = 5"),
        "10 matching documents with prefix 'a'"
    );
    assert_eq!(
        run(&db, "count where n = 5 and _id > \"b111\""),
        "4 matching documents"
    );
    assert_eq!(
        run(&db, "count where n = 5 limit 3"),
        "3 matching documents (limit 3 reached; there may be more)"
    );
}

/// `explain` of a prefixed line that starts from no index says what the prefix
/// leaves to read, and keeps `full scan` for a prefix that leaves everything.
#[test]
fn explain_says_what_a_prefix_leaves_to_read() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("p.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..100u32 {
        db.put(doc! { "_id": format!("log/{n:03}"), "n": n })
            .unwrap();
    }
    let run = |line: &str| match execute_command(&db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    };
    let ten = "primary index, the ids that start with 'log/00' (on _id): \
10 of 100 documents are read, and the other conditions are tested on each";
    assert_eq!(run("explain scan log/00 where n >= 5"), ten);
    assert_eq!(run("explain count log/00 where n >= 5"), ten);
    assert_eq!(
        run("count log/00 where n >= 5"),
        "5 matching documents with prefix 'log/00'"
    );
    // A prefix that every id has, and no prefix at all, leave a full scan.
    assert_eq!(run("explain scan log/0 where n >= 5"), "full scan");
    assert_eq!(run("explain select where n >= 5"), "full scan");
}
