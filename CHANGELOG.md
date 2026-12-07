# Changelog

## 0.2.0

This release changes the file format. Files written by 0.1.x cannot be opened
by 0.2 and there is no converter; the file is refused with a message that says
so and is left untouched.

### Changed

- **File format 1**, specified in [FORMAT.md](./FORMAT.md). The file starts with
  a 32-byte header holding a signature, the format version, feature flags, a
  random 64-bit database id and a CRC-32C. Open refuses a wrong signature,
  another version, unknown feature flags and a damaged header. The id is
  chosen when the file is created, kept when frames are appended and replaced by
  compaction (a compacted file is a different file); the index snapshot is tied
  to it.
- Every write is one commit frame with a CRC-32C on each operation, on the
  frame, and on the frame header alone. A single insert, update or delete is a frame of one operation.
- Recovery applies a frame only if all of its checksums verify. A bad frame
  with nothing valid behind it is a torn tail and is cut off, as before. A bad
  frame followed by a valid one is damage in the middle of the file: `open`
  fails with `CorruptedData` naming the offset and no longer risks dropping
  commits that came after it.
- `find` verifies the checksum of the record it reads.
- The recovery search behind a damaged frame takes time linear in the size of
  the file, whatever the file contains. A frame header carries its own CRC-32C,
  so an offset that does not start a frame is rejected after twelve bytes
  (before, deciding that meant reading and checksumming a payload, and a crafted
  file with a plausible header every few bytes made the search quadratic: a
  16 MB one hung it). Candidates that pass the header check are charged against
  a budget of four times the searched range; past it the file is refused as
  damaged rather than cut.
- **A database that cannot be sure of the end of its file stops writing.** If a
  failed write cannot be cut back, an fsync fails, or the directory sync after
  a compaction fails, every later write, `sync` and `compact` returns
  `DbError::WriteStopped` (and `Database::stopped()` says why) while reads keep
  working; reopening decides what the file holds. Every file operation of a
  commit and of a compaction is a numbered point at which the tests make it
  fail, alone and in pairs, with half of a write left behind.
- **The single-process lock moved to `<name>.lock`** and the data file is no
  longer locked, so that every file can have a pool of read handles. Reads
  scale with threads on Windows (1, 4 and 8 readers: 175K, 106K and 105K lookups
  per second before; 4 and 8 readers now do 3 to 4 times as many, see the
  README). A second open fails with the same error as before. The lock is
  advisory: a program that ignores the lock file is not stopped. The separate
  flush handle is gone; writes and their fsync share one handle that no reader
  uses.
- A zero-filled file of at most 32 bytes is treated like a header cut short: the
  header is written again.
- Compaction writes the new format, in frames of at most 100 operations, and
  verifies every document it copies.
- Open no longer decodes BSON, so it is faster; the file is larger by 27 bytes
  plus the key for every single-operation write (11 bytes plus the key per
  document inside a batch).
- `DbInfo` has a new field, `format_version`. The size estimate after
  compaction now includes the header and the frame overhead.
- The CLI `info` command shows the format version.
- The CLI has `--verify` (`cli --file <path> --verify`), which checks a file
  with `Database::verify_file` instead of opening it, so it works on a file
  that `open` refuses. A problem is reported as a torn tail or as corruption.
- The README no longer claims a minimum Rust version; it lists the toolchains
  the project was tested with.

- `open` no longer cuts bytes off the end of a file silently: it first writes
  them to `<file name>.torn` next to the database (skipped if they are all
  zero; if the copy fails the open fails and the file is left alone). A damaged
  last frame, which cannot be told from a torn write, is kept there instead of
  being lost without a trace.

- The `_id` of a document must be a string or an ObjectId. An insert with an
  `_id` of any other type (an integer, say) used to be given a generated id
  instead, silently losing the caller's key; it is now the new error
  `UnsupportedIdType`, which names the type. `WriteBatch::insert` returns
  `Result<String>` for the same reason, and an update with such an `_id` fails
  with the same error.
- The messages for an id that is too long count bytes, which is what the limit
  is, and no longer panic when the shown part of a long id would end inside a
  multi-byte character.

- **`Database` is shareable between threads.** Every method takes `&self` and
  the type is `Send + Sync`; an `Arc<Database>` serves any number of readers
  while one writer commits. A writer mutex serializes `insert`, `update`,
  `delete`, `commit` and `compact`; a commit writes and syncs holding only that
  mutex and takes the lock around the index for writing only to apply a durable
  frame; readers take it only to look an entry up or to copy a set of entries
  and read the bytes with positional reads (`pread`, `seek_read`) outside it.
  Readers never wait for an fsync, never see a commit before it is durable, and
  see a batch whole or not at all. Compaction runs under the writer mutex and
  swaps the file and the index in one short step; scans that were already
  running finish on the old file. A panic in one thread does not poison the
  database. Callers that used `&mut Database` keep compiling.
- Writes go to the tracked end of the log with positional writes instead of
  through the file cursor, and a write that fails or is interrupted by a panic
  is cut back.
- `set_sync_on_write` takes `&self`; `info` no longer walks the index.
- **The index is ordered** (a `BTreeMap`, keys compared bytewise) instead of a
  hash map, so `list()` and `get_all_documents()` are ordered by id. Measured
  on a million `ws/<16 hex>/<26 chars>` keys: a lookup is about 15% slower
  than with a hash map under the same locking (8% slower than 0.1's), opening
  takes about 1.8 times as long, and the index takes 108 bytes per key instead
  of 132; in exchange there are prefix and range reads. The hash map was never
  ordered, so nothing could rely on its order.
- If the final `fsync` of the directory after a compaction fails, the
  compaction is now reported as an error after the new file is already in use
  (before, the database kept writing to the replaced file).

### Added

- **Index snapshots**: a side file `<name>.index` with the index as of a known
  offset of the log, so that open reads only the frames after it (1M documents
  with random-looking keys: 1.12 s to open without, 0.16 s with). Written by
  `Database::checkpoint()`, by `close(self)` (dropping the database does the same
  on a best-effort basis once 64 KiB of log are uncovered), after every
  compaction, and automatically after 16 MiB of log growth (settable, or off).
  Written atomically; used only if intact, for this file's id, and ending at the
  verified last frame it recorded, and ignored silently otherwise.
  `Database::open_with(path, Options)` with `Options::full_walk(true)` opens
  without it; `Database::open_report()` says how the index was built;
  `verify` also checks a snapshot against the log (`VerifyReport::snapshot`).
  With a snapshot, open no longer reads the part of the log it covers, so damage
  there is found by `find` and by `verify`, not at open. See the README and the
  specification in FORMAT.md.
- **Automatic compaction**: after a commit, if the dead bytes are above a share
  of the file and above an absolute size (`CompactionPolicy`, default half and
  64 MiB, settable at open and later, or off), the committing thread compacts;
  readers go on. It waits for the file to grow by the absolute size after each
  compaction, so it cannot thrash.
- `Database::delete_prefix` and `Database::delete_range`: remove every key in a
  prefix or range in frames of at most 1,000 deletions, for trimming a journal.
- `Database::database_id()`, `Database::stopped()` and `DbError::WriteStopped`.

- `scan_prefix`, `range`, `ids`, `ids_with_prefix` and `count_prefix`: ordered
  reads of everything under a prefix or between two ids, as consistent
  snapshots (the new `Scan` iterator reads its documents lazily and verifies
  each checksum). The CLI has `scan <prefix>` and `count <prefix>`.

- `Database::recovery()` and the `Recovery` type: the offset, the number of
  bytes, whether they were all zero and the sidecar's path, when `open` had to
  cut a tail.

- `WriteBatch` and `Database::commit`: inserts, updates and deletes committed
  as one atomic frame, validated as a whole before anything is written.
- `Database::verify` and `Database::verify_file`: check the header and every
  checksum without changing anything, and report torn tails and corruption
  separately. The CLI has a `verify` command.
- The `MAX_BATCH_BYTES`, `MAX_BATCH_OPERATIONS`, `FORMAT_VERSION` and
  `HEADER_SIZE` constants, and the error variants `NotADatabase`,
  `UnsupportedVersion`, `UnsupportedFeatures`, `BatchOperation`,
  `BatchTooLarge` and `BatchTooManyOperations`.
- Dependency: `crc32c` (CRC-32C with hardware acceleration where available).
- Tests: every single-bit flip and every truncation point of a database file,
  a seeded model test, header, batch, verify and compaction tests.
- `bench --recovery` measures the recovery search on a large file (the
  measured bound is in the README).
- The benchmark in `core/examples/bench.rs` covers commit sizes, open time,
  reads, compaction and file size per document, and (`--snapshots`,
  `--compaction`, `--starvation`) open with and without a snapshot, the cost of
  writing one, how long a compaction holds writers and readers, and what a long
  read-lock holder does to a writer.

### Fixed

- The CLI `select` command no longer panics when it cuts a long string inside a
  multi-byte character.

## 0.1.1

Last release with the unversioned, checksum-less file format.
