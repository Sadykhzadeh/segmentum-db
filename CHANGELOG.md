# Changelog

## 0.2.0

This release changes the file format. Files written by 0.1.x cannot be opened
by 0.2 and there is no converter; the file is refused with a message that says
so and is left untouched.

### Changed

- **File format 1**, specified in [FORMAT.md](./FORMAT.md). The file starts with
  a 32-byte header holding a signature, the format version, feature flags and a
  CRC-32C. Open refuses a wrong signature, another version, unknown feature
  flags and a damaged header.
- Every write is one commit frame with a CRC-32C on each operation and on the
  frame. A single insert, update or delete is a frame of one operation.
- Recovery applies a frame only if all of its checksums verify. A bad frame
  with nothing valid behind it is a torn tail and is cut off, as before. A bad
  frame followed by a valid one is damage in the middle of the file: `open`
  fails with `CorruptedData` naming the offset and no longer risks dropping
  commits that came after it.
- `find` verifies the checksum of the record it reads.
- Compaction writes the new format, in frames of at most 100 operations, and
  verifies every document it copies.
- Open no longer decodes BSON, so it is faster; the file is larger by 23 bytes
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

### Added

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
  measured bound is in FORMAT.md).
- The benchmark in `core/examples/bench.rs` covers commit sizes, open time,
  reads, compaction and file size per document.

## 0.1.1

Last release with the unversioned, checksum-less file format.
