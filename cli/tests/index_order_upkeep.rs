//! `order by` an indexed field with a limit still gives what the sort gives
//! after documents are changed and deleted under an index that was made
//! first, with numbers of every type and symbols among the values.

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

fn value(rng: &mut Rng) -> Bson {
    match rng.below(14) {
        0 => Bson::Null,
        1 => Bson::Int32(rng.below(6) as i32 - 3),
        2 => Bson::Int64(rng.below(6) as i64 - 3),
        3 => Bson::Double(rng.below(6) as f64 - 3.0),
        4 => Bson::Double(rng.below(6) as f64 - 3.5),
        5 => Bson::Double(if rng.below(2) == 0 { f64::NAN } else { -0.0 }),
        6 => Bson::Int64((1 << 53) + rng.below(3) as i64),
        7 => Bson::Double(9_007_199_254_740_992.0),
        8 => Bson::String(format!("s{}", rng.below(4))),
        9 => Bson::Symbol(format!("s{}", rng.below(4))),
        10 => Bson::Boolean(rng.below(2) == 0),
        11 => Bson::DateTime(bson::DateTime::from_millis(rng.below(4) as i64 * 1000)),
        12 => Bson::ObjectId(bson::oid::ObjectId::from_bytes([rng.below(3) as u8; 12])),
        _ => Bson::Double(f64::INFINITY),
    }
}

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn the_index_and_the_sort_agree_while_documents_change() {
    for seed in 1..=6u64 {
        let dir = tempdir().unwrap();
        let with = Database::open(dir.path().join("with.sdb")).unwrap();
        let without = Database::open(dir.path().join("without.sdb")).unwrap();
        with.create_index("ia", IndexSpec::field("a")).unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15));
        for round in 0..40 {
            for _ in 0..10 {
                let id = format!("d{:02}", rng.below(60));
                let d = match rng.below(8) {
                    0 => {
                        with.delete(&id).unwrap();
                        without.delete(&id).unwrap();
                        continue;
                    }
                    1 => doc! { "_id": id.as_str(), "j": round },
                    _ => doc! { "_id": id.as_str(), "a": value(&mut rng), "j": round },
                };
                with.put(d.clone()).unwrap();
                without.put(d).unwrap();
            }
            for limit in [1, 3, 8, 20] {
                for dir in ["", " desc"] {
                    let line = format!("select * order by a{dir} limit {limit}");
                    assert_eq!(run(&with, &line), run(&without, &line), "{line}");
                }
            }
        }
    }
}
