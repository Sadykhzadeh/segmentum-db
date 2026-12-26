//! The order of secondary index keys.
//!
//! A BSON value is encoded as bytes whose bytewise order is the order the
//! secondary indexes sort by, so an index is a sorted map of byte strings and a
//! comparison is a `memcmp`. The encoding of a value is also prefix-free (no
//! encoding is the beginning of another), which lets an index entry be the
//! value's bytes followed by the document's id: entries then sort by value
//! first and by id second, and every entry with a given value starts with that
//! value's bytes.
//!
//! The keys live in memory only. They are rebuilt when a database is opened, so
//! this encoding is free to change between versions.
//!
//! The order, from the smallest:
//!
//! 1. `MinKey`
//! 2. `Null`
//! 3. numbers (`Int32`, `Int64` and `Double`), compared by their exact
//!    mathematical value whatever their type: `Int32(5)`, `Int64(5)` and
//!    `Double(5.0)` are the same key, `-0.0` is `0`, every `NaN` is the same key
//!    and sorts before every other number (`-inf` included), and an `Int64` above
//!    2^53 is not rounded to a double
//! 4. strings (`String` and the deprecated `Symbol` are the same key when their
//!    text is), bytewise, which for UTF-8 is code point order
//! 5. documents, field by field in stored order, each by name and then by value
//! 6. arrays, element by element, a shorter array that is a prefix of a longer
//!    one first
//! 7. binary data, by subtype first and then by the bytes
//! 8. `ObjectId`
//! 9. `Boolean`, `false` before `true`
//! 10. `DateTime`, by milliseconds
//! 11. `Timestamp`, by seconds and then by increment
//! 12. regular expressions, by pattern and then by options
//! 13. the rest, in this order, each class by its own content: `Decimal128`
//!     (by its 16 bytes, so equal values with different encodings are different
//!     keys), JavaScript code, JavaScript code with scope, `DbPointer` and
//!     `Undefined`
//! 14. `MaxKey`

use bson::raw::{RawArrayIter, RawBsonRef, RawDocument};
use bson::{Bson, RawBson};

use crate::decode;
use crate::error::{DbError, Result};

const MIN_KEY: u8 = 0x01;
const NULL: u8 = 0x10;
const NUMBER: u8 = 0x20;
const STRING: u8 = 0x30;
const DOCUMENT: u8 = 0x40;
const ARRAY: u8 = 0x50;
const BINARY: u8 = 0x60;
const OBJECT_ID: u8 = 0x70;
const BOOLEAN: u8 = 0x80;
const DATE_TIME: u8 = 0x90;
const TIMESTAMP: u8 = 0xA0;
const REGEX: u8 = 0xB0;
const DECIMAL128: u8 = 0xC0;
const JAVASCRIPT: u8 = 0xC1;
const JAVASCRIPT_SCOPE: u8 = 0xC2;
const DB_POINTER: u8 = 0xC3;
const UNDEFINED: u8 = 0xC4;
const MAX_KEY: u8 = 0xF0;

/// What follows an element in a document or an array, and what ends them.
const MORE: u8 = 0x01;
const END: u8 = 0x00;

// The classes of a number, in order.
const NAN: u8 = 0x01;
const NEGATIVE_INFINITY: u8 = 0x02;
const NEGATIVE: u8 = 0x03;
const ZERO: u8 = 0x04;
const POSITIVE: u8 = 0x05;
const POSITIVE_INFINITY: u8 = 0x06;

/// Encodes a value that a caller gives to a query.
pub(crate) fn encode_bson(value: &Bson) -> Result<Vec<u8>> {
    // The conversion below and the drop of what it makes recurse.
    if !decode::value_fits(value) {
        return Err(DbError::NestedTooDeeply {
            id: None,
            max: decode::MAX_DOCUMENT_DEPTH,
        });
    }
    let raw =
        RawBson::try_from(value.clone()).map_err(|e| DbError::InvalidDocument(e.to_string()))?;
    let mut out = Vec::new();
    encode(raw.as_raw_bson_ref(), &mut out)?;
    Ok(out)
}

/// A document or an array whose elements are being encoded.
enum Open<'a> {
    Document(<&'a RawDocument as IntoIterator>::IntoIter),
    Array(RawArrayIter<'a>),
}

impl<'a> Open<'a> {
    /// The next element, after appending what goes before its value; `None`
    /// at the end.
    fn next(&mut self, out: &mut Vec<u8>) -> Result<Option<RawBsonRef<'a>>> {
        let value = match self {
            Open::Document(elements) => match elements.next() {
                Some(element) => {
                    let (name, value) = element.map_err(invalid)?;
                    out.push(MORE);
                    escaped(name.as_str().as_bytes(), out);
                    value
                }
                None => return Ok(None),
            },
            Open::Array(elements) => match elements.next() {
                Some(element) => {
                    out.push(MORE);
                    element.map_err(invalid)?
                }
                None => return Ok(None),
            },
        };
        Ok(Some(value))
    }
}

/// Appends the key of `value`.
///
/// The documents and arrays it is inside of are kept in a list and not on the
/// call stack, so a stored value has a key however deep it is nested: indexes
/// are built when a database is opened, and one such document must not keep it
/// from opening.
pub(crate) fn encode(mut value: RawBsonRef<'_>, out: &mut Vec<u8>) -> Result<()> {
    let mut open: Vec<Open<'_>> = Vec::new();
    loop {
        open.extend(start(value, out));
        value = loop {
            let Some(innermost) = open.last_mut() else {
                return Ok(());
            };
            match innermost.next(out)? {
                Some(element) => break element,
                None => {
                    out.push(END);
                    open.pop();
                }
            }
        };
    }
}

/// Appends the whole key of a value that holds no others, or the start of the
/// key of one that does, whose elements are to follow.
fn start<'a>(value: RawBsonRef<'a>, out: &mut Vec<u8>) -> Option<Open<'a>> {
    match value {
        RawBsonRef::MinKey => out.push(MIN_KEY),
        RawBsonRef::Null => out.push(NULL),
        RawBsonRef::Int32(n) => number_from_int(i64::from(n), out),
        RawBsonRef::Int64(n) => number_from_int(n, out),
        RawBsonRef::Double(f) => number_from_double(f, out),
        RawBsonRef::String(s) | RawBsonRef::Symbol(s) => {
            out.push(STRING);
            escaped(s.as_bytes(), out);
        }
        RawBsonRef::Document(doc) => {
            out.push(DOCUMENT);
            return Some(Open::Document(doc.into_iter()));
        }
        RawBsonRef::Array(array) => {
            out.push(ARRAY);
            return Some(Open::Array(array.into_iter()));
        }
        RawBsonRef::Binary(binary) => {
            out.push(BINARY);
            out.push(u8::from(binary.subtype));
            escaped(binary.bytes, out);
        }
        RawBsonRef::ObjectId(oid) => {
            out.push(OBJECT_ID);
            out.extend_from_slice(&oid.bytes());
        }
        RawBsonRef::Boolean(b) => {
            out.push(BOOLEAN);
            out.push(u8::from(b));
        }
        RawBsonRef::DateTime(dt) => {
            out.push(DATE_TIME);
            out.extend_from_slice(&((dt.timestamp_millis() as u64) ^ (1 << 63)).to_be_bytes());
        }
        RawBsonRef::Timestamp(ts) => {
            out.push(TIMESTAMP);
            out.extend_from_slice(&ts.time.to_be_bytes());
            out.extend_from_slice(&ts.increment.to_be_bytes());
        }
        RawBsonRef::RegularExpression(re) => {
            out.push(REGEX);
            escaped(re.pattern.as_str().as_bytes(), out);
            escaped(re.options.as_str().as_bytes(), out);
        }
        RawBsonRef::Decimal128(d) => {
            out.push(DECIMAL128);
            out.extend_from_slice(&d.bytes());
        }
        RawBsonRef::JavaScriptCode(code) => {
            out.push(JAVASCRIPT);
            escaped(code.as_bytes(), out);
        }
        RawBsonRef::JavaScriptCodeWithScope(code) => {
            out.push(JAVASCRIPT_SCOPE);
            escaped(code.code.as_bytes(), out);
            out.push(DOCUMENT);
            return Some(Open::Document(code.scope.into_iter()));
        }
        // The namespace of a pointer cannot be read from outside the bson
        // crate, so its debug text stands for it: equal pointers give equal text.
        RawBsonRef::DbPointer(pointer) => {
            out.push(DB_POINTER);
            escaped(format!("{pointer:?}").as_bytes(), out);
        }
        RawBsonRef::Undefined => out.push(UNDEFINED),
        RawBsonRef::MaxKey => out.push(MAX_KEY),
    }
    None
}

fn invalid(e: bson::error::Error) -> DbError {
    DbError::InvalidDocument(e.to_string())
}

/// Bytes that end in a terminator no byte string can contain, so that one is
/// never a prefix of another and `a` sorts before `a\0`: a zero byte becomes
/// `00 FF` and the end is `00 00`.
fn escaped(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

fn number_from_int(n: i64, out: &mut Vec<u8>) {
    out.push(NUMBER);
    if n == 0 {
        out.push(ZERO);
        return;
    }
    magnitude(n < 0, n.unsigned_abs(), 0, out);
}

fn number_from_double(f: f64, out: &mut Vec<u8>) {
    out.push(NUMBER);
    if f.is_nan() {
        out.push(NAN);
        return;
    }
    let negative = f.is_sign_negative();
    if f.is_infinite() {
        out.push(if negative {
            NEGATIVE_INFINITY
        } else {
            POSITIVE_INFINITY
        });
        return;
    }
    let bits = f.to_bits();
    let fraction = bits & ((1 << 52) - 1);
    let exponent = ((bits >> 52) & 0x7FF) as i32;
    let (m, k) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    if m == 0 {
        out.push(ZERO);
        return;
    }
    magnitude(negative, m, k, out);
}

/// A finite non-zero number `m * 2^k` as its class, the exponent of its leading
/// bit and its bits shifted to start at the top of a `u64`. That is unique for a
/// value, so equal numbers of any type give equal bytes, and orders by value; a
/// negative number has its bytes inverted, so that the larger one sorts first.
fn magnitude(negative: bool, m: u64, k: i32, out: &mut Vec<u8>) {
    let lead = 63 - m.leading_zeros() as i32 + k;
    let mantissa = m << m.leading_zeros();
    // The leading exponent of a double is at least -1074.
    let biased = (lead + 1100) as u16;
    let mut tail = [0u8; 10];
    tail[..2].copy_from_slice(&biased.to_be_bytes());
    tail[2..].copy_from_slice(&mantissa.to_be_bytes());
    if negative {
        out.push(NEGATIVE);
        for b in &mut tail {
            *b = !*b;
        }
    } else {
        out.push(POSITIVE);
    }
    out.extend_from_slice(&tail);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{Binary, Decimal128, doc, oid::ObjectId, spec::BinarySubtype};

    fn key(value: impl Into<Bson>) -> Vec<u8> {
        encode_bson(&value.into()).unwrap()
    }

    /// Every list is in the order the module documents it.
    #[test]
    fn values_are_ordered_across_types() {
        let ascending: Vec<Bson> = vec![
            Bson::MinKey,
            Bson::Null,
            Bson::Double(f64::NAN),
            Bson::Double(f64::NEG_INFINITY),
            Bson::Double(-1e300),
            Bson::Int64(i64::MIN),
            Bson::Int32(-5),
            Bson::Double(-0.5),
            Bson::Double(-5e-324),
            Bson::Int32(0),
            Bson::Double(5e-324),
            Bson::Double(0.5),
            Bson::Int32(1),
            Bson::Double(1.5),
            Bson::Int32(2),
            Bson::Int64((1 << 53) + 1),
            Bson::Int64(i64::MAX),
            Bson::Double(1e300),
            Bson::Double(f64::INFINITY),
            Bson::String(String::new()),
            Bson::String("a".into()),
            Bson::String("a\0".into()),
            Bson::String("ab".into()),
            Bson::String("b".into()),
            Bson::Document(doc! {}),
            Bson::Document(doc! { "a": 1 }),
            Bson::Document(doc! { "a": 2 }),
            Bson::Document(doc! { "a": 2, "b": 0 }),
            Bson::Document(doc! { "b": 0 }),
            Bson::Array(vec![]),
            Bson::Array(vec![Bson::Int32(1)]),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(0)]),
            Bson::Array(vec![Bson::Int32(2)]),
            Bson::Binary(Binary {
                subtype: BinarySubtype::Generic,
                bytes: vec![],
            }),
            Bson::Binary(Binary {
                subtype: BinarySubtype::Generic,
                bytes: vec![0],
            }),
            Bson::Binary(Binary {
                subtype: BinarySubtype::UserDefined(0x90),
                bytes: vec![],
            }),
            Bson::ObjectId(ObjectId::from_bytes([0; 12])),
            Bson::ObjectId(ObjectId::from_bytes([1; 12])),
            Bson::Boolean(false),
            Bson::Boolean(true),
            Bson::DateTime(bson::DateTime::from_millis(-1)),
            Bson::DateTime(bson::DateTime::from_millis(1)),
            Bson::Timestamp(bson::Timestamp {
                time: 1,
                increment: 9,
            }),
            Bson::Timestamp(bson::Timestamp {
                time: 2,
                increment: 0,
            }),
            Bson::Decimal128(Decimal128::from_bytes([0; 16])),
            Bson::Undefined,
            Bson::MaxKey,
        ];
        let keys: Vec<Vec<u8>> = ascending.iter().map(|v| key(v.clone())).collect();
        for (i, pair) in keys.windows(2).enumerate() {
            assert!(
                pair[0] < pair[1],
                "{:?} should sort before {:?}",
                ascending[i],
                ascending[i + 1]
            );
        }
    }

    #[test]
    fn equal_numbers_of_any_type_are_one_key() {
        assert_eq!(key(5i32), key(5i64));
        assert_eq!(key(5i32), key(5.0f64));
        assert_eq!(key(0i32), key(-0.0f64));
        assert_eq!(key(f64::NAN), key(-f64::NAN));
        assert_eq!(key(1i64 << 53), key((1i64 << 53) as f64));
        assert_ne!(key((1i64 << 53) + 1), key(((1i64 << 53) + 1) as f64));
        assert_eq!(key(-7i64), key(-7.0f64));
        assert_eq!(key("x"), key(Bson::Symbol("x".into())));
    }

    #[test]
    fn no_key_is_a_prefix_of_another() {
        let values: Vec<Bson> = vec![
            Bson::Null,
            Bson::Int32(1),
            Bson::Int32(256),
            Bson::String("a".into()),
            Bson::String("a\0".into()),
            Bson::Array(vec![Bson::String("a".into())]),
            Bson::Array(vec![Bson::String("a".into()), Bson::Null]),
            Bson::Document(doc! { "a": "b" }),
            Bson::Document(doc! { "a": "b", "c": 1 }),
        ];
        for a in &values {
            for b in &values {
                if a != b {
                    assert!(
                        !key(b.clone()).starts_with(&key(a.clone())),
                        "{a:?} is a prefix of {b:?}"
                    );
                }
            }
        }
    }
}
