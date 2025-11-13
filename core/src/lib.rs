//! Segmentum DB - A lightweight, embeddable document database
//!
//! This crate provides a simple log-structured document database with BSON storage,
//! in-memory indexing, and manual compaction for garbage collection.
//!
//! # Example
//!
//! ```no_run
//! use segmentum_core::{Database, Result};
//! use bson::doc;
//!
//! fn main() -> Result<()> {
//!     let mut db = Database::open("mydata.sdb")?;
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

mod db;
mod error;
mod index;

pub use db::{Database, DbInfo};
pub use error::{DbError, Result};

/// Maximum document size in bytes (16MB, same as MongoDB)
pub const MAX_DOCUMENT_SIZE: u32 = 16 * 1024 * 1024;

/// Maximum ID length in characters
pub const MAX_ID_LENGTH: usize = 256;
