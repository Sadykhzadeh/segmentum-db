//! Documents nested up to the limit, which every operation takes, and beyond
//! it, which a write refuses: the process that read one ended with a stack
//! overflow.

use bson::{Bson, Document, JavaScriptCodeWithScope, doc};
use segmentum::{Database, DbError, IndexSpec, MAX_DOCUMENT_DEPTH, WriteBatch};
use tempfile::tempdir;

/// What holds the next level.
#[derive(Clone, Copy, Debug)]
enum Holder {
    Document,
    Array,
    Scope,
}

const HOLDERS: [Holder; 3] = [Holder::Document, Holder::Array, Holder::Scope];

/// The document `{ "_id": id, "a": .. }` with `levels` levels, itself included.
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

fn assert_too_deep<T: std::fmt::Debug>(result: segmentum::Result<T>, id: Option<&str>) {
    match result {
        Err(DbError::NestedTooDeeply { id: named, max }) => {
            assert_eq!(named.as_deref(), id);
            assert_eq!(max, MAX_DOCUMENT_DEPTH);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_document_at_the_limit_goes_through_every_operation() {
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
        assert_eq!(db.ids_by("by_a", &value).unwrap(), ["x", "y"]);
        assert!(db.verify().unwrap().is_clean());
    }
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
