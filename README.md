# Segmentum DB

![Segmentum logo](./segmentum.png)

A lightweight embeddable document database written in Rust, demonstrating log-structured storage architecture inspired by industrial NoSQL systems.

## Features

- **Append-only architecture** - Every write is appended and fsynced; a torn write at the end of the file is detected and discarded on the next open
- **In-memory indexing** - O(1) document lookup by ID
- **Manual compaction** - Garbage collection to reclaim disk space, crash-safe (temp file, fsync, atomic rename)
- **Single writer** - The file is locked while open; a second open fails instead of corrupting the log
- **BSON storage** - Efficient binary serialization
- **Data validation** - 16MB document limit, 256-char ID limit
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
segmentum-core = "0.1.1"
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

Every write is flushed to disk before it returns. For a bulk load, call
`db.set_sync_on_write(false)` first and `db.sync()` once at the end; the
unsynced writes can be lost on power failure until then. Requires Rust 1.89 or
newer (file locking from the standard library).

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
- `info` - Show database statistics and fragmentation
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

### File format and crash behaviour

The file is a sequence of records. A document record is a little-endian `u32`
length followed by that many bytes of BSON. A delete is a tombstone record: the
same prefix with the high bit set, followed by the id of the removed document.
Compaction drops tombstones along with superseded versions.

On open the log is replayed. If the last record is incomplete (cut length
prefix, cut body, zero-filled tail, or a final record that is not valid BSON),
it is treated as a torn write: it is dropped and the file is truncated to the
last complete record. A bad record that is followed by more data cannot come
from a torn write, so `open` returns a `CorruptedData` error and leaves the
file alone.

There are no per-record checksums, so a flipped bit inside a record body that
still parses as BSON is not detected.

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

The project includes over 140 tests:

- Unit tests for all modules
- Integration tests for real-world scenarios
- Edge case coverage
- Error handling validation
- Crash recovery: the log is cut at every byte offset and reopened, plus corrupted and zero-filled tails

A small benchmark (insert, get, update, compact, reopen) is in
`core/examples/bench.rs`:

```bash
cargo run --release -p segmentum-core --example bench -- 10000 100000
cargo run --release -p segmentum-core --example bench -- --sync 2000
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
