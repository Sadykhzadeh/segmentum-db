use bson::doc;
use segmentum::{Changed, Database, Result};

fn main() -> Result<()> {
    let db = Database::open("feed.sdb")?;
    let feed = db.subscribe();
    db.insert(doc! { "_id": "task/1", "state": "open" })?;
    for change in feed.recv().unwrap() {
        if let Changed::Put(id) = change {
            let _doc = db.find(&id)?; // already visible
        }
    }
    Ok(())
}
