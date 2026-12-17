//! The `where` and `limit` clauses of `select`, `scan` and `count`: a list of
//! conditions on the fields of a document, joined by `and`, that every
//! document read by the command is tested against.

use std::cmp::Ordering;

use bson::{Bson, Document};

use crate::commands::{CommandError, out_of_range_integer};

/// What the condition compares a field with.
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
}

#[derive(Debug, Clone, PartialEq)]
struct Condition {
    path: String,
    op: Op,
    /// `Bson::Null` for `exists`, which has no value.
    value: Bson,
}

/// The conditions and the limit of one command.
#[derive(Debug, Default, PartialEq)]
pub struct Query {
    conditions: Vec<Condition>,
    /// At most this many matching documents; at least 1.
    pub limit: Option<usize>,
}

/// Splits what follows a command word into the part before the first `where`
/// or `limit` and the part from it on (empty if there is none). A word that
/// stands alone (`select where`, `count limit`) is an id or a prefix, as it
/// was before these clauses existed; and an id or prefix in quotes ends at its
/// closing quote, so that it may contain the words.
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
        if is_keyword(word, &["where", "limit"]) && (at > 0 || words.peek().is_some()) {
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

impl Query {
    /// Parses `clauses`, which is empty or starts with `where` or `limit`:
    /// `where <field> <op> [<value>] [and ...] [limit N]`, or `limit N` alone.
    pub fn parse(clauses: &str) -> Result<Query, CommandError> {
        let mut query = Query::default();
        let mut rest = clauses.trim();
        if rest.is_empty() {
            return Ok(query);
        }
        if let Some(after) = strip_keyword(rest, "where") {
            rest = after;
            loop {
                let (condition, after) = condition(rest)?;
                query.conditions.push(condition);
                rest = after.trim_start();
                match first_word(rest) {
                    None => return Ok(query),
                    Some(word) if word.eq_ignore_ascii_case("and") => {
                        rest = &rest[word.len()..];
                    }
                    Some(word) if word.eq_ignore_ascii_case("limit") => break,
                    Some(word) => {
                        return Err(bad(format!(
                            "expected 'and' or 'limit' after a condition, found '{word}'"
                        )));
                    }
                }
            }
        }
        let after = strip_keyword(rest, "limit")
            .ok_or_else(|| bad(format!("unexpected '{rest}'; expected 'where' or 'limit'")))?;
        query.limit = Some(limit(after)?);
        Ok(query)
    }

    /// Whether the document satisfies every condition.
    pub fn matches(&self, doc: &Document) -> bool {
        self.conditions.iter().all(|c| c.matches(doc))
    }

    /// Whether there is a condition (a limit alone matches every document).
    pub fn is_filtering(&self) -> bool {
        !self.conditions.is_empty()
    }
}

fn first_word(text: &str) -> Option<&str> {
    words_from(text, 0).next().map(|(_, word)| word)
}

/// `text` after its first word, if that is `keyword`.
fn strip_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let word = first_word(text)?;
    word.eq_ignore_ascii_case(keyword)
        .then(|| text[text.find(word).unwrap_or(0) + word.len()..].trim_start())
}

fn limit(text: &str) -> Result<usize, CommandError> {
    let text = text.trim();
    match text.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(bad(format!(
            "'limit' takes a whole number of at least 1, not '{}'",
            crate::commands::one_line(text)
        ))),
    }
}

/// One condition from the start of `text`, and what follows it.
fn condition(text: &str) -> Result<(Condition, &str), CommandError> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, '=' | '!' | '<' | '>'))
        .unwrap_or(text.len());
    let path = &text[..end];
    if path.is_empty() {
        return Err(bad("expected a field name after 'where' or 'and'"));
    }
    if path.split('.').any(str::is_empty) {
        return Err(bad(format!(
            "the field path '{}' has an empty part",
            crate::commands::one_line(path)
        )));
    }
    let rest = text[end..].trim_start();
    let (op, rest) = operator(rest)?;
    if op == Op::Exists {
        let condition = Condition {
            path: path.to_string(),
            op,
            value: Bson::Null,
        };
        return Ok((condition, rest));
    }
    let (value, rest) = value(rest, op)?;
    let condition = Condition {
        path: path.to_string(),
        op,
        value,
    };
    Ok((condition, rest))
}

fn operator(text: &str) -> Result<(Op, &str), CommandError> {
    for (symbol, op) in [
        ("!=", Op::Ne),
        ("<=", Op::Le),
        (">=", Op::Ge),
        ("=", Op::Eq),
        ("<", Op::Lt),
        (">", Op::Gt),
    ] {
        if let Some(rest) = text.strip_prefix(symbol) {
            return Ok((op, rest));
        }
    }
    match first_word(text) {
        Some(word) if word.eq_ignore_ascii_case("exists") => Ok((Op::Exists, &text[word.len()..])),
        Some(word) if word.eq_ignore_ascii_case("prefix") => Ok((Op::Prefix, &text[word.len()..])),
        Some(word) => Err(bad(format!(
            "unknown operator '{}'; use = != < <= > >= exists prefix",
            crate::commands::one_line(word)
        ))),
        None => Err(bad(
            "expected an operator (= != < <= > >= exists prefix) after the field",
        )),
    }
}

/// The JSON value at the start of `text`, read as the CLI reads one in a
/// document, and what follows it.
fn value(text: &str, op: Op) -> Result<(Bson, &str), CommandError> {
    let text = text.trim_start();
    if text.is_empty() {
        return Err(bad("expected a value after the operator"));
    }
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    let json = match values.next() {
        Some(Ok(json)) => json,
        Some(Err(e)) => {
            let word = first_word(text).unwrap_or(text);
            let hint = if word.starts_with(|c: char| c.is_alphabetic()) {
                "; write a string in quotes"
            } else {
                ""
            };
            return Err(bad(format!(
                "'{}' is not a JSON value ({e}){hint}",
                crate::commands::one_line(word)
            )));
        }
        None => return Err(bad("expected a value after the operator")),
    };
    let end = values.byte_offset();
    if let Some(n) = out_of_range_integer(&text[..end]) {
        return Err(bad(format!(
            "the integer {n} does not fit in a 64-bit signed integer"
        )));
    }
    let value = Bson::try_from(json).map_err(|e| bad(format!("invalid value: {e}")))?;
    match op {
        Op::Prefix if !matches!(value, Bson::String(_)) => {
            return Err(bad("'prefix' takes a string"));
        }
        Op::Lt | Op::Le | Op::Gt | Op::Ge if !is_ordered(&value) => {
            return Err(bad(
                "< <= > >= compare a number, a string, a boolean, a date or an ObjectId",
            ));
        }
        _ => {}
    }
    Ok((value, &text[end..]))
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
    fn matches(&self, doc: &Document) -> bool {
        let found = lookup(doc, &self.path);
        match self.op {
            Op::Exists => found.is_some(),
            // `!=` is the opposite of `=`: a missing field is not equal to anything.
            Op::Ne => !found.is_some_and(|v| equal(v, &self.value)),
            Op::Eq => found.is_some_and(|v| equal(v, &self.value)),
            Op::Prefix => match (found, &self.value) {
                (Some(Bson::String(s)), Bson::String(p)) => s.starts_with(p.as_str()),
                _ => false,
            },
            Op::Lt => ordering(found, &self.value).is_some_and(Ordering::is_lt),
            Op::Le => ordering(found, &self.value).is_some_and(Ordering::is_le),
            Op::Gt => ordering(found, &self.value).is_some_and(Ordering::is_gt),
            Op::Ge => ordering(found, &self.value).is_some_and(Ordering::is_ge),
        }
    }
}

/// The value at a dotted path: a part names a field of a document, or a
/// position (`tags.0`) in an array.
fn lookup<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let mut parts = path.split('.');
    let mut current = doc.get(parts.next()?)?;
    for part in parts {
        current = match current {
            Bson::Document(inner) => inner.get(part)?,
            Bson::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn equal(a: &Bson, b: &Bson) -> bool {
    match (number(a), number(b)) {
        (Some(x), Some(y)) => compare_numbers(x, y) == Some(Ordering::Equal),
        (None, None) => a == b,
        _ => false,
    }
}

/// How the field compares with the value, if the two types can be ordered.
fn ordering(field: Option<&Bson>, value: &Bson) -> Option<Ordering> {
    let field = field?;
    if let (Some(x), Some(y)) = (number(field), number(value)) {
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

#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Float(f64),
}

fn number(value: &Bson) -> Option<Number> {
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
    use bson::doc;

    fn q(text: &str) -> Query {
        Query::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn clauses_are_split_off_the_arguments() {
        assert_eq!(split_clauses("user- where a = 1"), ("user-", "where a = 1"));
        assert_eq!(split_clauses("* limit 5"), ("*", "limit 5"));
        assert_eq!(split_clauses("where a = 1"), ("", "where a = 1"));
        assert_eq!(split_clauses("WHERE a = 1"), ("", "WHERE a = 1"));
        // A word that stands alone is an id or a prefix, as before.
        assert_eq!(split_clauses("where"), ("where", ""));
        assert_eq!(split_clauses("limit"), ("limit", ""));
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
        assert!(q("limit 3").limit == Some(3));
        let query = q(
            r#"where age >= 30 and name = "Al ice" and tags.0 prefix "x" and a.b exists limit 10"#,
        );
        assert_eq!(query.conditions.len(), 4);
        assert_eq!(query.limit, Some(10));
        assert_eq!(query.conditions[1].value, Bson::String("Al ice".into()));
        // The operator may touch the field and the value.
        assert_eq!(q("where age>=30").conditions[0].op, Op::Ge);
        assert_eq!(q("where a!=1").conditions[0].op, Op::Ne);
        assert_eq!(q("where a<-1").conditions[0].value, Bson::Int32(-1));
        // Values as the CLI reads them in a document.
        assert_eq!(q("where a = 5").conditions[0].value, Bson::Int32(5));
        assert_eq!(
            q("where a = 5000000000").conditions[0].value,
            Bson::Int64(5_000_000_000)
        );
        assert_eq!(q("where a = 1.5").conditions[0].value, Bson::Double(1.5));
        assert_eq!(q("where a = null").conditions[0].value, Bson::Null);
        assert_eq!(
            q(r#"where a = [1, "x y"]"#).conditions[0]
                .value
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(matches!(
            q(r#"where a = {"$oid": "507f1f77bcf86cd799439011"}"#).conditions[0].value,
            Bson::ObjectId(_)
        ));
        assert_eq!(q("WHERE a EXISTS AND b = 1 LIMIT 2").limit, Some(2));
    }

    #[test]
    fn bad_clauses_say_what_is_wrong() {
        let err = |text: &str| Query::parse(text).unwrap_err().to_string();
        assert!(err("where").contains("field name"));
        assert!(err("where a").contains("operator"));
        assert!(err("where a ~ 1").contains("unknown operator '~'"));
        assert!(err("where a =").contains("value"));
        assert!(err("where a = Alice").contains("in quotes"));
        assert!(err("where a = 1 or b = 2").contains("found 'or'"));
        assert!(err("where a = 1 and").contains("field name"));
        assert!(err("where a..b = 1").contains("empty part"));
        assert!(err("where a prefix 5").contains("takes a string"));
        assert!(err("where a < null").contains("compare a number"));
        assert!(err("where a < [1]").contains("compare a number"));
        assert!(err("where a = 123456789012345678901234567890").contains("does not fit"));
        assert!(err("limit").contains("at least 1"));
        assert!(err("limit 0").contains("at least 1"));
        assert!(err("limit x").contains("at least 1"));
        assert!(err("limit -1").contains("at least 1"));
        assert!(err("limit 3 extra").contains("at least 1"));
        assert!(err("where a = 1 limit").contains("at least 1"));
    }

    fn hits(text: &str, doc: &Document) -> bool {
        q(text).matches(doc)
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
        // Far outside the range of an i64.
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
        // Equality across types is false, so inequality is true.
        assert!(!hits("where s = 10", &doc));
        assert!(hits("where s != 10", &doc));
        assert!(!hits("where n = \"10\"", &doc));
        assert!(!hits("where b = 1", &doc));
        // Missing fields match no order and no equality, and are not equal.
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
        // Byte order, as ids are ordered: upper case before lower case.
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
        // The date is not the number of its milliseconds.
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
        assert!(!hits(r#"where tags.2 exists"#, &doc));
        assert!(!hits(r#"where tags.x exists"#, &doc));
        assert!(hits(r#"where items.0.sku prefix "x""#, &doc));
        // An array is not searched: `tags = "a"` does not look inside it.
        assert!(!hits(r#"where tags = "a""#, &doc));
        assert!(hits(r#"where tags = ["a", "b"]"#, &doc));
        assert!(hits(r#"where address.geo = {"lat": 40}"#, &doc));
        // Structural equality: the number types inside must agree.
        assert!(!hits(r#"where address.geo = {"lat": 40.0}"#, &doc));
        assert!(hits(r#"where address.geo.lat = 40.0"#, &doc));
        assert!(hits("where n = 3 and n != 4 and n >= 3", &doc));
        assert!(!hits("where n = 3 and n != 3", &doc));
    }
}
