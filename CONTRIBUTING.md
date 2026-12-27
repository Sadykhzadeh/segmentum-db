# Contributing

Segmentum is a small library, and changes are easiest to review when they are small too. For anything larger than a fix, open an issue first so that we can agree on what the change should do.

## Building and testing

The workspace has two packages: `core/` is the library (`segmentum`) and `cli/` is the command-line tool (`segmentum-cli`, binary `segmentum`).

```bash
cargo build --all
cargo test --all --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
```

All of these must pass. CI runs the tests on Linux, Windows and macOS, the library's tests also on 32-bit Linux (`i686-unknown-linux-gnu`, where `usize` is narrower than the file's `u64` offsets), and the other checks on Linux. CI also runs the CRC-32C tests under Miri on all three of its paths (the only unsafe code in the library; `cargo +nightly miri test -p segmentum --lib crc::tests`, with `RUSTFLAGS="-C target-feature=+sse4.2"` for the SSE 4.2 one), and `cargo deny --locked check` against `deny.toml` (licences, advisories, yanked versions and crate sources); a new dependency has to pass it, and is a decision to explain in the pull request, since the library depends on `bson` and `log` only. The minimum supported Rust version is in the README and in `rust-version` of each package, and CI tests it. Do not use a language or library feature that needs a newer one without raising it, in the same change, and saying so in the CHANGELOG.

CI runs every script in `examples/` through the built binary, each on a new file; `error_handling_demo` must fail and the others must succeed. To run one yourself:

```bash
cargo build --release
./target/release/segmentum --file /tmp/blog.sdb --script examples/blog.sdbl
```

`examples/error_handling_demo.sdbl` fails on purpose, and the exit code must be non-zero.

### Long-running tests and the benchmark

The seeded model tests, the integrity tests (every bit flip and truncation of a file) and the recovery-bound tests take most of the time of the suite. They are much faster in release mode, which is the way to run them repeatedly:

```bash
cargo test --release -p segmentum --test model --test concurrent_model --test integrity --test recovery_bound
```

The benchmark is `core/examples/bench.rs`. Point `--dir` at the disk you care about, because fsync cost is the disk's:

```bash
cargo run --release -p segmentum --example bench -- --quick --runs 3 --dir /path/on/the/disk
cargo run --release -p segmentum --example bench -- --concurrent
```

`--keys`, `--scans`, `--snapshots`, `--compaction`, `--starvation` and `--recovery` run the other measurements. A change that claims to make something faster or slower needs a figure from this benchmark, with the machine and the command, in the pull request. Figures in GUIDE.md are medians of several runs with their conditions stated; keep it that way.

### Fuzzing

The file parser, the index snapshot loader and the reader of the index definitions file read bytes that may be damaged, and the order of index keys has to hold for any values, so there are four fuzz targets, in `fuzz/` (a crate of its own, outside the workspace, with its own lock file):

- `open_file` writes the input to a file and runs `Database::verify_file` and `Database::open` on it. Both must return `Ok` or `Err` and never panic, hang or grow without bound; a file that `verify_file` calls clean must open; a file that opened must verify clean afterwards (a torn tail having been cut) and open again with the same ids.
- `snapshot_index` puts the input next to a valid log as its `.index` file. Open must succeed, and give the documents a full walk of the log gives.
- `definitions` puts the input next to a valid log as its `.secondary` file (see FORMAT.md). Open must return `Ok` or `Err`; every index it lists must be one that `create_index` accepts, with as many entries as a scan of it returns, and a second open must list the same indexes.
- `index_order` reads the input as BSON documents (or, if it is none, as a type byte, a length and a payload, over and over) and indexes every value in it. Ranges below and above any value must partition the index in order, `scan_index(..).rev()` must be the forward scan reversed, `ids_by`, `index_ids`, `count_index` and `scan_index_last` must agree with `scan_index`, and an index built over the documents must equal one that was there while they were written.

The command parser of the CLI gets the same treatment in a smaller way: `cli/tests/command_noise.rs` runs 20,000 seeded lines made of quotes, braces, escapes and multi-byte characters through `execute_command`, none of which may panic. A parsing bug found elsewhere gets its line added to that test's pieces.

The first byte of an input is a mode, the rest are the bytes of the file. Bit 0 of the mode recomputes the checksums that the bytes still allow before the file is used (for `definitions`, the one at the end; `index_order` has no checksum and ignores the mode), so that a mutated file gets past them to the checks behind (a fuzzer cannot guess a CRC-32C; with it a snapshot may lie about its entries, which its checksum is not meant to catch, so only the absence of a panic is checked). Mode 3 also compacts the database.

The same checks run as an ordinary test, `core/tests/fuzz`, on mutated copies of valid files made with a seeded generator: 1,500 inputs for the first target, 20,000 for the second, 2,000 for `definitions` and 300 for `index_order`, or the number in `SEGMENTUM_FUZZ_INPUTS`. To run longer, or under cargo-fuzz (nightly Rust and `cargo install cargo-fuzz`):

```bash
SEGMENTUM_FUZZ_INPUTS=200000 cargo test --release -p segmentum --test fuzz

# valid files as the starting corpus, then the fuzzer
SEGMENTUM_FUZZ_SEEDS=/tmp/seeds cargo test -p segmentum --test fuzz -- --ignored write_seed_corpus
cd fuzz
cargo +nightly fuzz run open_file /tmp/seeds/open_file -- -max_len=16384
cargo +nightly fuzz run snapshot_index /tmp/seeds/snapshot_index -- -max_len=16384
cargo +nightly fuzz run definitions /tmp/seeds/definitions -- -max_len=4096
cargo +nightly fuzz run index_order /tmp/seeds/index_order -- -max_len=4096
```

Whatever the fuzzer finds is a bug to fix: minimise the input with `cargo fuzz tmin`, add a regression test that fails without the fix, and fix it.

## What a change needs

- **Tests.** A bug fix has a test that fails without the fix. A new behaviour has tests for it and for its edges. The existing tests that flip every bit of a file, fail every file operation of a commit and compare against a `BTreeMap` model are the model to follow for anything that touches the file or the index.
- **A line in `CHANGELOG.md`** under the heading of the next release, in the same plain style as the entries there.
- **Documentation.** Every public item has a doc comment, and the crate builds with `#![warn(missing_docs)]` and the documentation builds without warnings. If you change what GUIDE.md says (a figure, a guarantee, a limit), change it there, and in the README if it is there too. The README is the short introduction: details go in the guide.
- **No new dependency without a reason.** The library has two runtime dependencies (`bson` and `log`) and the CLI a few more, on purpose. If a change needs another one, say in the pull request why the standard library or an existing dependency does not do it.
- **Format changes go through [FORMAT.md](./FORMAT.md).** The file format is specified there byte by byte, and the tests check the implementation against that document. A change to what is written to disk starts by changing FORMAT.md, bumps the format version unless the change is compatible both ways, and updates the tests that check the specification.
- **Formatting and lints.** `cargo fmt` and clippy with `-D warnings`, as above. Match the style of the code around your change.

Commit messages are one plain sentence that says what the commit does, as in `git log --oneline`.

## Reporting a security problem

See [SECURITY.md](./SECURITY.md); do not open a public issue for it.

## Licence

By contributing you agree that your contribution is licensed under the MIT licence of the project.
