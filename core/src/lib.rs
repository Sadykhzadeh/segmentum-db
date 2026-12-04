//! Segmentum DB - A lightweight, embeddable document database
//!
//! This crate provides a simple log-structured document database with BSON storage,
//! in-memory indexing, and manual compaction for garbage collection. Every write is a
//! checksummed commit frame, and a [`WriteBatch`] commits several operations atomically.
//! The file format is specified in `FORMAT.md` in the repository.
//!
//! # Example
//!
//! ```no_run
//! use segmentum_core::{Database, Result};
//! use bson::doc;
//!
//! fn main() -> Result<()> {
//!     let db = Database::open("mydata.sdb")?;
//!
//!     // Insert a document
//!     let id = db.insert(doc! { "name": "Alice", "age": 30 })?;
//!
//!     // Find it
//!     let doc = db.find(&id)?;
//!     println!("{:?}", doc);
//!
//!     // Update
//!     db.update(doc! { "_id": &id, "name": "Alice", "age": 31 })?;
//!
//!     // Delete
//!     db.delete(&id)?;
//!
//!     // Clean up garbage
//!     db.compact()?;
//!
//!     Ok(())
//! }
//! ```

mod batch;
mod db;
mod error;
mod fileio;
mod format;
mod index;

pub use batch::WriteBatch;
pub use db::{Database, DbInfo, ProblemKind, Recovery, Scan, VerifyProblem, VerifyReport};
pub use error::{DbError, Result};
pub use format::{
    FORMAT_VERSION, HEADER_SIZE, MAX_FRAME_OPERATIONS as MAX_BATCH_OPERATIONS,
    MAX_FRAME_PAYLOAD as MAX_BATCH_BYTES,
};

/// Maximum document size in bytes (16MB, same as MongoDB)
pub const MAX_DOCUMENT_SIZE: u32 = 16 * 1024 * 1024;

/// Maximum ID length in bytes (UTF-8)
pub const MAX_ID_LENGTH: usize = 256;
