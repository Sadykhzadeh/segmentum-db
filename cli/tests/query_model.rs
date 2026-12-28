//! A database that is written, compacted, reopened and indexed at random is
//! asked random `select`, `scan` and `count` lines, and the answers are
//! compared with a plain model: a map of documents and a few lines of code
//! that follow the rules of GUIDE.md (conditions, order by, fields, limit).
//! The library's own lookups through the indexes are compared too.
//!
//! `SEGMENTUM_MODEL_SEEDS=N` runs N seeds instead of the few of a normal run.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::PathBuf;

use bson::oid::ObjectId;
use bson::{Bson, DateTime, Document, doc};
use segmentum::{Database, IndexSpec};
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

// ---- Values.

/// A scalar as a document may hold it.
fn scalar(rng: &mut Rng) -> Bson {
    let n = rng.below(6) as i32 - 1;
    match rng.below(14) {
        0 => Bson::Null,
        1 | 2 => Bson::Int32(n),
        3 => Bson::Int64(i64::from(n)),
        4 => Bson::Double(f64::from(n)),
        5 => Bson::Double(f64::from(n) + 0.5),
        6..=8 => Bson::String(["", "x", "y", "xa", "xb"][rng.below(5)].to_string()),
        9 => Bson::Boolean(rng.chance(2)),
        10 => Bson::DateTime(DateTime::from_millis([1000, 5000][rng.below(2)])),
        11 => Bson::ObjectId(ObjectId::from_bytes([rng.below(3) as u8; 12])),
        _ => Bson::Int32(n),
    }
}

/// A scalar, or sometimes an array or a document, for a field that is sorted.
fn value(rng: &mut Rng) -> Bson {
    match rng.below(10) {
        0 => Bson::Array((0..rng.below(3)).map(|_| scalar(rng)).collect()),
        1 => Bson::Document(doc! { "k": scalar(rng) }),
        _ => scalar(rng),
    }
}

fn text(s: &str) -> Bson {
    Bson::String(s.to_string())
}

fn random_doc(rng: &mut Rng, id: &str) -> Document {
    let number: i32 = id[1..].parse().unwrap();
    let mut d = doc! { "_id": id, "u": number + if id.starts_with('e') { 100 } else { 0 } };
    for key in ["a", "b"] {
        if !rng.chance(5) {
            d.insert(key, value(rng));
        }
    }
    if !rng.chance(4) {
        d.insert("s", text(["", "x", "y", "xa", "xb"][rng.below(5)]));
    }
    match rng.below(5) {
        0 => {}
        1 => {
            d.insert("tags", scalar(rng));
        }
        _ => {
            let items: Vec<Bson> = (0..rng.below(4)).map(|_| scalar(rng)).collect();
            d.insert("tags", items);
        }
    }
    match rng.below(5) {
        0 => {}
        1 => {
            d.insert("addr", scalar(rng));
        }
        _ => {
            let mut inner = Document::new();
            if !rng.chance(4) {
                inner.insert("city", text(["x", "y", "xa"][rng.below(3)]));
            }
            if !rng.chance(4) {
                inner.insert("n", Bson::Int32(rng.below(4) as i32));
            }
            d.insert("addr", inner);
        }
    }
    match rng.below(5) {
        0 => {}
        1 => {
            d.insert("items", scalar(rng));
        }
        _ => {
            let items: Vec<Bson> = (0..rng.below(4))
                .map(|_| {
                    if rng.chance(6) {
                        return scalar(rng);
                    }
                    let mut item = Document::new();
                    if !rng.chance(4) {
                        item.insert("sku", text(["x", "y", "xa"][rng.below(3)]));
                    }
                    if !rng.chance(4) {
                        item.insert("qty", Bson::Int32(rng.below(4) as i32));
                    }
                    Bson::Document(item)
                })
                .collect();
            d.insert("items", items);
        }
    }
    d
}

// ---- The rules of the conditions, written again from GUIDE.md.

fn number(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        _ => None,
    }
}

fn same(field: &Bson, value: &Bson) -> bool {
    match (number(field), number(value)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => field == value,
        _ => false,
    }
}

/// How a field compares with the value, when the two kinds are ordered.
fn order_of(field: &Bson, value: &Bson) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (number(field), number(value)) {
        return x.partial_cmp(&y);
    }
    match (field, value) {
        (Bson::String(x), Bson::String(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        (Bson::Boolean(x), Bson::Boolean(y)) => Some(x.cmp(y)),
        (Bson::DateTime(x), Bson::DateTime(y)) => {
            Some(x.timestamp_millis().cmp(&y.timestamp_millis()))
        }
        (Bson::ObjectId(x), Bson::ObjectId(y)) => Some(x.bytes().cmp(&y.bytes())),
        _ => None,
    }
}

fn lookup<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let mut names = path.split('.');
    let mut current = doc.get(names.next()?)?;
    for name in names {
        current = match current {
            Bson::Document(inner) => inner.get(name)?,
            Bson::Array(items) => items.get(name.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

#[derive(Debug)]
enum Expr {
    Cond(String, &'static str, Option<(String, Bson)>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Any(String, Box<Expr>),
}

impl Expr {
    fn line(&self) -> String {
        match self {
            Expr::Cond(path, op, None) => format!("{path} {op}"),
            Expr::Cond(path, op, Some((json, _))) => format!("{path} {op} {json}"),
            Expr::And(a, b) => format!("({} and {})", a.line(), b.line()),
            Expr::Or(a, b) => format!("({} or {})", a.line(), b.line()),
            Expr::Not(e) => format!("not ({})", e.line()),
            Expr::Any(path, e) => format!("{path} any ({})", e.line()),
        }
    }

    fn eval(&self, doc: &Document) -> bool {
        match self {
            Expr::And(a, b) => a.eval(doc) && b.eval(doc),
            Expr::Or(a, b) => a.eval(doc) || b.eval(doc),
            Expr::Not(e) => !e.eval(doc),
            Expr::Any(path, e) => match lookup(doc, path) {
                Some(Bson::Array(items)) => items
                    .iter()
                    .any(|i| matches!(i, Bson::Document(d) if e.eval(d))),
                _ => false,
            },
            Expr::Cond(path, op, literal) => {
                let found = lookup(doc, path);
                let value = literal.as_ref().map(|(_, v)| v);
                let order = || match (found, value) {
                    (Some(f), Some(v)) => order_of(f, v),
                    _ => None,
                };
                match *op {
                    "exists" => found.is_some(),
                    "=" => matches!((found, value), (Some(f), Some(v)) if same(f, v)),
                    "!=" => !matches!((found, value), (Some(f), Some(v)) if same(f, v)),
                    "<" => order().is_some_and(Ordering::is_lt),
                    "<=" => order().is_some_and(Ordering::is_le),
                    ">" => order().is_some_and(Ordering::is_gt),
                    ">=" => order().is_some_and(Ordering::is_ge),
                    "prefix" => match (found, value) {
                        (Some(Bson::String(s)), Some(Bson::String(p))) => s.starts_with(p.as_str()),
                        _ => false,
                    },
                    "contains" => match (found, value) {
                        (Some(Bson::Array(items)), Some(v)) => items.iter().any(|i| same(i, v)),
                        _ => false,
                    },
                    other => unreachable!("{other}"),
                }
            }
        }
    }
}

/// A literal as the query writes it, and as the document holds it.
fn literal(rng: &mut Rng) -> (String, Bson) {
    match rng.below(10) {
        0 => ("null".into(), Bson::Null),
        1 | 2 => {
            let n = rng.below(6) as i32 - 1;
            (n.to_string(), Bson::Int32(n))
        }
        3 => {
            let n = rng.below(6) as f64 - 1.0 + 0.5;
            (format!("{n:.1}"), Bson::Double(n))
        }
        4..=6 => {
            let s = ["", "x", "y", "xa", "xb"][rng.below(5)];
            (format!("\"{s}\""), text(s))
        }
        7 => {
            let b = rng.chance(2);
            (b.to_string(), Bson::Boolean(b))
        }
        8 => {
            let ms = [1000, 5000][rng.below(2)];
            (
                format!("{{\"$date\": {ms}}}"),
                Bson::DateTime(DateTime::from_millis(ms)),
            )
        }
        _ => {
            let b = rng.below(3) as u8;
            (
                format!("{{\"$oid\": \"{}\"}}", format!("{b:02x}").repeat(12)),
                Bson::ObjectId(ObjectId::from_bytes([b; 12])),
            )
        }
    }
}

const PATHS: [&str; 14] = [
    "u",
    "_id",
    "a",
    "b",
    "s",
    "tags",
    "tags.0",
    "tags.1",
    "addr",
    "addr.city",
    "addr.n",
    "items",
    "items.0",
    "none",
];
const ITEM_PATHS: [&str; 3] = ["sku", "qty", "none"];

fn cond(rng: &mut Rng, paths: &[&str]) -> Expr {
    let path = paths[rng.below(paths.len())].to_string();
    match rng.below(10) {
        0 => Expr::Cond(path, "exists", None),
        1 => {
            let s = ["", "x", "xa"][rng.below(3)];
            Expr::Cond(path, "prefix", Some((format!("\"{s}\""), text(s))))
        }
        2 => Expr::Cond(path, "contains", Some(literal(rng))),
        3 => Expr::Cond(path, "=", Some(literal(rng))),
        4 => Expr::Cond(path, "!=", Some(literal(rng))),
        n => {
            let op = ["<", "<=", ">", ">=", "=", "<"][n - 5];
            let mut lit = literal(rng);
            while op != "=" && lit.1 == Bson::Null {
                lit = literal(rng);
            }
            Expr::Cond(path, op, Some(lit))
        }
    }
}

fn expr(rng: &mut Rng, depth: usize) -> Expr {
    if depth == 0 || rng.chance(3) {
        return cond(rng, &PATHS);
    }
    match rng.below(6) {
        0 | 1 => Expr::And(
            Box::new(expr(rng, depth - 1)),
            Box::new(expr(rng, depth - 1)),
        ),
        2 => Expr::Or(
            Box::new(expr(rng, depth - 1)),
            Box::new(expr(rng, depth - 1)),
        ),
        3 => Expr::Not(Box::new(expr(rng, depth - 1))),
        _ => {
            let inner = if rng.chance(2) {
                Expr::And(
                    Box::new(cond(rng, &ITEM_PATHS)),
                    Box::new(cond(rng, &ITEM_PATHS)),
                )
            } else {
                cond(rng, &ITEM_PATHS)
            };
            Expr::Any("items".into(), Box::new(inner))
        }
    }
}

// ---- Order by.

fn rank(v: &Bson) -> u8 {
    match v {
        Bson::Null => 1,
        Bson::Document(_) => 4,
        Bson::Array(_) => 5,
        Bson::ObjectId(_) => 6,
        Bson::Boolean(_) => 7,
        Bson::DateTime(_) => 8,
        Bson::String(_) => 3,
        _ => 2,
    }
}

/// Present keys; `desc` reverses them.
fn compare_present(a: &Bson, b: &Bson) -> Ordering {
    match (rank(a), rank(b)) {
        (2, 2) => number(a).unwrap().partial_cmp(&number(b).unwrap()).unwrap(),
        (3, 3) => order_of(a, b).unwrap(),
        (6, 6) | (7, 7) | (8, 8) => order_of(a, b).unwrap(),
        (x, y) => x.cmp(&y),
    }
}

struct Sort {
    path: &'static str,
    desc: bool,
}

fn sorted<'a>(mut docs: Vec<&'a Document>, sort: &Sort) -> Vec<&'a Document> {
    docs.sort_by(|x, y| match (lookup(x, sort.path), lookup(y, sort.path)) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let o = compare_present(a, b);
            if sort.desc { o.reverse() } else { o }
        }
    });
    docs
}

// ---- The database and its model.

struct World {
    seed: u64,
    path: PathBuf,
    db: Option<Database>,
    model: BTreeMap<String, Document>,
    indexes: Vec<&'static str>,
    rng: Rng,
    step: usize,
    nonempty: usize,
    indexed: usize,
}

const INDEXES: [&str; 12] = [
    "i_a", "i_b", "i_s", "i_city", "u_u", "u_u_a", "c_ab", "c_sa", "c_addr", "c_abs", "m_tags",
    "m_items",
];

fn spec(name: &str) -> IndexSpec {
    match name {
        "i_a" => IndexSpec::field("a"),
        "i_b" => IndexSpec::field("b"),
        "i_s" => IndexSpec::field("s"),
        "i_city" => IndexSpec::field("addr.city"),
        "u_u" => IndexSpec::field("u").unique(),
        "u_u_a" => IndexSpec::fields(["u", "a"]).unique(),
        "c_ab" => IndexSpec::fields(["a", "b"]),
        "c_sa" => IndexSpec::fields(["s", "a"]),
        "c_addr" => IndexSpec::fields(["addr.city", "addr.n"]),
        "c_abs" => IndexSpec::fields(["a", "b", "s"]),
        "m_tags" => IndexSpec::field("tags").multikey(),
        "m_items" => IndexSpec::field("items").multikey(),
        other => unreachable!("{other}"),
    }
}

/// Conditions joined by `and`, mostly on these fields in turn: what a compound
/// index, a range of one field or an ordered read can start from.
fn anded(rng: &mut Rng, fields: &[&str]) -> Expr {
    let mut all: Option<Expr> = None;
    for i in 0..1 + rng.below(3) {
        let path = fields[i % fields.len()].to_string();
        let op = [
            "=", "=", "<", "<=", ">", ">=", "exists", "!=", "prefix", "contains",
        ][rng.below(10)];
        let next = match op {
            "exists" => Expr::Cond(path, op, None),
            "prefix" => {
                let s = ["", "x", "xa", "d1"][rng.below(4)];
                Expr::Cond(path, op, Some((format!("\"{s}\""), text(s))))
            }
            _ => {
                let mut lit = literal(rng);
                while matches!(op, "<" | "<=" | ">" | ">=") && lit.1 == Bson::Null {
                    lit = literal(rng);
                }
                Expr::Cond(path, op, Some(lit))
            }
        };
        all = Some(match all {
            Some(before) => Expr::And(Box::new(before), Box::new(next)),
            None => next,
        });
    }
    all.unwrap()
}

impl World {
    fn db(&self) -> &Database {
        self.db.as_ref().unwrap()
    }

    fn id(&mut self) -> String {
        format!(
            "{}{:02}",
            ["d", "d", "e"][self.rng.below(3)],
            self.rng.below(40)
        )
    }

    fn fail(&self, what: &str) -> ! {
        panic!("seed {} step {}: {what}", self.seed, self.step);
    }

    fn run(&self, line: &str) -> String {
        match execute_command(self.db(), line) {
            Ok(out) => out,
            Err(e) => self.fail(&format!("`{line}` failed: {e}")),
        }
    }

    fn mutate(&mut self) {
        match self.rng.below(20) {
            0..=7 => {
                let id = self.id();
                let d = random_doc(&mut self.rng, &id);
                self.db().put(d.clone()).unwrap();
                self.model.insert(id, d);
            }
            8..=10 => {
                let id = self.id();
                let removed = self.db().delete(&id).unwrap();
                if removed != self.model.remove(&id).is_some() {
                    self.fail(&format!("delete {id} said {removed}"));
                }
            }
            11..=13 => {
                let id = self.id();
                let (key, new) = (
                    ["a", "b", "s", "tags"][self.rng.below(4)],
                    value(&mut self.rng),
                );
                let remove = self.rng.chance(4);
                let found = self
                    .db()
                    .update_with(&id, |d| {
                        if remove {
                            d.remove(key);
                        } else {
                            d.insert(key, new.clone());
                        }
                    })
                    .unwrap();
                let entry = self.model.get_mut(&id);
                if found != entry.is_some() {
                    self.fail(&format!("update_with {id} said {found}"));
                }
                if let Some(d) = entry {
                    if remove {
                        d.remove(key);
                    } else {
                        d.insert(key, new);
                    }
                }
            }
            14 => {
                let prefix = ["d1", "e", "d3", "e2"][self.rng.below(4)];
                let removed = self.db().delete_prefix(prefix).unwrap();
                let ids: Vec<String> = self
                    .model
                    .keys()
                    .filter(|k| k.starts_with(prefix))
                    .cloned()
                    .collect();
                for id in &ids {
                    self.model.remove(id);
                }
                if removed != ids.len() {
                    self.fail(&format!("delete_prefix {prefix} removed {removed}"));
                }
            }
            15 => self.db().compact().unwrap(),
            16 => {
                self.db.take();
                self.db = Some(Database::open(&self.path).unwrap());
            }
            _ => {
                let name = INDEXES[self.rng.below(INDEXES.len())];
                if let Some(at) = self.indexes.iter().position(|i| *i == name) {
                    self.run(&format!("index drop {name}"));
                    self.indexes.remove(at);
                } else {
                    self.db().create_index(name, spec(name)).unwrap();
                    self.indexes.push(name);
                }
            }
        }
    }

    /// `delete where` and `update merge`, which change what `select * where`
    /// shows: the first matches in the order of the ids.
    fn change_matching(&mut self) {
        let e = if self.rng.chance(2) {
            expr(&mut self.rng, 2)
        } else {
            anded(&mut self.rng, &["a", "b", "s"])
        };
        let limit = self.rng.chance(2).then(|| 1 + self.rng.below(5));
        let mut ids: Vec<String> = self
            .model
            .iter()
            .filter(|(_, d)| e.eval(d))
            .map(|(id, _)| id.clone())
            .collect();
        ids.truncate(limit.unwrap_or(ids.len()));
        let clauses = format!(
            "where {}{}",
            e.line(),
            limit.map_or_else(String::new, |n| format!(" limit {n}"))
        );
        let delete = self.rng.chance(3);
        let (line, said) = if delete {
            (format!("delete {clauses}"), "Deleted")
        } else {
            let key = ["a", "b", "s"][self.rng.below(3)];
            let (json, new) = literal(&mut self.rng);
            for id in &ids {
                self.model.get_mut(id).unwrap().insert(key, new.clone());
            }
            (
                format!("update merge {{\"{key}\": {json}}} {clauses}"),
                "Updated",
            )
        };
        if delete {
            for id in &ids {
                self.model.remove(id);
            }
        }
        let want = match ids.len() {
            0 => "No matching documents.".to_string(),
            1 => format!("{said} 1 document"),
            n => format!("{said} {n} documents"),
        };
        let out = self.run(&line);
        if out != want {
            self.fail(&format!(
                "`{line}` said {out}, expected {want}; indexes {:?}",
                self.indexes
            ));
        }
    }

    fn select(&mut self) {
        let mut e = match self.rng.below(8) {
            0 | 1 => None,
            2 => Some(anded(&mut self.rng, &["a", "b", "s"])),
            3 => Some(anded(&mut self.rng, &["s", "a"])),
            4 => Some(anded(&mut self.rng, &["addr.city", "addr.n"])),
            5 => Some(anded(&mut self.rng, &["u", "a"])),
            _ => Some(expr(&mut self.rng, 3)),
        };
        let prefix = ["", "", "d", "e", "d1", "zz"][self.rng.below(6)];
        let sort = if self.rng.chance(2) {
            let paths = [
                "a",
                "b",
                "s",
                "u",
                "_id",
                "tags",
                "addr.city",
                "addr.n",
                "tags.0",
                "none",
            ];
            Some(Sort {
                path: paths[self.rng.below(paths.len())],
                desc: self.rng.chance(2),
            })
        } else {
            None
        };
        // Only the order of an index on the field, or the range of it.
        if let Some(s) = &sort
            && self.rng.chance(3)
        {
            e = self.rng.chance(2).then(|| anded(&mut self.rng, &[s.path]));
        }
        let limit = if self.rng.chance(3) {
            Some(1 + self.rng.below(8))
        } else {
            None
        };
        let mut line = if prefix.is_empty() {
            "select *".to_string()
        } else {
            format!("scan {prefix} *")
        };
        if let Some(e) = &e {
            line += &format!(" where {}", e.line());
        }
        if let Some(s) = &sort {
            line += &format!(" order by {}{}", s.path, if s.desc { " desc" } else { "" });
        }
        if let Some(n) = limit {
            line += &format!(" limit {n}");
        }
        if e.is_none() && sort.is_none() && limit.is_none() {
            return;
        }

        let mut expected: Vec<&Document> = self
            .model
            .iter()
            .filter(|(id, d)| id.starts_with(prefix) && e.as_ref().is_none_or(|e| e.eval(d)))
            .map(|(_, d)| d)
            .collect();
        if let Some(s) = &sort {
            expected = sorted(expected, s);
        }
        let matches = expected.len();
        if let Some(n) = limit {
            expected.truncate(n);
        }
        let expected_ids: Vec<&str> = expected.iter().map(|d| d.get_str("_id").unwrap()).collect();

        let out = self.run(&line);
        let got: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with('│'))
            .filter_map(|l| l.split('│').nth(1))
            .map(str::trim)
            .filter(|c| *c != "_id")
            .collect();
        if got != expected_ids {
            self.fail(&format!(
                "`{line}`\n  expected {expected_ids:?}\n  got      {got:?}\n  indexes {:?}\n{out}",
                self.indexes
            ));
        }
        if matches == 0 && !out.starts_with("No ") {
            self.fail(&format!("`{line}` found nothing but said\n{out}"));
        }
        self.nonempty += usize::from(matches > 0);

        // The same conditions through `count`.
        if sort.is_none() {
            let mut count = format!("count {prefix}");
            if let Some(e) = &e {
                count += &format!(" where {}", e.line());
            }
            if let Some(n) = limit {
                count += &format!(" limit {n}");
            }
            let want = limit.map_or(matches, |n| n.min(matches));
            let out = self.run(&count);
            let got: Option<usize> = out.split_whitespace().next().and_then(|w| w.parse().ok());
            if got != Some(want) {
                self.fail(&format!("`{count}` expected {want}, said {out}"));
            }
        }
        if e.is_some() && self.run(&format!("explain {line}")).starts_with("index") {
            self.indexed += 1;
        }
    }

    fn fields(&mut self) {
        let Some(id) = self
            .model
            .keys()
            .nth(self.rng.below(self.model.len().max(1)))
        else {
            return;
        };
        let id = id.clone();
        let paths: Vec<&str> = (0..1 + self.rng.below(3))
            .map(|_| PATHS[self.rng.below(PATHS.len())])
            .collect();
        let line = format!("select {id} fields {}", paths.join(", "));
        let mut want = doc! { "_id": id.as_str() };
        for p in &paths {
            if let Some(v) = lookup(&self.model[&id], p) {
                want.insert(p.to_string(), v.clone());
            }
        }
        let want = Bson::Document(want).into_relaxed_extjson();
        let got: serde_json::Value = serde_json::from_str(&self.run(&line)).unwrap();
        if got != want {
            self.fail(&format!("`{line}` expected {want}, got {got}"));
        }
    }

    fn library(&mut self) {
        let db = self.db();
        if db.count() != self.model.len() {
            self.fail(&format!(
                "count {} against {}",
                db.count(),
                self.model.len()
            ));
        }
        let ids = db.ids();
        let want: Vec<&String> = self.model.keys().collect();
        if ids.iter().collect::<Vec<_>>() != want {
            self.fail("ids differ");
        }
        for (id, d) in &self.model {
            if db.find(id).unwrap().as_ref() != Some(d) {
                self.fail(&format!("document {id} differs"));
            }
        }
        for prefix in ["d", "e1", "d3"] {
            let n = self.model.keys().filter(|k| k.starts_with(prefix)).count();
            if db.count_prefix(prefix) != n {
                self.fail(&format!("count_prefix {prefix}"));
            }
        }
        // `count_by` and `find_by` on the indexes that exist, against the
        // documents that hold the value (a missing field is not indexed).
        for name in self.indexes.clone() {
            let spec = spec(name);
            if spec.paths().len() > 1 || spec.is_multikey() {
                continue;
            }
            let field = spec.path();
            for _ in 0..3 {
                let v = scalar(&mut self.rng);
                let want: Vec<&str> = self
                    .model
                    .iter()
                    .filter(|(_, d)| lookup(d, field).is_some_and(|f| same(f, &v)))
                    .map(|(id, _)| id.as_str())
                    .collect();
                let db = self.db();
                let counted = db.count_by(name, &v).unwrap();
                let mut found: Vec<String> = db.ids_by(name, &v).unwrap();
                found.sort();
                if counted != want.len() || found != want {
                    self.fail(&format!(
                        "index {name} on {field} for {v:?}: count_by {counted}, ids {found:?}, model {want:?}"
                    ));
                }
            }
        }
        if let Err(e) = self.db().verify() {
            self.fail(&format!("verify: {e}"));
        }
    }
}

fn run_seed(seed: u64, steps: usize) -> (usize, usize) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("model.sdb");
    let mut w = World {
        seed,
        db: Some(Database::open(&path).unwrap()),
        path,
        model: BTreeMap::new(),
        indexes: Vec::new(),
        rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
        step: 0,
        nonempty: 0,
        indexed: 0,
    };
    for step in 0..steps {
        w.step = step;
        w.mutate();
        if step % 5 == 4 {
            for _ in 0..4 {
                w.select();
            }
            w.fields();
        }
        if step % 9 == 8 {
            w.change_matching();
        }
        if step % 20 == 19 {
            w.library();
        }
    }
    (w.nonempty, w.indexed)
}

#[test]
fn queries_match_a_model_while_the_database_changes() {
    let seeds: u64 = std::env::var("SEGMENTUM_MODEL_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let (mut nonempty, mut indexed) = (0, 0);
    for seed in 1..=seeds {
        let (n, i) = run_seed(seed, 300);
        nonempty += n;
        indexed += i;
    }
    assert!(
        nonempty > 50 * seeds as usize / 6,
        "only {nonempty} queries found anything"
    );
    assert!(indexed > 0, "no query used an index");
}
