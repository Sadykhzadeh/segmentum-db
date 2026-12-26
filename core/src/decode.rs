//! Turning the stored bytes of a document into a [`Document`], and the limit on
//! how deep one is nested.
//!
//! Decoding, encoding, cloning and dropping a [`Document`] all recurse once for
//! each level, in this crate and in `bson`, so a document that is nested deep
//! enough ends the process with a stack overflow. Every place that takes a
//! document in, from a caller or from a file, checks it against
//! [`MAX_DOCUMENT_DEPTH`] here.

use bson::raw::{RawArrayIter, RawBsonRef, RawDocument};
use bson::{Bson, Document, JavaScriptCodeWithScope};

use crate::error::{DbError, Result};

/// The most levels of documents and arrays inside each other that a document
/// may have, itself included: `{ "a": 1 }` has one level and `{ "a": [{}] }`
/// three. The scope of JavaScript code is a document inside another.
// Of what is done with a document, encoding it takes the most stack for each
// level: 3.5 KiB in a debug build, 0.6 KiB in a release build. 200 levels fit
// in the 1 MiB that the main thread has on Windows, half of what a thread of
// Rust has.
pub const MAX_DOCUMENT_DEPTH: usize = 200;

/// Why the bytes of a document did not become a [`Document`].
#[derive(Debug)]
pub(crate) enum DecodeError {
    /// It is nested deeper than [`MAX_DOCUMENT_DEPTH`].
    TooDeep,
    /// The bytes are not BSON.
    Bson(bson::error::Error),
}

impl From<bson::error::Error> for DecodeError {
    fn from(e: bson::error::Error) -> Self {
        DecodeError::Bson(e)
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::TooDeep => {
                write!(f, "it is nested deeper than {MAX_DOCUMENT_DEPTH} levels")
            }
            DecodeError::Bson(e) => e.fmt(f),
        }
    }
}

impl DecodeError {
    /// The error of a read of the document `id`.
    pub(crate) fn of_document(self, id: Option<String>) -> DbError {
        match self {
            DecodeError::TooDeep => DbError::NestedTooDeeply {
                id,
                max: MAX_DOCUMENT_DEPTH,
            },
            DecodeError::Bson(e) => DbError::Bson(e),
        }
    }
}

/// Decodes a document read as bytes, by [`Database::find_raw`] or
/// [`Scan::raw`], into what [`Database::find`] gives for it: read raw, look at
/// a few fields, and decode the documents that are wanted.
///
/// It gives the [`Document`] that `Document::try_from` of `bson` gives, except
/// for a document of more than [`MAX_DOCUMENT_DEPTH`] levels, which a file from
/// elsewhere may hold and which takes that conversion down with a stack
/// overflow or for want of memory: that is [`DbError::NestedTooDeeply`].
///
/// ```
/// # use bson::doc;
/// # use segmentum::{Database, Result};
/// # fn main() -> Result<()> {
/// # let dir = tempfile::tempdir()?;
/// # let db = Database::open(dir.path().join("example.sdb"))?;
/// db.insert(doc! { "_id": "task/1", "state": "done", "log": ["a", "b"] })?;
/// db.insert(doc! { "_id": "task/2", "state": "queued", "log": ["c"] })?;
/// let mut queued = Vec::new();
/// for item in db.scan_prefix("task/").raw() {
///     let (_, raw) = item?;
///     if raw.get_str("state")? == "queued" {
///         queued.push(segmentum::decode_document(&raw)?);
///     }
/// }
/// assert_eq!(queued, [doc! { "_id": "task/2", "state": "queued", "log": ["c"] }]);
/// # Ok(())
/// # }
/// ```
///
/// [`Database::find`]: crate::Database::find
/// [`Database::find_raw`]: crate::Database::find_raw
/// [`Scan::raw`]: crate::Scan::raw
pub fn decode_document(raw: &RawDocument) -> Result<Document> {
    walk(raw).map_err(|e| {
        e.of_document(match raw.get("_id") {
            Ok(Some(RawBsonRef::String(id))) => Some(id.to_string()),
            Ok(Some(RawBsonRef::ObjectId(id))) => Some(id.to_hex()),
            _ => None,
        })
    })
}

/// Decodes one document that fills `bytes`.
///
/// `Document::from_reader` gives the same document, but calls itself for each
/// level and copies the bytes of every document and array once for each level
/// they are nested, so that 100,000 levels in 800 KB take gigabytes.
pub(crate) fn decode(bytes: &[u8]) -> std::result::Result<Document, DecodeError> {
    walk(RawDocument::from_bytes(bytes)?)
}

/// A document or an array that is being decoded: its name in the one around it,
/// what is left of it and what it has so far.
struct Level<'a> {
    name: String,
    rest: Rest<'a>,
    out: Bson,
}

enum Rest<'a> {
    Document(<&'a RawDocument as IntoIterator>::IntoIter),
    Array(RawArrayIter<'a>),
}

impl<'a> Level<'a> {
    /// The start of `value` if it holds other values.
    fn of(name: &str, value: RawBsonRef<'a>) -> Option<Self> {
        let (rest, out) = match value {
            RawBsonRef::Document(doc) => (
                Rest::Document(doc.into_iter()),
                Bson::Document(Document::new()),
            ),
            RawBsonRef::Array(items) => (Rest::Array(items.into_iter()), Bson::Array(Vec::new())),
            RawBsonRef::JavaScriptCodeWithScope(code) => (
                Rest::Document(code.scope.into_iter()),
                Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                    code: code.code.to_string(),
                    scope: Document::new(),
                }),
            ),
            _ => return None,
        };
        Some(Level {
            name: name.to_string(),
            rest,
            out,
        })
    }

    /// The next element and its name, which is empty in an array.
    fn next(&mut self) -> bson::error::Result<Option<(&'a str, RawBsonRef<'a>)>> {
        match &mut self.rest {
            Rest::Document(rest) => rest
                .next()
                .map(|element| element.map(|(name, value)| (name.as_str(), value)))
                .transpose(),
            Rest::Array(rest) => rest
                .next()
                .map(|element| element.map(|value| ("", value)))
                .transpose(),
        }
    }
}

/// Adds an element to `out`, which is a document, an array or code whose scope
/// is being decoded.
fn add(out: &mut Bson, name: impl Into<String>, value: Bson) {
    match out {
        Bson::Document(out) => {
            out.insert(name, value);
        }
        Bson::JavaScriptCodeWithScope(code) => {
            code.scope.insert(name, value);
        }
        Bson::Array(out) => out.push(value),
        _ => unreachable!("no other value holds elements"),
    }
}

/// Decodes `doc`, with the levels that are open in a list and not on the call
/// stack, of which a debug build would take more for each than anything else
/// that is done with a document.
fn walk(doc: &RawDocument) -> std::result::Result<Document, DecodeError> {
    let mut open: Vec<Level<'_>> = Vec::new();
    let mut next = Some(("", RawBsonRef::Document(doc)));
    loop {
        let (name, value) = match next {
            Some((name, value)) => match Level::of(name, value) {
                Some(_) if open.len() == MAX_DOCUMENT_DEPTH => return Err(DecodeError::TooDeep),
                Some(mut level) => {
                    next = level.next()?;
                    open.push(level);
                    continue;
                }
                None => (name.to_string(), Bson::try_from(value)?),
            },
            None => {
                let done = open.pop().expect("a level is open until its end");
                match done.out {
                    Bson::Document(doc) if open.is_empty() => return Ok(doc),
                    value => (done.name, value),
                }
            }
        };
        let around = open.last_mut().expect("only the document is in no other");
        add(&mut around.out, name, value);
        next = around.next()?;
    }
}

/// Whether `doc` has at most [`MAX_DOCUMENT_DEPTH`] levels.
pub(crate) fn document_fits(doc: &Document) -> bool {
    fits_in(doc, MAX_DOCUMENT_DEPTH)
}

/// Whether `value` has at most [`MAX_DOCUMENT_DEPTH`] levels.
pub(crate) fn value_fits(value: &Bson) -> bool {
    value_fits_in(value, MAX_DOCUMENT_DEPTH)
}

fn fits_in(doc: &Document, levels: usize) -> bool {
    levels > 0 && doc.values().all(|v| value_fits_in(v, levels - 1))
}

fn value_fits_in(value: &Bson, levels: usize) -> bool {
    match value {
        Bson::Document(doc) => fits_in(doc, levels),
        Bson::Array(items) => levels > 0 && items.iter().all(|v| value_fits_in(v, levels - 1)),
        Bson::JavaScriptCodeWithScope(code) => fits_in(&code.scope, levels),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    /// The bytes of a document that has an element of every type, each on its
    /// own and inside an array and a document.
    fn every_type() -> Vec<u8> {
        let elements: [(u8, &[u8]); 21] = [
            (0x01, &1.5f64.to_le_bytes()),
            (0x02, b"\x06\0\0\0caf\xc3\xa9\0"),
            (0x03, b"\x05\0\0\0\0"),
            (0x04, b"\x05\0\0\0\0"),
            (0x05, b"\x03\0\0\0\x80\x01\x02\x03"),
            // The old binary subtype has its length twice.
            (0x05, b"\x06\0\0\0\x02\x02\0\0\0\x07\x08"),
            (0x06, b""),
            (0x07, b"twelve bytes"),
            (0x08, b"\x01"),
            (0x09, &(-5i64).to_le_bytes()),
            (0x0A, b""),
            (0x0B, b"^a.*z$\0im\0"),
            (0x0C, b"\x05\0\0\0db.c\0twelve bytes"),
            (0x0D, b"\x04\0\0\0f()\0"),
            (0x0E, b"\x04\0\0\0sym\0"),
            (
                0x0F,
                b"\x16\0\0\0\x02\0\0\0x\0\x0C\0\0\0\x10x\0\x29\0\0\0\0",
            ),
            (0x10, &(-7i32).to_le_bytes()),
            (0x11, b"\x01\0\0\0\x02\0\0\0"),
            (0x12, &i64::MIN.to_le_bytes()),
            (0x13, &[0x11; 16]),
            (0xFF, b""),
        ];
        let block = |inner: &[u8]| {
            let mut out = (inner.len() as i32 + 5).to_le_bytes().to_vec();
            out.extend_from_slice(inner);
            out.push(0);
            out
        };
        let mut all = Vec::new();
        for (i, (kind, value)) in elements.iter().enumerate() {
            all.push(*kind);
            all.extend_from_slice(format!("{i}\0").as_bytes());
            all.extend_from_slice(value);
        }
        all.extend_from_slice(b"\x7F21\0");
        let whole = block(&all);
        let mut nested = all;
        for (kind, name) in [(0x03, b"d\0"), (0x04, b"a\0")] {
            nested.push(kind);
            nested.extend_from_slice(name);
            nested.extend_from_slice(&whole);
        }
        block(&nested)
    }

    /// Both decoders give the same document, byte for byte, or both an error
    /// with the same text.
    fn same_as_bson(bytes: &[u8]) -> bool {
        // from_reader leaves what follows the document unread and says so only
        // of bytes that end early, so the lengths have to agree first.
        let framed = RawDocument::from_bytes(bytes).is_ok();
        let theirs = Document::from_reader(bytes);
        match (decode(bytes), theirs) {
            (Ok(ours), Ok(theirs)) => {
                assert_eq!(format!("{ours:?}"), format!("{theirs:?}"));
                assert_eq!(ours.to_vec().unwrap(), theirs.to_vec().unwrap());
                true
            }
            (Err(ours), Err(theirs)) => {
                if framed {
                    assert_eq!(ours.to_string(), theirs.to_string());
                }
                false
            }
            (Err(_), Ok(_)) if !framed => false,
            (ours, theirs) => panic!("{ours:?} against {theirs:?} for {bytes:?}"),
        }
    }

    #[test]
    fn every_type_decodes_as_bson_decodes_it() {
        let bytes = every_type();
        assert!(same_as_bson(&bytes));
        assert_eq!(decode(&bytes).unwrap().to_vec().unwrap(), bytes);
    }

    #[test]
    fn damaged_bytes_give_what_bson_gives_for_them() {
        for good in [every_type()] {
            let (mut read, mut refused) = (0, 0);
            for at in 0..good.len() {
                for change in [1u8, 0x02, 0x04, 0x10, 0x80, 0xFF] {
                    let mut bytes = good.clone();
                    bytes[at] ^= change;
                    if same_as_bson(&bytes) {
                        read += 1;
                    } else {
                        refused += 1;
                    }
                }
                // Cut short, and with its length made to agree.
                let mut bytes = good[..at].to_vec();
                same_as_bson(&bytes);
                if let Some(length) = bytes.first_chunk_mut::<4>() {
                    *length = (at as i32).to_le_bytes();
                    same_as_bson(&bytes);
                }
            }
            assert!(
                read > 100 && refused > 100,
                "{read} read, {refused} refused"
            );
        }
    }

    #[test]
    fn a_name_that_is_repeated_keeps_its_place_and_the_last_value() {
        let bytes = b"\x1A\0\0\0\x10a\0\x01\0\0\0\x10b\0\x02\0\0\0\x10a\0\x03\0\0\0\0";
        assert!(same_as_bson(bytes));
        assert_eq!(decode(bytes).unwrap(), doc! { "a": 3, "b": 2 });
    }

    #[test]
    fn the_levels_of_a_value_are_counted_alike_when_written_and_when_read() {
        type Wrap = fn(Bson) -> Bson;
        let document: Wrap = |v| Bson::Document(doc! { "a": v });
        let array: Wrap = |v| Bson::Array(vec![v]);
        let scope: Wrap = |v| {
            Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                code: String::new(),
                scope: doc! { "a": v },
            })
        };
        for wrap in [document, array, scope] {
            let mut value = Bson::Int32(1);
            // The document around the value is a level too.
            for levels in 1..=MAX_DOCUMENT_DEPTH + 1 {
                let doc = doc! { "v": value.clone() };
                let fits = levels <= MAX_DOCUMENT_DEPTH;
                assert_eq!(document_fits(&doc), fits, "{levels} levels");
                let read = decode(&doc.to_vec().unwrap());
                assert_eq!(read.is_ok(), fits, "{levels} levels");
                assert!(value_fits(&value));
                value = wrap(value);
            }
            assert!(!value_fits(&value));
        }
    }
}
