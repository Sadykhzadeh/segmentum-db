//! `order by _id` with a limit reads the first documents in the order of the
//! ids and gives what sorting every document gives.

use bson::{Bson, doc, oid::ObjectId};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn run(db: &Database, line: &str) -> String {
    match execute_command(db, line) {
        Ok(out) => out,
        Err(e) => format!("error: {e}"),
    }
}

/// The digits of number `n`, in the middle of which strings and ObjectIds
/// alternate.
fn hex(n: usize) -> String {
    format!("{:024x}", n * 0x0123_4567_89ab)
}

#[test]
fn the_order_of_the_ids_and_the_sort_give_the_same_rows() {
    // Strings alone, ObjectIds alone, strings that look like them, and all.
    for kinds in [&[0][..], &[1], &[2], &[0, 1], &[1, 2], &[0, 1, 2]] {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("o.sdb")).unwrap();
        db.set_sync_on_write(false);
        for n in 0..90usize {
            let id = match kinds[n % kinds.len()] {
                0 => Bson::String(format!("{}{n}", ["a", "f0", "0", "é"][n / 3 % 4])),
                1 => Bson::ObjectId(ObjectId::parse_str(hex(n)).unwrap()),
                _ => Bson::String(hex(n)),
            };
            db.put(doc! { "_id": id, "n": n as i32 }).unwrap();
        }
        for head in [
            "select",
            "select *",
            "scan 0",
            "scan f0 *",
            "scan zz",
            "csv select",
        ] {
            for order in ["", " desc"] {
                for limit in [
                    "",
                    " limit 1",
                    " limit 7",
                    " limit 40",
                    " limit 89",
                    " limit 500",
                ] {
                    let line = format!("{head} order by _id{order}{limit}");
                    // A condition that every document satisfies leaves the sort.
                    let sorted = format!("{head} where n >= 0 or n < 0 order by _id{order}{limit}");
                    assert_eq!(
                        run(&db, &line),
                        run(&db, &sorted).replace("matching ", ""),
                        "{kinds:?}: {line}"
                    );
                }
            }
        }
    }
}

#[test]
fn only_the_first_documents_are_read() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("r.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for n in 0..200 {
        db.put(doc! { "_id": format!("log/{n:03}"), "text": format!("text-{n:03}") })
            .unwrap();
        db.put(doc! { "_id": ObjectId::parse_str(hex(n + 1)).unwrap() })
            .unwrap();
    }
    // A damaged document is an error for whoever reads it.
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(8).position(|w| w == b"text-100").unwrap();
    bytes[at] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    assert!(run(&db, "select where text exists order by _id limit 3").starts_with("error"));
    for (line, first) in [
        ("scan log/ order by _id limit 3", "log/000"),
        ("scan log/ order by _id desc limit 3", "log/199"),
        ("select order by _id desc limit 3", &hex(200)),
        ("csv scan log/ order by _id desc limit 3", "log/199"),
    ] {
        let out = run(&db, line);
        assert!(out.contains(first), "{line}: {out}");
        let said = run(&db, &format!("explain {line}"));
        assert!(said.starts_with("primary index, order by _id"), "{said}");
    }
    assert!(
        run(&db, "scan log/ order by _id desc limit 3")
            .contains("Showing 3 of 200 documents with prefix 'log/'.")
    );
    // Every row, or a condition: read and sorted.
    for line in [
        "select * order by _id",
        "select where n = 1 order by _id limit 3",
    ] {
        assert_eq!(run(&db, &format!("explain {line}")), "full scan", "{line}");
    }
}
