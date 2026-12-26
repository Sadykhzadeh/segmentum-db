//! A line of an import file that has no extended JSON in it is read as
//! `Bson::try_from` reads the same JSON, and a line that is not JSON, or not
//! an object, is refused with the words of the JSON parser.

use bson::{Bson, Document};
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

const NUMBERS: [&str; 20] = [
    "0",
    "-0",
    "1",
    "-1",
    "2147483647",
    "2147483648",
    "-2147483648",
    "-2147483649",
    "9223372036854775807",
    "-9223372036854775808",
    "1.5",
    "-0.0",
    "1e3",
    "1E-3",
    "2.5e10",
    "0.1",
    "100",
    "123456789012345678901234567890.5",
    "5e-324",
    "1.7976931348623157e308",
];

const STRINGS: [&str; 10] = [
    "\"\"",
    "\"a\"",
    "\"quote \\\" slash \\\\ tab \\t\"",
    "\"caf\\u00e9 \u{4e2d} \u{1f600}\"",
    "\"\\ud83d\\ude00\"",
    "\"with spaces and, commas: and braces {}\"",
    "\"[1,2]\"",
    "\"null\"",
    "\"x\\u0000y\"",
    "\"line\\nbreak\"",
];

fn value(rng: &mut Rng, depth: usize) -> String {
    match rng.below(if depth == 0 { 5 } else { 8 }) {
        0 => "null".into(),
        1 => ["true", "false"][rng.below(2)].into(),
        2 | 3 => NUMBERS[rng.below(NUMBERS.len())].into(),
        4 => STRINGS[rng.below(STRINGS.len())].into(),
        5 => {
            let items: Vec<String> = (0..rng.below(4)).map(|_| value(rng, depth - 1)).collect();
            format!("[{}]", items.join(", "))
        }
        _ => object(rng, depth - 1, false),
    }
}

fn object(rng: &mut Rng, depth: usize, top: bool) -> String {
    let keys = ["a", "b", "c", "", "k e y", "caf\\u00e9", "a"];
    let mut fields: Vec<String> = Vec::new();
    for _ in 0..rng.below(5) {
        let key = keys[rng.below(keys.len())];
        fields.push(format!("\"{key}\": {}", value(rng, depth)));
    }
    if top {
        fields.insert(rng.below(fields.len() + 1), "\"_id\": \"x\"".into());
    }
    format!("{{{}}}", fields.join(", "))
}

#[test]
fn plain_lines_are_read_as_bson_try_from_reads_them() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("plain.jsonl");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..400 {
        let mut lines = Vec::new();
        for i in 0..20 {
            let text = object(&mut rng, 3, true).replacen("\"x\"", &format!("\"d{i}\""), 1);
            // A repeated `_id` key keeps the last; the id of the document is
            // what the oracle says.
            lines.push(text);
        }
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        let db = Database::open(dir.path().join(format!("p{round}.sdb"))).unwrap();
        execute_command(&db, &format!("import {}", file.display())).unwrap();
        for text in &lines {
            let json: serde_json::Value = serde_json::from_str(text).unwrap();
            let Bson::Document(want) = Bson::try_from(json).unwrap() else {
                unreachable!()
            };
            let id = want.get_str("_id").unwrap();
            let got: Document = db.find(id).unwrap().unwrap();
            assert_eq!(got, want, "{text}");
            assert_eq!(got.to_vec().unwrap(), want.to_vec().unwrap(), "{text}");
        }
    }
}

#[test]
fn lines_that_are_not_objects_are_refused_in_the_words_of_the_parser() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("bad.sdb")).unwrap();
    let file = dir.path().join("bad.jsonl");
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let lines = [
        "{\"_id\": \"a\", \"n\": }",
        "{\"_id\": \"a\"",
        "not json",
        "{\"_id\": \"a\"} trailing",
        "{\"a\": 1,}",
        "{'a': 1}",
        "{\"a\": 01}",
        "{\"a\": 1e999}",
        &deep,
    ];
    for line in lines {
        std::fs::write(&file, format!("{line}\n")).unwrap();
        let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
        let parser = serde_json::from_str::<serde_json::Value>(line)
            .unwrap_err()
            .to_string();
        assert!(err.to_string().contains(&parser), "{line}: {err}");
    }
    for (line, kind) in [
        ("[1, 2]", "Array"),
        ("5", "Int32"),
        ("\"s\"", "String"),
        ("null", "Null"),
    ] {
        std::fs::write(&file, format!("{line}\n")).unwrap();
        let err = execute_command(&db, &format!("import {}", file.display())).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("a JSON object was expected, found {kind}")),
            "{line}: {err}"
        );
    }
    assert_eq!(db.count(), 0);
}

#[test]
fn a_dollar_written_as_an_escape_is_extended_json_too() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"_id\":\"a\",\"at\":{\"\\u0024numberLong\":\"5\"}}\n",
    )
    .unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    execute_command(&db, &format!("import {}", file.display())).unwrap();
    let doc = db.find("a").unwrap().unwrap();
    assert_eq!(doc.get("at"), Some(&Bson::Int64(5)));
}

/// A number written with every digit of a double names exactly one double, and
/// that is the one to store and the one a condition has to compare against.
/// `_id`s say where each value came from: `plain` from a JSON number, `exact`
/// from the same digits as `$numberDouble`, which `bson` reads with Rust's own
/// parser.
#[test]
fn a_number_with_every_digit_of_a_double_keeps_its_value() {
    const NUMBERS: [&str; 8] = [
        "0.9452706955539223",
        "0.42451918914251396",
        "0.12380196114964559",
        "0.22323896460701453",
        "0.9762551055929201",
        "0.060669427597219716",
        "2.2250738585072011e-308",
        "7.8459735791271921e65",
    ];
    let dir = tempdir().unwrap();
    let file = dir.path().join("numbers.jsonl");
    for (i, text) in NUMBERS.iter().enumerate() {
        let want = Bson::Double(text.parse().unwrap());
        let lines = format!(
            "{{\"_id\": \"plain\", \"x\": {text}}}\n\
             {{\"_id\": \"exact\", \"x\": {{\"$numberDouble\": \"{text}\"}}}}\n"
        );
        std::fs::write(&file, lines).unwrap();
        let db = Database::open(dir.path().join(format!("n{i}.sdb"))).unwrap();
        execute_command(&db, &format!("import {}", file.display())).unwrap();
        for id in ["plain", "exact"] {
            let doc = db.find(id).unwrap().unwrap();
            assert_eq!(doc.get("x"), Some(&want), "{text} imported as {id}");
        }
        // The same number typed into a command, and into a condition.
        execute_command(&db, &format!("put {{\"_id\": \"typed\", \"x\": {text}}}")).unwrap();
        let typed = db.find("typed").unwrap().unwrap();
        assert_eq!(typed.get("x"), Some(&want), "{text} typed");
        let count = execute_command(&db, &format!("count where x = {text}")).unwrap();
        assert!(count.contains('3'), "{text}: {count}");
    }
}
