# The Segmentum guide

Everything Segmentum does, in detail: what it promises, how each part behaves, what it costs and how that was measured. For a short introduction, see the [README](./README.md). The API reference is on [docs.rs](https://docs.rs/segmentum), and the file format is specified in [FORMAT.md](./FORMAT.md).

- [What it guarantees, and what it does not](#what-it-guarantees-and-what-it-does-not)
- [Quick start](#quick-start)
- [Command line](#command-line)
- [Batches](#batches)
- [Prefixes and ranges](#prefixes-and-ranges)
- [Secondary indexes](#secondary-indexes)
- [Durability and recovery](#durability-and-recovery)
- [Concurrency](#concurrency)
- [Index snapshots and fast open](#index-snapshots-and-fast-open)
- [Automatic compaction and trimming](#automatic-compaction-and-trimming)
- [Online backup](#online-backup)
- [Change feed](#change-feed)
- [Reading from several processes](#reading-from-several-processes)
- [The lock file](#the-lock-file)
- [File format](#file-format)
- [Benchmark](#benchmark)
- [Building and testing](#building-and-testing)
- [Minimum supported Rust version](#minimum-supported-rust-version)

## What it guarantees, and what it does not

It guarantees:

- A write, or a whole `WriteBatch`, is one commit frame: after a crash all of it is in the database or none of it. By default it is on stable storage when the call returns.
- Every record carries a CRC-32C. `find` never returns silently corrupted data, `verify` checks the whole file, and damage in the middle of the file is reported, never dropped.
- A torn write at the end of the file is cut off on the next open, and the bytes are saved to a sidecar file, not thrown away.
- Ids are ordered, so everything under a prefix or in a range of ids is read in key order, as a consistent snapshot. So is everything with a value, or in a range of values, of a field with a [secondary index](#secondary-indexes).
- The file format is versioned and specified byte by byte in [FORMAT.md](./FORMAT.md).

It does not provide:

- **Writing from more than one process.** A lock file allows one writer at a time; any number of processes can read together with [`Database::open_read_only`](#reading-from-several-processes), but not while a writer has the database open. There is no server and no async API.
- **Keys that do not fit in memory.** The index of every key and its offset is held in memory. Open reads only the log written since the last index snapshot, but it must read all of it when there is no snapshot.
- **Transactions that read.** A `WriteBatch` commits its writes together, but nothing checks that what was read before it is still current. `update_with` ties the read and the write of one document together; there is nothing like it for several documents.
- **Queries.** Documents are found by `_id` (or a prefix or a range of it), and by the value or a range of values of an indexed field, or of the leading fields of a compound index. The library has no query on a field that has no index; the command-line tool's `where`, `order by` and `group by` read every document and so work on any field.
- **Large documents or other formats.** Documents are BSON, up to 16 MB, with an `_id` that is a string of at most 256 bytes or an ObjectId.
- **Protection from tampering, encryption or repair.** Checksums detect accidental damage; damaged data is reported, not reconstructed.

**Compared with SQLite.** On the same disk and the same 100,000 documents (SQLite in WAL mode with `synchronous = FULL`, storing the same BSON), Segmentum was faster at durable single-document commits (1.4x to 4.8x, depending on the run: fsync dominates), at loading in batches of 1,000 (1.5x to 7x, again with the disk), at random lookups by id (1.6x to 1.9x) and at counting a prefix (8x to 10x). SQLite was 1.2x to 1.4x faster at scanning a prefix whose ids were written in random order, because it keeps rows in key order and Segmentum's log is in write order; after a compaction, which writes documents in key order, the two were level. SQLite was 20x to 47x faster to open (about 3 ms against well under one for 100,000 documents), because it reads pages on demand and Segmentum loads its whole index. SQLite has a query language and lets several processes write at once, which Segmentum does not; Segmentum has [secondary indexes](#secondary-indexes) and [reading from several processes](#reading-from-several-processes), with one writer at a time. The program, the method and the full table are in [compare/](./compare/README.md).

The sections below on [secondary indexes](#secondary-indexes), [durability](#durability-and-recovery), [concurrency](#concurrency), [snapshots](#index-snapshots-and-fast-open), [compaction](#automatic-compaction-and-trimming), [backups](#online-backup), the [lock file](#the-lock-file), the [file format](#file-format) and the [benchmark](#benchmark) say exactly what each of these means and what was measured.

## Quick start

Add the library and `bson`, which provides the `doc!` macro and the `Document` type, to `Cargo.toml`:

```toml
[dependencies]
bson = "3.1"
segmentum = "0.3"
```

The library also re-exports the `bson` it is built against as `segmentum::bson`, for a program that would rather not keep the two versions in step itself. Segmentum does not turn on `bson`'s `serde` feature; a program that converts its own types to documents with serde turns it on in its own `Cargo.toml` (`bson = { version = "3.1", features = ["serde"] }`), and Cargo builds one `bson` with the feature for both.

The library depends on `bson` and `log` and nothing else: the CRC-32C is its own, using the CPU's CRC instruction on x86-64 and AArch64 and a table elsewhere.

Open a database, insert a document, commit a batch and scan a prefix:

```rust
use bson::doc;
use segmentum::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let db = Database::open("quickstart.sdb")?;

    // One document. Without an `_id`, a new ObjectId is generated and returned.
    let id = db.insert(doc! { "name": "Alice", "age": 30 })?;
    println!("{:?}", db.find(&id)?);

    // Several changes committed as one frame: after a crash all of them
    // are in the file or none of them is.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "user/bob", "age": 25 })?;
    batch.insert(doc! { "_id": "user/carol", "age": 35 })?;
    // Update the document as it was read: its `_id` stays the ObjectId.
    let mut alice = db.find(&id)?.expect("just inserted");
    alice.insert("age", 31);
    batch.update(alice);
    db.commit(batch)?;
    assert!(db.find(&id)?.unwrap().get_object_id("_id").is_ok());

    // Everything whose id starts with a prefix, in key order.
    for item in db.scan_prefix("user/") {
        let (id, document) = item?;
        println!("{id}: {document}");
    }

    // Remove what this program added, so that it can run again.
    db.delete_prefix("user/")?;
    db.delete(&id)?;
    Ok(())
}
```

This program is `core/examples/quickstart.rs`; run it with `cargo run -p segmentum --example quickstart`. The other programs in `core/examples/` are shown further down: `batch_usage.rs` under [Batches](#batches) and `scan_usage.rs` under [Prefixes and ranges](#prefixes-and-ranges).

Every write is flushed to disk before it returns. For a bulk load, either commit the documents in batches (one fsync per batch), or call `db.set_sync_on_write(false)` first and `db.sync()` once at the end; the unsynced writes can be lost on power failure until then.

The API reference is on [docs.rs](https://docs.rs/segmentum).

## Command line

The `segmentum-cli` package installs a binary named `segmentum`, a REPL and script runner for a database file. The scripts in `examples/` are in the repository, not in the installed package or the release archives, so the line that runs one needs a checkout of this repository:

```bash
cargo install segmentum-cli --locked
segmentum --file mydata.sdb                         # interactive
segmentum --file mydata.sdb -c count                # one command, then exit
segmentum --file shop.sdb --script examples/ecommerce.sdbl   # from a checkout
segmentum --file mydata.sdb --verify                # check every checksum and exit
segmentum --file mydata.sdb --read-only             # read without writing, beside other readers
```

Each [release](https://github.com/Sadykhzadeh/segmentum-db/releases) also has the binary built for Linux (x86-64 and ARM64), macOS (Apple silicon) and Windows (x86-64), with a `SHA256SUMS` file to check the download against and build provenance (`gh attestation verify <archive> --repo Sadykhzadeh/segmentum-db`). From a checkout, `cargo run --release -p segmentum-cli -- --file mydata.sdb` does the same. A session:

```
>> insert {"_id": "user-1", "name": "Alice", "age": 30}
Inserted with id: user-1

>> update user-1 {"name": "Alice", "age": 31}
Updated doc user-1

>> select user-1
{"_id":"user-1","name":"Alice","age":31}

>> scan user-
╭────────┬────────────────────────╮
│ _id    │ fields                 │
├────────┼────────────────────────┤
│ user-1 │ name: "Alice", age: 31 │
╰────────┴────────────────────────╯

Documents: 1
```

The commands:

- `insert <JSON>`, `update <id> <JSON>` (an id with spaces in quotes: `update "my doc" {...}`; `select` and `delete` take a quoted id too, which is how to name an id that is `*`), `update merge <JSON> where <conditions> [limit N]` (sets the fields of the document, which has no `_id`, in exactly the documents that `select * where` shows and keeps their other fields, in one batch, all or none, and says how many; without a `where` after the document the line is an `update` of the id `merge`; a key with a dot, `{"a.b": 1}`, sets a field named `a.b`, as `insert` does, and `where a.b` does not see it: write `where "a.b" = 1`), `delete <id>`, `delete where <conditions> [limit N]` (deletes exactly the documents that `select * where <conditions> [limit N]` shows, in one batch, all or none, and says how many; a line without a condition that parses is refused, and a lone `where` is still an id), and `put <JSON>`, which stores a document under its `_id` whether or not it exists
- `select` shows up to 50 documents in a table, `select *` shows all of them, `select <id>` shows one as JSON (relaxed extended JSON, which `put` takes back; there an Int64 that fits in 32 bits is a plain number and comes back as an Int32, while `export` keeps every type)
- `scan <prefix>` shows the documents whose id starts with `<prefix>`, in key order (the first 50; `scan <prefix> *` shows all), and `count <prefix>` counts them (`count` alone counts every document); a prefix with spaces at an end is written in quotes, `count "user "`
- `select`, `scan` and `count` take clauses, in this order: `where <conditions>`, `order by <field> [desc]`, `fields <field>, <field>` and `limit N` (`count` takes `where` and `limit` only): `select where age >= 30 and (address.city = "Baku" or vip exists) order by age desc fields name, age limit 10`, `scan user- where name prefix "A"`, `count where tags contains "red"`.
  - A condition is `<field> <op> <value>`, joined by `and`, `or`, `not` and parentheses; `and` binds tighter than `or`, and `not` applies to the next condition or group. A field is a name or a dotted path (`address.city`; `tags.0` is the first item of an array); a name with a dot, a space or a quote is written in quotes, `"a.b".c`, and a field named `and`, `or` or `not` too. The operators are `=`, `!=`, `<`, `<=`, `>`, `>=`, `exists`, `prefix` and `contains`; a value is JSON, read as in a document (a string in quotes, `30` an Int32, `{"$oid": "..."}` an ObjectId, `{"$date": ...}` a date). A mistake in a clause is reported with the character it is at.
  - Comparison. Numbers compare by value whatever their type (an Int32, an Int64 and a Double that are equal are `=`, and an Int64 is never rounded to a double first); strings compare by their bytes, as ids do; booleans, dates and ObjectIds compare among themselves. `<`, `<=`, `>` and `>=` match only a field of the same kind as the value (a string never is `> 5`), and `=` only the same kind with the same value, where arrays and documents are equal as a whole. `!=` is the opposite of `=`, so it matches a field that is missing or of another type, and `not` negates a whole condition the same way; `exists` is true for a field that is there, `null` included. An array is searched only by `contains`, which is true when some item equals the value (numbers by value; `tags contains "x"`), or by position (`tags.0`).
  - `order by <field> [asc|desc]` sorts the matches, stably: documents with equal keys stay in key order. The kinds go null, numbers, strings, documents, arrays, ObjectIds, booleans, dates, then the rest; numbers by value (a NaN first), strings by their bytes (a Symbol is a string, as in an index), and documents, arrays and the rest tie. A document without the field goes last, with `desc` too. `limit N` keeps the first N after the ordering; N is a whole number of at least 1, and `limit 0`, a negative number, `1e3` or one above the largest integer are refused with an error that says so. Only the documents that are shown are kept in memory while the matches are read (the first 50, or N with a limit; with `*` and no limit, every match is), so `select * order by n desc limit 10` over a large database needs memory for ten documents, not for all of them. With an index on that one field (not a compound or multikey one), no `where`, no prefix and a limit (or the 50 shown by default), the first rows are read from the index in its order instead of sorting every document, when the index holds no document, array, binary or other kind that the sort orders differently from the index (`explain select * order by n limit 10` says `index ..., order by n` when it will); the rows are the ones the sort gives, ties in key order. A `where` that is an `=` or a range on the same field and nothing else, of a number, a boolean, a date or an ObjectId, does not stand in the way (`where n >= 1000 order by n limit 5`): the matches are the range of the index, which is counted without reading them. `order by _id` with a limit and no `where`, with a prefix too, needs no index: it reads the documents in the order of the ids (`scan log/ order by _id desc limit 5` is the last five), except that without `desc` ids that are ObjectIds are all read, since strings come before them and only the documents tell the two apart. `fields a, b.c` shows only `_id` and those fields, each under the name written (`address.city`), in the table and in `select <id> fields a, b.c`, which prints that one document as JSON; the other clauses do not go with an id.
  - Arrays of documents. `<field> any (<conditions>)` is true when some item of the array in the field is a document that the conditions match, all on that one item (`items any (sku = "a" and qty >= 5)` is not `items any (sku = "a") and items any (qty >= 5)`, which may be two items). Inside the parentheses the paths are those of the item, and `any` nests (`items any (sub any (x = 1))`). A field that is not an array, and items that are not documents (numbers, strings, nested arrays), never match, so `not items any (...)` is true for them. It starts no index.
  - Indexes. A `where` that is `and`ed at the top level and holds `field = value`, a range on one field (`<`, `<=`, `>`, `>=`, one end or both) or a `prefix`, on a field that has an index (`index create by_age on age`) reads only the documents of that index in the range, tests all the conditions on them, and gives the documents in key order, exactly what a full scan gives (a test compares the two on random documents and queries). It is used for numbers, strings, booleans, dates and ObjectIds, and for `= null`, on a plain path of document fields (not a position in an array, not a name with a dot), through an index of that one field, or through a compound index made with the library: `=` on its first fields and a range on the next are one run of it, and since it holds only the documents that have all its fields, each of the others needs a condition that asks for the field too (`exists` will do); `contains` starts from a multikey index made with the library, whose entries are the items of the arrays; an `or`, a `not`, `!=`, `exists` and a comparison with an array or a document start no index, and of several indexes that fit the one with the fewest documents in its range is read, and an index is skipped when its range holds more than a fifth of the documents (of those with the prefix, for `scan` and `count <prefix>`), which a full scan reads faster. A condition on `_id` (`=`, a range or `prefix`) needs no index: the ids are in order, and only the documents whose id is in the range are read. `explain select where ...` (or `scan`, `count`, `group by`, `distinct by`, `csv`, `delete where`, `update merge`, which changes nothing then) says which index a line would use and how many documents it reads, or `full scan`.
  - Cost. Without an index every document in the range (every document for `select` and `count`, those under the prefix for `scan`) is read and its bytes tested, without decoding it; only the documents that are shown are decoded. The time grows with the range (100,000 documents of about 150 bytes: 34 ms for a selective condition and 42 ms for one that half of them satisfy, in a release build, where decoding each document took 150 ms), and `limit N` without `order by` ends the walk after N matches. The filtered `select` and `scan` show the first 50 matches (all with `*`, or N with a limit) and say how many there are; `count` says how many match. A lone `where`, `limit`, `fields` or `order` is still an id or a prefix; as the first word of a longer line (`order` followed by `by`) it starts a clause, so write an id or prefix that has them in quotes
- `group by <field> [where <conditions>] [limit N]` lists each value the field has among the matching documents with how many documents have it, in the order `order by` gives (numbers equal by value are one value; documents and arrays are told apart by their bytes; the documents without the field are the last row, `(missing)`), and `distinct by <field> [where ...] [limit N]` lists the values alone. `limit N` keeps the first N values, not matches. Both read every matching document (an index on the `where` is used as for `count`), take no `order by` or `fields`, and work under `--read-only`.
- `csv select [*] [clauses]`, `csv scan <prefix> [*] [clauses]`, `csv group by <field> ...` and `csv distinct by <field> ...` print what the command lists as CSV with a header line, all of it where the table stops at 50 (`limit` still applies). A listing has the columns `_id` and then the fields in the order they are first seen, or the `fields` clause; a string is written as it is, null and a missing field as nothing, a number or a boolean as in JSON (`1e300`, and `30.0` for a double; `Infinity`, `-Infinity` and `NaN` by name), an ObjectId as hex and anything else as relaxed JSON, and a cell with a comma, a quote or a line break is quoted as RFC 4180 says. `group` gives `value,documents`, `distinct` gives `value`, a missing field as an empty value (written `""` when it is alone on its line, since many readers skip a blank one). They work under `--read-only`. A script echoes each command line before its output; `-c` prints the CSV alone, `segmentum --file shop.sdb -c "csv select" > all.csv`.
- `index create <name> on <field> [unique]` keeps the documents ordered by a field (a dotted path such as `address.city`; a document without the field is not in it) so that the library's `find_by` and `scan_index` and the conditions below can use it; `unique` refuses two documents with the same value, and a unique index that cannot be created names two documents that clash. `index drop <name>` removes it and changes no document, a name or a field with a space in it is written in quotes (`index create by_city on "home city"`), and `indexes` lists them with their field, whether they are unique and how many documents each holds (one made with the library shows all the fields of a compound index, and `(each element)` for a multikey one, which has an entry for each distinct element of an array). They are refused under `--read-only`, as every command that writes is.
- `info` shows the format version, the number of documents, the file size, the fragmentation and how the database was opened (from the index snapshot or by reading the log, and what was cut off the end of the file, with the `.torn` file it was saved to); `compact` reclaims the dead space; `checkpoint` writes the index snapshot now; `backup <path>` writes a consistent copy, replacing a file at `<path>` unless that is an open database (see [Online backup](#online-backup))
- `export <path>` writes every document to a new file (it never replaces one, and the file is `<path>.partial` until it is whole and on the disk; `export`, `import` and `backup` take a path in quotes, `export "C:\my dir\dump.jsonl"`, with no escapes between the quotes unless there is a quote inside the path, which makes it a JSON string, as for an id), one per line as canonical extended JSON (an Int64 stays an Int64, a date a date) (`export <path> where <conditions> [limit N]` writes only the documents that match, with the conditions of `select`, and reads them through an index, or through the range of a condition on `_id`, exactly as `select` does; `order by` and `fields` are not for it), and `import <path>` stores the documents of such a file (a regular file, not a pipe: it is read twice), or of any file of one JSON document per line: an `_id` replaces the document stored under it, a document without one gets a new ObjectId, and every document is checked (its `_id`, its size, the [unique indexes](#secondary-indexes)) before anything is written, so a bad line imports nothing, naming its line (a file changed meanwhile is reported with how many documents were stored)
- `verify` checks the header, every checksum and that the index snapshot beside the file agrees with the log, and changes nothing (`info`, `verify`, `compact` and `checkpoint` take no argument); `help` lists the commands and `help <command>` prints what the list says about one; `exit` or Ctrl-D leaves (Ctrl-C only drops the line being typed). Lines pasted at the prompt run one by one, and `#` comments are skipped, as in a script

`--read-only` opens the database with `Database::open_read_only` (see [Reading from several processes](#reading-from-several-processes)): any number of sessions can read the same file at the same time, a session without the flag is refused while one is open, and nothing is written to the file or beside it. `insert`, `put`, `update`, `delete`, `import`, `compact`, `checkpoint` and `index create` / `index drop` then fail with "The database is open read-only", as a failing command does in a script (non-zero exit code); `select`, `scan`, `count`, `info`, `verify`, `export` and `backup` work, and a file that does not exist is an error, not a new database.

`--verify` on the command line does the same check without opening the file as a database, so it works on a file that `open` refuses (a damaged middle, a wrong version) and never cuts a torn tail. It prints the report, or the first problem and a non-zero exit code. A `.index` file that `open` would use and that does not hold the documents of the log is a problem too: the data is whole, and deleting that file and opening the database again puts it right.

To run a command from a shell without a script, give it with `-c` (`--command`): only its answer is printed, without the prompt or the line itself, so it can be piped or kept in a file, as in `segmentum --file app.sdb --read-only -c "csv select" > users.csv`. Give `-c` again to run several commands in order; the first that fails is reported on standard error, the rest are not run and the exit code is 1.

A script is a file of the same commands, one per line (a line that starts with `#` is a comment), run with `--script` (`--script -` reads it from standard input, so `echo count | segmentum --file app.sdb --script -` works in a shell); a failing command stops it with a non-zero exit code, and `exit` stops it with none. A script or an import file may be UTF-8, with or without a byte order mark, or UTF-16 with one, which is what Windows PowerShell 5.1's `>` writes. `examples/` has ready-to-run ones: `blog.sdbl`, `ecommerce.sdbl`, `fragmentation_demo.sdbl` (fragmentation and compaction) and `error_handling_demo.sdbl` (fails on purpose). The other scripts there are sample data (`analytics_dashboard`, `sales_revenue`, `time_series_sensors`) and rough load scripts (`benchmark`, `bench_*`, `comprehensive_bench`); the figures in this document come from `core/examples/bench.rs`, not from them.

The library logs a failed automatic compaction or snapshot, and the moment it stops accepting writes, at `warn` and `error`; the command-line tool prints those on stderr. Set `SEGMENTUM_LOG` to `error`, `warn` (the default), `info` or `debug` to choose how much.


## Batches

`insert`, `update` and `put` are batches of one. `Database::delete` is not
quite: it returns `Ok(false)` for an id that is not there and writes nothing,
where a batch's `delete` fails. `Database::take` deletes the same way and gives
back the document that was there (`Ok(None)` if none): the two are one step, so
of several threads that take one id, one gets the document. To change several documents together, collect
the operations in a `WriteBatch` and commit it:

```rust
use bson::doc;
use segmentum::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let db = Database::open("mydata.sdb")?;

    // Two inserts that are written, and survive a crash, together.
    let mut batch = WriteBatch::new();
    let bolts = batch.insert(doc! { "_id": "stock/bolt", "item": "bolt", "stock": 100 })?;
    let nuts = batch.insert(doc! { "_id": "stock/nut", "item": "nut", "stock": 40 })?;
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
(`cargo run -p segmentum --example batch_usage`), and `Database::commit`
carries a doc test of the same shape, so both are compiled and run by the test
suite.

- The whole batch is checked against the database and against its own earlier
  operations before anything is written. An insert of an existing id, an
  update or delete of a missing id, an oversized document or key: the error
  names the operation (`Batch operation 1 (delete) failed: ...`), nothing is
  written and the database is unchanged.
- Operations apply in the order they were added, so an insert, an update and a
  delete of the same id may share a batch.
- `put` (on `WriteBatch` and on `Database`) is an upsert: it stores the
  document under its `_id` whether or not the id exists, so a caller does not
  have to read before it writes. It is checked like an insert (the id and the
  size) but never fails because of what is in the database. In the file it is
  the same operation as an insert or an update.
- `remove` is a delete that does not mind a missing id: it writes a delete if
  the id is there and nothing if it is not, so a caller that wants an id gone
  does not have to read first. A batch of removals that find nothing writes
  nothing. A batch's `delete` still fails the batch for a missing id.
- An empty batch writes nothing.
- `WriteBatch::insert` and `WriteBatch::put` return `Result<String>`: an
  `_id` that is neither a string nor an ObjectId is refused on the spot, naming
  its type, and the batch is left as it was. The same `_id` in an `update`
  fails the commit.
- A batch is limited to 64 MiB of encoded operations (`MAX_BATCH_BYTES`) and
  1,048,576 operations (`MAX_BATCH_OPERATIONS`).
- `WriteBatch` is a plain value that does not borrow the database, so you can
  read with `find` while you build one.

## Prefixes and ranges

Keys are ordered bytewise (for UTF-8 that is also code point order), so a
structured key such as `ws/<repo>/<id>` makes "everything under this prefix" a
contiguous run in the index. All of these take `&self` and work on a
consistent snapshot (see [Concurrency](#concurrency)):

| Call | Returns |
|------|---------|
| `scan_prefix(prefix)` | an iterator of `Result<(String, Document)>` in key order; an empty prefix scans everything, a prefix nothing matches is an empty iterator |
| `range(bounds)` | the same for a range of ids: `"a".."c"`, `"a"..="c"`, `"a"..`, `.."c"`, `..`, or a pair of `Bound`s; a backwards or empty range is empty, never a panic |
| `scan_prefix_last(prefix, n)`, `range_last(bounds, n)` | the last `n` documents of a prefix or range, in key order; only those `n` entries are copied, so with ids that sort by time this is "the newest `n`" at a cost that does not grow with the prefix |
| `ids()`, `ids_with_prefix(prefix)` | the ids only, as a `Vec<String>`; no document is read |
| `count_prefix(prefix)` | the number of ids with that prefix; no document is read |
| `scan.raw()` | turns any of the scans above into an iterator of `Result<(String, RawDocumentBuf)>`: the same documents, checksums verified, as the BSON bytes stored in the file, not decoded into a `Document`. Decoding is most of the cost of a scan of small documents, and reading a field or two from the raw bytes is much cheaper |
| `scan.ids_and_sizes()` | turns any of the scans above into its ids, each with the size in bytes of its BSON document, in the same order (and `.rev()`); no document is read |
| `list()`, `get_all_documents()` | all ids, all documents, in key order |

For single ids, `find(id)` reads one document (`find_raw(id)` gives its bytes, as `scan.raw()` and `get_many_raw(ids)` do), `contains(id)` asks the index whether it exists without reading anything, and `get_many(ids)` reads several in one call: the ids are looked up under one hold of the read lock, and the documents are read in file order, those that lie close together with one call, as a scan reads them.

Each scan item is its own `Result`: a document that fails its checksum is an
`Err` for that item and the iterator goes on, and `collect::<Result<Vec<_>>>()`
stops at the first one. The iterator owns its snapshot, so it can be moved to
another thread. It is double-ended: `.rev()` reads the same snapshot from the
last id down, so `db.scan_prefix_last("op/", 10).rev()` gives the ten newest
operations, newest first.

```rust
use std::sync::Arc;
use std::thread;

use bson::doc;
use segmentum::{Database, Result, WriteBatch};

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

    // The same scan without decoding each document: read one field from the
    // stored bytes. Much cheaper when only a field or two is wanted.
    let mut queued = Vec::new();
    for item in db.scan_prefix("ws/").raw() {
        let (id, raw) = item?;
        if raw.get_str("state")? == "queued" {
            queued.push(id);
        }
    }
    println!("queued: {queued:?}");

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
(`cargo run -p segmentum --example scan_usage`), and
`Database::scan_prefix` carries a doc test of the same calls.

## Secondary indexes

An index on a field finds documents by the value of that field, and reads them in the order of the values, as a `Scan` like the ones of the primary index.

```rust
use bson::{Bson, doc};
use segmentum::{Database, IndexSpec, Result};

fn main() -> Result<()> {
    let db = Database::open("users.sdb")?;
    db.create_index("by_email", IndexSpec::field("email").unique())?;
    db.create_index("by_city", IndexSpec::field("address.city"))?;
    db.insert(doc! { "_id": "u1", "email": "ann@example.com", "address": { "city": "Baku" } })?;

    // The documents with this value, in order of id.
    for item in db.find_by("by_email", &Bson::from("ann@example.com"))? {
        let (id, _doc) = item?;
        println!("{id}");
    }
    // Everything from "B" up to (not including) "C", in order of the value
    // and then of the id; `.rev()` reads it the other way.
    let _cities = db.scan_index("by_city", Bson::from("B")..Bson::from("C"))?;

    // A second owner of a unique value is refused before anything is written.
    assert!(db.insert(doc! { "_id": "u2", "email": "ann@example.com" }).is_err());
    Ok(())
}
```

The program `core/examples/secondary_usage.rs` (`cargo run -p segmentum --example secondary_usage`) runs a unique, a range, a compound and a multikey index over a few users.

`create_index(name, spec)`, `drop_index(name)`, `indexes()`, `find_by(name, &value)` and `scan_index(name, range)` are the interface, with `find_by_values` and `scan_index_prefixed` for compound indexes (below). `find_by` and `scan_index` return a `Scan`, so `.rev()`, `.raw()` and `ExactSizeIterator` work as for `scan_prefix`, and the scan is a snapshot of the moment of the call.

- **What is indexed.** The field at a path (`"email"`, or `"address.city"` for a field of an embedded document), with one key per document. A document without the field is not in the index; `null` is a key like another. A path that passes through an array or anything but a document finds nothing, and a field name with a dot in it cannot be indexed. By default an array is one value, compared element by element: the index of `tags: ["a", "b"]` has the key `["a", "b"]`, and it does not find `"a"`. `IndexSpec::field("tags").multikey()` makes an entry for each distinct element instead, so that `find_by("by_tag", &"a".into())` finds every document whose array holds `"a"`; an empty array has no entry, a nested array is one key, a range scan returns a document once for each of its elements in the range, and a unique multikey index refuses two documents that share any element (repeats within a document are one). It is for one field only.
- **The order.** One total order over every BSON type, documented on `IndexSpec`: `MinKey`, `null`, numbers, strings, documents, arrays, binary data, ObjectIds, booleans, dates, timestamps, regular expressions, the rest, `MaxKey`. Numbers are compared by their exact value whatever their type, so `Int32(5)`, `Int64(5)` and `Double(5.0)` are one key, and an `Int64` above 2^53 is not rounded to a double.
- **Writes.** Every write (`insert`, `update`, `put`, `update_with`, `delete`, batches, `delete_prefix`, `delete_range`) changes the indexes together with the primary index, under the same lock, once the frame is durable: a reader sees a commit in every index at once, and never an index that is ahead of or behind the documents. A unique index checks the operations of a commit one after another, against the database and the operations before them, and a clash fails the whole commit with `DbError::UniqueViolation` before a byte is appended; the error inside a batch names the operation. As a consequence, swapping two unique values in one batch fails at its first update; go through a free value.
- **Nothing in the data file changes.** The log has the same format as before, so an older build opens a file written with indexes (and ignores them). The definitions are in a side file, `<file name>.secondary`, written the way the snapshot is (a temporary file, synced, renamed, the directory synced) when an index is created or dropped, and checksummed: unlike the snapshot it is not a cache, so a damaged one fails `open` with `CorruptedData`. So does one that this build cannot read exactly: a field it does not know (it would build other indexes than the file describes; a format change is a new `version`, which is refused as well), an index name twice, bytes after the document, or more than 16 MiB. A file that reads but describes a unique index that the documents break stops `open` with `InvalidIndex`, whose message names the file to delete. `backup` writes the definitions of the copy. Deleting the file opens the database without indexes.
- **What it costs.** The contents are in memory, and are built again at every `open` from the documents, which reads each of them once, in file order: with 100,000 documents of about 150 bytes, creating two indexes took 85 to 115 ms, and opening with them took 80 to 88 ms (medians of three runs of five, `--indexes` of the benchmark) against 3 to 5 ms without them; the entries are sorted once and put into the map in order, which took the open from 110 to 137 ms. The memory is about 150 bytes for each document in each index (counted by the allocator, two indexes over 100,000 documents of 12-byte ids and about 20-byte values), more with longer ids or values. An indexed write costs a key extraction and two map updates: 2,000 puts with two indexes took 7 ms without fsync. With two or more indexes and at least 20,000 documents, `open` builds the indexes on several threads (at most `available_parallelism`), so three indexes over 100,000 documents opened in about 90 ms where one thread took about 200 ms. `create_index` holds up writers for the time of the build.
- **Compound indexes.** `IndexSpec::fields(["city", "age"])` keys each document by the tuple of its values, ordered by the first, then the second. A document that lacks any of the fields is not in the index, and a unique compound index refuses a whole tuple twice. `find_by_values(name, &[values])` takes the leading values of the tuple (all of them for an exact match, the first few for everything that shares them), and `scan_index_prefixed(name, &[values], range)` fixes the leading values and takes a range of the next one, so "in Baku and at least 30" is one contiguous run. `scan_index(name, range)` on a compound index ranges over the first field.
- **Without reading documents.** `count_by(name, &value)` and `count_index(name, range)` count entries, and `ids_by` and `index_ids` list ids, by walking the index only, `scan_index_first(name, range, n)` takes the first `n` of a range from its start, and `scan_index_last(name, range, n)` the last `n` from its end: `scan_index(..).rev().take(n)` first copies every entry of the range, these copy `n`, so the first or newest few of a large index cost what they do in a small one.
- **What it does not do.** No partial or sparse options, no queries beyond equality and ranges of one field, and no choice of the order or of collation.
- The tests mirror a random sequence of writes, batches (valid and invalid), range deletes, compactions (asked for and automatic), reopens, read-only opens, backup copies and dropped and recreated indexes in a plain map, and compare every index with filtering and sorting all of it, with an order of values written separately. Another cuts a log at every byte with its indexes and checks them against what recovery kept. Others cover unique clashes (nothing is appended), the order of every type, missing fields, arrays, nested paths, the definitions file (damaged, unsaveable, copied by a backup) and readers against a writer.

## Durability and recovery

A log-structured file only grows at its end, so a crash can damage only what was being written. The file is described in [File format](#file-format); this section says what the library promises on top of it.

What is guaranteed:

- **Every write is one frame.** A single insert, update or delete, or a whole
  `WriteBatch`, is written with one `write` call (plus, now and then, one that
  extends the file with zeros, see below) and, with the default
  `sync_on_write`, one fsync. When the call returns `Ok` the frame is on stable
  storage (as far as the operating system and the drive honour fsync).
- **Batches are atomic.** After a crash or power loss a batch is either
  completely in the database or completely absent. A frame is applied on open
  only if its trailer checksum and the checksum of every operation in it
  verify.
- **Checksums on every record.** Each operation carries a CRC-32C and each
  frame a second one over its header and the operation checksums. Reading a
  document verifies its record, so `find` returns an error and never
  silently corrupted data. Open verifies every frame it reads: all of them
  without an index snapshot (or with `full_walk(true)`), only those after the
  snapshot with one (see [Index snapshots and fast open](#index-snapshots-and-fast-open));
  `verify` always checks them all. Compaction verifies every document it copies
  instead of giving damaged data a fresh checksum.
- **A torn tail is cut off, and kept.** If the last frame was cut short by a
  crash (a cut header or body, a zero-filled tail, a frame that fails its
  checksums) and nothing valid follows it, open truncates the file to the last
  good frame and carries on with every earlier commit. Before it cuts, it
  writes the bytes it is about to remove to `<file name>.torn` next to the
  database (replacing an older one; skipped if they are all zero), and if that
  fails the open fails and the file is not touched. `Database::recovery()`
  returns what happened: the offset, the number of bytes, whether they were all
  zero and the sidecar's path.
- **The file runs ahead of the log, in zeros, while it is open.** A durable
  writer extends the file with zeros a step ahead of the log (an eighth of
  it, between 64 KiB and 16 MiB), so that a commit overwrites bytes that are
  already there and its fsync flushes the data only, not also a new file size
  and new blocks: on ext4 under WSL2 a durable single-document commit went
  from about 6 ms to under 1 ms. A frame at least as large as a step is
  written without it, since its fsync is bound by its bytes. `close` and
  dropping the database cut the
  zeros off again. After a crash they are a zero-filled tail like any other:
  open cuts them, writes no sidecar, and `Database::recovery()` says so
  (`all_zero`). The log's own length is `Database::info().file_size_bytes`,
  and a backup copies the log only.
- **Damage in the middle is reported, not dropped.** If a valid frame follows
  a bad one, a crash cannot be the cause. Open fails with a `CorruptedData`
  error that names the offset and leaves the file alone. With an index
  snapshot, damage in the part it covers is found when the damaged record is
  read, or by `verify`, instead.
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
  (including the headerless files of the builds before 0.2, for which there is
  no converter), a different format version, feature flags it does not
  implement, or a damaged header.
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
- **The whole index lives in memory** (every key and an offset), so memory
  grows with the number of documents (about 108 bytes per `ws/...` key). Open
  time grows with it, too, but with a snapshot only with the size of the log
  since the snapshot (see [Index snapshots](#index-snapshots-and-fast-open)).
  Without one, open reads and checksums the whole file.
- **Space is reclaimed by compaction**, which the default policy runs only once
  64 MiB of the file are dead and make up half of it (see [Automatic
  compaction](#automatic-compaction-and-trimming)); until then, or with the
  policy off, call `compact()` yourself.

## Concurrency

`Database` is `Send + Sync` and every method takes `&self`, so an
`Arc<Database>` can be used from as many threads as you like. One process opens
the file (a lock file guards it, see [The lock file](#the-lock-file)); inside it, any number of threads read while one writes.

```rust
use std::sync::Arc;
use bson::doc;
use segmentum::{Database, Result};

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

- **One writer at a time.** `insert`, `update`, `put`, `delete`, `take`, `update_with`,
  `commit` and `compact` take turns on an internal mutex. A writer can wait for another writer; a
  reader never waits for one.
- **Readers never wait for an fsync.** A commit writes and syncs holding only
  the writer mutex. It takes the lock that guards the index for writing only
  for the short moment in which it applies the already durable frame. A reader
  takes that lock only to look an id up (or to copy a set of entries), and
  reads the document's bytes afterwards with positional reads (`pread` on Unix,
  `seek_read` on Windows, whose result does not depend on the handle's cursor),
  outside any lock.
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
- **A read and a write can be tied together with `update_with`.** A `find`
  followed by an `update` can lose a change another thread made in between.
  `db.update_with(id, |doc| ...)` reads the document, lets the closure change
  it and writes it, all under the writer mutex, so no other write gets in
  between (two threads incrementing a counter never lose an increment). The
  closure holds up other writers while it runs, and must not write to the
  database itself. `core/examples/job_queue.rs` (`cargo run -p segmentum
  --example job_queue`) uses it for a work queue: four threads take jobs from a
  status index with `scan_index_first` and `update_with`, a unique index keeps a
  job submitted twice to one, and the result of a job is written with its new
  status in one batch.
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
  `O(k)` time: the bytes of the `k` ids are copied into one buffer, with no
  allocation per id, and an id is allocated only when the scan returns it
  (`ids()` and `ids_with_prefix` allocate theirs after the lock is released).
  While it does, a commit that wants to apply its changes waits, and on
  platforms whose lock prefers a waiting writer, so do new readers. Single lookups hold the lock for a few
  nanoseconds. Ask for a prefix, not for everything, when the daemon is busy,
  and for the last `n` of it (`scan_prefix_last`, `range_last`) when that is
  all you need: those copy `n` entries, whatever the size of the prefix.
- **No fairness.** Writers queue on a standard mutex; there is no priority and
  no timeout. A reader that is slow to consume a scan holds only its own
  memory, not a lock.
- **Reader threads beyond the handle pool share handles.** Reads scale with
  threads on Windows too, because every file has a pool of read handles:
  Windows serves one request at a time on a synchronous file handle, so threads
  that read through one handle queue up in the kernel, and a read through a
  handle that is busy flushing waits for the flush. Writes and their fsync
  therefore have a handle of their own, and reads go through a pool of further
  handles to the same file, sized from the machine's parallelism (between 2 and
  16); a thread always uses the same one, so up to that many reader threads
  never share a handle, and more of them share, and on Windows queue behind one
  another. This works because the lock is on a separate file: Windows enforces a
  lock on a file against every other handle, including the process's own.
  Compaction opens the pool of the new file before it swaps it in; scans and
  lookups that hold the old file keep its handles. Measured figures are in the
  table under [The lock file](#the-lock-file).
- **A long read-lock holder delays a writer by about the time it holds the
  lock, and enough of them starve it.** `ids()` and `scan_prefix("")` copy every
  key under the shared lock, and a commit that wants to apply its changes
  waits for the copies in progress. Measured on a million `ws/...` keys (release
  build, Windows 11, writer committing with fsync off so that the lock is what
  is measured; `bench --starvation`): 

| holders of the read lock | writer commits in 3 s | median | worst |
|--------------------------|----------------------:|-------:|------:|
| none | 537,438 | 4 us | 375 ms (a disk stall: the file grows) |
| 1 thread calling `ids()` in a loop | 142,091 | 5 us | 237 ms |
| 4 threads calling `ids()` in a loop | 16,010 | 5 us | 424 ms |
| 4 threads opening `scan_prefix("")` in a loop | 11 | 263 ms | 466 ms |

On Linux (WSL2) the same four cases give 2,503,275, 361,270, 32,049 and 27,403
commits, with a worst commit of 3 ms, 302 ms, 343 ms and 729 ms. A call to
`ids()` on a million keys takes 320 ms alone and 445 to 570 ms with four of them
at once; opening a scan takes 560 ms to 1.25 s under that load. So the worst
delay of one commit is about one such call, and four threads that do nothing but
open full scans leave a writer on Windows with a few commits per second.
The index was not redesigned for this (a persistent or copy-on-write
structure would remove the wait); ask for a prefix, not for everything, and do
not scan everything in a loop on several threads while a writer has to keep
up.

- **One writing process.** The lock file is held exclusively by a writer. Other
  processes can read only through [`open_read_only`](#reading-from-several-processes), while no writer is open; there is no async API, and a slow caller blocks only its own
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
  `DEFAULT_CHECKPOINT_EVERY_BYTES` (16 MiB) since the last one, or by as many
  bytes as the last snapshot holds if that is more. The second condition keeps
  a database of many keys from writing more bytes in snapshots, each of which
  holds every key, than in commits; the price is that the log a crash leaves to
  replay grows with the snapshot, which costs about as long to replay as to
  load. Change or turn it off with `Options::checkpoint_every_bytes(Some(n))` /
  `(None)` at open or `Database::set_checkpoint_every_bytes` later, which fixes
  the number and drops the second condition.

```rust
use segmentum::{Database, Options};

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
Measured figures follow.

Open time, small documents (about 30 bytes), release build, warm page cache,
median of 3 runs; `bench --snapshots`. The snapshot is about 60 bytes per
random-looking key of 46 bytes (`ws/<16 hex>/<26 characters>`) and 26 bytes per
sequential key of 12 bytes: the key plus 14.

| keys | log | snapshot | no snapshot | covers 99 % | covers everything |
|------|----:|---------:|------------:|------------:|------------------:|
| 100k sequential, Windows | 6 MB | 2 MB | 28.7 ms | 11.5 ms | 9.5 ms |
| 100k random-looking, Windows | 12 MB | 6 MB | 61.9 ms | 14.9 ms | 13.2 ms |
| 1M sequential, Windows | 61 MB | 26 MB | 361 ms | 121 ms | 119 ms |
| 1M random-looking, Windows | 129 MB | 60 MB | 1,121 ms | 164 ms | 155 ms |
| 1M sequential, Linux (WSL2) | 61 MB | 26 MB | 182 ms | 54 ms | 53 ms |
| 1M random-looking, Linux (WSL2) | 129 MB | 60 MB | 751 ms | 68 ms | 55 ms |

Writing a snapshot of a million random-looking keys takes 134 ms on Windows
(745 ms on the WSL2 disk). With a reader and a writer running at the same time,
the worst `find` during the checkpoint took 75 ms (83 ms on Linux), which is
the copy of the index: a commit that is waiting for the write lock holds back
the readers that arrive after it. The commits made during it were not held
up beyond noise (worst 3.9 ms; 18.6 ms on Linux). The default threshold of
16 MiB follows from the open times: replaying log costs about 9 ms per MB
(1.1 s for the 129 MB above), so 16 MiB of log since the last snapshot is about
what writing a snapshot of a million keys costs.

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

## Automatic compaction and trimming

A log-structured file only grows: every update and delete leaves the old bytes
behind until compaction rewrites the live documents. `Database::compact()` does
that on request, and a **policy** can do it for you after a commit:

```rust
use segmentum::{CompactionPolicy, Database, Options};

let db = Database::open_with(
    "state.sdb",
    // Compact when at least half of the file is dead, and at least 64 MiB of it.
    Options::new().auto_compaction(Some(CompactionPolicy::new(0.5, 64 * 1024 * 1024))),
)?;
db.set_auto_compaction(None); // or change it later; None turns it off
```

Compaction writes the live documents in key order, so that afterwards the
documents of a prefix or a range lie next to each other and a scan reads them
many to a call. On a million documents written in random order (WSL2, warm
cache), a scan of a 100,000-document prefix took about 65 ms after a compaction
in file order and 31 ms after one in key order, and the compaction itself took
1.2 s instead of 1.8 s. With a cold cache the old file is read at random rather
than front to back.

The defaults are the ones shown: with half of the file dead, a compaction copies
no more bytes than were written since the last one, so writes pay a bounded
price, and the 64 MiB floor leaves databases that fit in the page cache alone.
"Dead" is estimated as `Database::info()` estimates it: the file minus what
compaction would write. The compaction runs in the committing thread, after the
commit and after the writer mutex is released, exactly like `compact()`:
readers go on reading the old file and swap to the new one in a pointer
swap; other writers wait for it. It cannot thrash: after any compaction the next
automatic one waits until the file has grown by `min_dead_bytes` and by an
eighth of what that compaction left, whichever is more, whatever the estimate
says, so compactions copy at most about nine bytes per byte committed (tested
with policies that would compact at every commit, `CompactionPolicy::new(0.0, 0)`
included). The same rule means a `min_dead_share` below about 0.11 acts as 0.11:
with 0.05 and with 0.1 the first compaction came at 11% dead in a measured run.
An automatic compaction that fails does not fail the commit that triggered it.
The rule counts growth, not dead bytes, and a delete adds only a few bytes to
the file: deleting most of a database (`delete_prefix("")` after a compaction,
say) leaves it mostly dead without growing it enough to trigger anything. After
a large deletion, call `compact()` yourself.

How long a compaction holds writers (`bench --compaction`, release build,
Windows 11, half of the documents deleted first, documents of about 30 bytes):

| documents | file | compact() call | writers wait | readers (worst `find`) |
|----------:|-----:|---------------:|-------------:|-----------------------:|
| 100,000 | 7 -> 3 MB | 36 ms | up to 32 ms | 0.4 ms (2.3 ms once) |
| 1,000,000 | 78 -> 30 MB | 386 to 391 ms | 373 to 380 ms (590 ms in one run) | 0.5 ms (26 ms once, at the swap) |
| 1,000,000, Linux (WSL2) | 78 -> 30 MB | 1,472 ms | 1,235 ms | 34 ms |

(`compact()` includes the snapshot written after the writers were let in. The
time is proportional to the live data, not to the garbage: that is why the policy
waits for half of the file to be dead.)

A compaction also writes the snapshot of the new file; that part runs after the
writer mutex is released.

**Trimming a journal.** `delete_prefix(prefix)` and `delete_range(bounds)`
remove every key in a prefix or range and return the count, so a growing
operation journal can be cut by key range:

```rust
let db = segmentum::Database::open("state.sdb")?;
let removed = db.delete_prefix("journal/")?;
let before_cutoff = db.delete_range("log/".."log/2026-11-03")?;
```

The deletions are committed in key order in frames of at most 1,000 operations,
each frame atomic and durable, and the writer mutex is released between frames,
so other writers are held up for one frame at a time and no frame is large. The
whole call is therefore not atomic: after a crash or an error the first frames
(the lowest keys) are gone and the rest remain, and calling it again finishes
the job. Readers see each frame appear whole. The disk space comes back at the
next compaction, which the policy does not run on a trim's account: a deletion
adds only a few bytes to the file, and the automatic rule counts growth (see
[Automatic compaction and trimming](#automatic-compaction-and-trimming)). Call
`compact()` after a trim that removed much of the database.

## Online backup

`Database::backup(dest)` writes a consistent copy of the database to another
path while it stays open, and returns the length of the copy:

```rust
let db = segmentum::Database::open("state.sdb")?;
db.backup("backups/state-2026-11-29.sdb")?;
```

- **What is in it.** Exactly what was committed when the call started: a batch
  whole or not at all, nothing committed meanwhile. The copy is an ordinary
  database file; open it, or check it with `Database::verify_file`.
- **What it holds up.** Nothing but the copy of the index. The log is
  append-only, so its committed bytes never change and are copied without a
  lock while commits go on appending behind them; a compaction that replaces
  the file meanwhile leaves the backup reading the old one. The index is
  serialised under the shared lock, as for a checkpoint, to give the copy its
  own snapshot.
- **The side files.** The copy gets its own `<dest>.index`, which describes it
  exactly, so opening the copy reads no frame, and its own
  `<dest>.secondary` with the definitions of the [secondary
  indexes](#secondary-indexes) (an older one at that name is removed if the
  database has none). Copy nothing else: the database's own `.index` may
  describe a later state of the log, and the other side files hold nothing the
  copy needs.
- **Crash safety.** The copy goes to `<dest>.partial`, is synced and renamed
  over `dest`, then its snapshot the same way: a crash leaves the old backup
  (or none) or the complete new one. A failure after the rename leaves the new
  copy next to an older snapshot or none, which open checks and ignores if it
  does not fit.
- **It never overwrites an open database.** The call holds the lock of
  `dest` while it writes (and leaves `<dest>.lock` behind), so a destination
  that is open, this database included, fails with `WouldBlock`.
- A database that has stopped accepting writes can still be backed up.
- The tests make every file operation of a backup fail in turn, with and
  without an older backup in place, and take backups from a thread while
  another commits and compacts: every copy is a state the database passed
  through.

## Change feed

`Database::subscribe()` returns a channel that receives, for every commit from then on, the ids it changed: `Changed::Put(id)` for an insert, update, put or `update_with` and `Changed::Deleted(id)` for a delete or `take`, in the order of the commit's operations.

```rust
use bson::doc;
use segmentum::{Changed, Database, Result};

fn main() -> Result<()> {
    let db = Database::open("feed.sdb")?;
    let feed = db.subscribe();
    db.insert(doc! { "_id": "task/1", "state": "open" })?;
    for change in feed.recv().unwrap() {
        if let Changed::Put(id) = change {
            let _doc = db.find(&id)?; // already visible
        }
    }
    Ok(())
}
```

- **When.** A commit is sent after it is durable (written, with `set_sync_on_write(false)`) and visible, so a `find` made on receiving it sees the change. Commits arrive in the order in which they were made, from every thread.
- **What.** Single writes, batches (one message for the whole batch), and `delete_prefix` / `delete_range` (one message per frame of at most 1,000 deletions). A commit that fails sends nothing; the fault-injection tests check that at every file operation of every kind of commit. Compaction changes no document and sends nothing.
- **Cost.** A commit with no subscriber pays one atomic load. The channel is unbounded and a commit never waits for a subscriber, so a receiver that is never read keeps every message; drop it to unsubscribe. Messages carry ids only: read the documents you need with `find`.
- **Scope.** The feed covers this `Database` value from the moment of `subscribe`, not commits made before, and not a restart: after a crash, compare what you saw with the database rather than replaying the feed.

## Reading from several processes

`Database::open_read_only(path)` (or `Options::new().read_only(true)` with `open_with`) opens an existing database for reading and takes a *shared* lock on the lock file. Any number of read-only handles, in one process or in many, hold it together; a writer is refused with the usual `WouldBlock` error while one is open, and a reader is refused while a writer has the database.

```rust
use segmentum::{Database, Result};

fn main() -> Result<()> {
    let first = Database::open_read_only("shop.sdb")?;
    let second = Database::open_read_only("shop.sdb")?; // another handle, or another process
    for item in first.scan_prefix("user/") {
        let (id, document) = item?;
        println!("{id}: {document}");
    }
    assert_eq!(first.count(), second.count());
    // first.insert(..) is Err(DbError::ReadOnly)
    Ok(())
}
```

The program `core/examples/read_only_usage.rs` (`cargo run -p segmentum --example read_only_usage`) does this around a writer: readers while the file is closed, the writer refused while they are open, and a new reader after the writer has added a document.

- **Nothing is written.** No header is written, no torn tail is cut and no `.torn` file or `.index` snapshot is made, nothing is compacted, and dropping the handle writes nothing. A torn tail is ignored in memory and reported by `recovery()` (with `sidecar` `None`); the next writer cuts it. The data file and its directory need not be writable. The one thing it may create is the empty lock file, if it is missing; if the directory does not allow even that, the database is read without a lock and a writer is not kept out meanwhile.
- **What it reads.** Every read, scan, `find_raw`, `info`, `verify` and `backup` works as on a writable database. Every method that would write (`insert`, `update`, `put`, `update_with`, `delete`, `take`, `delete_prefix`, `delete_range`, `commit`, `compact`, `checkpoint`, `sync`) returns `DbError::ReadOnly`.
- **A fixed view.** The reader sees the database as it was at open, and it cannot change while the handle lives, because no writer can open the database meanwhile. There is no refresh: drop the handle and open it again to see what a writer has committed since. A reader that stays open keeps writers out, so close it where they should not wait.
- **A file that is not finished.** A file that does not exist, or is shorter than a header, is an error (`NotFound`, `NotADatabase`): a reader does not create or complete a database.


## The lock file

Opening `shop.sdb` creates `shop.sdb.lock` next to it (empty; it is never
written to and never deleted) and takes an exclusive lock on it for as long as
the `Database` lives. A second `Database::open` of the same path, in the same or
another process, fails with an `Io` error of kind `WouldBlock` ("database file
is already open in another process or handle"). `Database::verify_file` takes a
shared lock on the same file, so it refuses a database that is open for writing
and does not mind other verifiers; a data file without a lock file (a copy made
by another tool, say; `backup` leaves one next to its copy) is verified without one, and `verify_file` never creates it. A `Scan`
that outlives the `Database` keeps the lock until it is dropped.

A database opened with `Database::open_read_only` takes a shared lock on the same file instead, see [Reading from several processes](#reading-from-several-processes).

What this protects against: two openers that use this library, from threads of
one process or from different processes on the same machine (a lock on a
local file; do not rely on it on network file systems). On Unix an open
database also holds a lock on the data file itself, exclusive for a writer and
shared for a read-only one, so an opener that reaches the same file by another
name, through a hard link, or after the lock file was deleted is kept out as
well. The lock file is still the main lock, because Windows enforces a lock
against every other handle, including the process's own, which would rule out
the pool of read handles on the same file; so on Windows there is no lock on
the data file, and those three ways in stay open there.

What none of it protects against: a program that ignores the locks and opens
`shop.sdb` for writing by itself is not stopped on any platform, and neither
are a backup tool or an editor. Its writes can interleave with the database's
and corrupt the log, which the checksums will report (open and `find` fail),
but not prevent. Copy the data file only when the database is closed, or use
[`backup`](#online-backup) while it is open.

Lookups per second, 100,000 documents, release build, median of 7 runs, two
rounds of each build run alternately on the same machine (AMD Ryzen 5 9600X, 12
logical processors; the writer, when present, commits one document at a time
with fsync). Windows 11, `bench --concurrent`:

| readers | idle, before | idle, after | with writer, before | with writer, after |
|--------:|-------------:|------------:|--------------------:|-------------------:|
| 1 | 176K, 209K | 206K, 219K | 140K, 213K | 199K, 213K |
| 4 | 148K, 155K | 443K, 447K | 148K, 144K | 420K, 409K |
| 8 | 109K, 150K | 462K, 466K | 142K, 151K | 463K, 472K |

The single-reader figure did not get worse (it varies by 20% from run to run on
this machine, the old build as much as the new one). Eight threads do about
three times what one does instead of two thirds of it, and the writer's
throughput is unchanged (1,514 and 1,522 commits per second alone, before and
after). Linux (WSL2), same method, before and after, for the claim that the pool
costs nothing there:

| readers | idle, before | idle, after | with writer, before | with writer, after |
|--------:|-------------:|------------:|--------------------:|-------------------:|
| 1 | 715K, 833K | 908K, 798K | 821K, 861K | 917K, 662K |
| 4 | 3.02M, 3.29M | 3.36M, 3.04M | 3.09M, 2.96M | 3.26M, 2.72M |
| 8 | 4.81M, 5.04M | 5.40M, 4.92M | 4.82M, 4.55M | 4.98M, 4.36M |

## File format

A database is one file: a 32-byte header (signature, format version, feature flags, a random 64-bit database id and a CRC-32C) followed by commit frames, each with its own header checksum. [FORMAT.md](./FORMAT.md) specifies it byte by byte, together with the exact recovery rule and the index snapshot, so that an independent implementation needs only that document. The worked example in it is checked byte for byte by the tests.

The format costs bytes: a one-document frame adds 27 bytes plus the key to the BSON (the 16-byte frame header and trailer, and the operation's kind, lengths and checksum), a document in a batch adds 11 bytes plus the key, and compaction merges documents into frames of up to 100. A snapshot is about the key plus 14 bytes per live document, in a file of its own.

Besides the database file, an open database has up to seven files next to it, named after it with a suffix. `.lock`, `.index`, `.index.tmp`, `.compact` and `.torn` hold nothing that the database file does not, and deleting one of them loses no document. `.secondary` and `.secondary.tmp` are different: the definitions of the [secondary indexes](#secondary-indexes) exist nowhere else, so deleting `.secondary` loses the list of indexes, and the database then opens without them. On Unix every one of these files but the empty `.lock` is created with the permissions of the database file, except that its owner may always read and write it, so a database that only its owner can read does not get a side file that everybody can read. A `.compact`, `.index.tmp` or `.secondary.tmp` left by a crash is removed when the database is next opened for writing.

## Benchmark

`core/examples/bench.rs` measures single and batched commits (with and without fsync), open time, reads, compaction and file size per document, and with `ws/...` keys: open time, memory per key, lookups from 1, 4 and 8 threads with and without a committing writer (with latencies), prefix scans (ids spread over the file, and a journal written in key order, from both ends, and one field of each document read decoded or raw; `--scans`), open with an index snapshot, the cost of writing one, how long a compaction holds writers and readers (`--snapshots`, `--compaction`), what long read-lock holders do to a writer (`--starvation`), secondary indexes (build, open, memory, lookups, the last entries of a range and the cost of writes; `--indexes`) and the cost of the recovery search (`--recovery`). Every figure is the median of several runs. Point `--dir` at the disk you care about, because fsync cost is the disk's:

```bash
cargo run --release -p segmentum --example bench -- --dir /path/on/the/disk
cargo run --release -p segmentum --example bench -- --quick --runs 3
cargo run --release -p segmentum --example bench -- --concurrent
```

The figures in this document were measured on the machines named next to them, with these commands.

## Building and testing

```bash
cargo build --release
cargo test --all --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
```

The tests cover:

- Every operation, with edge cases and error messages; the file header (wrong signature, a pre-0.2 file, newer versions, unknown feature flags, a damaged checksum, short files); batches (validation errors that leave the file untouched, ordering, the size and operation limits).
- Integrity: every single-bit flip, every overwritten byte and every truncation point of a small database is applied to a copy of the file, and the result has to be an error or a state the database really passed through.
- Seeded model tests: thousands of random operations, batches, compactions and reopens, compared with a `BTreeMap` after every step, prefix scans and ranges included, and a multi-threaded variant in which several threads run their own sequences against their own prefixes while watchers check an invariant across keys in every snapshot.
- Concurrency: readers against a committing writer with and without compactions, no snapshot ever seeing half of a batch, scans held across compactions, a reader that completes while a writer is stopped inside its fsync, poisoned locks, and the replaced file staying readable.
- Crash recovery, compaction output and failure points, and `verify` on clean and damaged files.
- The recovery search bound: crafted files of 16 to 72 MiB (a valid frame header every 16 bytes, frames that claim the maximum size, frames nested inside one another, a header-shaped pattern at every offset), each opened and verified against a stated time that a quadratic search would miss by hours.
- Fault injection: every file operation of a commit (insert, update, put, delete, batch), of an explicit sync, of a compaction, of a checkpoint, of a `delete_prefix` and of a backup fails in turn, alone and in neighbouring pairs, with and without half of a write left behind, and the database has to be fully usable or stopped, never show a failed commit, and reopen to a state the call could have left; a failed automatic compaction does not fail its commit.
- The lock file, including a second process that tries to open a database this one holds and the other way round.
- Index snapshots: the format is implemented a second time in the tests, from FORMAT.md, and the library's snapshot has to match it byte for byte; every bit flip and every truncation of a snapshot gives the database a full walk gives; stale, foreign, later, past-the-end and mid-frame snapshots are ignored; a crash at every point of writing one leaves the old snapshot or none; every bit of a log with a snapshot next to it is flipped; the model tests checkpoint, close, reopen with and without the snapshot and compare with a `BTreeMap` after every step.
- Automatic compaction (bounded file size under a hot document, the floor and the share, no thrashing, readers during compaction) and `delete_prefix` / `delete_range` against the model.

The compiled programs in `core/examples/` are built by `cargo test`, and a test checks that the quickstart and the batch, scan and feed programs shown in this guide are those files, word for word, and that the first example in the README is `core/examples/first_steps.rs`. The other code here is written to be read rather than run; `core/examples/` has longer runnable programs for secondary indexes, read-only opens and a job queue.

## Minimum supported Rust version

The library, `segmentum`, needs Rust 1.91. The command-line tool, `segmentum-cli`, needs Rust 1.95. Both were measured with the committed `Cargo.lock` (`cargo test --locked`), are declared as `rust-version` in the manifests, and CI tests each at exactly that version. What each toolchain did:

| Toolchain | `segmentum` | `segmentum-cli` |
|-----------|-------------|-----------------|
| 1.89, 1.90 | does not build: `str::floor_char_boundary` is not stable yet | does not build (library) |
| 1.91 | builds, tests pass | does not build: `rustyline` 19 uses `cfg_select!` |
| 1.94 | not run | does not build: the same |
| 1.95 | builds, tests pass | builds, tests pass |
