//! `export where` then `import` keeps the BSON type of every value, one type
//! at a time so that a failure says which.

use bson::{Bson, DateTime, Document, doc, oid::ObjectId};
use segmentum::Database;
use segmentum_cli::commands::{CommandError, execute_command};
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

/// A stored document may look like the extended JSON of a value: `{"$oid":
/// ...}` as a document came back as an ObjectId, or did not import at all.
#[test]
fn a_document_that_reads_as_another_value_is_not_exported() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("out.jsonl");
    let export = format!("export {}", file.display());
    let lookalikes = [
        doc! { "$oid": "507f1f77bcf86cd799439011" },
        doc! { "$oid": "not an id" },
        doc! { "$numberLong": "5" },
        doc! { "$date": "2026-01-01T00:00:00Z" },
        doc! { "$date": "2026-01-01T00:00:00Z", "a": 1 },
        doc! { "a": 1, "$code": "x" },
        doc! { "a": [{ "b": { "$minKey": 1 } }] },
    ];
    for (i, v) in lookalikes.into_iter().enumerate() {
        let from = Database::open(dir.path().join(format!("no{i}.sdb"))).unwrap();
        from.put(doc! { "_id": "plain" }).unwrap();
        from.put(doc! { "_id": "query", "v": v.clone() }).unwrap();
        let e = execute_command(&from, &export).unwrap_err();
        assert!(matches!(e, CommandError::File { .. }), "{v}: {e}");
        assert!(e.to_string().contains("'query'"), "{v}: {e}");
        assert!(!file.exists(), "{v}");
    }

    // Other names with a `$` are names like any.
    let from = Database::open(dir.path().join("from.sdb")).unwrap();
    let mut fields = doc! { "_id": "query", "filter": { "n": { "$gt": 5, "$in": [1i64] } } };
    fields.insert("$set", doc! { "at": DateTime::from_millis(5) });
    fields.insert(
        "ref",
        doc! { "$ref": "users", "$id": ObjectId::from_bytes([9; 12]) },
    );
    // A NaN of other bits than the usual ones comes back as the usual one.
    fields.insert("nan", doc! { "$gt": f64::from_bits(0x7ff8_0000_0000_0001) });
    from.put(fields).unwrap();
    execute_command(&from, &export).unwrap();
    let to = Database::open(dir.path().join("to.sdb")).unwrap();
    execute_command(&to, &format!("import {}", file.display())).unwrap();
    let (mut got, mut want) = (
        to.find("query").unwrap().unwrap(),
        from.find("query").unwrap().unwrap(),
    );
    for doc in [&mut got, &mut want] {
        let nan = doc.remove("nan").unwrap();
        let nan = nan.as_document().unwrap().get_f64("$gt").unwrap();
        assert!(nan.is_nan());
    }
    assert_eq!(got.to_vec().unwrap(), want.to_vec().unwrap());

    // The names are all that `bson` reads: every type of value is refused as a
    // document of the same form.
    for (name, value) in values() {
        let json = match value.into_canonical_extjson() {
            serde_json::Value::Object(json) if name != "document" => json,
            _ => continue,
        };
        let form: Document = json
            .into_iter()
            .map(|(name, _)| (name, Bson::Int32(1)))
            .collect();
        let db = Database::open(dir.path().join(format!("form-{name}.sdb"))).unwrap();
        db.put(doc! { "_id": "form", "v": form }).unwrap();
        let _ = std::fs::remove_file(&file);
        assert!(execute_command(&db, &export).is_err(), "{name}");
    }
}
