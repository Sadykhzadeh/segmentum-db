//! Segmentum DB - A lightweight, embeddable document database
//!
//! This crate provides a simple log-structured document database with BSON storage,
//! in-memory indexing, and manual compaction for garbage collection. Every write is a
//! checksummed commit frame, and a [`WriteBatch`] commits several operations atomically.
//! The file format is specified in `FORMAT.md` in the repository.
//!
//! A [`Database`] is `Send + Sync` and all of its methods take `&self`: share it in an
//! `Arc` and any number of threads can read while one writes. Keys are ordered, so
//! [`Database::scan_prefix`] and [`Database::range`] read everything under a prefix or
//! between two ids, as a consistent snapshot.
//!
//! ```no_run
//! use std::sync::Arc;
//! use bson::doc;
//! use segmentum_core::{Database, Result};
//!
//! fn main() -> Result<()> {
//!     let db = Arc::new(Database::open("mydata.sdb")?);
//!     let reader = {
//!         let db = Arc::clone(&db);
//!         std::thread::spawn(move || db.count())
//!     };
//!     db.insert(doc! { "_id": "a" })?;
//!     let _seen = reader.join().unwrap();
//!     Ok(())
//! }
//! ```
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
mod io;
mod snapshot;

pub use batch::WriteBatch;
pub use db::{
    CompactionPolicy, DEFAULT_CHECKPOINT_EVERY_BYTES, Database, DbInfo, OpenReport, Options,
    ProblemKind, Recovery, Scan, SnapshotStatus, VerifyProblem, VerifyReport,
};
pub use error::{DbError, Result};
pub use format::{
    FORMAT_VERSION, HEADER_SIZE, MAX_FRAME_OPERATIONS as MAX_BATCH_OPERATIONS,
    MAX_FRAME_PAYLOAD as MAX_BATCH_BYTES,
};

/// Maximum document size in bytes (16MB, same as MongoDB)
pub const MAX_DOCUMENT_SIZE: u32 = 16 * 1024 * 1024;

/// Maximum ID length in bytes (UTF-8)
pub const MAX_ID_LENGTH: usize = 256;
