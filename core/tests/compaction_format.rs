//! What compaction writes and what a crash or a failure at any point leaves behind.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use common::{State, state_of};
use segmentum::{Database, DbError, HEADER_SIZE};
use tempfile::tempdir;

fn compact_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(".compact");
    path.with_file_name(name)
}

/// Inserts `n` documents one by one, then updates every third and deletes
/// every fifth, so there is garbage to remove.
fn churned(path: &Path, n: usize) -> Database {
    let db = Database::open(path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..n {
        db.insert(doc! { "_id": format!("doc-{i:05}"), "n": i as i64, "pad": "p".repeat(20) })
            .unwrap();
    }
    for i in (0..n).step_by(3) {
        db.update(doc! { "_id": format!("doc-{i:05}"), "n": -(i as i64) })
            .unwrap();
    }
    for i in (0..n).step_by(5) {
        db.delete(&format!("doc-{i:05}")).unwrap();
    }
    db.sync().unwrap();
    db
}

#[test]
fn compacted_file_is_format_1_with_the_live_documents_in_batched_frames() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = churned(&path, 2500);
    let before = state_of(&mut db);
    assert_eq!(before.len(), 2000);
    let old_size = fs::metadata(&path).unwrap().len();

    db.compact().unwrap();

    assert_eq!(state_of(&mut db), before);
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    // 2000 live documents in frames of 100 operations: twenty frames, no deletes.
    assert_eq!((report.frames, report.puts, report.deletes), (20, 2000, 0));
    let info = db.info().unwrap();
    assert!(info.file_size_bytes < old_size);
    assert_eq!(info.file_size_bytes, info.estimated_compacted_size);
    assert_eq!(info.fragmentation_percent, 0.0);
    drop(db);

    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        &bytes[..8],
        &[0x89, b'S', b'E', b'G', 0x0D, 0x0A, 0x1A, 0x00]
    );
    assert_eq!(&bytes[8..12], &1u32.to_le_bytes());
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), before);
    drop(db);
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "reopening must not change a compacted file"
    );
}

#[test]
fn frame_size_follows_the_batching_rule() {
    for (live, frames) in [(0u64, 0u64), (1, 1), (99, 1), (100, 1), (101, 2), (300, 3)] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for i in 0..live {
            db.insert(doc! { "_id": format!("d{i}") }).unwrap();
        }
        db.compact().unwrap();
        let report = db.verify().unwrap();
        assert_eq!(report.frames, frames, "{live} live documents");
        assert_eq!(report.puts, live);
        let info = db.info().unwrap();
        assert_eq!(info.file_size_bytes, info.estimated_compacted_size);
        if live == 0 {
            assert_eq!(info.file_size_bytes, HEADER_SIZE as u64);
        }
    }
}

#[test]
fn large_documents_close_a_frame_early() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    for i in 0..3 {
        db.insert(doc! { "_id": format!("big-{i}"), "data": "x".repeat(3 * 1024 * 1024) })
            .unwrap();
    }
    db.compact().unwrap();
    // Three documents of 3 MiB do not fit together under the 1 MiB frame limit.
    let report = db.verify().unwrap();
    assert!(report.is_clean());
    assert_eq!((report.frames, report.puts), (3, 3));
    // The size estimate assumes full frames; here it misses 16 bytes per extra frame.
    let info = db.info().unwrap();
    assert_eq!(info.file_size_bytes - info.estimated_compacted_size, 2 * 16);
    for i in 0..3 {
        assert!(db.find(&format!("big-{i}")).unwrap().is_some());
    }
}

#[test]
fn stray_partial_temp_file_is_ignored_and_replaced() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = churned(&path, 50);
    let before = state_of(&mut db);
    drop(db);
    let original = fs::read(&path).unwrap();

    // A crash while the temp file was being written leaves any prefix of it.
    let tmp = compact_path(&path);
    let full = Database::open(&path).unwrap();
    full.compact().unwrap();
    drop(full);
    let compacted = fs::read(&path).unwrap();
    for cut in [0, 5, HEADER_SIZE, HEADER_SIZE + 7, compacted.len() - 1] {
        fs::write(&path, &original).unwrap();
        fs::write(&tmp, &compacted[..cut]).unwrap();

        // The old file is complete and untouched by the stray temp file.
        let mut db = Database::open(&path).unwrap();
        assert_eq!(state_of(&mut db), before, "temp file cut at {cut}");
        assert_eq!(fs::metadata(&path).unwrap().len(), original.len() as u64);

        // A later compaction overwrites the stray file and succeeds.
        db.compact().unwrap();
        assert_eq!(state_of(&mut db), before);
        assert!(db.verify().unwrap().is_clean());
        assert!(!tmp.exists(), "the temp file is renamed into place");
        drop(db);
        // The same frames; only the header differs, by the new database id.
        let again = fs::read(&path).unwrap();
        assert_eq!(&again[HEADER_SIZE..], &compacted[HEADER_SIZE..]);
        assert_ne!(&again[16..24], &compacted[16..24]);
    }
}

#[test]
fn complete_temp_file_next_to_the_old_file_does_not_change_what_open_sees() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = churned(&path, 50);
    let before = state_of(&mut db);
    drop(db);
    let original = fs::read(&path).unwrap();

    let db = Database::open(&path).unwrap();
    db.compact().unwrap();
    drop(db);
    let compacted = fs::read(&path).unwrap();

    // Crash after the temp file was synced but before the rename: the old
    // file is the database, and the temp file is a complete database too.
    fs::write(&path, &original).unwrap();
    let tmp = compact_path(&path);
    fs::write(&tmp, &compacted).unwrap();
    let mut old = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut old), before);
    drop(old);
    assert!(!tmp.exists(), "the next writer removes the temp file");
    let other = dir.path().join("other.sdb");
    fs::write(&other, &compacted).unwrap();
    let mut new = Database::open(&other).unwrap();
    assert_eq!(state_of(&mut new), before);
    assert!(new.verify().unwrap().is_clean());
    drop(new);

    // Crash after the rename: the new file is the database.
    fs::write(&path, &compacted).unwrap();
    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), before);
}

#[test]
fn failed_compaction_leaves_the_old_file_and_the_index_alone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = churned(&path, 50);
    let before = state_of(&mut db);
    let len = fs::metadata(&path).unwrap().len();

    // A directory where the temp file must go makes the very first step fail.
    let tmp = compact_path(&path);
    fs::create_dir(&tmp).unwrap();
    assert!(matches!(db.compact(), Err(DbError::Io(_))));

    assert_eq!(state_of(&mut db), before);
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    // Still writable, and the write is durable.
    db.insert(doc! { "_id": "after-failure" }).unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert!(db.find("after-failure").unwrap().is_some());

    fs::remove_dir(&tmp).unwrap();
    db.compact().unwrap();
    assert_eq!(db.count(), before.len() + 1);
    assert!(db.verify().unwrap().is_clean());
}

#[test]
fn compaction_keeps_the_exact_bytes_of_every_live_document() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = churned(&path, 300);
    let before: State = state_of(&mut db);
    db.compact().unwrap();
    db.compact().unwrap();
    assert_eq!(state_of(&mut db), before);
}

/// Damage that appears after a database was opened must not be laundered
/// into fresh checksums by compaction. The data file is not locked (the lock is
/// a separate file), so a second handle can damage it, as a failing disk would.
#[test]
fn compaction_refuses_a_record_that_no_longer_verifies() {
    use std::io::{Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a", "v": 1 }).unwrap();
    db.insert(doc! { "_id": "b", "v": 2 }).unwrap();
    let len = fs::metadata(&path).unwrap().len();

    // Flip a bit in the document bytes of "a" (the first frame: header, frame
    // header, kind, key length, key, document length, then the document).
    let at = (HEADER_SIZE + 8 + 1 + 2 + 1 + 4 + 6) as u64;
    let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[0xAB]).unwrap();
    drop(f);

    assert!(matches!(db.find("a"), Err(DbError::CorruptedData { .. })));
    assert!(db.find("b").unwrap().is_some());
    assert!(matches!(db.compact(), Err(DbError::CorruptedData { .. })));
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    assert!(!compact_path(&path).exists());
    let report = db.verify().unwrap();
    assert!(!report.is_clean());
}

/// Documents of every size, written in an order that is not their key order,
/// updated and deleted: compaction reads the live records in key order, some
/// of them many to a call and some on their own, and must copy each one's own
/// bytes.
#[test]
fn compaction_keeps_documents_of_every_size_written_out_of_key_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let mut db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    let n = 1000usize;
    let pad = |i: usize| match i % 97 {
        // Larger than the read-ahead of a scan, so these are read alone.
        0 => 70_000,
        1 => 0,
        r => (i * 37) % 3000 + r,
    };
    for i in 0..n {
        let k = (i * 7919) % n;
        db.insert(doc! { "_id": format!("k{k:04}"), "i": k as i64, "pad": "x".repeat(pad(k)) })
            .unwrap();
    }
    for k in (0..n).step_by(7) {
        db.update(
            doc! { "_id": format!("k{k:04}"), "i": -(k as i64), "pad": "y".repeat(pad(k + 1)) },
        )
        .unwrap();
    }
    for k in (0..n).step_by(4) {
        db.delete(&format!("k{k:04}")).unwrap();
    }
    let before: State = state_of(&mut db);
    assert!(before.len() < n);

    db.compact().unwrap();
    assert_eq!(state_of(&mut db), before);
    assert!(db.verify().unwrap().is_clean());
    drop(db);

    let mut db = Database::open(&path).unwrap();
    assert_eq!(state_of(&mut db), before);
}

/// The record that is damaged is the one the error names, also when it lies
/// in the middle of a run of records that compaction reads together.
#[test]
fn compaction_names_the_damaged_record_among_its_neighbours() {
    use std::io::{Seek, SeekFrom, Write};

    let dir = tempdir().unwrap();
    let path = dir.path().join("db.sdb");
    let db = Database::open(&path).unwrap();
    db.set_sync_on_write(false);
    let mut batch = segmentum::WriteBatch::new();
    for i in 0..200 {
        batch
            .insert(doc! { "_id": format!("doc-{i:03}"), "pad": "p".repeat(30) })
            .unwrap();
    }
    db.commit(batch).unwrap();
    db.sync().unwrap();
    let len = fs::metadata(&path).unwrap().len();

    // Find the record of doc-100 by its key and flip a bit in its document.
    let bytes = fs::read(&path).unwrap();
    let key = b"doc-100";
    let at = bytes
        .windows(key.len())
        .position(|w| w == key)
        .expect("the key is in the file") as u64
        + key.len() as u64
        + 4
        + 8;
    let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[0xAB]).unwrap();
    drop(f);

    match db.compact() {
        Err(DbError::CorruptedData { reason, .. }) => {
            assert!(reason.contains("'doc-100'"), "{reason}");
        }
        other => panic!("expected CorruptedData, got {other:?}"),
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), len);
    assert!(!compact_path(&path).exists());
    assert!(db.find("doc-099").unwrap().is_some());
}
