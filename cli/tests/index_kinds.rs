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
        1 | 2 => Bson::Int32(rng.below(6) as i32),
        3 => Bson::Double(rng.below(6) as f64 + 0.5),
        4 => Bson::String(format!("s{}", rng.below(4))),
        _ => Bson::Boolean(rng.below(2) == 0),
    }
}

fn json(v: &Bson) -> String {
    v.clone().into_relaxed_extjson().to_string()
}

fn atom(rng: &mut Rng, depth: u32) -> String {
    let ops = ["=", "!=", "<", "<=", ">", ">="];
    match rng.below(9) {
        0..=2 => {
            let f = ["a", "b", "tags.0", "n.x"][rng.below(4) as usize];
            format!("{f} {} {}", ops[rng.below(6) as usize], json(&scalar(rng)))
        }
        3 => format!("tags contains {}", json(&scalar(rng))),
        4 => format!("tags = {}", json(&scalar(rng))),
        5 => format!(
            "{} exists",
            ["a", "b", "tags", "items"][rng.below(4) as usize]
        ),
        6 if depth < 2 => format!("items any ({})", expr(rng, depth + 1, true)),
        7 => format!("s prefix \"s{}\"", rng.below(3)),
        _ => format!("a {} {}", ops[rng.below(6) as usize], json(&scalar(rng))),
    }
}

fn expr(rng: &mut Rng, depth: u32, inner: bool) -> String {
    if inner {
        // Inside `any` the paths are those of the item.
        let f = ["sku", "qty"][rng.below(2) as usize];
        let one = |rng: &mut Rng| {
            format!(
                "{f} {} {}",
                ["=", ">", "<="][rng.below(3) as usize],
                json(&scalar(rng))
            )
        };
        return match rng.below(3) {
            0 => one(rng),
            1 => format!("{} and {}", one(rng), one(rng)),
            _ => format!("not {}", one(rng)),
        };
    }
    match rng.below(6) {
        0 => format!("{} and {}", atom(rng, depth), atom(rng, depth)),
        1 => format!("{} or {}", atom(rng, depth), atom(rng, depth)),
        2 => format!("not {}", atom(rng, depth)),
        3 => format!(
            "{} and ({} or not {})",
            atom(rng, depth),
            atom(rng, depth),
            atom(rng, depth)
        ),
        4 => format!("not ({} and {})", atom(rng, depth), atom(rng, depth)),
        _ => atom(rng, depth),
    }
}

#[test]
fn random_expressions_give_the_same_rows_with_and_without_indexes() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path());
    let mut rng = Rng(0x2545f4914f6cdd1d);
    for n in 0..400 {
        let mut d = doc! { "_id": format!("r{n:04}") };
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
        if rng.below(2) == 0 {
            let items: Vec<Bson> = (0..rng.below(3))
                .map(|_| {
                    if rng.below(5) == 0 {
                        scalar(&mut rng)
                    } else {
                        Bson::Document(doc! { "sku": scalar(&mut rng), "qty": scalar(&mut rng) })
                    }
                })
                .collect();
            d.insert("items", items);
        }
        d.insert("s", format!("s{}", rng.below(4)));
        d.insert("n", doc! { "x": scalar(&mut rng) });
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("ia", IndexSpec::field("a")).unwrap();
    with.create_index("ib", IndexSpec::field("b")).unwrap();
    with.create_index("inx", IndexSpec::field("n.x")).unwrap();
    with.create_index("it", IndexSpec::field("tags").multikey())
        .unwrap();
    with.create_index("iab", IndexSpec::fields(["a", "b"]))
        .unwrap();
    let mut used = 0;
    for _ in 0..1500 {
        let cond = expr(&mut rng, 0, false);
        let tail = [
            "",
            " limit 5",
            " order by a desc limit 7",
            " fields a, tags",
        ][rng.below(4) as usize];
        for cmd in ["select *", "count"] {
            if cmd == "count" && !tail.is_empty() && tail != " limit 5" {
                continue;
            }
            let line = format!("{cmd} where {cond}{tail}");
            assert_eq!(run(&with, &line), run(&without, &line), "{line}");
        }
        if run(&with, &format!("explain select * where {cond}")).starts_with("index") {
            used += 1;
        }
    }
    assert!(used > 100, "the index was used only {used} times");
}

#[test]
fn numbers_at_the_limits_are_found_through_an_index_as_by_a_scan() {
    let dir = tempdir().unwrap();
    let (with, without) = pair(dir.path());
    let extremes = [
        Bson::Int32(i32::MIN),
        Bson::Int32(i32::MAX),
        Bson::Int64(i64::MIN),
        Bson::Int64(i64::MAX),
        Bson::Int64(i64::MAX - 1),
        Bson::Int64(1 << 53),
        Bson::Int64((1 << 53) + 1),
        Bson::Double(9_007_199_254_740_992.0),
        Bson::Double(9_223_372_036_854_775_808.0),
        Bson::Double(-9_223_372_036_854_775_808.0),
        Bson::Double(f64::MAX),
        Bson::Double(f64::MIN),
        Bson::Double(f64::INFINITY),
        Bson::Double(f64::NEG_INFINITY),
        Bson::Double(f64::NAN),
        Bson::Double(0.0),
        Bson::Double(-0.0),
        Bson::Int32(0),
        Bson::Double(f64::MIN_POSITIVE),
        Bson::Double(5e-324),
    ];
    for n in 0..300 {
        let mut d = doc! { "_id": format!("x{n:03}"), "n": format!("s{n}") };
        if let Some(v) = extremes.get(n) {
            d.insert("n", v.clone());
        }
        with.put(d.clone()).unwrap();
        without.put(d).unwrap();
    }
    with.create_index("i", IndexSpec::field("n")).unwrap();
    let literals = [
        "-9223372036854775808",
        "9223372036854775807",
        "9223372036854775806",
        "9007199254740992",
        "9007199254740993",
        "9223372036854775808.0",
        "-9223372036854775808.0",
        "1e308",
        "-1.7976931348623157e308",
        "0",
        "0.0",
        "-0.0",
        "5e-324",
        "2.2250738585072014e-308",
        "{\"$numberDouble\":\"NaN\"}",
        "{\"$numberDouble\":\"Infinity\"}",
        "{\"$numberDouble\":\"-Infinity\"}",
        "{\"$numberLong\":\"9223372036854775807\"}",
        "{\"$numberDecimal\":\"9007199254740993\"}",
    ];
    let mut used = 0;
    for lit in literals {
        for op in ["=", "<", "<=", ">", ">="] {
            let line = format!("select * where n {op} {lit}");
            assert_eq!(run(&with, &line), run(&without, &line), "{line}");
            let line = format!("count where n {op} {lit} and n {op} {lit}");
            assert_eq!(run(&with, &line), run(&without, &line), "{line}");
            let explain = run(&with, &format!("explain select * where n {op} {lit}"));
            if explain.starts_with("index") {
                used += 1;
            }
        }
    }
    assert!(used > 30, "the index was used only {used} times");
}

#[test]
fn explain_names_the_index_for_scan_and_count_and_says_full_scan_for_a_wide_range() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("x.sdb")).unwrap();
    for n in 0..100 {
        db.put(doc! { "_id": format!("p{n:03}"), "n": n, "a.b": n, "x": { "y.z": 1, "w": { "v": n } } })
            .unwrap();
    }
    db.create_index("i", IndexSpec::field("n")).unwrap();
    let tail = ": 10 of 100 documents are read, and the other conditions are tested on each";
    assert_eq!(
        run(&db, "explain scan p0 where n >= 90"),
        format!("index i, range >= 90 (on n){tail}")
    );
    assert_eq!(
        run(&db, "explain count where n >= 90 limit 3"),
        format!("index i, range >= 90 (on n){tail}")
    );
    // Half of the documents: a full scan reads them faster.
    assert_eq!(run(&db, "explain select * where n >= 50"), "full scan");
    assert_eq!(run(&db, "explain scan p where n >= 21"), "full scan");
    assert_eq!(
        run(&db, "explain count where n >= 80"),
        "index i, range >= 80 (on n): 20 of 100 documents are read, and the other conditions are tested on each"
    );

    // Names with dots are shown as written and read as one name.
    assert_eq!(
        run(&db, "select p007 fields \"a.b\", x.w.v"),
        "{\"_id\":\"p007\",\"a.b\":7,\"x.w.v\":7}"
    );
    let table = run(&db, "select * where n = 7 fields \"a.b\", x.w.v");
    assert!(table.contains("a.b: 7, x.w.v: 7"), "{table}");
}

#[test]
fn a_compound_index_gives_what_a_full_scan_gives() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("c.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for n in 0..600 {
        let mut d = doc! { "_id": format!("d{:04}", (n * 7) % 600) };
        if rng.below(8) != 0 {
            d.insert("a", scalar(&mut rng));
        }
        if rng.below(4) != 0 {
            d.insert("b", scalar(&mut rng));
        }
        if rng.below(4) != 0 {
            d.insert("n", doc! { "x": scalar(&mut rng) });
        }
        db.put(d).unwrap();
    }
    db.create_index("iabx", IndexSpec::fields(["a", "b", "n.x"]))
        .unwrap();
    let fields = ["a", "b", "n.x"];
    let mut used = 0;
    for _ in 0..600 {
        let mut parts = Vec::new();
        for _ in 0..2 + rng.below(3) {
            let field = fields[rng.below(3) as usize];
            parts.push(match rng.below(8) {
                0 => format!("{field} exists"),
                1..=4 => format!("{field} = {}", json(&scalar(&mut rng))),
                n => {
                    let op = ["!=", ">", "<="][n as usize - 5];
                    // Null has no order.
                    let value = match scalar(&mut rng) {
                        Bson::Null => Bson::Int32(3),
                        value => value,
                    };
                    format!("{field} {op} {}", json(&value))
                }
            });
        }
        let cond = parts.join(" and ");
        // The `or` keeps every index out of it, and matches nothing.
        let every = format!("({cond}) or _id = 1");
        for tail in ["", " limit 3"] {
            assert_eq!(
                run(&db, &format!("select * where {cond}{tail}")),
                run(&db, &format!("select * where {every}{tail}")),
                "{cond}{tail}"
            );
        }
        used += usize::from(run(&db, &format!("explain count where {cond}")).starts_with("index"));
    }
    assert!(used > 50, "the index was used only {used} times");
}

#[test]
fn a_compound_index_is_used_when_every_field_is_asked_for() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("p.sdb")).unwrap();
    db.set_sync_on_write(false);
    for n in 0..200 {
        db.put(doc! { "_id": format!("p{n:03}"), "city": n % 10, "age": n / 10 })
            .unwrap();
    }
    db.create_index("by_place", IndexSpec::fields(["city", "age"]))
        .unwrap();
    for (cond, said) in [
        (
            "age = 3 and city = 4",
            "index by_place, = 4, 3 (on city, age): 1 of 200",
        ),
        (
            "city = 4 and age >= 15",
            "index by_place, = 4 and range >= 15 (on city, age): 5 of 200",
        ),
        (
            "city = 4 and age exists",
            "index by_place, = 4 (on city, age): 20 of 200",
        ),
        (
            "city > 8 and age exists",
            "index by_place, range > 8 (on city, age): 20 of 200",
        ),
    ] {
        let out = run(&db, &format!("explain count where {cond}"));
        assert!(out.starts_with(said), "{cond}: {out}");
    }
    // A document without an age is not in the index, and these match one.
    for cond in [
        "city = 4",
        "city = 4 and age != 3",
        "age = 3",
        "city = 4 and not age = 3",
    ] {
        let out = run(&db, &format!("explain count where {cond}"));
        assert_eq!(out, "full scan", "{cond}");
    }
}

#[test]
fn contains_reads_a_multikey_index() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("t.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    // Arrays and documents among the items, and numbers inside those.
    let item = |rng: &mut Rng| match rng.below(12) {
        0 => Bson::Array(vec![scalar(rng)]),
        1 => Bson::Document(doc! { "x": rng.below(3) as i32, "y": 1 }),
        2 => Bson::Document(doc! { "y": 1, "x": rng.below(3) as i32 }),
        3 => Bson::Int64(rng.below(6) as i64),
        4 => Bson::Double(rng.below(6) as f64),
        5 => Bson::Symbol(format!("s{}", rng.below(4))),
        _ => scalar(rng),
    };
    for n in 0..600 {
        let mut d = doc! { "_id": format!("d{:04}", (n * 7) % 600) };
        match rng.below(12) {
            0 => {}
            1 => {
                d.insert("m", scalar(&mut rng));
            }
            _ => {
                let items: Vec<Bson> = (0..rng.below(4)).map(|_| item(&mut rng)).collect();
                d.insert("m", items);
            }
        }
        db.put(d).unwrap();
    }
    db.create_index("im", IndexSpec::field("m").multikey())
        .unwrap();
    let mut used = 0;
    for _ in 0..200 {
        let mut cond = format!("m contains {}", json(&item(&mut rng)));
        if rng.below(3) == 0 {
            cond = format!("{cond} and m contains {}", json(&item(&mut rng)));
        }
        for command in ["select *", "count"] {
            assert_eq!(
                run(&db, &format!("{command} where {cond}")),
                run(&db, &format!("{command} where ({cond}) or _id = 1")),
                "{cond}"
            );
        }
        used += usize::from(run(&db, &format!("explain count where {cond}")).starts_with("index"));
    }
    assert!(used > 50, "the index was used only {used} times");

    let out = run(&db, "explain select where m contains 5.5");
    assert!(out.starts_with("index im, contains 5.5 (on m): "), "{out}");
    // An index on the arrays themselves does not know their items.
    db.drop_index("im").unwrap();
    db.create_index("whole", IndexSpec::field("m")).unwrap();
    assert_eq!(run(&db, "explain select where m contains 5.5"), "full scan");
}
