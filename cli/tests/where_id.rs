//! A condition on `_id` reads the documents in its range and gives what a
//! read of every document gives.

use bson::{Bson, doc, oid::ObjectId};
use segmentum::{Database, IndexSpec};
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

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

/// An ObjectId whose digits begin with those of others.
fn object_id(n: usize) -> ObjectId {
    let mut bytes = [0xab; 12];
    bytes[10] = (n / 16) as u8;
    bytes[11] = (n % 16) as u8 * 0x11;
    ObjectId::from_bytes(bytes)
}

fn literal(id: &Bson) -> String {
    id.clone().into_relaxed_extjson().to_string()
}

#[test]
fn a_condition_on_the_id_gives_what_a_read_of_everything_gives() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("i.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut ids: Vec<Bson> = Vec::new();
    for n in 0..60 {
        ids.push(format!("u{n:02}").into());
        ids.push(object_id(n).into());
        // The digits of an ObjectId that is not there, as a string.
        ids.push(object_id(100 + n).to_hex().into());
    }
    for id in [
        "u",
        "u1",
        "é",
        "\u{10ffff}",
        "\u{10ffff}a",
        "\u{d7ff}",
        "\u{e000}",
        "abab",
        " ",
    ] {
        ids.push(id.into());
    }
    for (n, id) in ids.iter().enumerate() {
        db.put(doc! { "_id": id.clone(), "n": n as i32 % 7 })
            .unwrap();
    }
    db.create_index("by_n", IndexSpec::field("n")).unwrap();

    let ops = ["=", "<", "<=", ">", ">=", "prefix", "!="];
    let mut found = 0;
    for _ in 0..3000 {
        let mut parts = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let id = &ids[rng.below(ids.len())];
            parts.push(match (rng.below(9), ops[rng.below(ops.len())]) {
                (0, _) => format!("n = {}", rng.below(8)),
                (1, _) => "_id exists".to_string(),
                (_, "prefix") => {
                    let text = match id {
                        Bson::String(s) => s.clone(),
                        other => other.as_object_id().unwrap().to_hex(),
                    };
                    let cut: String = text.chars().take(rng.below(24)).collect();
                    format!("_id prefix {}", literal(&cut.into()))
                }
                (_, op) => format!("_id {op} {}", literal(id)),
            });
        }
        let cond = parts.join(" and ");
        // An `or` at the top leaves the ids open, and no _id is a number.
        let every = format!("({cond}) or _id = 1");
        assert_eq!(
            run(&db, &format!("explain count where {every}")),
            "full scan"
        );
        for (head, tail) in [
            ("select *", ""),
            ("select *", " limit 2"),
            ("select", " order by n desc limit 3"),
            ("count", ""),
            ("scan u *", ""),
            ("count abab", ""),
            ("csv select", ""),
        ] {
            let out = run(&db, &format!("{head} where {cond}{tail}"));
            assert_eq!(
                out,
                run(&db, &format!("{head} where {every}{tail}")),
                "{head} {cond}{tail}"
            );
            found += usize::from(head == "count" && !out.starts_with("0 "));
        }
    }
    assert!(found > 500, "only {found} conditions matched anything");
}

#[test]
fn only_the_documents_in_the_range_are_read() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("r.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for n in 0..100 {
        db.put(doc! { "_id": format!("u{n:02}"), "text": format!("text-{n:02}") })
            .unwrap();
    }
    for (cond, what, count) in [
        ("_id = \"u07\"", "= \"u07\"", 1),
        ("_id prefix \"u4\"", "prefix \"u4\"", 10),
        (
            "_id >= \"u10\" and text exists and _id < \"u30\"",
            ">= \"u10\" and < \"u30\"",
            20,
        ),
        (
            "_id = \"u07\" and _id > \"u07\"",
            "= \"u07\" and > \"u07\"",
            0,
        ),
    ] {
        assert_eq!(
            run(&db, &format!("explain select where {cond}")),
            format!(
                "primary index, {what} (on _id): {count} of 100 documents are read, and the other conditions are tested on each"
            )
        );
    }
    // A damaged document is an error for whoever reads it.
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(7).position(|w| w == b"text-50").unwrap();
    bytes[at] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert!(run(&db, "count where text exists").starts_with("error"));
    assert_eq!(
        run(&db, "count where _id >= \"u51\""),
        "49 matching documents"
    );
    assert_eq!(
        run(&db, "count where _id prefix \"u4\""),
        "10 matching documents"
    );
    assert_eq!(
        run(&db, "group by text where _id = \"u07\""),
        run(&db, "group by text where _id prefix \"u07\"")
    );
    assert_eq!(
        run(&db, "delete where _id < \"u50\""),
        "Deleted 50 documents"
    );
}
