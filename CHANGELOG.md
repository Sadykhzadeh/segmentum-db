# Changelog

## Unreleased

The library's changes are additions. In the `segmentum-cli` package's library, `CommandError` has new variants and is now `#[non_exhaustive]`, which breaks a `match` on it that lists every variant. It also has a new module, `text`, with the decoding of scripts and import files, and `repl::run_lines` and `repl::Flow`. `run_script` reads standard input for the path `-` (a file of that name is `./-`), and `run_repl` returns an error for a failure of the line editor other than Ctrl-C and Ctrl-D, where it returned `Ok`. An argument of `select`, `delete`, `count` or `scan` that starts with `"` is read as a JSON string.

### Library

- `Database::update_with(id, f)` reads a document, lets `f` change it and stores it with no other write in between, so a read-modify-write from several threads loses nothing. It returns `Ok(false)` without calling `f` if there is no such document, and keeps the stored `_id`, first, whatever `f` does to it. `f` runs under the writer mutex: a write, `compact`, `delete_prefix`, `delete_range` or `subscribe` called from it deadlocks.
- `Database::find_raw`, `Database::get_many_raw` and `Scan::raw` read documents as the BSON bytes stored in the file (`bson::RawDocumentBuf`), checksums verified, without decoding them into a `Document`. A scan that reads one field from each document took 20 ms instead of 52 ms in `bench --scans` (100,000 documents).
- Automatic compaction now also waits for the file to grow by an eighth of what the last compaction left. A policy with a tiny `min_dead_bytes` (`CompactionPolicy::new(0.0, 0)`, say) compacted after every commit, copying the whole database each time; now compactions copy at most about nine bytes per byte committed, whatever the policy. At open the rule counts from what a compaction would leave of the file, so a program that opens the database, commits a little and exits does not compact it every time, and a file opened full of dead bytes is still compacted at its first commit.
- Opening a directory fails with `ErrorKind::IsADirectory` before anything is created; on Windows it failed as "access is denied" and left a `.lock` file beside the directory.
- `Scan` and `RawScan` implement `FusedIterator`, and they and the `Options` builder methods are `#[must_use]`: a scan that is never iterated, or options whose result is dropped, are a warning.
- `Database`, `Scan` and `RawScan` implement `Debug` (the path, `sync_on_write` and whether writes are stopped; how many entries a scan has left), so a struct holding one can derive it.
- `Database::verify_file` reports an empty file, a prefix of a header and a file of up to 32 zero bytes as a torn tail at offset 0, the interrupted creation `open` finishes by writing the header again; it reported damage that `open` refuses. `--verify` says so ("open writes the header again").
- An automatic snapshot that fails (a full disk, a read-only directory) is tried again once the log has grown by the threshold once more, not after every commit; each try serialised the whole index.
- A checkpoint that a compaction overtook (it copied the index of the old file and finished after the swap) no longer records its length in the old file as the snapshot mark of the new one, which could hold automatic snapshots back.
- `Database::open`, `Database::verify_file` and `Database::backup` follow a symbolic link to the file it points to. A database opened by the name of a link and by the name of its target was taken for two databases, each with its own lock file, so both could be open for writing at once; and a compaction replaced the link with a regular file and left the target as it was. A backup to a link to an open database is refused, as one to its own name is.
- `Database::open` keeps a relative path as an absolute one. After the process changed its working directory, the index snapshot, the file a compaction writes and the files of a checkpoint were written in the new directory instead of beside the database.

### Command-line tool

- `export <path>` and `import <path>`: every document to a file of one extended-JSON document per line, and back, keeping every BSON type and the order of the fields. Every document of an import is checked (that it is an object, its `_id`, its size) before anything is written, so a bad line imports nothing; `export` never overwrites an existing file.
- `select <id>` prints the document as relaxed extended JSON, which `put` and `insert` take back, instead of bson's display form.
- `update` takes an id that contains spaces when it is written as a JSON string: `update "my doc" {...}`. `select` and `delete` take a quoted id too, so an id that is `*` or starts or ends with a space can be named; an id that itself starts with `"` is now written quoted, `select "\"x\""`.
- `count` without a prefix counts every document.
- `checkpoint` writes the index snapshot on demand.
- `info` says how the database was opened: from the index snapshot and how many frames after it, or by reading the whole log and why a snapshot that is there was not used.
- The table of `select` and `scan` shows each document's fields in the document's order, as `select <id>` and `export` do, instead of sorted by name.
- `--script -` reads the script from standard input.
- `exit` in a script stops it without an error, where it was an unknown command that failed the script.
- `import` refuses an integer above `i64::MAX` with its line, as `put` does, instead of storing a rounded double; if the file changes between the check and the import, the error says how many documents were stored instead of "nothing was imported", and a file cut short or added to between the two reads is that error too, where the documents of the last batch were stored or lost without a word. A failed `export` removes the part of the file it wrote.
- `scan` and `count` take a quoted prefix (`count "user "`), which keeps spaces at its ends. The table escapes control characters in ids and field names as it did in values, so a stored id can no longer break a row or send the terminal an escape sequence.
- `--file` or `--script` given twice is an error; the last one won without a word, so a script meant for one database could run on another.
- A failing script command is reported once, with its line number, where it was printed twice. Output to a pipe whose reader has gone (`segmentum -s dump.sdbl | head`) stops the script with an error instead of a panic. The prompt's banner did panic in that case; the session now ends without one.
- An error reading or writing a file names it: the script, the database that failed to open, the file of `import`, `export`, `backup` or `--verify`, where it said only "No such file or directory". `--verify` names the file for damage it finds too.
- Scripts and import files may be UTF-8 with a byte order mark (Notepad, PowerShell's `-Encoding utf8`) or UTF-16 with one, which is what Windows PowerShell 5.1's `>` and `Out-File` write by default; both were refused, or failed on their first line.
- `put`, `insert`, `update` and `import` refuse a whole number outside the `i64` range (`-9223372036854775809`, `123456789012345678901234567890`), as they already did one between `i64::MAX` and `u64::MAX`; it was stored as a rounded double without a word. Write `1.0e30` for a double.
- `put`, `insert` and `update` store a negative whole number that fits in 32 bits (`-5`) as an Int32, as they did a positive one and as `import` does; it was an Int64, so the same document differed in its types by the command that stored it. `{"$numberLong": "-5"}` is still an Int64.
- The hint at the end of a cut-off `scan` writes a prefix with spaces at an end, or one that starts with a quote, in quotes (`Use 'scan "user " *' to show all`); `scan user  *` as it printed it showed the documents of `user`.
- A quoted id or prefix that is not closed (`count "abc`) is reported as "Invalid quoted argument", where it said "Invalid document".
- `export`, `import` and `backup` take a path in quotes, written as an id is (`export "my file.jsonl"`); the quotes were part of the file name.
- In the REPL, Ctrl-C drops the line being typed instead of leaving, and `#` comments in pasted lines are skipped.
- A date after the year 9999 is shown as the instant it is: `select <id>` prints it in canonical form (`{"$date": {"$numberLong": "..."}}`) and the table as `DateTime(<milliseconds>)`, where both printed 9999-12-31T23:59:59.999999999Z whatever the date was.
- `import` names the line of a file that is not UTF-8 (`Line 3 is not a document, nothing was imported: stream did not contain valid UTF-8`); it said only that the file was not valid UTF-8, which in a large file leaves the line to be found by hand. A script, or standard input with `--script -`, that is not UTF-8 says at which line (`stream did not contain valid UTF-8 at line 3`).
- `info`, `verify`, `compact` and `checkpoint` refuse an argument (`Usage: verify`); it was ignored, so `verify other.sdb` reported on the open database as if it were that file.
- `import` refuses a pipe or a device (`import /dev/stdin`) as "not a regular file". It reads its file twice, to check it and to store it, so the second read found nothing and it reported `Imported 0 documents`; a named pipe made it wait forever.

## 0.2.0 (2026-12-15)

The first public release of Segmentum, an embeddable document database for Rust: BSON documents under string ids in one append-only file, with checksummed atomic commits, an ordered index and prefix scans, and a `Database` that many threads share.

**File format 1.** Files written by the earlier, unpublished 0.1 builds (no header, no checksums) cannot be opened and there is no converter. Such a file is refused with a message that says so and is left untouched. Format 1 is specified byte by byte in [FORMAT.md](./FORMAT.md).

The command-line tool parses its own arguments and prints the library's log on stderr at the level in `SEGMENTUM_LOG` (`warn` by default); it depends on `bson`, `log`, `rustyline`, `serde_json` and `tabled`.

Minimum supported Rust versions, measured: 1.91 for the library (`segmentum`) and 1.95 for the command-line tool (`segmentum-cli`, whose `rustyline` dependency needs it). The packages are `segmentum` and `segmentum-cli`; the binary is `segmentum`.

### Storage and recovery

- The file starts with a 32-byte header holding a signature, the format version, feature flags, a random 64-bit database id and a CRC-32C. Open refuses a wrong signature, another version, unknown feature flags and a damaged header. The id is chosen when the file is created, kept when frames are appended and replaced by compaction (a compacted file is a different file); the index snapshot is tied to it.
- Every write is one commit frame with a CRC-32C on each operation, on the frame, and on the frame header alone. A single insert, update or delete is a frame of one operation. A one-document frame adds 27 bytes plus the key to the BSON; a document inside a batch adds 11 bytes plus the key.
- Recovery applies a frame only if all of its checksums verify. A bad frame with nothing valid behind it is a torn tail and is cut off; a bad frame followed by a valid one is damage in the middle of the file, and `open` fails with `CorruptedData` naming the offset instead of dropping the commits that came after it. A zero-filled file of at most 32 bytes is treated like a header cut short, and the header is written again.
- `open` does not cut bytes off the end of a file silently: it first writes them to `<file name>.torn` next to the database (skipped if they are all zero; if the copy fails the open fails and the file is left alone). `Database::recovery()` and the `Recovery` type report the offset, the number of bytes, whether they were all zero and the sidecar's path.
- The recovery search behind a damaged frame takes time linear in the size of the file, whatever the file contains. A frame header carries its own CRC-32C, so an offset that does not start a frame is rejected after twelve bytes, and candidates that pass the header check are charged against a budget of four times the searched range; past it the file is refused as damaged rather than cut. Measured on a 1 GB file, `verify_file` takes 0.3 to 0.5 s in the worst cases (see the README).
- `find` verifies the checksum of the record it reads, and compaction verifies every document it copies.
- A database that cannot be sure of the end of its file stops writing. If a failed write cannot be cut back, an fsync fails, or the directory sync after a compaction fails, every later write, `sync` and `compact` returns `DbError::WriteStopped` (and `Database::stopped()` says why) while reads keep working; reopening decides what the file holds. Every file operation of a commit and of a compaction is a numbered point at which the tests make it fail, alone and in pairs, with half of a write left behind.
- `Database::verify` and `Database::verify_file` check the header and every checksum without changing anything, and report torn tails and corruption separately. `verify_file` works on a file that `open` refuses.

### API

- `WriteBatch` and `Database::commit`: inserts, updates and deletes committed as one atomic frame, validated as a whole before anything is written, up to `MAX_BATCH_BYTES` and `MAX_BATCH_OPERATIONS`.
- The `_id` of a document must be a string or an ObjectId. Any other type is the error `UnsupportedIdType`, which names the type; `WriteBatch::insert` returns `Result<String>` for the same reason. Messages for an id that is too long count bytes and do not panic inside a multi-byte character.
- `scan_prefix`, `range`, `ids`, `ids_with_prefix` and `count_prefix`: ordered reads of everything under a prefix or between two ids, as consistent snapshots. The `Scan` iterator reads its documents lazily and verifies each checksum.
- `Database::delete_prefix` and `Database::delete_range` remove every key in a prefix or range in frames of at most 1,000 deletions, for trimming a journal.
- `Database::database_id()`, `Database::stopped()`, `Database::info()` (with the format version) and the `DbError` variants `NotADatabase`, `UnsupportedVersion`, `UnsupportedFeatures`, `BatchOperation`, `BatchTooLarge`, `BatchTooManyOperations` and `WriteStopped`.
- Every public item is documented, and the documentation is built with warnings denied.
- `WriteBatch::put` and `Database::put`: an upsert, which stores a document under its `_id` whether or not the id exists, so that a caller does not have to read before every write. The id and size are checked as for an insert; a missing `_id` gets a new ObjectId. It is written as the same put operation as an insert or an update.
- Reverse scans: `Scan` is a `DoubleEndedIterator`, so `.rev()` reads a prefix or range from the last id down, from the same snapshot. `Database::scan_prefix_last(prefix, n)` and `Database::range_last(bounds, n)` copy only the last `n` entries of a prefix or range, so "the newest `n` operations" costs time in proportion to `n` and not to the size of the prefix.
- `Scan::ids_and_sizes` turns any scan into its ids, each with the size in bytes of its BSON document, without reading a document: the sizes come from the index. For counting and budgeting the space under a prefix.
- `Database::backup(dest)`: a consistent copy of an open database, written without holding up readers or writers (the committed part of an append-only log never changes, so it is copied without a lock), with its own index snapshot so that the copy opens without replaying the log. Written to `<dest>.partial` and renamed into place; refuses a destination that is an open database, itself included. Works on a database that has stopped accepting writes.
- `Database::subscribe()`: a change feed. The receiver gets, for each commit, the ids it changed (`Changed::Put` / `Changed::Deleted`), after the commit is durable and visible and in commit order; failed commits and compactions send nothing.
- `WriteBatch::remove`: a delete that does not mind a missing id. It writes a delete if the id is there and nothing if it is not, so a caller that wants an id gone does not have to read first. `WriteBatch::delete` still rejects the batch for a missing id.
- `Database::contains(id)` asks the index whether a document exists, without reading it. `Database::get_many(ids)` reads several documents by id: the ids are looked up under one hold of the read lock and the bytes are read in file order, documents that lie close together with one call, as a scan reads them.
- The crate re-exports `bson` (`segmentum::bson`), the version it is built against, so that a caller can name `Document` and use `doc!` without keeping a dependency of its own in step.
- `DbError` and the report types (`Recovery`, `DbInfo`, `VerifyReport`, `VerifyProblem`, `ProblemKind`, `OpenReport`, `SnapshotStatus`, `Changed`) are `#[non_exhaustive]`, so that a later release can add a variant or a field without breaking callers. An update of a document without an `_id` is the error `DbError::MissingId`.

### Concurrency

- `Database` is `Send + Sync` and every method takes `&self`; an `Arc<Database>` serves any number of readers while one writer commits. A writer mutex serializes `insert`, `update`, `delete`, `commit` and `compact`; a commit writes and syncs holding only that mutex and takes the lock around the index for writing only to apply a durable frame. Readers take it only to look an entry up or to copy a set of entries, and read the bytes with positional reads (`pread`, `seek_read`) outside it. Readers never wait for an fsync, never see a commit before it is durable, and see a batch whole or not at all.
- Compaction runs under the writer mutex and swaps the file and the index in one short step; scans that were already running finish on the old file. A panic in one thread does not poison the database.
- The single-process lock is a separate `<name>.lock` file, and the data file itself is not locked, so that every file can have a pool of read handles. Reads scale with threads on Windows (1, 4 and 8 readers: 175K, 106K and 105K lookups per second without the pool; 4 and 8 readers do 3 to 4 times as many with it, see the README). The lock is advisory: a program that ignores the lock file is not stopped.
- The index is ordered (a `BTreeMap`, keys compared bytewise), which is what gives prefix and range reads. Measured on a million `ws/<16 hex>/<26 chars>` keys: the index takes 108 bytes per key and opening takes about 1.12 s without a snapshot.

### Fast open and compaction

- **Index snapshots**: a side file `<name>.index` with the index as of a known offset of the log, so that open reads only the frames after it (1M documents with random-looking keys: 1.12 s to open without, 0.16 s with). Written by `Database::checkpoint()`, by `close(self)` (dropping the database does the same on a best-effort basis once 64 KiB of log are uncovered), after every compaction, and automatically after 16 MiB of log growth (settable, or off). Written atomically; used only if intact, for this file's id, and ending at the verified last frame it recorded, and ignored silently otherwise. `Database::open_with(path, Options)` with `Options::full_walk(true)` opens without it; `Database::open_report()` says how the index was built; `verify` also checks a snapshot against the log (`VerifyReport::snapshot`). With a snapshot, open does not read the part of the log it covers, so damage there is found by `find` and by `verify`, not at open.
- **Automatic compaction**: after a commit, if the dead bytes are above a share of the file and above an absolute size (`CompactionPolicy::new(share, bytes)`, default half and 64 MiB; the struct is `#[non_exhaustive]` so that a condition can be added later, settable at open and later, or off), the committing thread compacts; readers go on. It waits for the file to grow by the absolute size after each compaction, so it cannot thrash. Compaction writes frames of at most 100 operations.
- If the final `fsync` of the directory after a compaction fails, the compaction is reported as an error after the new file is already in use.

### Command line

- `segmentum --file <path>` is a REPL; `--script <path>` runs a script of the same commands and stops with a non-zero exit code at the first error. Commands: `insert`, `update`, `delete`, `select`, `scan <prefix>`, `count <prefix>`, `info`, `verify`, `compact`.
- `segmentum --file <path> --verify` checks a file with `Database::verify_file` instead of opening it, so it works on a file that `open` refuses.
- `insert`, `put` and `update` with a document that is not valid JSON say what is wrong and where (line and column), where they only said "Invalid command format".
- `select` cuts a long string on a character boundary.
- `select` and `scan` cut a string after 50 characters, not 50 bytes (a Cyrillic string of 30 letters was cut), and show a newline, a tab or another control character in a value as an escape (`\n`, `\t`, `\u{7}`), so that a value stays on one line of the table.
- `select` and `scan` show every field of a document, including one whose name sorts before `_id`, such as one that starts with a capital letter or a digit.
- `select` reads only the 50 documents it shows (all of them for `select *`), as `scan` does, where it read and decoded every document first: on 300,000 documents it took 435 ms and takes 21 ms (release build, WSL2, median of 7). A damaged record beyond the first 50 no longer stops it.
- `select` and `scan` show a double with its shortest round-trip digits (`0.001`, `2.0`, `1e300`), where they rounded to two decimals (`0.00`, `2.00`, and every digit of `1e300`).
- `select` and `scan` show a binary value as `Binary(<subtype>, <n> bytes)` (a UUID as `UUID("...")`), a date as `ISODate("...")`, a decimal as `NumberDecimal("...")`, a timestamp as `Timestamp(<seconds>, <increment>)`, a regular expression as `/pattern/options` and an ObjectId as `ObjectId("...")`, where they printed the debug form of the value, which for a binary value was every byte as a number. A long pattern or piece of code is cut with an ellipsis like a long string.
- A line that is not a command is answered with `Unknown command '<word>'; type 'help' for the list`, and a command without its argument with its usage (`Usage: update <id> <JSON>`), where both only said "Invalid command format". `help` says that `update` replaces the document and ignores an `_id` in the JSON, as it does.
- `update` keeps the ObjectId of a document that was stored without an `_id`, where it turned the id into a string.
- `update` writes the `_id` first in the document, as `insert` of a document with an `_id` leaves it, where it came last.
- `put <JSON>` stores a document under its `_id` whether or not it exists, and `backup <path>` writes a consistent copy of the database with its own index snapshot.

### Performance

- A large index snapshot (64Ki entries and up) is decoded on several threads, with the same checks and, for a damaged snapshot, the same reason as before, and its entries go into the tree without being copied again. Opening a million keys from a snapshot went from about 60 ms to 33 ms with 12-byte keys and from 64 ms to 41 ms with 46-byte keys; 100,000 keys from 4.9 ms to 3.3 ms (WSL2, warm cache, `bench --snapshots`).
- Compaction writes the live documents in key order instead of file order, so a compacted file has the documents of each prefix next to each other and scans read them many to a call. A 100,000-document prefix of a million documents written in random order: about 65 ms to scan after a compaction before, 31 ms now; the compaction itself 1.8 s before, 1.2 s now (WSL2, warm cache). With a cold cache the old file is read at random rather than front to back.
- Compaction reads the records that lie close together in the old file with one read of up to 64 KiB instead of one read each, by the rule a scan uses. A million documents written in key order, half of them deleted: 344 to 382 ms before, 259 to 328 ms now (`bench --compaction`, WSL2, warm cache, clean runs of six alternating rounds; the disk stalled in the others). Documents in random key order read one at a time as before, and took the same time within the noise (400,000 documents, 175 to 215 ms either way).
- Durable commits no longer grow the file one frame at a time. The writer extends the file with zeros a step ahead of the log (an eighth of it, 64 KiB to 16 MiB) and a commit overwrites them, so its fsync has only data to flush. A durable single-document commit went from about 6 ms to under 1 ms on ext4 under WSL2. A frame at least as large as a step is written without preallocation. `bench --commits` runs only the commit measurements. `close` and drop cut the zeros off; after a crash open cuts them like any zero-filled tail, without a sidecar. The file format is unchanged.
- A scan reads documents that lie close together in the file with one read of up to 64 KiB instead of one read each, in both directions. Documents written in key order, as a journal is, come back about twice as fast (100,000 documents in a database of a million: 82 ms before, 38 ms now, Linux, warm cache, `bench --scans`). Documents spread over the file are still read one at a time; damage still fails only the document it is in.
- A scan, `ids()` and `ids_with_prefix` copy the ids they take under the read lock into one buffer instead of allocating each one, so the lock is held for less time, and a scan allocates an id only when it returns it. `scan_prefix(..).rev().take(30)` over 100,000 ids went from 22 ms to 3 ms (`scan_prefix_last` remains the cheap way: 0.01 ms), and opening a scan of a million ids from 165 ms to 116 ms.

### Comparison with SQLite

- `compare/` runs the same workloads on Segmentum and on SQLite and prints a table; the README now has the measured comparison in place of its placeholder. It is a separate workspace, so the library does not depend on SQLite.

### Tests and tooling

- Tests: every single-bit flip and truncation point of a database file and of a snapshot, a seeded model test and a multi-threaded variant compared with a `BTreeMap`, fault injection at every file operation, crafted files for the recovery search bound, the worked example of FORMAT.md byte for byte, the lock file with a second process, and a check that the programs in the README are the files in `core/examples/`.
- `core/examples/bench.rs` measures commit sizes, open time, reads, compaction and file size per document, and (`--snapshots`, `--compaction`, `--starvation`, `--recovery`) open with and without a snapshot, the cost of writing one, how long a compaction holds writers and readers, what a long read-lock holder does to a writer, and the recovery search on a large file.
- Runtime dependencies: `bson` (without its `serde` feature) and `log`. The CRC-32C is the library's own, with the CPU's CRC instruction on x86-64 (SSE 4.2) and AArch64 and a slicing-by-8 table elsewhere, checked against the `crc32c` crate in the tests; these two CPU paths are the only unsafe code in the library. `DbError` implements `Display` and `Error` by hand instead of through `thiserror`.
- Continuous integration runs formatting, clippy, the tests on Linux, Windows and macOS, the minimum Rust versions, the example scripts, the documentation build and a packaging check.
- A `v*` tag builds the command-line tool for Linux (x86-64 and Arm), macOS (Arm) and Windows, runs each packaged binary, publishes the archives with SHA-256 sums, build provenance and the licences of the crates inside as a GitHub release, and then publishes `segmentum` and `segmentum-cli` to crates.io.

## 0.1.1

An internal version with the unversioned, checksum-less file format that format 1 replaced. It was not published.
