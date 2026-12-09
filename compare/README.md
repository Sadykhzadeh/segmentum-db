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
| insert, one per durable commit | 1.77 ms | 2.55 ms | Segmentum 1.4x faster |
| load 100,000, 1,000 per durable commit | 363 ms | 2,520 ms | Segmentum 6.9x faster |
| lookup by id, random | 1.43 us | 2.98 us | Segmentum 2.1x faster |
| prefix scan of 10,000 documents | 13.3 ms | 8.1 ms | SQLite 1.6x faster |
| count a prefix | 0.064 ms | 0.429 ms | Segmentum 6.7x faster |
| open, then one lookup | 4.32 ms | 0.26 ms | SQLite 17x faster |

On disk: Segmentum 22.0 MB of log and a 3.5 MB index snapshot, SQLite 26.0 MB.

Where SQLite wins, and why:

- **Prefix scans of ids written in random order.** SQLite keeps rows in key order in its B-tree, so a prefix is a run of pages. Segmentum's log is in write order, so the 10,000 documents of one prefix are spread over the whole file and are read one at a time. Written in key order, as a journal is, they are read many to a call (see `bench --scans` in the main README).
- **Open.** SQLite reads nothing until it is asked. Segmentum loads every key and offset from its snapshot, about 35 ns per key, and then a lookup costs no disk read at all.

Durable commits depend on the disk more than on either library: these are the figures of one virtual disk, and fsync on another machine can be ten times slower or faster. Run the program on the disk you care about.
