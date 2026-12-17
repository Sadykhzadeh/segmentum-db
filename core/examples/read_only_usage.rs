use std::io::ErrorKind;

use bson::doc;
use segmentum::{Database, DbError, Result};

fn main() -> Result<()> {
    // A new directory each time: the file, its lock and its side files go with it.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("read.sdb");

    // The writer: a process that owns the file, writes and closes it.
    let writer = Database::open(&path)?;
    writer.insert(doc! { "_id": "report/1", "total": 10 })?;
    writer.insert(doc! { "_id": "report/2", "total": 20 })?;
    writer.close()?;

    // Readers: any number at once, in this process or in others. Nothing is
    // written, so the file may even be on a read-only disk.
    let first = Database::open_read_only(&path)?;
    let second = Database::open_read_only(&path)?;
    assert!(first.is_read_only());
    let total: i32 = first
        .scan_prefix("report/")
        .map(|item| Ok(item?.1.get_i32("total").unwrap_or(0)))
        .sum::<Result<_>>()?;
    println!("total: {total}");
    assert_eq!(first.find("report/1")?, second.find("report/1")?);

    // A reader cannot write, and it keeps a writer out while it is open.
    assert!(matches!(
        first.insert(doc! { "_id": "report/3", "total": 30 }),
        Err(DbError::ReadOnly)
    ));
    match Database::open(&path) {
        Err(DbError::Io(e)) if e.kind() == ErrorKind::WouldBlock => println!("a writer waits"),
        other => panic!(
            "expected the writer to be refused, got {:?}",
            other.map(|_| ())
        ),
    }

    // A reader sees the file as it was when it opened. To see what the writer
    // adds, drop the readers and open again.
    drop(first);
    drop(second);
    let writer = Database::open(&path)?;
    writer.insert(doc! { "_id": "report/3", "total": 30 })?;
    writer.close()?;

    let reader = Database::open_read_only(&path)?;
    println!("{} reports", reader.count_prefix("report/"));
    assert_eq!(reader.count_prefix("report/"), 3);

    drop(reader);
    Ok(())
}
