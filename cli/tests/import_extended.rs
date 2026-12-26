//! A line with extended JSON in it is read as `Bson::try_from` reads the same
//! JSON, and refused with the same words, whatever its layout.

use bson::Bson;
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Every kind of value, in canonical and relaxed form.
const VALUES: [&str; 38] = [
    "1",
    "-2.5",
    "\"s\"",
    "null",
    "[]",
    "{}",
    "{\"$numberInt\": \"5\"}",
    "{\"$numberInt\": \"-2147483648\"}",
    "{\"$numberInt\": \"+7\"}",
    "{\"$numberLong\": \"9223372036854775807\"}",
    "{\"\\u0024numberLong\": \"5\"}",
    "{\"$numberLong\": \"5\", \"$numberLong\": \"6\"}",
    "{\"$numberDouble\": \"1.0\"}",
    "{\"$numberDouble\": \"1e400\"}",
    "{\"$numberDouble\": \"5e-324\"}",
    "{\"$numberDouble\": \"-0.0\"}",
    "{\"$numberDouble\": \"NaN\"}",
    "{\"$numberDouble\": \"-NaN\"}",
    "{\"$numberDouble\": \"-Infinity\"}",
    "{\"$numberDouble\": \"inf\"}",
    "{\"$numberDecimal\": \"1.50\"}",
    "{\"$oid\": \"507f1f77bcf86cd799439011\"}",
    "{\"$oid\": \"507F1F77BCF86CD799439011\"}",
    "{\"$date\": {\"$numberLong\": \"-1\"}}",
    "{\"$date\": \"2026-01-02T03:04:05.678Z\"}",
    "{\"$binary\": {\"base64\": \"AQID\", \"subType\": \"00\"}}",
    "{\"$binary\": {\"subType\": \"80\", \"base64\": \"AQID\"}}",
    "{\"$uuid\": \"00112233-4455-6677-8899-aabbccddeeff\"}",
    "{\"$regularExpression\": {\"pattern\": \"a\", \"options\": \"xi\"}}",
    "{\"$timestamp\": {\"t\": 1, \"i\": 2}}",
    "{\"$symbol\": \"s\"}",
    "{\"$code\": \"f\"}",
    "{\"$code\": \"f\", \"$scope\": {\"n\": {\"$numberLong\": \"1\"}}}",
    "{\"$scope\": {\"n\": 1}, \"$code\": \"f\"}",
    "{\"$minKey\": 1}",
    "{\"$maxKey\": 1}",
    "{\"$undefined\": true}",
    "{\"$dbPointer\": {\"$ref\": \"c\", \"$id\": {\"$oid\": \"507f1f77bcf86cd799439011\"}}}",
];

/// Objects with a `$` name that are documents, or errors.
const ODD: [&str; 20] = [
    "{\"$gt\": {\"$numberInt\": \"5\"}}",
    "{\"$gt\": 1, \"$lt\": {\"$date\": {\"$numberLong\": \"5\"}}}",
    "{\"$ref\": \"users\", \"$id\": 5, \"$db\": \"d\"}",
    "{\"a\": 1, \"$b\": {\"$numberInt\": \"5\"}}",
    "{\"$set\": {\"a\": {\"$oid\": \"507f1f77bcf86cd799439011\"}}, \"a\": 1}",
    "{\"$numberInt\": 5}",
    "{\"$numberInt\": \"2147483648\"}",
    "{\"$numberInt\": \" 5\"}",
    "{\"$numberInt\": \"5\", \"a\": 1}",
    "{\"a\": 1, \"$numberInt\": \"5\"}",
    "{\"$numberLong\": \"9223372036854775808\"}",
    "{\"$numberDouble\": \"one\"}",
    "{\"$numberDouble\": 1.5}",
    "{\"$oid\": \"short\"}",
    "{\"$oid\": null}",
    "{\"$date\": {\"$numberLong\": \"x\"}}",
    "{\"$date\": {\"$numberLong\": \"1\", \"a\": 1}}",
    "{\"$date\": {\"$numberInt\": \"1\"}}",
    "{\"$date\": 5}",
    "{\"$numberLong\": {\"$numberLong\": \"5\"}}",
];

fn value(rng: &mut Rng, depth: usize, odd: bool) -> String {
    match rng.below(if depth == 0 { 6 } else { 9 }) {
        0 if odd => ODD[rng.below(ODD.len())].into(),
        0..=5 => VALUES[rng.below(VALUES.len())].into(),
        6 => {
            let items: Vec<String> = (0..rng.below(4))
                .map(|_| value(rng, depth - 1, odd))
                .collect();
            format!("[{}]", items.join(", "))
        }
        _ => {
            let fields: Vec<String> = (0..rng.below(4))
                .map(|_| {
                    let name = ["a", "b", "c d", "x$"][rng.below(4)];
                    format!("\"{name}\": {}", value(rng, depth - 1, odd))
                })
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

#[test]
fn extended_lines_are_read_as_bson_try_from_reads_them() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("in.jsonl");
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut read, mut refused) = (0, 0);
    for round in 0..4000 {
        let odd = round % 4 == 0;
        let line = match round {
            _ if round < VALUES.len() => format!("{{\"_id\": \"x\", \"v\": {}}}", VALUES[round]),
            _ if round < VALUES.len() + ODD.len() => {
                format!("{{\"v\": {}, \"_id\": \"x\"}}", ODD[round - VALUES.len()])
            }
            _ => format!(
                "{{\"v\": {}, \"_id\": \"x\", \"w\": {}}}",
                value(&mut rng, 3, odd),
                value(&mut rng, 3, odd)
            ),
        };
        std::fs::write(&file, &line).unwrap();
        let got = execute_command(&db, &format!("import {}", file.display()));
        match Bson::try_from(serde_json::from_str::<serde_json::Value>(&line).unwrap()) {
            Ok(Bson::Document(want)) => {
                got.unwrap_or_else(|e| panic!("{line}: {e}"));
                assert_eq!(
                    db.find_raw("x").unwrap().unwrap().into_bytes(),
                    want.to_vec().unwrap(),
                    "{line}"
                );
                read += 1;
            }
            Ok(other) => panic!("{line}: {other}"),
            Err(e) => {
                let got = got.unwrap_err().to_string();
                assert!(got.contains(&e.to_string()), "{line}: {got}, not {e}");
                refused += 1;
            }
        }
    }
    assert!(
        read > 1000 && refused > 100,
        "{read} read, {refused} refused"
    );
}
