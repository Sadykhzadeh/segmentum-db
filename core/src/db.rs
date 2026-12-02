use std::fs::{File, OpenOptions, TryLockError, rename};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use bson::{Document, oid::ObjectId};

use crate::error::{DbError, Result};
use crate::index::{Index, IndexEntry, extract_id_as_string};
use crate::{MAX_DOCUMENT_SIZE, MAX_ID_LENGTH};

/// High bit of a record's length prefix: the record is a delete marker whose
/// body is the id of the removed document. Real documents are capped at
/// `MAX_DOCUMENT_SIZE`, so the bit is never set on them.
const TOMBSTONE_FLAG: u32 = 0x8000_0000;

/// Smallest valid BSON document: a length and a terminating zero byte.
const MIN_DOCUMENT_SIZE: u32 = 5;

/// Buffer size for the sequential copy done by compaction.
const COMPACT_BUF: usize = 256 * 1024;

/// Reads `n` bytes and reports whether all of them are zero.
fn rest_is_zero(reader: &mut impl Read, mut n: u64) -> std::io::Result<bool> {
    let mut buf = [0u8; 8192];
    while n > 0 {
        let len = n.min(buf.len() as u64) as usize;
        let chunk = &mut buf[..len];
        reader.read_exact(chunk)?;
        if chunk.iter().any(|&b| b != 0) {
            return Ok(false);
        }
        n -= chunk.len() as u64;
    }
    Ok(true)
}

/// Flushes the directory entry of `path` so a rename into it survives a crash.
/// Windows cannot open a directory as a file; NTFS journals the rename itself.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Database statistics information.
#[derive(Debug, Clone)]
pub struct DbInfo {
    /// Total number of live documents in the database.
    pub document_count: usize,
    /// Total file size in bytes.
    pub file_size_bytes: u64,
    /// Estimated size after compaction in bytes.
    pub estimated_compacted_size: u64,
    /// Fragmentation percentage (0-100).
    pub fragmentation_percent: f64,
}

/// A simple append-only log-structured document database.
pub struct Database {
    file: File,
    path: PathBuf,
    index: Index,
    sync_on_write: bool,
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
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "database file is already open in another process or handle",
            ),
            TryLockError::Error(e) => e,
        })?;

        let mut db = Database {
            file,
            path,
            index: Index::new(),
            sync_on_write: true,
        };

        db.rebuild_index()?;
        Ok(db)
    }

    /// Rebuilds the in-memory index by scanning the whole file.
    ///
    /// File format, a sequence of records:
    /// `[u32 len_le][len bytes of BSON]` for a document, or
    /// `[u32 (TOMBSTONE_FLAG | len)_le][len bytes of id]` for a delete marker.
    ///
    /// A crash can leave an incomplete record at the end of the file (a cut
    /// length prefix, a cut body, or a zero-filled tail). Such a tail is
    /// dropped and the file is truncated to the last complete record, so new
    /// appends never land behind garbage. A bad record that is followed by
    /// more data cannot be a torn write and is reported as corruption.
    fn rebuild_index(&mut self) -> Result<()> {
        self.index.clear();
        let file_len = self.file.metadata()?.len();
        self.file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new(&self.file);
        let mut body = Vec::new();
        let mut pos = 0u64;

        let valid_end = loop {
            if file_len - pos < 4 {
                break pos;
            }
            let mut len_buf = [0u8; 4];
            reader.read_exact(&mut len_buf)?;
            let header = u32::from_le_bytes(len_buf);
            let is_tombstone = header & TOMBSTONE_FLAG != 0;
            let body_len = header & !TOMBSTONE_FLAG;
            let end = pos + 4 + body_len as u64;
            if end > file_len {
                break pos;
            }

            let corrupt = |reason: &str| DbError::CorruptedData {
                offset: pos,
                reason: reason.to_string(),
            };
            let legal = if is_tombstone {
                (1..=MAX_ID_LENGTH as u32).contains(&body_len)
            } else {
                (MIN_DOCUMENT_SIZE..=MAX_DOCUMENT_SIZE).contains(&body_len)
            };
            if !legal {
                if header == 0 && rest_is_zero(&mut reader, file_len - pos - 4)? {
                    break pos;
                }
                return Err(corrupt("invalid record length"));
            }

            body.resize(body_len as usize, 0);
            reader.read_exact(&mut body)?;
            if is_tombstone {
                match std::str::from_utf8(&body) {
                    Ok(id) => {
                        self.index.remove(id);
                    }
                    Err(_) if end == file_len => break pos,
                    Err(_) => return Err(corrupt("tombstone id is not valid UTF-8")),
                }
            } else {
                match Document::from_reader(&body[..]) {
                    Ok(doc) => {
                        if let Some(id) = extract_id_as_string(&doc) {
                            let entry = IndexEntry {
                                offset: pos + 4,
                                size: body_len,
                            };
                            self.index.insert(id, entry);
                        }
                    }
                    Err(_) if end == file_len => break pos,
                    Err(e) => return Err(corrupt(&e.to_string())),
                }
            }
            pos = end;
        };
        drop(reader);

        if valid_end < file_len {
            log::warn!(
                "Discarding {} bytes of incomplete data at the end of the log (offset {}).",
                file_len - valid_end,
                valid_end
            );
            self.file.set_len(valid_end)?;
            self.file.sync_all()?;
        }
        log::info!(
            "Index rebuild finished. {} entries loaded.",
            self.index.len()
        );
        Ok(())
    }

    /// Chooses whether every write is flushed to stable storage before it
    /// returns (the default). Turning it off makes bulk loads much faster, but
    /// writes that the OS has not flushed yet are lost on power failure; call
    /// [`Database::sync`] to flush them explicitly.
    pub fn set_sync_on_write(&mut self, enabled: bool) {
        self.sync_on_write = enabled;
    }

    /// Flushes all written data to stable storage.
    pub fn sync(&self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    /// Appends one record (`header` + `body`) with a single write, makes it
    /// durable, and returns the file offset of the body. If the write fails the
    /// file is cut back so a half-written record never sits in the middle of
    /// the log.
    fn append(&mut self, header: u32, body: &[u8]) -> Result<u64> {
        let start = self.file.seek(SeekFrom::End(0))?;
        let mut record = Vec::with_capacity(4 + body.len());
        record.extend_from_slice(&header.to_le_bytes());
        record.extend_from_slice(body);
        let written = self.file.write_all(&record).and_then(|()| {
            if self.sync_on_write {
                self.file.sync_data()
            } else {
                Ok(())
            }
        });
        if let Err(e) = written {
            let _ = self.file.set_len(start);
            return Err(e.into());
        }
        Ok(start + 4)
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

        // Validate ID
        self.validate_id(&id)?;

        if self.index.contains_key(&id) {
            return Err(DbError::AlreadyExists(id));
        }

        // Serialize and validate document size
        let data = doc
            .to_vec()
            .map_err(|e| DbError::InvalidDocument(e.to_string()))?;
        self.validate_document_size(&data)?;

        let size = data.len() as u32;
        let data_offset = self.append(size, &data)?;

        self.index.insert(
            id.clone(),
            IndexEntry {
                offset: data_offset,
                size,
            },
        );
        log::info!("Inserted doc with id {}", id);
        Ok(id)
    }

    /// Updates an existing document (append-only). The provided document must have the same `_id`.
    pub fn update(&mut self, doc: Document) -> Result<()> {
        let id = extract_id_as_string(&doc).ok_or(DbError::InvalidCommand)?;

        // Validate ID
        self.validate_id(&id)?;

        if !self.index.contains_key(&id) {
            return Err(DbError::NotFound(id));
        }

        // Serialize and validate document size
        let data = doc
            .to_vec()
            .map_err(|e| DbError::InvalidDocument(e.to_string()))?;
        self.validate_document_size(&data)?;

        let size = data.len() as u32;
        let data_offset = self.append(size, &data)?;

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
            let doc: Document = Document::from_reader(&buf[..])?;
            return Ok(Some(doc));
        }
        Ok(None)
    }

    /// Deletes a document by `_id`. Physical bytes remain until compaction.
    pub fn delete(&mut self, id: &str) -> Result<bool> {
        if self.index.contains_key(id) {
            self.append(TOMBSTONE_FLAG | id.len() as u32, id.as_bytes())?;
            self.index.remove(id);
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

    /// Returns database statistics including fragmentation info.
    pub fn info(&mut self) -> Result<DbInfo> {
        let file_size = self.file.metadata()?.len();
        let doc_count = self.index.len();

        // Calculate estimated size after compaction
        // Each document: 4 bytes (length prefix) + document data
        let estimated_size: u64 = self.index.values().map(|entry| 4 + entry.size as u64).sum();

        // Calculate fragmentation percentage
        let fragmentation = if file_size > 0 {
            ((file_size as f64 - estimated_size as f64) / file_size as f64 * 100.0).max(0.0)
        } else {
            0.0
        };

        Ok(DbInfo {
            document_count: doc_count,
            file_size_bytes: file_size,
            estimated_compacted_size: estimated_size,
            fragmentation_percent: fragmentation,
        })
    }

    /// Lists all document IDs in the database.
    pub fn list(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.index.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Returns all documents in the database.
    pub fn get_all_documents(&mut self) -> Result<Vec<Document>> {
        let mut docs = Vec::new();
        let ids = self.list();

        for id in ids {
            if let Some(doc) = self.find(&id)? {
                docs.push(doc);
            }
        }

        Ok(docs)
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
        let new_file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&compact_path)?;

        // Copy live records in file order so the source is read sequentially.
        let mut live: Vec<(&String, &IndexEntry)> = self.index.iter().collect();
        live.sort_unstable_by_key(|(_, entry)| entry.offset);

        let mut src = BufReader::with_capacity(COMPACT_BUF, &self.file);
        src.seek(SeekFrom::Start(0))?;
        let mut src_pos = 0u64;
        let mut out = BufWriter::with_capacity(COMPACT_BUF, &new_file);
        let mut out_pos = 0u64;
        let mut buf = Vec::new();
        let mut new_index: Index = Index::new();
        for (id, entry) in live {
            src.seek_relative(entry.offset as i64 - src_pos as i64)?;
            buf.resize(entry.size as usize, 0);
            src.read_exact(&mut buf)?;
            src_pos = entry.offset + entry.size as u64;
            out.write_all(&entry.size.to_le_bytes())?;
            out.write_all(&buf)?;
            new_index.insert(
                id.clone(),
                IndexEntry {
                    offset: out_pos + 4,
                    size: entry.size,
                },
            );
            out_pos += 4 + entry.size as u64;
        }
        out.flush()?;
        drop(out);
        drop(src);

        // The new file's contents must be on disk before the rename makes it
        // the database, and the rename itself must survive a crash.
        new_file.sync_all()?;
        new_file.lock()?;
        rename(&compact_path, &self.path)?;
        sync_parent_dir(&self.path)?;

        self.file = new_file;
        self.index = new_index;
        log::info!("Compaction finished.");
        Ok(())
    }

    /// Validates document ID against constraints.
    fn validate_id(&self, id: &str) -> Result<()> {
        if id.is_empty() {
            return Err(DbError::EmptyId);
        }

        if id.len() > MAX_ID_LENGTH {
            return Err(DbError::IdTooLong {
                id: if id.len() > 50 {
                    format!("{}...", &id[..50])
                } else {
                    id.to_string()
                },
                length: id.len(),
                max: MAX_ID_LENGTH,
            });
        }

        Ok(())
    }

    /// Validates document size against maximum limit.
    fn validate_document_size(&self, data: &[u8]) -> Result<()> {
        let size = data.len();
        if size > MAX_DOCUMENT_SIZE as usize {
            return Err(DbError::DocumentTooLarge {
                size,
                max: MAX_DOCUMENT_SIZE,
            });
        }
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

    #[test]
    fn test_insert_duplicate_id_fails() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_dup.sdb");
        let mut db = Database::open(&db_path)?;

        db.insert(doc! { "_id": "duplicate", "value": 1 })?;
        let result = db.insert(doc! { "_id": "duplicate", "value": 2 });

        assert!(result.is_err());
        match result {
            Err(DbError::AlreadyExists(id)) => assert_eq!(id, "duplicate"),
            _ => panic!("Expected AlreadyExists error"),
        }

        Ok(())
    }

    #[test]
    fn test_find_nonexistent_returns_none() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_find.sdb");
        let mut db = Database::open(&db_path)?;

        let result = db.find("nonexistent-id")?;
        assert_eq!(result, None);

        Ok(())
    }

    #[test]
    fn test_update_nonexistent_fails() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_update.sdb");
        let mut db = Database::open(&db_path)?;

        let result = db.update(doc! { "_id": "does-not-exist", "value": 42 });

        assert!(result.is_err());
        match result {
            Err(DbError::NotFound(id)) => assert_eq!(id, "does-not-exist"),
            _ => panic!("Expected NotFound error"),
        }

        Ok(())
    }

    #[test]
    fn test_delete_nonexistent_returns_false() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_delete.sdb");
        let mut db = Database::open(&db_path)?;

        let result = db.delete("nonexistent")?;
        assert!(!result);

        Ok(())
    }

    #[test]
    fn test_compact_empty_database() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_compact_empty.sdb");
        let mut db = Database::open(&db_path)?;

        db.compact()?;
        assert_eq!(db.count(), 0);

        let info = db.info()?;
        assert_eq!(info.document_count, 0);
        assert_eq!(info.file_size_bytes, 0);

        Ok(())
    }

    #[test]
    fn test_compact_all_deleted() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_compact_all_del.sdb");
        let mut db = Database::open(&db_path)?;

        let id1 = db.insert(doc! { "value": 1 })?;
        let id2 = db.insert(doc! { "value": 2 })?;
        let id3 = db.insert(doc! { "value": 3 })?;

        db.delete(&id1)?;
        db.delete(&id2)?;
        db.delete(&id3)?;

        let pre_info = db.info()?;
        assert!(pre_info.file_size_bytes > 0);
        assert!(pre_info.fragmentation_percent > 90.0);

        db.compact()?;

        let post_info = db.info()?;
        assert_eq!(post_info.document_count, 0);
        assert_eq!(post_info.file_size_bytes, 0);
        assert_eq!(post_info.fragmentation_percent, 0.0);

        Ok(())
    }

    #[test]
    fn test_large_document_insert() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_large.sdb");
        let mut db = Database::open(&db_path)?;

        // Create a large document with 1000 fields
        let mut large_doc = doc! { "_id": "large-doc" };
        for i in 0..1000 {
            large_doc.insert(format!("field_{}", i), format!("value_{}", i));
        }

        let id = db.insert(large_doc.clone())?;
        let retrieved = db.find(&id)?.unwrap();

        assert_eq!(retrieved.get_str("field_0").unwrap(), "value_0");
        assert_eq!(retrieved.get_str("field_999").unwrap(), "value_999");

        Ok(())
    }

    #[test]
    fn test_many_documents_performance() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_many.sdb");
        let mut db = Database::open(&db_path)?;

        // Insert 100 documents
        let mut ids = Vec::new();
        for i in 0..100 {
            let id = db.insert(doc! {
                "index": i,
                "name": format!("doc-{}", i),
                "data": format!("some data {}", i)
            })?;
            ids.push(id);
        }

        assert_eq!(db.count(), 100);

        // Verify all can be found
        for id in &ids {
            assert!(db.find(id)?.is_some());
        }

        // Delete every other document
        for (i, id) in ids.iter().enumerate() {
            if i % 2 == 0 {
                db.delete(id)?;
            }
        }

        assert_eq!(db.count(), 50);

        // Compact and verify
        db.compact()?;
        assert_eq!(db.count(), 50);

        Ok(())
    }

    #[test]
    fn test_info_fragmentation_calculation() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_frag.sdb");
        let mut db = Database::open(&db_path)?;

        // Fresh database should have 0% fragmentation
        let info = db.info()?;
        assert_eq!(info.fragmentation_percent, 0.0);

        // Insert some documents
        let id1 = db.insert(doc! { "value": "test1" })?;
        let id2 = db.insert(doc! { "value": "test2" })?;
        let id3 = db.insert(doc! { "value": "test3" })?;

        let info = db.info()?;
        assert!(info.fragmentation_percent < 1.0); // Should be nearly 0

        // Update and delete to create fragmentation
        db.update(doc! { "_id": &id1, "value": "updated1" })?;
        db.update(doc! { "_id": &id2, "value": "updated2" })?;
        db.delete(&id3)?;

        let info = db.info()?;
        assert!(info.fragmentation_percent > 30.0);

        // After compaction, should be 0 again
        db.compact()?;
        let info = db.info()?;
        assert_eq!(info.fragmentation_percent, 0.0);

        Ok(())
    }

    #[test]
    fn test_list_documents() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_list.sdb");
        let mut db = Database::open(&db_path)?;

        // Empty database
        let list = db.list();
        assert_eq!(list.len(), 0);

        // Insert with custom IDs
        db.insert(doc! { "_id": "zebra", "value": 1 })?;
        db.insert(doc! { "_id": "alpha", "value": 2 })?;
        db.insert(doc! { "_id": "beta", "value": 3 })?;

        let list = db.list();
        assert_eq!(list.len(), 3);
        // Should be sorted
        assert_eq!(list, vec!["alpha", "beta", "zebra"]);

        Ok(())
    }

    #[test]
    fn test_update_changes_document() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_update_doc.sdb");
        let mut db = Database::open(&db_path)?;

        let id = db.insert(doc! { "_id": "test", "name": "Alice", "age": 30 })?;

        let original = db.find(&id)?.unwrap();
        assert_eq!(original.get_str("name").unwrap(), "Alice");
        assert_eq!(original.get_i32("age").unwrap(), 30);

        db.update(doc! { "_id": "test", "name": "Bob", "age": 25, "city": "NYC" })?;

        let updated = db.find(&id)?.unwrap();
        assert_eq!(updated.get_str("name").unwrap(), "Bob");
        assert_eq!(updated.get_i32("age").unwrap(), 25);
        assert_eq!(updated.get_str("city").unwrap(), "NYC");

        Ok(())
    }

    #[test]
    fn test_rebuild_index_after_reopen() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_rebuild.sdb");

        let mut ids = Vec::new();
        {
            let mut db = Database::open(&db_path)?;
            for i in 0..10 {
                let id = db.insert(doc! { "value": i })?;
                ids.push(id);
            }
            assert_eq!(db.count(), 10);
        }

        // Reopen and verify index is rebuilt correctly
        {
            let mut db = Database::open(&db_path)?;
            assert_eq!(db.count(), 10);

            for id in &ids {
                assert!(db.find(id)?.is_some());
            }
        }

        Ok(())
    }

    #[test]
    fn test_multiple_updates_same_document() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_multi_update.sdb");
        let mut db = Database::open(&db_path)?;

        db.insert(doc! { "_id": "doc", "counter": 0 })?;

        for i in 1..=10 {
            db.update(doc! { "_id": "doc", "counter": i })?;
        }

        let final_doc = db.find("doc")?.unwrap();
        assert_eq!(final_doc.get_i32("counter").unwrap(), 10);

        // Should have high fragmentation from old versions
        let info = db.info()?;
        assert!(info.fragmentation_percent > 80.0);

        Ok(())
    }

    #[test]
    fn test_insert_without_id_generates_objectid() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_gen_id.sdb");
        let mut db = Database::open(&db_path)?;

        let id = db.insert(doc! { "name": "test" })?;

        // Should be a valid ObjectId hex string (24 characters)
        assert_eq!(id.len(), 24);

        let doc = db.find(&id)?.unwrap();
        assert_eq!(doc.get_str("name").unwrap(), "test");

        Ok(())
    }

    #[test]
    fn test_count_accuracy() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_count.sdb");
        let mut db = Database::open(&db_path)?;

        assert_eq!(db.count(), 0);

        let id1 = db.insert(doc! { "value": 1 })?;
        assert_eq!(db.count(), 1);

        let id2 = db.insert(doc! { "value": 2 })?;
        assert_eq!(db.count(), 2);

        db.delete(&id1)?;
        assert_eq!(db.count(), 1);

        db.update(doc! { "_id": &id2, "value": 3 })?;
        assert_eq!(db.count(), 1); // Update shouldn't change count

        db.delete(&id2)?;
        assert_eq!(db.count(), 0);

        Ok(())
    }

    #[test]
    fn test_special_characters_in_id() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_special.sdb");
        let mut db = Database::open(&db_path)?;

        let special_ids = vec![
            "id-with-dashes",
            "id_with_underscores",
            "id.with.dots",
            "id:with:colons",
            "id@with@symbols",
            "id with spaces",
        ];

        for special_id in &special_ids {
            db.insert(doc! { "_id": special_id, "value": "test" })?;
        }

        for special_id in &special_ids {
            assert!(db.find(special_id)?.is_some());
        }

        assert_eq!(db.count(), special_ids.len());

        Ok(())
    }

    #[test]
    fn test_empty_id_validation() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_empty_id.sdb");
        let mut db = Database::open(&db_path)?;

        let result = db.insert(doc! { "_id": "", "value": 1 });
        assert!(result.is_err());
        match result {
            Err(DbError::EmptyId) => {}
            _ => panic!("Expected EmptyId error"),
        }

        Ok(())
    }

    #[test]
    fn test_id_too_long_validation() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_long_id.sdb");
        let mut db = Database::open(&db_path)?;

        let long_id = "x".repeat(300);
        let result = db.insert(doc! { "_id": &long_id, "value": 1 });

        assert!(result.is_err());
        match result {
            Err(DbError::IdTooLong { length, max, .. }) => {
                assert_eq!(length, 300);
                assert_eq!(max, 256);
            }
            _ => panic!("Expected IdTooLong error"),
        }

        Ok(())
    }

    #[test]
    fn test_document_size_validation() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_size.sdb");
        let mut db = Database::open(&db_path)?;

        // Create a document that's too large (> 16MB)
        let huge_string = "x".repeat(17 * 1024 * 1024); // 17MB
        let result = db.insert(doc! { "_id": "huge", "data": huge_string });

        assert!(result.is_err());
        match result {
            Err(DbError::DocumentTooLarge { size, max }) => {
                assert!(size > max as usize);
                assert_eq!(max, 16 * 1024 * 1024);
            }
            _ => panic!("Expected DocumentTooLarge error"),
        }

        Ok(())
    }

    #[test]
    fn test_valid_id_lengths() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_valid_ids.sdb");
        let mut db = Database::open(&db_path)?;

        // Test boundary cases
        let id_255 = "x".repeat(255);
        let id_256 = "y".repeat(256);

        // 255 chars should work
        db.insert(doc! { "_id": &id_255, "value": 1 })?;
        assert!(db.find(&id_255)?.is_some());

        // 256 chars should work (exactly at limit)
        db.insert(doc! { "_id": &id_256, "value": 2 })?;
        assert!(db.find(&id_256)?.is_some());

        Ok(())
    }

    #[test]
    fn test_update_validates_id() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_update_val.sdb");
        let mut db = Database::open(&db_path)?;

        db.insert(doc! { "_id": "valid", "value": 1 })?;

        // Try to update with empty ID
        let result = db.update(doc! { "_id": "", "value": 2 });
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DbError::EmptyId));

        Ok(())
    }

    #[test]
    fn test_update_validates_document_size() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_update_size.sdb");
        let mut db = Database::open(&db_path)?;

        db.insert(doc! { "_id": "doc", "value": 1 })?;

        // Try to update with huge document
        let huge_string = "x".repeat(17 * 1024 * 1024);
        let result = db.update(doc! { "_id": "doc", "data": huge_string });

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            DbError::DocumentTooLarge { .. }
        ));

        Ok(())
    }
}
