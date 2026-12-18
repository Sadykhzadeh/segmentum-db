//! The definitions file of FORMAT.md ("The index definitions file"): the bytes
//! the library writes, and the rules by which open accepts or refuses one.

use std::fs;
use std::path::{Path, PathBuf};

use bson::{Bson, Document, doc};
use segmentum::{Database, DbError, IndexSpec};
use tempfile::tempdir;

fn definitions_path(db: &Path) -> PathBuf {
    let mut name = db.file_name().unwrap().to_os_string();
    name.push(".secondary");
    db.with_file_name(name)
}

/// A definitions file as FORMAT.md describes it: the document, then its CRC-32C.
fn file_of(doc: &Document) -> Vec<u8> {
    let mut bytes = doc.to_vec().unwrap();
    let crc = crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}

fn index(name: &str, fields: &[&str], unique: bool, multikey: bool) -> Document {
    doc! { "name": name, "fields": fields.to_vec(), "unique": unique, "multikey": multikey }
}

fn definitions(indexes: Vec<Document>) -> Document {
    doc! { "segmentum": "secondary indexes", "version": 1, "indexes": indexes }
}

fn opens_with(fields: &Document) -> Result<usize, DbError> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("t.sdb");
    drop(Database::open(&path).unwrap());
    fs::write(definitions_path(&path), file_of(fields)).unwrap();
    Database::open(&path).map(|db| db.indexes().len())
}

#[test]
fn the_library_writes_the_documented_definitions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("written.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_email", IndexSpec::field("email").unique())
            .unwrap();
    }
    let expected = file_of(&definitions(vec![index(
        "by_email",
        &["email"],
        true,
        false,
    )]));
    assert_eq!(fs::read(definitions_path(&path)).unwrap(), expected);

    // Compound and multikey indexes, and dropping the last one: the file stays,
    // with an empty list.
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_city_age", IndexSpec::fields(["city", "address.age"]))
            .unwrap();
        db.create_index("by_tag", IndexSpec::field("tags").multikey())
            .unwrap();
    }
    let bytes = fs::read(definitions_path(&path)).unwrap();
    let (body, crc) = bytes.split_at(bytes.len() - 4);
    assert_eq!(crc32c::crc32c(body).to_le_bytes(), crc);
    let written = Document::from_reader(&mut &body[..]).unwrap();
    assert_eq!(written.get_str("segmentum").unwrap(), "secondary indexes");
    assert_eq!(written.get_i32("version").unwrap(), 1);
    let mut listed: Vec<Document> = written
        .get_array("indexes")
        .unwrap()
        .iter()
        .map(|b| b.as_document().unwrap().clone())
        .collect();
    listed.sort_by(|a, b| a.get_str("name").unwrap().cmp(b.get_str("name").unwrap()));
    assert_eq!(
        listed,
        vec![
            index("by_city_age", &["city", "address.age"], false, false),
            index("by_email", &["email"], true, false),
            index("by_tag", &["tags"], false, true),
        ]
    );
    {
        let db = Database::open(&path).unwrap();
        for name in ["by_city_age", "by_email", "by_tag"] {
            db.drop_index(name).unwrap();
        }
    }
    assert_eq!(
        fs::read(definitions_path(&path)).unwrap(),
        file_of(&definitions(Vec::new()))
    );
}

#[test]
fn a_file_written_from_the_document_is_read() {
    // The three fields may come in any order; an empty list is a file with no
    // indexes; names and paths at the edges of the rules are fine.
    let long_name = "n".repeat(128);
    let two_byte_name = "é".repeat(64);
    let cases: Vec<(Document, usize)> = vec![
        (definitions(Vec::new()), 0),
        (
            doc! { "indexes": [index("a", &["x"], false, false)], "version": 1, "segmentum": "secondary indexes" },
            1,
        ),
        (
            definitions(vec![index(&long_name, &["x"], false, false)]),
            1,
        ),
        (
            definitions(vec![index(&two_byte_name, &["x"], false, false)]),
            1,
        ),
        // A no-break space and U+2028 are not control characters.
        (
            definitions(vec![
                index("a\u{a0}b", &["x"], false, false),
                index("a\u{2028}b", &["x"], false, false),
                index(" spaces ", &["x"], false, false),
            ]),
            3,
        ),
        (
            definitions(vec![index("c", &["a", "b.c", "d"], true, false)]),
            1,
        ),
        (definitions(vec![index("m", &["tags"], false, true)]), 1),
    ];
    for (document, count) in cases {
        assert_eq!(opens_with(&document).unwrap(), count, "{document}");
    }
}

#[test]
fn a_file_that_breaks_a_rule_of_the_document_is_refused() {
    let ok = || index("a", &["x"], false, false);
    let with = |entry: Document| definitions(vec![entry]);
    let mut int64_version = definitions(vec![ok()]);
    int64_version.insert("version", Bson::Int64(1));
    let mut double_version = definitions(vec![ok()]);
    double_version.insert("version", Bson::Double(1.0));
    let mut unique_as_number = ok();
    unique_as_number.insert("unique", 1);
    let mut no_multikey = ok();
    no_multikey.remove("multikey");
    let mut field_not_string = ok();
    field_not_string.insert("fields", vec![Bson::Int32(1)]);
    let mut no_fields_key = ok();
    no_fields_key.remove("fields");

    let cases: Vec<(&str, Document)> = vec![
        ("version 2", {
            let mut d = definitions(vec![ok()]);
            d.insert("version", 2);
            d
        }),
        ("version as int64", int64_version),
        ("version as double", double_version),
        ("another magic", {
            let mut d = definitions(vec![ok()]);
            d.insert("segmentum", "something else");
            d
        }),
        ("indexes is not an array", {
            let mut d = definitions(vec![ok()]);
            d.insert("indexes", doc! { "0": ok() });
            d
        }),
        ("an element that is not a document", {
            let mut d = definitions(vec![]);
            d.insert("indexes", vec![Bson::String("a".into())]);
            d
        }),
        ("unique is a number", with(unique_as_number)),
        ("multikey is missing", with(no_multikey)),
        ("fields is missing", with(no_fields_key)),
        ("a field path is not a string", with(field_not_string)),
        ("an empty name", with(index("", &["x"], false, false))),
        (
            "a name of 129 bytes",
            with(index(&"n".repeat(129), &["x"], false, false)),
        ),
        (
            "a tab in the name",
            with(index("a\tb", &["x"], false, false)),
        ),
        (
            "DEL in the name",
            with(index("a\u{7f}b", &["x"], false, false)),
        ),
        (
            "a C1 control character in the name",
            with(index("a\u{85}b", &["x"], false, false)),
        ),
        (
            "a name twice",
            definitions(vec![ok(), index("a", &["y"], true, false)]),
        ),
        ("no field", with(index("a", &[], false, false))),
        (
            "an empty part of a path",
            with(index("a", &["x..y"], false, false)),
        ),
        (
            "a path that ends with a dot",
            with(index("a", &["x."], false, false)),
        ),
        ("an empty path", with(index("a", &[""], false, false))),
        ("a NUL in a path", with(index("a", &["x\0y"], false, false))),
        (
            "a path twice in one index",
            with(index("a", &["x", "y", "x"], false, false)),
        ),
        (
            "multikey on two fields",
            with(index("a", &["x", "y"], false, true)),
        ),
    ];
    for (what, document) in cases {
        match opens_with(&document) {
            Err(DbError::CorruptedData { .. }) => {}
            other => panic!("{what}: expected a corruption error, got {other:?}"),
        }
    }
}

#[test]
fn a_backup_has_the_same_definitions_and_an_old_copy_loses_its_own() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("src.sdb");
    let copy = dir.path().join("copy.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "x": 1 }).unwrap();
    db.create_index("by_x", IndexSpec::field("x").unique())
        .unwrap();
    // Definitions left at the copy's name by an older backup.
    fs::write(definitions_path(&copy), b"left over").unwrap();
    db.backup(&copy).unwrap();
    assert_eq!(
        fs::read(definitions_path(&copy)).unwrap(),
        fs::read(definitions_path(&path)).unwrap()
    );
    drop(db);
    assert_eq!(Database::open(&copy).unwrap().indexes().len(), 1);

    // A source without indexes leaves none at the copy's name.
    let plain = dir.path().join("plain.sdb");
    drop(Database::open(&plain).unwrap());
    fs::write(definitions_path(&copy), b"left over").unwrap();
    Database::open(&plain).unwrap().backup(&copy).unwrap();
    assert!(!definitions_path(&copy).exists());
}

#[test]
fn definitions_and_a_torn_log_are_both_applied_at_open() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("torn.sdb");
    {
        let db = Database::open(&path).unwrap();
        db.create_index("by_x", IndexSpec::field("x")).unwrap();
        db.insert(doc! { "_id": "a", "x": 1 }).unwrap();
        db.insert(doc! { "_id": "b", "x": 2 }).unwrap();
    }
    let definitions = fs::read(definitions_path(&path)).unwrap();
    // The last frame is cut in half: a torn write.
    let len = fs::metadata(&path).unwrap().len();
    let log = fs::read(&path).unwrap();
    fs::write(&path, &log[..(len - 10) as usize]).unwrap();

    let db = Database::open(&path).unwrap();
    assert_eq!(db.count(), 1);
    assert!(db.recovery().is_some());
    let infos = db.indexes();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].entries, 1);
    assert_eq!(db.ids_by("by_x", &1.into()).unwrap(), ["a"]);
    assert!(db.ids_by("by_x", &2.into()).unwrap().is_empty());
    drop(db);
    assert_eq!(fs::read(definitions_path(&path)).unwrap(), definitions);
}
