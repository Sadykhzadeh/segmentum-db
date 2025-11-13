use std::collections::HashMap;

/// In-memory index entry pointing to a record in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// Offset of the document bytes (after the length header).
    pub offset: u64,
    /// Size of the document bytes in bytes.
    pub size: u32,
}

/// In-memory index for fast document lookups.
pub type Index = HashMap<String, IndexEntry>;

/// Extracts `_id` as string. Supports ObjectId and string `_id`.
pub fn extract_id_as_string(doc: &bson::Document) -> Option<String> {
    if let Some(bson::Bson::ObjectId(oid)) = doc.get("_id") {
        return Some(oid.to_hex());
    }
    if let Some(bson::Bson::String(s)) = doc.get("_id") {
        return Some(s.clone());
    }
    None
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

        index.insert("test-id".to_string(), entry.clone());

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

        index.insert("test-id".to_string(), entry.clone());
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
        index.insert("same-id".to_string(), entry2.clone());

        assert_eq!(index.len(), 1);
        assert_eq!(index.get("same-id"), Some(&entry2));
    }

    #[test]
    fn test_extract_id_as_string_objectid() {
        let oid = ObjectId::new();
        let doc = doc! { "_id": oid };

        let result = extract_id_as_string(&doc);
        assert_eq!(result, Some(oid.to_hex()));
    }

    #[test]
    fn test_extract_id_as_string_string() {
        let doc = doc! { "_id": "custom-id-123" };

        let result = extract_id_as_string(&doc);
        assert_eq!(result, Some("custom-id-123".to_string()));
    }

    #[test]
    fn test_extract_id_as_string_missing() {
        let doc = doc! { "name": "test", "value": 42 };

        let result = extract_id_as_string(&doc);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_id_as_string_wrong_type() {
        // Test with integer _id (not supported)
        let doc = doc! { "_id": 12345 };
        let result = extract_id_as_string(&doc);
        assert_eq!(result, None);

        // Test with boolean _id (not supported)
        let doc = doc! { "_id": true };
        let result = extract_id_as_string(&doc);
        assert_eq!(result, None);

        // Test with null _id
        let doc = doc! { "_id": null };
        let result = extract_id_as_string(&doc);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_id_as_string_empty_string() {
        let doc = doc! { "_id": "" };

        let result = extract_id_as_string(&doc);
        assert_eq!(result, Some("".to_string()));
    }

    #[test]
    fn test_index_entry_clone() {
        let entry = IndexEntry {
            offset: 1000,
            size: 500,
        };

        let cloned = entry.clone();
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

        index.insert("id1".to_string(), entry1.clone());
        index.insert("id2".to_string(), entry2.clone());

        let values: Vec<&IndexEntry> = index.values().collect();
        assert_eq!(values.len(), 2);
        assert!(values.contains(&&entry1));
        assert!(values.contains(&&entry2));
    }
}
