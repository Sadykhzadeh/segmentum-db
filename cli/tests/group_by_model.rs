//! `group by` and `distinct by` against a plain model: classes of equal values,
//! counted in the order `order by` gives.

use std::collections::BTreeMap;

use bson::{Bson, doc};
use segmentum::Database;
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

/// Rank, then the value within the rank, as the README orders them.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Debug)]
enum Class {
    Null,
    Num(i64),
    Str(String),
    Bool(bool),
    Missing,
}

fn value(rng: &mut Rng) -> Option<(Bson, Class)> {
    let n = rng.below(5) as i64 - 2;
    Some(match rng.below(12) {
        0 => return None,
        1 => (Bson::Null, Class::Null),
        2 => (Bson::Int32(n as i32), Class::Num(n * 2)),
        3 => (Bson::Int64(n), Class::Num(n * 2)),
        4 => (Bson::Double(n as f64), Class::Num(n * 2)),
        5 => (Bson::Double(n as f64 + 0.5), Class::Num(n * 2 + 1)),
        6 | 7 => {
            let s = ["", "a", "b", "(missing)"][rng.below(4) as usize];
            (Bson::String(s.into()), Class::Str(s.into()))
        }
        8 => {
            let b = rng.below(2) == 0;
            (Bson::Boolean(b), Class::Bool(b))
        }
        _ => (Bson::Int32(n as i32), Class::Num(n * 2)),
    })
}

fn rows(out: &str) -> Vec<Vec<String>> {
    out.lines()
        .filter(|l| l.starts_with('│'))
        .skip(1)
        .map(|l| {
            let cells: Vec<&str> = l.split('│').collect();
            cells[1..cells.len() - 1]
                .iter()
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect()
}

fn label(class: &Class) -> String {
    match class {
        Class::Null => "null".into(),
        Class::Num(twice) => {
            let f = *twice as f64 / 2.0;
            if f.fract() == 0.0 {
                format!("{}", f as i64)
            } else {
                format!("{f}")
            }
        }
        Class::Str(s) => format!("\"{s}\""),
        Class::Bool(b) => b.to_string(),
        Class::Missing => "(missing)".into(),
    }
}

type Keep = fn(i64) -> bool;

/// A group of equal numbers shows the first one seen, so `-1.0` and `-1`
/// are the same group: both are written the way the model writes it.
fn same_number(shown: &str) -> String {
    match shown.parse::<f64>() {
        Ok(f) if f.fract() == 0.0 => format!("{}", f as i64),
        _ => shown.to_string(),
    }
}

#[test]
fn group_by_and_distinct_by_match_a_plain_model() {
    for seed in 1..=30u64 {
        for indexed in [false, true] {
            let mut rng = Rng(seed * 7919 + 13);
            let dir = tempdir().unwrap();
            let db = Database::open(dir.path().join("g.sdb")).unwrap();
            if indexed {
                execute_command(&db, "index create iw on w").unwrap();
            }
            let mut model: Vec<(i64, Class)> = Vec::new();
            for n in 0..(20 + rng.below(40)) {
                let w = rng.below(3) as i64;
                let mut d = doc! { "_id": format!("d{n:03}"), "w": w as i32 };
                let class = match value(&mut rng) {
                    Some((v, c)) => {
                        d.insert("v", v);
                        c
                    }
                    None => Class::Missing,
                };
                db.insert(d).unwrap();
                model.push((w, class));
            }
            let filters: [(&str, Keep); 3] = [
                ("", |_| true),
                (" where w = 1", |w| w == 1),
                (" where w >= 1", |w| w >= 1),
            ];
            for (clause, keep) in filters {
                let mut groups: BTreeMap<Class, usize> = BTreeMap::new();
                for (w, c) in &model {
                    if keep(*w) {
                        *groups.entry(c.clone()).or_default() += 1;
                    }
                }
                let want: Vec<(String, String)> = groups
                    .iter()
                    .map(|(c, n)| (label(c), n.to_string()))
                    .collect();
                let ctx = format!("seed {seed} indexed {indexed} '{clause}'");
                let out = execute_command(&db, &format!("group by v{clause}")).unwrap();
                let got: Vec<(String, String)> = rows(&out)
                    .into_iter()
                    .map(|r| (same_number(&r[0]), r[1].clone()))
                    .collect();
                if want.is_empty() {
                    assert!(out.starts_with("No "), "{ctx}: {out}");
                    continue;
                }
                assert_eq!(got, want, "{ctx}");
                let out = execute_command(&db, &format!("distinct by v{clause}")).unwrap();
                let got: Vec<String> = rows(&out).into_iter().map(|r| same_number(&r[0])).collect();
                let want: Vec<String> = want.into_iter().map(|(l, _)| l).collect();
                assert_eq!(got, want, "distinct {ctx}");
                let out = execute_command(&db, &format!("group by v{clause} limit 2")).unwrap();
                assert_eq!(rows(&out).len(), want.len().min(2), "limit {ctx}");
            }
        }
    }
}
