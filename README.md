# Segmentum DB

![Segmentum logo](./segmentum.png)

A lightweight embeddable document database written in Rust, demonstrating log-structured storage architecture inspired by industrial NoSQL systems.

## Features

- **Append-only architecture** - Every write is one commit frame, appended with a single write and (by default) one fsync
- **Atomic batches** - `WriteBatch` commits any number of inserts, updates and deletes as one frame: after a crash all of it is there or none of it
- **Checksums everywhere** - A CRC-32C on every operation and every frame; `find` never returns silently corrupted data, and `verify` checks the whole file
- **Crash recovery** - A torn write at the end of the file is detected on the next open and cut off, but never silently: the bytes are saved to a sidecar file and `Database::recovery()` reports the cut. Damage in the middle of the file is reported, never dropped
- **Versioned file format** - A signature, a format version and feature flags in a header; specified byte by byte in [FORMAT.md](./FORMAT.md)
- **In-memory indexing** - O(1) document lookup by ID
- **Manual compaction** - Garbage collection to reclaim disk space, crash-safe (temp file, fsync, atomic rename)
- **Single writer** - The file is locked while open; a second open fails instead of corrupting the log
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
    let mut db = Database::open("mydata.sdb")?;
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
    let mut db = Database::open("mydata.sdb")?;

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
- **In-memory indexing** - Fast lookups without scanning the file
- **Fragmentation** - Old versions accumulate until compaction
- **Compaction** - Garbage collection that rewrites only live documents
- **Persistence** - Index is rebuilt from file on startup

### Durability and the file format

The file is a 32-byte header (signature, format version, feature flags,
CRC-32C) followed by commit frames. [FORMAT.md](./FORMAT.md) specifies it byte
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
- **Unsynced writes.** With `set_sync_on_write(false)` the last commits can be
  lost on power failure until `sync()` is called, and the operating system may
  have written a later frame before an earlier one, in which case open reports
  corruption instead of recovering.
- **Checksums detect accidental damage**, not tampering. There is no
  encryption and no repair: damaged data is reported, not reconstructed.
- **The whole index lives in memory** (every key and an offset), and open reads
  and checksums the whole file, so memory and open time grow with the number
  of documents.
- **Single process.** The file is locked exclusively while a `Database` is
  open; there is no concurrent access.
- **No secondary indexes.** Documents are found by `_id` only.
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
- A seeded model test (thousands of random operations, batches, compactions and reopens, compared with a `BTreeMap` after every step)
- Crash recovery, compaction output and failure points, and `verify` on clean and damaged files
- The worked example in FORMAT.md, byte for byte

The benchmark in `core/examples/bench.rs` measures single and batched commits
(with and without fsync), open time, reads, compaction and file size per
document. Every figure is the median of several runs; point `--dir` at the
disk you care about, because fsync cost is the disk's:

```bash
cargo run --release -p segmentum-core --example bench -- --dir /path/on/the/disk
cargo run --release -p segmentum-core --example bench -- --quick --runs 3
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
