use bson::{Bson, Document, doc};
use segmentum::{Database, DbError, IndexSpec, Result};

fn ids(scan: impl Iterator<Item = Result<(String, Document)>>) -> Result<Vec<String>> {
    scan.map(|item| item.map(|(id, _)| id)).collect()
}

fn main() -> Result<()> {
    // A new directory each time: the file, its lock and its side files go with it.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("secondary.sdb");
    let db = Database::open(&path)?;

    // A unique index on one field, a plain one to scan by range, a compound
    // one on two fields, and a multikey one that holds each element of an array.
    db.create_index("by_email", IndexSpec::field("email").unique())?;
    db.create_index("by_age", IndexSpec::field("age"))?;
    db.create_index("by_city_age", IndexSpec::fields(["city", "age"]))?;
    db.create_index("by_tag", IndexSpec::field("tags").multikey())?;

    db.insert(doc! { "_id": "u1", "email": "ann@example.com", "age": 31, "city": "Baku", "tags": ["admin", "beta"] })?;
    db.insert(doc! { "_id": "u2", "email": "bob@example.com", "age": 25, "city": "Baku", "tags": ["beta"] })?;
    db.insert(
        doc! { "_id": "u3", "email": "cem@example.com", "age": 47, "city": "Ganja", "tags": [] },
    )?;
    db.insert(doc! { "_id": "u4", "email": "dan@example.com", "age": 38, "city": "Baku" })?;

    // Unique: one document for an address, and a second owner is refused
    // before anything is written.
    let ann = ids(db.find_by("by_email", &Bson::from("ann@example.com"))?)?;
    println!("ann: {ann:?}");
    match db.insert(doc! { "_id": "u5", "email": "ann@example.com" }) {
        Err(DbError::UniqueViolation { index, id }) => println!("refused: {index} has it ({id})"),
        other => panic!("expected a unique violation, got {other:?}"),
    }
    assert!(!db.contains("u5"));

    // A range, in order of the value; `.rev()` reads it the other way.
    let adults = ids(db.scan_index("by_age", Bson::Int32(30)..Bson::Int32(40))?)?;
    println!("aged 30 to 39: {adults:?}");
    let oldest_first = ids(db.scan_index("by_age", ..)?.rev())?;
    println!("oldest first: {oldest_first:?}");

    // Compound: everyone in a city, then those of an age within it.
    let baku = ids(db.find_by_values("by_city_age", &[Bson::from("Baku")])?)?;
    println!("in Baku, youngest first: {baku:?}");
    let older =
        ids(db.scan_index_prefixed("by_city_age", &[Bson::from("Baku")], Bson::Int32(30)..)?)?;
    println!("in Baku, 30 or older: {older:?}");

    // Multikey: the documents whose array holds a value.
    let beta = ids(db.find_by("by_tag", &Bson::from("beta"))?)?;
    println!("tagged beta: {beta:?}");

    // The index follows updates and deletes.
    db.update(doc! { "_id": "u2", "email": "bob@example.com", "age": 45, "city": "Baku", "tags": ["beta"] })?;
    db.delete("u3")?;
    println!(
        "aged 40 or more: {:?}",
        ids(db.scan_index("by_age", Bson::Int32(40)..)?)?
    );
    for info in db.indexes() {
        println!("{}: {} entries", info.name, info.entries);
    }

    // The definitions are kept with the file: a reopened database still has them.
    drop(db);
    let db = Database::open(&path)?;
    assert_eq!(db.indexes().len(), 4);
    assert_eq!(
        ids(db.find_by("by_email", &Bson::from("dan@example.com"))?)?,
        ["u4"]
    );

    assert!(db.drop_index("by_tag")?);
    drop(db);
    Ok(())
}
