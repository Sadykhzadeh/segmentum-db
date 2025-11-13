use std::fs::{rename, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use bson::{oid::ObjectId, Document};

use crate::error::{DbError, Result};
use crate::index::{extract_id_as_string, Index, IndexEntry};

/// Database statistics information.
#[derive(Debug, Clone)]
pub struct DbInfo {
    /// Total number of documents in the database.
    pub document_count: usize,
    /// Total file size in bytes.
    pub file_size_bytes: u64,
}

/// A simple append-only log-structured document database.
pub struct Database {
    file: File,
    path: PathBuf,
    index: Index,
}

impl Database {
    /// Opens or creates a database file at the given path and rebuilds the in-memory index.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        let mut db = Database {
            file,
            path,
            index: Index::new(),
        };

        db.rebuild_index()?;
        Ok(db)
    }

    /// Rebuilds the in-memory index by scanning the whole file.
    /// File format:
    /// [u32 doc_len_le][doc_bytes ...][u32 doc_len_le][doc_bytes ...]...
    fn rebuild_index(&mut self) -> Result<()> {
        self.index.clear();
        self.file.seek(SeekFrom::Start(0))?;

        loop {
            // Read length prefix (u32 LE). If EOF reached cleanly, stop.
            let mut len_buf = [0u8; 4];
            match self.file.read_exact(&mut len_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break;
                }
                Err(e) => return Err(e.into()),
            }
            let doc_len = u32::from_le_bytes(len_buf);
            let data_offset = self.file.stream_position()?;
            let mut data = vec![0u8; doc_len as usize];
            self.file.read_exact(&mut data)?;

            let doc: Document = bson::from_slice(&data)?;
            if let Some(id_str) = extract_id_as_string(&doc) {
                self.index.insert(
                    id_str,
                    IndexEntry {
                        offset: data_offset,
                        size: doc_len,
                    },
                );
            }
        }
        log::info!(
            "Index rebuild finished. {} entries loaded.",
            self.index.len()
        );
        Ok(())
    }

    /// Inserts a new document. If `_id` is missing, generates an ObjectId and returns its hex string.
    pub fn insert(&mut self, mut doc: Document) -> Result<String> {
        let id = match extract_id_as_string(&doc) {
            Some(id) => id,
            None => {
                let oid = ObjectId::new();
                let id_hex = oid.to_hex();
                doc.insert("_id", oid);
                id_hex
            }
        };

        if self.index.contains_key(&id) {
            return Err(DbError::AlreadyExists(id));
        }

        let data = bson::to_vec(&doc)?;
        let size = data.len() as u32;
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&size.to_le_bytes())?;
        let data_offset = self.file.stream_position()?;
        self.file.write_all(&data)?;
        self.file.flush()?;

        self.index.insert(
            id.clone(),
            IndexEntry {
                offset: data_offset,
                size,
            },
        );
        log::info!("Inserted doc with id {}", &id);
        Ok(id)
    }

    /// Updates an existing document (append-only). The provided document must have the same `_id`.
    pub fn update(&mut self, doc: Document) -> Result<()> {
        let id = extract_id_as_string(&doc).ok_or(DbError::InvalidCommand)?;
        if !self.index.contains_key(&id) {
            return Err(DbError::NotFound(id));
        }

        let data = bson::to_vec(&doc)?;
        let size = data.len() as u32;
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&size.to_le_bytes())?;
        let data_offset = self.file.stream_position()?;
        self.file.write_all(&data)?;
        self.file.flush()?;

        self.index.insert(
            id,
            IndexEntry {
                offset: data_offset,
                size,
            },
        );
        Ok(())
    }

    /// Finds a document by `_id`.
    pub fn find(&mut self, id: &str) -> Result<Option<Document>> {
        if let Some(entry) = self.index.get(id) {
            self.file.seek(SeekFrom::Start(entry.offset))?;
            let mut buf = vec![0u8; entry.size as usize];
            self.file.read_exact(&mut buf)?;
            let doc: Document = bson::from_slice(&buf)?;
            return Ok(Some(doc));
        }
        Ok(None)
    }

    /// Deletes a document by `_id`. Physical bytes remain until compaction.
    pub fn delete(&mut self, id: &str) -> Result<bool> {
        if self.index.remove(id).is_some() {
            log::info!("Deleted doc with id {}", id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Returns the total count of documents in the database.
    pub fn count(&self) -> usize {
        self.index.len()
    }

    /// Returns database statistics.
    pub fn info(&mut self) -> Result<DbInfo> {
        let file_size = self.file.metadata()?.len();
        let doc_count = self.index.len();

        Ok(DbInfo {
            document_count: doc_count,
            file_size_bytes: file_size,
        })
    }

    /// Lists all document IDs in the database.
    pub fn list(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.index.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Runs compaction: copies only live records into a new file and atomically replaces the old one.
    pub fn compact(&mut self) -> Result<()> {
        log::info!("Starting compaction...");
        // Create temp file path next to the database file
        let mut compact_path = self.path.clone();
        let compact_name = format!(
            "{}.compact",
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("database.sdb")
        );
        compact_path.set_file_name(compact_name);

        // Write only live documents in index order
        let mut new_file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&compact_path)?;

        let mut new_index: Index = Index::new();
        for (id, entry) in self.index.iter() {
            self.file.seek(SeekFrom::Start(entry.offset))?;
            let mut buf = vec![0u8; entry.size as usize];
            self.file.read_exact(&mut buf)?;
            new_file.write_all(&entry.size.to_le_bytes())?;
            let new_offset = new_file.stream_position()?;
            new_file.write_all(&buf)?;
            new_index.insert(
                id.clone(),
                IndexEntry {
                    offset: new_offset,
                    size: entry.size,
                },
            );
        }
        new_file.flush()?;

        // Close and reopen file to ensure proper handling across platforms
        rename(&compact_path, &self.path)?;

        // Reopen file and replace index
        self.file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        self.index = new_index;
        log::info!("Compaction finished.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_crud_reopen_compact() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("testdb.sdb");

        // Create and insert documents
        let mut db = Database::open(&db_path)?;
        let id1 = db.insert(doc! { "name": "Alice" })?;
        let id2 = db.insert(doc! { "_id": "custom-2", "name": "Bob" })?;

        assert!(db.find(&id1)?.is_some());
        assert!(db.find(&id2)?.is_some());

        // Update
        let updated = doc! { "_id": &id1, "name": "Alice2" };
        db.update(updated)?;
        let got = db.find(&id1)?.unwrap();
        assert_eq!(got.get_str("name").unwrap(), "Alice2");

        // Delete one
        assert!(db.delete(&id2)?);
        assert!(db.find(&id2)?.is_none());

        // Pre-compact size should be greater than post-compact
        let pre_len = fs::metadata(&db_path)?.len();
        db.compact()?;
        let post_len = fs::metadata(&db_path)?.len();
        assert!(post_len < pre_len, "compaction should reduce file size");

        // Reopen and ensure index rebuild works
        drop(db);
        let mut db2 = Database::open(&db_path)?;
        assert!(db2.find(&id1)?.is_some());
        assert!(db2.find(&id2)?.is_none());

        Ok(())
    }
}
