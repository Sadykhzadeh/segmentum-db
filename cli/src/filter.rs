//! The clauses of `select`, `scan`, `count` and `export`: `where` (conditions
//! on the fields of a document, with `and`, `or`, `not` and parentheses),
//! `order by`, `fields` and `limit`.
//!
//! Conditions are tested on the stored BSON bytes, walking to the field
//! without decoding the document.

use std::cmp::Ordering;
use std::ops::Bound;

use bson::raw::{RawBsonRef, RawDocument};
use bson::{Bson, Document};
use segmentum::IndexInfo;

use crate::commands::{CommandError, one_line, out_of_range_integer};

/// A field: the names to follow from the document inward, `address.city`
/// being `["address", "city"]`. A name may be a position in an array.
pub type Path = Vec<String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Exists,
    Prefix,
    Contains,
}

#[derive(Debug, Clone, PartialEq)]
struct Condition {
    path: Path,
    op: Op,
    /// `Bson::Null` for `exists`, which has no value.
    value: Bson,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Cond(Condition),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    /// Some item of the array at the path is a document that the inner
    /// expression matches, with its fields as the paths.
    Any(Path, Box<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
struct Order {
    path: Path,
    desc: bool,
}

/// The clauses of one command.
#[derive(Debug, Default, PartialEq)]
pub struct Query {
    expr: Option<Expr>,
    order: Option<Order>,
    fields: Option<Vec<Path>>,
    /// At most this many documents; at least 1. Applies after the ordering.
    pub limit: Option<usize>,
}

/// Splits what follows a command word into the part before the first clause
/// (`where`, `order by`, `fields` or `limit`) and the part from it on (empty
/// if there is none). A word that stands alone (`select where`, `count
/// limit`) is an id or a prefix, as it was before these clauses existed; and
/// an id or prefix in quotes ends at its closing quote, so that it may
/// contain the words.
pub fn split_clauses(args: &str) -> (&str, &str) {
    let args = args.trim();
    let mut start = 0;
    if args.starts_with('"') {
        let mut strings = serde_json::Deserializer::from_str(args).into_iter::<String>();
        if !matches!(strings.next(), Some(Ok(_))) {
            return (args, "");
        }
        start = strings.byte_offset();
        // `scan "ws/" *`: the star belongs to the prefix.
        let rest = &args[start..];
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix('*')
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            start += rest.len() - after.len();
        }
    }
    let mut words = words_from(args, start).peekable();
    while let Some((at, word)) = words.next() {
        let starts_clause = is_keyword(word, &["where", "limit", "fields"])
            || (is_keyword(word, &["order"])
                && words
                    .peek()
                    .is_some_and(|(_, next)| is_keyword(next, &["by"])));
        if starts_clause && (at > 0 || words.peek().is_some()) {
            return (args[..at].trim_end(), &args[at..]);
        }
    }
    (args, "")
}

/// The words of `text` from byte `from` on, with the offset of each.
fn words_from(text: &str, from: usize) -> impl Iterator<Item = (usize, &str)> {
    let mut at = from;
    std::iter::from_fn(move || {
        let rest = &text[at..];
        let skipped = rest.len() - rest.trim_start().len();
        let rest = &rest[skipped..];
        if rest.is_empty() {
            return None;
        }
        let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let found = (at + skipped, &rest[..len]);
        at += skipped + len;
        Some(found)
    })
}

fn is_keyword(word: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|k| word.eq_ignore_ascii_case(k))
}

fn bad(message: impl Into<String>) -> CommandError {
    CommandError::Condition(message.into())
}

/// How deep `not` and parentheses may nest.
const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    src: &'a str,
    at: usize,
    depth: usize,
}

type Parsed<T> = Result<T, CommandError>;

impl<'a> Parser<'a> {
    /// An error at byte `at`, with the character it is at.
    fn fail<T>(&self, at: usize, message: impl std::fmt::Display) -> Parsed<T> {
        let column = self.src[..at].chars().count() + 1;
        Err(bad(format!(
            "{message} (at character {column} of '{}')",
            one_line(self.src)
        )))
    }

    fn skip(&mut self) {
        let rest = &self.src[self.at..];
        self.at += rest.len() - rest.trim_start().len();
    }

    fn rest(&self) -> &'a str {
        &self.src[self.at..]
    }

    /// The next word and where it starts: up to a space or a parenthesis, or
    /// the parenthesis itself.
    fn word(&mut self) -> Option<(usize, &'a str)> {
        self.skip();
        let rest = self.rest();
        let first = rest.chars().next()?;
        let len = if matches!(first, '(' | ')') {
            1
        } else {
            rest.find(|c: char| c.is_whitespace() || matches!(c, '(' | ')'))
                .unwrap_or(rest.len())
        };
        Some((self.at, &rest[..len]))
    }

    fn peek(&mut self, keyword: &str) -> bool {
        self.word()
            .is_some_and(|(_, w)| w.eq_ignore_ascii_case(keyword))
    }

    fn keyword(&mut self, keyword: &str) -> bool {
        match self.word() {
            Some((_, w)) if w.eq_ignore_ascii_case(keyword) => {
                self.at += w.len();
                true
            }
            _ => false,
        }
    }

    fn or(&mut self) -> Parsed<Expr> {
        let mut parts = vec![self.and()?];
        while self.keyword("or") {
            parts.push(self.and()?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Expr::Or(parts)
        })
    }

    fn and(&mut self) -> Parsed<Expr> {
        let mut parts = vec![self.not()?];
        while self.keyword("and") {
            parts.push(self.not()?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Expr::And(parts)
        })
    }

    fn not(&mut self) -> Parsed<Expr> {
        self.skip();
        if self.depth >= MAX_DEPTH {
            return self.fail(self.at, "conditions are nested too deeply");
        }
        self.depth += 1;
        let expr = if self.keyword("not") {
            Expr::Not(Box::new(self.not()?))
        } else if self.rest().starts_with('(') {
            let open = self.at;
            self.at += 1;
            let inner = self.or()?;
            self.skip();
            if !self.rest().starts_with(')') {
                return self.fail(open, "this '(' is never closed");
            }
            self.at += 1;
            inner
        } else {
            self.condition_or_any()?
        };
        self.depth -= 1;
        Ok(expr)
    }

    /// A condition, or `<field> any (<conditions>)`, which holds when an item
    /// of the array in the field is a document that the conditions match.
    fn condition_or_any(&mut self) -> Parsed<Expr> {
        self.skip();
        let start = self.at;
        let path = self.path("a field name after 'where', 'and', 'or' or 'not'")?;
        let src = self.src;
        let word = &src[start..self.at];
        let misplaced = path.len() == 1 && is_keyword(word, &["and", "or", "not"]);
        self.skip();
        if self.keyword("any") {
            self.skip();
            if !self.rest().starts_with('(') {
                return self.fail(
                    self.at,
                    "expected '(' and the conditions on an item after 'any'",
                );
            }
            let open = self.at;
            self.at += 1;
            let inner = self.or()?;
            self.skip();
            if !self.rest().starts_with(')') {
                return self.fail(open, "this '(' is never closed");
            }
            self.at += 1;
            return Ok(Expr::Any(path, Box::new(inner)));
        }
        let (op, after) = match self.operator() {
            Err(_) if misplaced => {
                // `or or`, `and and`: the word where a field was wanted is the
                // mistake, not the one after it.
                let message = format!(
                    "'{word}' is not a field name here; a field with that name is written in quotes"
                );
                return self.fail(start, message);
            }
            found => found?,
        };
        self.at = after;
        if op == Op::Exists {
            return Ok(Expr::Cond(Condition {
                path,
                op,
                value: Bson::Null,
            }));
        }
        let value = self.value(op)?;
        Ok(Expr::Cond(Condition { path, op, value }))
    }

    /// A field: names joined by dots, each bare or in quotes (`"a.b".c`,
    /// for a name that has a dot, a space or another character that ends a
    /// bare one).
    fn path(&mut self, what: &str) -> Parsed<Path> {
        self.skip();
        let mut names = Vec::new();
        loop {
            let rest = self.rest();
            if rest.starts_with('"') {
                let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
                match strings.next() {
                    Some(Ok(name)) => {
                        self.at += strings.byte_offset();
                        names.push(name);
                    }
                    Some(Err(e)) => return self.fail(self.at, format!("invalid quoted name: {e}")),
                    None => return self.fail(self.at, format!("expected {what}")),
                }
            } else {
                let len = rest
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(c, '.' | '=' | '!' | '<' | '>' | '(' | ')' | ',' | '"')
                    })
                    .unwrap_or(rest.len());
                if len == 0 {
                    return if names.is_empty() {
                        self.fail(self.at, format!("expected {what}"))
                    } else {
                        self.fail(self.at, "the field has an empty part")
                    };
                }
                names.push(rest[..len].to_string());
                self.at += len;
            }
            if self.rest().starts_with('.') {
                self.at += 1;
            } else {
                return Ok(names);
            }
        }
    }

    /// The operator at the cursor, and the byte after it.
    fn operator(&mut self) -> Parsed<(Op, usize)> {
        let rest = self.rest();
        // The whole run of signs: the `==` of another language is one
        // unknown operator, not `=` and a value that starts with `=`.
        let signs = rest
            .find(|c: char| !matches!(c, '=' | '!' | '<' | '>' | '~'))
            .unwrap_or(rest.len());
        for (symbol, op) in [
            ("!=", Op::Ne),
            ("<=", Op::Le),
            (">=", Op::Ge),
            ("=", Op::Eq),
            ("<", Op::Lt),
            (">", Op::Gt),
        ] {
            if &rest[..signs] == symbol {
                return Ok((op, self.at + symbol.len()));
            }
        }
        if signs > 0 {
            return self.unknown_operator(self.at, &rest[..signs]);
        }
        match self.word() {
            Some((at, word)) => {
                let op = [
                    ("exists", Op::Exists),
                    ("prefix", Op::Prefix),
                    ("contains", Op::Contains),
                ]
                .into_iter()
                .find(|(name, _)| word.eq_ignore_ascii_case(name));
                match op {
                    Some((_, op)) => Ok((op, at + word.len())),
                    None => self.unknown_operator(at, word),
                }
            }
            None => self.fail(
                self.at,
                "expected an operator (= != < <= > >= exists prefix contains) after the field",
            ),
        }
    }

    fn unknown_operator<T>(&self, at: usize, found: &str) -> Parsed<T> {
        self.fail(
            at,
            format!(
                "unknown operator '{}'; use = != < <= > >= exists prefix contains, or any (...) for an array of documents",
                one_line(found)
            ),
        )
    }

    /// The JSON value at the cursor, read as the CLI reads one in a document.
    fn value(&mut self, op: Op) -> Parsed<Bson> {
        self.skip();
        let text = self.rest();
        if text.is_empty() {
            return self.fail(self.at, "expected a value after the operator");
        }
        // A string, an object or an array ends where its own syntax does; a
        // number, `true`, `false` or `null` ends at a space or a parenthesis.
        let extent = if text.starts_with(['"', '{', '[']) {
            let mut values =
                serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
            let parsed = values.next();
            parsed.map(|parsed| parsed.map(|json| (json, values.byte_offset())))
        } else {
            let end = text
                .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')'))
                .unwrap_or(text.len());
            Some(serde_json::from_str::<serde_json::Value>(&text[..end]).map(|json| (json, end)))
        };
        let (json, end) = match extent {
            Some(Ok(found)) => found,
            Some(Err(e)) => {
                let word = text
                    .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')'))
                    .next()
                    .unwrap_or(text);
                let hint = if word.starts_with(|c: char| c.is_alphabetic()) {
                    "; write a string in quotes"
                } else {
                    ""
                };
                return self.fail(
                    self.at,
                    format!("'{}' is not a JSON value ({e}){hint}", one_line(word)),
                );
            }
            None => return self.fail(self.at, "expected a value after the operator"),
        };
        if let Some(n) = out_of_range_integer(&text[..end]) {
            return self.fail(
                self.at,
                format!("the integer {n} does not fit in a 64-bit signed integer"),
            );
        }
        let value = match Bson::try_from(json) {
            Ok(value) => value,
            Err(e) => return self.fail(self.at, format!("invalid value: {e}")),
        };
        match op {
            Op::Prefix if !matches!(value, Bson::String(_)) => {
                return self.fail(self.at, "'prefix' takes a string");
            }
            Op::Lt | Op::Le | Op::Gt | Op::Ge if !is_ordered(&value) => {
                return self.fail(
                    self.at,
                    "< <= > >= compare a number, a string, a boolean, a date or an ObjectId",
                );
            }
            _ => {}
        }
        self.at += end;
        Ok(value)
    }
}

impl Query {
    /// Parses `clauses`, which is empty or starts with a clause: `where
    /// <conditions>`, `order by <field> [asc|desc]`, `fields <field>[, ...]`
    /// and `limit N`, in that order and each at most once.
    pub fn parse(clauses: &str) -> Result<Query, CommandError> {
        let mut p = Parser {
            src: clauses.trim(),
            at: 0,
            depth: 0,
        };
        let mut query = Query::default();
        if p.keyword("where") {
            query.expr = Some(p.or()?);
        }
        if p.peek("order") {
            p.keyword("order");
            if !p.keyword("by") {
                return p.fail(p.at, "expected 'by' after 'order'");
            }
            let path = p.path("a field name after 'order by'")?;
            let desc = if p.keyword("desc") {
                true
            } else {
                p.keyword("asc");
                false
            };
            query.order = Some(Order { path, desc });
        }
        if p.keyword("fields") {
            let mut fields = vec![p.path("a field name after 'fields'")?];
            p.skip();
            while p.rest().starts_with(',') {
                p.at += 1;
                fields.push(p.path("a field name after ','")?);
                p.skip();
            }
            query.fields = Some(fields);
        }
        if p.keyword("limit") {
            let Some((at, word)) = p.word() else {
                return p.fail(p.at, "'limit' takes a whole number of at least 1");
            };
            match word.parse::<usize>() {
                Ok(n) if n >= 1 => query.limit = Some(n),
                _ => {
                    return p.fail(
                        at,
                        format!(
                            "'limit' takes a whole number of at least 1, not '{}'",
                            one_line(word)
                        ),
                    );
                }
            }
            p.at += word.len();
        }
        match p.word() {
            None => Ok(query),
            Some((at, ")")) => p.fail(at, "this ')' has no '(' before it"),
            Some((at, word)) => p.fail(
                at,
                format!(
                    "unexpected '{}'; the clauses are where, order by, fields and limit, in that order, and conditions are joined by and, or",
                    one_line(word)
                ),
            ),
        }
    }

    /// Whether the document satisfies the `where` (every document does if
    /// there is none).
    pub fn matches(&self, doc: &RawDocument) -> bool {
        self.expr.as_ref().is_none_or(|e| e.eval(doc))
    }

    /// Whether there is a `where`.
    pub fn is_filtering(&self) -> bool {
        self.expr.is_some()
    }

    /// The field of the `order by` as an index names it and whether it is
    /// `desc`, if an index finds the same value there: a plain path of
    /// document fields, joined with dots, and nothing that an index does not
    /// order (a position in an array, a name with a dot in it).
    pub fn order_field(&self) -> Option<(String, bool)> {
        let order = self.order.as_ref()?;
        Some((index_path(&order.path)?, order.desc))
    }

    /// Whether the `order by` is `desc`, if it is by `_id`.
    pub fn order_by_id(&self) -> Option<bool> {
        let order = self.order.as_ref()?;
        (order.path == ["_id"]).then_some(order.desc)
    }

    /// The range that the `where` leaves of the values of the `order by` field,
    /// with its conditions as `explain` shows them, if it is an `=` or a range
    /// on that field and nothing else, so that the documents in this range of
    /// an index on the field are the ones that match, no more and no fewer.
    /// That is so for numbers, booleans, dates and ObjectIds; among the
    /// strings an index has Symbols too, which no condition matches, and a NaN
    /// is a place in the index and compares with nothing.
    pub fn order_range(&self) -> Option<(ValueRange, String)> {
        fn only_and(expr: &Expr) -> bool {
            match expr {
                Expr::Cond(_) => true,
                Expr::And(parts) => parts.iter().all(only_and),
                Expr::Or(_) | Expr::Not(_) | Expr::Any(..) => false,
            }
        }
        let (field, _) = self.order_field()?;
        if !only_and(self.expr.as_ref()?) {
            return None;
        }
        let conditions = self.required();
        let exact = |c: &&Condition| {
            c.is_on(&field)
                && match c.value {
                    Bson::Double(n) => !n.is_nan(),
                    Bson::Int32(_) | Bson::Int64(_) => true,
                    Bson::Boolean(_) | Bson::DateTime(_) | Bson::ObjectId(_) => true,
                    _ => false,
                }
        };
        if !conditions.iter().all(exact) {
            return None;
        }
        let from = |c: &Condition| matches!(c.op, Op::Gt | Op::Ge);
        let to = |c: &Condition| matches!(c.op, Op::Lt | Op::Le);
        match conditions.as_slice() {
            [c] if c.op == Op::Eq => {
                let only = Bound::Included(c.value.clone());
                Some(((only.clone(), only), format!("= {}", c.value)))
            }
            [c] if from(c) || to(c) => range_of(&conditions),
            // A third condition would be one that the range does not have.
            [a, b] if (from(a) && to(b) || to(a) && from(b)) && same_kind(&a.value, &b.value) => {
                range_of(&conditions)
            }
            _ => None,
        }
    }

    /// The value the document has in the field of the `order by`.
    pub fn order_value(&self, doc: &RawDocument) -> Option<Bson> {
        lookup(doc, &self.order.as_ref()?.path).and_then(to_bson)
    }

    /// Whether the matches have to be ordered, and so all kept.
    pub fn is_ordered(&self) -> bool {
        self.order.is_some()
    }

    /// Whether there is a `where`, an `order by` or a `limit`: anything but
    /// `fields` alone.
    pub fn restricts(&self) -> bool {
        self.expr.is_some() || self.order.is_some() || self.limit.is_some()
    }

    /// Whether there is an `order by` or a `fields`, which `count` and
    /// `export` do not take.
    pub fn shapes_output(&self) -> bool {
        self.order.is_some() || self.fields.is_some()
    }

    /// The names under which `render` shows the `fields`; none without them.
    pub(crate) fn field_names(&self) -> Vec<String> {
        let fields = self.fields.iter().flatten();
        fields.map(|path| path.join(".")).collect()
    }

    /// The key of the document in the `order by`, `Missing` if there is none.
    pub fn sort_key(&self, doc: &RawDocument) -> SortKey {
        let Some(order) = &self.order else {
            return SortKey::Missing;
        };
        key_of(lookup(doc, &order.path))
    }

    /// How two sort keys are ordered by the `order by` (`desc` reverses what
    /// is there; a missing field is last either way).
    pub fn compare_keys(&self, a: &SortKey, b: &SortKey) -> Ordering {
        let desc = self.order.as_ref().is_some_and(|o| o.desc);
        match (a, b) {
            (SortKey::Missing, SortKey::Missing) => Ordering::Equal,
            (SortKey::Missing, _) => Ordering::Greater,
            (_, SortKey::Missing) => Ordering::Less,
            _ => {
                let o = a.cmp_present(b);
                if desc { o.reverse() } else { o }
            }
        }
    }

    /// The document as it is shown: decoded whole, or only its `_id` and the
    /// `fields`, each under the name it was written with.
    pub fn render(&self, doc: &RawDocument) -> Result<Document, CommandError> {
        let Some(fields) = &self.fields else {
            return Ok(Document::try_from(doc).map_err(segmentum::DbError::from)?);
        };
        let mut out = Document::new();
        if let Some(id) = doc.get("_id").ok().flatten().and_then(to_bson) {
            out.insert("_id", id);
        }
        for path in fields {
            if let Some(value) = lookup(doc, path).and_then(to_bson) {
                out.insert(path.join("."), value);
            }
        }
        Ok(out)
    }
}

/// The sort key of the value of a field, `Missing` if the document has none.
fn key_of(value: Option<RawBsonRef<'_>>) -> SortKey {
    match value {
        None => SortKey::Missing,
        Some(RawBsonRef::Null) => SortKey::Null,
        Some(RawBsonRef::String(s) | RawBsonRef::Symbol(s)) => SortKey::Str(s.to_string()),
        Some(RawBsonRef::Document(_)) => SortKey::Doc,
        Some(RawBsonRef::Array(_)) => SortKey::Arr,
        Some(RawBsonRef::ObjectId(id)) => SortKey::Oid(id.bytes()),
        Some(RawBsonRef::Boolean(b)) => SortKey::Bool(b),
        Some(RawBsonRef::DateTime(d)) => SortKey::Date(d.timestamp_millis()),
        Some(other) => match number(other) {
            Some(n) => SortKey::Num(n),
            None => SortKey::Other,
        },
    }
}

/// `by <field>` and the clauses after it, for `group` and `distinct`: only
/// `where` and `limit` go with them.
pub fn parse_by(args: &str, usage: &'static str) -> Result<(Path, Query), CommandError> {
    let mut p = Parser {
        src: args.trim(),
        at: 0,
        depth: 0,
    };
    if !p.keyword("by") {
        return Err(CommandError::Usage(usage));
    }
    let path = p.path("a field name after 'by'")?;
    p.skip();
    let query = Query::parse(p.rest())?;
    if query.shapes_output() {
        return Err(CommandError::Usage(usage));
    }
    Ok((path, query))
}

/// The distinct values of one field over the documents that are added, each
/// with how many documents have it, in the order `order by` gives (a missing
/// field last). Values are the same when `=` says so: numbers by value, other
/// kinds by their bytes.
pub struct Groups {
    path: Path,
    found: std::collections::BTreeMap<GroupKey, (Option<Bson>, usize)>,
}

struct GroupKey(SortKey, Vec<u8>);

impl GroupKey {
    fn cmp_with(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (SortKey::Missing, SortKey::Missing) => Ordering::Equal,
            (SortKey::Missing, _) => Ordering::Greater,
            (_, SortKey::Missing) => Ordering::Less,
            (a, b) => a.cmp_present(b).then_with(|| self.1.cmp(&other.1)),
        }
    }
}

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_with(other) == Ordering::Equal
    }
}
impl Eq for GroupKey {}
impl PartialOrd for GroupKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for GroupKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_with(other)
    }
}

impl Groups {
    pub fn new(path: Path) -> Groups {
        Groups {
            path,
            found: Default::default(),
        }
    }

    pub fn add(&mut self, doc: &RawDocument) {
        let value = lookup(doc, &self.path);
        let key = key_of(value);
        // Documents, arrays and the kinds without an order tie in a sort, and
        // are told apart here by their bytes.
        let identity = match (&key, value) {
            (SortKey::Doc, Some(RawBsonRef::Document(d))) => d.as_bytes().to_vec(),
            (SortKey::Arr, Some(RawBsonRef::Array(a))) => a.as_bytes().to_vec(),
            (SortKey::Other, Some(v)) => format!("{v:?}").into_bytes(),
            _ => Vec::new(),
        };
        let entry = self
            .found
            .entry(GroupKey(key, identity))
            .or_insert_with(|| (value.and_then(to_bson), 0));
        entry.1 += 1;
    }

    /// The values in order with their counts; `None` is the documents that
    /// have no such field.
    pub fn into_rows(self) -> Vec<(Option<Bson>, usize)> {
        self.found.into_values().collect()
    }
}

/// A range of the values of an index.
pub type ValueRange = (Bound<Bson>, Bound<Bson>);

/// An index that can give a superset of the documents a `where` matches: the
/// documents whose indexed value is within `bounds`. In a compound index the
/// fields before that value have the values `fixed`.
#[derive(Debug, Clone)]
pub struct IndexChoice {
    pub name: String,
    pub field: String,
    pub fixed: Vec<Bson>,
    pub bounds: ValueRange,
    /// `=` or the range, as it is shown by `explain`.
    pub what: String,
    /// Whether every document in the range has the same key in the index,
    /// which has them in the order of their ids then.
    pub one_value: bool,
}

/// The ids a line has to look at. Ids are ordered by their bytes, and the
/// primary index of the database has them in that order.
#[derive(Debug, Clone)]
pub struct IdRange {
    low: Bound<String>,
    high: Bound<String>,
    /// The conditions on `_id` that narrowed it, as `explain` shows them.
    pub what: Vec<String>,
}

impl IdRange {
    /// The ids that start with `prefix`; every id for an empty one.
    fn prefixed(prefix: &str) -> IdRange {
        let mut range = IdRange {
            low: Bound::Unbounded,
            high: Bound::Unbounded,
            what: Vec::new(),
        };
        if !prefix.is_empty() {
            range.narrow(Bound::Included(prefix.to_string()), prefix_end(prefix));
        }
        range
    }

    /// Keeps the ids that are within these bounds too.
    fn narrow(&mut self, low: Bound<String>, high: Bound<String>) {
        fn start(bound: &Bound<String>) -> Option<(&str, bool)> {
            match bound {
                Bound::Included(id) => Some((id, false)),
                Bound::Excluded(id) => Some((id, true)),
                Bound::Unbounded => None,
            }
        }
        if start(&low) > start(&self.low) {
            self.low = low;
        }
        let ends_earlier = match (&high, &self.high) {
            (Bound::Unbounded, _) => false,
            (_, Bound::Unbounded) => true,
            (Bound::Included(new), Bound::Included(old) | Bound::Excluded(old)) => new < old,
            (Bound::Excluded(new), Bound::Included(old) | Bound::Excluded(old)) => new <= old,
        };
        if ends_earlier {
            self.high = high;
        }
    }

    /// Whether no id is outside it.
    pub fn is_all(&self) -> bool {
        matches!(
            (&self.low, &self.high),
            (Bound::Unbounded, Bound::Unbounded)
        )
    }

    pub fn bounds(&self) -> (Bound<&str>, Bound<&str>) {
        (
            self.low.as_ref().map(String::as_str),
            self.high.as_ref().map(String::as_str),
        )
    }

    pub fn contains(&self, id: &str) -> bool {
        std::ops::RangeBounds::<str>::contains(&self.bounds(), id)
    }
}

/// The end of the strings that start with `prefix`: the prefix with its last
/// character replaced by the next one, without the characters that have none.
fn prefix_end(prefix: &str) -> Bound<String> {
    let mut end = prefix.to_string();
    while let Some(last) = end.pop() {
        // The range steps over the surrogates, which are not characters.
        if let Some(next) = (last..=char::MAX).nth(1) {
            end.push(next);
            return Bound::Excluded(end);
        }
    }
    Bound::Unbounded
}

/// The kinds the index and the conditions order alike, each with the lowest and
/// highest key of the kind (an end that is not a key of the kind is excluded).
fn kind_range(value: &Bson) -> Option<ValueRange> {
    use bson::oid::ObjectId;
    Some(match value {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => (
            Bound::Included(Bson::Double(f64::NEG_INFINITY)),
            Bound::Included(Bson::Double(f64::INFINITY)),
        ),
        Bson::String(_) => (
            Bound::Included(Bson::String(String::new())),
            Bound::Excluded(Bson::Document(Document::new())),
        ),
        Bson::Boolean(_) => (
            Bound::Included(Bson::Boolean(false)),
            Bound::Included(Bson::Boolean(true)),
        ),
        Bson::DateTime(_) => (
            Bound::Included(Bson::DateTime(bson::DateTime::from_millis(i64::MIN))),
            Bound::Excluded(Bson::Timestamp(bson::Timestamp {
                time: 0,
                increment: 0,
            })),
        ),
        Bson::ObjectId(_) => (
            Bound::Included(Bson::ObjectId(ObjectId::from_bytes([0; 12]))),
            Bound::Included(Bson::ObjectId(ObjectId::from_bytes([255; 12]))),
        ),
        _ => return None,
    })
}

fn same_kind(a: &Bson, b: &Bson) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
        || (number_of(a).is_some() && number_of(b).is_some())
}

impl Query {
    /// The conditions that every matching document satisfies: those that are
    /// `and`ed at the top level, in parentheses or not.
    fn required(&self) -> Vec<&Condition> {
        fn add<'a>(expr: &'a Expr, found: &mut Vec<&'a Condition>) {
            match expr {
                Expr::Cond(c) => found.push(c),
                Expr::And(parts) => parts.iter().for_each(|part| add(part, found)),
                Expr::Or(_) | Expr::Not(_) | Expr::Any(..) => {}
            }
        }
        let mut found = Vec::new();
        if let Some(expr) = &self.expr {
            add(expr, &mut found);
        }
        found
    }

    /// The ids that start with `prefix` and that the required conditions on
    /// `_id` leave. A document whose `_id` is an ObjectId is stored under its
    /// hex digits, which are in the order of its bytes. The string of the same
    /// digits is stored there too and is not equal to it, but that is for the
    /// `where` to say, which is tested on every document of the range.
    pub fn id_range(&self, prefix: &str) -> IdRange {
        let mut range = IdRange::prefixed(prefix);
        for c in self.required() {
            if c.path != ["_id"] {
                continue;
            }
            let id = match &c.value {
                Bson::String(id) => id.clone(),
                Bson::ObjectId(id) => id.to_hex(),
                _ => continue,
            };
            let (op, low, high) = match c.op {
                Op::Eq => ("=", Bound::Included(id.clone()), Bound::Included(id)),
                Op::Lt => ("<", Bound::Unbounded, Bound::Excluded(id)),
                Op::Le => ("<=", Bound::Unbounded, Bound::Included(id)),
                Op::Gt => (">", Bound::Excluded(id), Bound::Unbounded),
                Op::Ge => (">=", Bound::Included(id), Bound::Unbounded),
                Op::Prefix => ("prefix", Bound::Included(id.clone()), prefix_end(&id)),
                Op::Ne | Op::Exists | Op::Contains => continue,
            };
            range.narrow(low, high);
            range.what.push(format!("{op} {}", c.value));
        }
        range
    }

    /// The indexes that can narrow the `where`, with the range of each.
    ///
    /// Only the required conditions are looked at (`a = 1 and (b = 2 or c =
    /// 3)` can use an index on `a`), and the whole `where` is tested again on
    /// every document the index returns, so a range only has to hold every
    /// document that matches: it may hold others. A field is matched with an
    /// index only if both read it alike: a path of document fields (not a
    /// position in an array, which the index does not follow, and no name with
    /// a dot), compared with a number, string, boolean, date, ObjectId or, for
    /// `=`, null.
    ///
    /// A compound index is ordered by its first field, then by the second and
    /// so on: the fields that have an `=`, from the first on, and a range on
    /// the one after them are one run of it. It holds only the documents that
    /// have every one of its fields, so each of the others must have a
    /// condition that a document without the field does not satisfy.
    pub fn index_choices(&self, indexes: &[IndexInfo]) -> Vec<IndexChoice> {
        let required = self.required();
        let on = |path: &str| -> Vec<&Condition> {
            let mine = required.iter().filter(|c| c.is_on(path));
            mine.copied().collect()
        };
        let mut choices = Vec::new();
        for index in indexes {
            let paths = index.spec.paths();
            if index.spec.is_multikey() {
                // One entry for each distinct item, so a document is there at
                // most once for one value.
                for item in on(index.spec.path()).iter().filter_map(|c| c.item()) {
                    choices.push(IndexChoice {
                        name: index.name.clone(),
                        field: paths.join(", "),
                        fixed: Vec::new(),
                        what: format!("contains {item}"),
                        bounds: (Bound::Included(item.clone()), Bound::Included(item)),
                        one_value: true,
                    });
                }
            }
            let mut fixed: Vec<Bson> = paths
                .iter()
                .map_while(|path| on(path).into_iter().find_map(Condition::fixed))
                .collect();
            let rest = &paths[fixed.len()..];
            let present = |path: &String| on(path).iter().any(|c| c.op != Op::Ne);
            if paths.len() > 1 && !rest.iter().all(present) {
                continue;
            }
            let equal: Vec<String> = fixed.iter().map(Bson::to_string).collect();
            let mut what = Vec::new();
            if !equal.is_empty() {
                what.push(format!("= {}", equal.join(", ")));
            }
            let bounds = match rest.first() {
                None => {
                    let last = fixed.pop().unwrap_or(Bson::Null);
                    (Bound::Included(last.clone()), Bound::Included(last))
                }
                Some(path) => match range_of(&on(path)) {
                    Some((bounds, shown)) => {
                        what.push(shown);
                        bounds
                    }
                    None if fixed.is_empty() => continue,
                    None => (Bound::Unbounded, Bound::Unbounded),
                },
            };
            choices.push(IndexChoice {
                name: index.name.clone(),
                field: paths.join(", "),
                fixed,
                bounds,
                what: what.join(" and "),
                one_value: rest.is_empty(),
            });
        }
        choices
    }
}

/// The range that a `prefix` or the order tests among `conditions`, all on one
/// field, leave of its values, and the tests as `explain` shows them. It is
/// kept to the kind of the first test's value, since an index orders every
/// kind and a test matches only the same one.
fn range_of(conditions: &[&Condition]) -> Option<(ValueRange, String)> {
    let prefixed = conditions.iter().find_map(|c| match (&c.op, &c.value) {
        (Op::Prefix, Bson::String(prefix)) => Some((prefix, &c.value)),
        _ => None,
    });
    if let Some((prefix, value)) = prefixed {
        let (_, end_of_strings) = kind_range(value)?;
        let high = match prefix_end(prefix) {
            Bound::Excluded(end) => Bound::Excluded(Bson::String(end)),
            _ => end_of_strings,
        };
        let range = (Bound::Included(value.clone()), high);
        return Some((range, format!("prefix {value}")));
    }
    let ranged = |c: &&&Condition| {
        matches!(c.op, Op::Lt | Op::Le | Op::Gt | Op::Ge) && kind_range(&c.value).is_some()
    };
    let first = conditions.iter().find(ranged)?;
    let (mut low, mut high) = kind_range(&first.value)?;
    let (mut has_low, mut has_high) = (false, false);
    let mut shown = Vec::new();
    for c in conditions.iter().filter(ranged) {
        if !same_kind(&c.value, &first.value) {
            continue;
        }
        match c.op {
            Op::Gt | Op::Ge if !has_low => {
                has_low = true;
                shown.push(format!(
                    "{} {}",
                    if c.op == Op::Gt { ">" } else { ">=" },
                    c.value
                ));
                low = if c.op == Op::Gt {
                    Bound::Excluded(c.value.clone())
                } else {
                    Bound::Included(c.value.clone())
                };
            }
            Op::Lt | Op::Le if !has_high => {
                has_high = true;
                shown.push(format!(
                    "{} {}",
                    if c.op == Op::Lt { "<" } else { "<=" },
                    c.value
                ));
                high = if c.op == Op::Lt {
                    Bound::Excluded(c.value.clone())
                } else {
                    Bound::Included(c.value.clone())
                };
            }
            _ => {}
        }
    }
    Some(((low, high), format!("range {}", shown.join(" and "))))
}

/// What a document is ordered by: see [`Query::compare_keys`]. Kinds are
/// ordered null, numbers, strings, documents, arrays, ObjectIds, booleans,
/// dates and then anything else; within a kind numbers go by value (a NaN
/// first), strings by their bytes, and documents, arrays and the rest tie.
#[derive(Debug, Clone)]
pub enum SortKey {
    Missing,
    Null,
    Num(Number),
    Str(String),
    Doc,
    Arr,
    Oid([u8; 12]),
    Bool(bool),
    Date(i64),
    Other,
}

impl SortKey {
    fn rank(&self) -> u8 {
        match self {
            SortKey::Missing => 0,
            SortKey::Null => 1,
            SortKey::Num(_) => 2,
            SortKey::Str(_) => 3,
            SortKey::Doc => 4,
            SortKey::Arr => 5,
            SortKey::Oid(_) => 6,
            SortKey::Bool(_) => 7,
            SortKey::Date(_) => 8,
            SortKey::Other => 9,
        }
    }

    fn cmp_present(&self, other: &SortKey) -> Ordering {
        match (self, other) {
            (SortKey::Num(a), SortKey::Num(b)) => {
                compare_numbers(*a, *b).unwrap_or_else(|| {
                    // Only a NaN is not ordered: it goes before the numbers.
                    nan(*b).cmp(&nan(*a))
                })
            }
            (SortKey::Str(a), SortKey::Str(b)) => a.as_bytes().cmp(b.as_bytes()),
            (SortKey::Oid(a), SortKey::Oid(b)) => a.cmp(b),
            (SortKey::Bool(a), SortKey::Bool(b)) => a.cmp(b),
            (SortKey::Date(a), SortKey::Date(b)) => a.cmp(b),
            (a, b) => a.rank().cmp(&b.rank()),
        }
    }
}

fn nan(n: Number) -> bool {
    matches!(n, Number::Float(f) if f.is_nan())
}

impl Expr {
    fn eval(&self, doc: &RawDocument) -> bool {
        match self {
            Expr::Cond(c) => c.matches(doc),
            Expr::And(parts) => parts.iter().all(|e| e.eval(doc)),
            Expr::Or(parts) => parts.iter().any(|e| e.eval(doc)),
            Expr::Not(inner) => !inner.eval(doc),
            Expr::Any(path, inner) => match lookup(doc, path) {
                Some(RawBsonRef::Array(items)) => items
                    .into_iter()
                    .any(|item| matches!(item, Ok(RawBsonRef::Document(d)) if inner.eval(d))),
                _ => false,
            },
        }
    }
}

/// The types that `<`, `<=`, `>` and `>=` order.
fn is_ordered(value: &Bson) -> bool {
    matches!(
        value,
        Bson::Int32(_)
            | Bson::Int64(_)
            | Bson::Double(_)
            | Bson::String(_)
            | Bson::Boolean(_)
            | Bson::DateTime(_)
            | Bson::ObjectId(_)
    )
}

impl Condition {
    /// Whether this is a condition on the field that an index calls `path`,
    /// and both find the same value there.
    fn is_on(&self, path: &str) -> bool {
        index_path(&self.path).is_some_and(|mine| mine == path)
    }

    /// The value the field has if this is an `=` with one that an index finds.
    fn fixed(&self) -> Option<Bson> {
        (self.op == Op::Eq && self.is_found()).then(|| self.value.clone())
    }

    /// The value an array has among its items if this is a `contains` with one
    /// that an index finds.
    fn item(&self) -> Option<Bson> {
        (self.op == Op::Contains && self.is_found()).then(|| self.value.clone())
    }

    /// Whether every value that is `equal` to this one has its key in an index.
    /// Two documents that differ in the order of their fields are equal and
    /// have different keys.
    fn is_found(&self) -> bool {
        self.value == Bson::Null || kind_range(&self.value).is_some()
    }

    fn matches(&self, doc: &RawDocument) -> bool {
        let found = lookup(doc, &self.path);
        match self.op {
            Op::Exists => found.is_some(),
            // `!=` is the opposite of `=`: a missing field is not equal to anything.
            Op::Ne => !found.is_some_and(|v| equal(v, &self.value)),
            Op::Eq => found.is_some_and(|v| equal(v, &self.value)),
            Op::Prefix => match (found, &self.value) {
                (Some(RawBsonRef::String(s)), Bson::String(p)) => s.starts_with(p.as_str()),
                _ => false,
            },
            Op::Contains => match found {
                Some(RawBsonRef::Array(items)) => items
                    .into_iter()
                    .any(|item| item.is_ok_and(|item| equal(item, &self.value))),
                _ => false,
            },
            Op::Lt => ordering(found, &self.value).is_some_and(Ordering::is_lt),
            Op::Le => ordering(found, &self.value).is_some_and(Ordering::is_le),
            Op::Gt => ordering(found, &self.value).is_some_and(Ordering::is_gt),
            Op::Ge => ordering(found, &self.value).is_some_and(Ordering::is_ge),
        }
    }
}

/// The path as an index on the field names it, if there can be one: an index
/// does not follow a position in an array, and does not find a name with a dot.
fn index_path(path: &[String]) -> Option<String> {
    let plain = |name: &String| !name.contains('.') && name.parse::<usize>().is_err();
    path.iter().all(plain).then(|| path.join("."))
}

/// The value at a path: a name is a field of a document, or a position
/// (`tags.0`) in an array.
fn lookup<'a>(doc: &'a RawDocument, path: &[String]) -> Option<RawBsonRef<'a>> {
    let (first, rest) = path.split_first()?;
    let mut current = doc.get(first).ok()??;
    for name in rest {
        current = match current {
            RawBsonRef::Document(inner) => inner.get(name).ok()??,
            RawBsonRef::Array(items) => items.get(name.parse::<usize>().ok()?).ok()??,
            _ => return None,
        };
    }
    Some(current)
}

fn to_bson(value: RawBsonRef<'_>) -> Option<Bson> {
    Bson::try_from(value).ok()
}

fn equal(field: RawBsonRef<'_>, value: &Bson) -> bool {
    if let (Some(x), Some(y)) = (number(field), number_of(value)) {
        return compare_numbers(x, y) == Some(Ordering::Equal);
    }
    match (field, value) {
        (RawBsonRef::String(x), Bson::String(y)) => x == y,
        (RawBsonRef::Boolean(x), Bson::Boolean(y)) => x == *y,
        (RawBsonRef::Null, Bson::Null) => true,
        (RawBsonRef::DateTime(x), Bson::DateTime(y)) => x == *y,
        (RawBsonRef::ObjectId(x), Bson::ObjectId(y)) => x == *y,
        // A number against another kind, or a string against a number.
        (field, value) if number(field).is_some() || number_of(value).is_some() => false,
        (field, value) => to_bson(field).is_some_and(|f| f == *value),
    }
}

/// How the field compares with the value, if the two types can be ordered.
fn ordering(field: Option<RawBsonRef<'_>>, value: &Bson) -> Option<Ordering> {
    let field = field?;
    if let (Some(x), Some(y)) = (number(field), number_of(value)) {
        return compare_numbers(x, y);
    }
    match (field, value) {
        (RawBsonRef::String(x), Bson::String(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        (RawBsonRef::Boolean(x), Bson::Boolean(y)) => Some(x.cmp(y)),
        (RawBsonRef::DateTime(x), Bson::DateTime(y)) => {
            Some(x.timestamp_millis().cmp(&y.timestamp_millis()))
        }
        (RawBsonRef::ObjectId(x), Bson::ObjectId(y)) => Some(x.bytes().cmp(&y.bytes())),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Number {
    Int(i64),
    Float(f64),
}

fn number(value: RawBsonRef<'_>) -> Option<Number> {
    match value {
        RawBsonRef::Int32(n) => Some(Number::Int(i64::from(n))),
        RawBsonRef::Int64(n) => Some(Number::Int(n)),
        RawBsonRef::Double(n) => Some(Number::Float(n)),
        _ => None,
    }
}

fn number_of(value: &Bson) -> Option<Number> {
    match value {
        Bson::Int32(n) => Some(Number::Int(i64::from(*n))),
        Bson::Int64(n) => Some(Number::Int(*n)),
        Bson::Double(n) => Some(Number::Float(*n)),
        _ => None,
    }
}

/// Compares by value, exactly: an `i64` is not rounded to a double first, so
/// 9007199254740993 is greater than 9007199254740992.0. `NaN` is not ordered.
fn compare_numbers(a: Number, b: Number) -> Option<Ordering> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => Some(x.cmp(&y)),
        (Number::Float(x), Number::Float(y)) => x.partial_cmp(&y),
        (Number::Int(x), Number::Float(y)) => int_against_float(x, y),
        (Number::Float(x), Number::Int(y)) => int_against_float(y, x).map(Ordering::reverse),
    }
}

fn int_against_float(int: i64, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    // 2^63 is exactly representable; every i64 is below it and at or above -2^63.
    if float >= 9_223_372_036_854_775_808.0 {
        return Some(Ordering::Less);
    }
    if float < -9_223_372_036_854_775_808.0 {
        return Some(Ordering::Greater);
    }
    let whole = float.trunc();
    match int.cmp(&(whole as i64)) {
        Ordering::Equal => {
            let fraction = float - whole;
            Some(if fraction > 0.0 {
                Ordering::Less
            } else if fraction < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            })
        }
        other => Some(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{RawDocumentBuf, doc};

    fn q(text: &str) -> Query {
        Query::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn raw(doc: &Document) -> RawDocumentBuf {
        RawDocumentBuf::try_from(doc).unwrap()
    }

    fn hits(text: &str, doc: &Document) -> bool {
        q(text).matches(&raw(doc))
    }

    fn err(text: &str) -> String {
        Query::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn clauses_are_split_off_the_arguments() {
        assert_eq!(split_clauses("user- where a = 1"), ("user-", "where a = 1"));
        assert_eq!(split_clauses("* limit 5"), ("*", "limit 5"));
        assert_eq!(split_clauses("where a = 1"), ("", "where a = 1"));
        assert_eq!(split_clauses("WHERE a = 1"), ("", "WHERE a = 1"));
        assert_eq!(split_clauses("u order by a"), ("u", "order by a"));
        assert_eq!(
            split_clauses("u fields a, b limit 2"),
            ("u", "fields a, b limit 2")
        );
        // A word that stands alone is an id or a prefix, as before.
        assert_eq!(split_clauses("where"), ("where", ""));
        assert_eq!(split_clauses("limit"), ("limit", ""));
        assert_eq!(split_clauses("fields"), ("fields", ""));
        assert_eq!(split_clauses("order"), ("order", ""));
        assert_eq!(split_clauses("order form"), ("order form", ""));
        assert_eq!(split_clauses("user-1"), ("user-1", ""));
        assert_eq!(split_clauses("a nowhere"), ("a nowhere", ""));
        // Quotes keep the words in an id or a prefix.
        assert_eq!(
            split_clauses(r#""a where b" where x = 1"#),
            (r#""a where b""#, "where x = 1")
        );
        assert_eq!(
            split_clauses(r#""ws/" * limit 3"#),
            (r#""ws/" *"#, "limit 3")
        );
        assert_eq!(split_clauses(r#""x where y""#), (r#""x where y""#, ""));
        assert_eq!(
            split_clauses(r#""unterminated where"#),
            (r#""unterminated where"#, "")
        );
    }

    #[test]
    fn conditions_are_parsed() {
        assert_eq!(q("limit 3").limit, Some(3));
        let query = q(
            r#"where age >= 30 and name = "Al ice" and tags.0 prefix "x" and a.b exists limit 10"#,
        );
        let Some(Expr::And(parts)) = &query.expr else {
            panic!("{query:?}")
        };
        assert_eq!(parts.len(), 4);
        assert_eq!(query.limit, Some(10));
        // The operator may touch the field and the value.
        let op = |text: &str| match q(text).expr {
            Some(Expr::Cond(c)) => (c.op, c.value),
            other => panic!("{other:?}"),
        };
        assert_eq!(op("where age>=30").0, Op::Ge);
        assert_eq!(op("where a!=1").0, Op::Ne);
        assert_eq!(op("where a<-1").1, Bson::Int32(-1));
        // Values as the CLI reads them in a document.
        assert_eq!(op("where a = 5").1, Bson::Int32(5));
        assert_eq!(op("where a = 5000000000").1, Bson::Int64(5_000_000_000));
        assert_eq!(op("where a = 1.5").1, Bson::Double(1.5));
        assert_eq!(op("where a = null").1, Bson::Null);
        assert_eq!(op(r#"where a = [1, "x y"]"#).1.as_array().unwrap().len(), 2);
        assert!(matches!(
            op(r#"where a = {"$oid": "507f1f77bcf86cd799439011"}"#).1,
            Bson::ObjectId(_)
        ));
        assert_eq!(q("WHERE a EXISTS AND b = 1 LIMIT 2").limit, Some(2));
        assert_eq!(op(r#"where "a.b".c = 1"#), (Op::Eq, Bson::Int32(1)));
        let Some(Expr::Cond(c)) = q(r#"where "a.b"."c d".e = 1"#).expr else {
            panic!()
        };
        assert_eq!(c.path, ["a.b", "c d", "e"]);
    }

    #[test]
    fn bad_clauses_say_what_is_wrong_and_where() {
        assert!(err("where").contains("field name"));
        assert!(err("where a").contains("operator"));
        assert!(err("where a ~ 1").contains("unknown operator '~'"));
        assert!(err("where a ~ 1").contains("at character 9 of 'where a ~ 1'"));
        assert!(err("where a =").contains("value"));
        assert!(err("where a = Alice").contains("in quotes"));
        assert!(err("where a = 1 xor b = 2").contains("unexpected 'xor'"));
        assert!(err("where a = 1 and").contains("field name"));
        assert!(err("where a..b = 1").contains("empty part"));
        assert!(err("where a. = 1").contains("empty part"));
        assert!(err("where a prefix 5").contains("takes a string"));
        assert!(err("where a < null").contains("compare a number"));
        assert!(err("where a < [1]").contains("compare a number"));
        assert!(err("where a = 123456789012345678901234567890").contains("does not fit"));
        assert!(err("where (a = 1").contains("this '(' is never closed (at character 7"));
        assert!(err("where a = 1)").contains("this ')' has no '(' before it (at character 12"));
        assert!(err("where ()").contains("field name"));
        assert!(err("where not").contains("field name"));
        assert!(err(r#"where "a = 1"#).contains("invalid quoted name"));
        assert!(err("limit").contains("at least 1"));
        assert!(err("limit 0").contains("at least 1"));
        assert!(err("limit x").contains("at least 1"));
        assert!(err("limit -1").contains("at least 1"));
        assert!(err("limit 3 extra").contains("unexpected 'extra'"));
        assert!(err("where a = 1 limit").contains("at least 1"));
        assert!(err("limit 3 where a = 1").contains("unexpected 'where'"));
        assert!(err("order a").contains("expected 'by'"));
        assert!(err("order by").contains("field name"));
        assert!(err("fields").contains("field name"));
        assert!(err("fields a,").contains("field name"));
        assert!(err("fields a b").contains("unexpected 'b'"));
        let deep = format!("where {}a = 1{}", "(".repeat(100), ")".repeat(100));
        assert!(err(&deep).contains("nested too deeply"));
        let nots = format!("where {}a = 1", "not ".repeat(100));
        assert!(err(&nots).contains("nested too deeply"));
    }

    #[test]
    fn and_binds_tighter_than_or_and_not_and_parentheses_apply() {
        let d = |a, b, c| doc! { "a": a, "b": b, "c": c };
        // a = 1 or (b = 2 and c = 3)
        let text = "where a = 1 or b = 2 and c = 3";
        assert!(hits(text, &d(1, 0, 0)));
        assert!(hits(text, &d(0, 2, 3)));
        assert!(!hits(text, &d(0, 2, 0)));
        assert!(!hits(text, &d(0, 0, 3)));
        // (a = 1 or b = 2) and c = 3
        let text = "where (a = 1 or b = 2) and c = 3";
        assert!(!hits(text, &d(1, 0, 0)));
        assert!(hits(text, &d(1, 0, 3)));
        assert!(hits(text, &d(0, 2, 3)));
        // not binds to the next condition or group only.
        let text = "where not a = 1 and b = 2";
        assert!(hits(text, &d(0, 2, 0)));
        assert!(!hits(text, &d(1, 2, 0)));
        assert!(!hits(text, &d(0, 0, 0)));
        let text = "where not (a = 1 and b = 2)";
        assert!(hits(text, &d(1, 0, 0)));
        assert!(!hits(text, &d(1, 2, 0)));
        assert!(hits("where not not a = 1", &d(1, 0, 0)));
        assert!(hits("where NOT a EXISTS OR b = 2", &d(0, 2, 0)));
        // A missing field: `not a = 1` is true, as `a != 1` is.
        assert!(hits("where not a = 1", &doc! {}));
        assert!(!hits("where not a exists", &doc! { "a": 1 }));
        assert!(hits("where (a=1)or(b=2)", &d(0, 2, 0)));
        // A field named like a keyword is written in quotes.
        assert!(hits(
            r#"where "not" = 1 and "and" = 2"#,
            &doc! { "not": 1, "and": 2 }
        ));
    }

    #[test]
    fn contains_looks_inside_an_array() {
        let doc =
            doc! { "tags": ["a", "b", 5, 6.5], "s": "ab", "o": { "t": ["x"] }, "n": [[1, 2]] };
        assert!(hits(r#"where tags contains "a""#, &doc));
        assert!(hits(r#"where tags contains "b""#, &doc));
        assert!(!hits(r#"where tags contains "c""#, &doc));
        // Numbers by value, whatever their type.
        assert!(hits("where tags contains 5", &doc));
        assert!(hits("where tags contains 5.0", &doc));
        assert!(hits("where tags contains 6.5", &doc));
        assert!(!hits("where tags contains 6", &doc));
        assert!(!hits(r#"where tags contains "5""#, &doc));
        // Only an array is looked into.
        assert!(!hits(r#"where s contains "ab""#, &doc));
        assert!(!hits(r#"where nope contains "a""#, &doc));
        assert!(hits(r#"where o.t contains "x""#, &doc));
        // Items that are arrays are whole values.
        assert!(hits("where n contains [1, 2]", &doc));
        assert!(!hits("where n contains 1", &doc));
        assert!(hits(r#"where not tags contains "c""#, &doc));
    }

    #[test]
    fn numbers_compare_by_value_across_types() {
        let doc =
            doc! { "i": 5i32, "l": 5i64, "d": 5.0, "half": 2.5, "big": 9_007_199_254_740_993i64 };
        for field in ["i", "l", "d"] {
            for value in ["5", "5.0"] {
                assert!(
                    hits(&format!("where {field} = {value}"), &doc),
                    "{field} = {value}"
                );
            }
            assert!(hits(&format!("where {field} >= 5 and {field} <= 5"), &doc));
            assert!(hits(
                &format!("where {field} < 5.5 and {field} > 4.5"),
                &doc
            ));
            assert!(!hits(&format!("where {field} != 5.0"), &doc));
        }
        assert!(hits("where half > 2 and half < 3 and half != 2", &doc));
        // Exact, not rounded to a double first.
        assert!(hits("where big > 9007199254740992.0", &doc));
        assert!(!hits("where big = 9007199254740992.0", &doc));
        assert!(hits("where big = 9007199254740993", &doc));
        assert!(hits("where big < 1e30 and big > -1e30", &doc));
    }

    #[test]
    fn nan_is_never_equal_or_ordered() {
        let doc = doc! { "n": f64::NAN, "x": 1 };
        assert!(!hits("where n = 1", &doc));
        assert!(!hits("where n < 1", &doc));
        assert!(!hits("where n >= 1", &doc));
        assert!(hits("where n != 1", &doc));
    }

    #[test]
    fn mismatched_types_never_match_an_order() {
        let doc =
            doc! { "s": "10", "n": 10, "b": true, "z": Bson::Null, "arr": [1, 2], "o": { "k": 1 } };
        assert!(!hits("where s > 5", &doc));
        assert!(!hits("where s < 5", &doc));
        assert!(!hits("where n > \"5\"", &doc));
        assert!(!hits("where n >= true", &doc));
        assert!(!hits("where b > 0", &doc));
        assert!(!hits("where z >= 0", &doc));
        assert!(!hits("where arr > 0", &doc));
        assert!(!hits("where o <= 1", &doc));
        assert!(!hits("where s = 10", &doc));
        assert!(hits("where s != 10", &doc));
        assert!(!hits("where n = \"10\"", &doc));
        assert!(!hits("where b = 1", &doc));
        assert!(!hits("where nope > 1", &doc));
        assert!(!hits("where nope = null", &doc));
        assert!(hits("where nope != 1", &doc));
        assert!(!hits("where nope exists", &doc));
        assert!(hits("where z exists and z = null", &doc));
    }

    #[test]
    fn strings_booleans_dates_and_ids_are_ordered() {
        let when = bson::DateTime::from_millis(1_000_000);
        let id = bson::oid::ObjectId::parse_str("507f1f77bcf86cd799439011").unwrap();
        let doc = doc! { "s": "banana", "t": true, "when": when, "id": id };
        assert!(hits(
            r#"where s > "apple" and s < "cherry" and s >= "banana" and s <= "banana""#,
            &doc
        ));
        assert!(hits(r#"where s > "Zebra""#, &doc));
        assert!(hits("where t > false and t >= true and t = true", &doc));
        assert!(hits(
            r#"where when > {"$date": {"$numberLong": "999999"}}"#,
            &doc
        ));
        assert!(!hits(
            r#"where when > {"$date": {"$numberLong": "1000000"}}"#,
            &doc
        ));
        assert!(hits(
            r#"where id = {"$oid": "507f1f77bcf86cd799439011"}"#,
            &doc
        ));
        assert!(hits(
            r#"where id < {"$oid": "507f1f77bcf86cd799439012"}"#,
            &doc
        ));
        assert!(!hits("where when = 1000000", &doc));
    }

    #[test]
    fn prefix_exists_and_paths() {
        let doc = doc! {
            "name": "Alice",
            "address": { "city": "Baku", "geo": { "lat": 40 } },
            "tags": ["a", "b"],
            "items": [ { "sku": "x1" } ],
            "n": 3,
            "a.b": { "c": 1 },
            "two words": 7,
        };
        assert!(hits(r#"where name prefix "Al""#, &doc));
        assert!(hits(r#"where name prefix """#, &doc));
        assert!(!hits(r#"where name prefix "al""#, &doc));
        assert!(!hits(r#"where n prefix "3""#, &doc));
        assert!(!hits(r#"where nope prefix "x""#, &doc));
        assert!(hits(
            r#"where address.city = "Baku" and address.geo.lat >= 40"#,
            &doc
        ));
        assert!(hits("where address exists and address.geo exists", &doc));
        assert!(!hits("where address.zip exists", &doc));
        assert!(!hits("where name.first exists", &doc));
        assert!(hits(r#"where tags.1 = "b""#, &doc));
        assert!(!hits("where tags.2 exists", &doc));
        assert!(!hits("where tags.x exists", &doc));
        assert!(hits(r#"where items.0.sku prefix "x""#, &doc));
        assert!(!hits(r#"where tags = "a""#, &doc));
        assert!(hits(r#"where tags = ["a", "b"]"#, &doc));
        assert!(hits(r#"where address.geo = {"lat": 40}"#, &doc));
        assert!(!hits(r#"where address.geo = {"lat": 40.0}"#, &doc));
        assert!(hits("where address.geo.lat = 40.0", &doc));
        assert!(hits("where n = 3 and n != 4 and n >= 3", &doc));
        assert!(!hits("where n = 3 and n != 3", &doc));
        // Names with a dot or a space are written in quotes.
        assert!(hits(r#"where "a.b".c = 1"#, &doc));
        assert!(!hits("where a.b.c = 1", &doc));
        assert!(hits(r#"where "two words" = 7"#, &doc));
        assert!(hits(r#"where "address"."geo".lat = 40"#, &doc));
    }

    #[test]
    fn order_by_puts_kinds_in_a_fixed_order_and_missing_last() {
        let docs = [
            doc! { "_id": "missing" },
            doc! { "_id": "str-b", "k": "b" },
            doc! { "_id": "int", "k": 2 },
            doc! { "_id": "float", "k": 1.5 },
            doc! { "_id": "nan", "k": f64::NAN },
            doc! { "_id": "null", "k": Bson::Null },
            doc! { "_id": "str-a", "k": "a" },
            doc! { "_id": "doc", "k": { "x": 1 } },
            doc! { "_id": "arr", "k": [1] },
            doc! { "_id": "bool", "k": true },
            doc! { "_id": "date", "k": bson::DateTime::from_millis(5) },
            doc! { "_id": "big", "k": 9_007_199_254_740_993i64 },
            doc! { "_id": "same-int", "k": 2i64 },
        ];
        let order = |text: &str| {
            let query = q(text);
            let mut rows: Vec<(SortKey, &str)> = docs
                .iter()
                .map(|d| (query.sort_key(&raw(d)), d.get_str("_id").unwrap()))
                .collect();
            rows.sort_by(|a, b| query.compare_keys(&a.0, &b.0));
            rows.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
        };
        assert_eq!(
            order("order by k"),
            [
                "null", "nan", "float", "int", "same-int", "big", "str-a", "str-b", "doc", "arr",
                "bool", "date", "missing"
            ]
        );
        // Descending reverses what is there, ties keep their order, and a
        // missing field is still last.
        assert_eq!(
            order("order by k desc"),
            [
                "date", "bool", "arr", "doc", "str-b", "str-a", "big", "int", "same-int", "float",
                "nan", "null", "missing"
            ]
        );
        assert_eq!(order("order by k asc")[0], "null");
    }

    #[test]
    fn fields_keep_the_id_and_name_each_value_as_written() {
        let doc = doc! { "_id": "u1", "name": "A", "address": { "city": "Baku", "zip": 1 }, "tags": ["x", "y"], "a.b": 3 };
        let render = |text: &str| q(text).render(&raw(&doc)).unwrap();
        assert_eq!(
            render("fields name, address.city, tags.1, nope"),
            doc! { "_id": "u1", "name": "A", "address.city": "Baku", "tags.1": "y" }
        );
        assert_eq!(render(r#"fields "a.b""#), doc! { "_id": "u1", "a.b": 3 });
        assert_eq!(
            render("fields address"),
            doc! { "_id": "u1", "address": { "city": "Baku", "zip": 1 } }
        );
        assert_eq!(render("where name = \"A\""), doc);
    }

    // ---- The decoded evaluation the raw one must agree with.

    fn lookup_b<'a>(doc: &'a Document, path: &[String]) -> Option<&'a Bson> {
        let (first, rest) = path.split_first()?;
        let mut current = doc.get(first)?;
        for name in rest {
            current = match current {
                Bson::Document(inner) => inner.get(name)?,
                Bson::Array(items) => items.get(name.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        Some(current)
    }

    fn equal_b(a: &Bson, b: &Bson) -> bool {
        match (number_of(a), number_of(b)) {
            (Some(x), Some(y)) => compare_numbers(x, y) == Some(Ordering::Equal),
            (None, None) => a == b,
            _ => false,
        }
    }

    fn ordering_b(field: Option<&Bson>, value: &Bson) -> Option<Ordering> {
        let field = field?;
        if let (Some(x), Some(y)) = (number_of(field), number_of(value)) {
            return compare_numbers(x, y);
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

    fn eval_b(expr: &Expr, doc: &Document) -> bool {
        match expr {
            Expr::And(parts) => parts.iter().all(|e| eval_b(e, doc)),
            Expr::Or(parts) => parts.iter().any(|e| eval_b(e, doc)),
            Expr::Not(inner) => !eval_b(inner, doc),
            Expr::Any(path, inner) => match lookup_b(doc, path) {
                Some(Bson::Array(items)) => items
                    .iter()
                    .any(|i| matches!(i, Bson::Document(d) if eval_b(inner, d))),
                _ => false,
            },
            Expr::Cond(c) => {
                let found = lookup_b(doc, &c.path);
                match c.op {
                    Op::Exists => found.is_some(),
                    Op::Ne => !found.is_some_and(|v| equal_b(v, &c.value)),
                    Op::Eq => found.is_some_and(|v| equal_b(v, &c.value)),
                    Op::Prefix => match (found, &c.value) {
                        (Some(Bson::String(s)), Bson::String(p)) => s.starts_with(p.as_str()),
                        _ => false,
                    },
                    Op::Contains => match found {
                        Some(Bson::Array(items)) => items.iter().any(|i| equal_b(i, &c.value)),
                        _ => false,
                    },
                    Op::Lt => ordering_b(found, &c.value).is_some_and(Ordering::is_lt),
                    Op::Le => ordering_b(found, &c.value).is_some_and(Ordering::is_le),
                    Op::Gt => ordering_b(found, &c.value).is_some_and(Ordering::is_gt),
                    Op::Ge => ordering_b(found, &c.value).is_some_and(Ordering::is_ge),
                }
            }
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Values as JSON text, and as the document stores them.
    fn pool() -> Vec<(&'static str, Bson)> {
        vec![
            ("-1", Bson::Int32(-1)),
            ("0", Bson::Int32(0)),
            ("5", Bson::Int32(5)),
            ("5.0", Bson::Double(5.0)),
            ("2.5", Bson::Double(2.5)),
            ("5000000000", Bson::Int64(5_000_000_000)),
            ("9007199254740993", Bson::Int64(9_007_199_254_740_993)),
            ("9007199254740992.0", Bson::Double(9_007_199_254_740_992.0)),
            ("1e30", Bson::Double(1e30)),
            ("\"\"", Bson::String(String::new())),
            ("\"a\"", Bson::String("a".into())),
            ("\"B\"", Bson::String("B".into())),
            ("\"apple\"", Bson::String("apple".into())),
            ("true", Bson::Boolean(true)),
            ("false", Bson::Boolean(false)),
            ("null", Bson::Null),
            (
                "{\"$date\": {\"$numberLong\": \"1000\"}}",
                Bson::DateTime(bson::DateTime::from_millis(1000)),
            ),
            (
                "{\"$oid\": \"507f1f77bcf86cd799439011\"}",
                Bson::ObjectId(bson::oid::ObjectId::parse_str("507f1f77bcf86cd799439011").unwrap()),
            ),
            (
                "[1, \"a\"]",
                Bson::Array(vec![Bson::Int32(1), Bson::String("a".into())]),
            ),
            ("{\"x\": 1}", Bson::Document(doc! { "x": 1 })),
        ]
    }

    #[test]
    fn raw_evaluation_agrees_with_decoded_evaluation() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut values: Vec<Bson> = pool().into_iter().map(|(_, v)| v).collect();
        values.push(Bson::Double(f64::NAN));
        values.push(Bson::Double(f64::INFINITY));
        values.push(Bson::Double(-0.0));
        values.push(Bson::Int32(i32::MIN));
        values.push(Bson::Int64(i64::MAX));
        values.push(Bson::Int64(i64::MIN));
        values.push(Bson::Timestamp(bson::Timestamp {
            time: 1,
            increment: 2,
        }));
        values.push(Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![1, 2],
        }));

        let docs: Vec<Document> = (0..400)
            .map(|_| {
                let mut d = Document::new();
                for key in ["a", "b", "c"] {
                    if rng.below(4) != 0 {
                        d.insert(key, values[rng.below(values.len())].clone());
                    }
                }
                match rng.below(3) {
                    0 => {}
                    1 => {
                        d.insert("d", values[rng.below(values.len())].clone());
                    }
                    _ => {
                        let mut inner = Document::new();
                        for key in ["a", "b"] {
                            if rng.below(3) != 0 {
                                inner.insert(key, values[rng.below(values.len())].clone());
                            }
                        }
                        d.insert("d", inner);
                    }
                }
                let items: Vec<Bson> = (0..rng.below(4))
                    .map(|_| values[rng.below(values.len())].clone())
                    .collect();
                d.insert("arr", items);
                d
            })
            .collect();
        let raws: Vec<RawDocumentBuf> = docs.iter().map(raw).collect();

        let paths = [
            "a", "b", "c", "d", "d.a", "d.b", "arr", "arr.0", "arr.1", "e", "a.x",
        ];
        let ordered: Vec<_> = pool().into_iter().filter(|(_, v)| is_ordered(v)).collect();
        let condition = |rng: &mut Rng| -> String {
            let path = paths[rng.below(paths.len())];
            match rng.below(9) {
                0 => format!("{path} exists"),
                1 => format!(
                    "{path} prefix {}",
                    ["\"\"", "\"a\"", "\"app\"", "\"B\""][rng.below(4)]
                ),
                2 => format!("{path} contains {}", pool()[rng.below(pool().len())].0),
                3 => format!("{path} = {}", pool()[rng.below(pool().len())].0),
                4 => format!("{path} != {}", pool()[rng.below(pool().len())].0),
                n => {
                    let op = ["<", "<=", ">", ">="][n - 5];
                    format!("{path} {op} {}", ordered[rng.below(ordered.len())].0)
                }
            }
        };
        fn expr(rng: &mut Rng, depth: usize, cond: &dyn Fn(&mut Rng) -> String) -> String {
            if depth == 0 || rng.below(3) == 0 {
                return cond(rng);
            }
            match rng.below(4) {
                0 => format!(
                    "({} and {})",
                    expr(rng, depth - 1, cond),
                    expr(rng, depth - 1, cond)
                ),
                1 => format!(
                    "({} or {})",
                    expr(rng, depth - 1, cond),
                    expr(rng, depth - 1, cond)
                ),
                2 => format!("not {}", expr(rng, depth - 1, cond)),
                _ => format!(
                    "{} and {}",
                    expr(rng, depth - 1, cond),
                    expr(rng, depth - 1, cond)
                ),
            }
        }

        let mut matched = 0usize;
        let mut total = 0usize;
        for _ in 0..600 {
            let text = format!("where {}", expr(&mut rng, 3, &condition));
            let query = q(&text);
            let tree = query.expr.as_ref().unwrap();
            for (doc, raw) in docs.iter().zip(&raws) {
                let decoded = eval_b(tree, doc);
                assert_eq!(query.matches(raw), decoded, "{text} on {doc}");
                total += 1;
                matched += usize::from(decoded);
            }
        }
        // The queries are neither all true nor all false.
        assert!(
            matched > total / 50 && matched < total * 49 / 50,
            "{matched} of {total}"
        );
    }
}
