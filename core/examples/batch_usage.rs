use bson::doc;
use segmentum::{Database, Result, WriteBatch};

fn main() -> Result<()> {
    let db = Database::open("mydata.sdb")?;

    // Two inserts that are written, and survive a crash, together.
    let mut batch = WriteBatch::new();
    let bolts = batch.insert(doc! { "_id": "stock/bolt", "item": "bolt", "stock": 100 })?;
    let nuts = batch.insert(doc! { "_id": "stock/nut", "item": "nut", "stock": 40 })?;
    db.commit(batch)?;

    // Move stock between the two: both updates happen or neither does.
    let mut batch = WriteBatch::new();
    batch.update(doc! { "_id": &bolts, "item": "bolt", "stock": 90 });
    batch.update(doc! { "_id": &nuts, "item": "nut", "stock": 50 });
    db.commit(batch)?;

    // A batch is validated as a whole first: this one fails at operation 1,
    // and the delete before it is not applied.
    let mut batch = WriteBatch::new();
    batch.delete(bolts.as_str()).delete("no-such-id");
    assert!(db.commit(batch).is_err());

    let mut batch = WriteBatch::new();
    batch.delete(bolts).delete(nuts);
    db.commit(batch)
}
