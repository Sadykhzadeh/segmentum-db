use std::fmt;

/// Database error type with human-friendly messages and detailed context.
#[derive(Debug)]
#[non_exhaustive]
pub enum DbError {
    /// A file operation failed.
    Io(std::io::Error),

    /// A stored document could not be decoded as BSON, although its checksum
    /// verified.
    Bson(bson::error::Error),

    /// No document has this id.
    NotFound(String),

    /// A document given to an update has no `_id`, so there is nothing to say
    /// which document it replaces.
    MissingId,

    /// An insert used an id that is already in the database or earlier in
    /// the same batch.
    AlreadyExists(String),

    /// The encoded document is larger than [`MAX_DOCUMENT_SIZE`](crate::MAX_DOCUMENT_SIZE).
    DocumentTooLarge {
        /// Size of the encoded document in bytes.
        size: usize,
        /// The limit in bytes.
        max: u32,
    },

    /// A document, or a value given to a search of an index, has more levels
    /// of documents and arrays inside each other than
    /// [`MAX_DOCUMENT_DEPTH`](crate::MAX_DOCUMENT_DEPTH). A write that is
    /// refused with this has written nothing. A read gives it for a document
    /// that something other than this version of the library wrote;
    /// [`Database::find_raw`](crate::Database::find_raw) still returns its
    /// bytes.
    NestedTooDeeply {
        /// The id of the document; `None` for a value that is searched for.
        id: Option<String>,
        /// The limit in levels.
        max: usize,
    },

    /// The id is longer than [`MAX_ID_LENGTH`](crate::MAX_ID_LENGTH) bytes.
    IdTooLong {
        /// The id, cut after its first 50 bytes (on a character boundary) with
        /// `...` added, if it is longer than that.
        id: String,
        /// Its length in bytes.
        length: usize,
        /// The limit in bytes.
        max: usize,
    },

    /// The id is the empty string.
    EmptyId,

    /// The `_id` of a document is neither a string nor an ObjectId.
    UnsupportedIdType {
        /// The BSON type that was found.
        found: String,
    },

    /// Bytes at `offset` do not verify where a crash cannot be the cause: at
    /// open, a bad frame that a valid one follows (or a tail too ambiguous to
    /// cut) and a header that fails its checks; on a read, scan or compaction,
    /// a record that fails its checksum. The file is left as it is.
    CorruptedData {
        /// Offset of the first byte that does not verify.
        offset: u64,
        /// What failed to verify.
        reason: String,
    },

    /// A document could not be encoded as BSON, for example because the name
    /// of one of its fields contains a NUL byte.
    InvalidDocument(String),

    /// The file does not start with the Segmentum signature.
    NotADatabase,

    /// The file's format version is not the one this build reads.
    UnsupportedVersion {
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },

    /// The file's header sets feature flags this build does not implement.
    UnsupportedFeatures {
        /// The feature flags of the file.
        flags: u32,
    },

    /// An operation of a batch failed validation; nothing was written. `index`
    /// counts from zero in the order the operations were added.
    BatchOperation {
        /// Position of the operation in the batch, from zero.
        index: usize,
        /// The kind of operation: `insert`, `update`, `put`, `delete` or `remove`.
        operation: &'static str,
        /// Why it failed.
        source: Box<DbError>,
    },

    /// The database stopped accepting writes because the end of its file is
    /// in an unknown state after an I/O failure. Reads still work; drop the
    /// database and open it again.
    WriteStopped {
        /// The failure that stopped the database.
        cause: String,
    },

    /// The database was opened read-only ([`Database::open_read_only`](crate::Database::open_read_only)
    /// or [`Options::read_only`](crate::Options::read_only)), so nothing can be
    /// written, compacted or checkpointed. Open it for writing to change it.
    ReadOnly,

    /// The encoded operations of a batch exceed [`MAX_BATCH_BYTES`](crate::MAX_BATCH_BYTES).
    BatchTooLarge {
        /// Size of the encoded operations in bytes.
        size: usize,
        /// The limit in bytes.
        max: usize,
    },

    /// A batch has more than [`MAX_BATCH_OPERATIONS`](crate::MAX_BATCH_OPERATIONS) operations.
    BatchTooManyOperations {
        /// The limit.
        max: usize,
    },
    /// A write would give two documents the same value in a unique secondary
    /// index, or an index being created finds a value twice. Nothing was
    /// written or created.
    UniqueViolation {
        /// The name of the index.
        index: String,
        /// The id of a document that already has the value.
        id: String,
    },
    /// A secondary index with this name exists already.
    IndexExists(String),
    /// There is no secondary index with this name.
    NoSuchIndex(String),
    /// The name or the field path of a secondary index is not acceptable.
    InvalidIndex {
        /// The name of the index.
        name: String,
        /// What is wrong.
        reason: String,
    },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "IO error: {e}"),
            DbError::Bson(e) => write!(f, "BSON error: {e}"),
            DbError::NotFound(id) => write!(f, "Document with id '{id}' not found"),
            DbError::MissingId => f.write_str("Document has no _id"),
            DbError::AlreadyExists(id) => write!(f, "Document with id '{id}' already exists"),
            DbError::DocumentTooLarge { size, max } => write!(
                f,
                "Document size {size} bytes exceeds maximum allowed size of {max} bytes"
            ),
            DbError::NestedTooDeeply { id, max } => {
                match id {
                    Some(id) => write!(f, "Document '{id}'")?,
                    None => f.write_str("The value searched for")?,
                }
                write!(
                    f,
                    " is nested deeper than the maximum of {max} levels of documents and arrays"
                )
            }
            DbError::IdTooLong { id, length, max } => write!(
                f,
                "Document ID '{id}' is too long ({length} bytes). Maximum length is {max} bytes"
            ),
            DbError::EmptyId => f.write_str("Document ID cannot be empty"),
            DbError::UnsupportedIdType { found } => write!(
                f,
                "Document _id has unsupported type {found}; _id must be a String or an ObjectId"
            ),
            DbError::CorruptedData { offset, reason } => {
                write!(f, "Corrupted data at offset {offset}: {reason}")
            }
            DbError::InvalidDocument(e) => write!(f, "Invalid BSON document: {e}"),
            DbError::NotADatabase => f.write_str(
                "Not a segmentum database file (it may be a database from version 0.1, whose file format is no longer supported)",
            ),
            DbError::UnsupportedVersion { found, supported } => write!(
                f,
                "Unsupported file format version {found}; this build reads format version {supported}"
            ),
            DbError::UnsupportedFeatures { flags } => write!(
                f,
                "The database uses features this build does not support (flags {flags:#010x})"
            ),
            DbError::BatchOperation {
                index,
                operation,
                source,
            } => write!(f, "Batch operation {index} ({operation}) failed: {source}"),
            DbError::WriteStopped { cause } => write!(
                f,
                "The database stopped accepting writes after an I/O failure ({cause}); the end of its file is in an unknown state, so nothing more is written. Reads still work. Drop the database and open it again: opening checks the file and cuts off whatever does not verify"
            ),
            DbError::ReadOnly => f.write_str(
                "The database is open read-only, so nothing can be written; open it for writing to change it",
            ),
            DbError::BatchTooLarge { size, max } => write!(
                f,
                "Batch is too large: {size} bytes of operations, the maximum is {max} bytes"
            ),
            DbError::BatchTooManyOperations { max } => {
                write!(f, "Batch has too many operations, the maximum is {max}")
            }
            DbError::UniqueViolation { index, id } => write!(
                f,
                "The unique index '{index}' already has this value, in document '{id}'"
            ),
            DbError::IndexExists(name) => write!(f, "Index '{name}' already exists"),
            DbError::NoSuchIndex(name) => write!(f, "Index '{name}' does not exist"),
            DbError::InvalidIndex { name, reason } => {
                write!(f, "Index '{name}' is not valid: {reason}")
            }
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Io(e) => Some(e),
            DbError::Bson(e) => Some(e),
            DbError::BatchOperation { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}

impl From<bson::error::Error> for DbError {
    fn from(e: bson::error::Error) -> Self {
        DbError::Bson(e)
    }
}

/// Result alias used throughout the crate, with [`DbError`] as the error type.
pub type Result<T> = std::result::Result<T, DbError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display_messages() {
        let err = DbError::NotFound("test-id".to_string());
        assert_eq!(err.to_string(), "Document with id 'test-id' not found");

        let err = DbError::AlreadyExists("duplicate".to_string());
        assert_eq!(
            err.to_string(),
            "Document with id 'duplicate' already exists"
        );

        let err = DbError::DocumentTooLarge {
            size: 20_000_000,
            max: 16_777_216,
        };
        assert!(err.to_string().contains("20000000"));
        assert!(err.to_string().contains("16777216"));

        let err = DbError::IdTooLong {
            id: "x".repeat(300),
            length: 300,
            max: 256,
        };
        assert!(err.to_string().contains("300"));
        assert!(err.to_string().contains("256"));

        let err = DbError::EmptyId;
        assert_eq!(err.to_string(), "Document ID cannot be empty");

        let err = DbError::CorruptedData {
            offset: 1024,
            reason: "unexpected EOF".to_string(),
        };
        assert!(err.to_string().contains("1024"));
        assert!(err.to_string().contains("unexpected EOF"));
    }

    #[test]
    fn test_error_types_are_distinct() {
        let err1 = DbError::NotFound("id1".to_string());
        let err2 = DbError::AlreadyExists("id2".to_string());

        assert!(matches!(err1, DbError::NotFound(_)));
        assert!(matches!(err2, DbError::AlreadyExists(_)));
    }

    #[test]
    fn test_every_message_and_source() {
        use std::error::Error as _;
        let io = DbError::from(std::io::Error::other("disk"));
        assert_eq!(io.to_string(), "IO error: disk");
        assert!(io.source().is_some());
        assert_eq!(DbError::MissingId.to_string(), "Document has no _id");
        assert_eq!(
            DbError::UnsupportedFeatures { flags: 5 }.to_string(),
            "The database uses features this build does not support (flags 0x00000005)"
        );
        let batch = DbError::BatchOperation {
            index: 2,
            operation: "insert",
            source: Box::new(DbError::EmptyId),
        };
        assert_eq!(
            batch.to_string(),
            "Batch operation 2 (insert) failed: Document ID cannot be empty"
        );
        assert_eq!(
            batch.source().map(ToString::to_string).as_deref(),
            Some("Document ID cannot be empty")
        );
        assert!(DbError::EmptyId.source().is_none());
    }

    #[test]
    fn test_io_error_conversion() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let db_err: DbError = io_err.into();
        assert!(matches!(db_err, DbError::Io(_)));
    }
}
