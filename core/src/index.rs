use std::collections::HashMap;

/// In-memory index entry pointing to a record in the file.
#[derive(Debug, Clone)]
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
