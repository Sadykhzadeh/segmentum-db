# Segmentum DB

![Segmentum logo](./segmentum.png)

A lightweight embeddable document database written in Rust, demonstrating log-structured storage architecture inspired by industrial NoSQL systems.

## Features

- **Append-only architecture** - Every write is one commit frame, appended with a single write and (by default) one fsync
- **Atomic batches** - `WriteBatch` commits any number of inserts, updates and deletes as one frame: after a crash all of it is there or none of it
- **Checksums everywhere** - A CRC-32C on every operation and every frame; `find` never returns silently corrupted data, and `verify` checks the whole file
- **Crash recovery** - A torn write at the end of the file is detected on the next open and cut off, but never silently: the bytes are saved to a sidecar file and `Database::recovery()` reports the cut. Damage in the middle of the file is reported, never dropped
- **Versioned file format** - A signature, a format version and feature flags in a header; specified byte by byte in [FORMAT.md](./FORMAT.md)
- **Ordered in-memory index** - Lookup by ID, and prefix scans and ranges of IDs in key order for structured keys like `ws/<repo>/<id>`
- **Shareable between threads** - `Arc<Database>`: any number of readers while one writer commits; readers never wait for an fsync, and a batch becomes visible all at once
- **Manual compaction** - Garbage collection to reclaim disk space, crash-safe (temp file, fsync, atomic rename)
- **One process** - A lock file next to the database is locked while it is open; a second open fails instead of corrupting the log
- **BSON storage** - Efficient binary serialization
- **Data validation** - 16MB document limit, 256-byte ID limit; `_id` must be a string or an ObjectId (any other type is an error that names it, the id is never replaced)
- **Comprehensive error handling** - Detailed error messages with context

## Quick Start

Build and run the REPL:

```bash
cargo build --release
./target/release/cli --file mydata.sdb
```

Execute a script:

```bash
./target/release/cli --file shop.sdb --script examples/ecommerce.sdbl
```

## Using it as a library

Add both crates to `[dependencies]` in your `Cargo.toml`:

```toml
[dependencies]
bson = "3.1"
segmentum-core = "0.2.0"
```

```rust
use bson::doc;
use segmentum_core::{Database, Result};

fn main() -> Result<()> {
    let db = Database::open("mydata.sdb")?;
    let id = db.insert(doc! { "name": "Alice" })?;
    db.update(doc! { "_id": &id, "name": "Alice", "age": 31 })?;
    db.delete(&id)?;
    db.compact()?;
    Ok(())
}
```

Every write is flushed to disk before it returns. For a bulk load, either
commit the documents in batches (one fsync per batch), or call
`db.set_sync_on_write(false)` first and `db.sync()` once at the end; the
unsynced writes can be lost on power failure until then.

Tested with Rust 1.95.0 on Windows 11 and 1.98.1 on Linux. The CLI's
`rustyline` dependency does not build on every older toolchain, so no minimum
version is claimed.

### Batches

`insert`, `update` and `delete` are batches of one. To change several
documents together, collect the operations in a `WriteBatch` and commit it:

```rust
use bson::doc;
use segmentum_core::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let db = Database::open("mydata.sdb")?;

    // Two inserts that are written, and survive a crash, together.
    let mut batch = WriteBatch::new();
    let bolts = batch.insert(doc! { "item": "bolt", "stock": 100 })?;
    let nuts = batch.insert(doc! { "item": "nut", "stock": 40 })?;
    db.commit(batch)?;

    // Move stock between the two: both updates happen or neither does.
    let mut batch = WriteBatch::new();
    batch.update(doc! { "_id": &bolts, "item": "bolt", "stock": 90 });
    batch.update(doc! { "_id": &nuts, "item": "nut", "stock": 50 });
    db.commit(batch)?;

    // A batch is validated as a whole first: this one fails at operation 1,
    // and the delete before it is not applied.
    let mut batch = WriteBatch::new();
    batch.delete(bolts.as_str()).delete("no-such-id");
    assert!(db.commit(batch).is_err());

    let mut batch = WriteBatch::new();
    batch.delete(bolts).delete(nuts);
    db.commit(batch)
}
```

This program is `core/examples/batch_usage.rs`
(`cargo run -p segmentum-core --example batch_usage`), and `Database::commit`
carries a doc test of the same shape, so both are compiled and run by the test
suite.

- The whole batch is checked against the database and against its own earlier
  operations before anything is written. An insert of an existing id, an
  update or delete of a missing id, an oversized document or key: the error
  names the operation (`Batch operation 1 (delete) failed: ...`), nothing is
  written and the database is unchanged.
- Operations apply in the order they were added, so an insert, an update and a
  delete of the same id may share a batch.
- An empty batch writes nothing.
- `WriteBatch::insert` returns `Result<String>`: an `_id` that is neither a
  string nor an ObjectId is refused on the spot, naming its type, and the batch
  is left as it was. The same `_id` in an `update` fails the commit.
- A batch is limited to 64 MiB of encoded operations (`MAX_BATCH_BYTES`) and
  1,048,576 operations (`MAX_BATCH_OPERATIONS`).
- `WriteBatch` is a plain value that does not borrow the database, so you can
  read with `find` while you build one.

### Prefixes and ranges

Keys are ordered bytewise (for UTF-8 that is also code point order), so a
structured key such as `ws/<repo>/<id>` makes "everything under this prefix" a
contiguous run in the index. All of these take `&self` and work on a
consistent snapshot (see [Concurrency](#concurrency)):

| Call | Returns |
|------|---------|
| `scan_prefix(prefix)` | an iterator of `Result<(String, Document)>` in key order; an empty prefix scans everything, a prefix nothing matches is an empty iterator |
| `range(bounds)` | the same for a range of ids: `"a".."c"`, `"a"..="c"`, `"a"..`, `.."c"`, `..`, or a pair of `Bound`s; a backwards or empty range is empty, never a panic |
| `ids()`, `ids_with_prefix(prefix)` | the ids only, as a `Vec<String>`; no document is read |
| `count_prefix(prefix)` | the number of ids with that prefix; no document is read |
| `list()`, `get_all_documents()` | all ids, all documents, in key order |

Each scan item is its own `Result`: a document that fails its checksum is an
`Err` for that item and the iterator goes on, and `collect::<Result<Vec<_>>>()`
stops at the first one. The iterator owns its snapshot, so it can be moved to
another thread.

```rust
use std::sync::Arc;
use std::thread;

use bson::doc;
use segmentum_core::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let path = std::env::temp_dir().join("segmentum-scan-example.sdb");
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(Database::open(&path)?);

    // Keys with a structure: everything under one prefix is "one workspace".
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "ws/alpha/1", "state": "running" })?;
    batch.insert(doc! { "_id": "ws/alpha/2", "state": "queued" })?;
    batch.insert(doc! { "_id": "ws/beta/1", "state": "done" })?;
    db.commit(batch)?;

    // All documents under a prefix, in key order, as one snapshot.
    for item in db.scan_prefix("ws/alpha/") {
        let (id, document) = item?;
        println!("{id}: {}", document.get_str("state").unwrap_or("?"));
    }

    // Ids and counts read no documents at all.
    println!("{} under ws/", db.count_prefix("ws/"));
    println!("{:?}", db.ids_with_prefix("ws/beta/"));

    // A range of ids: everything from "ws/alpha/2" up to, not including, "ws/beta/".
    let ids: Vec<String> = db
        .range("ws/alpha/2".."ws/beta/")
        .map(|item| item.map(|(id, _)| id))
        .collect::<Result<_>>()?;
    println!("{ids:?}");

    // Readers in other threads never wait for the writer's fsync.
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let db = Arc::clone(&db);
            thread::spawn(move || db.scan_prefix("ws/").count())
        })
        .collect();
    db.insert(doc! { "_id": "ws/gamma/1", "state": "new" })?;
    for reader in readers {
        // Each reader saw a consistent snapshot: with or without the new document.
        let seen = reader.join().unwrap();
        assert!(seen == 3 || seen == 4);
    }

    drop(db);
    std::fs::remove_file(&path)?;
    Ok(())
}
```

This program is `core/examples/scan_usage.rs`
(`cargo run -p segmentum-core --example scan_usage`), and
`Database::scan_prefix` carries a doc test of the same calls.

## Concurrency

`Database` is `Send + Sync` and every method takes `&self`, so an
`Arc<Database>` can be used from as many threads as you like. One process opens
the file (a lock file guards it, see [The lock file](#the-lock-file)); inside it, any number of threads read while one writes.

```rust
use std::sync::Arc;
use bson::doc;
use segmentum_core::{Database, Result};

fn main() -> Result<()> {
    let db = Arc::new(Database::open("mydata.sdb")?);
    let reader = {
        let db = Arc::clone(&db);
        std::thread::spawn(move || db.count())
    };
    db.insert(doc! { "_id": "a" })?;
    let _seen = reader.join().unwrap();
    Ok(())
}
```

What is guaranteed:

- **One writer at a time.** `insert`, `update`, `delete`, `commit` and `compact`
  take turns on an internal mutex. A writer can wait for another writer; a
  reader never waits for one.
- **Readers never wait for an fsync.** A commit writes and syncs holding only
  the writer mutex. It takes the lock that guards the index for writing only
  for the short moment in which it applies the already durable frame. A reader
  takes that lock only to look an id up (or to copy a set of entries), and
  reads the document's bytes afterwards with positional reads (`pread` on Unix,
  `seek_read` on Windows, never the shared cursor), outside any lock.
- **Read committed, and durable.** A commit is visible to readers only after
  it is on stable storage (with `set_sync_on_write(false)`: after it was
  written; see above). A thread sees its own commit as soon as the call returns.
- **A batch is visible all at once.** The index is changed under one hold of
  the write lock, so `find`, `scan_prefix`, `range`, `ids`, `count_prefix` and
  the rest see a batch completely or not at all, never half of it.
- **A snapshot is a consistent set of entries, not a transaction.**
  `scan_prefix`, `range`, `ids`, `ids_with_prefix` and `get_all_documents` copy
  the matching entries under one hold of the read lock, so they describe the
  database at one moment. A scan then reads its documents lazily, each with its
  checksum verified, from the file that snapshot was taken from; commits,
  deletions and compactions that happen meanwhile do not change what it
  returns. Two calls are two moments: a scan followed by a `find` (or by
  another scan) can see different states, and nothing ties them together.
- **Compaction does not stop readers.** It runs under the writer mutex (writes
  wait), builds the new file while readers go on reading the old one, and then
  swaps the file and the index under the write lock, which is a pointer swap. A
  scan that is still running keeps its own handles to the old file, which stay
  readable until the scan is dropped, on Linux and on Windows. The old file's
  disk space is freed only then, and a scan that is kept alive also keeps the
  lock after the `Database` itself is dropped (the database cannot be opened
  again until the scan is gone).
- **A panic does not poison the database.** If a thread panics while it holds
  one of the locks, later calls carry on instead of panicking. That is safe
  because the state under each lock changes all at once: the end of the log
  moves only after a frame is durable, a frame that was written but not
  completed is cut back (also while the panicking thread unwinds), and the
  index is changed by plain inserts and removals that cannot panic.

What is not:

- **Snapshots cost time and memory in proportion to their size.** Copying the
  entries of a prefix that matches `k` documents holds the read lock for
  `O(k)` time and allocates the `k` ids. While it does, a commit that wants to
  apply its changes waits, and on platforms whose lock prefers a waiting
  writer, so do new readers. Single lookups hold the lock for a few
  nanoseconds. Ask for a prefix, not for everything, when the daemon is busy.
- **No fairness.** Writers queue on a standard mutex; there is no priority and
  no timeout. A reader that is slow to consume a scan holds only its own
  memory, not a lock.
- **Reads scale with threads, on Windows too, because every file has a pool of
  read handles.** Windows serves one request at a time on a synchronous file
  handle, so threads that read through one handle queue up in the kernel, and a
  read through a handle that is busy flushing waits for the flush. Writes and
  their fsync therefore have a handle of their own, and reads go through a
  pool of further handles to the same file, sized from the machine's
  parallelism (between 2 and 16); a thread always uses the same one, so up to
  that many reader threads never share a handle. This works because the lock
  is on a separate file: Windows enforces a lock on a file against every other
  handle, including the process's own. Compaction opens the pool of the new
  file before it swaps it in; scans and lookups that hold the old file keep
  its handles. Measured (release build, Windows 11, 12 logical processors,
  100,000 documents, median of 5 runs, `bench --concurrent`): see the table
  under [The lock file](#the-lock-file).
- **One process.** The lock file is held exclusively. There is no
  multi-process access, no async API, and a slow caller blocks only its own
  thread.

## Index snapshots and fast open

Opening a database walks and checksums the whole log to rebuild the index, which
costs time proportional to the size of the file (see the table below), and a
journal that only grows makes it worse. A **snapshot** is a side file,
`<name>.index`, with the index as of a known offset of the log; open loads it in
bulk and reads only the frames after it. [FORMAT.md](./FORMAT.md) specifies it
byte by byte.

When one is written:

- by `Database::checkpoint()`, at any time;
- by `Database::close()` on a clean shutdown, which returns the error if it
  fails (dropping the `Database` does the same on a best-effort basis and
  ignores failure, but only if the log has grown by 64 KiB or more since the last
  snapshot, because below that a full walk at the next open is faster than a
  snapshot written now);
- after every compaction, since a compacted file is a new file;
- automatically, after a commit, once the log has grown by
  `DEFAULT_CHECKPOINT_EVERY_BYTES` (32 MiB) since the last one. Change or turn
  it off with `Options::checkpoint_every_bytes(Some(n))` / `(None)` at open or
  `Database::set_checkpoint_every_bytes` later.

```rust
use segmentum_core::{Database, Options};

let db = Database::open_with("state.sdb", Options::new().checkpoint_every_bytes(Some(8 << 20)))?;
// ... run the daemon ...
db.close()?; // writes the snapshot; the next open reads no frame
```

When one is used: open uses the snapshot only if it is intact, carries this
file's database id, and ends exactly at the end of a frame that is in the log
with the checksum the snapshot recorded (that frame is read and verified in full
for the check). In every other case (absent, torn, damaged, from before a
compaction, from another database, from a later state of the same file, a
covered offset past the end or in the middle of a frame) it is ignored without
a word and the whole log is walked, so a bad snapshot can cost time and never
changes what the database returns. `Database::open_report()` says which way the
index was built, how many frames were replayed and why a snapshot that exists
was not used; `Options::full_walk(true)` ignores it on purpose.

What it costs: the index is serialised into memory under the shared lock that
readers use, so readers are not held up, and a commit that wants to apply its
changes waits for that copy (one allocation, a memory copy of about 60 bytes per
key). The log is then synced, and the snapshot is written to a temporary file,
synced, renamed over the old one and the directory synced, all without holding
any lock: readers and writers go on. The automatic snapshot is written by the
thread whose commit crossed the threshold, after it has released the writer
mutex, so that thread pays for the write and other writers do not wait for it.
Measured figures are in the table below.

**What it changes about integrity.** Without a snapshot, open walks and checks
every frame. With one, open does not read the part of the log the snapshot
covers, so damage there (a bit flipped by the disk, say) is not noticed at open.
It is noticed when the damaged record is read (`find` and scans verify the CRC of
each record they return, so wrong bytes are never returned) and by `verify()` and
`verify_file`, which always walk and check everything, and which also check that
a snapshot that exists agrees with the log (`VerifyReport::snapshot`). The
last frame the snapshot covers is verified at open, so a damaged final frame is
still found and cut as before. The tests flip every bit of a log with a
snapshot next to it and check exactly this: every flip is refused at open, cut
as a torn tail, or leaves an index whose reads are right or checksum errors and
whose `verify()` reports the damage. If you want the old guarantee at open,
open with `Options::full_walk(true)`, or run `verify()` after open.

## The lock file

Opening `shop.sdb` creates `shop.sdb.lock` next to it (empty; it is never
written to and never deleted) and takes an exclusive lock on it for as long as
the `Database` lives. A second `Database::open` of the same path, in the same or
another process, fails with an `Io` error of kind `WouldBlock` ("database file
is already open in another process or handle"). `Database::verify_file` takes a
shared lock on the same file, so it refuses a database that is open for writing
and does not mind other verifiers; a data file without a lock file (a backup
copy, say) is verified without one, and `verify_file` never creates it. A `Scan`
that outlives the `Database` keeps the lock until it is dropped.

What this protects against: two openers that use this library, from threads of
one process or from different processes on the same machine (a lock on a
local file; do not rely on it on network file systems). What it does not:
the data file itself is not locked, so a program that ignores the lock file and
opens `shop.sdb` for writing is not stopped, and neither are a backup tool or
an editor. Its writes can interleave with the database's and corrupt the log,
which the checksums will report (open and `find` fail), but not prevent. Copy
the data file only when the database is closed, or take the copy as a file
that `verify_file` accepts. Deleting the lock file while the database is open
lets a second opener create a new one and succeed, so do not. The lock file
used to be the data file itself (exclusive on Windows, advisory elsewhere); the
move is what allows several read handles on Windows.

Reads, 1, 4 and 8 reader threads, 100,000 documents, release build, Windows 11
(AMD Ryzen 5 9600X, 12 logical processors), medians of 5 runs, lookups per
second; the writer, when present, commits one document at a time with fsync:

| readers | idle, before | idle, after | with writer, before | with writer, after |
|--------:|-------------:|------------:|--------------------:|-------------------:|
| 1 | 175K | 166K | 151K | 127K |
| 4 | 106K | 358K | 95K | 261K |
| 8 | 105K | 423K | 92K | 289K |

On this machine run-to-run variation of the single-reader figure is larger
than the difference between the builds (the old build alone measured 162K to
223K in different runs), see the changelog for the interleaved comparison.

## Usage

### Interactive Mode

```
>> insert {"name": "Alice", "age": 30}
Inserted with id: 673a8f2b0000000000000001

>> select 673a8f2b0000000000000001
{ "name": "Alice", "age": 30, "_id": ObjectId("673a8f2b0000000000000001") }

>> update 673a8f2b0000000000000001 {"name": "Alice", "age": 31}
Updated doc 673a8f2b0000000000000001

>> delete 673a8f2b0000000000000001
Deleted doc 673a8f2b0000000000000001

>> select
╭──────────────────────────────┬───────────────────────────────────────────╮
│ _id                          │ fields                                    │
├──────────────────────────────┼───────────────────────────────────────────┤
│ user-1                       │ age: 31, name: "Alice"                    │
│ user-2                       │ age: 25, name: "Bob"                      │
│ user-3                       │ age: 35, name: "Charlie"                  │
│ user-4                       │ age: 28, name: "Diana"                    │
│ user-5                       │ age: 32, name: "Eve"                      │
╰──────────────────────────────┴───────────────────────────────────────────╯

Documents: 5

>> info
Database Statistics:
├─ Format version: 1
├─ Documents: 5
├─ File size: 2.34 KB (2400 bytes)
├─ Estimated size after compact: 1.56 KB (1600 bytes)
├─ Fragmentation: 33.3%
└─ 💡 Recommendation: Run 'compact' to reclaim 0.78 KB of space

>> compact
Compaction successful.
```

### Available Commands

- `insert <JSON>` - Insert a document
- `select` - Show all documents in tabular format (max 50)
- `select *` - Show ALL documents without limit
- `select <id>` - Find and display a specific document
- `scan <prefix>` - Show the documents whose id starts with `<prefix>`, in key order (first 50; `scan <prefix> *` shows all)
- `count <prefix>` - Count the documents whose id starts with `<prefix>`
- `update <id> <JSON>` - Update a document
- `delete <id>` - Delete a document
- `info` - Show database statistics, format version and fragmentation
- `verify` - Check the header and every checksum in the file (changes nothing)

From the shell, `cli --file mydata.sdb --verify` runs the same check without
opening the file as a database, so it works on a file that `open` refuses (a
damaged middle, a wrong version) and never cuts a torn tail. It prints the
report, or the first problem and a non-zero exit code.
- `compact` - Run garbage collection
- `help` - Show help message

### Script Mode

Create a script file (e.g., `commands.sdbl`):

```
insert {"_id": "post-1", "title": "Hello World"}
select post-1
compact
```

Run it:

```bash
./target/release/cli --file blog.sdb --script commands.sdbl
```

## Examples

See the `examples/` directory for ready-to-run scenarios:

- `blog.sdbl` - Blog post management
- `ecommerce.sdbl` - E-commerce catalog and orders
- `fragmentation_demo.sdbl` - Demonstrates fragmentation and compaction
- `error_handling_demo.sdbl` - Error handling showcase

Run an example:

```bash
./target/release/cli --file demo.sdb --script examples/fragmentation_demo.sdbl
```

## Architecture

This project demonstrates key concepts of log-structured storage:

- **Append-only writes** - All operations append to the end of the file
- **Ordered in-memory index** - Fast lookups without scanning the file, and a contiguous run of entries for every prefix
- **Fragmentation** - Old versions accumulate until compaction
- **Compaction** - Garbage collection that rewrites only live documents
- **Persistence** - Index is rebuilt from file on startup

### Durability and the file format

The file is a 32-byte header (signature, format version, feature flags, a random
64-bit database id, CRC-32C) followed by commit frames, each with its own header
checksum. [FORMAT.md](./FORMAT.md) specifies it byte
by byte, together with the exact recovery rule.

What is guaranteed:

- **Every write is one frame.** A single insert, update or delete, or a whole
  `WriteBatch`, is written with one `write` call and, with the default
  `sync_on_write`, one fsync. When the call returns `Ok` the frame is on stable
  storage (as far as the operating system and the drive honour fsync).
- **Batches are atomic.** After a crash or power loss a batch is either
  completely in the database or completely absent. A frame is applied on open
  only if its trailer checksum and the checksum of every operation in it
  verify.
- **Checksums on every record.** Each operation carries a CRC-32C and each
  frame a second one over its header and the operation checksums. Reading a
  document verifies its record, so `find` returns an error and never
  silently corrupted data. Open verifies every frame, and compaction verifies
  every document it copies instead of giving damaged data a fresh checksum.
- **A torn tail is cut off, and kept.** If the last frame was cut short by a
  crash (a cut header or body, a zero-filled tail, a frame that fails its
  checksums) and nothing valid follows it, open truncates the file to the last
  good frame and carries on with every earlier commit. Before it cuts, it
  writes the bytes it is about to remove to `<file name>.torn` next to the
  database (replacing an older one; skipped if they are all zero), and if that
  fails the open fails and the file is not touched. `Database::recovery()`
  returns what happened: the offset, the number of bytes, whether they were all
  zero and the sidecar's path.
- **Damage in the middle is reported, not dropped.** If a valid frame follows
  a bad one, a crash cannot be the cause. Open fails with a `CorruptedData`
  error that names the offset and leaves the file alone.
- **A failed write never leaves garbage in the middle of the log, and a
  database that cannot be sure of the end of its file stops writing.** If a
  frame cannot be written, the file is cut back to the last good end and the
  next commit can try again (a full disk, say). If the cut-back itself fails, or
  an fsync fails (so that the outcome of the frame is unknown, and after which
  an operating system may have dropped the data it could not write, which makes
  a second fsync or a read-back worthless as proof), or the directory sync after
  a compaction fails, the database stops accepting writes: every later write,
  `sync` and `compact` returns `DbError::WriteStopped` with the cause, and
  `Database::stopped()` says why. Reads keep working on what was committed.
  Drop the database and open it again: open checks the file and keeps or cuts
  the frame whose outcome was unknown, according to what is really on the disk.
  The tests make every file operation of a commit and of a compaction fail, one
  at a time and in neighbouring pairs, with half of a write left behind, and
  check that readers never see a failed commit, that the database is either
  fully usable with its file back at the last good end or stopped, and that
  after a reopen the state is the one before the call or the one after it and
  nothing else.
- **The format identifies itself.** Open refuses a file with a wrong signature
  (including files written by version 0.1, which have no header and are not
  readable; there is no converter), a different format version, feature flags it
  does not implement, or a damaged header.
- **`verify` checks everything without changing anything.**
  `Database::verify` and `Database::verify_file` (which works on a file that
  `open` refuses) walk the file, check every checksum and report the first
  problem, as a torn tail or as corruption. The CLI has a `verify` command.

What is not:

- **A damaged last frame is indistinguishable from a torn write**, so a
  flipped bit in the last frame costs that frame from the database (a batch is
  lost as a whole, never in part). The frame is not lost from the disk: it is in
  the `.torn` sidecar and `recovery()` reports the cut. Compaction writes frames
  of at most 100 operations to limit what that can cost. `verify_file` before
  `open` shows such a tail without cutting it.
- **The recovery search is bounded, and its cost is measured.** When a frame
  fails, the rest of the file is searched for a valid frame at every offset.
  Every frame header carries its own checksum, so an offset that does not start
  a frame is rejected after twelve bytes, and the search is a sequential pass
  over the rest of the file. Measured on a 1 GB file of 6.3 million documents
  in frames of 1000 (release build, warm cache, format before the header
  checksum): with damage near the start and valid frames behind it, the search
  ends at the next frame, in under a millisecond; with a valid first frame and
  1 GB of random bytes, zeros or a repeated byte behind it, so that the whole
  file is searched, `verify_file` takes 0.3 to 0.5 s; with a bit flipped in
  every one of the 6,271 frames, 0.5 s. `open` takes longer in those cases only
  because it then also saves the tail to the sidecar (1 to 7 s for 1 GB). A
  file crafted to have a valid frame header at every few bytes cannot make the
  search quadratic: the bytes of such candidates that the search verifies are
  capped at four times the size of what is left of the file, and past that the
  file is refused as damaged rather than cut. The tests build several such
  files at 16 to 72 MiB (a header every 16 bytes, frames that claim the maximum
  size, frames nested inside each other, a header-shaped pattern at every
  offset) and check open and `verify_file` against a stated time. `bench
  --recovery` repeats the measurement.
- **Unsynced writes.** With `set_sync_on_write(false)` the last commits can be
  lost on power failure until `sync()` is called, and the operating system may
  have written a later frame before an earlier one, in which case open reports
  corruption instead of recovering.
- **Checksums detect accidental damage**, not tampering. There is no
  encryption and no repair: damaged data is reported, not reconstructed.
- **The whole index lives in memory** (every key and an offset), and open reads
  and checksums the whole file, so memory and open time grow with the number
  of documents.
- **Single process.** The lock file is held exclusively while a `Database` is
  open; threads of that process share it (see [Concurrency](#concurrency)),
  other processes cannot.
- **No secondary indexes.** Documents are found by `_id`, and by prefix or
  range of `_id`; there is no query on other fields.
- **Space is reclaimed only by `compact`**, which you call yourself.

The format costs bytes: a one-document frame adds 23 bytes plus the key to the
BSON (frame header and trailer, and the operation's kind, lengths and
checksum), a document in a batch adds 11 bytes plus the key, and compaction
merges documents into frames of up to 100.

## Development

Run tests:

```bash
cargo test --all
```

Run linter:

```bash
cargo clippy --all -- -D warnings
```

Format code:

```bash
cargo fmt
```

## Testing

The project includes over 200 tests:

- Unit tests for all modules
- Integration tests for real-world scenarios
- Edge case coverage
- Error handling validation
- The file header: wrong signature, a 0.1 file, newer versions, unknown feature flags, a damaged checksum, short files
- Batches: validation errors that leave the file untouched, ordering, empty batches, the size and operation limits
- Integrity: every single-bit flip, every overwritten byte and every truncation point of a small database is applied to a copy of the file, and the result has to be an error or a state the database really passed through
- A seeded model test (thousands of random operations, batches, compactions and reopens, compared with a `BTreeMap` after every step, prefix scans and ranges included), and a multi-threaded variant in which several threads run their own sequences against their own prefixes while watchers check an invariant across keys in every snapshot
- Concurrency: readers against a committing writer with and without compactions, no snapshot ever seeing half of a batch, scans held across compactions, a reader that completes while a writer is stopped inside its fsync, poisoned locks, and the replaced file staying readable
- Crash recovery, compaction output and failure points, and `verify` on clean and damaged files
- The worked example in FORMAT.md, byte for byte

The benchmark in `core/examples/bench.rs` measures single and batched commits
(with and without fsync), open time, reads, compaction and file size per
document, and with `ws/...` keys: open time, memory per key, lookups from 1, 4
and 8 threads with and without a committing writer (with latencies), and prefix
scans. Every figure is the median of several runs; point `--dir` at the
disk you care about, because fsync cost is the disk's:

```bash
cargo run --release -p segmentum-core --example bench -- --dir /path/on/the/disk
cargo run --release -p segmentum-core --example bench -- --quick --runs 3
cargo run --release -p segmentum-core --example bench -- --concurrent
```

## Educational Value

This project demonstrates:

- Log-structured storage implementation
- Append-only architecture patterns
- In-memory indexing strategies
- Garbage collection via compaction
- BSON serialization/deserialization
- Comprehensive testing practices
- Rust best practices

## Repository

[https://github.com/Sadykhzadeh/segmentum-db](https://github.com/Sadykhzadeh/segmentum-db)
