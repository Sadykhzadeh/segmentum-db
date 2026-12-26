//! `import` into a database with unique indexes: a line whose value another
//! document has is found with the other bad lines, before anything is stored.

use bson::{Bson, Document, doc};
use segmentum::{Database, DbError, IndexSpec};
use segmentum_cli::commands::{CommandError, execute_command};
use std::path::Path;
use tempfile::tempdir;

fn import(db: &Database, file: &Path, lines: &[String]) -> Result<String, CommandError> {
    std::fs::write(file, lines.join("\n") + "\n").unwrap();
    execute_command(db, &format!("import {}", file.display()))
}

#[test]
fn a_clash_names_both_documents_and_imports_nothing() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("in.jsonl");
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    db.create_index("by_e", IndexSpec::field("e").unique())
        .unwrap();
    db.insert(doc! { "_id": "old", "e": 7 }).unwrap();

    let line = |id: &str, e: i32| format!("{{\"_id\": \"{id}\", \"e\": {e}}}");
    let e = import(
        &db,
        &file,
        &[line("a", 1), line("b", 2), String::new(), line("c", 1)],
    )
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        "Line 4 is a document that cannot be stored, nothing was imported: \
         it has the same value in the unique index 'by_e' as the document 'a' on line 1"
    );
    assert_eq!(db.count(), 1);

    let e = import(&db, &file, &[line("a", 1), line("b", 7)]).unwrap_err();
    assert!(
        e.to_string()
            .ends_with("in the unique index 'by_e' as the stored document 'old'"),
        "{e}"
    );
    let e = import(&db, &file, &["{\"e\": 5}".into(), "{\"e\": 5}".into()]).unwrap_err();
    assert!(
        e.to_string()
            .ends_with("in the unique index 'by_e' as the document on line 1"),
        "{e}"
    );

    // Far more lines than one commit takes, the bad one last.
    let mut lines: Vec<String> = (100..3600).map(|e| line(&format!("n{e}"), e)).collect();
    lines.push(line("last", 100));
    let e = import(&db, &file, &lines).unwrap_err();
    assert!(
        matches!(e, CommandError::Rejected { line: 3501, .. }),
        "{e}"
    );
    assert_eq!(db.count(), 1);
    lines.pop();
    import(&db, &file, &lines).unwrap();
    assert_eq!(db.count(), 3501);
    // Its own documents again: each replaces itself.
    import(&db, &file, &lines).unwrap();
    assert_eq!(db.count(), 3501);
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick(&mut self, from: &[&str]) -> String {
        from[self.below(from.len())].to_string()
    }
}

/// Values of which many are the same to an index in more than one form, and
/// some only look it.
const VALUES: [&str; 32] = [
    "1",
    "1.0",
    "{\"$numberLong\": \"1\"}",
    "0",
    "-0.0",
    "2.5",
    "9007199254740993",
    "9007199254740992",
    "9007199254740992.0",
    "9223372036854775807",
    "9223372036854775808.0",
    "-9223372036854775808",
    "-9223372036854775808.0",
    "{\"$numberDouble\": \"NaN\"}",
    "{\"$numberDouble\": \"-NaN\"}",
    "{\"$numberDouble\": \"Infinity\"}",
    "\"s\"",
    "{\"$symbol\": \"s\"}",
    "\"1\"",
    "null",
    "true",
    "{\"x\": 1}",
    "{\"x\": 1.0}",
    "{\"x\": 1, \"y\": 1}",
    "{\"y\": 1, \"x\": 1}",
    "[1]",
    "[1.0]",
    "[[1]]",
    "{\"$date\": {\"$numberLong\": \"1\"}}",
    "{\"$code\": \"f\", \"$scope\": {\"n\": 1}}",
    "{\"$code\": \"f\", \"$scope\": {\"n\": 1.0}}",
    "{\"$numberDecimal\": \"1\"}",
];

/// What the import refuses is what the database refuses when the documents
/// are stored one after another, and at the same line.
#[test]
fn the_check_agrees_with_the_database() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("in.jsonl");
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut taken, mut refused) = (0, 0);
    for round in 0..400 {
        let specs = [
            IndexSpec::field("e").unique(),
            IndexSpec::fields(["a", "n.b"]).unique(),
            IndexSpec::field("tags").multikey().unique(),
            IndexSpec::field("a"),
        ];
        let open = |name: &str| {
            let db = Database::open(dir.path().join(format!("{name}{round}.sdb"))).unwrap();
            db.set_sync_on_write(false);
            for (i, spec) in specs.iter().enumerate() {
                db.create_index(&format!("i{i}"), spec.clone()).unwrap();
            }
            db
        };
        let line = |rng: &mut Rng| {
            let mut fields = Vec::new();
            match rng.below(4) {
                0 => {}
                1 => fields.push(format!("\"_id\": {{\"$oid\": \"{:024x}\"}}", rng.below(4))),
                _ => fields.push(format!("\"_id\": \"{:024x}\"", rng.below(6))),
            }
            if rng.below(3) == 0 {
                fields.push(format!("\"e\": {}", rng.pick(&VALUES)));
            }
            if rng.below(3) == 0 {
                fields.push(format!("\"a\": {}", rng.pick(&VALUES[..6])));
                fields.push(format!("\"n\": {{\"b\": {}}}", rng.pick(&VALUES[..6])));
            }
            if rng.below(3) == 0 {
                let (x, y) = (rng.pick(&VALUES), rng.pick(&VALUES));
                fields.push(match rng.below(4) {
                    0 => format!("\"tags\": {x}"),
                    1 => "\"tags\": []".to_string(),
                    _ => format!("\"tags\": [{x}, {y}]"),
                });
            }
            format!("{{{}}}", fields.join(", "))
        };
        let read = |line: &str| -> Document {
            match Bson::try_from(serde_json::from_str::<serde_json::Value>(line).unwrap()).unwrap()
            {
                Bson::Document(doc) => doc,
                other => panic!("{other}"),
            }
        };
        let (db, twin) = (open("db"), open("twin"));
        for _ in 0..rng.below(4) {
            let mut doc = read(&line(&mut rng));
            if !doc.contains_key("_id") {
                doc.insert("_id", "stored");
            }
            if db.put(doc.clone()).is_ok() {
                twin.put(doc).unwrap();
            }
        }
        let lines: Vec<String> = (0..1 + rng.below(8)).map(|_| line(&mut rng)).collect();
        let before = db.count();
        let clash = lines
            .iter()
            .enumerate()
            .find_map(|(i, line)| twin.put(read(line)).err().map(|e| (i + 1, e)));
        match (import(&db, &file, &lines), clash) {
            (Ok(_), None) => {
                assert_eq!(db.count(), twin.count(), "{lines:#?}");
                for i in ["i0", "i1", "i2"] {
                    assert_eq!(
                        db.count_index(i, ..).unwrap(),
                        twin.count_index(i, ..).unwrap(),
                        "{lines:#?}"
                    );
                }
                taken += 1;
            }
            (Err(CommandError::Rejected { line, reason }), Some((at, e))) => {
                assert!(matches!(e, DbError::UniqueViolation { .. }), "{e}");
                assert_eq!(line, at, "{reason}: {lines:#?}");
                assert_eq!(db.count(), before);
                refused += 1;
            }
            (import, clash) => panic!("import: {import:?}, one by one: {clash:?}: {lines:#?}"),
        }
    }
    assert!(
        taken > 50 && refused > 50,
        "{taken} taken, {refused} refused"
    );
}
