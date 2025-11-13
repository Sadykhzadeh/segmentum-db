use thiserror::Error;

/// Database error type with human-friendly messages and detailed context.
#[derive(Error, Debug)]
pub enum DbError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("BSON serialization error: {0}")]
    BsonSerialization(#[from] bson::ser::Error),

    #[error("BSON deserialization error: {0}")]
    BsonDeserialization(#[from] bson::de::Error),

    #[error("Document with id '{0}' not found")]
    NotFound(String),

    #[error("Invalid command format")]
    InvalidCommand,

    #[error("Document with id '{0}' already exists")]
    AlreadyExists(String),

    #[error("Document size {size} bytes exceeds maximum allowed size of {max} bytes")]
    DocumentTooLarge { size: usize, max: u32 },

    #[error("Document ID '{id}' is too long ({length} chars). Maximum length is {max} chars")]
    IdTooLong {
        id: String,
        length: usize,
        max: usize,
    },

    #[error("Document ID cannot be empty")]
    EmptyId,

    #[error("Corrupted data at offset {offset}: {reason}")]
    CorruptedData { offset: u64, reason: String },

    #[error("Invalid BSON document: {0}")]
    InvalidDocument(String),
}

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
