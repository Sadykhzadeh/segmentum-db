use thiserror::Error;

/// Database error type with human-friendly messages.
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
}

pub type Result<T> = std::result::Result<T, DbError>;
