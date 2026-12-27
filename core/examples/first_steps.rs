use bson::{Bson, doc};
use segmentum::{Database, IndexSpec, Result};

fn main() -> Result<()> {
    // The whole database is this one file. It is created if it is not there.
    let db = Database::open("shop.sdb")?;

    // Each document is safely on disk when the call returns.
    db.put(doc! { "_id": "user/alice", "name": "Alice", "city": "Baku" })?;
    db.put(doc! { "_id": "user/bob", "name": "Bob", "city": "Ganja" })?;

    // Find a document by its id...
    println!("{:?}", db.find("user/alice")?);

    // ...or by any field, once there is an index on it.
    if db.indexes().is_empty() {
        db.create_index("by_city", IndexSpec::field("city"))?;
    }
    for item in db.find_by("by_city", &Bson::from("Baku"))? {
        let (id, user) = item?;
        println!("{id}: {user}");
    }
    Ok(())
}
