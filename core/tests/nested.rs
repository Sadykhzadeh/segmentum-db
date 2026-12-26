//! Documents nested up to the limit, which every operation takes in a debug
//! build on a small stack, and beyond it, which a write refuses and a read of a
//! file from elsewhere reports, instead of ending the process with a stack
//! overflow.

mod common;

use std::path::{Path, PathBuf};

use bson::{Bson, Document, JavaScriptCodeWithScope, RawDocumentBuf, doc};
use common::{TEST_ID, header_bytes};
use segmentum::{
    Database, DbError, FORMAT_VERSION, IndexSpec, MAX_DOCUMENT_DEPTH, Options, WriteBatch,
    decode_document,
};
use tempfile::tempdir;

/// Far beyond the limit, and an 800 KB file: a stack of any size overflowed on
/// it, or the memory of the machine did, which grew with the square of this.
const FAR: usize = 100_000;

/// What holds the next level.
#[derive(Clone, Copy, Debug)]
enum Holder {
    Document,
    Array,
    Scope,
}

const HOLDERS: [Holder; 3] = [Holder::Document, Holder::Array, Holder::Scope];

/// The BSON of `{ "_id": id, "a": .. }` with `levels` levels, itself included.
fn nested_bytes(id: &str, levels: usize, holder: Holder) -> Vec<u8> {
    // Each level is the start of an element of the one around it, a length and
    // a zero byte at the end.
    let (kind, name, wrap): (u8, &[u8], usize) = match holder {
        Holder::Document => (0x03, b"a\0", 0),
        Holder::Array => (0x04, b"0\0", 0),
        // The scope comes after the length of the whole and an empty string.
        Holder::Scope => (0x0F, b"a\0", 9),
    };
    let step = 1 + name.len() + wrap + 5;
    let id_element = 1 + 4 + 4 + id.len() + 1;
    let mut out = Vec::new();
    for level in 1..=levels {
        let inside = 5 + (levels - level) * step;
        if level == 1 {
            out.extend_from_slice(&((inside + id_element) as i32).to_le_bytes());
            out.extend_from_slice(b"\x02_id\0");
            out.extend_from_slice(&(id.len() as i32 + 1).to_le_bytes());
            out.extend_from_slice(id.as_bytes());
            out.push(0);
        } else {
            out.push(kind);
            // The field of the document itself is `a` whatever it holds.
            out.extend_from_slice(if level == 2 { b"a\0" } else { name });
            if wrap > 0 {
                out.extend_from_slice(&((inside + wrap) as i32).to_le_bytes());
                out.extend_from_slice(b"\x01\0\0\0\0");
            }
            out.extend_from_slice(&(inside as i32).to_le_bytes());
        }
    }
    out.extend(std::iter::repeat_n(0, levels));
    out
}

/// The same as a [`Document`].
fn nested(id: &str, levels: usize, holder: Holder) -> Document {
    if levels == 1 {
        return doc! { "_id": id };
    }
    doc! { "_id": id, "a": nested_value(levels - 1, holder) }
}

/// A value of `levels` levels.
fn nested_value(levels: usize, holder: Holder) -> Bson {
    let hold = |inner: Option<Bson>| {
        let document = |inner: Option<Bson>| inner.map_or_else(Document::new, |v| doc! { "a": v });
        match holder {
            Holder::Document => Bson::Document(document(inner)),
            Holder::Array => Bson::Array(inner.into_iter().collect()),
            Holder::Scope => Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                code: String::new(),
                scope: document(inner),
            }),
        }
    };
    (1..levels).fold(hold(None), |inner, _| hold(Some(inner)))
}

/// A log as FORMAT.md describes it, one frame for each document, written here
/// since the library does not write a document nested this deep.
fn file_with(documents: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let crc = |bytes: &[u8]| crc32c::crc32c(bytes).to_le_bytes();
    let mut file = header_bytes(FORMAT_VERSION, 0, TEST_ID, [0; 4]).to_vec();
    for (id, document) in documents {
        let mut op = vec![1u8];
        op.extend_from_slice(&(id.len() as u16).to_le_bytes());
        op.extend_from_slice(id.as_bytes());
        op.extend_from_slice(&(document.len() as u32).to_le_bytes());
        op.extend_from_slice(document);
        let op_crc = crc(&op);
        op.extend_from_slice(&op_crc);
        let mut head = (op.len() as u32).to_le_bytes().to_vec();
        head.extend_from_slice(&1u32.to_le_bytes());
        head.extend_from_slice(&crc(&head));
        file.extend_from_slice(&head);
        file.extend_from_slice(&op);
        head.extend_from_slice(&op_crc);
        file.extend_from_slice(&crc(&head));
    }
    file
}

/// A database of a document of [`FAR`] levels between two shallow ones.
fn deep_file(dir: &Path, holder: Holder) -> PathBuf {
    let path = dir.join("deep.sdb");
    let documents = [
        ("a", nested_bytes("a", 3, holder)),
        ("deep", nested_bytes("deep", FAR, holder)),
        ("z", nested_bytes("z", 2, holder)),
    ];
    std::fs::write(&path, file_with(&documents)).unwrap();
    path
}

fn assert_too_deep<T: std::fmt::Debug>(result: segmentum::Result<T>, id: Option<&str>) {
    match result {
        Err(DbError::NestedTooDeeply { id: named, max }) => {
            assert_eq!(named.as_deref(), id);
            assert_eq!(max, MAX_DOCUMENT_DEPTH);
        }
        other => panic!("{other:?}"),
    }
}

/// Runs `f` on a stack of 1 MiB: half of what a thread of Rust has, and what the
/// main thread has on Windows.
fn on_a_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn the_bytes_and_the_documents_of_these_tests_are_the_same() {
    for holder in HOLDERS {
        for levels in [1, 2, 3, 50] {
            assert_eq!(
                nested_bytes("x", levels, holder),
                nested("x", levels, holder).to_vec().unwrap(),
                "{levels} levels of {holder:?}"
            );
        }
    }
}

#[test]
fn a_document_at_the_limit_goes_through_every_operation_on_a_small_stack() {
    on_a_small_stack(|| {
        for holder in HOLDERS {
            let dir = tempdir().unwrap();
            let path = dir.path().join("limit.sdb");
            let expected = nested("x", MAX_DOCUMENT_DEPTH, holder);
            let value = expected.get("a").unwrap().clone();
            {
                let db = Database::open(&path).unwrap();
                db.create_index("by_a", IndexSpec::field("a")).unwrap();
                db.insert(expected.clone()).unwrap();
                db.update(expected.clone()).unwrap();
                assert!(db.update_with("x", |_| {}).unwrap());
                let mut batch = WriteBatch::new();
                batch.put(nested("y", MAX_DOCUMENT_DEPTH, holder)).unwrap();
                db.commit(batch).unwrap();
                db.compact().unwrap();
            }
            let db = Database::open(&path).unwrap();
            let found = db.find("x").unwrap().unwrap();
            assert_eq!(found, expected);
            assert_eq!(format!("{found:?}"), format!("{expected:?}"));
            assert_eq!(format!("{found}"), format!("{expected}"));
            assert_eq!(db.scan_prefix("").map(Result::unwrap).count(), 2);
            let raw = db.find_raw("x").unwrap().unwrap();
            assert_eq!(decode_document(&raw).unwrap(), expected);
            assert_eq!(db.ids_by("by_a", &value).unwrap(), ["x", "y"]);
            assert!(db.verify().unwrap().is_clean());
        }
    });
}

#[test]
fn a_document_beyond_the_limit_is_refused_and_nothing_is_written() {
    for holder in HOLDERS {
        let dir = tempdir().unwrap();
        let path = dir.path().join("refused.sdb");
        let db = Database::open(&path).unwrap();
        db.insert(doc! { "_id": "x", "n": 1 }).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        // Deep enough to have been written once, and not read back.
        for levels in [MAX_DOCUMENT_DEPTH + 1, 2_000] {
            let deep = |id| nested(id, levels, holder);
            assert_too_deep(db.insert(deep("new")), Some("new"));
            assert_too_deep(db.update(deep("x")), Some("x"));
            assert_too_deep(db.put(deep("x")), Some("x"));
            let value = nested_value(levels - 1, holder);
            assert_too_deep(
                db.update_with("x", |doc| {
                    doc.insert("a", value);
                }),
                Some("x"),
            );
            let mut batch = WriteBatch::new();
            batch.insert(doc! { "_id": "first" }).unwrap();
            batch.insert(deep("second")).unwrap();
            match db.commit(batch) {
                Err(DbError::BatchOperation { index, source, .. }) => {
                    assert_eq!(index, 1);
                    assert_too_deep::<()>(Err(*source), Some("second"));
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(db.ids(), ["x"]);
        assert_eq!(db.find("x").unwrap().unwrap().get_i32("n").unwrap(), 1);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    }
}

#[test]
fn a_deeper_document_in_a_file_is_an_error_of_the_reads_that_decode_it() {
    for holder in HOLDERS {
        let dir = tempdir().unwrap();
        let path = deep_file(dir.path(), holder);
        assert!(Database::verify_file(&path).unwrap().is_clean());
        let db = Database::open(&path).unwrap();
        assert!(db.verify().unwrap().is_clean());

        assert_too_deep(db.find("deep"), Some("deep"));
        assert_too_deep(db.get_many(&["a", "deep"]), Some("deep"));
        assert_too_deep(db.update_with("deep", |_| {}), Some("deep"));
        for backwards in [false, true] {
            let scan = db.scan_prefix("");
            let mut items: Vec<_> = if backwards {
                scan.rev().collect()
            } else {
                scan.collect()
            };
            assert_eq!(items.len(), 3);
            assert_too_deep(items.remove(1), Some("deep"));
            assert!(items.iter().all(Result::is_ok), "{items:?}");
        }

        // The bytes can still be had, and the document deleted.
        let raw: RawDocumentBuf = db.find_raw("deep").unwrap().unwrap();
        assert_eq!(raw.as_bytes(), nested_bytes("deep", FAR, holder));
        assert_eq!(db.scan_prefix("").raw().filter(Result::is_ok).count(), 3);
        assert_too_deep(decode_document(&raw), Some("deep"));
        db.compact().unwrap();
        assert_too_deep(db.find("deep"), Some("deep"));
        assert!(db.delete("deep").unwrap());
        assert_eq!(db.scan_prefix("").filter(Result::is_ok).count(), 2);
    }
}

#[test]
fn a_deeper_document_in_a_file_has_its_place_in_an_index() {
    for holder in HOLDERS {
        let dir = tempdir().unwrap();
        let path = deep_file(dir.path(), holder);
        {
            let db = Database::open(&path).unwrap();
            db.create_index("by_a", IndexSpec::field("a")).unwrap();
            db.create_index("by_each", IndexSpec::field("a").multikey())
                .unwrap();
        }
        // The definitions are there now, so open builds the indexes.
        for options in [Options::new(), Options::new().full_walk(true)] {
            let db = Database::open_with(&path, options).unwrap();
            // Shallower first: an empty array sorts before one with an element.
            assert_eq!(db.index_ids("by_a", ..).unwrap(), ["z", "a", "deep"]);
            let shallow = nested_value(1, holder);
            assert_eq!(db.ids_by("by_a", &shallow).unwrap(), ["z"]);
        }
        let db = Database::open(&path).unwrap();
        db.put(doc! { "_id": "deep", "a": 1 }).unwrap();
        assert_eq!(db.index_ids("by_a", ..).unwrap(), ["deep", "z", "a"]);
    }
}

#[test]
fn a_search_for_a_value_beyond_the_limit_is_refused() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("search.sdb")).unwrap();
    db.create_index("by_a", IndexSpec::field("a")).unwrap();
    db.insert(doc! { "_id": "x", "a": 1 }).unwrap();
    for holder in HOLDERS {
        for levels in [MAX_DOCUMENT_DEPTH + 1, 2_000] {
            let deep = nested_value(levels, holder);
            assert_too_deep(db.find_by("by_a", &deep), None);
            assert_too_deep(db.scan_index("by_a", ..=deep), None);
        }
        let limit = nested_value(MAX_DOCUMENT_DEPTH, holder);
        assert_eq!(db.count_by("by_a", &limit).unwrap(), 0);
        assert_eq!(db.count_index("by_a", ..limit).unwrap(), 1);
    }
}

#[test]
fn index_definitions_nested_deep_are_reported_when_the_database_is_opened() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("definitions.sdb");
    drop(Database::open(&path).unwrap());
    for holder in HOLDERS {
        let mut bytes = nested_bytes("x", FAR, holder);
        bytes.extend_from_slice(&crc32c::crc32c(&bytes).to_le_bytes());
        std::fs::write(dir.path().join("definitions.sdb.secondary"), bytes).unwrap();
        match Database::open(&path) {
            Err(DbError::CorruptedData { reason, .. }) => {
                assert!(reason.contains("nested deeper"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A record whose document says it is shorter than the record. The library does
/// not write one, and `find` gave the part that the length covers for the whole.
#[test]
fn a_document_that_does_not_fill_its_record_is_an_error_of_every_read() {
    let mut document = doc! { "_id": "x", "n": 1 }.to_vec().unwrap();
    document.extend_from_slice(b"left over\0");
    let dir = tempdir().unwrap();
    let path = dir.path().join("short.sdb");
    std::fs::write(&path, file_with(&[("x", document)])).unwrap();
    let db = Database::open(&path).unwrap();
    assert!(matches!(db.find("x"), Err(DbError::Bson(_))));
    assert!(matches!(db.find_raw("x"), Err(DbError::Bson(_))));
    assert!(db.scan_prefix("").all(|item| item.is_err()));
}
