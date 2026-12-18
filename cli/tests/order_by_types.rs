//! `order by` over documents of every BSON type gives the order the README
//! describes, checked against a small reference sorter.

use bson::{Bson, doc};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use std::cmp::Ordering;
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

fn value(rng: &mut Rng) -> Bson {
    match rng.below(22) {
        0 => Bson::Null,
        1 => Bson::Int32(rng.below(7) as i32 - 3),
        2 => Bson::Int64(rng.below(7) as i64 - 3),
        3 => Bson::Double(rng.below(7) as f64 - 3.0),
        4 => Bson::Double(rng.below(7) as f64 - 3.5),
        5 => Bson::Double(f64::NAN),
        6 => Bson::Double(-0.0),
        7 => Bson::Int64(i64::MAX - rng.below(2) as i64),
        8 => Bson::Double(9_223_372_036_854_775_808.0),
        9 | 10 => Bson::String(format!("s{}", rng.below(5))),
        11 => Bson::Symbol(format!("s{}", rng.below(5))),
        12 => Bson::Document(doc! { "k": rng.below(3) as i32 }),
        13 => Bson::Array(vec![Bson::Int32(rng.below(3) as i32)]),
        14 => Bson::ObjectId(bson::oid::ObjectId::from_bytes([rng.below(4) as u8; 12])),
        15 => Bson::Boolean(rng.below(2) == 0),
        16 => Bson::DateTime(bson::DateTime::from_millis(
            rng.below(4) as i64 * 1000 - 1000,
        )),
        17 => Bson::Timestamp(bson::Timestamp {
            time: rng.below(3) as u32,
            increment: 1,
        }),
        18 => Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![rng.below(3) as u8],
        }),
        19 => Bson::MinKey,
        20 => Bson::MaxKey,
        _ => Bson::Undefined,
    }
}

/// The README's order: null, numbers (a NaN first, by value), strings, then
/// documents, arrays, ObjectIds, booleans, dates, and the rest tied.
fn rank(v: Option<&Bson>) -> u8 {
    match v {
        None => 99,
        Some(Bson::Null) => 1,
        Some(Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)) => 2,
        Some(Bson::String(_) | Bson::Symbol(_)) => 3,
        Some(Bson::Document(_)) => 4,
        Some(Bson::Array(_)) => 5,
        Some(Bson::ObjectId(_)) => 6,
        Some(Bson::Boolean(_)) => 7,
        Some(Bson::DateTime(_)) => 8,
        Some(_) => 9,
    }
}

/// Exact comparison of two numbers; the test's values are whole or half
/// numbers, or 2^63, so an i128 scaled by two is exact.
fn exact(v: &Bson) -> Option<i128> {
    match v {
        Bson::Int32(n) => Some(i128::from(*n) * 2),
        Bson::Int64(n) => Some(i128::from(*n) * 2),
        Bson::Double(d) if !d.is_nan() => Some((*d * 2.0) as i128),
        _ => None,
    }
}

fn compare(a: Option<&Bson>, b: Option<&Bson>) -> Ordering {
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Some(x), Some(y)) => match ra {
            2 => match (exact(x), exact(y)) {
                (Some(p), Some(q)) => p.cmp(&q),
                (None, None) => Ordering::Equal,
                (None, _) => Ordering::Less,
                _ => Ordering::Greater,
            },
            3 => text(x).cmp(text(y)),
            6 => match (x, y) {
                (Bson::ObjectId(p), Bson::ObjectId(q)) => p.bytes().cmp(&q.bytes()),
                _ => unreachable!(),
            },
            7 => match (x, y) {
                (Bson::Boolean(p), Bson::Boolean(q)) => p.cmp(q),
                _ => unreachable!(),
            },
            8 => match (x, y) {
                (Bson::DateTime(p), Bson::DateTime(q)) => {
                    p.timestamp_millis().cmp(&q.timestamp_millis())
                }
                _ => unreachable!(),
            },
            _ => Ordering::Equal,
        },
        _ => Ordering::Equal,
    }
}

fn text(v: &Bson) -> &str {
    match v {
        Bson::String(s) | Bson::Symbol(s) => s,
        _ => unreachable!(),
    }
}

fn ids(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| l.starts_with("│ ") && !l.starts_with("│ _id"))
        .map(|l| l[4..].split_whitespace().next().unwrap().to_string())
        .collect()
}

#[test]
fn order_by_matches_the_documented_order_for_every_type() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("o.sdb")).unwrap();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut rows: Vec<(String, Option<Bson>)> = Vec::new();
    for n in 0..300 {
        let id = format!("d{n:03}");
        let mut d = doc! { "_id": id.clone() };
        let v = (rng.below(10) != 0).then(|| value(&mut rng));
        if let Some(v) = &v {
            d.insert("a", v.clone());
        }
        db.put(d).unwrap();
        rows.push((id, v));
    }
    for desc in [false, true] {
        let mut expect: Vec<&(String, Option<Bson>)> = rows.iter().collect();
        // Stable, so equal keys stay in id order; a missing field is last either way.
        expect.sort_by(|x, y| {
            let o = compare(x.1.as_ref(), y.1.as_ref());
            let missing = x.1.is_none() || y.1.is_none();
            if desc && !missing { o.reverse() } else { o }
        });
        let line = format!("select * order by a{}", if desc { " desc" } else { "" });
        let out = execute_command(&db, &line).unwrap();
        let got = ids(&out);
        let want: Vec<String> = expect.iter().map(|r| r.0.clone()).collect();
        if let Some(at) = got.iter().zip(&want).position(|(g, w)| g != w) {
            let show =
                |id: &String| format!("{id}={:?}", rows.iter().find(|r| &r.0 == id).unwrap().1);
            panic!(
                "{line}: at {at} the CLI has {} and the reference {}",
                show(&got[at]),
                show(&want[at])
            );
        }
        assert_eq!(got.len(), want.len());
        for limit in [1, 7, 120, 299] {
            let out = execute_command(&db, &format!("{line} limit {limit}")).unwrap();
            let want: Vec<String> = expect.iter().take(limit).map(|r| r.0.clone()).collect();
            assert_eq!(ids(&out), want, "{line} limit {limit}");
        }
    }
}
