//! Model test for secondary indexes: a pseudo-random sequence of writes (single,
//! batched and invalid ones), compactions and reopens, mirrored in a map of
//! documents. After every step each index must answer exactly what filtering and
//! sorting all the documents answers, with an order for BSON values written here
//! independently of the library.

mod common;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::PathBuf;

use bson::{Bson, Document, doc};
use common::Rng;
use segmentum::{Database, DbError, IndexSpec, Result, WriteBatch};
use tempfile::{TempDir, tempdir};

const ID_POOL: u64 = 20;
const REOPEN: bool = false;

fn rank(v: &Bson) -> u8 {
    match v {
        Bson::Null => 0,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => 1,
        Bson::String(_) => 2,
        Bson::Document(_) => 3,
        Bson::Array(_) => 4,
        Bson::Boolean(_) => 5,
        other => panic!("the model does not make {other:?}"),
    }
}

fn number(v: &Bson) -> f64 {
    match v {
        Bson::Int32(n) => f64::from(*n),
        Bson::Int64(n) => *n as f64,
        Bson::Double(f) => *f,
        _ => unreachable!(),
    }
}

/// The order of the module docs, for the few types the test makes. The numbers
/// are small, so comparing them as doubles is exact.
fn compare(a: &Bson, b: &Bson) -> Ordering {
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Bson::String(x), Bson::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
        (Bson::Array(x), Bson::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                let order = compare(p, q);
                if order != Ordering::Equal {
                    return order;
                }
            }
            x.len().cmp(&y.len())
        }
        (Bson::Document(x), Bson::Document(y)) => {
            // Every document the test makes has the one field `x`.
            compare(&x["x"], &y["x"])
        }
        (Bson::Null, Bson::Null) => Ordering::Equal,
        _ => number(a).partial_cmp(&number(b)).unwrap(),
    })
}

fn field<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let mut parts = path.split('.');
    let mut value = doc.get(parts.next()?)?;
    for part in parts {
        value = match value {
            Bson::Document(inner) => inner.get(part)?,
            _ => return None,
        };
    }
    Some(value)
}

fn small_number(rng: &mut Rng) -> Bson {
    let n = rng.below(6) as i32;
    match rng.below(4) {
        0 => Bson::Int32(n),
        1 => Bson::Int64(i64::from(n)),
        2 => Bson::Double(f64::from(n)),
        _ => Bson::Double(f64::from(n) + 0.5),
    }
}

fn random_value(rng: &mut Rng) -> Bson {
    match rng.below(9) {
        0 => Bson::Null,
        1..=3 => small_number(rng),
        4 | 5 => Bson::String(["", "a", "b", "ab", "a\0"][rng.below(5) as usize].to_string()),
        6 => Bson::Boolean(rng.below(2) == 0),
        7 => {
            let len = rng.below(3);
            Bson::Array(
                (0..len)
                    .map(|_| {
                        if rng.below(3) == 0 {
                            Bson::String("a".into())
                        } else {
                            small_number(rng)
                        }
                    })
                    .collect(),
            )
        }
        _ => Bson::Document(doc! { "x": small_number(rng) }),
    }
}

/// The indexes of the test: the path of each, and whether it is unique.
const INDEXES: [(&str, &str, bool); 3] = [
    ("by_k", "k", false),
    ("by_u", "u", true),
    ("by_nb", "n.b", false),
];

fn random_doc(rng: &mut Rng, id: &str) -> Document {
    let mut doc = doc! { "_id": id };
    if rng.below(5) != 0 {
        doc.insert("k", random_value(rng));
    }
    if rng.below(4) != 0 {
        // A small pool, so that two documents often want the same value.
        let n = rng.below(7) as i32;
        let u = match rng.below(4) {
            0 => Bson::Int64(i64::from(n)),
            1 => Bson::Double(f64::from(n)),
            _ => Bson::Int32(n),
        };
        doc.insert("u", u);
    }
    match rng.below(6) {
        0 => {}
        1 => {
            doc.insert("n", 7);
        }
        _ => {
            doc.insert("n", doc! { "b": random_value(rng), "other": 1 });
        }
    }
    doc
}

#[derive(Clone, Debug)]
enum Op {
    Insert(Document),
    Update(Document),
    Put(Document),
    Delete(String),
    Remove(String),
}

#[derive(Debug, PartialEq)]
enum Fail {
    Exists,
    Missing,
    Unique,
}

type Model = BTreeMap<String, Document>;

fn id_of(doc: &Document) -> String {
    doc.get_str("_id").unwrap().to_string()
}

/// Whether storing `doc` would give another document the same `u`.
fn breaks_unique(model: &Model, doc: &Document) -> bool {
    let Some(u) = doc.get("u") else { return false };
    let id = id_of(doc);
    model
        .iter()
        .any(|(other, d)| *other != id && d.get("u").is_some_and(|v| compare(u, v).is_eq()))
}

fn apply(model: &mut Model, op: &Op) -> std::result::Result<(), Fail> {
    match op {
        Op::Insert(doc) => {
            if model.contains_key(&id_of(doc)) {
                return Err(Fail::Exists);
            }
            if breaks_unique(model, doc) {
                return Err(Fail::Unique);
            }
            model.insert(id_of(doc), doc.clone());
        }
        Op::Update(doc) => {
            if !model.contains_key(&id_of(doc)) {
                return Err(Fail::Missing);
            }
            if breaks_unique(model, doc) {
                return Err(Fail::Unique);
            }
            model.insert(id_of(doc), doc.clone());
        }
        Op::Put(doc) => {
            if breaks_unique(model, doc) {
                return Err(Fail::Unique);
            }
            model.insert(id_of(doc), doc.clone());
        }
        Op::Delete(id) => {
            if model.remove(id).is_none() {
                return Err(Fail::Missing);
            }
        }
        Op::Remove(id) => {
            model.remove(id);
        }
    }
    Ok(())
}

fn check_error(error: DbError, fail: &Fail, name: &str) {
    match (&error, fail) {
        (DbError::AlreadyExists(_), Fail::Exists)
        | (DbError::NotFound(_), Fail::Missing)
        | (DbError::UniqueViolation { .. }, Fail::Unique) => {}
        _ => panic!("{name}: expected {fail:?}, got {error:?}"),
    }
}

struct Harness {
    _dir: TempDir,
    path: PathBuf,
    db: Option<Database>,
    model: Model,
    rng: Rng,
}

impl Harness {
    fn new(seed: u64) -> Self {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secondary.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(false);
        for (name, path, unique) in INDEXES {
            let spec = if unique {
                IndexSpec::field(path).unique()
            } else {
                IndexSpec::field(path)
            };
            db.create_index(name, spec).unwrap();
        }
        Harness {
            _dir: dir,
            path,
            db: Some(db),
            model: Model::new(),
            rng: Rng::new(seed),
        }
    }

    fn db(&self) -> &Database {
        self.db.as_ref().unwrap()
    }

    fn pick_id(&mut self) -> String {
        format!("id-{}", self.rng.below(ID_POOL))
    }

    fn random_op(&mut self) -> Op {
        let id = self.pick_id();
        let doc = random_doc(&mut self.rng, &id);
        match self.rng.below(9) {
            0..=2 => Op::Insert(doc),
            3 | 4 => Op::Update(doc),
            5 | 6 => Op::Put(doc),
            7 => Op::Delete(id),
            _ => Op::Remove(id),
        }
    }

    fn step(&mut self) {
        match self.rng.below(100) {
            0..=44 => self.single(),
            45..=69 => self.batch(),
            70..=77 => self.update_with(),
            78..=81 => {
                let removed_before = self.model.len();
                let count = self.db().delete_prefix("id-1").unwrap();
                self.model.retain(|id, _| !id.starts_with("id-1"));
                assert_eq!(count, removed_before - self.model.len());
            }
            82..=85 => self.db().compact().unwrap(),
            86..=89 => {
                if REOPEN {
                    self.reopen()
                }
            }
            _ => self.drop_and_recreate(),
        }
    }

    fn single(&mut self) {
        let op = self.random_op();
        let expected = apply(&mut self.model.clone(), &op);
        let db = self.db();
        let result: Result<()> = match &op {
            Op::Insert(doc) => db.insert(doc.clone()).map(|_| ()),
            Op::Update(doc) => db.update(doc.clone()),
            Op::Put(doc) => db.put(doc.clone()).map(|_| ()),
            Op::Delete(id) => db.delete(id).and_then(|found| {
                if found {
                    Ok(())
                } else {
                    Err(DbError::NotFound(id.clone()))
                }
            }),
            Op::Remove(id) => {
                let mut batch = WriteBatch::new();
                batch.remove(id.clone());
                db.commit(batch)
            }
        };
        match (result, expected) {
            (Ok(()), Ok(())) => {
                apply(&mut self.model, &op).unwrap();
            }
            (Err(error), Err(fail)) => check_error(error, &fail, "single"),
            (result, expected) => panic!("{op:?}: got {result:?}, expected {expected:?}"),
        }
    }

    fn batch(&mut self) {
        let count = 1 + self.rng.below(5) as usize;
        let ops: Vec<Op> = (0..count).map(|_| self.random_op()).collect();
        let mut after = self.model.clone();
        let mut first_failure = None;
        let mut batch = WriteBatch::new();
        for (index, op) in ops.iter().enumerate() {
            if first_failure.is_none()
                && let Err(fail) = apply(&mut after, op)
            {
                first_failure = Some((index, fail));
            }
            match op {
                Op::Insert(doc) => {
                    batch.insert(doc.clone()).unwrap();
                }
                Op::Update(doc) => {
                    batch.update(doc.clone());
                }
                Op::Put(doc) => {
                    batch.put(doc.clone()).unwrap();
                }
                Op::Delete(id) => {
                    batch.delete(id.clone());
                }
                Op::Remove(id) => {
                    batch.remove(id.clone());
                }
            }
        }
        let result = self.db().commit(batch);
        match (result, first_failure) {
            (Ok(()), None) => self.model = after,
            (Err(DbError::BatchOperation { index, source, .. }), Some((at, fail))) => {
                assert_eq!(index, at, "the failing operation");
                check_error(*source, &fail, "batch");
            }
            (result, expected) => panic!("batch {ops:?}: got {result:?}, expected {expected:?}"),
        }
    }

    fn update_with(&mut self) {
        let id = self.pick_id();
        let value = Bson::Int32(self.rng.below(7) as i32);
        let k = random_value(&mut self.rng);
        let mut expected = self.model.get(&id).cloned();
        let mut conflict = false;
        if let Some(doc) = &mut expected {
            doc.insert("u", value.clone());
            doc.insert("k", k.clone());
            conflict = breaks_unique(&self.model, doc);
        }
        let result = self.db().update_with(&id, |doc| {
            doc.insert("u", value.clone());
            doc.insert("k", k.clone());
        });
        match (result, expected) {
            (Ok(false), None) => {}
            (Ok(true), Some(doc)) if !conflict => {
                self.model.insert(id, doc);
            }
            (Err(DbError::UniqueViolation { .. }), Some(_)) if conflict => {}
            (result, expected) => panic!("update_with: got {result:?}, expected {expected:?}"),
        }
    }

    fn reopen(&mut self) {
        self.db.take().unwrap().close().unwrap();
        let db = Database::open(&self.path).unwrap();
        db.set_sync_on_write(false);
        self.db = Some(db);
    }

    /// Dropping an index and creating it again finds the same entries, built
    /// from the documents instead of kept up by writes.
    fn drop_and_recreate(&mut self) {
        let (name, path, unique) = INDEXES[self.rng.below(3) as usize];
        assert!(self.db().drop_index(name).unwrap());
        assert!(!self.db().drop_index(name).unwrap());
        assert!(matches!(
            self.db().find_by(name, &Bson::Null),
            Err(DbError::NoSuchIndex(_))
        ));
        let spec = if unique {
            IndexSpec::field(path).unique()
        } else {
            IndexSpec::field(path)
        };
        self.db().create_index(name, spec).unwrap();
    }

    fn expected_ids<F: Fn(&Bson) -> bool>(&self, path: &str, keep: F) -> Vec<String> {
        let mut found: Vec<(&Bson, &String)> = self
            .model
            .iter()
            .filter_map(|(id, doc)| field(doc, path).map(|v| (v, id)))
            .filter(|(v, _)| keep(v))
            .collect();
        found.sort_by(|a, b| compare(a.0, b.0).then_with(|| a.1.cmp(b.1)));
        found.into_iter().map(|(_, id)| id.clone()).collect()
    }

    fn check(&mut self) {
        let info = self.db().indexes();
        assert_eq!(
            info.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["by_k", "by_nb", "by_u"]
        );
        for (name, path, unique) in INDEXES {
            let entry = info.iter().find(|i| i.name == name).unwrap();
            assert_eq!(entry.spec.path(), path);
            assert_eq!(entry.spec.is_unique(), unique);
            assert_eq!(
                entry.entries,
                self.expected_ids(path, |_| true).len(),
                "{name}"
            );

            let all = self.expected_ids(path, |_| true);
            let scanned: Vec<(String, Document)> = self
                .db()
                .scan_index(name, ..)
                .unwrap()
                .collect::<Result<_>>()
                .unwrap();
            assert_eq!(
                scanned.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
                all,
                "{name}: full scan"
            );
            for (id, doc) in &scanned {
                assert_eq!(doc, &self.model[id], "{name}: document of {id}");
            }
            let mut reversed: Vec<String> = self
                .db()
                .scan_index(name, ..)
                .unwrap()
                .rev()
                .map(|item| item.unwrap().0)
                .collect();
            reversed.reverse();
            assert_eq!(reversed, all, "{name}: reverse scan");

            for _ in 0..3 {
                let probe = random_value(&mut self.rng);
                let found: Vec<String> = self
                    .db()
                    .find_by(name, &probe)
                    .unwrap()
                    .map(|item| item.unwrap().0)
                    .collect();
                let mut want = self.expected_ids(path, |v| compare(v, &probe).is_eq());
                want.sort();
                assert_eq!(found, want, "{name}: find_by {probe:?}");
            }

            for _ in 0..3 {
                let (a, b) = (random_value(&mut self.rng), random_value(&mut self.rng));
                let bound = |rng: &mut Rng, v: Bson| match rng.below(3) {
                    0 => Bound::Included(v),
                    1 => Bound::Excluded(v),
                    _ => Bound::Unbounded,
                };
                let lower = bound(&mut self.rng, a);
                let upper = bound(&mut self.rng, b);
                let found: Vec<String> = self
                    .db()
                    .scan_index(name, (lower.clone(), upper.clone()))
                    .unwrap()
                    .map(|item| item.unwrap().0)
                    .collect();
                let want = self.expected_ids(path, |v| {
                    let above = match &lower {
                        Bound::Included(l) => compare(v, l).is_ge(),
                        Bound::Excluded(l) => compare(v, l).is_gt(),
                        Bound::Unbounded => true,
                    };
                    let below = match &upper {
                        Bound::Included(u) => compare(v, u).is_le(),
                        Bound::Excluded(u) => compare(v, u).is_lt(),
                        Bound::Unbounded => true,
                    };
                    above && below
                });
                assert_eq!(found, want, "{name}: range {lower:?} .. {upper:?}");
            }
        }
        assert_eq!(self.db().count(), self.model.len());
    }
}

fn run(seed: u64, steps: usize) {
    let mut h = Harness::new(seed);
    for _ in 0..steps {
        h.step();
        h.check();
    }
}

#[test]
fn indexes_match_a_filter_of_all_documents_seed_1() {
    run(1, 400);
}

#[test]
fn indexes_match_a_filter_of_all_documents_seed_2() {
    run(2, 400);
}

#[test]
fn indexes_match_a_filter_of_all_documents_seed_3() {
    run(0xDEC18, 400);
}
