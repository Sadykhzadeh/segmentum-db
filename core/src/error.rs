use thiserror::Error;

/// Database error type with human-friendly messages and detailed context.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum DbError {
    /// A file operation failed.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// A stored document could not be decoded as BSON, although its checksum
    /// verified.
    #[error("BSON error: {0}")]
    Bson(#[from] bson::error::Error),

    /// No document has this id.
    #[error("Document with id '{0}' not found")]
    NotFound(String),

    /// A document given to an update has no `_id`, so there is nothing to say
    /// which document it replaces.
    #[error("Document has no _id")]
    MissingId,

    /// An insert used an id that is already in the database or earlier in
    /// the same batch.
    #[error("Document with id '{0}' already exists")]
    AlreadyExists(String),

    /// The encoded document is larger than [`MAX_DOCUMENT_SIZE`](crate::MAX_DOCUMENT_SIZE).
    #[error("Document size {size} bytes exceeds maximum allowed size of {max} bytes")]
    DocumentTooLarge {
        /// Size of the encoded document in bytes.
        size: usize,
        /// The limit in bytes.
        max: u32,
    },

    /// The id is longer than [`MAX_ID_LENGTH`](crate::MAX_ID_LENGTH) bytes.
    #[error("Document ID '{id}' is too long ({length} bytes). Maximum length is {max} bytes")]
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
    #[error("Document ID cannot be empty")]
    EmptyId,

    /// The `_id` of a document is neither a string nor an ObjectId.
    #[error("Document _id has unsupported type {found}; _id must be a String or an ObjectId")]
    UnsupportedIdType {
        /// The BSON type that was found.
        found: String,
    },

    /// The file does not verify at `offset`, and a valid frame follows, so a
    /// crash cannot be the cause. The file is left as it is.
    #[error("Corrupted data at offset {offset}: {reason}")]
    CorruptedData {
        /// Offset of the first byte that does not verify.
        offset: u64,
        /// What failed to verify.
        reason: String,
    },

    /// A document could not be encoded as BSON, for example because the name
    /// of one of its fields contains a NUL byte.
    #[error("Invalid BSON document: {0}")]
    InvalidDocument(String),

    /// The file does not start with the Segmentum signature.
    #[error(
        "Not a segmentum database file (it may be a database from version 0.1, whose file format is no longer supported)"
    )]
    NotADatabase,

    /// The file's format version is not the one this build reads.
    #[error("Unsupported file format version {found}; this build reads format version {supported}")]
    UnsupportedVersion {
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },

    /// The file's header sets feature flags this build does not implement.
    #[error("The database uses features this build does not support (flags {flags:#010x})")]
    UnsupportedFeatures {
        /// The feature flags of the file.
        flags: u32,
    },

    /// An operation of a batch failed validation; nothing was written. `index`
    /// counts from zero in the order the operations were added.
    #[error("Batch operation {index} ({operation}) failed: {source}")]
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
    #[error(
        "The database stopped accepting writes after an I/O failure ({cause}); the end of its file is in an unknown state, so nothing more is written. Reads still work. Drop the database and open it again: opening checks the file and cuts off whatever does not verify"
    )]
    WriteStopped {
        /// The failure that stopped the database.
        cause: String,
    },

    /// The encoded operations of a batch exceed [`MAX_BATCH_BYTES`](crate::MAX_BATCH_BYTES).
    #[error("Batch is too large: {size} bytes of operations, the maximum is {max} bytes")]
    BatchTooLarge {
        /// Size of the encoded operations in bytes.
        size: usize,
        /// The limit in bytes.
        max: usize,
    },

    /// A batch has more than [`MAX_BATCH_OPERATIONS`](crate::MAX_BATCH_OPERATIONS) operations.
    #[error("Batch has too many operations, the maximum is {max}")]
    BatchTooManyOperations {
        /// The limit.
        max: usize,
    },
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
    fn test_io_error_conversion() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let db_err: DbError = io_err.into();
        assert!(matches!(db_err, DbError::Io(_)));
    }
}
