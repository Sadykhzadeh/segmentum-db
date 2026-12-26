//! The limit on how deep a document is nested.
//!
//! Decoding, encoding, cloning and dropping a [`Document`] all recurse once for
//! each level, in this crate and in `bson`, so a document that is nested deep
//! enough ends the process with a stack overflow.

use bson::{Bson, Document};

/// The most levels of documents and arrays inside each other that a document
/// may have, itself included: `{ "a": 1 }` has one level and `{ "a": [{}] }`
/// three. The scope of JavaScript code is a document inside another.
pub const MAX_DOCUMENT_DEPTH: usize = 200;

/// Whether `doc` has at most [`MAX_DOCUMENT_DEPTH`] levels.
pub(crate) fn document_fits(doc: &Document) -> bool {
    fits_in(doc, MAX_DOCUMENT_DEPTH)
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
