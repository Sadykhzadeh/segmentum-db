//! How often a snapshot is written without being asked for.

use std::fs;
use std::path::Path;

use bson::doc;
use segmentum::{DEFAULT_CHECKPOINT_EVERY_BYTES, Database, WriteBatch};
use tempfile::tempdir;

const MIB: usize = 1024 * 1024;

/// The fixed header of the snapshot file, which names the end of the log it
/// covers and so differs from one snapshot to the next.
fn snapshot_header(db: &Path) -> Vec<u8> {
    fs::read(db.with_extension("sdb.index")).unwrap()[..56].to_vec()
}

/// Updates one document until `mib` MiB more are in the log.
fn update(db: &Database, mib: usize) {
    for _ in 0..mib {
        db.put(doc! { "_id": "hot", "pad": "x".repeat(MIB) })
            .unwrap();
    }
}

/// The snapshot of a database of many keys is larger than 16 MiB, and one for
/// every 16 MiB of updates would be most of what is written.
#[test]
fn a_large_index_is_not_written_again_for_every_16_mib_of_log() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    db.set_checkpoint_every_bytes(None);
    // The longest ids there are: 27 MB of snapshot for 100,000 documents.
    for batch_start in (0..100_000).step_by(1000) {
        let mut batch = WriteBatch::new();
        for n in batch_start..batch_start + 1000 {
            batch.put(doc! { "_id": format!("{n:0256}") }).unwrap();
        }
        db.commit(batch).unwrap();
    }
    db.close().unwrap();
    let size = fs::metadata(path.with_extension("sdb.index"))
        .unwrap()
        .len() as usize;
    assert!(size > 25 * MIB && size < 28 * MIB, "{size}");
    let first = snapshot_header(&path);

    // The size is known from the file that open loads.
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    update(&db, 24);
    assert_eq!(snapshot_header(&path), first, "after 24 MiB");
    update(&db, 6);
    let second = snapshot_header(&path);
    assert_ne!(second, first, "after 30 MiB");
    // And from the one that was written last.
    update(&db, 18);
    assert_eq!(snapshot_header(&path), second);

    // A number that was asked for is that number, the default one too.
    db.set_checkpoint_every_bytes(Some(DEFAULT_CHECKPOINT_EVERY_BYTES));
    update(&db, 1);
    assert_ne!(snapshot_header(&path), second);
}

/// A small one still follows every 16 MiB.
#[test]
fn a_small_index_is_written_for_every_16_mib_of_log() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    update(&db, 15);
    assert!(!path.with_extension("sdb.index").exists());
    update(&db, 1);
    let first = snapshot_header(&path);
    update(&db, 15);
    assert_eq!(snapshot_header(&path), first);
    update(&db, 1);
    assert_ne!(snapshot_header(&path), first);
}
