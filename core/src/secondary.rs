//! Secondary indexes: the in-memory structures, and nothing about files.
//!
//! A [`Secondary`] holds every index of a database. It lives in the database's
//! read-state lock beside the primary index, so a commit changes both under one
//! hold of the write lock and a reader copies entries of both under one hold of
//! the read lock.

use std::collections::{BTreeMap, HashMap};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};

use bson::raw::{RawBsonRef, RawDocument};
use bson::{Bson, RawDocumentBuf};

use crate::crc::crc32c;
use crate::error::{DbError, Result};
use crate::keys;

/// The longest name of an index, in bytes.
pub const MAX_INDEX_NAME_LENGTH: usize = 128;

/// The most bytes a definitions file may have. It is read whole, and a list of
/// names and paths never comes near this, so a larger file is not one of ours.
const MAX_DEFINITIONS_SIZE: usize = 16 * 1024 * 1024;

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
    paths: Vec<String>,
    unique: bool,
    multikey: bool,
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
            paths: vec![path.into()],
            unique: false,
            multikey: false,
        }
    }

    /// A compound index on several fields, each given as for
    /// [`IndexSpec::field`]. A document's key is the tuple of its values, and
    /// tuples are ordered by the first value, then by the second, and so on;
    /// the order of the fields matters. A document that lacks any one of the
    /// fields is not in the index, and a unique compound index refuses two
    /// documents with the same whole tuple.
    ///
    /// Query it with [`Database::find_by_values`](crate::Database::find_by_values)
    /// and [`Database::scan_index_prefixed`](crate::Database::scan_index_prefixed),
    /// which take the leading values of the tuple: everything with `city` equal
    /// to a value, or `city` equal and `age` in a range, is a contiguous run of
    /// the index.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("people.sdb"))?;
    /// db.create_index("by_city_age", IndexSpec::fields(["city", "age"]))?;
    /// db.insert(doc! { "_id": "a", "city": "Baku", "age": 40 })?;
    /// db.insert(doc! { "_id": "b", "city": "Baku", "age": 25 })?;
    /// db.insert(doc! { "_id": "c", "city": "Ganja", "age": 30 })?;
    ///
    /// // Everyone in Baku, youngest first.
    /// let baku: Vec<String> = db
    ///     .find_by_values("by_city_age", &[Bson::from("Baku")])?
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(baku, ["b", "a"]);
    ///
    /// // In Baku and at least 30.
    /// let older = db.scan_index_prefixed("by_city_age", &[Bson::from("Baku")], Bson::Int32(30)..)?;
    /// assert_eq!(older.count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn fields<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        IndexSpec {
            paths: paths.into_iter().map(Into::into).collect(),
            unique: false,
            multikey: false,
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

    /// Indexes the elements of an array: a document whose field is an array
    /// has one entry for each distinct element, so that
    /// [`Database::find_by`](crate::Database::find_by) with a value finds the
    /// documents whose array holds it. A field that is not an array is one entry,
    /// as in any index, an empty array has none, and the elements of a nested
    /// array are not entered one by one: the inner array is the key.
    ///
    /// For a unique index no two documents may hold the same element; the
    /// repeats inside one document are one element. A range scan returns a
    /// document once for each of its elements that is in the range. Only an
    /// index on one field can be a multikey index.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("posts.sdb"))?;
    /// db.create_index("by_tag", IndexSpec::field("tags").multikey())?;
    /// db.insert(doc! { "_id": "p1", "tags": ["rust", "db"] })?;
    /// db.insert(doc! { "_id": "p2", "tags": ["db"] })?;
    ///
    /// let with_db = db.find_by("by_tag", &Bson::from("db"))?.count();
    /// assert_eq!(with_db, 2);
    /// assert_eq!(db.find_by("by_tag", &Bson::from("rust"))?.count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn multikey(mut self) -> Self {
        self.multikey = true;
        self
    }

    /// Whether the index holds the elements of arrays, see
    /// [`IndexSpec::multikey`].
    pub fn is_multikey(&self) -> bool {
        self.multikey
    }

    /// The path of the indexed field; of the first one for a compound index.
    pub fn path(&self) -> &str {
        self.paths.first().map_or("", String::as_str)
    }

    /// The paths of the indexed fields, in the order of the key.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Whether the index is unique.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.paths.is_empty() {
            return Err("there is no field");
        }
        if self.multikey && self.paths.len() != 1 {
            return Err("a multikey index is on one field");
        }
        for (i, path) in self.paths.iter().enumerate() {
            if path.is_empty() || path.split('.').any(str::is_empty) {
                return Err("a field path is empty or has an empty part");
            }
            if path.contains('\0') {
                return Err("a field path contains a NUL byte");
            }
            if self.paths[..i].contains(path) {
                return Err("a field is named twice");
            }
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
    /// How many entries it has: one for each document that has the field, or
    /// for each distinct element of an array in a multikey index.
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

/// The keys of `doc` in an index: none if it has no key there, one for every
/// index but a multikey one, and for that one a key for each distinct element
/// of the array, in order.
fn index_keys(doc: &RawDocument, spec: &IndexSpec) -> Result<Vec<Vec<u8>>> {
    if spec.multikey {
        let Some(value) = field_value(doc, &spec.paths[0])? else {
            return Ok(Vec::new());
        };
        if let RawBsonRef::Array(items) = value {
            let mut keys = Vec::new();
            for item in items {
                let mut key = Vec::new();
                keys::encode(
                    item.map_err(|e| DbError::InvalidDocument(e.to_string()))?,
                    &mut key,
                )?;
                keys.push(key);
            }
            keys.sort_unstable();
            keys.dedup();
            return Ok(keys);
        }
        let mut key = Vec::new();
        keys::encode(value, &mut key)?;
        return Ok(vec![key]);
    }
    let mut key = Vec::new();
    for path in &spec.paths {
        match field_value(doc, path)? {
            Some(value) => keys::encode(value, &mut key)?,
            None => return Ok(Vec::new()),
        }
    }
    Ok(vec![key])
}

/// The value of the field at `path` in `doc`; `None` if there is no such field.
fn field_value<'a>(doc: &'a RawDocument, path: &str) -> Result<Option<RawBsonRef<'a>>> {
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
            return Ok(Some(value));
        }
        match value {
            RawBsonRef::Document(inner) => current = inner,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// What an index remembers of the keys of a document: one in nearly every case.
enum Stored {
    One(Box<[u8]>),
    Many(Box<[Box<[u8]>]>),
}

impl Stored {
    fn from_keys(mut keys: Vec<Vec<u8>>) -> Self {
        if keys.len() == 1 {
            Stored::One(keys.remove(0).into_boxed_slice())
        } else {
            Stored::Many(keys.into_iter().map(Vec::into_boxed_slice).collect())
        }
    }

    fn as_slice(&self) -> &[Box<[u8]>] {
        match self {
            Stored::One(key) => std::slice::from_ref(key),
            Stored::Many(keys) => keys,
        }
    }
}

/// One index: its entries are `value || id`, which sort by value and then by
/// id, and map to the length of the value; and `values` says which value each
/// id has, so that a change or a delete finds the entry to remove without
/// reading the old document.
struct Index {
    spec: IndexSpec,
    entries: BTreeMap<Box<[u8]>, u32>,
    values: HashMap<String, Stored>,
}

impl Index {
    fn new(spec: IndexSpec) -> Self {
        Index {
            spec,
            entries: BTreeMap::new(),
            values: HashMap::new(),
        }
    }

    fn set(&mut self, id: &str, keys: Vec<Vec<u8>>) {
        if let Some(old) = self.values.get(id) {
            let old = old.as_slice();
            if old.len() == keys.len() && old.iter().zip(&keys).all(|(a, b)| **a == **b) {
                return;
            }
            for key in old {
                let mut entry = key.to_vec();
                entry.extend_from_slice(id.as_bytes());
                self.entries.remove(entry.as_slice());
            }
            self.values.remove(id);
        }
        if keys.is_empty() {
            return;
        }
        for key in &keys {
            let mut entry = Vec::with_capacity(key.len() + id.len());
            entry.extend_from_slice(key);
            entry.extend_from_slice(id.as_bytes());
            self.entries
                .insert(entry.into_boxed_slice(), key.len() as u32);
        }
        self.values.insert(id.to_string(), Stored::from_keys(keys));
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
    fn ids<'a, 'b>(
        &'a self,
        lower: &'b Bound<Vec<u8>>,
        upper: &'b Bound<Vec<u8>>,
    ) -> impl DoubleEndedIterator<Item = &'a str> {
        let empty = matches!((lower, upper), (Bound::Included(l), Bound::Excluded(u)) if l >= u);
        let range = (!empty).then(|| {
            self.entries
                .range::<[u8], _>((as_slice(lower), as_slice(upper)))
        });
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
pub(crate) type Keys = Vec<Vec<Vec<u8>>>;

/// What the earlier operations of one commit have done to the indexes, which
/// the later operations are checked against. Empty, and free, without indexes.
#[derive(Default)]
pub(crate) struct Overlay {
    /// Per index: the value each touched id has by now.
    pending: Vec<HashMap<String, Vec<Vec<u8>>>>,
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

    pub(crate) fn specs(&self) -> Vec<(String, IndexSpec)> {
        self.indexes
            .iter()
            .map(|(name, index)| (name.clone(), index.spec.clone()))
            .collect()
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
        track: bool,
    ) -> Result<Keys> {
        let doc = match doc {
            Some(bytes) => Some(
                RawDocument::from_bytes(bytes)
                    .map_err(|e| DbError::InvalidDocument(e.to_string()))?,
            ),
            None => None,
        };
        let mut all = Vec::with_capacity(self.indexes.len());
        for (i, (name, index)) in self.indexes.iter().enumerate() {
            let keys = match doc {
                Some(doc) => index_keys(doc, &index.spec)?,
                None => Vec::new(),
            };
            if index.spec.unique {
                for key in &keys {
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
            }
            if !track {
                // A commit of one operation has no later operation to check
                // against what this one did.
                all.push(keys);
                continue;
            }
            let previous: Vec<Vec<u8>> = match overlay.pending[i].get(id) {
                Some(previous) => previous.clone(),
                None => index
                    .values
                    .get(id)
                    .map(|stored| stored.as_slice().iter().map(|k| k.to_vec()).collect())
                    .unwrap_or_default(),
            };
            if index.spec.unique {
                for key in &previous {
                    if overlay.holders[i].get(key).map(String::as_str) == Some(id) {
                        overlay.holders[i].remove(key);
                    }
                }
                for key in &keys {
                    overlay.holders[i].insert(key.clone(), id.to_string());
                }
            }
            overlay.pending[i].insert(id.to_string(), keys.clone());
            all.push(keys);
        }
        Ok(all)
    }

    /// Applies keys that [`stage`](Self::stage) returned, once their commit is
    /// durable.
    pub(crate) fn apply(&mut self, id: &str, keys: Keys) {
        for (index, keys) in self.indexes.values_mut().zip(keys) {
            index.set(id, keys);
        }
    }

    /// The ids in the index `name` whose tuple starts with the values of
    /// `prefix` and continues with a value in `bounds`, in order of tuple and
    /// then of id. With no `prefix`, the first value is in `bounds`.
    pub(crate) fn range<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: &R,
    ) -> Result<Vec<&str>> {
        Ok(match self.locate(name, prefix, bounds)? {
            Some((index, lower, upper)) => index.ids(&lower, &upper).collect(),
            None => Vec::new(),
        })
    }

    /// The first `n` ids of [`range`](Self::range), in the same order, found
    /// from the start without walking the rest of the range.
    pub(crate) fn range_first<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: &R,
        n: usize,
    ) -> Result<Vec<&str>> {
        Ok(match self.locate(name, prefix, bounds)? {
            Some((index, lower, upper)) => index.ids(&lower, &upper).take(n).collect(),
            None => Vec::new(),
        })
    }

    /// The last `n` ids of [`range`](Self::range), in the same order, found
    /// from the end without walking the rest of the range.
    pub(crate) fn range_last<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: &R,
        n: usize,
    ) -> Result<Vec<&str>> {
        Ok(match self.locate(name, prefix, bounds)? {
            Some((index, lower, upper)) => {
                let mut ids: Vec<&str> = index.ids(&lower, &upper).rev().take(n).collect();
                ids.reverse();
                ids
            }
            None => Vec::new(),
        })
    }

    /// How many entries [`range`](Self::range) would return.
    pub(crate) fn count<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: &R,
    ) -> Result<usize> {
        Ok(match self.locate(name, prefix, bounds)? {
            Some((index, lower, upper)) => index.ids(&lower, &upper).count(),
            None => 0,
        })
    }

    /// The index `name` and the byte bounds of the entries of a query; `None`
    /// when no entry can match.
    #[allow(clippy::type_complexity)]
    fn locate<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: &R,
    ) -> Result<Option<(&Index, Bound<Vec<u8>>, Bound<Vec<u8>>)>> {
        let index = self
            .indexes
            .get(name)
            .ok_or_else(|| DbError::NoSuchIndex(name.to_string()))?;
        let fields = index.spec.paths.len();
        let unbounded = matches!(
            (bounds.start_bound(), bounds.end_bound()),
            (Bound::Unbounded, Bound::Unbounded)
        );
        if prefix.len() > fields || (prefix.len() == fields && !unbounded) {
            return Err(DbError::InvalidIndex {
                name: name.to_string(),
                reason: format!(
                    "the index has {fields} field(s): {} value(s) leave nothing to apply the range to",
                    prefix.len()
                ),
            });
        }
        let mut head = Vec::new();
        for value in prefix {
            head.extend_from_slice(&keys::encode_bson(value)?);
        }
        let with_head = |v: &Bson| -> Result<Vec<u8>> {
            let mut key = head.clone();
            key.extend_from_slice(&keys::encode_bson(v)?);
            Ok(key)
        };
        let lower = match bounds.start_bound() {
            Bound::Included(v) => Some(with_head(v)?),
            Bound::Excluded(v) => successor(with_head(v)?),
            Bound::Unbounded => Some(head.clone()),
        };
        let upper = match bounds.end_bound() {
            Bound::Included(v) => successor(with_head(v)?),
            Bound::Excluded(v) => Some(with_head(v)?),
            Bound::Unbounded => successor(head.clone()),
        };
        // A lower bound that has no successor leaves nothing above it.
        let Some(lower) = lower else {
            return Ok(None);
        };
        let upper = match upper {
            Some(u) => Bound::Excluded(u),
            None => Bound::Unbounded,
        };
        Ok(Some((index, Bound::Included(lower), upper)))
    }
}

fn as_slice(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match bound {
        Bound::Included(b) => Bound::Included(b.as_slice()),
        Bound::Excluded(b) => Bound::Excluded(b.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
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

/// An entry, the length of its value and the position of its document.
type Row = (Box<[u8]>, u32, u64);

/// One index while it is built: its entries so far, and the first document
/// whose keys could not be made.
struct Building {
    index: Index,
    rows: Vec<Row>,
    failed: Option<(u64, DbError)>,
}

impl Building {
    /// Adds the documents of `chunk`, the first of which is the `base`th.
    fn feed(&mut self, chunk: &[(String, RawDocumentBuf)], base: u64) {
        if self.failed.is_some() {
            return;
        }
        for (offset, (id, doc)) in chunk.iter().enumerate() {
            let keys = match index_keys(doc, &self.index.spec) {
                Ok(keys) => keys,
                Err(e) => {
                    let e = match e {
                        DbError::InvalidDocument(reason) => DbError::InvalidDocument(format!(
                            "the document '{id}' cannot be indexed: {reason}"
                        )),
                        other => other,
                    };
                    self.failed = Some((base + offset as u64, e));
                    return;
                }
            };
            if keys.is_empty() {
                continue;
            }
            for key in &keys {
                let mut entry = Vec::with_capacity(key.len() + id.len());
                entry.extend_from_slice(key);
                entry.extend_from_slice(id.as_bytes());
                self.rows.push((
                    entry.into_boxed_slice(),
                    key.len() as u32,
                    base + offset as u64,
                ));
            }
            self.index
                .values
                .insert(id.clone(), Stored::from_keys(keys));
        }
    }

    /// Sorts the entries, checks them if the index is unique and puts them in
    /// the map.
    fn finish(mut self, name: &str) -> Result<(String, Built)> {
        let mut rows = std::mem::take(&mut self.rows);
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if self.index.spec.unique {
            let mut worst: Option<(u64, &str)> = None;
            let mut start = 0;
            while start < rows.len() {
                let value = &rows[start].0[..rows[start].1 as usize];
                let mut end = start + 1;
                while end < rows.len() && &rows[end].0[..rows[end].1 as usize] == value {
                    end += 1;
                }
                if end - start > 1 {
                    // The document that comes first in the file holds the
                    // value, and the one after it is where a build one
                    // document at a time meets the clash.
                    let mut first: Option<&Row> = None;
                    let mut second_at = u64::MAX;
                    for row in &rows[start..end] {
                        match first {
                            Some(f) if f.2 < row.2 => second_at = second_at.min(row.2),
                            Some(f) => {
                                second_at = second_at.min(f.2);
                                first = Some(row);
                            }
                            None => first = Some(row),
                        }
                    }
                    if let Some(f) = first
                        && worst.is_none_or(|(at, _)| second_at < at)
                    {
                        let id = std::str::from_utf8(&f.0[f.1 as usize..]).unwrap_or("");
                        worst = Some((second_at, id));
                    }
                }
                start = end;
            }
            if let Some((_, id)) = worst {
                return Err(DbError::UniqueViolation {
                    index: name.to_string(),
                    id: id.to_string(),
                });
            }
        }
        self.index.entries = rows
            .into_iter()
            .map(|(entry, len, _)| (entry, len))
            .collect();
        Ok((name.to_string(), Built(self.index)))
    }
}

/// The documents handed to the indexes at a time.
const BUILD_CHUNK: usize = 4096;

/// ... and at most about this many bytes of them, so that large documents are
/// not all in memory at once.
const BUILD_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Below this many documents the indexes are built on one thread: starting
/// threads costs more than it saves.
const PARALLEL_BUILD_FROM: usize = 20_000;

/// Builds the indexes `defs` from every document, `(id, document)` in any
/// order, in one pass. Fails with [`DbError::UniqueViolation`] if a unique
/// index finds a value twice; it names the document that came first.
///
/// The entries of an index are collected, sorted once and put into the map in
/// order, which makes the map in a fraction of the time that one insert at a
/// time takes and leaves its nodes full. With many documents and more than one
/// index, the indexes are built on several threads, each taking whole indexes:
/// every index sees the documents in the same order as on one thread, so the
/// contents and the errors do not depend on the number of threads.
pub(crate) fn build(
    defs: &[(String, IndexSpec)],
    documents: impl Iterator<Item = Result<(String, RawDocumentBuf)>>,
) -> Result<Vec<(String, Built)>> {
    let capacity = documents.size_hint().0;
    let mut building: Vec<Building> = defs
        .iter()
        .map(|(_, spec)| {
            let mut index = Index::new(spec.clone());
            index.values.reserve(capacity);
            Building {
                index,
                rows: Vec::with_capacity(capacity),
                failed: None,
            }
        })
        .collect();
    let threads = if capacity >= PARALLEL_BUILD_FROM {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(building.len())
    } else {
        1
    };
    let mut documents = documents;
    let mut base = 0u64;
    let mut read_error = None;
    let mut exhausted = false;
    loop {
        let mut chunk = Vec::with_capacity(BUILD_CHUNK);
        let mut bytes = 0usize;
        while chunk.len() < BUILD_CHUNK && bytes < BUILD_CHUNK_BYTES {
            match documents.next() {
                Some(Ok(item)) => {
                    bytes += item.1.as_bytes().len();
                    chunk.push(item);
                }
                Some(Err(e)) => {
                    read_error = Some(e);
                    break;
                }
                None => {
                    exhausted = true;
                    break;
                }
            }
        }
        if chunk.is_empty() {
            break;
        }
        if threads > 1 {
            let per_thread = building.len().div_ceil(threads);
            std::thread::scope(|scope| {
                for group in building.chunks_mut(per_thread) {
                    let chunk = &chunk;
                    scope.spawn(move || {
                        for one in group {
                            one.feed(chunk, base);
                        }
                    });
                }
            });
        } else {
            for one in &mut building {
                one.feed(&chunk, base);
            }
        }
        base += chunk.len() as u64;
        if read_error.is_some() || exhausted {
            break;
        }
    }
    // The documents before a read error were all fed, so a key that could not
    // be made in one of them comes first; of those, the earliest document and
    // then the first index.
    let failure = building
        .iter_mut()
        .filter_map(|b| b.failed.take())
        .min_by_key(|(position, _)| *position);
    if let Some((_, e)) = failure {
        return Err(e);
    }
    if let Some(e) = read_error {
        return Err(e);
    }
    let finished: Vec<Result<(String, Built)>> = if threads > 1 {
        let per_thread = building.len().div_ceil(threads);
        let mut names = defs.iter().map(|(name, _)| name.as_str());
        let mut groups: Vec<Vec<(&str, Building)>> = Vec::new();
        let mut rest = building.into_iter();
        loop {
            let group: Vec<(&str, Building)> =
                names.by_ref().zip(rest.by_ref()).take(per_thread).collect();
            if group.is_empty() {
                break;
            }
            groups.push(group);
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = groups
                .into_iter()
                .map(|group| {
                    scope.spawn(move || {
                        group
                            .into_iter()
                            .map(|(name, one)| one.finish(name))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("an index build thread panicked"))
                .collect()
        })
    } else {
        defs.iter()
            .zip(building)
            .map(|((name, _), one)| one.finish(name))
            .collect()
    };
    finished.into_iter().collect()
}

/// The file that holds the definitions of the indexes of a database: its name
/// with `.secondary` appended.
pub(crate) fn path_of(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".secondary");
    db_path.with_file_name(name)
}

/// The temporary file the definitions are written to before they are renamed
/// into place.
pub(crate) fn temp_path_of(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".secondary.tmp");
    db_path.with_file_name(name)
}

/// The BSON document of the definitions followed by its CRC-32C. Unlike the
/// index snapshot this file is not a cache: the definitions exist nowhere else,
/// so a damaged one is an error and not a reason to start without indexes.
pub(crate) fn encode_definitions(defs: &[(String, IndexSpec)]) -> Vec<u8> {
    let indexes: Vec<Bson> = defs
        .iter()
        .map(|(name, spec)| {
            Bson::Document(bson::doc! {
                "name": name.as_str(),
                "fields": spec.paths.iter().map(|p| Bson::from(p.as_str())).collect::<Vec<_>>(),
                "unique": spec.unique,
                "multikey": spec.multikey,
            })
        })
        .collect();
    let doc = bson::doc! {
        "segmentum": "secondary indexes",
        "version": 1,
        "indexes": indexes,
    };
    // A document of strings and booleans always encodes.
    let mut out = doc.to_vec().unwrap_or_default();
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Whether `open` would read the file that [`encode_definitions`] writes for
/// `defs`: a longer one is refused.
pub(crate) fn definitions_fit(defs: &[(String, IndexSpec)]) -> bool {
    encode_definitions(defs).len() <= MAX_DEFINITIONS_SIZE
}

/// Decodes what [`encode_definitions`] wrote. The `Err` says what is wrong.
pub(crate) fn decode_definitions(
    bytes: &[u8],
) -> std::result::Result<Vec<(String, IndexSpec)>, String> {
    if bytes.len() > MAX_DEFINITIONS_SIZE {
        return Err(format!(
            "the file is larger than the {MAX_DEFINITIONS_SIZE} bytes that any list of definitions takes"
        ));
    }
    let Some(split) = bytes.len().checked_sub(4) else {
        return Err("the file is shorter than its checksum".into());
    };
    let (body, trailer) = bytes.split_at(split);
    let stored = u32::from_le_bytes(trailer.try_into().unwrap_or_default());
    if crc32c(body) != stored {
        return Err("the checksum does not match".into());
    }
    let mut reader = body;
    let doc = bson::Document::from_reader(&mut reader).map_err(|e| e.to_string())?;
    if !reader.is_empty() {
        return Err("there are bytes after the definitions".into());
    }
    // A key this build does not know is something a different build wrote or
    // somebody edited: building the indexes without it would build other
    // indexes than the ones the file describes.
    if let Some(key) = doc
        .keys()
        .find(|k| !["segmentum", "version", "indexes"].contains(&k.as_str()))
    {
        return Err(format!(
            "it has a field '{key}' that this build does not know"
        ));
    }
    if doc.get_str("segmentum").ok() != Some("secondary indexes") {
        return Err("it is not a file of index definitions".into());
    }
    match doc.get_i32("version") {
        Ok(1) => {}
        Ok(other) => return Err(format!("version {other} is not one this build reads")),
        Err(_) => return Err("it has no version".into()),
    }
    let list = doc.get_array("indexes").map_err(|e| e.to_string())?;
    let mut defs = Vec::with_capacity(list.len());
    for item in list {
        let entry = item.as_document().ok_or("an index is not a document")?;
        if let Some(key) = entry
            .keys()
            .find(|k| !["name", "fields", "unique", "multikey"].contains(&k.as_str()))
        {
            return Err(format!(
                "an index has a field '{key}' that this build does not know"
            ));
        }
        let name = entry.get_str("name").map_err(|e| e.to_string())?;
        let fields = entry.get_array("fields").map_err(|e| e.to_string())?;
        let paths = fields
            .iter()
            .map(|f| f.as_str().map(str::to_string))
            .collect::<Option<Vec<String>>>()
            .ok_or("a field path is not a string")?;
        let unique = entry.get_bool("unique").map_err(|e| e.to_string())?;
        let multikey = entry.get_bool("multikey").map_err(|e| e.to_string())?;
        let spec = IndexSpec {
            paths,
            unique,
            multikey,
        };
        validate_name(name).map_err(|e| format!("index '{name}': {e}"))?;
        if defs.iter().any(|(other, _)| other == name) {
            return Err(format!("the index '{name}' is defined twice"));
        }
        spec.validate()
            .map_err(|e| format!("index '{name}': {e}"))?;
        defs.push((name.to_string(), spec));
    }
    Ok(defs)
}

/// Reads the definitions beside the database file; none if there is no file.
pub(crate) fn load_definitions(db_path: &Path) -> Result<Vec<(String, IndexSpec)>> {
    let path = path_of(db_path);
    let corrupted = |reason: String| DbError::CorruptedData {
        offset: 0,
        reason: format!("the index definitions in {}: {reason}", path.display()),
    };
    // Say so before reading a file that no list of definitions fills.
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > MAX_DEFINITIONS_SIZE as u64
    {
        return Err(corrupted(format!(
            "the file is larger than the {MAX_DEFINITIONS_SIZE} bytes that any list of definitions takes"
        )));
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    decode_definitions(&bytes).map_err(corrupted)
}
