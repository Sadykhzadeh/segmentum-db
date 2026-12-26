//! The order of values in a secondary index, over values chosen to be awkward
//! (numbers around 2^53 and 2^63, subnormals, signed zeros, NaN payloads, strings
//! with NUL bytes and ids that are prefixes of each other, nested documents and
//! arrays, every other type). The reference order is written here, apart from the
//! library, and each answer of the index is compared with sorting and filtering
//! all the documents by it.

mod common;

use std::cmp::Ordering;

use bson::raw::CString;
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Decimal128, Document, Regex, Timestamp, doc, oid::ObjectId};
use common::Rng;
use segmentum::{Database, IndexSpec, MAX_DOCUMENT_DEPTH};
use tempfile::tempdir;

fn rank(v: &Bson) -> u8 {
    match v {
        Bson::MinKey => 0,
        Bson::Null => 1,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => 2,
        Bson::String(_) => 3,
        Bson::Document(_) => 4,
        Bson::Array(_) => 5,
        Bson::Binary(_) => 6,
        Bson::ObjectId(_) => 7,
        Bson::Boolean(_) => 8,
        Bson::DateTime(_) => 9,
        Bson::Timestamp(_) => 10,
        Bson::RegularExpression(_) => 11,
        Bson::Decimal128(_) => 12,
        Bson::Undefined => 13,
        Bson::MaxKey => 14,
        other => panic!("not made by this test: {other:?}"),
    }
}

/// A finite non-zero number as sign, odd-or-not mantissa and exponent: `m * 2^e`.
enum Num {
    Nan,
    NegInf,
    Finite { negative: bool, m: u128, e: i32 },
    PosInf,
}

fn num(v: &Bson) -> Num {
    let (negative, m, e) = match v {
        Bson::Int32(n) => (*n < 0, u128::from(n.unsigned_abs()), 0),
        Bson::Int64(n) => (*n < 0, u128::from(n.unsigned_abs()), 0),
        Bson::Double(f) => {
            if f.is_nan() {
                return Num::Nan;
            }
            if f.is_infinite() {
                return if *f < 0.0 { Num::NegInf } else { Num::PosInf };
            }
            let bits = f.to_bits();
            let fraction = u128::from(bits & ((1 << 52) - 1));
            let exponent = ((bits >> 52) & 0x7ff) as i32;
            if exponent == 0 {
                (*f < 0.0 || bits >> 63 == 1, fraction, -1074)
            } else {
                (bits >> 63 == 1, fraction | (1 << 52), exponent - 1075)
            }
        }
        _ => unreachable!(),
    };
    Num::Finite { negative, m, e }
}

fn cmp_numbers(a: &Bson, b: &Bson) -> Ordering {
    use Num::*;
    match (num(a), num(b)) {
        (Nan, Nan) => Ordering::Equal,
        (Nan, _) => Ordering::Less,
        (_, Nan) => Ordering::Greater,
        (NegInf, NegInf) | (PosInf, PosInf) => Ordering::Equal,
        (NegInf, _) | (_, PosInf) => Ordering::Less,
        (_, NegInf) | (PosInf, _) => Ordering::Greater,
        (
            Finite {
                negative: na,
                m: ma,
                e: ea,
            },
            Finite {
                negative: nb,
                m: mb,
                e: eb,
            },
        ) => {
            let sign = |n: bool, m: u128| {
                if m == 0 {
                    0
                } else if n {
                    -1
                } else {
                    1
                }
            };
            let (sa, sb) = (sign(na, ma), sign(nb, mb));
            if sa != sb {
                return sa.cmp(&sb);
            }
            if sa == 0 {
                return Ordering::Equal;
            }
            // Same sign: compare magnitudes, by the position of the top bit
            // and then by the bits aligned to it.
            let top = |m: u128, e: i32| (128 - m.leading_zeros() as i32) + e;
            let (ta, tb) = (top(ma, ea), top(mb, eb));
            let magnitude = if ta != tb {
                ta.cmp(&tb)
            } else {
                let (xa, xb) = (ma << ma.leading_zeros(), mb << mb.leading_zeros());
                xa.cmp(&xb)
            };
            if sa < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        }
    }
}

fn compare(a: &Bson, b: &Bson) -> Ordering {
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Bson::String(x), Bson::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
        (Bson::DateTime(x), Bson::DateTime(y)) => x.timestamp_millis().cmp(&y.timestamp_millis()),
        (Bson::ObjectId(x), Bson::ObjectId(y)) => x.bytes().cmp(&y.bytes()),
        (Bson::Timestamp(x), Bson::Timestamp(y)) => {
            (x.time, x.increment).cmp(&(y.time, y.increment))
        }
        (Bson::Binary(x), Bson::Binary(y)) => u8::from(x.subtype)
            .cmp(&u8::from(y.subtype))
            .then_with(|| x.bytes.cmp(&y.bytes)),
        (Bson::RegularExpression(x), Bson::RegularExpression(y)) => x
            .pattern
            .as_str()
            .as_bytes()
            .cmp(y.pattern.as_str().as_bytes())
            .then_with(|| {
                x.options
                    .as_str()
                    .as_bytes()
                    .cmp(y.options.as_str().as_bytes())
            }),
        (Bson::Decimal128(x), Bson::Decimal128(y)) => x.bytes().cmp(&y.bytes()),
        (Bson::Array(x), Bson::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                let order = compare(p, q);
                if order != Ordering::Equal {
                    return order;
                }
            }
            x.len().cmp(&y.len())
        }
        (Bson::Document(x), Bson::Document(y)) => {
            for ((kx, vx), (ky, vy)) in x.iter().zip(y.iter()) {
                let order = kx
                    .as_bytes()
                    .cmp(ky.as_bytes())
                    .then_with(|| compare(vx, vy));
                if order != Ordering::Equal {
                    return order;
                }
            }
            x.len().cmp(&y.len())
        }
        (x, y) if rank(x) == 2 => cmp_numbers(x, y),
        _ => Ordering::Equal,
    })
}

fn numbers() -> Vec<Bson> {
    let p53 = 1i64 << 53;
    let mut out = vec![
        Bson::Int32(0),
        Bson::Int32(1),
        Bson::Int32(-1),
        Bson::Int32(i32::MIN),
        Bson::Int32(i32::MAX),
        Bson::Int64(0),
        Bson::Int64(p53),
        Bson::Int64(p53 + 1),
        Bson::Int64(p53 - 1),
        Bson::Int64(-p53),
        Bson::Int64(-p53 - 1),
        Bson::Int64(i64::MIN),
        Bson::Int64(i64::MIN + 1),
        Bson::Int64(i64::MAX),
        Bson::Int64(i64::MAX - 1),
        Bson::Int64(1 << 62),
        Bson::Double(0.0),
        Bson::Double(-0.0),
        Bson::Double(1.0),
        Bson::Double(-1.0),
        Bson::Double(0.5),
        Bson::Double(-0.5),
        Bson::Double(p53 as f64),
        Bson::Double(p53 as f64 + 2.0),
        Bson::Double(-(p53 as f64)),
        Bson::Double(9_223_372_036_854_775_808.0),
        Bson::Double(-9_223_372_036_854_775_808.0),
        Bson::Double(9_223_372_036_854_774_784.0),
        Bson::Double(f64::MAX),
        Bson::Double(f64::MIN),
        Bson::Double(f64::MIN_POSITIVE),
        Bson::Double(-f64::MIN_POSITIVE),
        Bson::Double(f64::from_bits(1)),
        Bson::Double(-f64::from_bits(1)),
        Bson::Double(f64::from_bits(0x000f_ffff_ffff_ffff)),
        Bson::Double(f64::EPSILON),
        Bson::Double(f64::INFINITY),
        Bson::Double(f64::NEG_INFINITY),
        Bson::Double(f64::NAN),
        Bson::Double(-f64::NAN),
        Bson::Double(f64::from_bits(0x7ff8_0000_0000_0001)),
        Bson::Double(f64::from_bits(0xfff0_0000_0000_0001)),
    ];
    for i in [3i64, 255, 256, 65_535, 65_536, 1 << 31, 1 << 32] {
        out.push(Bson::Int64(i));
        out.push(Bson::Int64(-i));
        out.push(Bson::Double(i as f64));
        out.push(Bson::Double(i as f64 + 0.5));
        out.push(Bson::Double(-(i as f64) - 0.5));
    }
    out
}

fn scalars() -> Vec<Bson> {
    let mut out = numbers();
    out.extend([Bson::MinKey, Bson::MaxKey, Bson::Null, Bson::Undefined]);
    for s in [
        "",
        "a",
        "a\0",
        "a\0\0",
        "\0",
        "\0a",
        "ab",
        "b",
        "\u{7f}",
        "\u{80}",
        "\u{ff}",
        "\u{7ff}",
        "\u{800}",
        "\u{ffff}",
        "\u{10000}",
        "\u{10ffff}",
        "\u{10ffff}\u{10ffff}",
        "\u{10ffff}\0",
        "\u{ff}\u{ff}\u{ff}",
    ] {
        out.push(Bson::String(s.to_string()));
    }
    for (subtype, bytes) in [
        (BinarySubtype::Generic, vec![]),
        (BinarySubtype::Generic, vec![0]),
        (BinarySubtype::Generic, vec![0, 0]),
        (BinarySubtype::Generic, vec![0, 1]),
        (BinarySubtype::Generic, vec![255]),
        (BinarySubtype::Generic, vec![255, 255]),
        (BinarySubtype::Function, vec![]),
        (BinarySubtype::Uuid, vec![0; 16]),
        (BinarySubtype::UserDefined(0x80), vec![]),
        (BinarySubtype::UserDefined(0xff), vec![0]),
    ] {
        out.push(Bson::Binary(Binary { subtype, bytes }));
    }
    for bytes in [
        [0u8; 12],
        [1; 12],
        [255; 12],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
    ] {
        out.push(Bson::ObjectId(ObjectId::from_bytes(bytes)));
    }
    out.push(Bson::Boolean(false));
    out.push(Bson::Boolean(true));
    for ms in [i64::MIN, -1_000_000_000_000, -1, 0, 1, i64::MAX] {
        out.push(Bson::DateTime(bson::DateTime::from_millis(ms)));
    }
    for (time, increment) in [
        (0, 0),
        (0, 1),
        (1, 0),
        (1, u32::MAX),
        (u32::MAX, 0),
        (u32::MAX, u32::MAX),
    ] {
        out.push(Bson::Timestamp(Timestamp { time, increment }));
    }
    for (pattern, options) in [("", ""), ("a", ""), ("a", "i"), ("ab", ""), ("b", "im")] {
        out.push(Bson::RegularExpression(Regex {
            pattern: CString::try_from(pattern.to_string()).unwrap(),
            options: CString::try_from(options.to_string()).unwrap(),
        }));
    }
    for bytes in [[0u8; 16], [1; 16], [255; 16]] {
        out.push(Bson::Decimal128(Decimal128::from_bytes(bytes)));
    }
    out
}

fn random_value(rng: &mut Rng, pool: &[Bson], depth: u32) -> Bson {
    let pick = |rng: &mut Rng| pool[rng.below(pool.len() as u64) as usize].clone();
    if depth == 0 {
        return pick(rng);
    }
    match rng.below(8) {
        0 => Bson::Array(
            (0..rng.below(4))
                .map(|_| random_value(rng, pool, depth - 1))
                .collect(),
        ),
        1 => {
            let mut inner = Document::new();
            for _ in 0..rng.below(4) {
                let name = ["a", "b", "a\u{1}", "ab", "", "\u{ff}"][rng.below(6) as usize];
                inner.insert(name, random_value(rng, pool, depth - 1));
            }
            Bson::Document(inner)
        }
        _ => pick(rng),
    }
}

/// A value in `levels` documents and arrays, each with something before or after
/// the next one, so that two of these part at any of the levels or at none.
fn nested_value(rng: &mut Rng, pool: &[Bson], levels: usize) -> Bson {
    let mut value = pool[rng.below(pool.len() as u64) as usize].clone();
    for _ in 0..levels {
        value = match rng.below(12) {
            0 => Bson::Array(vec![value, Bson::Int32(0)]),
            1 => Bson::Document(doc! { "a": value, "b": 0 }),
            2 => Bson::Document(doc! { "": value }),
            n if n < 7 => Bson::Array(vec![value]),
            _ => Bson::Document(doc! { "a": value }),
        };
    }
    value
}

fn ids_of(scan: impl Iterator<Item = segmentum::Result<(String, Document)>>) -> Vec<String> {
    scan.map(|item| item.unwrap().0).collect()
}

fn id_for(i: usize) -> String {
    // Ids that are prefixes of each other and that end in bytes a key might.
    format!("{}{}", ["v", "v0", "v\0", "v\u{ff}", "vv"][i % 5], i)
}

fn expected(docs: &[(String, Bson)], keep: impl Fn(&Bson) -> bool) -> Vec<String> {
    let mut hit: Vec<&(String, Bson)> = docs.iter().filter(|(_, v)| keep(v)).collect();
    hit.sort_by(|(ia, a), (ib, b)| compare(a, b).then_with(|| ia.as_bytes().cmp(ib.as_bytes())));
    hit.into_iter().map(|(id, _)| id.clone()).collect()
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let pool = scalars();
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("values.sdb")).unwrap();
    db.create_index("by_v", IndexSpec::field("v")).unwrap();
    let mut docs: Vec<(String, Bson)> = Vec::new();
    // Every scalar once, so that each is compared with each, then random
    // documents and arrays made of them.
    let mut values: Vec<Bson> = pool.clone();
    for _ in 0..300 {
        values.push(random_value(&mut rng, &pool, 3));
    }
    // Some of the same shape but for the innermost value.
    for levels in [5, 50, MAX_DOCUMENT_DEPTH - 1] {
        for shape in 0..8 {
            for _ in 0..3 {
                let innermost = pool[rng.below(pool.len() as u64) as usize].clone();
                let mut shape = Rng::new(seed.wrapping_add(shape));
                values.push(nested_value(&mut shape, &[innermost], levels));
            }
        }
    }
    for (i, value) in values.into_iter().enumerate() {
        let id = id_for(i);
        db.insert(doc! { "_id": id.as_str(), "v": value.clone() })
            .unwrap();
        docs.push((id, value));
    }

    assert_eq!(
        ids_of(db.scan_index("by_v", ..).unwrap()),
        expected(&docs, |_| true),
        "the whole index"
    );
    let mut backwards = ids_of(db.scan_index("by_v", ..).unwrap().rev());
    backwards.reverse();
    assert_eq!(
        backwards,
        expected(&docs, |_| true),
        "the whole index, reversed"
    );

    for _ in 0..300 {
        let a = docs[rng.below(docs.len() as u64) as usize].1.clone();
        let b = docs[rng.below(docs.len() as u64) as usize].1.clone();
        assert_eq!(
            ids_of(db.find_by("by_v", &a).unwrap()),
            expected(&docs, |v| compare(v, &a).is_eq()),
            "find_by {a:?}"
        );
        assert_eq!(
            ids_of(db.scan_index("by_v", a.clone()..=b.clone()).unwrap()),
            if compare(&a, &b).is_gt() {
                Vec::new()
            } else {
                expected(&docs, |v| compare(v, &a).is_ge() && compare(v, &b).is_le())
            },
            "{a:?} to {b:?}"
        );
        if compare(&a, &b).is_lt() {
            let range = (
                std::ops::Bound::Excluded(a.clone()),
                std::ops::Bound::Excluded(b.clone()),
            );
            assert_eq!(
                ids_of(db.scan_index("by_v", range).unwrap()),
                expected(&docs, |v| compare(v, &a).is_gt() && compare(v, &b).is_lt()),
                "{a:?} to {b:?}, exclusive"
            );
        }
    }
    // The same after a reopen, which builds the index from the documents.
    drop(db);
    let db = Database::open(dir.path().join("values.sdb")).unwrap();
    assert_eq!(
        ids_of(db.scan_index("by_v", ..).unwrap()),
        expected(&docs, |_| true),
        "after a reopen"
    );
}

#[test]
fn awkward_values_are_in_the_documented_order_seed_1() {
    run(1);
}

#[test]
fn awkward_values_are_in_the_documented_order_seed_2() {
    run(0x9e37_79b9_7f4a_7c15);
}
