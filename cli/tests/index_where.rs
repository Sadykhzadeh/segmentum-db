//! A `where` that starts from an index gives what a full scan gives.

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

fn value(rng: &mut Rng) -> Bson {
    match rng.below(14) {
        0 => Bson::Null,
        1 | 2 => Bson::Int32(rng.below(40) as i32 - 20),
        3 => Bson::Int64(rng.below(40) as i64 - 20),
        4 => Bson::Double(rng.below(40) as f64 - 20.0),
        5 => Bson::Double(rng.below(40) as f64 - 20.5),
        6 => Bson::Double(f64::NAN),
        7 | 8 => Bson::String(format!("s{}", rng.below(30))),
        9 => Bson::Boolean(rng.below(2) == 0),
        10 => Bson::DateTime(bson::DateTime::from_millis(rng.below(20) as i64 * 1000)),
        11 => Bson::Array(vec![Bson::Int32(rng.below(3) as i32)]),
        12 => Bson::Document(doc! { "k": rng.below(3) as i32 }),
        _ => Bson::Int64(i64::MAX - rng.below(3) as i64),
    }
}

fn literal(v: &Bson) -> String {
    match v {
        Bson::Double(d) if d.is_nan() => "1".into(),
        Bson::DateTime(d) => format!("{{\"$date\": {}}}", d.timestamp_millis()),
        other => other.clone().into_relaxed_extjson().to_string(),
    }
}

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn indexed_and_full_scans_give_the_same_output() {
    let dir = tempdir().unwrap();
    let with = Database::open(dir.path().join("with.sdb")).unwrap();
    let without = Database::open(dir.path().join("without.sdb")).unwrap();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    for n in 0..2000 {
        let mut d = doc! { "_id": format!("d{:04}", (n * 7) % 2000) };
        if rng.below(10) != 0 {
            d.insert("a", value(&mut rng));
        }
        if rng.below(4) != 0 {
            d.insert("b", value(&mut rng));
        }
        if rng.below(4) != 0 {
            d.insert("n", doc! { "x": value(&mut rng) });
        }
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    for (name, field) in [("ia", "a"), ("ib", "b"), ("inx", "n.x")] {
        with.create_index(name, IndexSpec::field(field)).unwrap();
    }

    let ops = ["=", "<", "<=", ">", ">=", "!="];
    let fields = ["a", "b", "n.x"];
    let mut used = 0;
    for _ in 0..1000 {
        let mut parts = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let f = fields[rng.below(3) as usize];
            let op = ops[rng.below(6) as usize];
            let v = value(&mut rng);
            // An order test is refused for these at parse time: both sides say so alike.
            parts.push(format!("{f} {op} {}", literal(&v)));
        }
        let mut cond = parts.join(" and ");
        if rng.below(6) == 0 {
            cond = format!("{cond} or a = 1");
        }
        let tail = match rng.below(5) {
            0 => " order by b desc limit 7".to_string(),
            1 => " limit 5".to_string(),
            2 => " fields a".to_string(),
            _ => String::new(),
        };
        for cmd in ["select *", "count"] {
            if cmd == "count" && !tail.is_empty() && tail != " limit 5" {
                continue;
            }
            let line = format!("{cmd} where {cond}{tail}");
            let a = run(&with, &line);
            let b = run(&without, &line);
            assert_eq!(a, b, "{line}");
        }
        if run(&with, &format!("explain select * where {cond}")).starts_with("index") {
            used += 1;
        }
    }
    assert!(used > 200, "the index was used only {used} times");
}

#[test]
fn explain_says_what_a_line_would_use() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("e.sdb")).unwrap();
    db.put(doc! { "_id": "a", "age": 30, "city": "Baku" })
        .unwrap();
    for n in 0..100 {
        db.put(doc! { "_id": format!("p{n}"), "city": "Ganja" })
            .unwrap();
    }
    assert_eq!(run(&db, "explain select * where age = 30"), "full scan");
    db.create_index("by_age", IndexSpec::field("age")).unwrap();
    let out = run(
        &db,
        "explain select * where city = \"Baku\" and age >= 18 and age < 65",
    );
    assert!(
        out.starts_with("index by_age, range >= 18 and < 65 (on age)"),
        "{out}"
    );
    assert!(run(&db, "explain count where age = 30").starts_with("index by_age, = 30"));
    assert_eq!(
        run(&db, "explain select * where age = 30 or age = 31"),
        "full scan"
    );
    assert_eq!(run(&db, "explain select * where not age = 30"), "full scan");
    assert_eq!(run(&db, "explain select"), "full scan");
    assert!(run(&db, "explain insert {}").contains("Usage"));
}

#[test]
fn the_index_with_the_fewest_documents_in_its_range_is_read() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("f.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..200 {
        db.put(doc! { "_id": format!("p{n:03}"), "city": n % 10, "age": n })
            .unwrap();
    }
    db.create_index("by_city", IndexSpec::field("city"))
        .unwrap();
    db.create_index("by_age", IndexSpec::field("age")).unwrap();
    // 20 documents of the city, 5 of the age.
    for cond in ["city = 9 and age >= 195", "age >= 195 and city = 9"] {
        assert!(
            run(&db, &format!("explain select where {cond}"))
                .starts_with("index by_age, range >= 195 (on age): 5 of 200"),
            "{cond}"
        );
        assert_eq!(
            run(&db, &format!("count where {cond}")),
            "1 matching document"
        );
    }
    assert!(
        run(&db, "explain select where age >= 170 and city = 9")
            .starts_with("index by_city, = 9 (on city): 20 of 200")
    );
}

#[test]
fn parentheses_around_an_and_do_not_hide_a_condition() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("n.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..50 {
        db.put(doc! { "_id": format!("p{n:03}"), "a": n, "b": 1 })
            .unwrap();
    }
    db.create_index("ia", IndexSpec::field("a")).unwrap();
    for cond in [
        "(a = 7 and b = 1) and b exists",
        "b exists and (b = 1 and (a = 7))",
    ] {
        assert!(
            run(&db, &format!("explain count where {cond}")).starts_with("index ia, = 7"),
            "{cond}"
        );
        assert_eq!(
            run(&db, &format!("count where {cond}")),
            "1 matching document"
        );
    }
    assert_eq!(
        run(&db, "explain count where (a = 7 or b = 1) and b exists"),
        "full scan"
    );
}

#[test]
fn a_prefix_reads_its_strings_from_the_index() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("s.sdb")).unwrap();
    db.set_sync_on_write(false);
    let words = [
        "",
        "a",
        "ab",
        "abc",
        "ac",
        "b",
        "é",
        "ê",
        "\u{10ffff}",
        "\u{10ffff}b",
    ];
    for n in 0..400usize {
        let word = words[n % words.len()].repeat(1 + n % 3);
        let value = match n % 7 {
            0 => Bson::Symbol(word),
            1 => Bson::Int32(n as i32),
            2 => Bson::Document(doc! { "a": word }),
            _ => Bson::String(word),
        };
        db.put(doc! { "_id": format!("d{n:03}"), "s": value, "n": n as i32 })
            .unwrap();
    }
    db.create_index("by_s", IndexSpec::field("s")).unwrap();
    let mut used = 0;
    for word in words {
        for more in ["", " and s > \"a\"", " and n < 200", " and s prefix \"a\""] {
            let cond = format!("s prefix {}{more}", serde_json::to_string(word).unwrap());
            assert_eq!(
                run(&db, &format!("select * where {cond}")),
                run(&db, &format!("select * where ({cond}) or _id = 1")),
                "{cond}"
            );
            let said = run(&db, &format!("explain count where {cond}"));
            used += usize::from(said.starts_with("index by_s, prefix "));
        }
    }
    assert!(used >= 20, "the index was used only {used} times");
}
