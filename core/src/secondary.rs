//! Secondary indexes: the in-memory structures, and nothing about files.
//!
//! A [`Secondary`] holds every index of a database. It lives in the database's
//! read-state lock beside the primary index, so a commit changes both under one
//! hold of the write lock and a reader copies entries of both under one hold of
//! the read lock.

use std::collections::{BTreeMap, HashMap};
use std::ops::{Bound, RangeBounds};

use bson::raw::RawDocument;
use bson::{Bson, RawDocumentBuf};

use crate::error::{DbError, Result};
use crate::keys;

/// The longest name of an index, in bytes.
pub const MAX_INDEX_NAME_LENGTH: usize = 128;

/// What an index is made of: the field it reads and whether it is unique. Build
/// one with [`IndexSpec::field`] and pass it to
/// [`Database::create_index`](crate::Database::create_index).
///
/// # The order of values
///
/// An index sorts its documents by the value of the field, then by `_id`. Values
/// of every BSON type have one order, from the smallest:
///
/// 1. `MinKey`
/// 2. `Null`
/// 3. numbers (`Int32`, `Int64` and `Double`), compared by their exact value
///    whatever their type: `Int32(5)`, `Int64(5)` and `Double(5.0)` are the same
///    key and `-0.0` is `0`; an `Int64` above 2^53 is not rounded to a double;
///    every `NaN` is the same key and sorts before every other number
/// 4. strings (a `Symbol` is a string), bytewise, which for UTF-8 is code point
///    order
/// 5. documents, field by field in stored order, each by name and then by value
/// 6. arrays, element by element, a prefix before the longer array
/// 7. binary data, by subtype and then by bytes
/// 8. `ObjectId`
/// 9. `Boolean`, `false` first
/// 10. `DateTime`
/// 11. `Timestamp`, by seconds and then by increment
/// 12. regular expressions, by pattern and then by options
/// 13. `Decimal128` (by its 16 bytes, so equal values that are encoded
///     differently are different keys), JavaScript code, JavaScript code with
///     scope, `DbPointer` and `Undefined`, in this order
/// 14. `MaxKey`
///
/// An array is one value in this order: the index of an `"a"` field holding
/// `[1, 2]` has the key `[1, 2]`, and finds nothing for `1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSpec {
    path: String,
    unique: bool,
}

impl IndexSpec {
    /// An index on the field at `path`: a field name, or names joined by dots
    /// for a field of an embedded document (`"address.city"`). A path that
    /// passes through anything but a document (an array, say) finds nothing,
    /// and a field name that contains a dot cannot be indexed.
    ///
    /// A document without the field is not in the index. A document that has it
    /// as `null` is, under the key `null`.
    pub fn field(path: impl Into<String>) -> Self {
        IndexSpec {
            path: path.into(),
            unique: false,
        }
    }

    /// No two documents may have the same value in the field. A write that
    /// would break this fails with [`DbError::UniqueViolation`] before
    /// anything is written. Documents without the field never conflict.
    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// The path of the indexed field.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the index is unique.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.path.is_empty() || self.path.split('.').any(str::is_empty) {
            return Err("the field path is empty or has an empty part");
        }
        if self.path.contains('\0') {
            return Err("the field path contains a NUL byte");
        }
        Ok(())
    }
}

/// One index as [`Database::indexes`](crate::Database::indexes) reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexInfo {
    /// The name the index was created with.
    pub name: String,
    /// What it indexes.
    pub spec: IndexSpec,
    /// How many documents are in it: those that have the field.
    pub entries: usize,
}

pub(crate) fn validate_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("the name is empty".into());
    }
    if name.len() > MAX_INDEX_NAME_LENGTH {
        return Err(format!(
            "the name is {} bytes, the longest is {MAX_INDEX_NAME_LENGTH}",
            name.len()
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("the name contains a control character".into());
    }
    Ok(())
}

/// The key of the field at `path` in `doc`; `None` if there is no such field.
fn field_key(doc: &RawDocument, path: &str) -> Result<Option<Vec<u8>>> {
    let mut current = doc;
    let mut parts = path.split('.').peekable();
    while let Some(part) = parts.next() {
        let Some(value) = current
            .get(part)
            .map_err(|e| DbError::InvalidDocument(e.to_string()))?
        else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            let mut key = Vec::new();
            keys::encode(value, &mut key)?;
            return Ok(Some(key));
        }
        match value {
            bson::raw::RawBsonRef::Document(inner) => current = inner,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// One index: its entries are `value || id`, which sort by value and then by
/// id, and map to the length of the value; and `values` says which value each
/// id has, so that a change or a delete finds the entry to remove without
/// reading the old document.
struct Index {
    spec: IndexSpec,
    entries: BTreeMap<Box<[u8]>, u32>,
    values: HashMap<String, Box<[u8]>>,
}

impl Index {
    fn new(spec: IndexSpec) -> Self {
        Index {
            spec,
            entries: BTreeMap::new(),
            values: HashMap::new(),
        }
    }

    fn set(&mut self, id: &str, value: Option<Vec<u8>>) {
        if let Some(old) = self.values.get(id) {
            if value.as_deref() == Some(&**old) {
                return;
            }
            let mut entry = old.to_vec();
            entry.extend_from_slice(id.as_bytes());
            self.entries.remove(entry.as_slice());
            self.values.remove(id);
        }
        if let Some(value) = value {
            let mut entry = Vec::with_capacity(value.len() + id.len());
            entry.extend_from_slice(&value);
            entry.extend_from_slice(id.as_bytes());
            self.entries
                .insert(entry.into_boxed_slice(), value.len() as u32);
            self.values.insert(id.to_string(), value.into_boxed_slice());
        }
    }

    /// The id that has exactly this value, in a unique index.
    fn holder(&self, value: &[u8]) -> Option<&str> {
        let (entry, _) = self
            .entries
            .range::<[u8], _>((Bound::Included(value), Bound::Unbounded))
            .next()?;
        std::str::from_utf8(entry.strip_prefix(value)?).ok()
    }

    /// The ids whose value is within `[lower, upper)` in key bytes, in order of
    /// value and then of id.
    fn ids(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> impl DoubleEndedIterator<Item = &str> {
        let empty = matches!((lower, upper), (Bound::Included(l), Bound::Excluded(u)) if l >= u);
        let range = (!empty).then(|| self.entries.range::<[u8], _>((lower, upper)));
        range
            .into_iter()
            .flatten()
            .filter_map(|(entry, &value_len)| {
                std::str::from_utf8(&entry[value_len as usize..]).ok()
            })
    }
}

/// Every secondary index of a database, by name.
#[derive(Default)]
pub(crate) struct Secondary {
    indexes: BTreeMap<String, Index>,
}

/// The keys one document has in each index, in the order of the indexes.
pub(crate) type Keys = Vec<Option<Vec<u8>>>;

/// What the earlier operations of one commit have done to the indexes, which
/// the later operations are checked against. Empty, and free, without indexes.
#[derive(Default)]
pub(crate) struct Overlay {
    /// Per index: the value each touched id has by now.
    pending: Vec<HashMap<String, Option<Vec<u8>>>>,
    /// Per unique index: who has each value among the touched ids.
    holders: Vec<HashMap<Vec<u8>, String>>,
}

impl Secondary {
    pub(crate) fn overlay(&self) -> Overlay {
        Overlay {
            pending: self.indexes.iter().map(|_| HashMap::new()).collect(),
            holders: self.indexes.iter().map(|_| HashMap::new()).collect(),
        }
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.indexes.contains_key(name)
    }

    pub(crate) fn info(&self) -> Vec<IndexInfo> {
        self.indexes
            .iter()
            .map(|(name, index)| IndexInfo {
                name: name.clone(),
                spec: index.spec.clone(),
                entries: index.entries.len(),
            })
            .collect()
    }

    pub(crate) fn insert(&mut self, name: String, index: Built) {
        self.indexes.insert(name, index.0);
    }

    pub(crate) fn remove(&mut self, name: &str) -> bool {
        self.indexes.remove(name).is_some()
    }

    /// The keys of `doc` (`None` for a delete) in every index, checked against
    /// the unique indexes and against what earlier operations of the same
    /// commit did. Nothing in the indexes changes.
    pub(crate) fn stage(
        &self,
        overlay: &mut Overlay,
        id: &str,
        doc: Option<&[u8]>,
    ) -> Result<Keys> {
        let doc = match doc {
            Some(bytes) => Some(
                RawDocument::from_bytes(bytes)
                    .map_err(|e| DbError::InvalidDocument(e.to_string()))?,
            ),
            None => None,
        };
        let mut keys = Vec::with_capacity(self.indexes.len());
        for (i, (name, index)) in self.indexes.iter().enumerate() {
            let key = match doc {
                Some(doc) => field_key(doc, &index.spec.path)?,
                None => None,
            };
            if index.spec.unique
                && let Some(key) = &key
            {
                let touched = |other: &str| overlay.pending[i].contains_key(other);
                let held = overlay.holders[i]
                    .get(key)
                    .map(String::as_str)
                    .or_else(|| index.holder(key).filter(|holder| !touched(holder)));
                if let Some(holder) = held
                    && holder != id
                {
                    return Err(DbError::UniqueViolation {
                        index: name.clone(),
                        id: holder.to_string(),
                    });
                }
            }
            let previous = match overlay.pending[i].get(id) {
                Some(previous) => previous.clone(),
                None => index.values.get(id).map(|value| value.to_vec()),
            };
            if let Some(previous) = previous
                && overlay.holders[i].get(&previous).map(String::as_str) == Some(id)
            {
                overlay.holders[i].remove(&previous);
            }
            if index.spec.unique
                && let Some(key) = &key
            {
                overlay.holders[i].insert(key.clone(), id.to_string());
            }
            overlay.pending[i].insert(id.to_string(), key.clone());
            keys.push(key);
        }
        Ok(keys)
    }

    /// Applies keys that [`stage`](Self::stage) returned, once their commit is
    /// durable.
    pub(crate) fn apply(&mut self, id: &str, keys: Keys) {
        for (index, key) in self.indexes.values_mut().zip(keys) {
            index.set(id, key);
        }
    }

    /// The ids in the index `name` whose value is in `bounds`, in order of
    /// value and then of id.
    pub(crate) fn range<R: RangeBounds<Bson>>(&self, name: &str, bounds: &R) -> Result<Vec<&str>> {
        let index = self
            .indexes
            .get(name)
            .ok_or_else(|| DbError::NoSuchIndex(name.to_string()))?;
        let lower = match bounds.start_bound() {
            Bound::Included(v) => Some(keys::encode_bson(v)?),
            Bound::Excluded(v) => successor(keys::encode_bson(v)?),
            Bound::Unbounded => Some(Vec::new()),
        };
        let upper = match bounds.end_bound() {
            Bound::Included(v) => successor(keys::encode_bson(v)?),
            Bound::Excluded(v) => Some(keys::encode_bson(v)?),
            Bound::Unbounded => None,
        };
        // A lower bound that has no successor leaves nothing above it.
        let Some(lower) = lower else {
            return Ok(Vec::new());
        };
        let upper = match &upper {
            Some(u) => Bound::Excluded(u.as_slice()),
            None => Bound::Unbounded,
        };
        Ok(index
            .ids(Bound::Included(lower.as_slice()), upper)
            .collect())
    }
}

/// The smallest byte string above every string that starts with `key`; `None`
/// if there is none (`key` is all `0xFF`).
fn successor(mut key: Vec<u8>) -> Option<Vec<u8>> {
    while let Some(last) = key.pop() {
        if last != 0xFF {
            key.push(last + 1);
            return Some(key);
        }
    }
    None
}

/// An index that has been filled and is not part of the database yet.
pub(crate) struct Built(Index);

/// Builds the indexes `defs` from every document, `(id, document)` in any
/// order, in one pass. Fails with [`DbError::UniqueViolation`] if a unique
/// index finds a value twice.
pub(crate) fn build(
    defs: &[(String, IndexSpec)],
    documents: impl Iterator<Item = Result<(String, RawDocumentBuf)>>,
) -> Result<Vec<(String, Built)>> {
    let mut indexes: Vec<Index> = defs
        .iter()
        .map(|(_, spec)| Index::new(spec.clone()))
        .collect();
    for item in documents {
        let (id, doc) = item?;
        for (index, (name, _)) in indexes.iter_mut().zip(defs) {
            if let Some(key) = field_key(&doc, &index.spec.path)? {
                if index.spec.unique
                    && let Some(holder) = index.holder(&key)
                {
                    return Err(DbError::UniqueViolation {
                        index: name.clone(),
                        id: holder.to_string(),
                    });
                }
                index.set(&id, Some(key));
            }
        }
    }
    Ok(defs
        .iter()
        .map(|(name, _)| name.clone())
        .zip(indexes.into_iter().map(Built))
        .collect())
}
