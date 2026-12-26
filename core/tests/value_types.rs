//! Every kind of BSON value, and the awkward doubles and field names, come back
//! byte for byte from every way a document can be read: straight after the
//! write, after a reopen from the snapshot, after a reopen that walks the log,
//! after a compaction and from a backup.

// One `doc!` with this many fields is deeper than the macro's default limit.
#![recursion_limit = "512"]

use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, DateTime, Decimal128, Document, Regex, Timestamp, doc};
use segmentum::{Database, Options};
use tempfile::tempdir;

/// A `DbPointer`, which `bson` makes only from bytes.
fn db_pointer() -> Bson {
    let bytes = b"\x1D\0\0\0\x0Cp\0\x05\0\0\0db.c\0twelve bytes\0";
    let doc = Document::from_reader(&bytes[..]).unwrap();
    doc.get("p").unwrap().clone()
}

fn sample() -> Document {
    let nan_with_payload = f64::from_bits(0x7ff8_0000_0000_1234);
    doc! {
        "_id": "types/all",
        "nan": f64::NAN,
        "nan_payload": nan_with_payload,
        "negative_zero": -0.0_f64,
        "infinity": f64::INFINITY,
        "negative_infinity": f64::NEG_INFINITY,
        "smallest": f64::from_bits(1),
        "largest": f64::MAX,
        "i32_min": i32::MIN,
        "i64_max": i64::MAX,
        "empty string": "",
        "text": "caf\u{e9} \u{20ac} \u{1f600}",
        "": "empty key",
        "k\u{e9}y \u{1f980}": 1,
        "a.b": "dotted",
        "$dollar": "dollar",
        "bool": true,
        "null": Bson::Null,
        "undefined": Bson::Undefined,
        "min": Bson::MinKey,
        "max": Bson::MaxKey,
        "symbol": Bson::Symbol("sym".into()),
        "javascript": Bson::JavaScriptCode("function () { return 1; }".into()),
        "scoped": Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
            code: "x + 1".into(),
            scope: doc! { "x": 41 },
        }),
        "pointer": db_pointer(),
        "regex": Bson::RegularExpression(Regex { pattern: "^a.*z$".try_into().unwrap(), options: "im".try_into().unwrap() }),
        "timestamp": Bson::Timestamp(Timestamp { time: u32::MAX, increment: 7 }),
        "date": DateTime::from_millis(-62_135_596_800_000),
        "oid": ObjectId::parse_str("0123456789abcdef01234567").unwrap(),
        "decimal": Decimal128::from_bytes([0x11; 16]),
        "binary": Binary { subtype: BinarySubtype::Generic, bytes: (0..=255).collect() },
        "uuid": Binary { subtype: BinarySubtype::Uuid, bytes: vec![0xab; 16] },
        "user binary": Binary { subtype: BinarySubtype::UserDefined(0x90), bytes: vec![] },
        "array": [1, "two", 3.5, [4, [5]], { "six": 6 }, Bson::Null],
        "empty array": Bson::Array(vec![]),
        "empty document": Document::new(),
        "nested": { "a": { "b": { "c": { "d": [ { "e": "deep" } ] } } } },
    }
}

fn bytes(doc: &Document) -> Vec<u8> {
    doc.to_vec().unwrap()
}

/// What `find` gives for `types/all`, as bytes (documents with a NaN are never
/// equal as values, so the bytes are what is compared).
fn found(db: &Database) -> Vec<u8> {
    bytes(
        &db.find("types/all")
            .unwrap()
            .expect("the document is there"),
    )
}

#[test]
fn every_kind_of_value_survives_every_way_of_reading_it_back() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("types.sdb");
    let expected = bytes(&sample());

    let db = Database::open(&path).unwrap();
    db.insert(sample()).unwrap();
    assert_eq!(found(&db), expected, "straight after the write");

    // A scan decodes through the read-ahead window, not through find.
    let scanned: Vec<(String, Document)> =
        db.scan_prefix("types/").collect::<Result<_, _>>().unwrap();
    assert_eq!(bytes(&scanned[0].1), expected, "scan");
    assert_eq!(
        bytes(&db.get_many(&["types/all"]).unwrap()[0].clone().unwrap()),
        expected
    );

    db.compact().unwrap();
    assert_eq!(found(&db), expected, "after a compaction");

    let copy = dir.path().join("copy.sdb");
    db.backup(&copy).unwrap();
    db.close().unwrap();

    let db = Database::open(&path).unwrap();
    assert!(db.open_report().snapshot_offset.is_some());
    assert_eq!(found(&db), expected, "after a reopen from the snapshot");
    drop(db);

    let db = Database::open_with(&path, Options::new().full_walk(true)).unwrap();
    assert_eq!(found(&db), expected, "after a reopen that walks the log");
    drop(db);

    let db = Database::open(&copy).unwrap();
    assert_eq!(found(&db), expected, "from the backup");
}

#[test]
fn the_sign_and_payload_of_a_double_are_kept() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("doubles.sdb")).unwrap();
    db.insert(sample()).unwrap();
    let doc = db.find("types/all").unwrap().unwrap();

    assert!(doc.get_f64("nan").unwrap().is_nan());
    assert_eq!(
        doc.get_f64("nan_payload").unwrap().to_bits(),
        0x7ff8_0000_0000_1234
    );
    let zero = doc.get_f64("negative_zero").unwrap();
    assert!(zero == 0.0 && zero.is_sign_negative());
    assert_eq!(doc.get_f64("smallest").unwrap().to_bits(), 1);
    assert_eq!(doc.get_f64("negative_infinity").unwrap(), f64::NEG_INFINITY);
}
