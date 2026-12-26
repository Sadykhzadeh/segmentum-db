//! An embeddable document database in one append-only file.
//!
//! Segmentum stores BSON documents under string ids. Every write is a checksummed
//! commit frame, and a [`WriteBatch`] commits several operations atomically: after a
//! crash all of them are in the database or none of them is. An ordered in-memory
//! index finds a document by id, and reads everything under a prefix or between two
//! ids in key order. The file format is specified in [FORMAT.md](https://github.com/Sadykhzadeh/segmentum-db/blob/master/FORMAT.md).
//!
//! A [`Database`] is `Send + Sync` and every method takes `&self`: share it in an
//! [`Arc`](std::sync::Arc) and any number of threads can read while one writes.
//! Readers never wait for the writer's fsync, and [`Database::scan_prefix`] and
//! [`Database::range`] read a consistent snapshot.
//!
//! # Example
//!
//! ```
//! use bson::doc;
//! use segmentum::{Database, Result, WriteBatch};
//!
//! # fn main() -> Result<()> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("example.sdb");
//! let db = Database::open(&path)?;
//!
//! // Without an `_id`, a new ObjectId is generated and returned.
//! let id = db.insert(doc! { "name": "Alice", "age": 30 })?;
//! assert_eq!(db.find(&id)?.unwrap().get_i32("age").unwrap(), 30);
//!
//! // Changes committed together are written, and survive a crash, together.
//! let mut batch = WriteBatch::new();
//! batch.insert(doc! { "_id": "user/bob", "age": 25 })?;
//! batch.insert(doc! { "_id": "user/carol", "age": 35 })?;
//! // Update the document as it was read: its `_id` stays the ObjectId.
//! let mut alice = db.find(&id)?.expect("just inserted");
//! alice.insert("age", 31);
//! batch.update(alice);
//! db.commit(batch)?;
//!
//! // Everything under a prefix, in key order.
//! let ids: Vec<String> = db
//!     .scan_prefix("user/")
//!     .map(|item| item.map(|(id, _)| id))
//!     .collect::<Result<_>>()?;
//! assert_eq!(ids, ["user/bob", "user/carol"]);
//! # Ok(())
//! # }
//! ```
//!
//! # What to know before using it
//!
//! - **One writing process.** A lock file next to the database allows one writer at a
//!   time. Any number of processes can read together with [`Database::open_read_only`],
//!   which writes nothing, while no writer has the database open.
//! - **Every key is in memory.** Open reads the log written since the last index
//!   snapshot ([`Database::checkpoint`]), or all of it when there is none.
//! - **Documents are found by id**, by a prefix or a range of ids, or by the value
//!   or a range of values of a field that has a secondary index
//!   ([`Database::create_index`]). There are no other queries.
//! - **Limits:** a document is at most [`MAX_DOCUMENT_SIZE`] bytes of BSON, and its
//!   `_id` is a string of at most [`MAX_ID_LENGTH`] bytes or an ObjectId. Documents
//!   and arrays nest at most [`MAX_DOCUMENT_DEPTH`] levels: a deeper document is
//!   refused with [`DbError::NestedTooDeeply`], because decoding, cloning or
//!   dropping one takes stack for every level.
//! - **Durability:** by default a write is on stable storage when the call returns.
//!   [`Database::set_sync_on_write`] turns that off for bulk loads.
//! - **Damage is reported, not hidden.** A torn write at the end of the file is cut
//!   off on open (and kept in a `.torn` sidecar, see [`Database::recovery`]);
//!   damage in the middle of the part of the file that `open` reads makes it fail
//!   with [`DbError::CorruptedData`], and a damaged document is an error when it is
//!   read. [`Database::verify`] checks every record, and [`Database::verify_file`]
//!   does so without opening the file.
//! - **Reading without decoding.** [`Database::find_raw`] and [`Scan::raw`] return
//!   the stored BSON as [`bson::RawDocumentBuf`], checksums verified, which is
//!   much cheaper when only a few fields are read (one field of each of
//!   100,000 documents: 20 ms instead of 52 ms in `bench --scans`).
//!
//! The [README](https://github.com/Sadykhzadeh/segmentum-db/blob/master/README.md) has the guarantees, the measurements and the
//! limits in full.

#![warn(missing_docs, missing_debug_implementations)]
#![deny(unsafe_code)]

mod batch;
mod crc;
mod db;
mod decode;
mod error;
mod fileio;
mod format;
mod index;
mod io;
mod keys;
mod parallel;
mod secondary;
mod snapshot;

/// The `bson` crate this library is built against, so that a caller can name
/// [`bson::Document`] and use `bson::doc!` without depending on a matching
/// version of its own.
pub use bson;

pub use batch::WriteBatch;
pub use db::{
    Changed, CompactionPolicy, DEFAULT_CHECKPOINT_EVERY_BYTES, Database, DbInfo, OpenReport,
    Options, ProblemKind, RawScan, Recovery, Scan, SnapshotStatus, VerifyProblem, VerifyReport,
};
pub use decode::{MAX_DOCUMENT_DEPTH, decode_document};
pub use error::{DbError, Result};
pub use format::{
    FORMAT_VERSION, HEADER_SIZE, MAX_FRAME_OPERATIONS as MAX_BATCH_OPERATIONS,
    MAX_FRAME_PAYLOAD as MAX_BATCH_BYTES,
};
pub use secondary::{IndexInfo, IndexSpec, MAX_INDEX_NAME_LENGTH};

/// Maximum document size in bytes (16MB, same as MongoDB)
pub const MAX_DOCUMENT_SIZE: u32 = 16 * 1024 * 1024;

/// Maximum ID length in bytes (UTF-8)
pub const MAX_ID_LENGTH: usize = 256;
