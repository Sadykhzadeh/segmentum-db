<h1 align="center">Segmentum</h1>

<p align="center"><i>A document database that lives inside your Rust program.</i></p>

<p align="center">
  <a href="https://crates.io/crates/segmentum"><img alt="crates.io" src="https://img.shields.io/crates/v/segmentum.svg"></a>
  <a href="https://docs.rs/segmentum"><img alt="docs.rs" src="https://img.shields.io/docsrs/segmentum"></a>
  <a href="https://github.com/Sadykhzadeh/segmentum-db/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Sadykhzadeh/segmentum-db/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/Sadykhzadeh/segmentum-db/blob/master/LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
</p>

<p align="center">
  <a href="#get-started">Get started</a> ·
  <a href="#what-you-can-do-with-it">What it does</a> ·
  <a href="#pull-the-plug">Crash safety</a> ·
  <a href="#is-it-for-you">Is it for you?</a> ·
  <a href="https://github.com/Sadykhzadeh/segmentum-db/blob/master/GUIDE.md">Full guide</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/demo/session-light.gif">
    <img alt="storing three documents, then filtering, sorting and grouping them in the segmentum command line" src="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/demo/session.gif" width="880">
  </picture>
</p>

Your program needs to remember things: users, orders, jobs, settings, a history of
events. Segmentum lets it do that without a database server. Add the crate, open a
file, and put documents in it. There is nothing to install, configure or keep running.

- **Your data survives crashes.** When a write returns, it is on the disk. If the
  power goes out in the middle of the next one, everything before it is still there.
- **It never hands you damaged data.** Every record has a checksum. If the disk
  corrupts something, you get an error and not a wrong answer.
- **Several changes, one step.** Group writes into a batch, and either all of them
  happen or none does.
- **It is fast.** Finding a document by its id takes about 1.5 microseconds, and
  saving one safely was quicker than SQLite in [every run we measured](#how-fast-is-it).
- **It is made for threads.** Any number of them can read while one writes, and
  readers never wait for the disk to finish a write.
- **It is small.** Two dependencies, `bson` and `log`.

## Get started

```bash
cargo add segmentum
cargo add bson
```

```rust
use bson::{Bson, doc};
use segmentum::{Database, IndexSpec, Result};

fn main() -> Result<()> {
    // The whole database is this one file. It is created if it is not there.
    let db = Database::open("shop.sdb")?;

    // Each document is safely on disk when the call returns.
    db.put(doc! { "_id": "user/alice", "name": "Alice", "city": "Baku" })?;
    db.put(doc! { "_id": "user/bob", "name": "Bob", "city": "Ganja" })?;

    // Find a document by its id...
    println!("{:?}", db.find("user/alice")?);

    // ...or by any field, once there is an index on it.
    if db.indexes().is_empty() {
        db.create_index("by_city", IndexSpec::field("city"))?;
    }
    for item in db.find_by("by_city", &Bson::from("Baku"))? {
        let (id, user) = item?;
        println!("{id}: {user}");
    }
    Ok(())
}
```

That is a complete program. Run it twice, and the second time the data is already there.

### Try it without writing code

The command line shown at the top is a separate tool that opens the same files:

```bash
cargo install segmentum-cli --locked
segmentum --file shop.sdb
segmentum --file shop.sdb -c "select where city = \"Baku\""   # one command, then exit
```

Or download it ready to run for Linux, macOS or Windows from the
[latest release](https://github.com/Sadykhzadeh/segmentum-db/releases/latest). Type `help` to see what it can do.

## What you can do with it

| You want to | You write |
|---|---|
| Save a document, new or not | `db.put(doc! { "_id": "user/alice", "age": 31 })` |
| Read it back | `db.find("user/alice")` |
| Change it safely while other threads do the same | `db.update_with("user/alice", \|user\| ...)` |
| Delete it and get what was there, once, whoever else asks | `db.take("job/001")` |
| Make several changes that happen together | `db.commit(batch)` |
| List everything under a prefix, in order | `db.scan_prefix("user/")` |
| Find documents by a field | `db.find_by("by_city", &city)` |
| Refuse two users with the same email | `IndexSpec::field("email").unique()` |
| Hear about every change as it happens | `db.subscribe()` |
| Copy the database while it is in use | `db.backup("copy.sdb")` |
| Read one file from several programs | `Database::open_read_only("shop.sdb")` |

Complete programs, including a job queue shared by four threads, are in
[`core/examples`](https://github.com/Sadykhzadeh/segmentum-db/tree/master/core/examples).

## Pull the plug

Here the last write is cut off halfway, as a power failure would leave it.
Segmentum notices, sets the broken piece aside in a separate file and carries on with
everything that was saved before:

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/demo/crash-light.gif">
    <img alt="cutting the end off a database file, then opening it: the unfinished write is removed and the earlier documents are there" src="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/demo/crash.gif" width="880">
  </picture>
</p>

This is tested harder than it is shown. The test suite flips every single bit of a
database file, cuts it at every possible length and makes every disk operation fail in
turn. Each time, the database has to come back in a state it was really in, or say clearly
what is wrong.

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/how-it-works-light.svg">
    <img alt="a write is checksummed and appended to one file, then the index in memory is updated; a read looks the id or field up in the index and reads one record from the file" src="https://github.com/Sadykhzadeh/segmentum-db/raw/HEAD/docs/how-it-works.svg" width="880">
  </picture>
</p>

Segmentum only ever adds to the end of its file, so a crash cannot harm what is
already there. An index in memory knows where each document is, which is why a lookup
is one short read. Space left by old versions is reclaimed automatically.

## How fast is it?

Compared with SQLite on the same disk, with the same 100,000 documents and the same
promise that a finished write is on the disk:

| | Segmentum | SQLite | |
|---|---:|---:|---|
| Save one document safely | 1.02 ms | 4.92 ms | **4.8x faster** |
| Load 100,000 documents | 0.93 s | 3.77 s | **4.0x faster** |
| Find a document by id | 1.51 µs | 2.39 µs | **1.6x faster** |
| Count 10,000 documents by prefix | 0.05 ms | 0.47 ms | **10x faster** |
| Read 10,000 documents by prefix | 10.1 ms | 7.5 ms | 1.3x slower |
| Open the database | 3.8 ms | 0.2 ms | 20x slower |

One run on one computer. Saving and loading depend mostly on the disk, and in other
runs Segmentum was between 1.4 and 7 times faster at them. The program, the method and
every run are in [`compare/`](https://github.com/Sadykhzadeh/segmentum-db/blob/master/compare/README.md), so you can try it on your own disk.

## Is it for you?

| A good fit | Look elsewhere |
|---|---|
| Desktop apps, command-line tools, background services | Several programs have to write at the same time |
| Job queues, event journals, local caches, settings | You need SQL, joins, or queries on any field from code |
| Documents whose shape changes over time | There are too many ids to keep in memory (about 100 bytes each) |
| You want one file you can copy and back up | You need encryption or an async API |

For most of the right-hand column, SQLite or a database server is the better choice.

## Learn more

- [**The guide**](https://github.com/Sadykhzadeh/segmentum-db/blob/master/GUIDE.md): every feature, promise, limit and measurement in detail
- [**API reference**](https://docs.rs/segmentum) on docs.rs
- [**Command line**](https://github.com/Sadykhzadeh/segmentum-db/blob/master/GUIDE.md#command-line): filters, sorting, grouping, CSV, import and export
- [**File format**](https://github.com/Sadykhzadeh/segmentum-db/blob/master/FORMAT.md), described byte by byte
- [**Changelog**](https://github.com/Sadykhzadeh/segmentum-db/blob/master/CHANGELOG.md) and [**contributing**](https://github.com/Sadykhzadeh/segmentum-db/blob/master/CONTRIBUTING.md)

Segmentum needs Rust 1.91 or newer, and the command-line tool Rust 1.95.

## License

MIT, see [LICENSE](https://github.com/Sadykhzadeh/segmentum-db/blob/master/LICENSE).
