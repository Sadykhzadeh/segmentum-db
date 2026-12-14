use std::sync::Arc;
use std::thread;

use bson::doc;
use segmentum::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let path = std::env::temp_dir().join("segmentum-scan-example.sdb");
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(Database::open(&path)?);

    // Keys with a structure: everything under one prefix is "one workspace".
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "ws/alpha/1", "state": "running" })?;
    batch.insert(doc! { "_id": "ws/alpha/2", "state": "queued" })?;
    batch.insert(doc! { "_id": "ws/beta/1", "state": "done" })?;
    db.commit(batch)?;

    // All documents under a prefix, in key order, as one snapshot.
    for item in db.scan_prefix("ws/alpha/") {
        let (id, document) = item?;
        println!("{id}: {}", document.get_str("state").unwrap_or("?"));
    }

    // The same scan without decoding each document: read one field from the
    // stored bytes. Much cheaper when only a field or two is wanted.
    let mut queued = Vec::new();
    for item in db.scan_prefix("ws/").raw() {
        let (id, raw) = item?;
        if raw.get_str("state")? == "queued" {
            queued.push(id);
        }
    }
    println!("queued: {queued:?}");

    // Ids and counts read no documents at all.
    println!("{} under ws/", db.count_prefix("ws/"));
    println!("{:?}", db.ids_with_prefix("ws/beta/"));

    // A range of ids: everything from "ws/alpha/2" up to, not including, "ws/beta/".
    let ids: Vec<String> = db
        .range("ws/alpha/2".."ws/beta/")
        .map(|item| item.map(|(id, _)| id))
        .collect::<Result<_>>()?;
    println!("{ids:?}");

    // Readers in other threads never wait for the writer's fsync.
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let db = Arc::clone(&db);
            thread::spawn(move || db.scan_prefix("ws/").count())
        })
        .collect();
    db.insert(doc! { "_id": "ws/gamma/1", "state": "new" })?;
    for reader in readers {
        // Each reader saw a consistent snapshot: with or without the new document.
        let seen = reader.join().unwrap();
        assert!(seen == 3 || seen == 4);
    }

    drop(db);
    std::fs::remove_file(&path)?;
    Ok(())
}
