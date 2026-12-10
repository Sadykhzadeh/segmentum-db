use bson::{Document, oid::ObjectId};

use crate::error::Result;
use crate::index::document_id;

/// One queued operation of a [`WriteBatch`].
#[derive(Debug, Clone)]
pub(crate) enum BatchOp {
    Insert { id: String, doc: Document },
    Update(Document),
    Put { id: String, doc: Document },
    Delete(String),
    Remove(String),
}

impl BatchOp {
    /// Name used in error messages.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            BatchOp::Insert { .. } => "insert",
            BatchOp::Update(_) => "update",
            BatchOp::Put { .. } => "put",
            BatchOp::Delete(_) => "delete",
            BatchOp::Remove(_) => "remove",
        }
    }
}

/// A list of inserts, updates, puts, deletes and removals that [`Database::commit`] writes as
/// one unit: after a crash either all of them are in the database or none.
///
/// Nothing is checked while the batch is built; `commit` validates the whole
/// batch against the database and the batch's own earlier operations before it
/// writes anything. Operations apply in the order they were added, so an
/// insert followed by an update and a delete of the same id is legal.
///
/// [`Database::commit`]: crate::Database::commit
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) ops: Vec<BatchOp>,
}

impl WriteBatch {
    /// Creates an empty batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues an insert and returns the document's id. If `_id` is missing a
    /// new ObjectId is generated, exactly as [`Database::insert`] does. An
    /// `_id` that is neither a string nor an ObjectId is an error that names
    /// its type; the batch is left as it was.
    ///
    /// [`Database::insert`]: crate::Database::insert
    pub fn insert(&mut self, mut doc: Document) -> Result<String> {
        let id = id_or_new(&mut doc)?;
        self.ops.push(BatchOp::Insert {
            id: id.clone(),
            doc,
        });
        Ok(id)
    }

    /// Queues a put: the document is stored under its `_id` whether or not
    /// that id exists, replacing the document that is there, so a caller does
    /// not have to read before it writes. Returns the id. A missing `_id` gets
    /// a new ObjectId, as for [`WriteBatch::insert`], and an `_id` that is
    /// neither a string nor an ObjectId is an error that names its type; the
    /// batch is left as it was.
    ///
    /// A put is written exactly like an insert or an update (the file format
    /// has one kind of operation for all three); only the check against the
    /// database before the write is left out.
    pub fn put(&mut self, mut doc: Document) -> Result<String> {
        let id = id_or_new(&mut doc)?;
        self.ops.push(BatchOp::Put {
            id: id.clone(),
            doc,
        });
        Ok(id)
    }

    /// Queues an update of an existing document. The document must carry the
    /// `_id`; `commit` fails if it is missing or of an unsupported type.
    pub fn update(&mut self, doc: Document) -> &mut Self {
        self.ops.push(BatchOp::Update(doc));
        self
    }

    /// Queues a delete. Unlike [`Database::delete`], a missing id is an error
    /// when the batch is committed.
    ///
    /// [`Database::delete`]: crate::Database::delete
    pub fn delete(&mut self, id: impl Into<String>) -> &mut Self {
        self.ops.push(BatchOp::Delete(id.into()));
        self
    }

    /// Queues the removal of a document that may not exist: like
    /// [`WriteBatch::delete`], except that a missing id is not an error and
    /// writes nothing. For a caller that wants the id gone and would
    /// otherwise have to read first to find out whether it is there.
    pub fn remove(&mut self, id: impl Into<String>) -> &mut Self {
        self.ops.push(BatchOp::Remove(id.into()));
        self
    }

    /// Number of queued operations.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// True if no operation is queued.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// The `_id` of `doc` as a key, after giving the document a new ObjectId if it
/// has none.
fn id_or_new(doc: &mut Document) -> Result<String> {
    Ok(match document_id(doc)? {
        Some(id) => id,
        None => {
            let oid = ObjectId::new();
            doc.insert("_id", oid);
            oid.to_hex()
        }
    })
}
