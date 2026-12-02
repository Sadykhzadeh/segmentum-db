use bson::doc;
use segmentum_core::{Database, Result};

fn main() -> Result<()> {
    let mut db = Database::open("mydata.sdb")?;
    let id = db.insert(doc! { "name": "Alice" })?;
    db.update(doc! { "_id": &id, "name": "Alice", "age": 31 })?;
    db.delete(&id)?;
    db.compact()?;
    Ok(())
}
