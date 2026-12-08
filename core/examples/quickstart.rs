use bson::doc;
use segmentum::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let db = Database::open("quickstart.sdb")?;

    // One document. Without an `_id`, a new ObjectId is generated and returned.
    let id = db.insert(doc! { "name": "Alice", "age": 30 })?;
    println!("{:?}", db.find(&id)?);

    // Several changes committed as one frame: after a crash all of them
    // are in the file or none of them is.
    let mut batch = WriteBatch::new();
    batch.insert(doc! { "_id": "user/bob", "age": 25 })?;
    batch.insert(doc! { "_id": "user/carol", "age": 35 })?;
    batch.update(doc! { "_id": &id, "name": "Alice", "age": 31 });
    db.commit(batch)?;

    // Everything whose id starts with a prefix, in key order.
    for item in db.scan_prefix("user/") {
        let (id, document) = item?;
        println!("{id}: {document}");
    }

    // Remove what this program added, so that it can run again.
    db.delete_prefix("user/")?;
    db.delete(&id)?;
    Ok(())
}
