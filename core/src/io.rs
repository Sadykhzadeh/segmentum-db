//! The file operations of the write path, behind one type.
//!
//! In a normal build `Io` does nothing but call the operating system. In a
//! test build every call is a numbered point at which a test can make the
//! operation fail, and for a write also leave half of it behind, so that the
//! fault-injection tests can walk every point of an open, a commit or a
//! compaction and check what the files and the database look like afterwards.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use crate::fileio::write_all_at;

#[cfg(test)]
use std::collections::BTreeSet;
#[cfg(test)]
use std::sync::{Arc, Mutex, PoisonError};

/// What a test asks the next operations to do.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Injection {
    /// Operations seen since the last [`Io::reset`].
    pub seen: usize,
    /// Indexes (in order of `seen`) of the operations that fail.
    pub fail: BTreeSet<usize>,
    /// A failing write first writes half of its bytes.
    pub partial: bool,
    /// The names of the operations seen, in order.
    pub log: Vec<&'static str>,
    /// What the operations that succeeded did, in order, if a test asked for it.
    #[cfg(unix)]
    pub trace: Option<Vec<Traced>>,
}

/// One operation that succeeded, as the power-loss tests need to know it. Files
/// are told apart by their inode numbers.
#[cfg(all(test, unix))]
#[derive(Clone, Debug)]
pub(crate) enum Traced {
    /// The file was opened, or made, and is `len` bytes long now.
    Open {
        path: std::path::PathBuf,
        inode: u64,
        len: u64,
    },
    Write {
        inode: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    SetLen {
        inode: u64,
        len: u64,
    },
    Sync {
        inode: u64,
    },
    Rename {
        from: std::path::PathBuf,
        to: std::path::PathBuf,
    },
    Remove {
        path: std::path::PathBuf,
    },
    SyncDir,
}

#[cfg(all(test, unix))]
fn inode(file: &File) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&file.metadata().unwrap())
}

/// The clones of an `Io` share what a test asked of it, so that a test can keep
/// one while a database that does not open drops the other.
#[derive(Clone, Default)]
pub(crate) struct Io {
    #[cfg(test)]
    injection: Arc<Mutex<Injection>>,
}

/// The error an injected failure returns.
#[cfg(test)]
fn injected(what: &str) -> io::Error {
    io::Error::other(format!("injected failure: {what}"))
}

impl Io {
    /// Registers one operation. `Err(partial)` means it must fail; `partial`
    /// says whether a write should leave half of itself behind first.
    #[cfg(test)]
    fn point(&self, what: &'static str) -> std::result::Result<(), bool> {
        let mut inj = self
            .injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let index = inj.seen;
        inj.seen += 1;
        inj.log.push(what);
        if inj.fail.contains(&index) {
            Err(inj.partial)
        } else {
            Ok(())
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    fn point(&self, _what: &'static str) -> std::result::Result<(), bool> {
        Ok(())
    }

    /// Adds an operation that succeeded to the trace, if a test wants one.
    #[cfg(all(test, unix))]
    fn trace(&self, operation: impl FnOnce() -> Traced) {
        let mut inj = self
            .injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(trace) = &mut inj.trace {
            trace.push(operation());
        }
    }

    /// A point that has no operation of its own: a test can fail it to stand
    /// for an error in code that is not worth wrapping (a read, say).
    pub fn check(&self, what: &'static str) -> io::Result<()> {
        #[cfg(test)]
        if self.point(what).is_err() {
            return Err(injected(what));
        }
        #[cfg(not(test))]
        let _ = (self.point(what), what);
        Ok(())
    }

    /// Writes all of `buf` at `offset`. A failure can leave part of it behind.
    pub fn write_all_at(&self, file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
        self.write_named("write frame", file, buf, offset)
    }

    /// Writes the zeros a writer extends its file with ahead of the log.
    pub fn preallocate(&self, file: &File, zeros: &[u8], offset: u64) -> io::Result<()> {
        self.write_named("preallocate", file, zeros, offset)
    }

    /// Writes the header of a new database.
    pub fn write_header(&self, file: &File, header: &[u8]) -> io::Result<()> {
        self.write_named("write header", file, header, 0)
    }

    /// Writes a whole snapshot file from its start.
    pub fn write_snapshot(&self, file: &File, buf: &[u8]) -> io::Result<()> {
        self.write_named("write snapshot", file, buf, 0)
    }

    /// Writes a whole file of index definitions from its start.
    pub fn write_definitions(&self, file: &File, buf: &[u8]) -> io::Result<()> {
        self.write_named("write index definitions", file, buf, 0)
    }

    fn write_named(
        &self,
        what: &'static str,
        file: &File,
        buf: &[u8],
        offset: u64,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Err(partial) = self.point(what) {
            if partial {
                let _ = write_all_at(file, &buf[..buf.len() / 2], offset);
            }
            return Err(injected(what));
        }
        #[cfg(not(test))]
        let _ = self.point(what);
        write_all_at(file, buf, offset)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Write {
            inode: inode(file),
            offset,
            bytes: buf.to_vec(),
        });
        Ok(())
    }

    pub fn set_len(&self, file: &File, len: u64) -> io::Result<()> {
        self.check("set_len")?;
        file.set_len(len)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::SetLen {
            inode: inode(file),
            len,
        });
        Ok(())
    }

    pub fn sync_data(&self, file: &File) -> io::Result<()> {
        self.check("sync_data")?;
        file.sync_data()?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Sync { inode: inode(file) });
        Ok(())
    }

    pub fn sync_all(&self, file: &File) -> io::Result<()> {
        self.check("sync_all")?;
        file.sync_all()?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Sync { inode: inode(file) });
        Ok(())
    }

    pub fn open(&self, options: &OpenOptions, path: &Path) -> io::Result<File> {
        self.check("open")?;
        let file = options.open(path)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Open {
            path: path.to_path_buf(),
            inode: inode(&file),
            len: file.metadata().unwrap().len(),
        });
        Ok(file)
    }

    /// Creates the file at `path`, in place of one that is there, for bytes
    /// taken from the file behind `like`: whoever may not read that one cannot
    /// read this one either, from the moment it exists. With `same_owner` it is
    /// also given to the owner of that file, whose database it belongs to;
    /// without, it is the caller's own, as a copy is.
    pub fn create_like(&self, like: &File, path: &Path, same_owner: bool) -> io::Result<File> {
        // An old file may belong to somebody else, who then decides who may read
        // it, and handles that were opened when more was allowed still work.
        if cfg!(unix) && path.is_file() {
            self.remove(path)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let like = like.metadata()?;
            let file = self.open(options.mode(like.mode() & 0o777), path)?;
            copy_access(&file, &like, same_owner)?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            // A new file takes its access rules from the directory.
            let _ = (like, same_owner);
            self.open(&options, path)
        }
    }

    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.check("rename")?;
        std::fs::rename(from, to)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Rename {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
        Ok(())
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        self.check("remove")?;
        std::fs::remove_file(path)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::Remove {
            path: path.to_path_buf(),
        });
        Ok(())
    }

    pub fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.check("sync directory")?;
        sync_parent_dir(path)?;
        #[cfg(all(test, unix))]
        self.trace(|| Traced::SyncDir);
        Ok(())
    }

    /// A `Write` over `file` that writes from the start of the file
    /// sequentially, for a buffered writer; each write is a point.
    pub fn writer<'a>(&'a self, file: &'a File) -> FileWriter<'a> {
        FileWriter {
            io: self,
            file,
            pos: 0,
        }
    }
}

/// Gives `file` the permissions of the file `like` describes and, with
/// `same_owner`, its owner and group as far as this process may. Another group
/// than that file's gets what everybody has, and the owner can always read and
/// write.
#[cfg(unix)]
fn copy_access(file: &File, like: &std::fs::Metadata, same_owner: bool) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};

    let mut made = file.metadata()?;
    if same_owner && (made.uid(), made.gid()) != (like.uid(), like.gid()) {
        // Only root may give a file to another user, but its owner may give it
        // to another group that he is in.
        if fchown(file, Some(like.uid()), Some(like.gid())).is_err() {
            let _ = fchown(file, None, Some(like.gid()));
        }
        made = file.metadata()?;
    }
    let mut mode = (like.mode() & 0o777) | 0o600;
    if made.gid() != like.gid() {
        mode = (mode & 0o707) | ((mode & 0o007) << 3);
    }
    if made.mode() & 0o777 != mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Flushes the directory entry of `path` so a rename into it survives a crash.
/// Windows cannot open a directory as a file; NTFS journals the rename itself.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// See [`Io::writer`].
pub(crate) struct FileWriter<'a> {
    io: &'a Io,
    file: &'a File,
    pos: u64,
}

impl Write for FileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io.write_named("write", self.file, buf, self.pos)?;
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl Io {
    /// Forgets what was seen and what was to fail.
    pub fn reset(&self) {
        *self
            .injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Injection::default();
    }

    /// Makes the operations with these indexes (counted from the last reset)
    /// fail.
    pub fn fail_at(&self, indexes: &[usize], partial: bool) {
        let mut inj = self
            .injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        inj.fail = indexes.iter().copied().collect();
        inj.partial = partial;
    }

    /// Stops injecting, keeping the record of what was seen.
    pub fn stop_failing(&self) {
        self.injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fail
            .clear();
    }

    /// Starts to record what every operation does.
    #[cfg(unix)]
    pub fn start_trace(&self) {
        self.injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .trace = Some(Vec::new());
    }

    /// What was done since [`Io::start_trace`].
    #[cfg(unix)]
    pub fn traced(&self) -> Vec<Traced> {
        self.injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .trace
            .clone()
            .unwrap_or_default()
    }

    pub fn seen(&self) -> usize {
        self.injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .seen
    }

    pub fn log(&self) -> Vec<&'static str> {
        self.injection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .log
            .clone()
    }
}
