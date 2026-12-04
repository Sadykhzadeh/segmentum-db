use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError, remove_file, rename};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use bson::Document;

use crate::batch::{BatchOp, WriteBatch};
use crate::error::{DbError, Result};
use crate::fileio::At;
use crate::format::{
    FORMAT_VERSION, FRAME_HEADER_SIZE, FRAME_OVERHEAD, Frame, FrameBuilder, HEADER_SIZE,
    MIN_FRAME_SIZE, OpKind, check_header, check_put_op, declared_frame_len, encode_header,
    is_partial_header, put_op_len,
};
use crate::index::{Index, IndexEntry, document_id};
use crate::{MAX_DOCUMENT_SIZE, MAX_ID_LENGTH};

/// Buffer size for the sequential copy done by compaction.
const COMPACT_BUF: usize = 256 * 1024;

/// Compaction writes the live documents in frames of at most this many
/// operations... Frames cost 12 bytes each, and a damaged final frame is
/// indistinguishable from a torn write and is cut off by `open`, so small
/// frames also limit how much one flipped bit in the last frame can cost.
const COMPACT_BATCH_OPS: usize = 100;

/// ...and of at most this many bytes of operations (a single larger document
/// gets a frame of its own).
const COMPACT_BATCH_BYTES: usize = 1024 * 1024;

/// Buffer size for the sequential reads of recovery and verification.
const SCAN_BUF: usize = 256 * 1024;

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

/// Outcome of one sequential pass over the frames of a file.
struct Walk {
    /// End of the last frame that verified (the header size if none did).
    valid_end: u64,
    /// Why the frame at `valid_end` did not verify; `None` if the file ends
    /// cleanly after the last frame.
    failure: Option<&'static str>,
}

/// Reads the frames that follow the header, one after another, and calls
/// `visit` with each frame that verified completely. Stops at the first frame
/// that does not.
fn walk_frames(
    file: &File,
    file_len: u64,
    mut visit: impl FnMut(u64, &Frame),
) -> std::io::Result<Walk> {
    let mut reader = BufReader::with_capacity(SCAN_BUF, file);
    reader.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
    let mut pos = HEADER_SIZE as u64;
    let mut buf = Vec::new();
    loop {
        let remaining = file_len - pos;
        let stop = |reason| Walk {
            valid_end: pos,
            failure: Some(reason),
        };
        if remaining == 0 {
            return Ok(Walk {
                valid_end: pos,
                failure: None,
            });
        }
        if remaining < FRAME_HEADER_SIZE as u64 {
            return Ok(stop("incomplete frame header"));
        }
        buf.resize(FRAME_HEADER_SIZE, 0);
        reader.read_exact(&mut buf)?;
        let total = match declared_frame_len(&buf) {
            Ok(total) => total,
            Err(e) => return Ok(stop(e.reason())),
        };
        if total as u64 > remaining {
            return Ok(stop("incomplete frame"));
        }
        buf.resize(total, 0);
        reader.read_exact(&mut buf[FRAME_HEADER_SIZE..])?;
        match Frame::parse(&buf) {
            Ok(frame) => visit(pos, &frame),
            Err(e) => return Ok(stop(e.reason())),
        }
        pos += total as u64;
    }
}

/// Looks for a frame that verifies completely anywhere in `from..file_len`
/// and returns the offset of the first one. A frame that does not verify
/// cannot be told apart from a torn write by looking at it alone; a valid
/// frame behind it can only mean damage in the middle of the file.
fn find_frame_after(file: &File, from: u64, file_len: u64) -> std::io::Result<Option<u64>> {
    // Positions examined per window; each window also carries the bytes a
    // candidate header needs beyond its last position.
    const WINDOW: usize = 1 << 20;
    const LOOKAHEAD: usize = FRAME_HEADER_SIZE + 1;
    let mut file = file;
    let mut window = vec![0u8; WINDOW + LOOKAHEAD];
    let mut candidate = Vec::new();
    let mut base = from;
    while base + MIN_FRAME_SIZE as u64 <= file_len {
        let want = (window.len() as u64).min(file_len - base) as usize;
        file.seek(SeekFrom::Start(base))?;
        file.read_exact(&mut window[..want])?;
        let positions = (want + 1).saturating_sub(LOOKAHEAD).min(WINDOW);
        for i in 0..positions {
            // Cheap screen: a plausible header followed by a known operation kind.
            let Ok(total) = declared_frame_len(&window[i..i + FRAME_HEADER_SIZE]) else {
                continue;
            };
            if !matches!(window[i + FRAME_HEADER_SIZE], 1 | 2) {
                continue;
            }
            let at = base + i as u64;
            if at + total as u64 > file_len {
                continue;
            }
            candidate.resize(total, 0);
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut candidate)?;
            if Frame::parse(&candidate).is_ok() {
                return Ok(Some(at));
            }
        }
        base += positions as u64;
        if positions == 0 {
            break;
        }
    }
    Ok(None)
}

/// What `open` did to the end of a file whose last bytes did not verify. See
/// [`Database::recovery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// Offset the file was cut at: the end of the last frame that verified.
    pub offset: u64,
    /// Number of bytes removed.
    pub bytes_cut: u64,
    /// True if every removed byte was zero. Nothing was saved in that case.
    pub all_zero: bool,
    /// The file the removed bytes were saved to, `None` if they were all zero.
    pub sidecar: Option<PathBuf>,
}

/// The sidecar of a database file: its name with `.torn` appended.
fn sidecar_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".torn");
    db_path.with_file_name(name)
}

/// True if every byte of `from..to` is zero.
fn range_is_zero(file: &File, from: u64, to: u64) -> std::io::Result<bool> {
    let mut reader = At::new(file, from).take(to - from);
    let mut buf = vec![0u8; SCAN_BUF];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(true);
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
}

/// Copies `from..to` of `file` to a new file at `target`, replacing an older
/// one, and makes the copy durable.
fn save_range(file: &File, from: u64, to: u64, target: &Path) -> std::io::Result<()> {
    let mut reader = BufReader::with_capacity(SCAN_BUF, At::new(file, from)).take(to - from);
    let mut out = File::create(target)?;
    let copied = std::io::copy(&mut reader, &mut out)?;
    if copied != to - from {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    out.sync_all()?;
    sync_parent_dir(target)
}

/// Database statistics information.
#[derive(Debug, Clone)]
pub struct DbInfo {
    /// File format version of the database file.
    pub format_version: u32,
    /// Total number of live documents in the database.
    pub document_count: usize,
    /// Total file size in bytes.
    pub file_size_bytes: u64,
    /// Estimated size after compaction in bytes.
    pub estimated_compacted_size: u64,
    /// Fragmentation percentage (0-100).
    pub fragmentation_percent: f64,
}

/// What kind of damage [`Database::verify`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// Data that did not verify runs to the end of the file and nothing valid
    /// follows it: what an interrupted write leaves behind. `open` would cut
    /// the file at the reported offset.
    TornTail,
    /// A valid frame follows the bad data (or the header is bad): damage to
    /// committed data. `open` refuses such a file.
    Corruption,
}

/// The first place where a file stopped verifying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyProblem {
    /// Offset of the first byte that is not part of a verified frame.
    pub offset: u64,
    pub kind: ProblemKind,
    pub reason: String,
}

/// Result of [`Database::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    /// Format version of the file; 0 if the header did not verify.
    pub format_version: u32,
    /// File size in bytes.
    pub file_size_bytes: u64,
    /// Frames that verified.
    pub frames: u64,
    /// Operations in those frames (`puts` + `deletes`).
    pub operations: u64,
    pub puts: u64,
    pub deletes: u64,
    /// Bytes covered by the header and the verified frames.
    pub verified_bytes: u64,
    /// The first problem, if any. Nothing after it was checked.
    pub problem: Option<VerifyProblem>,
}

impl VerifyReport {
    /// True if the whole file verified.
    pub fn is_clean(&self) -> bool {
        self.problem.is_none()
    }
}

/// An index change that is applied once its frame is on disk.
struct Change {
    key: String,
    /// Offset from the frame start and document size of a put; `None` for a delete.
    put: Option<(usize, u32)>,
}

/// Why a batch could not be committed.
enum CommitError {
    /// One operation failed validation; nothing was written.
    Operation {
        index: usize,
        operation: &'static str,
        source: DbError,
    },
    /// The frame could not be written.
    Write(DbError),
}

impl CommitError {
    /// The error of a single-operation call: the plain cause.
    fn into_single(self) -> DbError {
        match self {
            CommitError::Operation { source, .. } => source,
            CommitError::Write(e) => e,
        }
    }

    /// The error of a batch commit: validation errors name the operation.
    fn into_batch(self) -> DbError {
        match self {
            CommitError::Operation {
                index,
                operation,
                source,
            } => DbError::BatchOperation {
                index,
                operation,
                source: Box::new(source),
            },
            CommitError::Write(e) => e,
        }
    }
}

/// A simple append-only log-structured document database.
pub struct Database {
    file: File,
    path: PathBuf,
    index: Index,
    sync_on_write: bool,
    recovery: Option<Recovery>,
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
            recovery: None,
        };

        db.recover()?;
        Ok(db)
    }

    /// Checks the header and rebuilds the in-memory index by walking the
    /// frames. An empty file becomes a new database.
    ///
    /// A frame is applied only if its trailer checksum and every operation
    /// checksum verify. At the first frame that does not, the rest of the file
    /// is searched for a valid frame. If there is one, committed data would be
    /// lost by cutting the file, so open fails with a corruption error that
    /// names the offset. Otherwise nothing valid follows: the bad frame is a
    /// write a crash cut short, and the file is truncated to the last good
    /// frame so new frames never land behind garbage.
    fn recover(&mut self) -> Result<()> {
        let file_len = self.file.metadata()?.len();
        if file_len == 0 {
            return self.write_header();
        }

        let mut header = [0u8; HEADER_SIZE];
        if file_len < HEADER_SIZE as u64 {
            let short = &mut header[..file_len as usize];
            self.file.seek(SeekFrom::Start(0))?;
            self.file.read_exact(short)?;
            if is_partial_header(short) {
                // Creation was interrupted before the header was complete; no
                // frame can have been written yet.
                log::warn!("Rewriting an incomplete header ({file_len} bytes).");
                return self.write_header();
            }
            return Err(DbError::NotADatabase);
        }
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_exact(&mut header)?;
        check_header(&header)?;

        let mut index = Index::new();
        let walk = walk_frames(&self.file, file_len, |pos, frame| {
            for op in frame.ops() {
                match op.kind {
                    OpKind::Put => {
                        index.insert(
                            op.key.to_string(),
                            IndexEntry {
                                offset: pos + op.offset as u64,
                                size: op.value.len() as u32,
                            },
                        );
                    }
                    OpKind::Delete => {
                        index.remove(op.key);
                    }
                }
            }
        })?;

        if let Some(reason) = walk.failure {
            if let Some(next) = find_frame_after(&self.file, walk.valid_end + 1, file_len)? {
                return Err(DbError::CorruptedData {
                    offset: walk.valid_end,
                    reason: format!(
                        "{reason}; a valid frame follows at offset {next}, so this is damage in the middle of the file and not a torn write"
                    ),
                });
            }
            log::warn!(
                "Cutting {} bytes that do not verify off the end of the log (offset {}): {}.",
                file_len - walk.valid_end,
                walk.valid_end,
                reason
            );
            self.recovery = Some(self.cut_tail(walk.valid_end, file_len)?);
        }
        log::info!("Index rebuild finished. {} entries loaded.", index.len());
        self.index = index;
        Ok(())
    }

    /// Removes the bytes from `offset` to the end of the file. They are saved
    /// to the sidecar file first, unless they are all zero, and nothing is cut
    /// if saving fails.
    fn cut_tail(&self, offset: u64, file_len: u64) -> Result<Recovery> {
        let all_zero = range_is_zero(&self.file, offset, file_len)?;
        let sidecar = if all_zero {
            None
        } else {
            let target = sidecar_path(&self.path);
            save_range(&self.file, offset, file_len, &target)?;
            Some(target)
        };
        self.file.set_len(offset)?;
        self.file.sync_all()?;
        Ok(Recovery {
            offset,
            bytes_cut: file_len - offset,
            all_zero,
            sidecar,
        })
    }

    /// What `open` removed from the end of the file, if anything. It removes
    /// the tail of a file whose last frame does not verify (what a crash
    /// during a write leaves, which a flipped bit in the last frame cannot be
    /// told from). The removed bytes are first written to `<file name>.torn`
    /// next to the database, replacing an older one, unless they are all zero;
    /// if that fails, `open` fails and the file is not touched. `None` for a
    /// file that needed no cut.
    pub fn recovery(&self) -> Option<&Recovery> {
        self.recovery.as_ref()
    }

    /// Writes the header of a new database into an empty (or header-less) file.
    fn write_header(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&encode_header())?;
        self.file.sync_all()?;
        sync_parent_dir(&self.path)?;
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

    /// Appends one frame with a single write, makes it durable, and returns
    /// the file offset it starts at. If the write fails the file is cut back
    /// so a half-written frame never sits in the middle of the log.
    fn append(&mut self, frame: &[u8]) -> Result<u64> {
        let start = self.file.seek(SeekFrom::End(0))?;
        let written = self.file.write_all(frame).and_then(|()| {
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
        Ok(start)
    }

    /// Validates one operation against the database and the operations before
    /// it in the same batch, and adds it to the frame. `seen` records, for
    /// every id the batch has touched so far, whether it exists afterwards; it
    /// is only kept up to date when the batch has more than one operation.
    fn stage(
        &self,
        op: BatchOp,
        frame: &mut FrameBuilder,
        changes: &mut Vec<Change>,
        seen: &mut HashMap<String, bool>,
        track: bool,
    ) -> Result<()> {
        let exists = |id: &str, seen: &HashMap<String, bool>| match seen.get(id) {
            Some(&exists) => exists,
            None => self.index.contains_key(id),
        };
        match op {
            BatchOp::Insert { id, doc } => {
                self.validate_id(&id)?;
                if exists(&id, seen) {
                    return Err(DbError::AlreadyExists(id));
                }
                let data = serialize(&doc)?;
                self.validate_document_size(&data)?;
                let offset = frame.push_put(&id, &data)?;
                if track {
                    seen.insert(id.clone(), true);
                }
                changes.push(Change {
                    key: id,
                    put: Some((offset, data.len() as u32)),
                });
            }
            BatchOp::Update(doc) => {
                let id = document_id(&doc)?.ok_or(DbError::InvalidCommand)?;
                self.validate_id(&id)?;
                if !exists(&id, seen) {
                    return Err(DbError::NotFound(id));
                }
                let data = serialize(&doc)?;
                self.validate_document_size(&data)?;
                let offset = frame.push_put(&id, &data)?;
                changes.push(Change {
                    key: id,
                    put: Some((offset, data.len() as u32)),
                });
            }
            BatchOp::Delete(id) => {
                if !exists(&id, seen) {
                    return Err(DbError::NotFound(id));
                }
                frame.push_delete(&id)?;
                if track {
                    seen.insert(id.clone(), false);
                }
                changes.push(Change { key: id, put: None });
            }
        }
        Ok(())
    }

    /// The one write path. Validates every operation first, writes them as a
    /// single frame, and only then changes the index.
    fn commit_ops(&mut self, ops: Vec<BatchOp>) -> std::result::Result<(), CommitError> {
        if ops.is_empty() {
            return Ok(());
        }
        let track = ops.len() > 1;
        let mut seen = HashMap::new();
        let mut frame = FrameBuilder::new();
        let mut changes = Vec::with_capacity(ops.len());
        for (index, op) in ops.into_iter().enumerate() {
            let operation = op.name();
            self.stage(op, &mut frame, &mut changes, &mut seen, track)
                .map_err(|source| CommitError::Operation {
                    index,
                    operation,
                    source,
                })?;
        }

        let start = self.append(&frame.finish()).map_err(CommitError::Write)?;
        for change in changes {
            match change.put {
                Some((offset, size)) => {
                    self.index.insert(
                        change.key,
                        IndexEntry {
                            offset: start + offset as u64,
                            size,
                        },
                    );
                }
                None => {
                    self.index.remove(&change.key);
                }
            }
        }
        Ok(())
    }

    /// Commits a batch of inserts, updates and deletes as one frame: after a
    /// crash either all of its operations are in the database or none.
    ///
    /// The whole batch is validated first, against the database and the
    /// batch's own earlier operations. If any operation is invalid the error
    /// names it, nothing is written and the database is unchanged. An empty
    /// batch writes nothing.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum_core::{Database, WriteBatch};
    ///
    /// # fn main() -> segmentum_core::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let mut db = Database::open(dir.path().join("shop.sdb"))?;
    ///
    /// let mut batch = WriteBatch::new();
    /// let bolt = batch.insert(doc! { "item": "bolt", "stock": 100 })?;
    /// batch.insert(doc! { "_id": "nut", "stock": 40 })?;
    /// db.commit(batch)?;
    ///
    /// // Both changes are written in one frame: after a crash, both or neither.
    /// let mut batch = WriteBatch::new();
    /// batch.update(doc! { "_id": &bolt, "item": "bolt", "stock": 90 }).delete("nut");
    /// db.commit(batch)?;
    /// assert_eq!(db.count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn commit(&mut self, batch: WriteBatch) -> Result<()> {
        self.commit_ops(batch.ops).map_err(CommitError::into_batch)
    }

    /// Inserts a new document. If `_id` is missing, generates an ObjectId and returns its hex string.
    pub fn insert(&mut self, doc: Document) -> Result<String> {
        let mut batch = WriteBatch::new();
        let id = batch.insert(doc)?;
        self.commit_ops(batch.ops)
            .map_err(CommitError::into_single)?;
        log::info!("Inserted doc with id {}", id);
        Ok(id)
    }

    /// Updates an existing document (append-only). The provided document must have the same `_id`.
    pub fn update(&mut self, doc: Document) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.update(doc);
        self.commit_ops(batch.ops).map_err(CommitError::into_single)
    }

    /// Finds a document by `_id`. The record's checksum is verified on every
    /// read, so damaged data is reported instead of returned.
    pub fn find(&mut self, id: &str) -> Result<Option<Document>> {
        let Some(entry) = self.index.get(id) else {
            return Ok(None);
        };
        let mut buf = vec![0u8; put_op_len(id.len(), entry.size as usize)];
        self.file.seek(SeekFrom::Start(entry.offset))?;
        self.file.read_exact(&mut buf)?;
        let doc = check_put_op(&buf, id, entry.size as usize).map_err(|reason| {
            DbError::CorruptedData {
                offset: entry.offset,
                reason: format!("{reason} (document '{id}')"),
            }
        })?;
        Ok(Some(Document::from_reader(doc)?))
    }

    /// Deletes a document by `_id`. Physical bytes remain until compaction.
    pub fn delete(&mut self, id: &str) -> Result<bool> {
        if !self.index.contains_key(id) {
            return Ok(false);
        }
        self.commit_ops(vec![BatchOp::Delete(id.to_string())])
            .map_err(CommitError::into_single)?;
        log::info!("Deleted doc with id {}", id);
        Ok(true)
    }

    /// Returns the total count of documents in the database.
    pub fn count(&self) -> usize {
        self.index.len()
    }

    /// Returns database statistics including fragmentation info.
    pub fn info(&mut self) -> Result<DbInfo> {
        let file_size = self.file.metadata()?.len();
        let doc_count = self.index.len();

        // Estimated size after compaction: the header, the live documents
        // (key, length, checksum and BSON each) and the framing of the
        // frames compaction would write. A frame that compaction closes early
        // because of the byte limit (large documents) adds FRAME_OVERHEAD
        // bytes that this estimate leaves out.
        let frames = doc_count.div_ceil(COMPACT_BATCH_OPS);
        let estimated_size: u64 = HEADER_SIZE as u64
            + (frames * FRAME_OVERHEAD) as u64
            + self
                .index
                .iter()
                .map(|(id, entry)| put_op_len(id.len(), entry.size as usize) as u64)
                .sum::<u64>();

        // Calculate fragmentation percentage
        let fragmentation = if file_size > 0 {
            ((file_size as f64 - estimated_size as f64) / file_size as f64 * 100.0).max(0.0)
        } else {
            0.0
        };

        Ok(DbInfo {
            format_version: FORMAT_VERSION,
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

    /// Walks the whole file and checks the header and every checksum, without
    /// changing anything. A problem is reported in the result, not as an
    /// error; `Err` means the file could not be read.
    ///
    /// Damage is classified by the rule `open` applies: bad data with nothing
    /// valid behind it is a torn tail, bad data followed by a valid frame is
    /// corruption of committed data. Checking stops at the first problem.
    pub fn verify(&mut self) -> Result<VerifyReport> {
        verify_handle(&self.file)
    }

    /// Verifies the database file at `path` the way [`Database::verify`]
    /// does, without opening it as a database: nothing is repaired or cut
    /// off, so a file that `open` refuses can still be inspected. The file is
    /// locked for reading, so this fails if another handle has it open for
    /// writing.
    pub fn verify_file<P: AsRef<Path>>(path: P) -> Result<VerifyReport> {
        let file = OpenOptions::new().read(true).open(path)?;
        file.try_lock_shared().map_err(|e| match e {
            TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "database file is already open for writing in another process or handle",
            ),
            TryLockError::Error(e) => e,
        })?;
        verify_handle(&file)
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

        let swapped = self.write_compacted(&compact_path).and_then(|built| {
            rename(&compact_path, &self.path)?;
            sync_parent_dir(&self.path)?;
            Ok(built)
        });
        let (new_file, new_index) = match swapped {
            Ok(built) => built,
            Err(e) => {
                let _ = remove_file(&compact_path);
                return Err(e);
            }
        };

        self.file = new_file;
        self.index = new_index;
        log::info!("Compaction finished.");
        Ok(())
    }

    /// Writes a complete, synced and locked copy of the live documents to
    /// `compact_path` and returns it with its index. The database file itself
    /// is not touched, so a failure or a crash at any point leaves it intact.
    fn write_compacted(&self, compact_path: &Path) -> Result<(File, Index)> {
        let new_file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(compact_path)?;

        // Copy live records in file order so the source is read sequentially.
        let mut live: Vec<(&String, &IndexEntry)> = self.index.iter().collect();
        live.sort_unstable_by_key(|(_, entry)| entry.offset);

        let mut src = BufReader::with_capacity(COMPACT_BUF, &self.file);
        src.seek(SeekFrom::Start(0))?;
        let mut src_pos = 0u64;
        let mut out = BufWriter::with_capacity(COMPACT_BUF, &new_file);
        out.write_all(&encode_header())?;
        let mut out_pos = HEADER_SIZE as u64;
        let mut new_index: Index = Index::new();

        let mut op = Vec::new();
        let mut frame = FrameBuilder::new();
        // Documents of the frame being built: key, offset in the frame, size.
        let mut pending: Vec<(&String, usize, u32)> = Vec::new();
        for (id, entry) in live {
            let op_len = put_op_len(id.len(), entry.size as usize);
            src.seek_relative(entry.offset as i64 - src_pos as i64)?;
            op.resize(op_len, 0);
            src.read_exact(&mut op)?;
            src_pos = entry.offset + op_len as u64;
            // Never copy a record that does not verify: re-framing it would
            // give damaged data a fresh, valid checksum.
            check_put_op(&op, id, entry.size as usize).map_err(|reason| {
                DbError::CorruptedData {
                    offset: entry.offset,
                    reason: format!(
                        "{reason} (document '{id}'); compaction stopped and the database file was not changed"
                    ),
                }
            })?;

            let full = frame.operation_count() >= COMPACT_BATCH_OPS
                || (frame.operation_count() > 0
                    && frame.payload_len() + op_len > COMPACT_BATCH_BYTES);
            if full {
                let full_frame = std::mem::replace(&mut frame, FrameBuilder::new());
                write_frame(
                    full_frame,
                    &mut pending,
                    &mut out,
                    &mut new_index,
                    &mut out_pos,
                )?;
            }
            let offset = frame.push_encoded(&op)?;
            pending.push((id, offset, entry.size));
        }
        if frame.operation_count() > 0 {
            write_frame(frame, &mut pending, &mut out, &mut new_index, &mut out_pos)?;
        }
        out.flush()?;
        drop(out);
        drop(src);

        // The new file's contents must be on disk before the rename makes it
        // the database, and the rename itself must survive a crash.
        new_file.sync_all()?;
        new_file.lock()?;
        Ok((new_file, new_index))
    }

    /// Validates document ID against constraints.
    fn validate_id(&self, id: &str) -> Result<()> {
        if id.is_empty() {
            return Err(DbError::EmptyId);
        }

        if id.len() > MAX_ID_LENGTH {
            return Err(DbError::IdTooLong {
                id: if id.len() > 50 {
                    format!("{}...", &id[..id.floor_char_boundary(50)])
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

/// Walks the file behind `file` and builds a [`VerifyReport`].
fn verify_handle(file: &File) -> Result<VerifyReport> {
    let mut file = file;
    let file_len = file.metadata()?.len();
    let mut report = VerifyReport {
        format_version: 0,
        file_size_bytes: file_len,
        frames: 0,
        operations: 0,
        puts: 0,
        deletes: 0,
        verified_bytes: 0,
        problem: None,
    };
    let header_problem = |reason: String| VerifyProblem {
        offset: 0,
        kind: ProblemKind::Corruption,
        reason,
    };

    if file_len < HEADER_SIZE as u64 {
        report.problem = Some(header_problem("file is shorter than the header".into()));
        return Ok(report);
    }
    let mut header = [0u8; HEADER_SIZE];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    if let Err(e) = check_header(&header) {
        report.problem = Some(header_problem(e.to_string()));
        return Ok(report);
    }
    report.format_version = FORMAT_VERSION;

    let walk = walk_frames(file, file_len, |_, frame| {
        report.frames += 1;
        for op in frame.ops() {
            report.operations += 1;
            match op.kind {
                OpKind::Put => report.puts += 1,
                OpKind::Delete => report.deletes += 1,
            }
        }
    })?;
    report.verified_bytes = walk.valid_end;
    if let Some(reason) = walk.failure {
        let (kind, reason) = match find_frame_after(file, walk.valid_end + 1, file_len)? {
            Some(next) => (
                ProblemKind::Corruption,
                format!("{reason}; a valid frame follows at offset {next}"),
            ),
            None => (
                ProblemKind::TornTail,
                format!(
                    "{reason}; {} bytes at the end of the file do not verify",
                    file_len - walk.valid_end
                ),
            ),
        };
        report.problem = Some(VerifyProblem {
            offset: walk.valid_end,
            kind,
            reason,
        });
    }
    Ok(report)
}

/// Writes a finished compaction frame and indexes the documents it holds.
fn write_frame(
    frame: FrameBuilder,
    pending: &mut Vec<(&String, usize, u32)>,
    out: &mut impl Write,
    index: &mut Index,
    out_pos: &mut u64,
) -> Result<()> {
    let bytes = frame.finish();
    out.write_all(&bytes)?;
    for (id, offset, size) in pending.drain(..) {
        index.insert(
            id.clone(),
            IndexEntry {
                offset: *out_pos + offset as u64,
                size,
            },
        );
    }
    *out_pos += bytes.len() as u64;
    Ok(())
}

/// Serializes a document to BSON bytes.
fn serialize(doc: &Document) -> Result<Vec<u8>> {
    doc.to_vec()
        .map_err(|e| DbError::InvalidDocument(e.to_string()))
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
        assert_eq!(info.file_size_bytes, HEADER_SIZE as u64);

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
        assert_eq!(post_info.file_size_bytes, HEADER_SIZE as u64);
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

        // Only the per-frame bytes that compaction would merge are reclaimable
        let info = db.info()?;
        assert!(info.fragmentation_percent < 20.0);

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

        // 255 bytes should work
        db.insert(doc! { "_id": &id_255, "value": 1 })?;
        assert!(db.find(&id_255)?.is_some());

        // 256 bytes should work (exactly at limit)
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
