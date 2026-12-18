//! `export where` then `import` keeps the BSON type of every value, one type
//! at a time so that a failure says which.

use bson::{Bson, Document, doc};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

fn values() -> Vec<(&'static str, Bson)> {
    vec![
        ("double", Bson::Double(1.5)),
        ("double_inf", Bson::Double(f64::INFINITY)),
        ("double_neg_inf", Bson::Double(f64::NEG_INFINITY)),
        ("double_nan", Bson::Double(f64::NAN)),
        ("double_neg_zero", Bson::Double(-0.0)),
        ("double_max", Bson::Double(f64::MAX)),
        ("double_tiny", Bson::Double(f64::MIN_POSITIVE / 2.0)),
        (
            "string",
            Bson::String("a \"q\" \\ \n \u{0} \u{1F600} \u{2028}".into()),
        ),
        (
            "array",
            Bson::Array(vec![Bson::Int32(1), Bson::Null, Bson::Array(vec![])]),
        ),
        ("document", Bson::Document(doc! { "k": { "j": [1i64] } })),
        (
            "binary_generic",
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![0, 1, 255],
            }),
        ),
        (
            "binary_uuid",
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Uuid,
                bytes: vec![7; 16],
            }),
        ),
        (
            "binary_user",
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::UserDefined(0x90),
                bytes: vec![],
            }),
        ),
        ("undefined", Bson::Undefined),
        (
            "oid",
            Bson::ObjectId(bson::oid::ObjectId::from_bytes([9; 12])),
        ),
        ("bool", Bson::Boolean(true)),
        (
            "date",
            Bson::DateTime(bson::DateTime::from_millis(1_700_000_000_123)),
        ),
        (
            "date_far",
            Bson::DateTime(bson::DateTime::from_millis(i64::MAX)),
        ),
        (
            "date_far_neg",
            Bson::DateTime(bson::DateTime::from_millis(i64::MIN)),
        ),
        ("null", Bson::Null),
        (
            "regex",
            Bson::RegularExpression(bson::Regex {
                pattern: "^a.*\"b".try_into().unwrap(),
                options: "im".try_into().unwrap(),
            }),
        ),
        (
            "js",
            Bson::JavaScriptCode("function() { return 1; }".into()),
        ),
        (
            "js_scope",
            Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                code: "x".into(),
                scope: doc! { "x": 1 },
            }),
        ),
        ("symbol", Bson::Symbol("sym".into())),
        ("int32", Bson::Int32(i32::MIN)),
        (
            "timestamp",
            Bson::Timestamp(bson::Timestamp {
                time: 4_000_000_000,
                increment: 7,
            }),
        ),
        ("int64", Bson::Int64(i64::MIN)),
        ("int64_max", Bson::Int64(i64::MAX)),
        ("decimal", Bson::Decimal128("1.25E+3".parse().unwrap())),
        ("minkey", Bson::MinKey),
        ("maxkey", Bson::MaxKey),
    ]
}

#[test]
fn every_bson_type_survives_export_where_and_import() {
    let dir = tempdir().unwrap();
    let from = Database::open(dir.path().join("from.sdb")).unwrap();
    let to = Database::open(dir.path().join("to.sdb")).unwrap();
    let mut failures = Vec::new();
    for (name, value) in values() {
        let d: Document = doc! { "_id": name, "k": name, "v": value.clone() };
        from.put(d).unwrap();
        let file = dir.path().join(format!("{name}.jsonl"));
        let out = execute_command(
            &from,
            &format!("export {} where k = \"{name}\"", file.display()),
        )
        .unwrap();
        if !out.starts_with("Exported 1 ") {
            failures.push(format!("{name}: {out}"));
            continue;
        }
        match execute_command(&to, &format!("import {}", file.display())) {
            Err(e) => failures.push(format!("{name}: import: {e}")),
            Ok(_) => {
                let a = from.find_raw(name).unwrap().unwrap().into_bytes();
                let b = to.find_raw(name).unwrap().unwrap().into_bytes();
                if a != b {
                    failures.push(format!(
                        "{name}: {:?} came back as {:?}",
                        from.find(name).unwrap(),
                        to.find(name).unwrap()
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
