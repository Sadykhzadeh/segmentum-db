//! `export` writes exactly the bytes of the canonical extended JSON of each
//! document, whatever it holds.

use bson::{Bson, Document};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use serde_json::json;
use tempfile::tempdir;

fn document(value: serde_json::Value) -> Document {
    match Bson::try_from(value).unwrap() {
        Bson::Document(d) => d,
        other => panic!("{other:?}"),
    }
}

fn fixtures() -> Vec<Document> {
    let mut docs = vec![
        json!({"_id": "empty"}),
        json!({"_id": "empties", "d": {}, "a": [], "n": {"d": {}, "a": [[], {}, [[]]]}}),
        json!({"_id": "ints", "a": 0, "b": -1, "c": 2147483647, "d": -2147483648,
               "e": {"$numberLong": "9223372036854775807"},
               "f": {"$numberLong": "-9223372036854775808"},
               "g": {"$numberLong": "5"}}),
        json!({"_id": "doubles", "a": 1.5, "b": 2.0, "c": -0.0, "d": 0.0, "e": 1e300,
               "f": -1e-300, "g": {"$numberDouble": "NaN"}, "h": {"$numberDouble": "Infinity"},
               "i": {"$numberDouble": "-Infinity"}, "j": {"$numberDouble": "5e-324"},
               "k": 1.7976931348623157e308, "l": 123456789012345680000.0, "m": 0.1,
               "n": 9007199254740993.0, "o": 1e21, "p": 1e-7}),
        json!({"_id": "strings", "a": "", "b": "plain", "c": "quote \" backslash \\ slash /",
               "d": "tab \t newline \n return \r bell \u{7} nul \u{0} del \u{7f} \u{1f}",
               "e": "caf\u{e9} \u{4e2d}\u{6587} \u{1f600} \u{2028}\u{2029} \u{feff}",
               "key \" \\ \n \u{e9} \u{1f600}": "odd key", "": "empty key", "a.b": 2}),
        json!({"_id": "others", "t": true, "f": false, "n": null,
               "date": {"$date": {"$numberLong": "0"}},
               "early": {"$date": {"$numberLong": "-62135596800000"}},
               "late": {"$date": {"$numberLong": "253402300800000"}},
               "oid": {"$oid": "507f1f77bcf86cd799439011"},
               "bin": {"$binary": {"base64": "AQID", "subType": "00"}},
               "uuid": {"$binary": {"base64": "AAECAwQFBgcICQoLDA0ODw==", "subType": "04"}},
               "ts": {"$timestamp": {"t": 1, "i": 2}},
               "re": {"$regularExpression": {"pattern": "a.*\"", "options": "i"}},
               "dec": {"$numberDecimal": "1.5"},
               "sym": {"$symbol": "sym"},
               "js": {"$code": "x = 1"},
               "jsw": {"$code": "x", "$scope": {"a": 1, "b": {"c": "d"}}},
               "min": {"$minKey": 1}, "max": {"$maxKey": 1}, "undef": {"$undefined": true}}),
        json!({"_id": "nested", "a": [1, "x", null, true, [2, [3, {"z": []}]], {"k": {"$numberLong": "7"}},
               1.5, {"$oid": "507f1f77bcf86cd799439011"}],
               "d": {"a": {"b": {"c": {"d": [1, 2, {"e": "f"}]}}}}}),
    ];
    // An ObjectId as the id.
    docs.push(json!({"_id": {"$oid": "507f1f77bcf86cd799439011"}, "x": 1}));
    docs.into_iter().map(document).collect()
}

#[test]
fn export_writes_the_bytes_of_the_canonical_extended_json() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("bytes.sdb")).unwrap();
    for doc in fixtures() {
        db.put(doc).unwrap();
    }
    let path = dir.path().join("out.jsonl");
    execute_command(&db, &format!("export {}", path.display())).unwrap();
    let got = std::fs::read(&path).unwrap();

    let mut want = Vec::new();
    for id in db.ids() {
        let doc = db.find(&id).unwrap().unwrap();
        let value = Bson::Document(doc).into_canonical_extjson();
        serde_json::to_writer(&mut want, &value).unwrap();
        want.push(b'\n');
    }
    let got_lines: Vec<&[u8]> = got.split(|b| *b == b'\n').collect();
    let want_lines: Vec<&[u8]> = want.split(|b| *b == b'\n').collect();
    assert_eq!(got_lines.len(), want_lines.len());
    for (g, w) in got_lines.iter().zip(&want_lines) {
        assert_eq!(String::from_utf8_lossy(g), String::from_utf8_lossy(w));
    }
    assert_eq!(got, want);
}
