# Segmentum and SQLite, side by side

`src/main.rs` runs the same workloads on Segmentum and on SQLite, on the same disk, and prints a table. It is a separate workspace, so that SQLite (built from source by `rusqlite`'s `bundled` feature, which needs a C compiler) never becomes a dependency of the library.

```bash
cd compare
cargo run --release -- --dir /path/on/the/disk --docs 100000 --runs 3
```

## What is compared

- The same documents: about 150 bytes of BSON each, under ids `ws/<0-9>/<16 hex>` inserted in random order. SQLite stores the same BSON bytes in `docs (id TEXT PRIMARY KEY, doc BLOB) WITHOUT ROWID`.
- SQLite runs in WAL mode. Durable commits use `synchronous = FULL`, so a commit is on stable storage when it returns, which is what Segmentum's default does. The tables used for reads are loaded with fsync off on both sides.
- Both sides decode every document they read into a `bson::Document`.
- Open is Segmentum opening from its index snapshot and SQLite opening the file, each followed by one lookup. SQLite reads pages on demand; Segmentum loads its whole index into memory at open.

## Results

100,000 documents, median of 3 runs. Linux 6.6 under WSL2 on Windows 11, AMD Ryzen 5 9600X, ext4, SQLite 3.54.1, release builds.

| workload | Segmentum | SQLite (WAL) | |
|---|---:|---:|---|
| insert, one per durable commit | 1.02 ms | 4.92 ms | Segmentum 4.8x faster |
| load 100,000, 1,000 per durable commit | 932 ms | 3,771 ms | Segmentum 4.0x faster |
| lookup by id, random | 1.51 us | 2.39 us | Segmentum 1.6x faster |
| prefix scan of 10,000 documents | 10.1 ms | 7.5 ms | SQLite 1.3x faster |
| count a prefix | 0.047 ms | 0.470 ms | Segmentum 10x faster |
| open, then one lookup | 3.76 ms | 0.19 ms | SQLite 20x faster |
| prefix scan of 10,000, after `compact` / `VACUUM` | 7.9 ms | 8.2 ms | about the same |

The two durable rows move with the disk from run to run: an earlier run of the same program gave 1.77 ms against 2.55 ms (Segmentum 1.4x faster) for single commits and 363 ms against 2,520 ms (6.9x) for the load, and a later run (14.12.2026) gave 4.41 ms against 7.16 ms (1.6x) and 1,327 ms against 1,951 ms (1.5x). In that run open was 2.9 ms against 0.07 ms (SQLite 41x faster) and the other rows were within 30 % of the table. Two later runs of 5 on a quiet machine, after the library's own CRC-32C replaced the `crc32c` crate, gave 1.28 and 0.79 ms against 2.31 and 1.98 ms for single commits (Segmentum 1.8x and 2.5x faster), 619 and 642 ms against 2,067 and 2,060 ms for the load (3.3x and 3.2x), open 2.7 ms against 0.06 to 0.07 ms (SQLite 39x and 47x faster), and the other rows within 30 % of the table. One run made while a compiler was busy on the same machine had single commits the other way round: 4.25 ms against 1.50 ms, SQLite 2.8x faster. fsync on a shared virtual disk is that sensitive, which is why the durable rows are given as ranges.

On disk: Segmentum 22.0 MB of log and a 3.5 MB index snapshot, SQLite 22.8 MB after `VACUUM`.

Where SQLite wins, and why:

- **Prefix scans of ids written in random order.** SQLite keeps rows in key order in its B-tree, so a prefix is a run of pages. Segmentum's log is in write order, so the 10,000 documents of one prefix are spread over the whole file and are read one at a time. A compaction writes them in key order, and after it the two are level. Ids written in key order, as a journal's are, are read many to a call from the start (see `bench --scans` in [GUIDE.md](../GUIDE.md#benchmark)). Measured on 100,000 documents of the same kind (14.12.2026), a scan of 9,848 such documents took 8.8 ms on Segmentum's side: about 6 ms of it is decoding BSON into `Document`, which SQLite's side does too, 1.3 ms the 9,848 reads, 0.2 ms taking the entries from the index and the rest checksums and allocations. Reading the whole file in 1 MiB pieces instead of one read per document took 1.0 ms against 1.3, so merging the reads would not close the gap. The row "one field, raw" (added 15.12.2026) takes the decoding out: each side reads the `n` field from the stored bytes (`scan.raw()` here, the blob as a `RawDocument` there). In three runs that day Segmentum took 3.0 to 4.6 ms against SQLite's 1.6 to 1.75 ms, 2.5x to 3.7x faster than its own decoded scan of the same documents in the same run, while the reads one document at a time remain; the machine was busy for two of the runs (open took 5.4 to 5.7 ms in them instead of 2.9).
- **Open.** SQLite reads nothing until it is asked. Segmentum loads every key and offset from its snapshot, about 35 ns per key, and then a lookup costs no disk read at all.

Durable commits depend on the disk more than on either library: these are the figures of one virtual disk, and fsync on another machine can be ten times slower or faster. Run the program on the disk you care about.
