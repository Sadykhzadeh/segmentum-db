use std::collections::BTreeMap;

use crate::error::{DbError, Result};

/// In-memory index entry pointing to a record in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    /// Offset of the record: the kind byte of its put operation, where the
    /// key and then the document's length and bytes follow.
    pub offset: u64,
    /// Size of the document bytes in bytes.
    pub size: u32,
}

/// In-memory index for document lookups, ordered by key (bytewise, which for
/// UTF-8 is also code point order), so that a prefix or a range of ids is a
/// contiguous run of entries.
pub type Index = BTreeMap<String, IndexEntry>;

/// Reads the `_id` of a document as a key. A string is used as it is and an
/// ObjectId as its 24 lowercase hexadecimal characters; no other type can be a
/// key. `Ok(None)` means the document has no `_id` at all.
pub fn document_id(doc: &bson::Document) -> Result<Option<String>> {
    match doc.get("_id") {
        None => Ok(None),
        Some(bson::Bson::ObjectId(oid)) => Ok(Some(oid.to_hex())),
        Some(bson::Bson::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(DbError::UnsupportedIdType {
            found: format!("{:?}", other.element_type()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{doc, oid::ObjectId};

    #[test]
    fn test_index_insert_and_get() {
        let mut index = Index::new();
        let entry = IndexEntry {
            offset: 100,
            size: 256,
        };

        index.insert("test-id".to_string(), entry);

        assert_eq!(index.get("test-id"), Some(&entry));
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn test_index_insert_multiple() {
        let mut index = Index::new();

        for i in 0..10 {
            let entry = IndexEntry {
                offset: i * 100,
                size: 50,
            };
            index.insert(format!("id-{}", i), entry);
        }

        assert_eq!(index.len(), 10);
        assert!(index.contains_key("id-0"));
        assert!(index.contains_key("id-9"));
        assert!(!index.contains_key("id-10"));
    }

    #[test]
    fn test_index_remove() {
        let mut index = Index::new();
        let entry = IndexEntry {
            offset: 100,
            size: 256,
        };

        index.insert("test-id".to_string(), entry);
        assert_eq!(index.len(), 1);

        let removed = index.remove("test-id");
        assert_eq!(removed, Some(entry));
        assert_eq!(index.len(), 0);
        assert!(!index.contains_key("test-id"));
    }

    #[test]
    fn test_index_remove_nonexistent() {
        let mut index = Index::new();
        let removed = index.remove("nonexistent");
        assert_eq!(removed, None);
    }

    #[test]
    fn test_index_clear() {
        let mut index = Index::new();

        for i in 0..5 {
            index.insert(
                format!("id-{}", i),
                IndexEntry {
                    offset: i * 100,
                    size: 50,
                },
            );
        }

        assert_eq!(index.len(), 5);
        index.clear();
        assert_eq!(index.len(), 0);
        assert!(index.is_empty());
    }

    #[test]
    fn test_index_contains_key() {
        let mut index = Index::new();
        index.insert(
            "exists".to_string(),
            IndexEntry {
                offset: 0,
                size: 100,
            },
        );

        assert!(index.contains_key("exists"));
        assert!(!index.contains_key("does-not-exist"));
    }

    #[test]
    fn test_index_iter() {
        let mut index = Index::new();
        index.insert(
            "id-1".to_string(),
            IndexEntry {
                offset: 100,
                size: 50,
            },
        );
        index.insert(
            "id-2".to_string(),
            IndexEntry {
                offset: 200,
                size: 75,
            },
        );

        let mut count = 0;
        for (key, entry) in index.iter() {
            count += 1;
            assert!(key == "id-1" || key == "id-2");
            assert!(entry.offset == 100 || entry.offset == 200);
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn test_index_overwrite() {
        let mut index = Index::new();
        let entry1 = IndexEntry {
            offset: 100,
            size: 50,
        };
        let entry2 = IndexEntry {
            offset: 200,
            size: 75,
        };

        index.insert("same-id".to_string(), entry1);
        index.insert("same-id".to_string(), entry2);

        assert_eq!(index.len(), 1);
        assert_eq!(index.get("same-id"), Some(&entry2));
    }

    #[test]
    fn test_document_id_objectid() {
        let oid = ObjectId::new();
        let doc = doc! { "_id": oid };

        assert_eq!(document_id(&doc).unwrap(), Some(oid.to_hex()));
    }

    #[test]
    fn test_document_id_string() {
        let doc = doc! { "_id": "custom-id-123" };

        assert_eq!(
            document_id(&doc).unwrap(),
            Some("custom-id-123".to_string())
        );
    }

    #[test]
    fn test_document_id_missing() {
        let doc = doc! { "name": "test", "value": 42 };

        assert_eq!(document_id(&doc).unwrap(), None);
    }

    #[test]
    fn test_document_id_wrong_type() {
        for (doc, name) in [
            (doc! { "_id": 12345 }, "Int32"),
            (doc! { "_id": true }, "Boolean"),
            (doc! { "_id": null }, "Null"),
        ] {
            match document_id(&doc) {
                Err(DbError::UnsupportedIdType { found }) => assert_eq!(found, name),
                other => panic!("expected UnsupportedIdType, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_document_id_empty_string() {
        let doc = doc! { "_id": "" };

        assert_eq!(document_id(&doc).unwrap(), Some("".to_string()));
    }

    #[test]
    fn test_index_entry_clone() {
        let entry = IndexEntry {
            offset: 1000,
            size: 500,
        };

        let cloned = entry;
        assert_eq!(entry, cloned);
        assert_eq!(entry.offset, cloned.offset);
        assert_eq!(entry.size, cloned.size);
    }

    #[test]
    fn test_index_keys() {
        let mut index = Index::new();
        index.insert(
            "alpha".to_string(),
            IndexEntry {
                offset: 0,
                size: 10,
            },
        );
        index.insert(
            "beta".to_string(),
            IndexEntry {
                offset: 10,
                size: 20,
            },
        );
        index.insert(
            "gamma".to_string(),
            IndexEntry {
                offset: 30,
                size: 30,
            },
        );

        let keys: Vec<String> = index.keys().cloned().collect();
        assert_eq!(keys.len(), 3);
        assert!(keys.contains(&"alpha".to_string()));
        assert!(keys.contains(&"beta".to_string()));
        assert!(keys.contains(&"gamma".to_string()));
    }

    #[test]
    fn test_index_values() {
        let mut index = Index::new();
        let entry1 = IndexEntry {
            offset: 100,
            size: 50,
        };
        let entry2 = IndexEntry {
            offset: 200,
            size: 75,
        };

        index.insert("id1".to_string(), entry1);
        index.insert("id2".to_string(), entry2);

        let values: Vec<&IndexEntry> = index.values().collect();
        assert_eq!(values.len(), 2);
        assert!(values.contains(&&entry1));
        assert!(values.contains(&&entry2));
    }
}
