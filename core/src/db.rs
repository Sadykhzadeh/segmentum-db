use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError, remove_file};
use std::io::{BufReader, BufWriter, Read, Write};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, mpsc,
};

use bson::{Bson, Document, RawDocumentBuf};

use crate::batch::{BatchOp, WriteBatch};
use crate::decode;
use crate::error::{DbError, Result};
use crate::fileio::{At, read_exact_at};
use crate::format::{
    FORMAT_VERSION, FRAME_HEADER_SIZE, FRAME_OVERHEAD, Frame, FrameBuilder, HEADER_SIZE,
    MIN_FRAME_SIZE, OpKind, SIGNATURE, check_header, check_put_op, declared_frame_len,
    encode_header, header_id, is_interrupted_creation, new_database_id, put_op_len,
};
use crate::index::{Index, IndexEntry, document_id};
use crate::io::Io;
use crate::secondary::{self, IndexInfo, IndexSpec, Keys, Overlay, Secondary};
use crate::snapshot::{self, Snapshot, Tail};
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

/// Outcome of one sequential pass over the frames of a file.
struct Walk {
    /// End of the last frame that verified (the header size if none did).
    valid_end: u64,
    /// Why the frame at `valid_end` did not verify; `None` if the file ends
    /// cleanly after the last frame.
    failure: Option<&'static str>,
}

/// Reads the frames from `start` (the end of the header, or the end of the
/// part of the log a snapshot covers), one after another, and calls `visit`
/// with each frame that verified completely. Stops at the first frame that
/// does not.
fn walk_frames(
    file: &File,
    file_len: u64,
    start: u64,
    mut visit: impl FnMut(u64, &Frame),
) -> std::io::Result<Walk> {
    let mut reader = BufReader::with_capacity(SCAN_BUF, At::new(file, start));
    let mut pos = start;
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

/// The recovery search may read and check at most this many bytes of candidate
/// frames per byte of the range it searches. A frame header carries its own
/// checksum, so a candidate costs anything only if it passes a 32-bit check by
/// chance (never, in data nobody crafted) or on purpose; an honest file spends
/// about one frame's worth, on the frame it finds. A file built to make the
/// search quadratic runs out of budget after a few candidates instead, and is
/// refused: the safe direction, since nothing is cut.
const SEARCH_BUDGET_FACTOR: u64 = 4;

/// Result of [`find_frame_after`].
#[derive(Debug, PartialEq, Eq)]
enum Search {
    /// A frame that verifies completely starts at this offset.
    Found(u64),
    /// No offset in the range starts a frame that verifies.
    NotFound,
    /// The candidates in the range used up the budget before the search was
    /// finished: nothing can be said about the rest of the file.
    TooAmbiguous,
}

/// Looks for a frame that verifies completely anywhere in `from..file_len`
/// and returns the offset of the first one. A frame that does not verify
/// cannot be told apart from a torn write by looking at it alone; a valid
/// frame behind it can only mean damage in the middle of the file.
///
/// The time is linear in the size of the range: every offset is rejected
/// after reading its twelve header bytes unless the header checksum matches,
/// and the candidates that pass that are charged against a budget of
/// [`SEARCH_BUDGET_FACTOR`] times the range (see there).
fn find_frame_after(file: &File, from: u64, file_len: u64) -> std::io::Result<Search> {
    // Positions examined per window; each window also carries the bytes a
    // candidate header needs beyond its last position.
    const WINDOW: usize = 1 << 20;
    const LOOKAHEAD: usize = FRAME_HEADER_SIZE + 1;
    let mut budget = file_len.saturating_sub(from) * SEARCH_BUDGET_FACTOR;
    let mut window = vec![0u8; WINDOW + LOOKAHEAD];
    let mut candidate = Vec::new();
    let mut base = from;
    while base + MIN_FRAME_SIZE as u64 <= file_len {
        let want = (window.len() as u64).min(file_len - base) as usize;
        read_exact_at(file, &mut window[..want], base)?;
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
            if (total as u64) > budget {
                return Ok(Search::TooAmbiguous);
            }
            budget -= total as u64;
            candidate.resize(total, 0);
            read_exact_at(file, &mut candidate, at)?;
            if Frame::parse(&candidate).is_ok() {
                return Ok(Search::Found(at));
            }
        }
        base += positions as u64;
        if positions == 0 {
            break;
        }
    }
    Ok(Search::NotFound)
}

/// The text that says why a search gave up, shared by `open` and `verify`.
fn ambiguous_reason(reason: &str) -> String {
    format!(
        "{reason}; the data after it holds too many plausible frame headers to prove that no committed frame follows, so it is treated as damage in the middle of the file and not cut"
    )
}

/// What `open` did to the end of a file whose last bytes did not verify. See
/// [`Database::recovery`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recovery {
    /// Offset the file was cut at: the end of the last frame that verified.
    pub offset: u64,
    /// Number of bytes removed.
    pub bytes_cut: u64,
    /// True if every removed byte was zero. Nothing was saved in that case.
    pub all_zero: bool,
    /// The file the removed bytes were saved to, `None` if they were all zero,
    /// and always `None` for a database opened read-only, which removes and
    /// saves nothing (`bytes_cut` is then the number of bytes ignored).
    pub sidecar: Option<PathBuf>,
}

/// The file beside a database file whose name is that of the database file with
/// `suffix` appended.
fn side_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    db_path.with_file_name(name)
}

/// The sidecar of a database file: its name with `.torn` appended.
fn sidecar_path(db_path: &Path) -> PathBuf {
    side_path(db_path, ".torn")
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
/// one, and makes the copy durable. A copy that cannot be finished is removed.
fn save_range(io: &Io, file: &File, from: u64, to: u64, target: &Path) -> std::io::Result<()> {
    let copy = io.create_like(file, target, true)?;
    let saved = (|| {
        let mut out = BufWriter::with_capacity(SCAN_BUF, io.writer(&copy));
        let copied = std::io::copy(&mut At::new(file, from).take(to - from), &mut out)?;
        out.flush()?;
        if copied != to - from {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        io.sync_all(&copy)?;
        io.sync_dir(target)
    })();
    if saved.is_err() {
        let _ = remove_file(target);
    }
    saved
}

/// Database statistics information.
#[derive(Debug, Clone)]
#[non_exhaustive]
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
#[non_exhaustive]
pub enum ProblemKind {
    /// Data that did not verify runs to the end of the file and nothing valid
    /// follows it: what an interrupted write leaves behind. `open` would cut
    /// the file at the reported offset (at offset 0, where the file is only
    /// an unfinished header, it writes the header again).
    TornTail,
    /// A valid frame follows the bad data (or the header is bad): damage to
    /// committed data. `open` refuses such a file.
    Corruption,
    /// The log verified, but the file of index definitions beside it is damaged,
    /// or defines an index that cannot be built from the documents (a unique
    /// one that two of them break). `open` refuses the database for that, and
    /// opens it without indexes if the file is removed. The offset is 0.
    IndexDefinitions,
}

/// The first place where a file stopped verifying.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifyProblem {
    /// Offset of the first byte that is not part of a verified frame.
    pub offset: u64,
    /// Whether the damage looks like an interrupted write or like corruption.
    pub kind: ProblemKind,
    /// What failed to verify, in words.
    pub reason: String,
}

/// Result of [`Database::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifyReport {
    /// Format version of the file; 0 if the header did not verify.
    pub format_version: u32,
    /// The database id in the header; `None` if the header did not verify.
    pub database_id: Option<u64>,
    /// What the snapshot file next to the database says about the log: whether
    /// there is one, and whether it agrees with what verification found. A
    /// snapshot that disagrees is not corruption of the data (see
    /// [`SnapshotStatus::Disagrees`]), so it does not make
    /// [`VerifyReport::is_clean`] false.
    pub snapshot: SnapshotStatus,
    /// File size in bytes.
    pub file_size_bytes: u64,
    /// Frames that verified.
    pub frames: u64,
    /// Operations in those frames (`puts` + `deletes`).
    pub operations: u64,
    /// Inserts and updates among those operations.
    pub puts: u64,
    /// Deletions among those operations.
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

/// One change of a commit, as the change feed reports it: see
/// [`Database::subscribe`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Changed {
    /// A document was stored under this id (an insert, an update or a put).
    Put(String),
    /// The document with this id was deleted.
    Deleted(String),
}

/// An index change that is applied once its frame is on disk.
struct Change {
    key: String,
    /// Offset from the frame start and document size of a put; `None` for a delete.
    put: Option<(usize, u32)>,
    /// The key of the document in each secondary index.
    keys: Keys,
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

/// The open handles of one database file.
///
/// `write` does every write, always at an explicit offset, never through the
/// cursor, and the fsync that follows it. Reads go through `readers`, a small
/// pool of further handles to the same file, and a thread always uses the same
/// one (see [`Files::reader`]). The reason is Windows: a synchronous handle
/// serves one request at a time, so any number of threads reading through one
/// handle are served one after the other (measured: 175K reads per second with
/// one reader, 99K with eight), and a read through a handle that is busy
/// flushing waits for the flush. With a handle each, readers do not wait for
/// one another or for the writer's flush. This is only possible because the
/// single-process lock is not on the data file but on a separate lock file
/// (`lock`): Windows enforces a lock on a file against every other handle,
/// including those of the same process, and so would forbid the extra
/// handles. On Unix, where a lock is only a note to those who ask, `write` holds
/// one as well (see [`lock_data_file`]).
///
/// The handles belong to one file. Compaction builds a new file with its own
/// set and swaps it in; a reader that took the old `Arc<Files>` keeps reading
/// the old file through the old handles. All of them hold the lock (shared
/// through the `Arc`), so the lock lasts as long as anything can still read.
struct Files {
    write: File,
    readers: Vec<File>,
    /// The database id in this file's header (see [FORMAT.md](https://github.com/Sadykhzadeh/segmentum-db/blob/master/FORMAT.md)).
    id: u64,
    /// The lock file, locked exclusively (shared for a read-only database, which
    /// has none if the directory does not let it create one): see
    /// [`acquire_lock`] and [`acquire_shared_lock`].
    _lock: Option<Arc<File>>,
}

impl Files {
    /// The handle this thread reads through. Threads are numbered in the order
    /// in which they first read, and number `n` uses handle `n % pool size`,
    /// so up to as many threads as there are handles never share one.
    fn reader(&self) -> &File {
        thread_local! {
            static SLOT: usize = {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                NEXT.fetch_add(1, Ordering::Relaxed)
            };
        }
        &self.readers[SLOT.with(|slot| *slot) % self.readers.len()]
    }
}

/// How many read handles a file gets: the parallelism of the machine, between
/// 2 and 16. More handles than threads that can run at once buy nothing.
fn reader_pool_size() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(2, 16)
}

/// The file a symbolic link points to, so that the lock file, the sidecar
/// files and the file a compaction replaces are those of the real file and not
/// of the link; any other path, and a link that cannot be resolved, as it is.
/// A link to a file that does not exist yet is followed too: opening it creates
/// that file, which another opener can then name directly.
fn resolve_link(path: &Path) -> PathBuf {
    /// As many links as Linux follows before it gives up on a path.
    const MAX_LINKS: usize = 40;
    let is_link = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    };
    if !is_link(path) {
        return path.to_path_buf();
    }
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut target = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let Ok(next) = std::fs::read_link(&target) else {
            break;
        };
        // A relative target counts from the directory of its link.
        target = target.parent().unwrap_or(Path::new("")).join(next);
        if !is_link(&target) {
            return target;
        }
    }
    path.to_path_buf()
}

/// The lock file of a database file: its name with `.lock` appended.
fn lock_path(db_path: &Path) -> PathBuf {
    side_path(db_path, ".lock")
}

/// Refuses a path that cannot name a database file, before anything is created
/// for it: opening a directory fails anyway, but on Windows only as "access is
/// denied", and only after the lock file has been created beside it; and the
/// lock file of an empty path would be a file called `.lock`.
fn check_is_file_name(path: &Path, what: &str) -> std::io::Result<()> {
    if path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("{what} is a directory"),
        ));
    }
    let Some(name) = path.file_name() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{what} has no file name"),
        ));
    };
    // `file_name` looks past a trailing separator, and a `.` after one, so the
    // files beside the database would be made and replaced before the file
    // itself failed.
    let bytes = path.as_os_str().as_encoded_bytes();
    if !bytes.ends_with(name.as_encoded_bytes()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{what} ends with a path separator or `/.`"),
        ));
    }
    Ok(())
}

/// The database that `path` is a side file of, going by its name (`a.sdb` for
/// `a.sdb.lock`, `a.sdb.index.tmp` and the other names the library appends to)
/// and by there being a database file of that name beside it. Whatever is
/// written there is taken for the side file, or written over by the next one.
/// Case is ignored, as some file systems do.
fn side_file_of(path: &Path) -> Option<PathBuf> {
    let has_extension = |path: &Path, names: &[&str]| {
        path.extension()
            .is_some_and(|ext| names.iter().any(|name| ext.eq_ignore_ascii_case(name)))
    };
    let mut side = path.to_path_buf();
    if has_extension(&side, &["tmp"]) {
        side.set_extension("");
        if !has_extension(&side, &["index", "secondary"]) {
            return None;
        }
    }
    const NAMES: [&str; 6] = ["lock", "index", "secondary", "compact", "torn", "partial"];
    if !has_extension(&side, &NAMES) {
        return None;
    }
    side.set_extension("");
    let mut signature = [0u8; SIGNATURE.len()];
    let file = File::open(&side).ok()?;
    read_exact_at(&file, &mut signature, 0).ok()?;
    (signature == SIGNATURE).then_some(side)
}

/// Removes the temporary files of a process that ended while it wrote them, the
/// largest of which can be as large as the database. The caller holds the
/// exclusive lock, so nobody is writing them, and has the database open, so
/// they hold nothing that it does not. One that cannot be removed is in
/// nobody's way. A file with a lock file of its own is no leftover: somebody
/// opened a database of that name, or made a backup there.
fn remove_leftovers(io: &Io, db_path: &Path) {
    let leftovers = [
        side_path(db_path, ".compact"),
        snapshot::temp_path_of(db_path),
        secondary::temp_path_of(db_path),
    ];
    for path in &leftovers {
        if !path.is_file() || lock_path(path).exists() {
            continue;
        }
        match io.remove(path) {
            Ok(()) => log::info!("Removed {}, left by a crash.", path.display()),
            Err(e) => log::warn!("Could not remove {}: {e}", path.display()),
        }
    }
}

/// The error for a path that [`side_file_of`] gives a database for.
fn side_file_error(path: &Path, owner: &Path) -> DbError {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "{} is the name of a file that the database {} keeps beside it",
            path.display(),
            owner.display()
        ),
    )
    .into()
}

/// Takes the single-process lock: an exclusive lock on `<name>.lock`, which is
/// created if it does not exist and never deleted (deleting it would race with
/// another process that has just opened it). Fails with `WouldBlock` if the lock
/// is held, in this process or in another. The data file has a lock of its own,
/// see [`lock_data_file`].
///
/// Nothing is written to the lock file, so one that may only be read is locked
/// as well: it may belong to another user who opened the database first.
fn acquire_lock(db_path: &Path) -> std::io::Result<Arc<File>> {
    let path = lock_path(db_path);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .or_else(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => File::open(&path).map_err(|_| e),
            _ => Err(e),
        })?;
    lock.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "database file is already open in another process or handle",
        ),
        TryLockError::Error(e) => e,
    })?;
    Ok(Arc::new(lock))
}

/// Takes a shared lock on `<name>.lock` for a read-only database: any number of
/// these coexist, and none with the exclusive lock of a writer, in either
/// order. A lock file that is missing is created, as a writer would, because
/// a reader without one could not keep a writer out; if it cannot be created
/// (a directory without write permission), the database is read without a
/// lock, which is `None`.
fn acquire_shared_lock(db_path: &Path) -> std::io::Result<Option<Arc<File>>> {
    let path = lock_path(db_path);
    let lock = match OpenOptions::new().read(true).open(&path) {
        Ok(lock) => lock,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
            {
                Ok(lock) => lock,
                Err(_) => return Ok(None),
            }
        }
        Err(e) => return Err(e),
    };
    lock.try_lock_shared().map_err(|e| match e {
        TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "database file is already open for writing in another process or handle",
        ),
        TryLockError::Error(e) => e,
    })?;
    Ok(Some(Arc::new(lock)))
}

/// Takes a second lock, on the data file itself: shared for a read-only
/// database, exclusive for a writer. The lock file goes by the name of the
/// database, so it does not keep out an opener that reaches the same file by
/// another name, a hard link, or one that made a new lock file because the old
/// one was deleted; this lock does. It lasts as long as the handle.
///
/// Only a lock that is held by somebody else is an error: where the file system
/// has no locks for this file, the lock file is what there is.
#[cfg(unix)]
fn lock_data_file(file: &File, shared: bool) -> std::io::Result<()> {
    let locked = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match locked {
        Err(TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "database file is already open in another process or handle, by another name",
        )),
        _ => Ok(()),
    }
}

/// A lock on the data file would keep out this process's own read handles.
#[cfg(not(unix))]
fn lock_data_file(_file: &File, _shared: bool) -> std::io::Result<()> {
    Ok(())
}

/// Opens the read handles of the file at `path`, whose other handle, `locked`,
/// may have the lock of [`lock_data_file`]. On some file systems (an SMB share
/// mounted by Linux) that lock is not a note but keeps every other handle from
/// reading; it is given up there, and the lock file is what there is.
fn open_readers(path: &Path, locked: &File) -> std::io::Result<Vec<File>> {
    let readers = (0..reader_pool_size())
        .map(|_| OpenOptions::new().read(true).open(path))
        .collect::<std::io::Result<Vec<File>>>()?;
    if cfg!(unix) && read_exact_at(&readers[0], &mut [0], 0).is_err() {
        locked.unlock()?;
    }
    Ok(readers)
}

/// What only the one writer touches, behind the writer mutex.
struct Writer {
    files: Arc<Files>,
    /// Where the next frame goes: the end of the last durable frame.
    end: u64,
    /// How far the file has been extended with zeros, at least `end`: see
    /// [`Database::preallocate`].
    allocated: u64,
    /// The length of the log from which the file is extended again after an
    /// attempt that failed.
    extend_from: u64,
}

/// What readers look at, behind the read-state lock.
struct State {
    index: Index,
    /// The file `index` points into. A reader that has cloned this keeps the
    /// file it saw readable even if compaction replaces it.
    files: Arc<Files>,
    /// Length of the committed part of the file.
    len: u64,
    /// Encoded size of the live puts, kept up to date so that `info` does not
    /// have to walk the index while holding the lock.
    live_bytes: u64,
    /// The last frame of the committed part of the log (or the header), which
    /// is what a snapshot of this state is tied to.
    tail: Tail,
    /// The secondary indexes, which a commit changes together with `index`.
    secondary: Secondary,
}

impl State {
    fn new(index: Index, files: Arc<Files>, len: u64, tail: Tail) -> Self {
        let live_bytes = index
            .iter()
            .map(|(id, entry)| put_op_len(id.len(), entry.size as usize) as u64)
            .sum();
        State {
            index,
            files,
            len,
            live_bytes,
            tail,
            secondary: Secondary::default(),
        }
    }

    fn put(&mut self, key: String, entry: IndexEntry) {
        let key_len = key.len();
        self.live_bytes += put_op_len(key_len, entry.size as usize) as u64;
        if let Some(old) = self.index.insert(key, entry) {
            self.live_bytes -= put_op_len(key_len, old.size as usize) as u64;
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.index.remove(key) {
            self.live_bytes -= put_op_len(key.len(), old.size as usize) as u64;
        }
    }
}

/// Cuts the file back to `to` when dropped while armed, so that a frame whose
/// write or sync failed, or that was interrupted by a panic, never stays in
/// the file. If the cut fails the database stops accepting writes: the end of
/// the file is then not where the writer thinks it is.
struct CutBack<'a> {
    io: &'a Io,
    file: &'a File,
    to: u64,
    stopped: &'a OnceLock<String>,
    armed: bool,
}

impl Drop for CutBack<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(e) = self.io.set_len(self.file, self.to)
        {
            let _ = self.stopped.set(format!(
                "a frame that failed could not be cut off the end of the file: {e}"
            ));
        }
    }
}

/// Hooks that let the tests stop a writer at a chosen point.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Hooks {
    /// Called with the writer mutex held, after a frame is written and before
    /// it is synced.
    pub(crate) before_sync: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Called by a checkpoint after it has copied the index and released the
    /// read lock, before it writes anything.
    pub(crate) after_snapshot_copy: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// A log-structured document database that can be shared between threads.
///
/// Every method takes `&self`, and `Database` is `Send + Sync`, so an
/// `Arc<Database>` can be used from many threads: any number of them read
/// while one writes. See the [guide](https://github.com/Sadykhzadeh/segmentum-db/blob/master/GUIDE.md#concurrency) for exactly what is guaranteed.
///
/// Inside there are two locks. A mutex lets one writer at a time append: it
/// covers validation, the write, the fsync and (for compaction) the whole
/// rebuild. A reader-writer lock guards the in-memory index and the file it
/// points into; a commit takes it for writing only for the short moment in
/// which it applies an already durable frame to the index, and readers take
/// it for reading only to look an entry up (or to copy a set of entries), then
/// read the document's bytes with positional reads outside the lock.
///
/// A panic in one thread never makes later calls panic: both locks are
/// recovered when they are poisoned. That is sound here because every change
/// made while holding either lock is all-or-nothing. Under the writer mutex
/// the end of the file moves only after a frame is durable, and a frame that
/// was written but not completed is cut back (also while unwinding); under the
/// read-state lock a commit's changes are plain inserts and removals that do
/// not panic.
pub struct Database {
    path: PathBuf,
    /// Opened with `Options::read_only`: nothing is ever written.
    read_only: bool,
    sync_on_write: AtomicBool,
    writer: Mutex<Writer>,
    state: RwLock<State>,
    recovery: Option<Recovery>,
    #[cfg(test)]
    pub(crate) hooks: Hooks,
    /// Every fallible file operation that changes a file goes through this.
    io: Io,
    /// Why the database stopped accepting writes, once it has. Set at most
    /// once and never cleared: a stopped database is dropped and reopened.
    stopped: OnceLock<String>,
    /// How open found the log: from a snapshot or by walking all of it.
    open_report: OpenReport,
    /// End of the part of the log the newest snapshot on disk covers (0 if
    /// there is none that matches the current file).
    snapshot_covered: AtomicU64,
    /// Serialises the writing of snapshots. Taken after the writer mutex when
    /// both are needed, and never while holding the read-state lock.
    checkpoint_lock: Mutex<()>,
    /// When a snapshot is written without being asked for.
    checkpoints: Mutex<Checkpoints>,
    /// Length of the newest snapshot file, 0 if none is known.
    snapshot_len: AtomicU64,
    /// There is a snapshot file that does not belong to the log open found:
    /// see [`Database::discard_unused_snapshot`].
    snapshot_unused: AtomicBool,
    /// Whether a failure to remove that snapshot has been logged, so that a
    /// commit that keeps retrying it says so once and not on every write.
    snapshot_unused_warned: AtomicBool,
    /// One automatic snapshot at a time.
    checkpoint_running: AtomicBool,
    /// Length of the log when the last automatic snapshot failed (0 if none
    /// has, or since the last compaction): the next one waits until the log
    /// has grown by the threshold again, rather than retrying, and
    /// serialising the whole index, after every commit.
    checkpoint_failed_len: AtomicU64,
    /// Set by `close`, so that dropping the value does not do it again.
    closed: AtomicBool,
    /// When to compact after a commit, if ever.
    compaction: Mutex<Option<CompactionPolicy>>,
    /// One automatic compaction at a time.
    compaction_running: AtomicBool,
    /// Length of the file when the last compaction ended (0 before the first):
    /// the next automatic one waits until the file has grown by the policy's
    /// absolute size, whatever the dead-byte estimate says.
    compacted_len: AtomicU64,
    /// Most deletions in one frame of `delete_prefix` / `delete_range`.
    delete_chunk: AtomicUsize,
    /// The receivers of the change feed; `feed_open` is true while there is
    /// at least one, so that a commit without subscribers takes no lock.
    feed: Mutex<Vec<mpsc::Sender<Vec<Changed>>>>,
    feed_open: AtomicBool,
}

/// Most deletions that `delete_prefix` and `delete_range` put in one frame. A
/// delete takes 7 bytes and the key, so a frame stays under a few hundred KB.
const DELETE_CHUNK_OPS: usize = 1000;

/// When a commit is followed by a compaction: see [`Options::auto_compaction`].
/// Build one with [`CompactionPolicy::new`] or take the [`Default`]; more
/// conditions may be added in later versions.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct CompactionPolicy {
    /// Compact when at least this share of the file (0.0 to 1.0) is dead:
    /// bytes that compaction would not write again, estimated the way
    /// [`Database::info`] does. Because a compaction also waits for the file
    /// to grow by an eighth of what the last one left, a share below about
    /// 0.11 (one ninth) acts as 0.11: with 0.05 or 0.1 the first compaction
    /// came at 11% dead in a measured run.
    pub min_dead_share: f64,
    /// ...and at least this many bytes are dead. This keeps a small file from
    /// being rewritten over and over.
    pub min_dead_bytes: u64,
}

impl CompactionPolicy {
    /// Compact when at least `min_dead_share` of the file (0.0 to 1.0) and at
    /// least `min_dead_bytes` bytes of it are dead.
    pub const fn new(min_dead_share: f64, min_dead_bytes: u64) -> Self {
        CompactionPolicy {
            min_dead_share,
            min_dead_bytes,
        }
    }
}

impl Default for CompactionPolicy {
    /// Half of the file dead, and at least 64 MiB of it. With half of the file
    /// dead, a compaction copies no more bytes than were written since the
    /// last one, so writes are slowed by a bounded factor; the floor leaves
    /// databases that fit in the page cache alone.
    fn default() -> Self {
        CompactionPolicy {
            min_dead_share: 0.5,
            min_dead_bytes: 64 * 1024 * 1024,
        }
    }
}

/// When automatic snapshots are written: see
/// [`Options::checkpoint_every_bytes`].
#[derive(Debug, Clone, Copy)]
enum Checkpoints {
    Never,
    /// Once the log has grown by this many bytes since the last one.
    Every(u64),
    /// Once it has grown by [`DEFAULT_CHECKPOINT_EVERY_BYTES`] and by as many
    /// bytes as the last one has. Without the second condition a database of
    /// many keys would write far more bytes in snapshots, each of which holds
    /// every key, than in commits; with it, about two for each byte of log at
    /// the worst, and replaying the log that no snapshot covers takes about as
    /// long as loading one.
    BySize,
}

impl Checkpoints {
    fn from_bytes(bytes: Option<u64>) -> Self {
        bytes.map_or(Checkpoints::Never, Checkpoints::Every)
    }
}

/// How much the log has to have grown since the last snapshot before an
/// automatic one is written, unless the last one is larger than this, which
/// then is how much, or [`Options::checkpoint_every_bytes`] says
/// otherwise. Chosen from measurement: replaying log costs about 9 ms per MB
/// (1.1 s for 129 MB of random-looking keys) and writing a snapshot of a
/// million keys costs 134 ms, so at 16 MiB of growth the replay a crash or a
/// kill costs at the next open is about the cost of one snapshot of a million
/// keys, and for fewer keys the snapshot is cheaper still.
pub const DEFAULT_CHECKPOINT_EVERY_BYTES: u64 = 16 * 1024 * 1024;

/// Dropping a database writes a snapshot only if at least this much of the log
/// is not covered by one: below it, walking that much log at the next open is
/// faster than writing and syncing a snapshot now. [`Database::close`] and
/// [`Database::checkpoint`] write one whatever the size.
const DROP_SNAPSHOT_MIN_BYTES: u64 = 64 * 1024;

/// How far ahead of the log a durable writer extends the file with zeros: an
/// eighth of the log, between 64 KiB and 16 MiB. A small database stays small,
/// and a commit that has to extend the file comes once per that many bytes.
fn preallocation_step(end: u64) -> u64 {
    (end / 8).clamp(64 << 10, 16 << 20)
}

/// Settings for [`Database::open_with`]. More can be added later; build one
/// with [`Options::new`] and the methods below.
///
/// ```
/// use segmentum::{Database, Options};
///
/// # fn main() -> segmentum::Result<()> {
/// # let dir = tempfile::tempdir().unwrap();
/// let options = Options::new()
///     .full_walk(true)                          // ignore the snapshot, check the whole log
///     .checkpoint_every_bytes(Some(8 << 20));   // snapshot after 8 MiB of new log
/// let db = Database::open_with(dir.path().join("shop.sdb"), options)?;
/// assert!(db.open_report().snapshot_offset.is_none());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    full_walk: bool,
    checkpoints: Checkpoints,
    auto_compaction: Option<CompactionPolicy>,
    read_only: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            full_walk: false,
            checkpoints: Checkpoints::BySize,
            auto_compaction: Some(CompactionPolicy::default()),
            read_only: false,
        }
    }
}

impl Options {
    /// The default options: use a matching snapshot, write one after every
    /// [`DEFAULT_CHECKPOINT_EVERY_BYTES`] of log (more for an index whose
    /// snapshot is larger than that), and compact automatically
    /// by the default [`CompactionPolicy`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens by walking and checking the whole log and ignoring any snapshot,
    /// which is what a database without snapshots does. The default is to use
    /// a snapshot that is present and matches the log, and to walk only the
    /// frames after it.
    #[must_use = "the options are returned, not changed in place"]
    pub fn full_walk(mut self, full_walk: bool) -> Self {
        self.full_walk = full_walk;
        self
    }

    /// Writes a snapshot automatically once the log has grown by this many
    /// bytes since the last one; `None` turns that off (snapshots are then
    /// written only by [`Database::checkpoint`], [`Database::close`], dropping
    /// the database and compaction). The default is
    /// [`DEFAULT_CHECKPOINT_EVERY_BYTES`] or the size of the last snapshot,
    /// whichever is more, so that a database of many keys does not write
    /// more in snapshots than in commits; a number given here is taken as it
    /// is. When an automatic snapshot fails
    /// (it is logged at `warn`), the next is tried once the log has grown by
    /// this much again, not after every commit.
    #[must_use = "the options are returned, not changed in place"]
    pub fn checkpoint_every_bytes(mut self, bytes: Option<u64>) -> Self {
        self.checkpoints = Checkpoints::from_bytes(bytes);
        self
    }

    /// Compacts automatically after a commit when the file is mostly dead
    /// bytes, by the given policy; `None` turns it off. The default is
    /// [`CompactionPolicy::default`]. The compaction runs in the committing
    /// thread, as if it had called [`Database::compact`]: readers go on,
    /// other writers wait for it. After one, the next automatic one waits until
    /// the file has grown by the policy's `min_dead_bytes` and by an eighth of
    /// its size after that compaction, whichever is more, so no policy can
    /// make the database compact over and over: compactions copy at most about
    /// nine bytes for each byte committed. A delete adds only a few bytes to the file, so
    /// after deleting most of a database call [`Database::compact`] yourself.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{CompactionPolicy, Database, Options, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let policy = CompactionPolicy::new(0.5, 4096);
    /// let db = Database::open_with(
    ///     dir.path().join("state.sdb"),
    ///     Options::new().auto_compaction(Some(policy)),
    /// )?;
    /// db.insert(doc! { "_id": "counter", "n": 0 })?;
    /// let id = db.database_id();
    /// for n in 1..200 {
    ///     // Each update leaves the old version behind; after enough of them
    ///     // the file is mostly dead bytes and a commit compacts it.
    ///     db.update(doc! { "_id": "counter", "n": n })?;
    /// }
    /// assert_ne!(db.database_id(), id); // a compacted file is a new file
    /// assert!(db.info()?.file_size_bytes < 8192);
    /// db.set_auto_compaction(None); // and it can be turned off again
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "the options are returned, not changed in place"]
    pub fn auto_compaction(mut self, policy: Option<CompactionPolicy>) -> Self {
        self.auto_compaction = policy;
        self
    }

    /// Opens the database for reading only, see [`Database::open_read_only`]:
    /// a shared lock that any number of readers (in any number of processes)
    /// hold together and that keeps writers out, and nothing written to the
    /// file or beside it. The checkpoint and compaction options have no effect
    /// then. The default is `false`.
    #[must_use = "the options are returned, not changed in place"]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// How [`Database::open`] built the index. See [`Database::open_report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenReport {
    /// End of the part of the log the snapshot covered, if one was used: only
    /// the frames after it were read.
    pub snapshot_offset: Option<u64>,
    /// Number of entries the snapshot supplied.
    pub snapshot_entries: usize,
    /// Why a snapshot file that exists was not used (stale, damaged, for
    /// another file, ...); `None` if there was none or it was used.
    pub snapshot_ignored: Option<String>,
    /// Frames read and applied.
    pub frames_replayed: u64,
    /// Bytes of log read and checked.
    pub bytes_replayed: u64,
    /// Secondary indexes built from the documents at open, which read every
    /// document once (0 if the database has none).
    pub indexes_built: usize,
}

/// What [`Database::verify`] found out about the snapshot file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotStatus {
    /// There is no snapshot file.
    Absent,
    /// The snapshot is one open would use, and its entries are exactly the
    /// state of the log at the offset it covers.
    Agrees {
        /// End of the part of the log the snapshot covers.
        covered_offset: u64,
        /// Number of entries in the snapshot.
        entries: usize,
    },
    /// Open would not use the snapshot (damaged, stale, for another file, not
    /// at a frame boundary of this log, ...). That is normal after a
    /// compaction or a crash and says nothing about the data.
    Ignored {
        /// Why open would not use it.
        reason: String,
    },
    /// Open would use the snapshot, but its entries are not the state of the
    /// log at that offset. The log itself verified, so this is a snapshot
    /// that was written wrongly or altered; delete it. It is not corruption
    /// of the data.
    Disagrees {
        /// Where the snapshot and the log differ.
        reason: String,
    },
}

impl Database {
    /// Opens or creates a database file at the given path and rebuilds the
    /// in-memory index: from the snapshot next to the file if there is a
    /// matching one, and otherwise by walking the whole log. See
    /// [`Database::open_with`].
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with(path, Options::default())
    }

    /// Opens an existing database for reading only, so that any number of
    /// processes can read it together.
    ///
    /// It takes a shared lock on the lock file: any number of read-only
    /// handles coexist, in one process or many, and a writer is refused (with
    /// the `WouldBlock` error [`Database::open`] gives for a second writer)
    /// while one of them is open, as a reader is refused while a writer holds
    /// the exclusive lock. Everything else about the lock is as for
    /// [`Database::open`]: one lock file per database, created if it is
    /// missing and never deleted. If the directory does not let it create the
    /// missing lock file, the database is read without a lock, and a writer
    /// opened meanwhile is not kept out.
    ///
    /// Nothing is written to disk: no header is written, a torn tail is not
    /// cut off and no `.torn` file is made, no `.index` snapshot is written
    /// (one that is there is read), and nothing is compacted. A torn tail is
    /// ignored in memory and reported by [`Database::recovery`], with
    /// `sidecar` always `None`. The file need not be writable, nor its
    /// directory. A file that does not exist is an error and is not created,
    /// and so is one shorter than a header (a creation that was cut short):
    /// open it for writing once to finish it.
    ///
    /// What a reader sees is the file as it was at open, and it cannot change
    /// while the handle is open, because no writer can get the exclusive lock
    /// meanwhile; that is why there is no refresh. To see what a writer
    /// commits later, drop the handle and open the database again. A reader
    /// that is kept open therefore also holds writers off, so open it, read and
    /// drop it where the writers should not wait long.
    ///
    /// Reads, scans, raw reads, [`Database::info`], [`Database::verify`] and
    /// [`Database::backup`] work as on a writable database. Every method that
    /// would write ([`Database::insert`], [`Database::commit`], [`Database::delete`],
    /// [`Database::compact`], [`Database::checkpoint`], [`Database::sync`] and
    /// the others) returns [`DbError::ReadOnly`] and touches nothing.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, DbError, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("shared.sdb");
    /// let db = Database::open(&path)?;
    /// db.insert(doc! { "_id": "a", "n": 1 })?;
    /// drop(db);
    ///
    /// let first = Database::open_read_only(&path)?;
    /// let second = Database::open_read_only(&path)?; // any number at once
    /// assert_eq!(first.find("a")?, second.find("a")?);
    /// assert!(matches!(first.insert(doc! { "_id": "b" }), Err(DbError::ReadOnly)));
    /// assert!(Database::open(&path).is_err()); // a writer waits for them
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`Database::open_with`], with [`ErrorKind::WouldBlock`](std::io::ErrorKind::WouldBlock)
    /// meaning that a writer has the database open, [`ErrorKind::NotFound`](std::io::ErrorKind::NotFound)
    /// for a file that is not there, and [`DbError::NotADatabase`] for one
    /// shorter than a header.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with(path, Options::default().read_only(true))
    }

    /// Opens a database with the given [`Options`].
    ///
    /// If `<file name>.index` holds a snapshot of the index that is intact,
    /// carries this file's database id and ends exactly at the end of a frame
    /// that is in the file with the checksum the snapshot recorded, the index
    /// is loaded from it and only the frames after it are read. In every other
    /// case the snapshot is ignored without a word and the whole log is
    /// walked: a stale, torn, foreign or damaged snapshot can cost time and
    /// never changes what the database returns. It is removed by the first
    /// commit. [`Database::open_report`] says
    /// which way the index was built and why a snapshot was not used.
    ///
    /// What this changes about integrity: the part of the log a snapshot
    /// covers is not read or checked by open. Damage there is found when the
    /// damaged record is read (`find` verifies each record's checksum) and by
    /// [`Database::verify`], which always walks everything. `full_walk(true)`
    /// gives the old behaviour.
    ///
    /// # Errors
    ///
    /// - [`DbError::Io`] with [`ErrorKind::WouldBlock`](std::io::ErrorKind::WouldBlock)
    ///   if the database is already open, in this process or another, and
    ///   with [`ErrorKind::IsADirectory`](std::io::ErrorKind::IsADirectory) if
    ///   `path` is a directory, and with
    ///   [`ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput) if it
    ///   ends with a path separator, or for a new database whose name is that
    ///   of a file another one keeps beside it, `shop.sdb.lock` say (nothing
    ///   is created in any of these cases); other
    ///   [`DbError::Io`] errors if the file or its lock file cannot be created,
    ///   opened or read.
    /// - [`DbError::NotADatabase`] for a file that is not a Segmentum database,
    ///   [`DbError::UnsupportedVersion`] and [`DbError::UnsupportedFeatures`]
    ///   for one written by another version.
    /// - [`DbError::CorruptedData`] for a header that fails its checksum, or
    ///   damage in the log that a crash cannot explain (a bad frame that a
    ///   valid one follows); the file is left as it is, and
    ///   [`Database::verify_file`] reports it in full. A torn tail is not an
    ///   error: it is cut off and kept, see [`Database::recovery`].
    pub fn open_with<P: AsRef<Path>>(path: P, options: Options) -> Result<Self> {
        Self::open_through(Io::default(), path.as_ref(), options)
    }

    fn open_through(io: Io, path: &Path, options: Options) -> Result<Self> {
        let path = resolve_link(path);
        // A relative path is kept as an absolute one, so that a later change of
        // the working directory does not move the files written after open.
        let path = std::path::absolute(&path).unwrap_or(path);
        check_is_file_name(&path, "the database path")?;
        let read_only = options.read_only;
        // The lock file of a database is empty, and would become a database.
        if !read_only
            && std::fs::metadata(&path).map_or(true, |meta| meta.len() == 0)
            && let Some(owner) = side_file_of(&path)
        {
            return Err(side_file_error(&path, &owner));
        }
        let lock = if read_only {
            // Before the lock file, which is created if it is missing.
            std::fs::metadata(&path)?;
            acquire_shared_lock(&path)?
        } else {
            Some(acquire_lock(&path)?)
        };
        // A read-only database keeps a handle that cannot write in the slot of
        // the write handle, so that nothing can reach the file through it.
        let write = if read_only {
            OpenOptions::new().read(true).open(&path)?
        } else {
            io.open(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false),
                &path,
            )?
        };
        lock_data_file(&write, read_only)?;

        let Recovered {
            index,
            len,
            id,
            tail,
            recovery,
            report,
            snapshot_len,
            snapshot_stale,
        } = recover(&io, &write, &path, &options)?;
        let files = Arc::new(Files {
            readers: open_readers(&path, &write)?,
            write,
            id,
            _lock: lock,
        });
        let mut state = State::new(index, Arc::clone(&files), len, tail);
        let mut report = report;
        let defs = secondary::load_definitions(&path)?;
        if !defs.is_empty() {
            let built = build_indexes(&path, &defs, &state)?;
            report.indexes_built = built.len();
            for (name, index) in built {
                state.secondary.insert(name, index);
            }
        }
        if !read_only {
            remove_leftovers(&io, &path);
        }
        let snapshot_unused = snapshot_stale && snapshot::path_of(&path).is_file();
        // The growth rule of automatic compaction counts from what a
        // compaction would leave of the file as it is now: a file opened full
        // of dead bytes can still be compacted at once, but one opened right
        // after a compaction is not copied again for a few commits, process
        // after process.
        let compacted_len = estimated_compacted_size(state.index.len(), state.live_bytes);
        Ok(Database {
            path,
            read_only,
            sync_on_write: AtomicBool::new(true),
            writer: Mutex::new(Writer {
                files: Arc::clone(&files),
                end: len,
                allocated: len,
                extend_from: 0,
            }),
            state: RwLock::new(state),
            recovery,
            #[cfg(test)]
            hooks: Hooks::default(),
            io,
            stopped: OnceLock::new(),
            snapshot_covered: AtomicU64::new(report.snapshot_offset.unwrap_or(0)),
            open_report: report,
            checkpoint_lock: Mutex::new(()),
            checkpoints: Mutex::new(options.checkpoints),
            snapshot_len: AtomicU64::new(snapshot_len),
            snapshot_unused: AtomicBool::new(snapshot_unused),
            snapshot_unused_warned: AtomicBool::new(false),
            checkpoint_running: AtomicBool::new(false),
            checkpoint_failed_len: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            compaction: Mutex::new(options.auto_compaction),
            compaction_running: AtomicBool::new(false),
            compacted_len: AtomicU64::new(compacted_len),
            delete_chunk: AtomicUsize::new(DELETE_CHUNK_OPS),
            feed: Mutex::new(Vec::new()),
            feed_open: AtomicBool::new(false),
        })
    }

    /// How this database's index was built when it was opened.
    pub fn open_report(&self) -> &OpenReport {
        &self.open_report
    }

    /// Sets how much the log has to grow before a snapshot is written
    /// automatically; `None` turns that off. Takes effect for the commits that
    /// finish after it.
    pub fn set_checkpoint_every_bytes(&self, bytes: Option<u64>) {
        *self
            .checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Checkpoints::from_bytes(bytes);
    }

    /// Writes a snapshot of the index (`<file name>.index`) so that the next
    /// open can skip the part of the log it covers. The snapshot describes the
    /// committed state at the moment the index is copied.
    ///
    /// What it costs: the index is serialised into memory under the shared
    /// lock that readers use, so readers that are already inside it are not
    /// held up. A commit that wants to apply its changes waits for that copy
    /// (134 ms for a million random-looking keys on Windows, about 0.1 s per
    /// million keys in the benchmark), and a reader that arrives while that
    /// commit waits is held back behind it on platforms whose lock prefers a
    /// waiting writer: with a reader and a writer running, the worst `find`
    /// during a checkpoint of a million keys took 75 ms (83 ms on Linux) and
    /// the worst commit 3.9 ms (18.6 ms on Linux), see GUIDE.md. Then the
    /// log is synced, the snapshot is written to a temporary file, synced,
    /// renamed over the old snapshot and the directory is synced, all without
    /// any lock: readers and writers go on meanwhile.
    ///
    /// The file is replaced atomically: a crash or an error at any point
    /// leaves the previous snapshot or none, never a partial one that would
    /// pass validation (after a crash a stray `.index.tmp` may remain, and is
    /// removed when the database is next opened for writing). Errors are I/O
    /// errors and do not affect the database, except that a failed fsync of the
    /// log stops it like any other (see [`Database::stopped`]).
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result, SnapshotStatus};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("journal.sdb");
    /// let db = Database::open(&path)?;
    /// for i in 0..1000 {
    ///     db.insert(doc! { "_id": format!("op/{i:06}"), "kind": "step" })?;
    /// }
    /// db.checkpoint()?;
    /// db.insert(doc! { "_id": "op/001000", "kind": "step" })?;
    /// drop(db);
    ///
    /// // The next open loads the index from the snapshot and reads only the
    /// // one frame written after it.
    /// let db = Database::open(&path)?;
    /// let report = db.open_report();
    /// assert!(report.snapshot_offset.is_some());
    /// assert_eq!(report.snapshot_entries, 1000);
    /// assert_eq!(report.frames_replayed, 1);
    /// assert_eq!(db.count(), 1001);
    ///
    /// // `verify` still walks the whole log, and checks the snapshot against it.
    /// let verified = db.verify()?;
    /// assert!(verified.is_clean());
    /// assert!(matches!(verified.snapshot, SnapshotStatus::Agrees { .. }));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`DbError::WriteStopped`] if the database's writes are stopped, and
    /// [`DbError::Io`] if the snapshot cannot be written. The log is synced
    /// first, and a failure of that fsync stops the database's writes, as
    /// after a failed commit. A failure while the snapshot is written leaves
    /// the database as it was: whatever snapshot file is then in place is
    /// checked at open like any other, and costs time at worst.
    pub fn checkpoint(&self) -> Result<()> {
        self.check_writable()?;
        let _guard = self
            .checkpoint_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.write_snapshot()
    }

    /// Writes the snapshot of the current state. The caller holds the
    /// checkpoint lock.
    fn write_snapshot(&self) -> Result<()> {
        let (bytes, covered, files) = {
            let state = self.read_state();
            (
                snapshot::encode(state.files.id, state.len, state.tail, &state.index),
                state.len,
                Arc::clone(&state.files),
            )
        };
        #[cfg(test)]
        {
            let hook = self
                .hooks
                .after_snapshot_copy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        // A snapshot must never describe log that is not on the disk: after a
        // crash it would then cover frames that are gone.
        self.sync_log(&files)?;
        self.save_snapshot(&files, &bytes)?;
        self.snapshot_len
            .store(bytes.len() as u64, Ordering::Relaxed);
        self.snapshot_unused.store(false, Ordering::Relaxed);
        // Unless a compaction has replaced the file meanwhile: `covered` is then
        // a length in the old file, and the compaction has set the mark for
        // the new one. Checked and stored under the read lock, which the
        // compaction's swap needs for writing, so the swap and its own store
        // come either before the check or after this store.
        let state = self.read_state();
        if Arc::ptr_eq(&state.files, &files) {
            self.snapshot_covered.store(covered, Ordering::Relaxed);
        }
        drop(state);
        Ok(())
    }

    /// Replaces the snapshot file. One that cannot be written (a full disk, say)
    /// does not stay behind as a temporary file: it is as large as the index,
    /// and commits need the space.
    fn save_snapshot(&self, files: &Files, bytes: &[u8]) -> Result<()> {
        let target = snapshot::path_of(&self.path);
        let temp = snapshot::temp_path_of(&self.path);
        let written = (|| {
            let file = self.io.create_like(&files.write, &temp, true)?;
            self.io.write_snapshot(&file, bytes)?;
            self.io.sync_all(&file)?;
            drop(file);
            self.io.rename(&temp, &target)
        })();
        if let Err(e) = written {
            let _ = remove_file(&temp);
            return Err(e.into());
        }
        self.io.sync_dir(&target)?;
        Ok(())
    }

    /// Sets the policy for compacting automatically after a commit; `None`
    /// turns it off. See [`Options::auto_compaction`].
    pub fn set_auto_compaction(&self, policy: Option<CompactionPolicy>) {
        *self
            .compaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = policy;
    }

    /// Compacts if the policy says so. Called after a commit, outside the
    /// writer mutex; the committing thread pays for it.
    fn maybe_compact(&self) {
        let Some(policy) = *self
            .compaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return;
        };
        let (len, dead) = {
            let state = self.read_state();
            (state.len, dead_bytes(&state))
        };
        // The file must also have grown since the last compaction, by the
        // policy's floor and by an eighth of what that compaction left: a
        // compaction copies at most that plus the growth, so whatever the
        // policy (a share of 0.0 and a floor of 0 included), at most about
        // nine bytes are copied per byte committed.
        let compacted = self.compacted_len.load(Ordering::Relaxed);
        if dead < policy.min_dead_bytes
            || (dead as f64) < policy.min_dead_share * len as f64
            || len < compacted + policy.min_dead_bytes.max(compacted / 8)
            || self.compaction_running.swap(true, Ordering::Acquire)
        {
            return;
        }
        if let Err(e) = self.compact() {
            log::warn!("Automatic compaction failed: {e}");
            // Do not try again until the file has grown.
            self.compacted_len
                .store(self.read_state().len, Ordering::Relaxed);
        }
        self.compaction_running.store(false, Ordering::Release);
    }

    /// What runs after a commit, outside the writer mutex: the compaction
    /// policy, then the snapshot threshold.
    fn after_commit(&self) {
        self.maybe_compact();
        self.maybe_checkpoint();
    }

    /// Writes a snapshot if the log has grown enough since the last one.
    fn maybe_checkpoint(&self) {
        let checkpoints = *self
            .checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let every = match checkpoints {
            Checkpoints::Never => return,
            Checkpoints::Every(bytes) => bytes,
            Checkpoints::BySize => {
                DEFAULT_CHECKPOINT_EVERY_BYTES.max(self.snapshot_len.load(Ordering::Relaxed))
            }
        };
        let len = self.read_state().len;
        if len.saturating_sub(self.snapshot_covered.load(Ordering::Relaxed)) < every
            || len.saturating_sub(self.checkpoint_failed_len.load(Ordering::Relaxed)) < every
            || self.checkpoint_running.swap(true, Ordering::Acquire)
        {
            return;
        }
        if let Err(e) = self.checkpoint() {
            log::warn!("Automatic snapshot failed: {e}");
            self.checkpoint_failed_len.store(len, Ordering::Relaxed);
        }
        self.checkpoint_running.store(false, Ordering::Release);
    }

    /// Closes the database cleanly: writes a snapshot of the index (unless one
    /// that covers everything is already there), so that the next open is
    /// fast, and reports whether that worked. Dropping a database does the
    /// same on a best-effort basis and ignores failure; call this when the
    /// failure matters. Nothing else is needed for the data to be safe: every
    /// commit is durable when it returns, and with
    /// [`Database::set_sync_on_write`] off, the snapshot that `close` writes
    /// syncs the log first, so unsynced commits are on disk once it succeeds.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("state.sdb");
    /// let db = Database::open(&path)?;
    /// db.insert(doc! { "_id": "area/1", "name": "north" })?;
    /// db.close()?; // on a clean shutdown: the next open reads no frame at all
    ///
    /// let db = Database::open(&path)?;
    /// assert_eq!(db.open_report().frames_replayed, 0);
    /// # Ok(())
    /// # }
    /// ```
    pub fn close(self) -> Result<()> {
        self.closed.store(true, Ordering::Relaxed);
        if self.read_only {
            return Ok(());
        }
        self.check_writable()?;
        self.trim_preallocation();
        let _guard = self
            .checkpoint_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.snapshot_covered.load(Ordering::Relaxed) == self.read_state().len {
            return Ok(());
        }
        self.write_snapshot()
    }

    /// Writes a consistent copy of the database to `dest` while it stays open,
    /// and returns the length of the copy in bytes. The copy is a database
    /// file like any other: open it, or check it with
    /// [`Database::verify_file`].
    ///
    /// The copy holds exactly what was committed at one moment, the moment the
    /// call starts: a batch is in it whole or not at all, and commits that
    /// finish meanwhile are not in it. Readers and writers are not held up:
    /// the log is append-only, so the committed bytes of the file never change
    /// and are copied without any lock, while commits go on appending behind
    /// them and a compaction that replaces the file leaves this call reading
    /// the old one. Only the index is copied under the shared lock readers
    /// use, as for [`Database::checkpoint`], to write the copy's index snapshot.
    /// A database that has stopped accepting writes (see
    /// [`Database::stopped`]) can still be backed up. On Unix the copy and its
    /// side files have the permissions of the database file, except that their
    /// owner can always write them, and that a group which is not the group of
    /// the database file gets no more than everybody has.
    ///
    /// The side files are taken care of: the copy gets its own index snapshot,
    /// `<dest>.index`, which describes the copy exactly, so that opening it
    /// reads no frame. Do not copy the database's own `.index` (it may describe
    /// a later state of the log, and is then ignored) or any other side file.
    ///
    /// The copy is written to `<dest>.partial`, synced and renamed over `dest`,
    /// and then the snapshot the same way, so a crash or an error leaves the
    /// old `dest` (or none) or the complete new copy, never a part of one; a
    /// stray `.partial` may remain. A failure after the copy is in place
    /// leaves it with the snapshot that was there before, or none, which open
    /// checks against the copy like any snapshot and ignores if it does not
    /// describe it: that costs time at open and nothing else. While it writes,
    /// the call holds the lock of `dest` (its `.lock` file, which stays behind
    /// as for any database), so it fails with `WouldBlock` if a database is
    /// open at `dest`, this one included, instead of overwriting it.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`]: with [`ErrorKind::WouldBlock`](std::io::ErrorKind::WouldBlock)
    /// as above, with [`ErrorKind::IsADirectory`](std::io::ErrorKind::IsADirectory)
    /// if `dest` is a directory, with [`ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput)
    /// if `dest` ends with a path separator or `/.`, or is the name of a file that a
    /// database keeps beside it (the
    /// `shop.sdb.lock` or `shop.sdb.secondary` of a `shop.sdb` that is there)
    /// or this database has the name of one that the copy would have beside it,
    /// or for any failure to write, sync or rename the copy or its
    /// snapshot. The database itself is never affected by a failed backup.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("state.sdb");
    /// # let backup_path = dir.path().join("state-backup.sdb");
    /// let db = Database::open(&path)?;
    /// db.insert(doc! { "_id": "repo/1", "name": "main" })?;
    /// db.backup(&backup_path)?;
    /// db.insert(doc! { "_id": "repo/2", "name": "later" })?; // not in the copy
    ///
    /// assert!(Database::verify_file(&backup_path)?.is_clean());
    /// let copy = Database::open(&backup_path)?;
    /// assert_eq!(copy.ids(), ["repo/1"]);
    /// assert_eq!(copy.open_report().frames_replayed, 0); // from its snapshot
    /// # Ok(())
    /// # }
    /// ```
    pub fn backup<P: AsRef<Path>>(&self, dest: P) -> Result<u64> {
        let dest = &resolve_link(dest.as_ref());
        check_is_file_name(dest, "the backup destination")?;
        // Replacing the lock file of an open database would let a second writer
        // in, and replacing its index definitions would lose them.
        if let Some(owner) = side_file_of(dest) {
            return Err(side_file_error(dest, &owner));
        }
        // The other way round: this database is where one of the copy's own
        // files would be written.
        let partial = side_path(dest, ".partial");
        let written = [
            lock_path(dest),
            partial.clone(),
            snapshot::path_of(dest),
            snapshot::temp_path_of(dest),
            secondary::path_of(dest),
            secondary::temp_path_of(dest),
        ];
        if let Ok(own) = std::fs::canonicalize(&self.path)
            && written
                .iter()
                .any(|path| std::fs::canonicalize(path).is_ok_and(|path| path == own))
        {
            return Err(side_file_error(&self.path, dest));
        }
        let _lock = acquire_lock(dest).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "the backup destination is a database that is open",
                )
            } else {
                e
            }
        })?;
        let (files, len, snapshot, definitions) = {
            let state = self.read_state();
            (
                Arc::clone(&state.files),
                state.len,
                snapshot::encode(state.files.id, state.len, state.tail, &state.index),
                state.secondary.specs(),
            )
        };
        let snapshot_temp = snapshot::temp_path_of(dest);
        let result = (|| -> Result<u64> {
            let file = self.io.create_like(&files.write, &partial, false)?;
            let mut out = BufWriter::with_capacity(COMPACT_BUF, self.io.writer(&file));
            let copied = std::io::copy(&mut At::new(files.reader(), 0).take(len), &mut out)?;
            out.flush()?;
            drop(out);
            if copied != len {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            self.io.sync_all(&file)?;
            drop(file);
            // The definitions are written before anything of the old copy is
            // replaced, so that a write that fails leaves it as it was.
            if !definitions.is_empty() {
                write_definitions_temp(&self.io, &files.write, dest, &definitions, false)?;
            }
            // The copy keeps the secondary indexes of the original, and only
            // theirs: the definitions of an older backup go first, so that no
            // point leaves the new data beside them (a copy without indexes
            // opens; one with definitions its documents break does not).
            match self.io.remove(&secondary::path_of(dest)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            self.io.rename(&partial, dest)?;
            if !definitions.is_empty() {
                let target = secondary::path_of(dest);
                self.io.rename(&secondary::temp_path_of(dest), &target)?;
            }

            let file = self.io.create_like(&files.write, &snapshot_temp, false)?;
            self.io.write_snapshot(&file, &snapshot)?;
            self.io.sync_all(&file)?;
            drop(file);
            self.io.rename(&snapshot_temp, &snapshot::path_of(dest))?;
            self.io.sync_dir(dest)?;
            Ok(len)
        })();
        if result.is_err() {
            let _ = remove_file(&partial);
            let _ = remove_file(&snapshot_temp);
            let _ = remove_file(secondary::temp_path_of(dest));
        }
        result
    }

    /// Why the database no longer accepts writes, or `None` while it does.
    ///
    /// A database stops when an I/O failure leaves the end of the file in a
    /// state the writer cannot vouch for: a frame that failed to write and
    /// could not be cut off again, a failed fsync (after which the operating
    /// system may have dropped the data it could not write, so neither the
    /// frame nor any later fsync can be trusted), or a failed directory sync
    /// after compaction or after the index definitions were saved. From then on
    /// every write, [`Database::sync`] and [`Database::compact`] return
    /// [`DbError::WriteStopped`], while reads keep working on what was
    /// committed. Reopen the database to continue: recovery checks the file and
    /// cuts off whatever does not verify.
    pub fn stopped(&self) -> Option<&str> {
        self.stopped.get().map(String::as_str)
    }

    /// Whether the database was opened read-only, see [`Database::open_read_only`]:
    /// every write then returns [`DbError::ReadOnly`].
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The error every write returns once the database has stopped.
    fn check_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(DbError::ReadOnly);
        }
        match self.stopped.get() {
            Some(cause) => Err(DbError::WriteStopped {
                cause: cause.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Stops accepting writes (the first cause is kept).
    fn stop(&self, cause: String) {
        log::error!("The database stops accepting writes: {cause}");
        let _ = self.stopped.set(cause);
    }

    fn lock_writer(&self) -> MutexGuard<'_, Writer> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The random 64-bit id in the file's header. It is chosen when the file is
    /// created, stays the same while frames are appended, and is replaced by
    /// compaction: a compacted file is a different file (every offset has
    /// moved), and anything that refers to offsets of the old one, such as a
    /// side file, can tell by the id that it describes another file.
    pub fn database_id(&self) -> u64 {
        self.read_state().files.id
    }

    /// What `open` removed from the end of the file, if anything. It removes
    /// the tail of a file whose last frame does not verify (what a crash
    /// during a write leaves, which a flipped bit in the last frame cannot be
    /// told from). The removed bytes are first written to `<file name>.torn`
    /// next to the database, replacing an older one, unless they are all zero;
    /// if that fails, `open` fails, the file is not touched and no part of a copy
    /// is left. `None` for a file that needed no cut.
    pub fn recovery(&self) -> Option<&Recovery> {
        self.recovery.as_ref()
    }

    /// Chooses whether every write is flushed to stable storage before it
    /// returns (the default). Turning it off makes bulk loads much faster, but
    /// writes that the OS has not flushed yet are lost on power failure; call
    /// [`Database::sync`] to flush them explicitly. Takes effect for the
    /// commits that start after it.
    pub fn set_sync_on_write(&self, enabled: bool) {
        self.sync_on_write.store(enabled, Ordering::Relaxed);
    }

    /// Flushes all written data to stable storage.
    pub fn sync(&self) -> Result<()> {
        self.check_writable()?;
        let files = Arc::clone(&self.read_state().files);
        self.sync_log(&files)
    }

    /// Flushes the log, which matters with [`Database::set_sync_on_write`] off,
    /// and stops the database if that fails: which of the earlier commits
    /// reached the disk is unknown then.
    fn sync_log(&self, files: &Files) -> Result<()> {
        if let Err(e) = self.io.sync_data(&files.write) {
            self.stop(format!("fsync failed: {e}"));
            return Err(e.into());
        }
        Ok(())
    }

    /// Appends one frame with a single write at the end of the file, makes it
    /// durable, and returns the offset it starts at. The write is positional
    /// and never depends on the cursor. If it fails, or this thread panics
    /// before it is finished, the file is cut back so a half-written frame
    /// never sits in the middle of the log.
    ///
    /// Two failures end the database's ability to write, instead of letting
    /// the next frame go on top of an unknown end of the file:
    ///
    /// - the cut-back itself fails (see [`CutBack`]): the file may hold
    ///   garbage, or a whole frame, behind the place the writer would append
    ///   at;
    /// - the fsync fails. The frame is then in the file and maybe on the disk,
    ///   and the caller gets an error, so the outcome of the frame is unknown.
    ///   Re-checking does not settle it: after a failed fsync an operating
    ///   system may mark the pages it could not write as clean (Linux does),
    ///   so reading the frame back succeeds and a second fsync reports
    ///   success without the data being on the disk. The only sound way on is
    ///   to stop, tell the caller, and let a reopen read what is really there:
    ///   recovery keeps the frame if it verifies and cuts it if it does not.
    ///   The cut-back below is still attempted, so that in the usual case the
    ///   file does not keep a frame whose commit returned an error.
    ///
    /// A failed write whose cut-back succeeds is not a stop: the file is back
    /// at its last good end and the next commit can try again (a full disk,
    /// say, may have been cleared).
    fn append(&self, writer: &mut Writer, frame: &[u8]) -> Result<u64> {
        if self.snapshot_unused.load(Ordering::Relaxed) {
            self.discard_unused_snapshot();
        }
        let start = writer.end;
        let sync = self.sync_on_write.load(Ordering::Relaxed);
        // A frame as large as a step is bound by its bytes, not by the
        // metadata of its fsync, and is written as it is.
        if sync && (frame.len() as u64) < preallocation_step(start) {
            self.preallocate(writer, start + frame.len() as u64);
        }
        // A failed frame is cut back to `start`, zeros and all: until the frame
        // is durable, nothing past `start` counts as written.
        let allocated = std::mem::replace(&mut writer.allocated, start);
        let mut cut = CutBack {
            io: &self.io,
            file: &writer.files.write,
            to: start,
            stopped: &self.stopped,
            armed: true,
        };
        self.io.write_all_at(&writer.files.write, frame, start)?;
        #[cfg(test)]
        self.run_before_sync_hook();
        if sync && let Err(e) = self.io.sync_data(&writer.files.write) {
            self.stop(format!("fsync failed: {e}"));
            return Err(e.into());
        }
        cut.armed = false;
        writer.end = start + frame.len() as u64;
        writer.allocated = allocated.max(writer.end);
        Ok(start)
    }

    /// Removes a snapshot that does not belong to the log open found, before
    /// the log grows. A log that was put back to an earlier state (the file
    /// restored from a copy, its `.index` left where it was) carries the same
    /// id as the snapshot of the later state, and once it has grown to the
    /// length that one covers, only the last frame tells the two histories
    /// apart. Where that is the same in both, open would take the index of the
    /// other history. A snapshot written since open has replaced that file,
    /// and stays.
    ///
    /// A snapshot that open only failed to read, because of an I/O error or a
    /// permission it did not have, is not removed: it may be the snapshot of
    /// this log, and the next open reads it again. One that
    /// [`Options::full_walk`] kept open from looking at is removed, since
    /// nothing then says which history it holds.
    ///
    /// A removal that fails leaves the mark set, so that the next commit tries
    /// again: until the file is gone, an open after the log has grown back to
    /// the length it covers can still take its index. The warning is logged
    /// once, not on every commit that retries.
    fn discard_unused_snapshot(&self) {
        let _guard = self
            .checkpoint_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.snapshot_unused.load(Ordering::Relaxed) {
            return;
        }
        let path = snapshot::path_of(&self.path);
        let gone = self
            .io
            .remove(&path)
            .or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            })
            .and_then(|()| self.io.sync_dir(&path));
        match gone {
            Ok(()) => self.snapshot_unused.store(false, Ordering::Relaxed),
            Err(e) => {
                if !self.snapshot_unused_warned.swap(true, Ordering::Relaxed) {
                    log::warn!("Could not remove the outdated {}: {e}", path.display());
                }
            }
        }
    }

    /// Makes sure the file is written, with zeros, up to at least `need`, a
    /// step ahead of it. A frame then overwrites bytes that already exist, and
    /// its fsync has the data to flush and not also the file's new size and
    /// blocks: on ext4 that is the difference between about 1 ms and 6 ms a
    /// commit. The extension is a plain write of zeros (not `set_len` or
    /// `fallocate`, which leave blocks the first real write must still
    /// convert) and is synced with the frame that needed it.
    ///
    /// It is best effort: if it fails (a full disk, say), the zeros that did
    /// fit are given back, since the frame may need the space they took, and
    /// the frame is written as it would have been without them. The next
    /// attempt comes once the log has grown by a step, not with every commit
    /// on a disk that stays full. Zeros past the end of the
    /// log are what a torn tail of zeros is: open cuts them off, and
    /// [`Database::close`] and dropping the database cut them first. A failed
    /// frame is cut back with the zeros after it.
    fn preallocate(&self, writer: &mut Writer, need: u64) {
        if need <= writer.allocated || writer.end < writer.extend_from {
            return;
        }
        // Zeros only past the frame, which writes its own bytes.
        let from = writer.allocated.max(need);
        let to = need + preallocation_step(writer.end);
        let zeros = vec![0u8; (to - from) as usize];
        let file = &writer.files.write;
        if self.io.preallocate(file, &zeros, from).is_ok() {
            writer.allocated = to;
            return;
        }
        writer.extend_from = to;
        if self.io.set_len(file, writer.allocated).is_err() {
            // They are still there, for a later trim to cut.
            writer.allocated = to;
        }
    }

    /// Cuts the zeros that [`Database::preallocate`] wrote past the end of
    /// the log, so that a closed database file ends where its log ends.
    fn trim_preallocation(&self) {
        let mut writer = self.lock_writer();
        if writer.allocated > writer.end
            && self.stopped.get().is_none()
            && self.io.set_len(&writer.files.write, writer.end).is_ok()
        {
            writer.allocated = writer.end;
        }
    }

    #[cfg(test)]
    fn run_before_sync_hook(&self) {
        let hook = self
            .hooks
            .before_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Validates one operation against the database and the operations before
    /// it in the same batch, and adds it to the frame. `seen` records, for
    /// every id the batch has touched so far, whether it exists afterwards; it
    /// is only kept up to date when the batch has more than one operation.
    #[allow(clippy::too_many_arguments)]
    fn stage(
        &self,
        state: &State,
        op: BatchOp,
        frame: &mut FrameBuilder,
        changes: &mut Vec<Change>,
        seen: &mut HashMap<String, bool>,
        overlay: &mut Overlay,
        track: bool,
    ) -> Result<()> {
        let exists = |id: &str, seen: &HashMap<String, bool>| match seen.get(id) {
            Some(&exists) => exists,
            None => state.index.contains_key(id),
        };
        match op {
            BatchOp::Insert { id, doc } => {
                self.validate_id(&id)?;
                if exists(&id, seen) {
                    return Err(DbError::AlreadyExists(id));
                }
                let data = serialize(&doc)?;
                self.validate_document_size(&data)?;
                let keys = state.secondary.stage(overlay, &id, Some(&data), track)?;
                let offset = frame.push_put(&id, &data)?;
                if track {
                    seen.insert(id.clone(), true);
                }
                changes.push(Change {
                    key: id,
                    put: Some((offset, data.len() as u32)),
                    keys,
                });
            }
            BatchOp::Update(doc) => {
                let id = document_id(&doc)?.ok_or(DbError::MissingId)?;
                self.validate_id(&id)?;
                if !exists(&id, seen) {
                    return Err(DbError::NotFound(id));
                }
                let data = serialize(&doc)?;
                self.validate_document_size(&data)?;
                let keys = state.secondary.stage(overlay, &id, Some(&data), track)?;
                let offset = frame.push_put(&id, &data)?;
                changes.push(Change {
                    key: id,
                    put: Some((offset, data.len() as u32)),
                    keys,
                });
            }
            BatchOp::Put { id, doc } => {
                self.validate_id(&id)?;
                let data = serialize(&doc)?;
                self.validate_document_size(&data)?;
                let keys = state.secondary.stage(overlay, &id, Some(&data), track)?;
                let offset = frame.push_put(&id, &data)?;
                if track {
                    seen.insert(id.clone(), true);
                }
                changes.push(Change {
                    key: id,
                    put: Some((offset, data.len() as u32)),
                    keys,
                });
            }
            BatchOp::Delete(id) => {
                if !exists(&id, seen) {
                    return Err(DbError::NotFound(id));
                }
                let keys = state.secondary.stage(overlay, &id, None, track)?;
                frame.push_delete(&id)?;
                if track {
                    seen.insert(id.clone(), false);
                }
                changes.push(Change {
                    key: id,
                    put: None,
                    keys,
                });
            }
            BatchOp::Remove(id) => {
                if exists(&id, seen) {
                    let keys = state.secondary.stage(overlay, &id, None, track)?;
                    frame.push_delete(&id)?;
                    if track {
                        seen.insert(id.clone(), false);
                    }
                    changes.push(Change {
                        key: id,
                        put: None,
                        keys,
                    });
                }
            }
        }
        Ok(())
    }

    /// The one write path. Takes the writer mutex, validates every operation,
    /// writes them as a single frame, and only after the frame is durable
    /// changes the index, all of it under one hold of the write lock.
    fn commit_ops(&self, ops: Vec<BatchOp>) -> std::result::Result<(), CommitError> {
        self.check_writable().map_err(CommitError::Write)?;
        if ops.is_empty() {
            return Ok(());
        }
        let result = {
            let mut writer = self.lock_writer();
            self.commit_locked(&mut writer, ops)
        };
        if result.is_ok() {
            self.after_commit();
        }
        result
    }

    /// `commit_ops` for a caller that already holds the writer mutex.
    fn commit_locked(
        &self,
        writer: &mut Writer,
        ops: Vec<BatchOp>,
    ) -> std::result::Result<(), CommitError> {
        self.check_writable().map_err(CommitError::Write)?;
        let track = ops.len() > 1;
        let mut seen = HashMap::new();
        let mut frame = FrameBuilder::new();
        let mut changes = Vec::with_capacity(ops.len());
        {
            // Nobody else can change the index while this thread holds the
            // writer mutex, so a shared lock is all validation needs, and it
            // never makes a reader wait.
            let state = self.read_state();
            let mut overlay = state.secondary.overlay();
            for (index, op) in ops.into_iter().enumerate() {
                let operation = op.name();
                self.stage(
                    &state,
                    op,
                    &mut frame,
                    &mut changes,
                    &mut seen,
                    &mut overlay,
                    track,
                )
                .map_err(|source| CommitError::Operation {
                    index,
                    operation,
                    source,
                })?;
            }
        }

        if changes.is_empty() {
            // Only removals of ids that are not there: nothing to write.
            return Ok(());
        }
        let frame = frame.finish();
        let anchor = u32::from_le_bytes(frame[frame.len() - 4..].try_into().unwrap());
        let start = self.append(writer, &frame).map_err(CommitError::Write)?;

        let event: Option<Vec<Changed>> = self.feed_open.load(Ordering::Acquire).then(|| {
            changes
                .iter()
                .map(|change| match change.put {
                    Some(_) => Changed::Put(change.key.clone()),
                    None => Changed::Deleted(change.key.clone()),
                })
                .collect()
        });

        // The frame is durable; make it visible, all of it at once.
        let mut state = self.write_state();
        for change in changes {
            state.secondary.apply(&change.key, change.keys);
            match change.put {
                Some((offset, size)) => state.put(
                    change.key,
                    IndexEntry {
                        offset: start + offset as u64,
                        size,
                    },
                ),
                None => state.remove(&change.key),
            }
        }
        state.len = writer.end;
        state.tail = Tail {
            frame_start: start,
            anchor,
        };
        drop(state);
        // Still under the writer mutex, so subscribers get commits in the
        // order in which they were made.
        if let Some(event) = event {
            self.publish(event);
        }
        Ok(())
    }

    /// Sends one commit's changes to every subscriber, and forgets those
    /// whose receiver is gone.
    fn publish(&self, event: Vec<Changed>) {
        let mut feed = self.feed.lock().unwrap_or_else(PoisonError::into_inner);
        feed.retain(|tx| tx.send(event.clone()).is_ok());
        if feed.is_empty() {
            self.feed_open.store(false, Ordering::Release);
        }
    }

    /// Subscribes to the change feed: the receiver gets, for every commit
    /// from now on, the ids it changed, in the order of the commit's
    /// operations. A commit is sent after it is durable (written, if
    /// [`Database::set_sync_on_write`] is off) and visible, so a `find` made
    /// on receiving it sees the change; commits arrive in the order in which
    /// they were made. Batches, single writes, `delete_prefix` and
    /// `delete_range` (one message per frame) are all reported; a commit that
    /// fails is not, and neither is a compaction, which changes no document.
    ///
    /// The channel is unbounded and a commit never waits for a subscriber,
    /// so a receiver that is not read keeps every message in memory. Drop it
    /// to unsubscribe. Messages carry ids, not documents: read the documents
    /// that are still needed with `find`.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Changed, Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("feed.sdb"))?;
    /// let feed = db.subscribe();
    /// db.insert(doc! { "_id": "a" })?;
    /// db.delete("a")?;
    /// assert_eq!(feed.recv().unwrap(), [Changed::Put("a".into())]);
    /// assert_eq!(feed.recv().unwrap(), [Changed::Deleted("a".into())]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn subscribe(&self) -> mpsc::Receiver<Vec<Changed>> {
        let (tx, rx) = mpsc::channel();
        // The writer mutex orders this against commits: one that is applying
        // its changes either sees the new subscriber or has already sent.
        let _writer = self.lock_writer();
        self.feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(tx);
        self.feed_open.store(true, Ordering::Release);
        rx
    }

    /// Commits a batch of inserts, updates, puts and deletes as one frame:
    /// after a crash either all of its operations are in the database or none,
    /// and a concurrent reader sees either all of them or none.
    ///
    /// The whole batch is validated first, against the database and the
    /// batch's own earlier operations. If any operation is invalid the error
    /// names it, nothing is written and the database is unchanged. An empty
    /// batch writes nothing.
    ///
    /// # Errors
    ///
    /// - [`DbError::BatchOperation`] for an operation that is refused, with its
    ///   position, its kind and the reason as `source`: `AlreadyExists` for an
    ///   insert, `NotFound` for an update or a delete, the id and size errors,
    ///   and [`DbError::BatchTooLarge`] or [`DbError::BatchTooManyOperations`]
    ///   for the operation that takes the batch past a limit. Nothing is
    ///   written.
    /// - [`DbError::Io`] if writing the frame or its fsync fails. A failed
    ///   write is cut back off the file; a failed fsync, or a cut that fails
    ///   too, stops the database's writes, and every write after that returns
    ///   [`DbError::WriteStopped`] (see [`Database::stopped`]).
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, WriteBatch};
    ///
    /// # fn main() -> segmentum::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("shop.sdb"))?;
    ///
    /// let mut batch = WriteBatch::new();
    /// let bolt = batch.insert(doc! { "_id": "bolt", "item": "bolt", "stock": 100 })?;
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
    pub fn commit(&self, batch: WriteBatch) -> Result<()> {
        self.commit_ops(batch.ops).map_err(CommitError::into_batch)
    }

    /// Inserts a new document and returns its id. If `_id` is missing, an
    /// ObjectId is generated, and its hex string returned.
    ///
    /// Fails with [`DbError::AlreadyExists`] if a document with that id is
    /// stored; [`Database::put`] replaces it instead.
    pub fn insert(&self, doc: Document) -> Result<String> {
        let mut batch = WriteBatch::new();
        let id = batch.insert(doc)?;
        self.commit_ops(batch.ops)
            .map_err(CommitError::into_single)?;
        log::info!("Inserted doc with id {}", id);
        Ok(id)
    }

    /// Replaces a stored document with `doc`, found by the `_id` in `doc`:
    /// fields that `doc` does not have are gone afterwards.
    ///
    /// Fails with [`DbError::MissingId`] if `doc` has no `_id`, and with
    /// [`DbError::NotFound`] if no document has that id; [`Database::put`]
    /// inserts it instead.
    pub fn update(&self, doc: Document) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.update(doc);
        self.commit_ops(batch.ops).map_err(CommitError::into_single)
    }

    /// Stores a document under its `_id`, inserting it if the id is new and
    /// replacing the document if it exists, and returns the id. One frame,
    /// like [`Database::insert`] and [`Database::update`], but without the
    /// check that the id is absent or present, so no read is needed first. A
    /// missing `_id` gets a new ObjectId. See [`WriteBatch::put`].
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("state.sdb"))?;
    /// db.put(doc! { "_id": "repo/main/head", "op": 1 })?; // inserts
    /// db.put(doc! { "_id": "repo/main/head", "op": 2 })?; // replaces
    /// assert_eq!(db.find("repo/main/head")?.unwrap().get_i32("op").unwrap(), 2);
    /// assert_eq!(db.count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn put(&self, doc: Document) -> Result<String> {
        let mut batch = WriteBatch::new();
        let id = batch.put(doc)?;
        self.commit_ops(batch.ops)
            .map_err(CommitError::into_single)?;
        Ok(id)
    }

    /// Reads the document `id`, lets `f` change it, and stores the result,
    /// with no other write in between: two threads that each add one to a
    /// counter this way never lose an increment, as they can with
    /// [`Database::find`] followed by [`Database::update`]. Returns `Ok(false)`,
    /// and calls nothing, if there is no such document.
    ///
    /// `f` runs while the writer mutex is held, so other writers wait for it:
    /// keep it short, and do not call anything from inside it that takes that
    /// mutex (a write, `take`, `compact`, `delete_prefix`, `delete_range`,
    /// `create_index`, `drop_index` or `subscribe`), which would wait for
    /// itself. Reads from inside it are fine. The document's `_id` is kept,
    /// first, whatever `f` does with it.
    /// If `f` panics, nothing is written. If `f` leaves the document as it was,
    /// the document is written again all the same: the log grows by a record,
    /// and a subscriber gets a [`Changed::Put`]. There is no way to give up
    /// from inside `f`; to skip a write, read with [`Database::find`] first.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let path = dir.path().join("counter.sdb");
    /// let db = Database::open(&path)?;
    /// db.insert(doc! { "_id": "visits", "n": 0_i64 })?;
    /// let found = db.update_with("visits", |doc| {
    ///     let n = doc.get_i64("n").unwrap_or(0);
    ///     doc.insert("n", n + 1);
    /// })?;
    /// assert!(found);
    /// assert_eq!(db.find("visits")?.unwrap().get_i64("n").unwrap(), 1);
    /// assert!(!db.update_with("missing", |_| unreachable!())?);
    /// # Ok(())
    /// # }
    /// ```
    pub fn update_with(&self, id: &str, f: impl FnOnce(&mut Document)) -> Result<bool> {
        self.check_writable()?;
        let result = {
            let mut writer = self.lock_writer();
            let Some(mut doc) = self.find(id)? else {
                return Ok(false);
            };
            let stored_id = doc.get("_id").cloned();
            f(&mut doc);
            if let Some(stored_id) = stored_id {
                if doc.keys().next().map(String::as_str) == Some("_id") {
                    doc.insert("_id", stored_id);
                } else {
                    // Removed, or moved: put it back first, where it was.
                    doc.remove("_id");
                    let mut first = Document::new();
                    first.insert("_id", stored_id);
                    first.extend(doc);
                    doc = first;
                }
            }
            self.commit_locked(&mut writer, vec![BatchOp::Update(doc)])
                .map_err(CommitError::into_single)
        };
        result?;
        self.after_commit();
        Ok(true)
    }

    /// Finds a document by `_id`. The record's checksum is verified on every
    /// read, so damaged data is reported instead of returned.
    ///
    /// The index is consulted under the read lock and the bytes are read after
    /// it is released, so a lookup never waits for a commit's fsync.
    pub fn find(&self, id: &str) -> Result<Option<Document>> {
        let (files, entry) = {
            let state = self.read_state();
            match state.index.get(id) {
                Some(entry) => (Arc::clone(&state.files), *entry),
                None => return Ok(None),
            }
        };
        read_checked(files.reader(), id, entry).map(Some)
    }

    /// Finds a document by `_id` and returns its BSON bytes as they are
    /// stored, without decoding them into a [`Document`]. The record's
    /// checksum is verified as by [`Database::find`]. Reading one field of a
    /// large document from the [`RawDocumentBuf`] is much cheaper than
    /// decoding the whole document, and the bytes can be passed on as they are.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("raw.sdb"))?;
    /// db.insert(doc! { "_id": "job/1", "state": "done", "log": "x".repeat(10_000) })?;
    ///
    /// let raw = db.find_raw("job/1")?.unwrap();
    /// assert_eq!(raw.get_str("state")?, "done");
    /// assert!(db.find_raw("job/2")?.is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub fn find_raw(&self, id: &str) -> Result<Option<RawDocumentBuf>> {
        let (files, entry) = {
            let state = self.read_state();
            match state.index.get(id) {
                Some(entry) => (Arc::clone(&state.files), *entry),
                None => return Ok(None),
            }
        };
        read_checked(files.reader(), id, entry).map(Some)
    }

    /// True if a document with this `_id` exists. Only the index is consulted:
    /// no document is read from disk, and the read lock is held for one lookup.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("contains.sdb"))?;
    /// db.insert(doc! { "_id": "user/alice" })?;
    /// assert!(db.contains("user/alice"));
    /// assert!(!db.contains("user/bob"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn contains(&self, id: &str) -> bool {
        self.read_state().index.contains_key(id)
    }

    /// Reads several documents by `_id`: element `i` of the result is the
    /// document of `ids[i]`, or `None` if there is none. The ids may come in
    /// any order and may repeat.
    ///
    /// All the ids are looked up under one hold of the read lock, so they are
    /// answered from one consistent moment (a batch committed meanwhile is
    /// seen whole or not at all), and the bytes are read after it is released.
    /// The reads are made in the order of the documents in the file, and
    /// documents that lie close together are read with one call, as a scan
    /// does, which is much cheaper than a `find` for each when they were
    /// written together. Every record's checksum is verified; the first
    /// document that fails is the error of the whole call.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("many.sdb"))?;
    /// db.insert(doc! { "_id": "a", "n": 1 })?;
    /// db.insert(doc! { "_id": "b", "n": 2 })?;
    ///
    /// let found = db.get_many(&["b", "missing", "a"])?;
    /// assert_eq!(found[0].as_ref().unwrap().get_i32("n").unwrap(), 2);
    /// assert!(found[1].is_none());
    /// assert_eq!(found[2].as_ref().unwrap().get_i32("n").unwrap(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn get_many<S: AsRef<str>>(&self, ids: &[S]) -> Result<Vec<Option<Document>>> {
        self.read_many(ids, |scan| scan)
    }

    /// [`Database::get_many`], giving each document as the BSON bytes stored
    /// in the file, as [`Database::find_raw`] does.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("many_raw.sdb"))?;
    /// db.insert(doc! { "_id": "a", "n": 1 })?;
    /// db.insert(doc! { "_id": "b", "n": 2 })?;
    ///
    /// let found = db.get_many_raw(&["b", "missing"])?;
    /// assert_eq!(found[0].as_ref().unwrap().get_i32("n")?, 2);
    /// assert!(found[1].is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub fn get_many_raw<S: AsRef<str>>(&self, ids: &[S]) -> Result<Vec<Option<RawDocumentBuf>>> {
        self.read_many(ids, Scan::raw)
    }

    /// Reads the documents of `ids` in file order with the scan `as_items`
    /// makes, and puts each in the slot of its id.
    fn read_many<S: AsRef<str>, T, I>(
        &self,
        ids: &[S],
        as_items: fn(Scan) -> I,
    ) -> Result<Vec<Option<T>>>
    where
        I: Iterator<Item = Result<(String, T)>>,
    {
        let (files, mut found) = {
            let state = self.read_state();
            let found: Vec<(usize, IndexEntry)> = ids
                .iter()
                .enumerate()
                .filter_map(|(slot, id)| state.index.get(id.as_ref()).map(|entry| (slot, *entry)))
                .collect();
            (Arc::clone(&state.files), found)
        };
        found.sort_by_key(|(_, entry)| entry.offset);
        let mut taken = Taken::default();
        for &(slot, entry) in &found {
            taken.ids.push_str(ids[slot].as_ref());
            taken.items.push((taken.ids.len(), entry));
        }
        let mut documents: Vec<Option<T>> = ids.iter().map(|_| None).collect();
        for (item, &(slot, _)) in as_items(Scan::new(files, taken)).zip(&found) {
            documents[slot] = Some(item?.1);
        }
        Ok(documents)
    }

    /// Deletes a document by `_id`. Returns `Ok(true)` if it was there and
    /// `Ok(false)` if it was not, in which case nothing is written; a missing id
    /// is not an error here, unlike [`WriteBatch::delete`] in a batch. The
    /// document's bytes stay in the file until compaction.
    pub fn delete(&self, id: &str) -> Result<bool> {
        {
            let mut writer = self.lock_writer();
            self.check_writable()?;
            if !self.read_state().index.contains_key(id) {
                return Ok(false);
            }
            self.commit_locked(&mut writer, vec![BatchOp::Delete(id.to_string())])
                .map_err(CommitError::into_single)?;
        }
        self.after_commit();
        log::info!("Deleted doc with id {}", id);
        Ok(true)
    }

    /// Deletes a document by `_id` and returns it, or `None` if there is none,
    /// in which case nothing is written. The read and the delete are one step,
    /// with no other write in between: of several threads that take the same
    /// id, one gets the document and the others get `None`, and what is
    /// returned is exactly what was removed. [`Database::find`] followed by
    /// [`Database::delete`] promises neither.
    ///
    /// A document that cannot be read or decoded is an error, as for `find`,
    /// and stays in the database. The document is returned after the delete
    /// has been committed, so a process that ends before it has dealt with it
    /// does not find it again; where that matters, mark the document with
    /// [`Database::update_with`] and delete it when the work is done.
    ///
    /// A queue that hands out each job once:
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("jobs.sdb"))?;
    /// db.insert(doc! { "_id": "job/001", "task": "resize" })?;
    /// db.insert(doc! { "_id": "job/002", "task": "upload" })?;
    ///
    /// let mut done = Vec::new();
    /// for id in db.ids_with_prefix("job/") {
    ///     // `None`: another worker was quicker.
    ///     if let Some(job) = db.take(&id)? {
    ///         done.push(job.get_str("task")?.to_string());
    ///     }
    /// }
    /// assert_eq!(done, ["resize", "upload"]);
    /// assert_eq!(db.count_prefix("job/"), 0);
    /// # Ok(())
    /// # }
    /// ```
    pub fn take(&self, id: &str) -> Result<Option<Document>> {
        let doc = {
            let mut writer = self.lock_writer();
            self.check_writable()?;
            let Some(doc) = self.find(id)? else {
                return Ok(None);
            };
            self.commit_locked(&mut writer, vec![BatchOp::Delete(id.to_string())])
                .map_err(CommitError::into_single)?;
            doc
        };
        self.after_commit();
        log::info!("Deleted doc with id {}", id);
        Ok(Some(doc))
    }

    /// Returns the total count of documents in the database.
    pub fn count(&self) -> usize {
        self.read_state().index.len()
    }

    /// Returns database statistics including fragmentation info.
    pub fn info(&self) -> Result<DbInfo> {
        let (file_size, doc_count, live_bytes) = {
            let state = self.read_state();
            (state.len, state.index.len(), state.live_bytes)
        };

        // Estimated size after compaction: the header, the live documents
        // (key, length, checksum and BSON each) and the framing of the
        // frames compaction would write. A frame that compaction closes early
        // because of the byte limit (large documents) adds FRAME_OVERHEAD
        // bytes that this estimate leaves out.
        let estimated_size = estimated_compacted_size(doc_count, live_bytes);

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

    /// Lists all document IDs in the database, in key order (bytewise).
    /// Reads no documents. Same as [`Database::ids`].
    pub fn list(&self) -> Vec<String> {
        self.ids()
    }

    /// Returns all documents in the database, in key order of their ids: the
    /// documents of one consistent snapshot (see [`Database::scan_prefix`]).
    pub fn get_all_documents(&self) -> Result<Vec<Document>> {
        self.scan_prefix("")
            .map(|item| item.map(|(_, doc)| doc))
            .collect()
    }

    /// The ids of all documents, in key order (bytewise). No document is read
    /// from disk. The ids are copied under one hold of the read lock, so they
    /// are one consistent snapshot: a batch committed meanwhile is in all of
    /// it or none.
    pub fn ids(&self) -> Vec<String> {
        // Under the lock the ids are copied into one buffer; each gets its own
        // allocation after the lock is released.
        Taken::from_entries(self.read_state().index.iter()).into_ids()
    }

    /// The ids that start with `prefix`, in key order. No document is read from
    /// disk. An empty prefix gives every id; a prefix that nothing starts with
    /// gives an empty vector.
    pub fn ids_with_prefix(&self, prefix: &str) -> Vec<String> {
        let taken = Taken::from_entries(prefix_entries(&self.read_state().index, prefix));
        taken.into_ids()
    }

    /// The number of documents whose id starts with `prefix`. Counts index
    /// entries, reads nothing from disk, and takes time proportional to the
    /// count, not to the size of the database.
    pub fn count_prefix(&self, prefix: &str) -> usize {
        let state = self.read_state();
        prefix_entries(&state.index, prefix).count()
    }

    /// Reads the documents whose id starts with `prefix`, in key order of the
    /// ids. An empty prefix scans everything; a prefix that nothing starts
    /// with gives an empty iterator.
    ///
    /// The set of entries is copied under one hold of the read lock, so it is
    /// a consistent snapshot: a batch committed meanwhile is wholly in it or
    /// wholly out, and the snapshot holds exactly what was committed at that
    /// moment. The documents are read lazily as the iterator advances, each
    /// with its checksum verified, from the file the snapshot was taken from,
    /// so later commits, deletions and even a compaction do not disturb it.
    /// The snapshot is a set of entries, not a transaction across calls: a
    /// second scan, or a `find`, sees whatever has been committed by then.
    ///
    /// Each item is `Ok((id, document))` or the error for that one document
    /// (for example `CorruptedData`); the iterator goes on after an error, and
    /// collecting into a `Result` stops at the first one. A scan that is kept
    /// alive keeps the database file it reads open, and locked, even after the
    /// `Database` is dropped.
    ///
    /// The iterator is double-ended: `.rev()` reads from the last id down. For
    /// the last few ids of a large prefix, [`Database::scan_prefix_last`]
    /// copies only those. [`Scan::ids_and_sizes`] turns a scan into the ids
    /// and document sizes without reading any document.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("work.sdb"))?;
    /// db.insert(doc! { "_id": "ws/alpha/2", "state": "queued" })?;
    /// db.insert(doc! { "_id": "ws/alpha/1", "state": "running" })?;
    /// db.insert(doc! { "_id": "ws/beta/1", "state": "done" })?;
    ///
    /// // Everything under one prefix, in key order.
    /// let mut seen = Vec::new();
    /// for item in db.scan_prefix("ws/alpha/") {
    ///     let (id, document) = item?;
    ///     seen.push((id, document.get_str("state").unwrap().to_string()));
    /// }
    /// assert_eq!(
    ///     seen,
    ///     [
    ///         ("ws/alpha/1".to_string(), "running".to_string()),
    ///         ("ws/alpha/2".to_string(), "queued".to_string()),
    ///     ]
    /// );
    ///
    /// // Ids and counts without reading any document.
    /// assert_eq!(db.count_prefix("ws/"), 3);
    /// assert_eq!(db.ids_with_prefix("ws/beta/"), ["ws/beta/1"]);
    ///
    /// // A range of ids, with the usual range syntax.
    /// let ids: Vec<String> = db
    ///     .range("ws/alpha/2".."ws/beta/2")
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(ids, ["ws/alpha/2", "ws/beta/1"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn scan_prefix(&self, prefix: &str) -> Scan {
        let state = self.read_state();
        let entries = Taken::from_entries(prefix_entries(&state.index, prefix));
        Scan::new(Arc::clone(&state.files), entries)
    }

    /// The last `n` documents whose id starts with `prefix` (fewer if there are
    /// not that many), in key order; `.rev()` gives them from the last id down.
    /// Only those `n` entries are copied, so the read lock is held for time in
    /// proportion to `n` and not to the size of the prefix: with ids that sort
    /// by time, this is "the newest `n`". Otherwise exactly like
    /// [`Database::scan_prefix`].
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("oplog.sdb"))?;
    /// for i in 0..1000 {
    ///     db.insert(doc! { "_id": format!("op/{i:08}"), "step": i })?;
    /// }
    /// db.insert(doc! { "_id": "other/1" })?;
    ///
    /// // The three newest operations, newest first.
    /// let newest: Vec<String> = db
    ///     .scan_prefix_last("op/", 3)
    ///     .rev()
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(newest, ["op/00000999", "op/00000998", "op/00000997"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn scan_prefix_last(&self, prefix: &str, n: usize) -> Scan {
        let end = prefix_end(prefix);
        let bounds = (Bound::Included(prefix), end.as_ref().map(String::as_str));
        let state = self.read_state();
        Scan::new(
            Arc::clone(&state.files),
            last_entries(&state.index, bounds, n),
        )
    }

    /// Reads the documents whose id lies in `bounds`, in key order, as one
    /// snapshot exactly like [`Database::scan_prefix`]. Every standard range
    /// form of `&str` works: `"a".."c"`, `"a"..="c"`, `"a"..`, `.."c"`,
    /// `..="c"`, `..`, or a pair of [`Bound`]s. Ids compare bytewise. A range that is empty or backwards (`"c".."a"`)
    /// gives an empty iterator rather than the panic of `BTreeMap::range`.
    pub fn range<'a, R: RangeBounds<&'a str>>(&self, bounds: R) -> Scan {
        let bounds = (
            copied_bound(bounds.start_bound()),
            copied_bound(bounds.end_bound()),
        );
        let state = self.read_state();
        let entries = if range_is_empty(bounds) {
            Taken::default()
        } else {
            Taken::from_entries(state.index.range::<str, _>(bounds))
        };
        Scan::new(Arc::clone(&state.files), entries)
    }

    /// The last `n` documents whose id lies in `bounds` (fewer if there are not
    /// that many), in key order; `.rev()` gives them from the last id down.
    /// Only those `n` entries are copied, as for
    /// [`Database::scan_prefix_last`]; the bounds are those of
    /// [`Database::range`], and an empty or backwards range gives an empty
    /// iterator.
    pub fn range_last<'a, R: RangeBounds<&'a str>>(&self, bounds: R, n: usize) -> Scan {
        let bounds = (
            copied_bound(bounds.start_bound()),
            copied_bound(bounds.end_bound()),
        );
        let state = self.read_state();
        let entries = if range_is_empty(bounds) {
            Taken::default()
        } else {
            last_entries(&state.index, bounds, n)
        };
        Scan::new(Arc::clone(&state.files), entries)
    }

    /// Walks the committed part of the file and checks the header and every
    /// checksum, without changing anything. A problem is reported in the
    /// result, not as an error; `Err` means the file could not be read.
    ///
    /// Damage is classified by the rule `open` applies: bad data with nothing
    /// valid behind it is a torn tail, bad data followed by a valid frame is
    /// corruption of committed data. Checking stops at the first problem. It
    /// does not block readers or writers: commits that finish while it runs
    /// are not part of what it checks.
    ///
    /// If the log verifies, the file of index definitions is read too, since a
    /// damaged one keeps the database from being opened again
    /// ([`ProblemKind::IndexDefinitions`]).
    pub fn verify(&self) -> Result<VerifyReport> {
        let (files, len) = {
            let state = self.read_state();
            (Arc::clone(&state.files), state.len)
        };
        let path = snapshot::path_of(&self.path);
        let mut report = verify_handle(files.reader(), len, &path, None)?;
        if report.problem.is_none()
            && let Err(e) = secondary::load_definitions(&self.path)
        {
            report.problem = Some(definitions_problem(e)?);
        }
        Ok(report)
    }

    /// Verifies the database file at `path` the way [`Database::verify`]
    /// does, without opening it as a database: nothing is repaired or cut
    /// off, so a file that `open` refuses can still be inspected. The file is
    /// locked for reading, so this fails if another handle has it open for
    /// writing. If there are index definitions, the indexes are built as `open`
    /// builds them, to see that the documents allow them, and dropped again.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`]: with [`ErrorKind::IsADirectory`](std::io::ErrorKind::IsADirectory)
    /// if `path` is a directory, with [`ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput)
    /// if it has no file name or ends with a path separator, with
    /// [`ErrorKind::NotFound`](std::io::ErrorKind::NotFound) if there is no
    /// file there, with [`ErrorKind::WouldBlock`](std::io::ErrorKind::WouldBlock)
    /// if a writer has it open, or for any other failure to read. What is wrong
    /// with the bytes of a file is in the report, not an error.
    pub fn verify_file<P: AsRef<Path>>(path: P) -> Result<VerifyReport> {
        let path = &resolve_link(path.as_ref());
        check_is_file_name(path, "the database path")?;
        // A shared lock on the lock file keeps a writer from opening the file
        // while it is read. It comes first: a compaction puts another file in
        // the place of one that was opened before it, and the snapshot and the
        // index definitions beside it are then those of the new one. A database
        // that was never opened has no lock file, and then there is nothing to
        // wait for.
        let _guard = match OpenOptions::new().read(true).open(lock_path(path)) {
            Ok(lock) => {
                lock.try_lock_shared().map_err(|e| match e {
                    TryLockError::WouldBlock => std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "database file is already open for writing in another process or handle",
                    ),
                    TryLockError::Error(e) => e,
                })?;
                Some(lock)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let file = OpenOptions::new().read(true).open(path)?;
        lock_data_file(&file, true)?;
        let len = file.metadata()?.len();
        let snapshot_path = snapshot::path_of(path);
        let defs = match secondary::load_definitions(path) {
            Ok(defs) if defs.is_empty() => {
                return verify_handle(&file, len, &snapshot_path, None);
            }
            defs => defs,
        };
        let mut index = Index::new();
        let mut report = verify_handle(&file, len, &snapshot_path, Some(&mut index))?;
        if let (None, Some(id)) = (&report.problem, report.database_id) {
            let files = Arc::new(Files {
                readers: open_readers(path, &file)?,
                write: file,
                id,
                _lock: None,
            });
            let tail = Tail {
                frame_start: 0,
                anchor: 0,
            };
            let state = State::new(index, files, len, tail);
            let built = defs.and_then(|defs| build_indexes(path, &defs, &state));
            if let Err(e) = built {
                report.problem = Some(definitions_problem(e)?);
            }
        }
        Ok(report)
    }

    /// Runs compaction: copies only live records into a new file and atomically replaces the old one.
    ///
    /// Takes the writer mutex, so writes wait for it, but readers do not: the
    /// new file is built while they read the old one, and they only wait for
    /// the pointer swap at the end. Readers that already hold a snapshot (a
    /// scan, say) keep reading the old file through their own handle. On Unix
    /// the new file has the permissions of the old one, and its owner and group
    /// where the process may set them.
    ///
    /// # Errors
    ///
    /// [`DbError::WriteStopped`] if the database's writes are stopped, and
    /// [`DbError::Io`] if the new file cannot be written, synced or renamed
    /// over the old one; then the temporary `.compact` file is removed and the
    /// database is unchanged. (One that a crash leaves is removed when the
    /// database is next opened for writing.) If the rename succeeded but the
    /// directory cannot be synced, the compacted file is already in use and the
    /// error is returned with the database's writes stopped, as a crash could
    /// still bring the old file back. A snapshot that cannot be written
    /// afterwards is only logged.
    pub fn compact(&self) -> Result<()> {
        log::info!("Starting compaction...");
        let mut writer = self.lock_writer();
        self.check_writable()?;
        let compact_path = side_path(&self.path, ".compact");

        let built = {
            // The writer mutex keeps the index from changing, so a shared
            // lock for the whole build is enough.
            let state = self.read_state();
            write_compacted(&state, &compact_path, &self.io)
        };
        let (new_files, new_index, new_len, new_tail) = match built {
            Ok(built) => built,
            Err(e) => {
                let _ = remove_file(&compact_path);
                return Err(e);
            }
        };
        if let Err(e) = self.io.rename(&compact_path, &self.path) {
            let _ = remove_file(&compact_path);
            return Err(e.into());
        }

        // The new file is the database from here on. Swap the pointers in one
        // short hold of the write lock; what is slow (the copy, the renames
        // and the directory fsync) happens outside it.
        // The new state is built, and the old one is dropped (freeing every
        // key of a large index takes a while), outside the lock.
        let mut new_state = State::new(new_index, Arc::clone(&new_files), new_len, new_tail);
        let old_state = {
            let mut state = self.write_state();
            // No document changed, so the secondary indexes are as they were.
            new_state.secondary = std::mem::take(&mut state.secondary);
            std::mem::replace(&mut *state, new_state)
        };
        drop(old_state);
        writer.files = new_files;
        writer.end = new_len;
        writer.allocated = new_len;
        writer.extend_from = 0;
        // A snapshot of the old file describes offsets that no longer exist.
        self.snapshot_covered.store(0, Ordering::Relaxed);
        // The rename has to survive a crash too. If this fails the swap has
        // already happened, so what is in memory is consistent; but the
        // directory entry may still name the old file after a crash, and
        // frames committed from now on go to the new one, so they could be
        // lost although they were acknowledged. The database stops writing
        // rather than risk that, like after a failed fsync (see `append`).
        if let Err(e) = self.io.sync_dir(&self.path) {
            self.stop(format!(
                "the directory could not be synced after compaction: {e}"
            ));
            return Err(e.into());
        }
        // The compacted file is a new file with a new id: give it its snapshot
        // now. A failure here costs the next open some time and nothing else.
        // Writers are let in first: the snapshot needs no writer mutex, and
        // commits that follow it simply make the snapshot a little older than
        // the log.
        drop(writer);
        {
            let _guard = self
                .checkpoint_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Err(e) = self.write_snapshot() {
                log::warn!("The snapshot after compaction could not be written: {e}");
            }
        }
        self.compacted_len
            .store(self.read_state().len, Ordering::Relaxed);
        // Offsets start again in the new file.
        self.checkpoint_failed_len.store(0, Ordering::Relaxed);
        log::info!("Compaction finished.");
        Ok(())
    }

    /// Deletes every document whose id starts with `prefix` and returns how
    /// many there were; an empty prefix deletes everything. This is how a
    /// growing journal is trimmed by key range.
    ///
    /// The deletions are committed in frames of at most 1,000 operations, in
    /// key order, each frame atomic and durable like any commit, and the
    /// writer mutex is released between frames, so other writers are not held
    /// up for the whole deletion and no frame is large. The whole call is
    /// therefore **not** atomic: after a crash or an error the keys of the
    /// frames that were committed are gone, which are the first ones in key
    /// order, and the rest remain. Readers see every frame appear whole.
    /// Documents added to the range while it runs are deleted if they sort
    /// after the point the deletion has reached, and kept otherwise. On an
    /// error (an I/O failure, a stopped database) the documents deleted so far
    /// stay deleted and the count is lost; call it again to finish.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("journal.sdb"))?;
    /// for i in 0..2500 {
    ///     db.insert(doc! { "_id": format!("journal/{i:06}"), "op": "step" })?;
    /// }
    /// db.insert(doc! { "_id": "registry/main", "n": 1 })?;
    ///
    /// // Trim the journal; the registry is not touched.
    /// assert_eq!(db.delete_prefix("journal/")?, 2500);
    /// assert_eq!(db.ids(), ["registry/main"]);
    ///
    /// // A range of ids works the same way: everything before a cut-off.
    /// db.insert(doc! { "_id": "log/2026-11-01" })?;
    /// db.insert(doc! { "_id": "log/2026-11-02" })?;
    /// db.insert(doc! { "_id": "log/2026-11-03" })?;
    /// assert_eq!(db.delete_range("log/".."log/2026-11-03")?, 2);
    /// assert_eq!(db.ids_with_prefix("log/"), ["log/2026-11-03"]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Database::commit`] other than a refused operation:
    /// [`DbError::WriteStopped`] and [`DbError::Io`]. The frames committed
    /// before the error stay committed, as described above.
    pub fn delete_prefix(&self, prefix: &str) -> Result<usize> {
        self.delete_matching(Bound::Included(prefix.to_string()), |id| {
            id.starts_with(prefix)
        })
    }

    /// Deletes every document whose id lies in `bounds` (any standard range of
    /// `&str`, as for [`Database::range`]) and returns how many there were.
    /// A backwards or empty range deletes nothing. Atomicity is as described
    /// for [`Database::delete_prefix`]: frame by frame, in key order, and so
    /// are its errors.
    pub fn delete_range<'a, R: RangeBounds<&'a str>>(&self, bounds: R) -> Result<usize> {
        let bounds = (
            copied_bound(bounds.start_bound()),
            copied_bound(bounds.end_bound()),
        );
        if range_is_empty(bounds) {
            if self.read_only {
                return Err(DbError::ReadOnly);
            }
            return Ok(0);
        }
        let start = match bounds.0 {
            Bound::Included(s) => Bound::Included(s.to_string()),
            Bound::Excluded(s) => Bound::Excluded(s.to_string()),
            Bound::Unbounded => Bound::Unbounded,
        };
        let end = match bounds.1 {
            Bound::Included(s) => Bound::Included(s.to_string()),
            Bound::Excluded(s) => Bound::Excluded(s.to_string()),
            Bound::Unbounded => Bound::Unbounded,
        };
        self.delete_matching(start, move |id| match &end {
            Bound::Included(e) => id <= e.as_str(),
            Bound::Excluded(e) => id < e.as_str(),
            Bound::Unbounded => true,
        })
    }

    /// The loop behind `delete_prefix` and `delete_range`: from `start`, in
    /// key order, while `within` holds.
    fn delete_matching(
        &self,
        start: Bound<String>,
        within: impl Fn(&str) -> bool,
    ) -> Result<usize> {
        let chunk = self.delete_chunk.load(Ordering::Relaxed).max(1);
        let mut cursor = start;
        let mut total = 0;
        loop {
            let keys: Vec<String> = {
                let mut writer = self.lock_writer();
                self.check_writable()?;
                let keys: Vec<String> = {
                    let state = self.read_state();
                    let from = match &cursor {
                        Bound::Included(s) => Bound::Included(s.as_str()),
                        Bound::Excluded(s) => Bound::Excluded(s.as_str()),
                        Bound::Unbounded => Bound::Unbounded,
                    };
                    state
                        .index
                        .range::<str, _>((from, Bound::Unbounded))
                        .map(|(id, _)| id)
                        .take_while(|id| within(id))
                        .take(chunk)
                        .cloned()
                        .collect()
                };
                if keys.is_empty() {
                    return Ok(total);
                }
                let ops = keys.iter().cloned().map(BatchOp::Delete).collect();
                self.commit_locked(&mut writer, ops)
                    .map_err(CommitError::into_batch)?;
                keys
            };
            total += keys.len();
            self.after_commit();
            if keys.len() < chunk {
                return Ok(total);
            }
            cursor = Bound::Excluded(keys.into_iter().next_back().unwrap());
        }
    }

    /// Creates a secondary index named `name`: an ordered index of one field or of
    /// a tuple of fields, which [`Database::find_by`], [`Database::scan_index`]
    /// and their compound forms read, kept up to date by every write from now on.
    ///
    /// The index is built from the documents that are there, which reads every
    /// one of them once, and writers wait for it. It holds the key of each
    /// document that has the field, in memory (see the guide for what it
    /// costs). Keys of every BSON type have one total order, which
    /// [`IndexSpec`] describes; an array is one value, not one key for each of
    /// its elements, unless the spec is [`IndexSpec::multikey`].
    ///
    /// The definition of the index is saved beside the database file
    /// (`<file name>.secondary`) before the call returns, and the index is
    /// built again from the documents each time the database is opened, so
    /// opening a large database with indexes takes longer: see the guide.
    /// The data file does not change.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("users.sdb"))?;
    /// db.insert(doc! { "_id": "u1", "email": "ann@example.com", "age": 31 })?;
    /// db.insert(doc! { "_id": "u2", "email": "bob@example.com", "age": 25 })?;
    ///
    /// db.create_index("by_email", IndexSpec::field("email").unique())?;
    /// db.create_index("by_age", IndexSpec::field("age"))?;
    ///
    /// let found = db
    ///     .find_by("by_email", &Bson::from("bob@example.com"))?
    ///     .collect::<Result<Vec<_>>>()?;
    /// assert_eq!(found[0].0, "u2");
    ///
    /// // Ordered by age, then by id.
    /// let ids: Vec<String> = db
    ///     .scan_index("by_age", Bson::Int32(0)..)?
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(ids, ["u2", "u1"]);
    ///
    /// // A unique index refuses a second owner of a value, and writes nothing.
    /// let clash = db.insert(doc! { "_id": "u3", "email": "ann@example.com" });
    /// assert!(clash.is_err());
    /// assert!(!db.contains("u3"));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`DbError::IndexExists`] if there is an index with this name,
    ///   [`DbError::InvalidIndex`] for a name that is empty, over
    ///   [`MAX_INDEX_NAME_LENGTH`](crate::MAX_INDEX_NAME_LENGTH) bytes or has a
    ///   control character, for a field path with an empty part, and for
    ///   definitions that together would take over 16 MiB (`open` refuses a
    ///   larger definitions file).
    /// - [`DbError::UniqueViolation`] if the index is unique and two documents
    ///   have the same value; no index is created.
    /// - [`DbError::WriteStopped`] on a database that stopped writing, and
    ///   [`DbError::Io`] or [`DbError::CorruptedData`] if a document cannot be
    ///   read. For a unique index the log is synced first, and a failure of
    ///   that fsync stops the database's writes, as after a failed commit; so
    ///   does a failure to sync the directory once the definition is saved, and
    ///   the index may or may not be there when the database is opened again.
    pub fn create_index(&self, name: &str, spec: IndexSpec) -> Result<()> {
        let invalid = |reason: String| DbError::InvalidIndex {
            name: name.to_string(),
            reason,
        };
        secondary::validate_name(name).map_err(invalid)?;
        spec.validate()
            .map_err(|reason| invalid(reason.to_string()))?;
        let _writer = self.lock_writer();
        self.check_writable()?;
        let built = {
            let state = self.read_state();
            if state.secondary.contains(name) {
                return Err(DbError::IndexExists(name.to_string()));
            }
            let defs = [(name.to_string(), spec.clone())];
            let mut built = secondary::build(&defs, by_offset(&state))?;
            built.pop().map(|(_, index)| index)
        };
        if let Some(index) = built {
            let unique = spec.is_unique();
            let mut defs = self.read_state().secondary.specs();
            defs.push((name.to_string(), spec));
            if !secondary::definitions_fit(&defs) {
                return Err(invalid(
                    "the definitions of the indexes would be too large for open to read".into(),
                ));
            }
            // That no two documents share a value is true of the log as it is
            // now, and may not be of a log that a power failure cuts short of
            // commits that were not synced: they go first, or the definition
            // that survives them would keep the database from being opened.
            if unique {
                let files = Arc::clone(&self.read_state().files);
                self.sync_log(&files)?;
            }
            self.save_definitions(&defs)?;
            self.write_state().secondary.insert(name.to_string(), index);
        }
        Ok(())
    }

    /// Drops the secondary index `name`; false if there is none. The documents
    /// are not touched. An error leaves the index as it was, and like
    /// [`Database::create_index`] stops the database's writes if it is unknown
    /// what is on disk.
    pub fn drop_index(&self, name: &str) -> Result<bool> {
        let _writer = self.lock_writer();
        self.check_writable()?;
        let mut defs = self.read_state().secondary.specs();
        let before = defs.len();
        defs.retain(|(existing, _)| existing != name);
        if defs.len() == before {
            return Ok(false);
        }
        self.save_definitions(&defs)?;
        Ok(self.write_state().secondary.remove(name))
    }

    /// Replaces the file of index definitions with `defs`, so that a crash
    /// leaves the old file or the new one. The caller holds the writer mutex.
    ///
    /// Once the new file has its name, only a failed sync of the directory can
    /// go wrong, and which of the two files a reopen finds is unknown then. The
    /// indexes in memory stay as they were, so a write could break a unique
    /// index that is defined on disk, after which the database would not open:
    /// it stops writing instead, as after a compaction.
    fn save_definitions(&self, defs: &[(String, IndexSpec)]) -> Result<()> {
        let files = Arc::clone(&self.read_state().files);
        write_definitions_temp(&self.io, &files.write, &self.path, defs, true)?;
        let temp = secondary::temp_path_of(&self.path);
        let target = secondary::path_of(&self.path);
        if let Err(e) = self.io.rename(&temp, &target) {
            let _ = remove_file(&temp);
            return Err(e.into());
        }
        if let Err(e) = self.io.sync_dir(&target) {
            self.stop(format!(
                "the directory could not be synced after the index definitions were saved: {e}"
            ));
            return Err(e.into());
        }
        Ok(())
    }

    /// The secondary indexes, by name.
    pub fn indexes(&self) -> Vec<IndexInfo> {
        self.read_state().secondary.info()
    }

    /// The documents whose field in the index `name` is `value`, in order of
    /// id, as a [`Scan`] of the snapshot at the time of the call. Numbers are
    /// equal when their values are, whatever their types: `Int32(5)` finds a
    /// `Double(5.0)`. On a compound index the one value is the first field of
    /// the tuple, so this finds every document that has it, whatever its other
    /// fields are (see [`Database::find_by_values`]).
    ///
    /// # Errors
    ///
    /// [`DbError::NoSuchIndex`] if there is no index of that name.
    pub fn find_by(&self, name: &str, value: &Bson) -> Result<Scan> {
        self.find_by_values(name, std::slice::from_ref(value))
    }

    /// The documents of a compound index (see [`IndexSpec::fields`]) whose
    /// tuple starts with `values`: all of the values for an exact match, or
    /// the first few for everything that shares them, in order of the rest of
    /// the tuple and then of id. No values at all is the whole index. More
    /// values than the index has fields is an [`DbError::InvalidIndex`].
    pub fn find_by_values(&self, name: &str, values: &[Bson]) -> Result<Scan> {
        self.scan_index_prefixed(name, values, ..)
    }

    /// The documents whose value in the index `name` is within `bounds`, in
    /// order of that value and then of id; `.rev()` reads them the other way.
    /// The result is a [`Scan`] of the snapshot at the time of the call, like
    /// that of [`Database::range`], and a bounded range that is empty or
    /// backwards is an empty scan.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("scores.sdb"))?;
    /// db.create_index("by_score", IndexSpec::field("score"))?;
    /// for (id, score) in [("a", 10), ("b", 30), ("c", 20), ("d", 30)] {
    ///     db.insert(doc! { "_id": id, "score": score })?;
    /// }
    ///
    /// // Scores 20 to 30, highest first.
    /// let ids: Vec<String> = db
    ///     .scan_index("by_score", Bson::Int32(20)..=Bson::Int32(30))?
    ///     .rev()
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(ids, ["d", "b", "c"]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`DbError::NoSuchIndex`] if there is no index of that name.
    pub fn scan_index<R: RangeBounds<Bson>>(&self, name: &str, bounds: R) -> Result<Scan> {
        self.scan_index_prefixed(name, &[], bounds)
    }

    /// The documents of a compound index whose tuple starts with `prefix` and
    /// whose next value is within `bounds`, in order of the tuple and then of
    /// id; `scan_index` is this with an empty `prefix`. The `prefix` must be
    /// shorter than the number of fields, or `bounds` unbounded, and the scan
    /// is a snapshot like that of [`Database::scan_index`].
    ///
    /// # Errors
    ///
    /// [`DbError::NoSuchIndex`], and [`DbError::InvalidIndex`] if `prefix` is
    /// longer than the tuple or leaves no field for `bounds`.
    pub fn scan_index_prefixed<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: R,
    ) -> Result<Scan> {
        let state = self.read_state();
        let ids = state.secondary.range(name, prefix, &bounds)?;
        let entries = Taken::from_ids(&state.index, &ids);
        Ok(Scan::new(Arc::clone(&state.files), entries))
    }

    /// The first `n` documents of [`Database::scan_index`] for the same
    /// `bounds`, in the same order (`.rev()` reads them the other way). The
    /// mirror of [`Database::scan_index_last`]: it walks the index from the
    /// start of the range and copies `n` entries, where
    /// `scan_index(..).take(n)` first copies every entry of the range, so the
    /// first few of a large index cost the same as of a small one. The scan is
    /// a snapshot like that of [`Database::scan_index`], and `.raw()` works.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("scores.sdb"))?;
    /// db.create_index("by_score", IndexSpec::field("score"))?;
    /// for (id, score) in [("a", 30), ("b", 10), ("c", 20), ("d", 10)] {
    ///     db.insert(doc! { "_id": id, "score": score })?;
    /// }
    /// // The two lowest scores, ties in order of id.
    /// let lowest: Vec<String> = db
    ///     .scan_index_first("by_score", .., 2)?
    ///     .map(|item| item.map(|(id, _)| id))
    ///     .collect::<Result<_>>()?;
    /// assert_eq!(lowest, ["b", "d"]);
    /// assert!(db.scan_index_first("missing", .., 2).is_err());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`DbError::NoSuchIndex`].
    pub fn scan_index_first<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        bounds: R,
        n: usize,
    ) -> Result<Scan> {
        let state = self.read_state();
        let ids = state.secondary.range_first(name, &[], &bounds, n)?;
        let entries = Taken::from_entries(
            ids.into_iter()
                .filter_map(|id| state.index.get_key_value(id)),
        );
        Ok(Scan::new(Arc::clone(&state.files), entries))
    }

    /// The last `n` documents of [`Database::scan_index`] for the same
    /// `bounds`, still in the order of the value and then of the id (`.rev()`
    /// gives the newest first). `scan_index(..).rev().take(n)` copies every
    /// entry of the range before it returns the first of them; this walks
    /// back from the end of the range and copies `n`, so the latest few of a
    /// large index cost the same as of a small one.
    pub fn scan_index_last<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        bounds: R,
        n: usize,
    ) -> Result<Scan> {
        let state = self.read_state();
        let ids = state.secondary.range_last(name, &[], &bounds, n)?;
        let entries = Taken::from_entries(
            ids.into_iter()
                .filter_map(|id| state.index.get_key_value(id)),
        );
        Ok(Scan::new(Arc::clone(&state.files), entries))
    }

    /// How many documents [`Database::find_by`] would return, without reading
    /// any of them.
    pub fn count_by(&self, name: &str, value: &Bson) -> Result<usize> {
        self.count_index(name, value.clone()..=value.clone())
    }

    /// How many entries [`Database::scan_index`] would return for `bounds`,
    /// without reading any document: a walk over the index, not over the
    /// file. In a multikey index a document counts once for each of its
    /// elements in the range.
    pub fn count_index<R: RangeBounds<Bson>>(&self, name: &str, bounds: R) -> Result<usize> {
        self.read_state().secondary.count(name, &[], &bounds)
    }

    /// How many entries [`Database::scan_index_prefixed`] would return for
    /// `prefix` and `bounds`, without reading any document or copying the
    /// range: a walk over the index, as [`Database::count_index`] is for an
    /// index of one field.
    pub fn count_index_prefixed<R: RangeBounds<Bson>>(
        &self,
        name: &str,
        prefix: &[Bson],
        bounds: R,
    ) -> Result<usize> {
        self.read_state().secondary.count(name, prefix, &bounds)
    }

    /// The ids [`Database::find_by`] would return, without reading any
    /// document.
    pub fn ids_by(&self, name: &str, value: &Bson) -> Result<Vec<String>> {
        self.index_ids(name, value.clone()..=value.clone())
    }

    /// The ids [`Database::scan_index`] would return for `bounds`, in the same
    /// order, without reading any document.
    ///
    /// ```
    /// use bson::{Bson, doc};
    /// use segmentum::{Database, IndexSpec, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("events.sdb"))?;
    /// db.create_index("by_at", IndexSpec::field("at"))?;
    /// for at in [5, 1, 9, 3] {
    ///     db.insert(doc! { "_id": format!("e{at}"), "at": at })?;
    /// }
    /// assert_eq!(db.index_ids("by_at", Bson::Int32(2)..)?, ["e3", "e5", "e9"]);
    /// assert_eq!(db.count_index("by_at", ..Bson::Int32(5))?, 2);
    /// let latest = db.scan_index_last("by_at", .., 2)?;
    /// assert_eq!(latest.map(|i| i.map(|(id, _)| id)).collect::<Result<Vec<_>>>()?, ["e5", "e9"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn index_ids<R: RangeBounds<Bson>>(&self, name: &str, bounds: R) -> Result<Vec<String>> {
        let state = self.read_state();
        let ids = state.secondary.range(name, &[], &bounds)?;
        Ok(ids.into_iter().map(str::to_string).collect())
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

/// Shows the path and whether the database still accepts writes; it takes no
/// lock, so it can be printed from anywhere, a panic message included.
impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.path)
            .field("sync_on_write", &self.sync_on_write.load(Ordering::Relaxed))
            .field("stopped", &self.stopped.get())
            .finish_non_exhaustive()
    }
}

impl Drop for Database {
    /// Writes a snapshot on a best-effort basis (see [`Database::close`]):
    /// failure is ignored, and nothing is written if the log has grown by less
    /// than 64 KiB since the last one, or if the database
    /// stopped writing.
    fn drop(&mut self) {
        if self.read_only || self.closed.load(Ordering::Relaxed) || self.stopped.get().is_some() {
            return;
        }
        self.trim_preallocation();
        let len = self.read_state().len;
        if len.saturating_sub(self.snapshot_covered.load(Ordering::Relaxed))
            < DROP_SNAPSHOT_MIN_BYTES
        {
            return;
        }
        let _guard = self
            .checkpoint_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = self.write_snapshot();
    }
}

/// What compaction would write for `doc_count` live documents of
/// `live_bytes` encoded bytes: the header, the live records and the framing.
fn estimated_compacted_size(doc_count: usize, live_bytes: u64) -> u64 {
    let frames = doc_count.div_ceil(COMPACT_BATCH_OPS);
    HEADER_SIZE as u64 + (frames * FRAME_OVERHEAD) as u64 + live_bytes
}

/// Bytes of the file that compaction would not write again.
fn dead_bytes(state: &State) -> u64 {
    state.len.saturating_sub(estimated_compacted_size(
        state.index.len(),
        state.live_bytes,
    ))
}

/// Writes the definitions of the secondary indexes of the database at
/// `db_path` to a temporary file, flushed. `log` and `same_owner` say who may
/// read it, see [`Io::create_like`].
fn write_definitions_temp(
    io: &Io,
    log: &File,
    db_path: &Path,
    defs: &[(String, IndexSpec)],
    same_owner: bool,
) -> Result<()> {
    let bytes = secondary::encode_definitions(defs);
    let temp = secondary::temp_path_of(db_path);
    let result = (|| -> Result<()> {
        let file = io.create_like(log, &temp, same_owner)?;
        io.write_definitions(&file, &bytes)?;
        io.sync_all(&file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_file(&temp);
    }
    result
}

/// Every document of the state in the order of its place in the file, which is
/// what a build of an index reads fastest.
fn by_offset(state: &State) -> impl Iterator<Item = Result<(String, RawDocumentBuf)>> {
    let mut entries: Vec<(&String, &IndexEntry)> = state.index.iter().collect();
    entries.sort_unstable_by_key(|(_, entry)| entry.offset);
    Scan::new(
        Arc::clone(&state.files),
        Taken::from_entries(entries.into_iter()),
    )
    .raw()
}

/// The entries whose key starts with `prefix`, in key order.
fn prefix_entries<'a>(
    index: &'a Index,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a String, &'a IndexEntry)> {
    index
        .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .take_while(move |(id, _)| id.starts_with(prefix))
}

/// The smallest string that is greater than every string that starts with
/// `prefix`, as an exclusive upper bound; unbounded if there is none (an empty
/// prefix, or one made of `char::MAX` only). Keys compare bytewise, which for
/// UTF-8 is code point order, so replacing the last character that has a
/// successor by that successor, and dropping what follows it, gives the bound.
fn prefix_end(prefix: &str) -> Bound<String> {
    let mut end = prefix.to_string();
    while let Some(c) = end.pop() {
        let next = match c {
            '\u{D7FF}' => Some('\u{E000}'),
            char::MAX => None,
            c => char::from_u32(c as u32 + 1),
        };
        if let Some(next) = next {
            end.push(next);
            return Bound::Excluded(end);
        }
    }
    Bound::Unbounded
}

/// The last `n` entries within `bounds`, in key order. `bounds` must not be
/// one that `BTreeMap::range` panics on (see [`range_is_empty`]).
fn last_entries(index: &Index, bounds: (Bound<&str>, Bound<&str>), n: usize) -> Taken {
    let mut entries: Vec<(&String, &IndexEntry)> =
        index.range::<str, _>(bounds).rev().take(n).collect();
    entries.reverse();
    Taken::from_entries(entries.into_iter())
}

fn copied_bound<'a>(bound: Bound<&&'a str>) -> Bound<&'a str> {
    match bound {
        Bound::Included(s) => Bound::Included(*s),
        Bound::Excluded(s) => Bound::Excluded(*s),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// True for bounds that `BTreeMap::range` would panic on (start after end, or
/// both ends excluded at the same key) and for nothing else.
fn range_is_empty(bounds: (Bound<&str>, Bound<&str>)) -> bool {
    use Bound::{Excluded, Included};
    match bounds {
        (Included(start), Included(end))
        | (Included(start), Excluded(end))
        | (Excluded(start), Included(end)) => start > end,
        (Excluded(start), Excluded(end)) => start >= end,
        _ => false,
    }
}

/// The documents of one snapshot, read lazily. Returned by
/// [`Database::scan_prefix`], [`Database::range`],
/// [`Database::scan_prefix_last`] and [`Database::range_last`].
///
/// An item is `Ok((id, document))`, or the error for that one document. It
/// owns everything it needs (the entries and the file they point into), so it
/// can be moved to another thread and outlives later commits and compactions.
/// Items come in key order from the front and in reverse key order from the
/// back (`.rev()`); both ends can be read from the same scan.
#[must_use = "a scan reads nothing until it is iterated"]
pub struct Scan {
    files: Arc<Files>,
    entries: Taken,
    /// The entries not yet returned are `entries.items[front..back]`.
    front: usize,
    back: usize,
    /// What was read ahead from the front (index 1) and from the back
    /// (index 0): see [`Gathered`].
    ahead: [Gathered; 2],
    /// How many entries the next read ahead takes from each end. It starts at
    /// one and doubles, so a scan that is dropped after a few items has read
    /// about as many documents as it returned.
    batch: [usize; 2],
    /// Where a window that holds several documents is read to.
    scratch: Vec<u8>,
}

/// The most a scan reads ahead in one call when documents lie together.
const READ_AHEAD: usize = 64 * 1024;

/// Two documents of a read ahead are read with one call when the bytes between
/// them are no more than this: the extra bytes cost less than another call,
/// and on a cold file they are in the pages that are read anyway.
const GATHER_GAP: u64 = 4096;

/// The most bytes of the file one call of a read ahead reads.
const GATHER_WINDOW: u64 = 1 << 20;

/// The most bytes of documents a read ahead holds, and the most entries it
/// takes (a document larger than the first is read on its own).
const GATHER_BYTES: u64 = 2 << 20;
const GATHER_ENTRIES: usize = 16 * 1024;

/// The put operations of a run of entries of a scan, read ahead: the entries
/// are sorted by their place in the file and the ones that lie close together
/// are read with one call, however far apart they are in key order, and the
/// bytes are kept in key order for the scan to take from.
#[derive(Default)]
struct Gathered {
    /// The entries `lo..hi` of the scan are held.
    lo: usize,
    hi: usize,
    /// The operations, one after the other in key order.
    buf: Vec<u8>,
    /// Where in `buf` the operation of entry `lo + k` starts, or `NOT_READ`
    /// if its read failed (it is then read again on its own, which reports
    /// the error for that document alone).
    at: Vec<usize>,
}

const NOT_READ: usize = usize::MAX;

/// The fewest ids in a run for `Taken::from_ids` to walk the primary index
/// along it instead of looking each id up.
const DENSE_RUN_MIN: usize = 64;

/// A run is walked when it is at least one in this many of the documents: the
/// walk then passes at most this many entries for each one it takes, at a
/// fraction of the cost of a lookup each.
const DENSE_RUN_SHARE: usize = 32;

/// The entries a scan took from the index, in key order, with all their ids
/// in one buffer. Taking them under the read lock is then a copy of the bytes
/// of the ids, with no allocation per id, and a scan that is dropped early, as
/// `.rev().take(n)` is, never allocates the ids it did not return.
#[derive(Default)]
struct Taken {
    ids: String,
    /// Where each id ends in `ids` (it starts where the one before ends), and
    /// its entry.
    items: Vec<(usize, IndexEntry)>,
}

impl Taken {
    /// The entries of `ids`, in their order, for those that are in `index`.
    ///
    /// Looking up an id costs a descent of the tree with a cache miss for each
    /// key it compares. The ids an index gives are in order of id within one
    /// value, so when such a run is a good part of the database its entries are
    /// read by walking the primary index once along the run, which costs a few
    /// nanoseconds for each entry it passes instead.
    fn from_ids(index: &Index, ids: &[&str]) -> Self {
        let mut taken = Taken::default();
        let mut start = 0;
        while start < ids.len() {
            let mut end = start + 1;
            while end < ids.len() && ids[end - 1] < ids[end] {
                end += 1;
            }
            let run = &ids[start..end];
            if run.len() >= DENSE_RUN_MIN && run.len() * DENSE_RUN_SHARE >= index.len() {
                let bounds = (Bound::Included(run[0]), Bound::Included(run[run.len() - 1]));
                let mut walk = index.range::<str, _>(bounds).peekable();
                for id in run {
                    while walk.next_if(|(key, _)| key.as_str() < *id).is_some() {}
                    if let Some((key, entry)) = walk.next_if(|(key, _)| key.as_str() == *id) {
                        taken.ids.push_str(key);
                        taken.items.push((taken.ids.len(), *entry));
                    }
                }
            } else {
                for id in run {
                    if let Some((key, entry)) = index.get_key_value(*id) {
                        taken.ids.push_str(key);
                        taken.items.push((taken.ids.len(), *entry));
                    }
                }
            }
            start = end;
        }
        taken
    }

    fn from_entries<'a>(entries: impl Iterator<Item = (&'a String, &'a IndexEntry)>) -> Self {
        let mut taken = Taken::default();
        for (id, entry) in entries {
            taken.ids.push_str(id);
            taken.items.push((taken.ids.len(), *entry));
        }
        taken
    }

    fn id(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.items[i - 1].0 };
        &self.ids[start..self.items[i].0]
    }

    fn into_ids(self) -> Vec<String> {
        (0..self.items.len())
            .map(|i| self.id(i).to_string())
            .collect()
    }

    /// The length in the file of the put operation of item `i`.
    fn op_len(&self, i: usize) -> u64 {
        put_op_len(self.id(i).len(), self.items[i].1.size as usize) as u64
    }
}

impl Scan {
    fn new(files: Arc<Files>, entries: Taken) -> Self {
        Scan {
            files,
            front: 0,
            back: entries.items.len(),
            entries,
            ahead: Default::default(),
            batch: [1, 1],
            scratch: Vec::new(),
        }
    }

    /// Item `i` as the scan returns it, its document checked and then made
    /// into a `T` by `decode`.
    fn item<T: Decode>(&mut self, i: usize, forward: bool) -> Result<(String, T)> {
        let id = self.entries.id(i).to_string();
        let entry = self.entries.items[i].1;
        self.read(i, &id, entry, forward).map(|doc| (id, doc))
    }

    /// The same scan, giving each document as the BSON bytes stored in the
    /// file instead of a decoded [`Document`]: see [`RawScan`].
    pub fn raw(self) -> RawScan {
        RawScan(self)
    }

    /// Reads the document of entry `i`, from what was read ahead when it is
    /// there. Otherwise the next entries in the direction of reading are read
    /// ahead (see [`Scan::gather`]).
    fn read<T: Decode>(
        &mut self,
        i: usize,
        id: &str,
        entry: IndexEntry,
        forward: bool,
    ) -> Result<T> {
        let side = usize::from(forward);
        if !(self.ahead[side].lo..self.ahead[side].hi).contains(&i) {
            self.gather(i, forward);
        }
        let held = &self.ahead[side];
        if (held.lo..held.hi).contains(&i) {
            let at = held.at[i - held.lo];
            if at != NOT_READ {
                let len = self.entries.op_len(i) as usize;
                return T::decode(checked_document(&held.buf[at..at + len], id, entry)?);
            }
        }
        read_checked(self.files.reader(), id, entry)
    }

    /// Reads ahead the entries from `i` on in the direction of reading, as many
    /// as `batch` says (at most [`GATHER_ENTRIES`] and [`GATHER_BYTES`] of
    /// documents). They are read in the order of their place in the file, and
    /// documents that lie within [`GATHER_GAP`] of each other, up to
    /// [`GATHER_WINDOW`] bytes, are read with one call: documents written in
    /// key order come many to a call, and so do the documents of a prefix
    /// whose ids were written in random order, which a file of modest size
    /// holds in every few pages. A read that fails leaves its documents to be
    /// read on their own.
    fn gather(&mut self, i: usize, forward: bool) {
        let side = usize::from(forward);
        let want = self.batch[side];
        self.batch[side] = (want * 2).min(GATHER_ENTRIES);
        let (lo, hi) = if forward {
            (i, (i + want).min(self.back))
        } else {
            ((i + 1).saturating_sub(want).max(self.front), i + 1)
        };
        // Cut where the bytes reach the limit, in the direction of reading
        // (the first entry always stays).
        let mut total = 0u64;
        let mut taken = 0;
        for k in 0..hi - lo {
            let j = if forward { lo + k } else { hi - 1 - k };
            let len = self.entries.op_len(j);
            if taken > 0 && total + len > GATHER_BYTES {
                break;
            }
            total += len;
            taken += 1;
        }
        let (lo, hi) = if forward {
            (lo, lo + taken)
        } else {
            (hi - taken, hi)
        };

        let held = &mut self.ahead[side];
        held.lo = lo;
        held.hi = hi;
        held.buf.clear();
        held.buf.resize(total as usize, 0);
        held.at.clear();
        // Each operation: its place in the file, its length and its slot
        // (where it goes in `buf`, which is in key order).
        let mut places: Vec<(u64, usize, usize)> = Vec::with_capacity(hi - lo);
        let mut starts: Vec<usize> = Vec::with_capacity(hi - lo);
        let mut start = 0usize;
        for j in lo..hi {
            let len = self.entries.op_len(j) as usize;
            held.at.push(NOT_READ);
            places.push((self.entries.items[j].1.offset, len, j - lo));
            starts.push(start);
            start += len;
        }
        places.sort_unstable_by_key(|&(offset, _, _)| offset);

        let reader = self.files.reader();
        let mut k = 0;
        while k < places.len() {
            let window_lo = places[k].0;
            let mut window_hi = window_lo + places[k].1 as u64;
            let mut e = k + 1;
            while e < places.len() {
                let (offset, len, _) = places[e];
                let new_hi = window_hi.max(offset + len as u64);
                if offset > window_hi + GATHER_GAP || new_hi - window_lo > GATHER_WINDOW {
                    break;
                }
                window_hi = new_hi;
                e += 1;
            }
            if e == k + 1 {
                let (_, len, slot) = places[k];
                let to = starts[slot];
                if read_exact_at(reader, &mut held.buf[to..to + len], window_lo).is_ok() {
                    held.at[slot] = to;
                }
            } else if places[k..e]
                .windows(2)
                .all(|w| w[1].0 == w[0].0 + w[0].1 as u64 && w[1].2 == w[0].2 + 1)
            {
                // The documents are next to each other in the file, in key
                // order (a compacted file): they land in `buf` as they are
                // read, with no copy.
                let first = places[k].2;
                let to = starts[first];
                let span = (window_hi - window_lo) as usize;
                if read_exact_at(reader, &mut held.buf[to..to + span], window_lo).is_ok() {
                    for &(_, _, slot) in &places[k..e] {
                        held.at[slot] = starts[slot];
                    }
                }
            } else {
                self.scratch.resize((window_hi - window_lo) as usize, 0);
                if read_exact_at(reader, &mut self.scratch, window_lo).is_ok() {
                    for &(offset, len, slot) in &places[k..e] {
                        let from = (offset - window_lo) as usize;
                        let to = starts[slot];
                        held.buf[to..to + len].copy_from_slice(&self.scratch[from..from + len]);
                        held.at[slot] = to;
                    }
                }
            }
            k = e;
        }
    }

    /// The ids of the documents not yet read, each with the size in bytes of
    /// its BSON document, in the order the scan would have returned them;
    /// `.rev()` works here too. No document is read: the sizes are those the
    /// index holds, and the size is what `find(id)?.to_vec()` would be long.
    /// The scan's hold on the file is released.
    ///
    /// ```
    /// use bson::doc;
    /// use segmentum::{Database, Result};
    ///
    /// # fn main() -> Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let db = Database::open(dir.path().join("blobs.sdb"))?;
    /// db.insert(doc! { "_id": "blob/a", "data": "x".repeat(100) })?;
    /// db.insert(doc! { "_id": "blob/b", "data": "y".repeat(900) })?;
    ///
    /// let sizes: Vec<(String, u32)> = db.scan_prefix("blob/").ids_and_sizes().collect();
    /// assert_eq!(sizes[0].0, "blob/a");
    /// let total: u64 = sizes.iter().map(|(_, size)| u64::from(*size)).sum();
    /// assert!(total > 1000);
    /// # Ok(())
    /// # }
    /// ```
    pub fn ids_and_sizes(
        self,
    ) -> impl DoubleEndedIterator<Item = (String, u32)> + ExactSizeIterator + Send {
        let Scan {
            entries,
            front,
            back,
            ..
        } = self;
        (front..back).map(move |i| (entries.id(i).to_string(), entries.items[i].1.size))
    }
}

impl Iterator for Scan {
    type Item = Result<(String, Document)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.front == self.back {
            return None;
        }
        self.front += 1;
        Some(self.item(self.front - 1, true))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.back - self.front;
        (left, Some(left))
    }
}

impl DoubleEndedIterator for Scan {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front == self.back {
            return None;
        }
        self.back -= 1;
        Some(self.item(self.back, false))
    }
}

impl ExactSizeIterator for Scan {}

/// Once it has returned `None`, from either end, it keeps doing so.
impl std::iter::FusedIterator for Scan {}

/// Shows how many documents the scan has left to return.
impl fmt::Debug for Scan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scan")
            .field("remaining", &(self.back - self.front))
            .finish_non_exhaustive()
    }
}

/// A [`Scan`] that gives each document as the BSON bytes stored in the file,
/// made by [`Scan::raw`]. Nothing else changes: the same documents in the same
/// order, read ahead the same way, and every record's checksum verified. What
/// is saved is decoding each document into a [`Document`], most of the cost of
/// a scan of small documents; reading a field or two from each
/// [`RawDocumentBuf`] is much cheaper.
///
/// ```
/// use bson::doc;
/// use segmentum::{Database, Result};
///
/// # fn main() -> Result<()> {
/// # let dir = tempfile::tempdir().unwrap();
/// let db = Database::open(dir.path().join("rawscan.sdb"))?;
/// db.insert(doc! { "_id": "task/1", "state": "done" })?;
/// db.insert(doc! { "_id": "task/2", "state": "queued" })?;
/// db.insert(doc! { "_id": "task/3", "state": "queued" })?;
///
/// let mut queued = Vec::new();
/// for item in db.scan_prefix("task/").raw() {
///     let (id, raw) = item?;
///     if raw.get_str("state")? == "queued" {
///         queued.push(id);
///     }
/// }
/// assert_eq!(queued, ["task/2", "task/3"]);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a scan reads nothing until it is iterated"]
pub struct RawScan(Scan);

impl Iterator for RawScan {
    type Item = Result<(String, RawDocumentBuf)>;

    fn next(&mut self) -> Option<Self::Item> {
        let scan = &mut self.0;
        if scan.front == scan.back {
            return None;
        }
        scan.front += 1;
        Some(scan.item(scan.front - 1, true))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for RawScan {
    fn next_back(&mut self) -> Option<Self::Item> {
        let scan = &mut self.0;
        if scan.front == scan.back {
            return None;
        }
        scan.back -= 1;
        Some(scan.item(scan.back, false))
    }
}

impl ExactSizeIterator for RawScan {}

/// Once it has returned `None`, from either end, it keeps doing so.
impl std::iter::FusedIterator for RawScan {}

/// Reads the put operation `entry` points to, unchecked.
fn read_put_op(file: &File, id: &str, entry: IndexEntry) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; put_op_len(id.len(), entry.size as usize)];
    read_exact_at(file, &mut buf, entry.offset)?;
    Ok(buf)
}

/// Reads and verifies the document `entry` points to, as a `T`.
fn read_checked<T: Decode>(file: &File, id: &str, entry: IndexEntry) -> Result<T> {
    let buf = read_put_op(file, id, entry)?;
    let bytes = checked_document(&buf, id, entry)?.bytes;
    let start = bytes.as_ptr() as usize - buf.as_ptr() as usize;
    let end = start + bytes.len();
    T::decode_owned(id, buf, start..end)
}

/// The bytes of a document whose record has been verified, and its id, which
/// an error of decoding them names.
struct Checked<'a> {
    id: &'a str,
    bytes: &'a [u8],
}

/// Verifies the put operation `buf` (the bytes `entry` points to) and returns
/// the document in it.
fn checked_document<'a>(buf: &'a [u8], id: &'a str, entry: IndexEntry) -> Result<Checked<'a>> {
    match check_put_op(buf, id, entry.size as usize) {
        Ok(bytes) => Ok(Checked { id, bytes }),
        Err(reason) => Err(DbError::CorruptedData {
            offset: entry.offset,
            reason: format!("{reason} (document '{id}')"),
        }),
    }
}

/// What a read makes of a document's checked bytes: a [`Document`], or the
/// bytes themselves as a [`RawDocumentBuf`].
trait Decode: Sized {
    fn decode(doc: Checked<'_>) -> Result<Self>;

    /// The same from `buf[at]`, where `buf` was read for this document alone
    /// and can be reused.
    fn decode_owned(id: &str, buf: Vec<u8>, at: std::ops::Range<usize>) -> Result<Self> {
        Self::decode(Checked {
            id,
            bytes: &buf[at],
        })
    }
}

impl Decode for Document {
    fn decode(doc: Checked<'_>) -> Result<Self> {
        decode::decode(doc.bytes).map_err(|e| e.of_document(Some(doc.id.to_string())))
    }
}

impl Decode for RawDocumentBuf {
    fn decode(doc: Checked<'_>) -> Result<Self> {
        Ok(RawDocumentBuf::from_bytes(doc.bytes.to_vec())?)
    }

    fn decode_owned(_id: &str, mut buf: Vec<u8>, at: std::ops::Range<usize>) -> Result<Self> {
        buf.truncate(at.end);
        buf.drain(..at.start);
        Ok(RawDocumentBuf::from_bytes(buf)?)
    }
}

/// What [`recover`] found.
struct Recovered {
    index: Index,
    len: u64,
    id: u64,
    /// The last frame of the log after recovery (the header for an empty log).
    tail: Tail,
    recovery: Option<Recovery>,
    report: OpenReport,
    /// Length of the snapshot file that was used, 0 if none was.
    snapshot_len: u64,
    /// The snapshot file beside the log does not belong to the log as it is
    /// now, or was not looked at: see [`Database::discard_unused_snapshot`].
    snapshot_stale: bool,
}

/// Why a snapshot that exists was not used.
enum Unusable {
    /// Its bytes, or the log that it had to be checked against, could not be
    /// read. It may still be the snapshot of this log, so it is kept: the
    /// next open reads it again.
    Unread(String),
    /// It was read, and belongs to another file or to a history this log no
    /// longer has.
    Stale(String),
}

impl Unusable {
    fn reason(self) -> String {
        match self {
            Unusable::Unread(reason) | Unusable::Stale(reason) => reason,
        }
    }
}

/// The tail of a log that has a header and no frame.
fn header_tail(header: &[u8; HEADER_SIZE]) -> Tail {
    Tail {
        frame_start: 0,
        anchor: u32::from_le_bytes(header[HEADER_SIZE - 4..].try_into().unwrap()),
    }
}

/// Reads the snapshot next to `path` and checks it against the log: the same
/// database id, a covered end inside the file, and a complete, verifying frame
/// that ends exactly there and has the checksum the snapshot recorded (or, for
/// an empty log, the header with that checksum). `Ok(None)` means there is no
/// snapshot file; `Err` is why one that exists is not used.
fn load_snapshot(
    file: &File,
    path: &Path,
    header: &[u8; HEADER_SIZE],
    id: u64,
    file_len: u64,
) -> std::result::Result<Option<Snapshot>, Unusable> {
    let bytes = match std::fs::read(snapshot::path_of(path)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Unusable::Unread(format!(
                "the snapshot file could not be read: {e}"
            )));
        }
    };
    let snap = snapshot::decode(&bytes).map_err(|e| Unusable::Stale(e.to_string()))?;
    drop(bytes);
    check_snapshot_against_log(&snap, file, header, id, file_len)?;
    Ok(Some(snap))
}

fn check_snapshot_against_log(
    snap: &Snapshot,
    file: &File,
    header: &[u8; HEADER_SIZE],
    id: u64,
    file_len: u64,
) -> std::result::Result<(), Unusable> {
    let stale = |reason: &str| Err(Unusable::Stale(reason.to_string()));
    if snap.id != id {
        return stale("the snapshot belongs to another database file (different id)");
    }
    if snap.covered > file_len {
        return stale("the snapshot covers more than the file holds");
    }
    if snap.covered == HEADER_SIZE as u64 {
        return if snap.tail == header_tail(header) {
            Ok(())
        } else {
            stale("the snapshot's anchor is not the header's checksum")
        };
    }
    let io = |e: std::io::Error| {
        Unusable::Unread(format!(
            "the log could not be read to check the snapshot: {e}"
        ))
    };
    let mut head = [0u8; FRAME_HEADER_SIZE];
    read_exact_at(file, &mut head, snap.tail.frame_start).map_err(io)?;
    let Ok(total) = declared_frame_len(&head) else {
        return stale("no frame starts where the snapshot says its last frame does");
    };
    if snap.tail.frame_start + total as u64 != snap.covered {
        return stale("the snapshot's covered end is not the end of a frame");
    }
    let mut bytes = vec![0u8; total];
    read_exact_at(file, &mut bytes, snap.tail.frame_start).map_err(io)?;
    let Ok(frame) = Frame::parse(&bytes) else {
        return stale("the frame at the snapshot's covered end does not verify");
    };
    if frame.crc() != snap.tail.anchor {
        return stale("the frame at the snapshot's covered end is not the one it recorded");
    }
    Ok(())
}

/// Checks the header and rebuilds the index, from a snapshot if there is a
/// matching one and by walking the frames otherwise, and returns it with the
/// length of the file. An empty file becomes a new database.
///
/// A frame is applied only if its trailer checksum and every operation
/// checksum verify. At the first frame that does not, the rest of the file
/// is searched for a valid frame. If there is one, committed data would be
/// lost by cutting the file, so open fails with a corruption error that
/// names the offset. Otherwise nothing valid follows: the bad frame is a
/// write a crash cut short, and the file is truncated to the last good
/// frame so new frames never land behind garbage, after the bytes have been
/// saved to the sidecar.
fn recover(io: &Io, file: &File, path: &Path, options: &Options) -> Result<Recovered> {
    let fresh = |header: [u8; HEADER_SIZE]| Recovered {
        index: Index::new(),
        len: HEADER_SIZE as u64,
        id: header_id(&header),
        tail: header_tail(&header),
        recovery: None,
        report: OpenReport::default(),
        snapshot_len: 0,
        snapshot_stale: false,
    };
    let file_len = file.metadata()?.len();
    if options.read_only && file_len < HEADER_SIZE as u64 {
        // Writing the header is for a writer to do.
        return Err(DbError::NotADatabase);
    }
    if file_len == 0 {
        return Ok(fresh(write_header(io, file, path)?));
    }

    let mut header = [0u8; HEADER_SIZE];
    if file_len <= HEADER_SIZE as u64 {
        let short = &mut header[..file_len as usize];
        read_exact_at(file, short, 0)?;
        // Creation was interrupted before the header was complete (a prefix of
        // a header), or on a file system that extends the file before the
        // bytes land (only zeros, no longer than a header): no frame can have
        // been written yet, so nothing is lost by writing the header again.
        if is_interrupted_creation(short) {
            if options.read_only {
                return Err(DbError::NotADatabase);
            }
            log::warn!(
                "{}: rewriting an incomplete header ({file_len} bytes).",
                path.display()
            );
            return Ok(fresh(write_header(io, file, path)?));
        }
        if file_len < HEADER_SIZE as u64 {
            return Err(DbError::NotADatabase);
        }
    }
    read_exact_at(file, &mut header, 0)?;
    let id = check_header(&header)?;

    let mut report = OpenReport::default();
    let mut index = Index::new();
    let mut start = HEADER_SIZE as u64;
    let mut tail = header_tail(&header);
    let mut snapshot_len = 0;
    // A snapshot that was not looked at tells nothing about its history, so it
    // is treated as stale; one that could not be read may still be this log's.
    let mut snapshot_stale = options.full_walk;
    if !options.full_walk {
        match load_snapshot(file, path, &header, id, file_len) {
            Ok(Some(snap)) => {
                report.snapshot_offset = Some(snap.covered);
                report.snapshot_entries = snap.index.len();
                start = snap.covered;
                snapshot_len = snap.file_len;
                tail = snap.tail;
                index = snap.index;
            }
            Ok(None) => {}
            Err(unusable) => {
                snapshot_stale = matches!(unusable, Unusable::Stale(_));
                let reason = unusable.reason();
                log::debug!("Ignoring the snapshot: {reason}.");
                report.snapshot_ignored = Some(reason);
            }
        }
    }

    let walk = walk_frames(file, file_len, start, |pos, frame| {
        report.frames_replayed += 1;
        tail = Tail {
            frame_start: pos,
            anchor: frame.crc(),
        };
        apply_frame(&mut index, pos, frame);
    })?;
    report.bytes_replayed = walk.valid_end - start;

    let mut recovery = None;
    let mut len = file_len;
    if let Some(reason) = walk.failure {
        match find_frame_after(file, walk.valid_end + 1, file_len)? {
            Search::Found(next) => {
                return Err(DbError::CorruptedData {
                    offset: walk.valid_end,
                    reason: format!(
                        "{reason}; a valid frame follows at offset {next}, so this is damage in the middle of the file and not a torn write"
                    ),
                });
            }
            Search::TooAmbiguous => {
                return Err(DbError::CorruptedData {
                    offset: walk.valid_end,
                    reason: ambiguous_reason(reason),
                });
            }
            Search::NotFound => {}
        }
        let found = if options.read_only {
            ignored_tail(file, walk.valid_end, file_len)?
        } else {
            cut_tail(io, file, path, walk.valid_end, file_len)?
        };
        log::warn!(
            "{}: {} {} bytes that do not verify at the end of the log (offset {}): {reason}.{}",
            path.display(),
            if options.read_only { "ignored" } else { "cut" },
            found.bytes_cut,
            found.offset,
            match &found.sidecar {
                Some(sidecar) => format!(" They are saved in {}.", sidecar.display()),
                None if found.all_zero => " They were all zero.".to_string(),
                None => String::new(),
            }
        );
        recovery = Some(found);
        len = walk.valid_end;
    }
    log::info!("Index rebuild finished. {} entries loaded.", index.len());
    Ok(Recovered {
        index,
        len,
        id,
        tail,
        recovery,
        report,
        snapshot_len,
        snapshot_stale,
    })
}

/// Applies the operations of the frame at `pos` to the index.
fn apply_frame(index: &mut Index, pos: u64, frame: &Frame) {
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
}

/// What a read-only open reports for a tail that does not verify: nothing is
/// saved or cut, and the bytes stay in the file.
fn ignored_tail(file: &File, offset: u64, file_len: u64) -> Result<Recovery> {
    Ok(Recovery {
        offset,
        bytes_cut: file_len - offset,
        all_zero: range_is_zero(file, offset, file_len)?,
        sidecar: None,
    })
}

/// Removes the bytes from `offset` to the end of the file. They are saved to
/// the sidecar file first, unless they are all zero, and nothing is cut if
/// saving fails.
fn cut_tail(io: &Io, file: &File, path: &Path, offset: u64, file_len: u64) -> Result<Recovery> {
    let all_zero = range_is_zero(file, offset, file_len)?;
    let sidecar = if all_zero {
        None
    } else {
        let target = sidecar_path(path);
        save_range(io, file, offset, file_len, &target)?;
        Some(target)
    };
    io.set_len(file, offset)?;
    io.sync_all(file)?;
    Ok(Recovery {
        offset,
        bytes_cut: file_len - offset,
        all_zero,
        sidecar,
    })
}

/// Writes the header of a new database, with a new id, into an empty (or
/// header-less) file and returns it.
fn write_header(io: &Io, file: &File, path: &Path) -> Result<[u8; HEADER_SIZE]> {
    let header = encode_header(new_database_id());
    io.set_len(file, 0)?;
    io.write_header(file, &header)?;
    io.sync_all(file)?;
    io.sync_dir(path)?;
    Ok(header)
}

/// Writes a complete, synced and locked copy of the live documents to
/// `compact_path` and returns it with its index and length. The database file
/// itself is not touched, so a failure or a crash at any point leaves it
/// intact.
fn write_compacted(
    state: &State,
    compact_path: &Path,
    io: &Io,
) -> Result<(Arc<Files>, Index, u64, Tail)> {
    let new_file = io.create_like(&state.files.write, compact_path, true)?;
    lock_data_file(&new_file, false)?;

    // Copy live records in key order, so that in the new file the documents
    // of a prefix or a range lie next to each other and a scan reads them
    // many to a call. The source is read with positional reads, one per run
    // of records that lie close together.
    let src = state.files.reader();
    let mut out = BufWriter::with_capacity(COMPACT_BUF, io.writer(&new_file));
    // A compacted file is a different file: every offset has moved. It gets
    // its own id, never the old one.
    let id = loop {
        let id = new_database_id();
        if id != state.files.id {
            break id;
        }
    };
    let header = encode_header(id);
    out.write_all(&header)?;
    let mut tail = header_tail(&header);
    let mut out_pos = HEADER_SIZE as u64;
    // The entries come in key order, so the index is built from them in one
    // pass at the end (see `BTreeMap::from_iter`) instead of by inserts.
    let mut new_entries: Vec<(String, IndexEntry)> = Vec::with_capacity(state.index.len());

    // Records that lie close together in the old file are read with one call,
    // as a scan reads them: a run is a record and the ones after it, in key
    // order, for as long as the span they cover stays mostly records.
    let mut window: Vec<u8> = Vec::new();
    let mut run: Vec<(&String, &IndexEntry)> = Vec::new();
    let mut frame = FrameBuilder::new();
    // Documents of the frame being built: key, offset in the frame, size.
    let mut pending: Vec<(&String, usize, u32)> = Vec::new();
    let mut entries = state.index.iter().peekable();
    while let Some(first) = entries.next() {
        let len = put_op_len(first.0.len(), first.1.size as usize) as u64;
        let (mut lo, mut hi, mut useful) = (first.1.offset, first.1.offset + len, len);
        run.clear();
        run.push(first);
        while let Some(&(next_id, next)) = entries.peek() {
            let len = put_op_len(next_id.len(), next.size as usize) as u64;
            let (new_lo, new_hi) = (lo.min(next.offset), hi.max(next.offset + len));
            let span = new_hi - new_lo;
            if span > READ_AHEAD as u64 || span > 2 * (useful + len) + 4096 {
                break;
            }
            (lo, hi, useful) = (new_lo, new_hi, useful + len);
            run.push((next_id, next));
            entries.next();
        }
        io.check("compaction read")?;
        window.resize((hi - lo) as usize, 0);
        read_exact_at(src, &mut window, lo)?;

        for &(id, entry) in &run {
            let op_len = put_op_len(id.len(), entry.size as usize);
            let from = (entry.offset - lo) as usize;
            let op = &window[from..from + op_len];
            // Never copy a record that does not verify: re-framing it would
            // give damaged data a fresh, valid checksum.
            check_put_op(op, id, entry.size as usize).map_err(|reason| {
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
                    &mut new_entries,
                    &mut out_pos,
                    &mut tail,
                )?;
            }
            let offset = frame.push_encoded(op)?;
            pending.push((id, offset, entry.size));
        }
    }
    if frame.operation_count() > 0 {
        write_frame(
            frame,
            &mut pending,
            &mut out,
            &mut new_entries,
            &mut out_pos,
            &mut tail,
        )?;
    }
    out.flush()?;
    drop(out);

    // The new file's contents must be on disk before the rename makes it
    // the database.
    io.sync_all(&new_file)?;
    io.check("open readers")?;
    let readers = open_readers(compact_path, &new_file)?;
    Ok((
        Arc::new(Files {
            write: new_file,
            readers,
            id,
            _lock: state.files._lock.clone(),
        }),
        new_entries.into_iter().collect(),
        out_pos,
        tail,
    ))
}

/// Reads the snapshot next to a file for [`verify_handle`]: the decoded
/// snapshot if it is structurally sound and belongs to this file, otherwise the
/// status that says why not.
fn snapshot_candidate(path: &Path, id: u64) -> std::result::Result<Snapshot, SnapshotStatus> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(SnapshotStatus::Absent),
        Err(e) => {
            return Err(SnapshotStatus::Ignored {
                reason: format!("the snapshot file could not be read: {e}"),
            });
        }
    };
    let ignored = |reason: &str| SnapshotStatus::Ignored {
        reason: reason.to_string(),
    };
    let snap = snapshot::decode(&bytes).map_err(ignored)?;
    if snap.id != id {
        return Err(ignored(
            "the snapshot belongs to another database file (different id)",
        ));
    }
    Ok(snap)
}

/// Builds the indexes that `defs`, the definitions beside the database at
/// `path`, define over the documents of `state`.
fn build_indexes(
    path: &Path,
    defs: &[(String, IndexSpec)],
    state: &State,
) -> Result<Vec<(String, secondary::Built)>> {
    secondary::build(defs, by_offset(state)).map_err(|e| match e {
        DbError::UniqueViolation { index, id } => DbError::InvalidIndex {
            name: index,
            reason: format!(
                "the documents break it (document '{id}' is one of two with the same value); \
                 delete {} to open the database without indexes",
                secondary::path_of(path).display()
            ),
        },
        // A document that does not verify, which the walk at open did not see
        // because a snapshot covered it. Without the indexes the database
        // opens and the other documents can be read, so the way out is worth
        // naming; the damaged document is reported by `verify`.
        DbError::CorruptedData { offset, reason } => DbError::CorruptedData {
            offset,
            reason: format!(
                "{reason}; it was read to build the secondary indexes, so delete {} \
                 to open the database without them",
                secondary::path_of(path).display()
            ),
        },
        other => other,
    })
}

/// What a report says of index definitions with which `open` fails with
/// `error`; that they could not be read is an error of the check.
fn definitions_problem(error: DbError) -> Result<VerifyProblem> {
    let reason = match error {
        DbError::Io(e) => return Err(e.into()),
        DbError::CorruptedData { reason, .. } => reason,
        other => other.to_string(),
    };
    Ok(VerifyProblem {
        offset: 0,
        kind: ProblemKind::IndexDefinitions,
        reason,
    })
}

/// Walks the file behind `file`, up to `file_len`, and builds a
/// [`VerifyReport`]. `snapshot_path` is where the snapshot of this file would
/// be; if it holds one that open would use, the index the walk builds is
/// compared with it at the offset it covers. The index of the whole log goes
/// into `whole` if there is one.
fn verify_handle(
    file: &File,
    file_len: u64,
    snapshot_path: &Path,
    mut whole: Option<&mut Index>,
) -> Result<VerifyReport> {
    let mut report = VerifyReport {
        format_version: 0,
        database_id: None,
        snapshot: SnapshotStatus::Absent,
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

    if file_len <= HEADER_SIZE as u64 {
        let mut short = [0u8; HEADER_SIZE];
        let short = &mut short[..file_len as usize];
        read_exact_at(file, short, 0)?;
        // What `open` would write the header for, as it does: no data was lost.
        if is_interrupted_creation(short) {
            report.problem = Some(VerifyProblem {
                offset: 0,
                kind: ProblemKind::TornTail,
                reason: "the header was never completely written (an interrupted creation)".into(),
            });
            return Ok(report);
        }
        if file_len < HEADER_SIZE as u64 {
            report.problem = Some(header_problem("file is shorter than the header".into()));
            return Ok(report);
        }
    }
    let mut header = [0u8; HEADER_SIZE];
    read_exact_at(file, &mut header, 0)?;
    let id = match check_header(&header) {
        Ok(id) => id,
        Err(e) => {
            report.problem = Some(header_problem(e.to_string()));
            return Ok(report);
        }
    };
    report.database_id = Some(id);
    report.format_version = FORMAT_VERSION;

    // The snapshot is compared while the walk passes the offset it covers, so
    // that the log is read once. The index is only built if there is a
    // snapshot to compare it with.
    let mut candidate = match snapshot_candidate(snapshot_path, id) {
        Ok(snap) => Some(snap),
        Err(status) => {
            report.snapshot = status;
            None
        }
    };
    let mut index = Index::new();
    let mut last = header_tail(&header);
    let mut decided: Option<SnapshotStatus> = None;
    if let Some(snap) = &candidate
        && snap.covered == HEADER_SIZE as u64
    {
        decided = Some(compare_snapshot(snap, &index, last));
    }
    let walk = walk_frames(file, file_len, HEADER_SIZE as u64, |pos, frame| {
        report.frames += 1;
        for op in frame.ops() {
            report.operations += 1;
            match op.kind {
                OpKind::Put => report.puts += 1,
                OpKind::Delete => report.deletes += 1,
            }
        }
        if let Some(whole) = &mut whole {
            apply_frame(whole, pos, frame);
        }
        let Some(snap) = candidate.as_ref().filter(|_| decided.is_none()) else {
            return;
        };
        let end = pos + frame.len() as u64;
        if pos >= snap.covered {
            return;
        }
        apply_frame(&mut index, pos, frame);
        last = Tail {
            frame_start: pos,
            anchor: frame.crc(),
        };
        if end == snap.covered {
            decided = Some(compare_snapshot(snap, &index, last));
        } else if end > snap.covered {
            decided = Some(SnapshotStatus::Ignored {
                reason: "the snapshot's covered end is inside a frame of the log".into(),
            });
        }
    })?;
    report.verified_bytes = walk.valid_end;
    if let Some(snap) = candidate.take() {
        report.snapshot = decided.unwrap_or(SnapshotStatus::Ignored {
            reason: if snap.covered > walk.valid_end {
                "the snapshot covers more than the verified part of the file".into()
            } else {
                "the snapshot's covered end is not at a frame boundary of the log".into()
            },
        });
    }
    if let Some(reason) = walk.failure {
        let (kind, reason) = match find_frame_after(file, walk.valid_end + 1, file_len)? {
            Search::Found(next) => (
                ProblemKind::Corruption,
                format!("{reason}; a valid frame follows at offset {next}"),
            ),
            Search::TooAmbiguous => (ProblemKind::Corruption, ambiguous_reason(reason)),
            Search::NotFound => (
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

/// Compares a snapshot with the index the log has at the offset it covers.
/// `last` is the last frame before that offset.
fn compare_snapshot(snap: &Snapshot, index: &Index, last: Tail) -> SnapshotStatus {
    if snap.tail != last {
        return SnapshotStatus::Ignored {
            reason: "the frame at the snapshot's covered end is not the one it recorded".into(),
        };
    }
    if snap.index == *index {
        SnapshotStatus::Agrees {
            covered_offset: snap.covered,
            entries: snap.index.len(),
        }
    } else {
        let reason = snap
            .index
            .iter()
            .zip(index.iter())
            .find(|(a, b)| a != b)
            .map(|((key, _), (other, _))| {
                format!("the snapshot and the log differ at key '{key}' (log: '{other}')")
            })
            .unwrap_or_else(|| {
                format!(
                    "the snapshot has {} entries and the log {}",
                    snap.index.len(),
                    index.len()
                )
            });
        SnapshotStatus::Disagrees { reason }
    }
}

/// Writes a finished compaction frame and indexes the documents it holds.
fn write_frame(
    frame: FrameBuilder,
    pending: &mut Vec<(&String, usize, u32)>,
    out: &mut impl Write,
    entries: &mut Vec<(String, IndexEntry)>,
    out_pos: &mut u64,
    tail: &mut Tail,
) -> Result<()> {
    let bytes = frame.finish();
    out.write_all(&bytes)?;
    *tail = Tail {
        frame_start: *out_pos,
        anchor: u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()),
    };
    for (id, offset, size) in pending.drain(..) {
        entries.push((
            id.clone(),
            IndexEntry {
                offset: *out_pos + offset as u64,
                size,
            },
        ));
    }
    *out_pos += bytes.len() as u64;
    Ok(())
}

/// Serializes a document to BSON bytes, if it is one that can be read back.
fn serialize(doc: &Document) -> Result<Vec<u8>> {
    if !decode::document_fits(doc) {
        return Err(DbError::NestedTooDeeply {
            id: document_id(doc)?,
            max: decode::MAX_DOCUMENT_DEPTH,
        });
    }
    doc.to_vec()
        .map_err(|e| DbError::InvalidDocument(e.to_string()))
}

#[cfg(test)]
mod concurrency_tests;

#[cfg(test)]
mod fault_tests;

#[cfg(all(test, unix))]
mod power_loss_tests;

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
        let db = Database::open(&db_path)?;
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
        let db2 = Database::open(&db_path)?;
        assert!(db2.find(&id1)?.is_some());
        assert!(db2.find(&id2)?.is_none());

        Ok(())
    }

    #[test]
    fn test_insert_duplicate_id_fails() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_dup.sdb");
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

        let result = db.find("nonexistent-id")?;
        assert_eq!(result, None);

        Ok(())
    }

    #[test]
    fn test_update_nonexistent_fails() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_update.sdb");
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

        let result = db.delete("nonexistent")?;
        assert!(!result);

        Ok(())
    }

    #[test]
    fn test_compact_empty_database() -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_compact_empty.sdb");
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
            let db = Database::open(&db_path)?;
            for i in 0..10 {
                let id = db.insert(doc! { "value": i })?;
                ids.push(id);
            }
            assert_eq!(db.count(), 10);
        }

        // Reopen and verify index is rebuilt correctly
        {
            let db = Database::open(&db_path)?;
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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
        let db = Database::open(&db_path)?;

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
