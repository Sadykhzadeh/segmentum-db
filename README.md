# Segmentum DB

![Segmentum logo](./segmentum.png)

A lightweight embeddable document database written in Rust, demonstrating log-structured storage architecture inspired by industrial NoSQL systems.

## Features

- **Append-only architecture** - Safe, crash-resistant writes
- **In-memory indexing** - O(1) document lookup by ID
- **Manual compaction** - Garbage collection to reclaim disk space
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

## Usage

### Interactive Mode

```
>> insert {"name": "Alice", "age": 30}
Inserted with id: 673a8f2b0000000000000001

>> select 673a8f2b0000000000000001
{ "_id": ObjectId("673a8f2b0000000000000001"), "name": "Alice", "age": 30 }

>> update 673a8f2b0000000000000001 {"name": "Alice", "age": 31}
Updated doc 673a8f2b0000000000000001

>> delete 673a8f2b0000000000000001
Deleted doc 673a8f2b0000000000000001

>> select
╭──────────────────────────────┬───────────────────────────────────────────╮
│ _id                          │ fields                                    │
├──────────────────────────────┼───────────────────────────────────────────┤
│ user-1                       │ name: "Alice", age: 31                    │
│ user-2                       │ name: "Bob", age: 25                      │
│ user-3                       │ name: "Charlie", age: 35                  │
│ user-4                       │ name: "Diana", age: 28                    │
│ user-5                       │ name: "Eve", age: 32                      │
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

The project includes 141+ comprehensive tests:

- Unit tests for all modules
- Integration tests for real-world scenarios
- Edge case coverage
- Error handling validation

## Educational Value

This project demonstrates:

- Log-structured storage implementation
- Append-only architecture patterns
- In-memory indexing strategies
- Garbage collection via compaction
- BSON serialization/deserialization
- Production-ready error handling
- Comprehensive testing practices
- Rust best practices

## Repository

[https://github.com/Sadykhzadeh/segmentum-db](https://github.com/Sadykhzadeh/segmentum-db)
