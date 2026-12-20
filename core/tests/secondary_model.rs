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
use segmentum::{CompactionPolicy, Database, DbError, IndexSpec, Options, Result, WriteBatch};
use tempfile::{TempDir, tempdir};

const ID_POOL: u64 = 20;

/// A database that compacts itself after most commits, so the indexes meet
/// compactions that nobody asked for in the middle of a run.
fn open_writer(path: &std::path::Path) -> Database {
    let policy = CompactionPolicy::new(0.11, 1);
    let options = Options::new()
        .auto_compaction(Some(policy))
        .checkpoint_every_bytes(Some(300));
    Database::open_with(path, options).unwrap()
}

/// The values whose order is a list, from the smallest, as the module docs
/// have it.
fn others() -> Vec<Bson> {
    use bson::spec::BinarySubtype;
    let binary = |subtype, bytes: &[u8]| {
        Bson::Binary(bson::Binary {
            subtype,
            bytes: bytes.to_vec(),
        })
    };
    let regex = |pattern: &str, options: &str| {
        Bson::RegularExpression(bson::Regex {
            pattern: pattern.try_into().unwrap(),
            options: options.try_into().unwrap(),
        })
    };
    vec![
        binary(BinarySubtype::Generic, &[]),
        binary(BinarySubtype::Generic, &[0]),
        binary(BinarySubtype::UserDefined(0x90), &[]),
        Bson::ObjectId(bson::oid::ObjectId::from_bytes([0; 12])),
        Bson::ObjectId(bson::oid::ObjectId::from_bytes([1; 12])),
        Bson::Boolean(false),
        Bson::Boolean(true),
        Bson::DateTime(bson::DateTime::from_millis(-1)),
        Bson::DateTime(bson::DateTime::from_millis(1)),
        Bson::Timestamp(bson::Timestamp {
            time: 1,
            increment: 9,
        }),
        Bson::Timestamp(bson::Timestamp {
            time: 2,
            increment: 0,
        }),
        regex("a", ""),
        regex("a", "i"),
        regex("b", ""),
        Bson::Decimal128(bson::Decimal128::from_bytes([0; 16])),
        Bson::Decimal128(bson::Decimal128::from_bytes([1; 16])),
        Bson::JavaScriptCode("a".into()),
        Bson::Undefined,
        Bson::MaxKey,
    ]
}

fn rank(v: &Bson) -> usize {
    match v {
        Bson::MinKey => 0,
        Bson::Null => 1,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => 2,
        Bson::String(_) | Bson::Symbol(_) => 3,
        Bson::Document(_) => 4,
        Bson::Array(_) => 5,
        other => {
            6 + others()
                .iter()
                .position(|o| o == other)
                .unwrap_or_else(|| panic!("the model does not make {other:?}"))
        }
    }
}

/// The order of two numbers by exact value: every NaN is one key below every
/// other number, and an integer is not rounded to a double.
fn compare_numbers(a: &Bson, b: &Bson) -> Ordering {
    fn int(v: &Bson) -> Option<i64> {
        match v {
            Bson::Int32(n) => Some(i64::from(*n)),
            Bson::Int64(n) => Some(*n),
            _ => None,
        }
    }
    fn against_double(n: i64, d: f64) -> Ordering {
        if d.is_nan() {
            return Ordering::Greater;
        }
        if d.is_infinite() {
            return if d > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let whole = d.trunc();
        if whole >= 9_223_372_036_854_775_808.0 {
            return Ordering::Less;
        }
        if whole < -9_223_372_036_854_775_808.0 {
            return Ordering::Greater;
        }
        n.cmp(&(whole as i64))
            .then_with(|| 0.0f64.partial_cmp(&(d - whole)).unwrap())
    }
    match (int(a), int(b), a, b) {
        (Some(x), Some(y), ..) => x.cmp(&y),
        (Some(x), None, _, Bson::Double(d)) => against_double(x, *d),
        (None, Some(y), Bson::Double(d), _) => against_double(y, *d).reverse(),
        (None, None, Bson::Double(x), Bson::Double(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => x.partial_cmp(y).unwrap(),
        },
        _ => unreachable!(),
    }
}

/// The order of the module docs, for the types the test makes.
fn compare(a: &Bson, b: &Bson) -> Ordering {
    fn text(v: &Bson) -> &str {
        match v {
            Bson::String(s) | Bson::Symbol(s) => s,
            _ => unreachable!(),
        }
    }
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Bson::String(_) | Bson::Symbol(_), _) => text(a).as_bytes().cmp(text(b).as_bytes()),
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
            // Field by field in stored order, each by name and then by value.
            for ((n, p), (m, q)) in x.iter().zip(y) {
                let order = n.as_bytes().cmp(m.as_bytes()).then_with(|| compare(p, q));
                if order != Ordering::Equal {
                    return order;
                }
            }
            x.len().cmp(&y.len())
        }
        _ if rank(a) == 2 => compare_numbers(a, b),
        // Null, MinKey and the values of the list: one rank, one value.
        _ => Ordering::Equal,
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
    if rng.below(8) == 0 {
        return match rng.below(14) {
            0 => Bson::Double(f64::NAN),
            1 => Bson::Double(-0.0),
            2 => Bson::Double(f64::INFINITY),
            3 => Bson::Double(f64::NEG_INFINITY),
            4 => Bson::Int64((1 << 53) + 1),
            5 => Bson::Int64(1 << 53),
            6 => Bson::Double(9_007_199_254_740_992.0),
            7 => Bson::Double(9_007_199_254_740_994.0),
            8 => Bson::Int64(i64::MAX),
            9 => Bson::Double(9_223_372_036_854_775_808.0),
            10 => Bson::Int64(i64::MIN),
            11 => Bson::Double(-9_223_372_036_854_775_808.0),
            12 => Bson::Double(5e-324),
            _ => Bson::Double(-1e300),
        };
    }
    let n = rng.below(6) as i32;
    match rng.below(4) {
        0 => Bson::Int32(n),
        1 => Bson::Int64(i64::from(n)),
        2 => Bson::Double(f64::from(n)),
        _ => Bson::Double(f64::from(n) + 0.5),
    }
}

fn random_value(rng: &mut Rng) -> Bson {
    match rng.below(11) {
        0 => Bson::Null,
        1..=3 => small_number(rng),
        4 | 5 => {
            let text = ["", "a", "b", "ab", "a\0"][rng.below(5) as usize].to_string();
            // A symbol is the same key as a string of the same text.
            if rng.below(4) == 0 {
                Bson::Symbol(text)
            } else {
                Bson::String(text)
            }
        }
        6 => {
            let others = others();
            others[rng.below(others.len() as u64) as usize].clone()
        }
        9 => Bson::MinKey,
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
        _ => match rng.below(4) {
            0 => Bson::Document(doc! {}),
            1 => Bson::Document(doc! { "x": small_number(rng) }),
            2 => Bson::Document(doc! { "y": small_number(rng) }),
            _ => Bson::Document(doc! { "x": small_number(rng), "y": small_number(rng) }),
        },
    }
}

/// The indexes of the test: the paths of each, whether it is unique and whether
/// it holds the elements of arrays.
const INDEXES: [(&str, &[&str], bool, bool); 7] = [
    ("by_k", &["k"], false, false),
    ("by_u", &["u"], true, false),
    ("by_nb", &["n.b"], false, false),
    ("by_ku", &["k", "u"], false, false),
    ("by_kn", &["k", "n.b"], true, false),
    ("by_elems", &["k"], false, true),
    ("by_tags", &["t"], true, true),
];

fn spec_of(paths: &[&str], unique: bool, multikey: bool) -> IndexSpec {
    let mut spec = IndexSpec::fields(paths.iter().copied());
    if unique {
        spec = spec.unique();
    }
    if multikey {
        spec = spec.multikey();
    }
    spec
}

/// The keys of `doc` in an index: the tuple of its values if it has all of
/// them, or for a multikey index one key for each distinct element of an array.
fn tuples<'a>(doc: &'a Document, paths: &[&str], multikey: bool) -> Vec<Vec<&'a Bson>> {
    if multikey {
        let Some(value) = field(doc, paths[0]) else {
            return Vec::new();
        };
        let elements: Vec<&Bson> = match value {
            Bson::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        let mut distinct: Vec<Vec<&Bson>> = Vec::new();
        for element in elements {
            if !distinct.iter().any(|d| compare(d[0], element).is_eq()) {
                distinct.push(vec![element]);
            }
        }
        return distinct;
    }
    paths
        .iter()
        .map(|path| field(doc, path))
        .collect::<Option<Vec<_>>>()
        .into_iter()
        .collect()
}

fn compare_tuples(a: &[&Bson], b: &[&Bson]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| compare(x, y))
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

fn random_doc(rng: &mut Rng, id: &str) -> Document {
    let mut doc = doc! { "_id": id };
    if rng.below(5) != 0 {
        doc.insert("k", random_value(rng));
    }
    match rng.below(5) {
        0 => {
            // A few elements of a small pool, repeats included.
            let len = rng.below(4);
            let items: Vec<Bson> = (0..len)
                .map(|_| Bson::Int32(rng.below(12) as i32))
                .collect();
            doc.insert("t", items);
        }
        1 => {
            doc.insert("t", Bson::Int64(rng.below(12) as i64));
        }
        _ => {}
    }
    if rng.below(4) != 0 {
        // A small pool, so that two documents often want the same value.
        let n = rng.below(7) as i32;
        let u = match rng.below(5) {
            0 => Bson::Int64(i64::from(n)),
            1 if n == 0 => Bson::Double(-0.0),
            1 if n == 1 => Bson::Double(f64::NAN),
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

/// Whether storing `doc` would give another document the same tuple in one of
/// the unique indexes.
fn breaks_unique(model: &Model, doc: &Document) -> bool {
    let id = id_of(doc);
    INDEXES
        .iter()
        .filter(|(_, _, unique, _)| *unique)
        .any(|(_, paths, _, multikey)| {
            let mine = tuples(doc, paths, *multikey);
            model.iter().any(|(other, d)| {
                *other != id
                    && tuples(d, paths, *multikey)
                        .iter()
                        .any(|theirs| mine.iter().any(|m| compare_tuples(m, theirs).is_eq()))
            })
        })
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
        let db = open_writer(&path);
        db.set_sync_on_write(false);
        for (name, paths, unique, multikey) in INDEXES {
            db.create_index(name, spec_of(paths, unique, multikey))
                .unwrap();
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
            82..=84 => self.db().compact().unwrap(),
            85..=86 => self.reopen(),
            87..=88 => self.reopen_read_only(),
            89..=90 => self.backup_and_open(),
            91..=92 => {
                let low = format!("id-{}", self.rng.below(ID_POOL));
                let high = format!("id-{}", self.rng.below(ID_POOL));
                let count = self.db().delete_range(low.as_str()..high.as_str()).unwrap();
                let before = self.model.len();
                self.model
                    .retain(|id, _| !(low.as_str()..high.as_str()).contains(&id.as_str()));
                assert_eq!(count, before - self.model.len());
            }
            _ => self.drop_and_recreate(),
        }
    }

    /// A reader opened on its own sees the same indexes.
    fn reopen_read_only(&mut self) {
        self.db.take().unwrap().close().unwrap();
        let reader = Database::open_read_only(&self.path).unwrap();
        self.check_with(&reader);
        drop(reader);
        let db = open_writer(&self.path);
        db.set_sync_on_write(false);
        self.db = Some(db);
    }

    /// A copy made by a backup has the definitions and answers the same.
    fn backup_and_open(&mut self) {
        let copy = self.path.with_file_name("copy.sdb");
        for suffix in ["", ".index", ".secondary", ".lock"] {
            let mut name = copy.clone().into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
        self.db().backup(&copy).unwrap();
        let reader = Database::open_read_only(&copy).unwrap();
        self.check_with(&reader);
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
        let db = open_writer(&self.path);
        db.set_sync_on_write(false);
        self.db = Some(db);
    }

    /// Dropping an index and creating it again finds the same entries, built
    /// from the documents instead of kept up by writes.
    fn drop_and_recreate(&mut self) {
        let (name, paths, unique, multikey) =
            INDEXES[self.rng.below(INDEXES.len() as u64) as usize];
        assert!(self.db().drop_index(name).unwrap());
        assert!(!self.db().drop_index(name).unwrap());
        assert!(matches!(
            self.db().find_by(name, &Bson::Null),
            Err(DbError::NoSuchIndex(_))
        ));
        self.db()
            .create_index(name, spec_of(paths, unique, multikey))
            .unwrap();
    }

    fn expected_ids<F: Fn(&[&Bson]) -> bool>(
        &self,
        paths: &[&str],
        multikey: bool,
        keep: F,
    ) -> Vec<String> {
        let mut found: Vec<(Vec<&Bson>, &String)> = self
            .model
            .iter()
            .flat_map(|(id, doc)| {
                tuples(doc, paths, multikey)
                    .into_iter()
                    .map(move |v| (v, id))
            })
            .filter(|(v, _)| keep(v))
            .collect();
        found.sort_by(|a, b| compare_tuples(&a.0, &b.0).then_with(|| a.1.cmp(b.1)));
        found.into_iter().map(|(_, id)| id.clone()).collect()
    }

    fn check(&mut self) {
        let db = self.db.take().unwrap();
        self.check_with(&db);
        self.db = Some(db);
    }

    fn check_with(&mut self, db: &Database) {
        let info = db.indexes();
        let mut names: Vec<&str> = INDEXES.iter().map(|(name, ..)| *name).collect();
        names.sort_unstable();
        assert_eq!(
            info.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            names
        );
        for (name, paths, unique, multikey) in INDEXES {
            let entry = info.iter().find(|i| i.name == name).unwrap();
            assert_eq!(entry.spec.paths(), paths);
            assert_eq!(entry.spec.is_unique(), unique);
            assert_eq!(entry.spec.is_multikey(), multikey);
            let all = self.expected_ids(paths, multikey, |_| true);
            assert_eq!(entry.entries, all.len(), "{name}");

            let scanned: Vec<(String, Document)> = db
                .find_by_values(name, &[])
                .unwrap()
                .collect::<Result<_>>()
                .unwrap();
            assert_eq!(
                scanned.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
                all,
                "{name}: full scan"
            );
            for (id, doc) in &scanned {
                assert_eq!(
                    doc.to_vec().unwrap(),
                    self.model[id].to_vec().unwrap(),
                    "{name}: document of {id}"
                );
            }
            let mut reversed: Vec<String> = db
                .scan_index(name, ..)
                .unwrap()
                .rev()
                .map(|item| item.unwrap().0)
                .collect();
            reversed.reverse();
            assert_eq!(reversed, all, "{name}: reverse scan");

            // The first values of the tuple, or all of them.
            for _ in 0..3 {
                let len = 1 + self.rng.below(paths.len() as u64) as usize;
                let probe: Vec<Bson> = (0..len).map(|_| random_value(&mut self.rng)).collect();
                let found: Vec<String> = db
                    .find_by_values(name, &probe)
                    .unwrap()
                    .map(|item| item.unwrap().0)
                    .collect();
                let want = self.expected_ids(paths, multikey, |v| {
                    probe.iter().zip(v).all(|(p, x)| compare(x, p).is_eq())
                });
                assert_eq!(found, want, "{name}: find_by_values {probe:?}");
                if len == 1 {
                    assert_eq!(db.count_by(name, &probe[0]).unwrap(), want.len());
                    assert_eq!(db.ids_by(name, &probe[0]).unwrap(), want);
                    let single: Vec<String> = db
                        .find_by(name, &probe[0])
                        .unwrap()
                        .map(|item| item.unwrap().0)
                        .collect();
                    assert_eq!(single, want, "{name}: find_by {probe:?}");
                }
            }

            // Every value of the tuple fixed leaves no field to range over: all
            // of them with nothing to range is the exact match, and a range or one
            // value more is refused.
            let whole: Vec<Bson> = (0..paths.len())
                .map(|_| random_value(&mut self.rng))
                .collect();
            let found: Vec<String> = db
                .scan_index_prefixed(name, &whole, ..)
                .unwrap()
                .map(|item| item.unwrap().0)
                .collect();
            let want = self.expected_ids(paths, multikey, |v| {
                whole.iter().zip(v).all(|(p, x)| compare(x, p).is_eq())
            });
            assert_eq!(found, want, "{name}: all values fixed {whole:?}");
            assert!(matches!(
                db.scan_index_prefixed(name, &whole, Bson::Null..),
                Err(DbError::InvalidIndex { .. })
            ));
            let mut too_many = whole.clone();
            too_many.push(Bson::Null);
            assert!(matches!(
                db.scan_index_prefixed(name, &too_many, ..),
                Err(DbError::InvalidIndex { .. })
            ));

            // Leading values fixed, the next one in a range.
            for _ in 0..4 {
                let fixed = self.rng.below(paths.len() as u64) as usize;
                let prefix: Vec<Bson> = (0..fixed).map(|_| random_value(&mut self.rng)).collect();
                let (a, b) = (random_value(&mut self.rng), random_value(&mut self.rng));
                let bound = |rng: &mut Rng, v: Bson| match rng.below(3) {
                    0 => Bound::Included(v),
                    1 => Bound::Excluded(v),
                    _ => Bound::Unbounded,
                };
                let lower = bound(&mut self.rng, a);
                let upper = bound(&mut self.rng, b);
                let found: Vec<String> = db
                    .scan_index_prefixed(name, &prefix, (lower.clone(), upper.clone()))
                    .unwrap()
                    .map(|item| item.unwrap().0)
                    .collect();
                let want = self.expected_ids(paths, multikey, |v| {
                    let same = prefix.iter().zip(v).all(|(p, x)| compare(x, p).is_eq());
                    let v = v[fixed];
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
                    same && above && below
                });
                assert_eq!(
                    found, want,
                    "{name}: {prefix:?} then {lower:?} .. {upper:?}"
                );
                if fixed == 0 {
                    let bounds = (lower.clone(), upper.clone());
                    assert_eq!(db.count_index(name, bounds.clone()).unwrap(), want.len());
                    assert_eq!(db.index_ids(name, bounds.clone()).unwrap(), want);
                    let n = self.rng.below(4) as usize;
                    let first_scan = db.scan_index_first(name, bounds.clone(), n).unwrap();
                    assert_eq!(first_scan.len(), want.len().min(n));
                    let first: Vec<String> = first_scan.map(|item| item.unwrap().0).collect();
                    assert_eq!(first, want[..want.len().min(n)], "{name}: first {n}");
                    let mut back: Vec<String> = db
                        .scan_index_first(name, bounds.clone(), n)
                        .unwrap()
                        .rev()
                        .map(|item| item.unwrap().0)
                        .collect();
                    back.reverse();
                    assert_eq!(back, first, "{name}: first {n} reversed");
                    let last: Vec<String> = db
                        .scan_index_last(name, bounds.clone(), n)
                        .unwrap()
                        .map(|item| item.unwrap().0)
                        .collect();
                    assert_eq!(
                        last,
                        want[want.len().saturating_sub(n)..],
                        "{name}: last {n}"
                    );
                }
            }
        }
        assert_eq!(db.count(), self.model.len());
    }
}

fn run(seed: u64, steps: usize) {
    let mut h = Harness::new(seed);
    // Every compaction gives the file a new id.
    let mut files = std::collections::BTreeSet::new();
    for _ in 0..steps {
        h.step();
        h.check();
        files.insert(h.db().database_id());
    }
    assert!(files.len() > 40, "only {} compactions", files.len());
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

/// Indexes made on the documents that are there: the build must refuse
/// exactly when two documents would share a key of a unique index, leave
/// nothing behind when it does, and otherwise hold what the documents say.
fn build_on_populated(seed: u64) {
    let fields = ["k", "u", "n.b", "t", "n.other", "_id", "missing"];
    let mut h = Harness::new(seed);
    let mut built = 0;
    let mut refused = 0;
    for round in 0..120 {
        for _ in 0..4 {
            h.step();
        }
        let multikey = h.rng.below(4) == 0;
        let width = if multikey {
            1
        } else {
            1 + h.rng.below(3) as usize
        };
        let mut paths: Vec<&str> = Vec::new();
        while paths.len() < width {
            let p = fields[h.rng.below(fields.len() as u64) as usize];
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        let unique = h.rng.below(2) == 0;
        let name = format!("extra{round}");
        let clash = unique && {
            let all: Vec<(&String, Vec<Vec<&Bson>>)> = h
                .model
                .iter()
                .map(|(id, d)| (id, tuples(d, &paths, multikey)))
                .collect();
            all.iter().enumerate().any(|(i, (_, mine))| {
                all[i + 1..].iter().any(|(_, theirs)| {
                    mine.iter()
                        .any(|m| theirs.iter().any(|t| compare_tuples(m, t).is_eq()))
                })
            })
        };
        let result = h
            .db()
            .create_index(&name, spec_of(&paths, unique, multikey));
        match result {
            Ok(()) if !clash => {
                built += 1;
                let want = h.expected_ids(&paths, multikey, |_| true);
                let entry = h
                    .db()
                    .indexes()
                    .into_iter()
                    .find(|i| i.name == name)
                    .unwrap();
                assert_eq!(entry.entries, want.len(), "{name} {paths:?}");
                let got: Vec<String> = h
                    .db()
                    .find_by_values(&name, &[])
                    .unwrap()
                    .map(|item| item.unwrap().0)
                    .collect();
                assert_eq!(
                    got, want,
                    "{name} {paths:?} unique {unique} multikey {multikey}"
                );
                if round % 3 == 0 {
                    h.reopen();
                    assert!(h.db().indexes().iter().any(|i| i.name == name));
                }
                assert!(h.db().drop_index(&name).unwrap());
            }
            Err(DbError::UniqueViolation { .. }) if clash => {
                refused += 1;
                assert!(h.db().indexes().iter().all(|i| i.name != name));
            }
            other => panic!(
                "{name} {paths:?} unique {unique} multikey {multikey}: {other:?}, clash {clash}"
            ),
        }
        h.check();
    }
    assert!(
        built > 20 && refused > 5,
        "built {built}, refused {refused}"
    );
}

#[test]
fn an_index_built_on_documents_agrees_with_the_model_seed_1() {
    build_on_populated(1);
}

#[test]
fn an_index_built_on_documents_agrees_with_the_model_seed_2() {
    build_on_populated(0xB017);
}
