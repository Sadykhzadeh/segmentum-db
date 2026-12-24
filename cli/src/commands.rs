use segmentum::{
    Database, DbError, IndexSpec, MAX_BATCH_BYTES, MAX_DOCUMENT_SIZE, MAX_ID_LENGTH, ProblemKind,
    SnapshotStatus, VerifyReport, WriteBatch,
};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use tabled::{Table, Tabled, settings::Style};

use crate::filter::{
    Groups, IdRange, IndexChoice, Query, SortKey, ValueRange, parse_by, same_value, split_clauses,
};

/// Why a command line was not carried out. New kinds of failure may be added
/// in a minor release.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandError {
    /// The line starts with a word that is not a command.
    Unknown(String),
    /// The command lacks an argument it needs; this is how it is written.
    Usage(&'static str),
    /// The document is not valid JSON for a document; the parser says why and
    /// where.
    Json(serde_json::Error),
    /// An id or a prefix written in quotes is not a JSON string; the parser
    /// says why and where.
    Quoted(serde_json::Error),
    /// A whole number in the JSON does not fit in a 64-bit signed integer, and
    /// would have been stored as a rounded double.
    Integer(String),
    /// The database refused the command.
    Db(DbError),
    /// An import failed after `imported` documents had been committed: a
    /// commit failed (a failure of the disk, say: every document was checked
    /// first), or the file changed between the check and the import.
    ImportStopped {
        imported: usize,
        error: Box<CommandError>,
    },
    /// The file an export would write exists already.
    Exists(String),
    /// Line `line` of a file being imported is not a document; nothing was
    /// imported.
    Import { line: usize, reason: String },
    /// Line `line` of a file being imported is a JSON object but not a document
    /// the database takes (its `_id`, its size); nothing was imported.
    Rejected { line: usize, reason: String },
    /// A file named in the command could not be read or written.
    File { path: String, error: std::io::Error },
    /// The `where` or `limit` clause of a command is not valid; this is why.
    Condition(String),
    /// An index could not be created; this is why, in words.
    Index(String),
    /// A `delete where` or `update merge` matches more documents than one
    /// commit takes; nothing was changed.
    TooMany(String),
    /// `verify` found the log sound and an index snapshot beside it that
    /// `open` would use and that is not the state of the log; this is where
    /// they differ.
    Snapshot(String),
}

/// What an error says, with control characters in it (an id, a path, a word of
/// the line) written as escapes, so that a terminal never acts on them.
impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&one_line(&Plain(self).to_string()))
    }
}

struct Plain<'a>(&'a CommandError);

impl std::fmt::Display for Plain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            CommandError::Unknown(command) => match closest_command(command) {
                Some(near) => write!(
                    f,
                    "Unknown command '{command}'; did you mean '{near}'? Type 'help' for the list"
                ),
                None => write!(f, "Unknown command '{command}'; type 'help' for the list"),
            },
            CommandError::Usage(usage) => write!(f, "Usage: {usage}"),
            CommandError::Json(e) => write!(f, "Invalid document: {e}"),
            CommandError::Quoted(e) => write!(f, "Invalid quoted argument: {e}"),
            CommandError::Integer(n) => write!(
                f,
                "Invalid document: the integer {n} does not fit in a 64-bit signed integer"
            ),
            CommandError::Db(e) => e.fmt(f),
            CommandError::ImportStopped { imported, error } => write!(
                f,
                "{error}; the import stopped after {} had been stored",
                documents(*imported)
            ),
            CommandError::Exists(path) => {
                write!(
                    f,
                    "{path} exists; export writes a new file and never replaces one"
                )
            }
            CommandError::Import { line, reason } => {
                write!(
                    f,
                    "Line {line} is not a document, nothing was imported: {reason}"
                )
            }
            CommandError::Rejected { line, reason } => write!(
                f,
                "Line {line} is a document that cannot be stored, nothing was imported: {reason}"
            ),
            CommandError::File { path, error } => write!(f, "{path}: {error}"),
            CommandError::Condition(reason) => write!(f, "Invalid condition: {reason}"),
            CommandError::Index(reason) => f.write_str(reason),
            CommandError::TooMany(reason) => f.write_str(reason),
            CommandError::Snapshot(reason) => write!(
                f,
                "the index snapshot does not agree with the log, and a database opened with it has the wrong documents: {reason}. Every checksum of the log verified, so nothing is lost: close the database, delete the .index file beside it and open it again, and do not compact before that"
            ),
        }
    }
}

const COMMAND_NAMES: [&str; 22] = [
    "insert",
    "put",
    "update",
    "delete",
    "compact",
    "checkpoint",
    "backup",
    "export",
    "import",
    "index",
    "indexes",
    "explain",
    "select",
    "scan",
    "count",
    "group",
    "csv",
    "distinct",
    "info",
    "verify",
    "help",
    "exit",
];

/// The command that a mistyped word is nearest to, if it is one or two edits
/// away, no other command is as near, and the word is long enough to be a typo
/// and not another word. The words that leave other prompts mean `exit`.
fn closest_command(word: &str) -> Option<&'static str> {
    if matches!(word, "quit" | "q" | "\\q" | ":q") {
        return Some("exit");
    }
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut diagonal = row[0];
            row[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let up = row[j + 1];
                row[j + 1] = (diagonal + usize::from(ca != *cb))
                    .min(row[j] + 1)
                    .min(up + 1);
                diagonal = up;
            }
        }
        row[b.len()]
    }
    if word.chars().count() < 4 {
        return None;
    }
    let edits = COMMAND_NAMES.map(|command| (distance(word, command), command));
    let nearest = edits.iter().map(|(n, _)| *n).min().filter(|n| *n <= 2)?;
    let mut near = edits.iter().filter(|(n, _)| *n == nearest);
    let (_, first) = near.next()?;
    near.next().is_none().then_some(*first)
}

impl std::error::Error for CommandError {}

impl From<DbError> for CommandError {
    fn from(e: DbError) -> Self {
        CommandError::Db(e)
    }
}

/// Parses and executes a single command line.
pub fn execute_command(db: &Database, line: &str) -> Result<String, CommandError> {
    let line = line.trim();
    if line.is_empty() {
        return Err(CommandError::Usage(
            "<command> [arguments]; type 'help' for the list",
        ));
    }

    let (cmd, rest) = match line.split_once(char::is_whitespace) {
        Some((c, r)) => (c.to_lowercase(), r.trim()),
        None => (line.to_lowercase(), ""),
    };

    // A command that writes is refused before its arguments are read.
    if db.is_read_only()
        && (matches!(
            cmd.as_str(),
            "insert" | "put" | "update" | "delete" | "compact" | "checkpoint" | "import"
        ) || (cmd == "index"
            && rest.split_whitespace().next().is_some_and(|sub| {
                sub.eq_ignore_ascii_case("create") || sub.eq_ignore_ascii_case("drop")
            })))
    {
        return Err(DbError::ReadOnly.into());
    }

    match cmd.as_str() {
        "insert" => handle_insert(db, rest),
        "put" => handle_put(db, rest),
        "update" => handle_update(db, rest),
        "delete" => handle_delete(db, rest),
        "compact" => {
            no_arguments(rest, "compact")?;
            handle_compact(db)
        }
        "checkpoint" => {
            no_arguments(rest, "checkpoint")?;
            db.checkpoint()?;
            Ok("Index snapshot written; the next open reads no frames before it.".to_string())
        }
        "backup" => handle_backup(db, rest),
        "export" => handle_export(db, rest),
        "import" => handle_import(db, rest),
        "index" => handle_index(db, rest),
        "indexes" => {
            no_arguments(rest, "indexes")?;
            handle_indexes(db)
        }
        "explain" => handle_explain(db, rest),
        "select" => handle_select(db, rest),
        "scan" => handle_scan(db, rest),
        "count" => handle_count(db, rest),
        "csv" => handle_csv(db, rest),
        "group" => handle_group(db, rest, true),
        "distinct" => handle_group(db, rest, false),
        "info" => {
            no_arguments(rest, "info")?;
            handle_info(db)
        }
        "verify" => {
            no_arguments(rest, "verify")?;
            handle_verify(db)
        }
        "help" => handle_help(rest),
        // The prompt and a script take a lone `exit` before it gets here.
        "exit" => Err(CommandError::Usage("exit")),
        _ => Err(CommandError::Unknown(cmd.clone())),
    }
}

/// `index create <name> on <field> [unique]` and `index drop <name>`.
fn handle_index(db: &Database, args: &str) -> Result<String, CommandError> {
    const USAGE: &str = "index create <name> on <field> [unique] | index drop <name>";
    let words = index_words(args)?;
    let words: Vec<&str> = words.iter().map(|w| &**w).collect();
    match words.as_slice() {
        [sub, name, on, field, rest @ ..]
            if sub.eq_ignore_ascii_case("create")
                && on.eq_ignore_ascii_case("on")
                && (rest.is_empty()
                    || (rest.len() == 1 && rest[0].eq_ignore_ascii_case("unique"))) =>
        {
            let mut spec = IndexSpec::field(*field);
            let unique = !rest.is_empty();
            if unique {
                spec = spec.unique();
            }
            match db.create_index(name, spec) {
                Ok(()) => {}
                Err(DbError::UniqueViolation { index, id }) => {
                    return Err(CommandError::Index(unique_clash(db, &index, field, &id)));
                }
                Err(e) => return Err(e.into()),
            }
            let entries = db
                .indexes()
                .into_iter()
                .find(|i| i.name == *name)
                .map_or(0, |i| i.entries);
            Ok(format!(
                "Index '{}' created on {}{}: {} in it",
                one_line(name),
                one_line(field),
                if unique { " (unique)" } else { "" },
                documents(entries)
            ))
        }
        [sub, name] if sub.eq_ignore_ascii_case("drop") => {
            if db.drop_index(name)? {
                Ok(format!("Index '{}' dropped", one_line(name)))
            } else {
                Err(DbError::NoSuchIndex(name.to_string()).into())
            }
        }
        _ => Err(CommandError::Usage(USAGE)),
    }
}

/// The words of an `index` command: split at spaces, except that a word that
/// starts with a quote is a JSON string and ends at its closing quote, for a
/// name or a field that has a space in it.
fn index_words(args: &str) -> Result<Vec<std::borrow::Cow<'_, str>>, CommandError> {
    let mut words = Vec::new();
    let mut rest = args.trim_start();
    while !rest.is_empty() {
        if rest.starts_with('"') {
            let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            let Some(word) = strings.next() else { break };
            words.push(word.map_err(CommandError::Quoted)?.into());
            rest = &rest[strings.byte_offset()..];
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            words.push(rest[..end].into());
            rest = &rest[end..];
        }
        rest = rest.trim_start();
    }
    Ok(words)
}

/// The message for a unique index that cannot be built because two documents
/// have the same value: the library names one of them, and the other is found
/// by reading the documents.
fn unique_clash(db: &Database, index: &str, field: &str, first: &str) -> String {
    let path: Vec<String> = field.split('.').map(str::to_string).collect();
    let second = db.find_raw(first).ok().flatten().and_then(|doc| {
        db.scan_prefix("")
            .raw()
            .filter_map(Result::ok)
            .find(|(id, other)| id != first && same_value(&path, &doc, other))
            .map(|(id, _)| id)
    });
    match second {
        Some(second) => format!(
            "the unique index '{}' cannot be created: documents '{}' and '{}' have the same value in '{}'",
            one_line(index),
            one_line(first),
            one_line(&second),
            one_line(field)
        ),
        None => format!(
            "the unique index '{}' cannot be created: document '{}' shares its value in '{}' with another",
            one_line(index),
            one_line(first),
            one_line(field)
        ),
    }
}

/// The fields of an index as they are shown: all of them for a compound one,
/// and a note for one whose entries are the elements of arrays.
fn index_fields(spec: &IndexSpec) -> String {
    let mut fields = one_line(&spec.paths().join(", "));
    if spec.is_multikey() {
        fields.push_str(" (each element)");
    }
    fields
}

/// `indexes`: the secondary indexes, as a table.
fn handle_indexes(db: &Database) -> Result<String, CommandError> {
    #[derive(Tabled)]
    struct Row {
        name: String,
        field: String,
        unique: &'static str,
        entries: usize,
    }
    let rows: Vec<Row> = db
        .indexes()
        .into_iter()
        .map(|i| Row {
            name: one_line(&i.name),
            field: index_fields(&i.spec),
            unique: if i.spec.is_unique() { "yes" } else { "no" },
            entries: i.entries,
        })
        .collect();
    if rows.is_empty() {
        return Ok("No indexes. Create one with: index create <name> on <field> [unique]".into());
    }
    let count = rows.len();
    let mut table = Table::new(rows);
    table.with(Style::rounded());
    Ok(format!(
        "{table}\n\n{count} {}",
        if count == 1 { "index" } else { "indexes" }
    ))
}

/// A command that takes no argument is not carried out with one: `verify
/// other.sdb` would report on the open database as if it were that file.
fn no_arguments(rest: &str, usage: &'static str) -> Result<(), CommandError> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Usage(usage))
    }
}

/// The document that `text` is, or why it is not one. A whole number that
/// does not fit in an `i64` is refused: it would be read as a double and
/// rounded.
fn parse_document(text: &str) -> Result<bson::Document, CommandError> {
    let doc: bson::Document = serde_json::from_str(text).map_err(CommandError::Json)?;
    if let Some(n) = out_of_range_integer(text) {
        return Err(CommandError::Integer(n.to_string()));
    }
    // A negative whole number is an Int64 to the deserializer above, and a
    // positive one an Int32 if it fits; `import` reads both as an Int32, and
    // so does this, whichever command it is.
    let read_as_value = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|json| bson::Bson::try_from(json).ok());
    match read_as_value {
        Some(bson::Bson::Document(same)) => Ok(same),
        _ => Ok(doc),
    }
}

/// The first whole number in the JSON `text`, outside its strings, that an
/// `i64` cannot hold. Numbers with a fraction or an exponent are doubles by
/// their form and are not looked at.
pub(crate) fn out_of_range_integer(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < bytes.len()
                    && matches!(bytes[i], b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')
                {
                    i += 1;
                }
                let number = &text[start..i];
                if number.bytes().all(|b| b == b'-' || b.is_ascii_digit())
                    && number.parse::<i64>().is_err()
                {
                    return Some(number);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn handle_insert(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("insert <JSON>"));
    }

    let bson_doc = parse_document(args)?;
    let id = db.insert(bson_doc)?;
    Ok(format!("Inserted with id: {}", one_line(&id.to_string())))
}

fn handle_put(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("put <JSON>"));
    }

    let bson_doc = parse_document(args)?;
    let id = db.put(bson_doc)?;
    Ok(format!("Stored with id: {}", one_line(&id.to_string())))
}

const UPDATE_MERGE_USAGE: &str = "update merge <JSON> where <conditions> [limit N]";

/// `merge <JSON>` and the clauses that follow it, when the line is `update
/// merge <JSON> where ...`. Without a `where` after the document the line is
/// an `update` of the id `merge`, as it always was.
fn merge_arguments(args: &str) -> Option<(&str, &str)> {
    let args = args.trim();
    let (word, rest) = args.split_once(char::is_whitespace)?;
    if !word.eq_ignore_ascii_case("merge") {
        return None;
    }
    let json = rest.trim_start();
    if !json.starts_with('{') {
        return None;
    }
    let mut values = serde_json::Deserializer::from_str(json).into_iter::<serde_json::Value>();
    values.next()?.ok()?;
    let end = values.byte_offset();
    let (head, clauses) = split_clauses(&json[end..]);
    (head.is_empty() && !clauses.is_empty()).then(|| (&json[..end], clauses))
}

/// The document and the clauses of an `update merge`, or why it is refused.
fn merge_query(json: &str, clauses: &str) -> Result<(bson::Document, Query), CommandError> {
    let merge = parse_document(json)?;
    let query = Query::parse(clauses)?;
    if merge.is_empty()
        || merge.contains_key("_id")
        || !query.is_filtering()
        || query.shapes_output()
    {
        return Err(CommandError::Usage(UPDATE_MERGE_USAGE));
    }
    Ok((merge, query))
}

/// `update merge <JSON> where <conditions> [limit N]`: the fields of the
/// document are set in every document that `select * where` shows, the other
/// fields stay, in one batch (all or none), and how many there were is said.
fn update_matching(db: &Database, json: &str, clauses: &str) -> Result<String, CommandError> {
    let (merge, query) = merge_query(json, clauses)?;
    let mut batch = WriteBatch::new();
    for item in candidates(db, None, &query)? {
        let (_, raw) = item?;
        if query.matches(&raw) {
            let mut doc = bson::Document::try_from(&raw).map_err(DbError::from)?;
            for (key, value) in &merge {
                doc.insert(key.clone(), value.clone());
            }
            batch.update(doc);
            if query.limit == Some(batch.len()) {
                break;
            }
        }
    }
    let count = batch.len();
    if count == 0 {
        return Ok("No matching documents.".to_string());
    }
    commit_matching(db, batch, count)?;
    Ok(format!("Updated {}", documents(count)))
}

fn handle_update(db: &Database, args: &str) -> Result<String, CommandError> {
    if let Some((json, clauses)) = merge_arguments(args) {
        return update_matching(db, json, clauses);
    }
    let (id, mut doc) = split_id_and_document(args)?;
    let id = id.as_str();

    // Ensure _id matches provided id. The id of a document that was stored
    // without one is printed as hex but stored as an ObjectId, and it stays one.
    let stored_oid = match bson::oid::ObjectId::parse_str(id) {
        Ok(oid) => db
            .find(id)?
            .and_then(|old| old.get_object_id("_id").ok())
            .filter(|stored| *stored == oid),
        Err(_) => None,
    };
    // The id goes first, where `insert` of a document with an `_id` leaves it.
    let mut updated = bson::Document::new();
    match stored_oid {
        Some(oid) => updated.insert("_id", oid),
        None => updated.insert("_id", id),
    };
    doc.remove("_id");
    updated.extend(doc);
    db.update(updated)?;
    Ok(format!("Updated doc {}", one_line(id)))
}

/// Splits `<id> <JSON>` at the first space. An id that contains spaces is
/// written as a JSON string, `update "my doc" {...}`, so that a malformed
/// document is never read as part of the id.
fn split_id_and_document(args: &str) -> Result<(String, bson::Document), CommandError> {
    let usage = CommandError::Usage("update <id> <JSON>");
    let args = args.trim();
    let (id, json) = if args.starts_with('"') {
        let mut strings = serde_json::Deserializer::from_str(args).into_iter::<String>();
        let id = strings.next().ok_or(usage)?.map_err(CommandError::Quoted)?;
        (id, &args[strings.byte_offset()..])
    } else {
        let (id, json) = args.split_once(char::is_whitespace).ok_or(usage)?;
        // Not a document: the id probably has a space, which cut it short.
        if !json.trim_start().starts_with('{') {
            return Err(CommandError::Usage(
                "update <id> <JSON>; an id with spaces is written in quotes: update \"my doc\" {...}",
            ));
        }
        (id.to_string(), json)
    };
    let json = json.trim();
    if json.is_empty() {
        return Err(CommandError::Usage("update <id> <JSON>"));
    }
    let doc = parse_document(json)?;
    Ok((id, doc))
}

/// The id given to `select` and `delete`: the rest of the line, or, if it
/// starts with a quote, the JSON string it is, as `update` takes one. That is
/// how an id that is `*` or has spaces at either end is named.
fn unquote_id(arg: &str) -> Result<std::borrow::Cow<'_, str>, CommandError> {
    if arg.starts_with('"') {
        Ok(serde_json::from_str::<String>(arg)
            .map_err(CommandError::Quoted)?
            .into())
    } else {
        Ok(arg.into())
    }
}

/// The path given to `export`, `import` and `backup`. In quotes it is what is
/// between them, with no escapes, so that `"C:\temp\new.jsonl"` is the path it
/// looks like; a quote inside it makes it a JSON string, as an id is.
fn path_argument<'a>(
    arg: &'a str,
    usage: &'static str,
) -> Result<std::borrow::Cow<'a, str>, CommandError> {
    let path = match arg
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(inside) if !inside.contains('"') => inside.into(),
        _ => unquote_id(arg)?,
    };
    if path.is_empty() {
        return Err(CommandError::Usage(usage));
    }
    Ok(path)
}

const DELETE_WHERE_USAGE: &str = "delete where <conditions> [limit N]";

fn handle_delete(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("delete <id>"));
    }
    // As for `select`, a lone `where` is an id, and a clause that starts the
    // line is a clause.
    let (head, clauses) = split_clauses(args);
    if head.is_empty() && !clauses.is_empty() {
        return delete_matching(db, &delete_query(clauses)?);
    }
    let id = unquote_id(args)?;

    if db.delete(&id)? {
        Ok(format!("Deleted doc {}", one_line(&id)))
    } else {
        Err(DbError::NotFound(id.into_owned()).into())
    }
}

/// Commits the batch of a line that changes every document that matches. A
/// batch has a largest size, and the error says what to do about it.
fn commit_matching(db: &Database, batch: WriteBatch, count: usize) -> Result<(), CommandError> {
    db.commit(batch).map_err(|e| {
        // The error of a batch names the operation that went over.
        let cause = match &e {
            DbError::BatchOperation { source, .. } => &**source,
            other => other,
        };
        let over = match cause {
            DbError::BatchTooManyOperations { max } => Some(format!(
                "{count} documents match, more than the {max} that one commit takes"
            )),
            DbError::BatchTooLarge { max, .. } => Some(format!(
                "the {count} matching documents take more than the {max} bytes that one commit takes"
            )),
            _ => None,
        };
        match over {
            Some(what) => CommandError::TooMany(format!(
                "{what}; nothing was changed. Add 'limit N' to take fewer of them"
            )),
            None => e.into(),
        }
    })
}

/// The clauses of a `delete`. A line without a `where` that parses is refused,
/// never read as "every document".
fn delete_query(clauses: &str) -> Result<Query, CommandError> {
    let query = Query::parse(clauses)?;
    if !query.is_filtering() || query.shapes_output() {
        return Err(CommandError::Usage(DELETE_WHERE_USAGE));
    }
    Ok(query)
}

/// `delete where <conditions> [limit N]`: the documents that `select * where`
/// shows, deleted in one batch (all or none), and how many there were.
fn delete_matching(db: &Database, query: &Query) -> Result<String, CommandError> {
    let mut batch = WriteBatch::new();
    for item in candidates(db, None, query)? {
        let (id, doc) = item?;
        if query.matches(&doc) {
            batch.remove(id);
            if query.limit == Some(batch.len()) {
                break;
            }
        }
    }
    let count = batch.len();
    if count == 0 {
        return Ok("No matching documents.".to_string());
    }
    commit_matching(db, batch, count)?;
    Ok(format!("Deleted {}", documents(count)))
}

fn handle_backup(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("backup <path>"));
    }
    let path = path_argument(args, "backup <path>")?;
    // An I/O error names the destination, as in `export` and `import`.
    let bytes = db.backup(&*path).map_err(|e| match e {
        DbError::Io(error) => CommandError::File {
            path: path.to_string(),
            error,
        },
        e => e.into(),
    })?;
    Ok(format!("Backed up {} bytes to {}", bytes, one_line(&path)))
}

/// `export <path>`: every document, in key order, one per line as canonical
/// extended JSON, which keeps every BSON type (an Int64 stays an Int64, a date
/// a date), so that `import` gives back the same documents. An existing file
/// is never overwritten: `<path>` could be the database itself or one of its
/// own files, and truncating that would destroy it.
/// The path of `export` and what follows it: a path in quotes ends at its
/// closing quote (it has no escapes unless it is a JSON string), an unquoted
/// one at its first space.
fn split_path_clauses(args: &str) -> (&str, &str) {
    if !args.starts_with('"') {
        return split_clauses(args);
    }
    let mut strings = serde_json::Deserializer::from_str(args).into_iter::<String>();
    let end = match strings.next() {
        Some(Ok(_)) => strings.byte_offset(),
        _ => args[1..].find('"').map_or(args.len(), |i| i + 2),
    };
    let rest = args[end..].trim_start();
    let probe = format!("x {rest}");
    let clauses = split_clauses(&probe).1.len();
    if clauses == 0 {
        (args, "")
    } else {
        (args[..end].trim_end(), &args[args.len() - clauses..])
    }
}

fn handle_export(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("export <path>"));
    }
    let (path_text, clauses) = split_path_clauses(args);
    let query = Query::parse(clauses)?;
    if query.shapes_output() {
        return Err(CommandError::Usage(
            "export <path> [where <conditions>] [limit N] (order by and fields are for select and scan)",
        ));
    }
    let path = &*path_argument(path_text, "export <path>")?;
    let io = |error: std::io::Error| CommandError::File {
        path: path.to_string(),
        error,
    };
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => CommandError::Exists(path.to_string()),
            _ => io(e),
        })?;
    let written = (|| -> Result<usize, CommandError> {
        let mut out = std::io::BufWriter::new(file);
        let mut count = 0usize;
        let mut line = Vec::new();
        for item in db.scan_prefix("").raw() {
            let (_, doc) = item?;
            if !query.matches(&doc) {
                continue;
            }
            line.clear();
            if canonical_document(&doc, &mut line).is_none() {
                // Whatever the direct writer does not take is written, or
                // refused, as the document tree does.
                line.clear();
                let doc = bson::Document::try_from(&doc).map_err(DbError::from)?;
                let json = bson::Bson::Document(doc).into_canonical_extjson();
                serde_json::to_writer(&mut line, &json).map_err(|e| io(e.into()))?;
            }
            line.push(b'\n');
            out.write_all(&line).map_err(io)?;
            count += 1;
            if query.limit == Some(count) {
                break;
            }
        }
        out.into_inner()
            .map_err(|e| io(e.into_error()))?
            .sync_all()
            .map_err(io)?;
        Ok(count)
    })();
    // The file was created by this call: a part of an export is not left
    // behind to be taken for one, or to make the next try fail as existing.
    let count = written.inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })?;
    Ok(format!(
        "Exported {} to {}",
        documents(count),
        one_line(path)
    ))
}

/// The canonical extended JSON of a stored document, written without
/// decoding it into a tree, byte for byte as `Bson::into_canonical_extjson`
/// and `serde_json` write it. `None` if the bytes cannot be read; a value of a
/// kind that is not written here (binary, regular expressions, ...) is
/// converted one at a time.
fn canonical_document(doc: &bson::raw::RawDocument, out: &mut Vec<u8>) -> Option<()> {
    out.push(b'{');
    for (i, item) in doc.iter().enumerate() {
        let (key, value) = item.ok()?;
        if i > 0 {
            out.push(b',');
        }
        serde_json::to_writer(&mut *out, key.as_str()).ok()?;
        out.push(b':');
        canonical_value(value, out)?;
    }
    out.push(b'}');
    Some(())
}

fn canonical_value(value: bson::raw::RawBsonRef<'_>, out: &mut Vec<u8>) -> Option<()> {
    use bson::raw::RawBsonRef;
    match value {
        RawBsonRef::Document(doc) => canonical_document(doc, out),
        RawBsonRef::Array(items) => {
            out.push(b'[');
            for (i, item) in items.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                canonical_value(item.ok()?, out)?;
            }
            out.push(b']');
            Some(())
        }
        RawBsonRef::String(s) => serde_json::to_writer(&mut *out, s).ok(),
        RawBsonRef::Int32(n) => write!(out, "{{\"$numberInt\":\"{n}\"}}").ok(),
        RawBsonRef::Int64(n) => write!(out, "{{\"$numberLong\":\"{n}\"}}").ok(),
        RawBsonRef::Double(f) if f.is_normal() => {
            let fraction = if f.fract() == 0.0 { ".0" } else { "" };
            write!(out, "{{\"$numberDouble\":\"{f}{fraction}\"}}").ok()
        }
        RawBsonRef::Double(f) if f == 0.0 => {
            let zero = if f.is_sign_negative() { "-0.0" } else { "0.0" };
            write!(out, "{{\"$numberDouble\":\"{zero}\"}}").ok()
        }
        RawBsonRef::Boolean(b) => {
            out.extend_from_slice(if b { &b"true"[..] } else { &b"false"[..] });
            Some(())
        }
        RawBsonRef::Null => {
            out.extend_from_slice(b"null");
            Some(())
        }
        RawBsonRef::DateTime(d) => write!(
            out,
            "{{\"$date\":{{\"$numberLong\":\"{}\"}}}}",
            d.timestamp_millis()
        )
        .ok(),
        RawBsonRef::ObjectId(id) => write!(out, "{{\"$oid\":\"{}\"}}", id.to_hex()).ok(),
        other => {
            let json = bson::Bson::try_from(other).ok()?.into_canonical_extjson();
            serde_json::to_writer(&mut *out, &json).ok()
        }
    }
}

/// Documents an import commits together, at most; a batch is also kept under
/// the library's limit on the bytes of one commit.
const IMPORT_BATCH: usize = 1000;

/// `import <path>`: documents from a file of one JSON document per line, as
/// `export` writes it (extended JSON, canonical or relaxed, or plain JSON).
/// A document with an `_id` replaces the one stored under it; one without
/// gets a new ObjectId. The whole file is read and every document checked
/// (that it is an object, its `_id`, its size) before anything is written,
/// so a bad line imports nothing.
fn handle_import(db: &Database, args: &str) -> Result<String, CommandError> {
    if args.is_empty() {
        return Err(CommandError::Usage("import <path>"));
    }
    let path = &*path_argument(args, "import <path>")?;
    let io = |error: std::io::Error| CommandError::File {
        path: path.to_string(),
        error,
    };
    // The lines of the file, CRLF or LF, without the byte order mark that a
    // file saved on Windows starts with, which is not JSON. A UTF-8 file is
    // read as it goes; a UTF-16 one (Windows PowerShell 5.1's `>` and
    // `Out-File`) is decoded whole first.
    let read = || -> Result<Lines, CommandError> {
        let file = std::fs::File::open(path).map_err(io)?;
        // The file is read twice, to check it and to store it: a pipe or a
        // device would be empty the second time and the import would report
        // a success. (A directory fails on its first read, saying what it is.)
        let kind = file.metadata().map_err(io)?.file_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(io(std::io::Error::other(
                "not a regular file; import reads the file twice, so it cannot take a pipe or a device",
            )));
        }
        let mut file = std::io::BufReader::new(file);
        let start = file.fill_buf().map_err(io)?;
        if crate::text::is_utf16(start) {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(io)?;
            let text = crate::text::decode(bytes).map_err(io)?;
            let lines: Vec<String> = text.lines().map(str::to_string).collect();
            return Ok(Box::new(lines.into_iter().map(Ok)));
        }
        Ok(Box::new(file.lines().enumerate().map(|(i, line)| {
            line.map(|line| match line.strip_prefix('\u{feff}') {
                Some(rest) if i == 0 => rest.to_string(),
                _ => line,
            })
        })))
    };
    import_lines(db, path, &read)
}

/// The lines of an import file.
type Lines = Box<dyn Iterator<Item = std::io::Result<String>>>;

/// Checks every line `read` gives, then stores them. `read` is called twice,
/// and a file that is not the same the second time is an error.
fn import_lines(
    db: &Database,
    path: &str,
    read: &dyn Fn() -> Result<Lines, CommandError>,
) -> Result<String, CommandError> {
    let io = |error: std::io::Error| CommandError::File {
        path: path.to_string(),
        error,
    };
    // Bytes that are not UTF-8 are the fault of their line, as bad JSON is.
    let text_of = |i: usize, line: std::io::Result<String>| {
        line.map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => CommandError::Import {
                line: i + 1,
                reason: e.to_string(),
            },
            _ => io(e),
        })
    };
    let mut checked = 0usize;
    for (i, line) in read()?.enumerate() {
        let line = text_of(i, line)?;
        if !line.trim().is_empty() {
            check_document(&parse_line(&line, i + 1)?, i + 1)?;
            checked += 1;
        }
    }
    // From here on documents are committed, so an error says how many.
    let mut count = 0usize;
    let stopped = |count: usize, error: CommandError| {
        // A line that passed the check and fails now was changed meanwhile
        // (a file still being written, say).
        let error = match error {
            CommandError::Import { line, reason } | CommandError::Rejected { line, reason } => {
                io(std::io::Error::other(format!(
                    "line {line} changed after the file was checked: {reason}"
                )))
            }
            error => error,
        };
        CommandError::ImportStopped {
            imported: count,
            error: Box::new(error),
        }
    };
    let mut batch = WriteBatch::new();
    let mut bytes = 0usize;
    let mut seen = 0usize;
    let mut lines = read().map_err(|e| stopped(0, e))?.enumerate();
    loop {
        let next = lines.next().map(|(i, line)| -> Result<_, CommandError> {
            let line = text_of(i, line)?;
            if line.trim().is_empty() {
                return Ok(None);
            }
            let doc = parse_line(&line, i + 1)?;
            let op = check_document(&doc, i + 1)?;
            Ok(Some((doc, op)))
        });
        let Some(next) = next else { break };
        let Some((doc, op)) = next.map_err(|e| stopped(count, e))? else {
            continue;
        };
        seen += 1;
        if !batch.is_empty() && (batch.len() == IMPORT_BATCH || bytes + op > MAX_BATCH_BYTES) {
            let n = batch.len();
            db.commit(std::mem::take(&mut batch))
                .map_err(|e| stopped(count, e.into()))?;
            count += n;
            bytes = 0;
        }
        bytes += op;
        let added = if doc.contains_key("_id") {
            batch.put(doc)
        } else {
            batch.insert(doc)
        };
        added.map_err(|e| stopped(count, e.into()))?;
    }
    // A file cut short or added to between the two reads: what is still in
    // the last batch is not stored.
    if seen != checked {
        return Err(stopped(
            count,
            io(std::io::Error::other(format!(
                "the file changed after it was checked: it had {} and now has {seen}",
                documents(checked)
            ))),
        ));
    }
    if !batch.is_empty() {
        let n = batch.len();
        db.commit(batch).map_err(|e| stopped(count, e.into()))?;
        count += n;
    }
    Ok(format!(
        "Imported {} from {}",
        documents(count),
        one_line(path)
    ))
}

/// Checks a document of an import file as a commit would, and returns the
/// bytes its operation takes in a commit, at most.
fn check_document(doc: &bson::Document, number: usize) -> Result<usize, CommandError> {
    let fail = |reason: String| CommandError::Rejected {
        line: number,
        reason,
    };
    // A document without an `_id` gets an ObjectId: 17 more bytes, and an id
    // of 24 characters.
    let (id_len, extra) = if let Some(id) = doc.get("_id") {
        // A string or an ObjectId is measured where it is; any other type is
        // refused by the batch, which words the error.
        let id_len = match id {
            bson::Bson::String(s) => s.len(),
            bson::Bson::ObjectId(_) => 24,
            _ => {
                let error = WriteBatch::new().put(doc.clone()).map(|id| id.len());
                error.map_err(|e| fail(e.to_string()))?
            }
        };
        if id_len == 0 {
            return Err(fail(DbError::EmptyId.to_string()));
        }
        if id_len > MAX_ID_LENGTH {
            return Err(fail(format!(
                "the _id is {id_len} bytes long, more than the {MAX_ID_LENGTH} allowed"
            )));
        }
        (id_len, 0)
    } else {
        (24, 17)
    };
    let size = doc.to_vec().map_err(|e| fail(e.to_string()))?.len() + extra;
    if size > MAX_DOCUMENT_SIZE as usize {
        return Err(fail(format!(
            "the document is {size} bytes, more than the {MAX_DOCUMENT_SIZE} allowed"
        )));
    }
    // Kind, key length, document length and checksum, as the file format has them.
    Ok(11 + id_len + size)
}

/// A JSON value read into BSON as `Bson::try_from(serde_json::Value)` reads
/// one that has no extended JSON in it: an integer is an Int32 if it fits,
/// else an Int64, any other number a Double.
struct PlainJson(bson::Bson);

impl<'de> serde::Deserialize<'de> for PlainJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = PlainJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<PlainJson, E> {
                Ok(PlainJson(bson::Bson::Boolean(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<PlainJson, E> {
                Ok(PlainJson(match i32::try_from(v) {
                    Ok(n) => bson::Bson::Int32(n),
                    Err(_) => bson::Bson::Int64(v),
                }))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<PlainJson, E> {
                match i64::try_from(v) {
                    Ok(n) => self.visit_i64(n),
                    Err(_) => Ok(PlainJson(bson::Bson::Double(v as f64))),
                }
            }

            fn visit_f64<E>(self, v: f64) -> Result<PlainJson, E> {
                Ok(PlainJson(bson::Bson::Double(v)))
            }

            fn visit_str<E>(self, v: &str) -> Result<PlainJson, E> {
                Ok(PlainJson(bson::Bson::String(v.to_string())))
            }

            fn visit_string<E>(self, v: String) -> Result<PlainJson, E> {
                Ok(PlainJson(bson::Bson::String(v)))
            }

            fn visit_unit<E>(self) -> Result<PlainJson, E> {
                Ok(PlainJson(bson::Bson::Null))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<PlainJson, A::Error> {
                let mut items = Vec::new();
                while let Some(PlainJson(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(PlainJson(bson::Bson::Array(items)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<PlainJson, A::Error> {
                let mut doc = bson::Document::new();
                while let Some((key, PlainJson(value))) = map.next_entry::<String, PlainJson>()? {
                    doc.insert(key, value);
                }
                Ok(PlainJson(bson::Bson::Document(doc)))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

/// One line of an import file as a document.
fn parse_line(line: &str, number: usize) -> Result<bson::Document, CommandError> {
    let fail = |reason: String| CommandError::Import {
        line: number,
        reason,
    };
    // Extended JSON is an object with a key that starts with `$`. A line
    // without one is read straight into BSON; any other, one with the sign
    // written as an escape included, through the tree `Bson::try_from` takes.
    let parsed = if line.contains('$') || line.contains("\\u0024") {
        serde_json::from_str::<serde_json::Value>(line).map(Err)
    } else {
        serde_json::from_str::<PlainJson>(line).map(|PlainJson(value)| Ok(value))
    }
    .map_err(|e| fail(e.to_string()))?;
    // `Bson::try_from` would store an integer outside `i64` as a double,
    // rounded; `put` refuses it, and so does import.
    if let Some(n) = out_of_range_integer(line) {
        return Err(fail(format!(
            "the integer {n} does not fit in a 64-bit signed integer"
        )));
    }
    let value = match parsed {
        Ok(value) => value,
        Err(json) => bson::Bson::try_from(json).map_err(|e| fail(e.to_string()))?,
    };
    match value {
        bson::Bson::Document(doc) => Ok(doc),
        other => Err(fail(format!(
            "a JSON object was expected, found {:?}",
            other.element_type()
        ))),
    }
}

fn handle_compact(db: &Database) -> Result<String, CommandError> {
    db.compact()?;
    Ok("Compaction successful.".to_string())
}

/// The last instant, in milliseconds, that an RFC 3339 string names (the end
/// of the year 9999).
const LAST_RFC3339_MILLIS: i64 = 253_402_300_799_999;

/// Relaxed extended JSON of a value. A date after the year 9999 is not given
/// as a string, which could only say 9999-12-31T23:59:59.999999999Z, but in
/// canonical form, the way a date before 1970 is.
fn relaxed_json(value: bson::Bson) -> serde_json::Value {
    use bson::Bson;
    use serde_json::Value;
    match value {
        Bson::DateTime(date) if date.timestamp_millis() > LAST_RFC3339_MILLIS => {
            Bson::DateTime(date).into_canonical_extjson()
        }
        Bson::Document(doc) => Value::Object(
            doc.into_iter()
                .map(|(key, value)| (key, relaxed_json(value)))
                .collect(),
        ),
        Bson::Array(items) => Value::Array(items.into_iter().map(relaxed_json).collect()),
        Bson::JavaScriptCodeWithScope(with_scope) => {
            let mut fields = serde_json::Map::new();
            fields.insert("$code".into(), Value::String(with_scope.code));
            fields.insert(
                "$scope".into(),
                relaxed_json(Bson::Document(with_scope.scope)),
            );
            Value::Object(fields)
        }
        other => other.into_relaxed_extjson(),
    }
}

const SELECT_CLAUSES_USAGE: &str = "select [*] [where <conditions>] [order by <field> [desc]] [fields <fields>] [limit N]; only fields goes with an id (quote an id that contains the words)";
const COUNT_CLAUSES_USAGE: &str =
    "count [<prefix>] [where <conditions>] [limit N] (order by and fields are for select and scan)";

fn handle_select(db: &Database, args: &str) -> Result<String, CommandError> {
    const DEFAULT_LIMIT: usize = 50;

    let args = args.trim();

    // With a `where` or a `limit`, the listing of the matching documents.
    let (head, clauses) = split_clauses(args);
    if !clauses.is_empty() {
        let query = Query::parse(clauses)?;
        let show_all = match head {
            "" => false,
            "*" => true,
            // One document, with `fields` to pick what is shown of it.
            id if !query.restricts() => {
                let id = unquote_id(id)?;
                let doc = db
                    .find_raw(&id)?
                    .ok_or_else(|| DbError::NotFound(id.to_string()))?;
                return Ok(relaxed_json(bson::Bson::Document(query.render(&doc)?)).to_string());
            }
            _ => {
                return Err(CommandError::Usage(SELECT_CLAUSES_USAGE));
            }
        };
        return list_matching(db, None, show_all, &query);
    }

    // Case 1: select <id> - show one document as relaxed extended JSON, which
    // is JSON that `put` and `insert` take back.
    if !args.is_empty() && args != "*" {
        let id = unquote_id(args)?;
        match db.find(&id)? {
            Some(doc) => return Ok(relaxed_json(bson::Bson::Document(doc)).to_string()),
            None => return Err(DbError::NotFound(id.into_owned()).into()),
        }
    }

    // Case 2: select or select * - show all documents in table. Only the
    // documents that are shown are read.
    let scan = db.scan_prefix("");
    let total_docs = scan.len();
    if total_docs == 0 {
        return Ok("No documents in database.".to_string());
    }

    let show_all = args == "*";
    let limited = !show_all && total_docs > DEFAULT_LIMIT;
    let docs_to_show = scan
        .take(if limited { DEFAULT_LIMIT } else { total_docs })
        .map(|item| item.map(|(_, doc)| doc))
        .collect::<Result<Vec<_>, DbError>>()?;

    let table = render_table(&docs_to_show);
    let mut output = format!("{}\n\n", table);

    if limited {
        output.push_str(&format!(
            "Showing {} of {} documents. Use 'select *' to show all.\n",
            DEFAULT_LIMIT, total_docs
        ));
    } else {
        output.push_str(&format!("Documents: {}", total_docs));
    }

    Ok(output)
}

/// The prefix of `scan` and whether it ends in a star; an empty prefix is a
/// usage error.
fn scan_prefix_argument(args: &str) -> Result<(std::borrow::Cow<'_, str>, bool), CommandError> {
    let usage = CommandError::Usage("scan <prefix> [*]");
    let (prefix, show_all) = if args.starts_with('"') {
        // A quoted prefix keeps the spaces at its ends, or is `*` itself.
        let mut strings = serde_json::Deserializer::from_str(args).into_iter::<String>();
        let prefix = strings.next().ok_or(usage)?.map_err(CommandError::Quoted)?;
        match args[strings.byte_offset()..].trim() {
            "" => (prefix.into(), false),
            "*" => (prefix.into(), true),
            _ => return Err(CommandError::Usage("scan <prefix> [*]")),
        }
    } else {
        match args.strip_suffix('*') {
            Some(rest) if rest.ends_with(char::is_whitespace) => (rest.trim_end().into(), true),
            _ => (std::borrow::Cow::Borrowed(args), false),
        }
    };
    if prefix.is_empty() {
        return Err(CommandError::Usage("scan <prefix> [*]"));
    }
    Ok((prefix, show_all))
}

/// `scan <prefix>`: the documents whose id starts with the prefix, in key
/// order, as a table of the first 50. A trailing ` *` shows all of them. Only
/// the documents that are shown are read.
fn handle_scan(db: &Database, args: &str) -> Result<String, CommandError> {
    const DEFAULT_LIMIT: usize = 50;

    let (args, clauses) = split_clauses(args);
    let (prefix, show_all) = scan_prefix_argument(args)?;
    let prefix: &str = &prefix;
    if !clauses.is_empty() {
        return list_matching(db, Some(prefix), show_all, &Query::parse(clauses)?);
    }

    let total = db.count_prefix(prefix);
    if total == 0 {
        return Ok(format!("No documents with prefix '{}'.", one_line(prefix)));
    }
    let limit = if show_all { total } else { DEFAULT_LIMIT };
    let docs = db
        .scan_prefix(prefix)
        .take(limit)
        .map(|item| item.map(|(_, doc)| doc))
        .collect::<Result<Vec<_>, DbError>>()?;

    let mut output = format!("{}\n\n", render_table(&docs));
    if docs.len() < total {
        // The prefix as `scan` takes it back: quoted if it has spaces at an end
        // or starts with a quote.
        let typed = if prefix.trim() != prefix
            || prefix.starts_with('"')
            || prefix.chars().any(char::is_control)
        {
            serde_json::Value::from(prefix).to_string()
        } else {
            prefix.to_string()
        };
        output.push_str(&format!(
            "Showing {} of {} documents with prefix '{}'. Use 'scan {} *' to show all.\n",
            docs.len(),
            total,
            one_line(prefix),
            typed
        ));
    } else {
        output.push_str(&format!("Documents: {total}"));
    }
    Ok(output)
}

/// "1 document", "2 documents".
fn documents(count: usize) -> String {
    format!(
        "{count} {}",
        if count == 1 { "document" } else { "documents" }
    )
}

/// `count [<prefix>]`: how many documents have an id that starts with the
/// prefix, or how many there are without one.
fn handle_count(db: &Database, args: &str) -> Result<String, CommandError> {
    let (prefix, clauses) = split_clauses(args);
    if !clauses.is_empty() {
        return count_matching(db, prefix, &Query::parse(clauses)?);
    }
    if prefix.is_empty() {
        return Ok(documents(db.count()));
    }
    let prefix = unquote_id(prefix)?;
    Ok(format!(
        "{} with prefix '{}'",
        documents(db.count_prefix(&prefix)),
        one_line(&prefix)
    ))
}

const GROUP_USAGE: &str = "group by <field> [where <conditions>] [limit N]";
const DISTINCT_USAGE: &str = "distinct by <field> [where <conditions>] [limit N]";

const CSV_USAGE: &str = "csv select [*] [clauses] | csv scan <prefix> [*] [clauses] | csv group by <field> [...] | csv distinct by <field> [...]";

/// A CSV cell: quoted when it holds a comma, a quote or a line break.
fn csv_cell(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// The text of a value in a CSV cell: a string as it is, null as nothing, a
/// number or a boolean as JSON writes it (a double that JSON has no number for
/// by its name in extended JSON), anything else as relaxed extended JSON.
fn csv_value(value: &bson::Bson) -> String {
    match value {
        bson::Bson::String(s) => s.clone(),
        bson::Bson::Null => String::new(),
        bson::Bson::Boolean(b) => b.to_string(),
        bson::Bson::Int32(n) => n.to_string(),
        bson::Bson::Int64(n) => n.to_string(),
        bson::Bson::Double(n) if n.is_nan() => "NaN".to_string(),
        bson::Bson::Double(n) if n.is_infinite() => {
            if *n > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
        }
        // Not `Display`, which writes 1e300 as a 1 and 300 zeros.
        bson::Bson::Double(n) => format!("{n:?}"),
        bson::Bson::ObjectId(id) => id.to_hex(),
        other => relaxed_json(other.clone()).to_string(),
    }
}

/// The CSV of a listing. The columns are `_id` and then the fields in the order
/// they are first seen, so a row is written with the columns there are when it
/// comes, and those found after it are empty cells at its end.
struct CsvTable {
    columns: Vec<String>,
    known: std::collections::HashSet<String>,
    rows: String,
    /// Where each row ends in `rows`, and how many columns it has.
    ends: Vec<(usize, usize)>,
}

impl CsvTable {
    fn new() -> CsvTable {
        CsvTable {
            columns: vec!["_id".to_string()],
            known: ["_id".to_string()].into(),
            rows: String::new(),
            ends: Vec::new(),
        }
    }

    fn add(&mut self, doc: &bson::Document) {
        for key in doc.keys() {
            if !self.known.contains(key) {
                self.known.insert(key.clone());
                self.columns.push(key.clone());
            }
        }
        for (i, column) in self.columns.iter().enumerate() {
            if i > 0 {
                self.rows.push(',');
            }
            if let Some(value) = doc.get(column) {
                self.rows.push_str(&csv_cell(&csv_value(value)));
            }
        }
        self.ends.push((self.rows.len(), self.columns.len()));
    }

    fn finish(self) -> String {
        let header: Vec<String> = self.columns.iter().map(|c| csv_cell(c)).collect();
        let mut out = header.join(",");
        let mut start = 0;
        for (end, columns) in self.ends {
            out.push('\n');
            out.push_str(&self.rows[start..end]);
            out.extend(std::iter::repeat_n(',', self.columns.len() - columns));
            start = end;
        }
        out
    }
}

/// `csv select|scan|group|distinct ...`: what the command shows, as CSV with
/// a header line, all of it (the 50 rows of the table do not apply; `limit`
/// does). The columns of a document listing are `_id` and then the fields in
/// the order they are first seen.
fn handle_csv(db: &Database, args: &str) -> Result<String, CommandError> {
    let usage = || CommandError::Usage(CSV_USAGE);
    let (cmd, rest) = args
        .trim()
        .split_once(char::is_whitespace)
        .map_or((args.trim(), ""), |(c, r)| (c, r.trim()));
    match cmd.to_lowercase().as_str() {
        "group" | "distinct" => {
            let counts = cmd.eq_ignore_ascii_case("group");
            let (rows, _, _) =
                group_rows(db, rest, if counts { GROUP_USAGE } else { DISTINCT_USAGE })?;
            let mut lines = vec![if counts { "value,documents" } else { "value" }.to_string()];
            for (value, n) in rows {
                let value = value.map_or_else(String::new, |v| csv_cell(&csv_value(&v)));
                lines.push(if counts {
                    format!("{value},{n}")
                } else if value.is_empty() {
                    // Many readers skip a blank line, and the value with it.
                    "\"\"".to_string()
                } else {
                    value
                });
            }
            Ok(lines.join("\n"))
        }
        which @ ("select" | "scan") => {
            let (head, clauses) = split_clauses(rest);
            let prefix = if which == "select" {
                if !matches!(head, "" | "*") {
                    return Err(usage());
                }
                None
            } else {
                Some(scan_prefix_argument(head)?.0.into_owned())
            };
            let query = Query::parse(clauses)?;
            let mut table = CsvTable::new();
            if !query.is_ordered() {
                let mut left = query.limit.unwrap_or(usize::MAX);
                for item in candidates(db, prefix.as_deref(), &query)? {
                    let (_, doc) = item?;
                    if query.matches(&doc) {
                        table.add(&query.render(&doc)?);
                        left -= 1;
                        if left == 0 {
                            break;
                        }
                    }
                }
            } else if let Some(limit) = query.limit {
                let (rows, _) = first_in_order(db, prefix.as_deref(), &query, limit, Ok)?;
                for doc in rows {
                    table.add(&query.render(&doc)?);
                }
            } else {
                // Every match is held until the last one is found, but only
                // what is shown of it.
                let shown = |doc: bson::RawDocumentBuf| -> Result<_, CommandError> {
                    let shown = query.render(&doc)?;
                    Ok(bson::RawDocumentBuf::try_from(&shown).map_err(DbError::from)?)
                };
                let (rows, _) = first_in_order(db, prefix.as_deref(), &query, usize::MAX, shown)?;
                for doc in rows {
                    table.add(&bson::Document::try_from(&doc).map_err(DbError::from)?);
                }
            }
            Ok(table.finish())
        }
        _ => Err(usage()),
    }
}

type GroupRows = (Vec<(Option<bson::Bson>, usize)>, usize, bool);

/// The values of `group by` or `distinct by` with their counts, as many as
/// the `limit` keeps, how many values there are, and whether there was a
/// `where`. No rows means no document matched.
fn group_rows(db: &Database, args: &str, usage: &'static str) -> Result<GroupRows, CommandError> {
    let (field, query) = parse_by(args, usage)?;
    let mut groups = Groups::new(field);
    for item in candidates(db, None, &query)? {
        let (_, doc) = item?;
        if query.matches(&doc) {
            groups.add(&doc);
        }
    }
    let mut rows = groups.into_rows();
    let found = rows.len();
    rows.truncate(query.limit.unwrap_or(found));
    Ok((rows, found, query.is_filtering()))
}

/// `group by <field> [where ...] [limit N]`: each value the field has among
/// the documents, with how many have it, in the order of `order by`; `distinct
/// by <field> ...` lists the values alone. `limit N` keeps the first N values.
fn handle_group(db: &Database, args: &str, counts: bool) -> Result<String, CommandError> {
    let usage = if counts { GROUP_USAGE } else { DISTINCT_USAGE };
    let (rows, found, filtering) = group_rows(db, args, usage)?;
    if rows.is_empty() {
        let matching = if filtering { "matching " } else { "" };
        return Ok(format!("No {matching}documents."));
    }
    let shown = rows.len();
    let what = if counts { "groups" } else { "distinct values" };
    let footer = if shown < found {
        format!("Showing {shown} of {found} {what}.")
    } else {
        format!(
            "{}: {found}",
            if counts { "Groups" } else { "Distinct values" }
        )
    };
    let rows = rows.into_iter().take(shown).map(|(value, n)| {
        let value = value.map_or_else(|| "(missing)".to_string(), |v| format_bson_value(&v));
        (value, n)
    });
    let table = if counts {
        #[derive(Tabled)]
        struct Row {
            value: String,
            documents: usize,
        }
        let mut table = Table::new(rows.map(|(value, documents)| Row { value, documents }));
        table.with(Style::rounded());
        table.to_string()
    } else {
        #[derive(Tabled)]
        struct Row {
            value: String,
        }
        let mut table = Table::new(rows.map(|(value, _)| Row { value }));
        table.with(Style::rounded());
        table.to_string()
    };
    Ok(format!("{table}\n\n{footer}"))
}

type Source<'a> = Box<dyn Iterator<Item = Result<(String, bson::RawDocumentBuf), DbError>> + 'a>;

/// An index is used only when its range holds at most this share of the
/// documents that would be read without it (1 in 5). Reading a document
/// through an index is a seek, and a range that holds half of them is slower
/// to read than the file from the start, which is read in one sweep.
const INDEX_SHARE: usize = 5;

/// How many documents have an id in the range.
fn count_ids(db: &Database, ids: &IdRange) -> usize {
    if ids.is_all() {
        db.count()
    } else {
        db.range(ids.bounds()).len()
    }
}

/// How many documents are in the range of the index.
fn count_range(db: &Database, choice: &IndexChoice) -> Result<usize, DbError> {
    if choice.fixed.is_empty() {
        db.count_index(&choice.name, choice.bounds.clone())
    } else {
        let bounds = choice.bounds.clone();
        let range = db.scan_index_prefixed(&choice.name, &choice.fixed, bounds)?;
        Ok(range.len())
    }
}

/// The index a `where` on the documents of `ids` can start from, if there is
/// one whose range is small enough to pay: the one with the fewest documents
/// in its range. Gives the index and that number, which is counted in the
/// index: no document is read for it.
fn pick_index(
    db: &Database,
    ids: &IdRange,
    query: &Query,
) -> Result<Option<(IndexChoice, usize)>, DbError> {
    let choices = query.index_choices(&db.indexes());
    if choices.is_empty() {
        return Ok(None);
    }
    let total = count_ids(db, ids);
    let mut best: Option<(IndexChoice, usize)> = None;
    for choice in choices {
        let count = count_range(db, &choice)?;
        if count * INDEX_SHARE <= total && best.as_ref().is_none_or(|(_, least)| count < *least) {
            best = Some((choice, count));
        }
    }
    Ok(best)
}

/// The documents `where` has to look at, in key order: those whose id has the
/// prefix and is in the range that the conditions on `_id` leave. Of the
/// documents in the range of an index only those are read, a few at a time and
/// in key order, so that the result is the one a full scan gives.
fn candidates<'a>(
    db: &'a Database,
    prefix: Option<&str>,
    query: &Query,
) -> Result<Source<'a>, CommandError> {
    let ids = query.id_range(prefix.unwrap_or(""));
    if let Some((choice, _)) = pick_index(db, &ids, query)? {
        let range = db.scan_index_prefixed(&choice.name, &choice.fixed, choice.bounds)?;
        if choice.one_value && ids.is_all() {
            // The documents of one value are in key order in the index.
            return Ok(Box::new(range.raw()));
        }
        let mut found: Vec<(String, u32)> = range
            .ids_and_sizes()
            .filter(|(id, _)| ids.contains(id))
            .collect();
        found.sort_unstable();
        return Ok(Box::new(read_in_groups(db, found)));
    }
    Ok(Box::new(db.range(ids.bounds()).raw()))
}

/// The documents with these ids, whose sizes are given, in this order. They
/// are read in groups, each in the order of the file: one document first, so
/// that a `limit` that is soon reached reads little, and then twice as many
/// each time, up to a number and a size that are cheap to hold.
fn read_in_groups(
    db: &Database,
    ids: Vec<(String, u32)>,
) -> impl Iterator<Item = Result<(String, bson::RawDocumentBuf), DbError>> {
    const MOST: usize = 1024;
    const MOST_BYTES: u64 = 4 * 1024 * 1024;

    let mut ids = ids.into_iter().peekable();
    let mut want = 1;
    let mut read = Vec::new().into_iter();
    std::iter::from_fn(move || {
        loop {
            if let Some(item) = read.next() {
                return Some(Ok(item));
            }
            let mut group = Vec::new();
            let mut bytes = 0;
            while group.len() < want
                && let Some((id, size)) = ids
                    .next_if(|(_, size)| group.is_empty() || bytes + u64::from(*size) <= MOST_BYTES)
            {
                bytes += u64::from(size);
                group.push(id);
            }
            if group.is_empty() {
                return None;
            }
            want = (want * 2).min(MOST);
            match db.get_many_raw(&group) {
                Ok(docs) => {
                    let found: Vec<_> = group
                        .into_iter()
                        .zip(docs)
                        .filter_map(|(id, doc)| Some((id, doc?)))
                        .collect();
                    read = found.into_iter();
                }
                Err(e) => return Some(Err(e)),
            }
        }
    })
}

/// The first word of `args`, in lower case, and what follows it.
fn first_word(args: &str) -> (String, &str) {
    let args = args.trim();
    let (word, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    (word.to_lowercase(), rest.trim())
}

/// `explain <a line with clauses>`: how the line would find its documents.
/// Nothing is read or changed for it. Each command's own checks are made, in
/// its own order, so that `explain` refuses what the command refuses.
fn handle_explain(db: &Database, args: &str) -> Result<String, CommandError> {
    const USAGE: &str = "explain <line>, a select, scan, count, group by, distinct by, csv, delete where or update merge with its clauses";
    let (cmd, rest) = first_word(args);
    let csv = cmd == "csv";
    let (cmd, rest) = if csv { first_word(rest) } else { (cmd, rest) };
    if csv && !matches!(cmd.as_str(), "select" | "scan" | "group" | "distinct") {
        return Err(CommandError::Usage(CSV_USAGE));
    }
    let (head, clauses) = split_clauses(rest);
    let mut prefix = std::borrow::Cow::Borrowed("");
    // How many rows an `order by` keeps, where one can be read from an index.
    let mut cap = usize::MAX;
    let query = match cmd.as_str() {
        "select" if csv => {
            if !matches!(head, "" | "*") {
                return Err(CommandError::Usage(CSV_USAGE));
            }
            let query = Query::parse(clauses)?;
            cap = query.limit.unwrap_or(usize::MAX);
            query
        }
        "select" => {
            let query = Query::parse(clauses)?;
            if !matches!(head, "" | "*") {
                if query.restricts() {
                    return Err(CommandError::Usage(SELECT_CLAUSES_USAGE));
                }
                unquote_id(head)?;
                return Ok("one document, by its id".to_string());
            }
            let shown = if head == "*" { usize::MAX } else { 50 };
            cap = query.limit.unwrap_or(shown);
            query
        }
        "scan" => {
            let show_all;
            (prefix, show_all) = scan_prefix_argument(head)?;
            let query = Query::parse(clauses)?;
            let shown = if csv || show_all { usize::MAX } else { 50 };
            cap = query.limit.unwrap_or(shown);
            query
        }
        "count" => {
            let query = Query::parse(clauses)?;
            if query.shapes_output() {
                return Err(CommandError::Usage(COUNT_CLAUSES_USAGE));
            }
            if !head.is_empty() {
                prefix = unquote_id(head)?;
            }
            query
        }
        "group" => parse_by(rest, GROUP_USAGE)?.1,
        "distinct" => parse_by(rest, DISTINCT_USAGE)?.1,
        "delete" if head.is_empty() && !clauses.is_empty() => delete_query(clauses)?,
        "update" => match merge_arguments(rest) {
            Some((json, clauses)) => merge_query(json, clauses)?.1,
            None => return Err(CommandError::Usage(USAGE)),
        },
        _ => return Err(CommandError::Usage(USAGE)),
    };
    if let Some(ids) = order_ids(db, &prefix, &query, cap) {
        return Ok(format!(
            "primary index, order by _id{}: the first documents are read in the order of the ids, without sorting",
            if ids.desc { " desc" } else { "" }
        ));
    }
    if prefix.is_empty()
        && let Some(order) = order_index(db, &query, cap)?
    {
        return Ok(format!(
            "index {}, order by {}{}{} (on {}): the first documents are read from the index in order, without sorting",
            one_line(&order.name),
            one_line(&order.field),
            if order.desc { " desc" } else { "" },
            one_line(&order.what),
            one_line(&order.field)
        ));
    }
    let ids = query.id_range(&prefix);
    Ok(match pick_index(db, &ids, &query)? {
        Some((choice, count)) => format!(
            "index {}, {} (on {}): {} of {} documents are read, and the other conditions are tested on each",
            one_line(&choice.name),
            one_line(&choice.what),
            one_line(&choice.field),
            count,
            db.count()
        ),
        None if !ids.what.is_empty() => format!(
            "primary index, {} (on _id): {} of {} documents are read, and the other conditions are tested on each",
            one_line(&ids.what.join(" and ")),
            count_ids(db, &ids),
            db.count()
        ),
        None => "full scan".to_string(),
    })
}

/// The ids of an `order by _id` whose first `cap` documents can be found
/// without reading all of them.
struct OrderedIds {
    /// Every id of the line, in key order, with the size of its document.
    all: Vec<(String, u32)>,
    desc: bool,
}

/// Whether an `_id` stored under this key can be an ObjectId, which is stored
/// under its hex digits. It can be the string of the same digits too.
fn may_be_object_id(id: &str) -> bool {
    id.len() == 24 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The ids to read an `order by _id` from, when nothing is filtered. The sort
/// puts the strings before the ObjectIds, and the keys have them mixed, by
/// their bytes. What a key of 24 hex digits is, only the document says: with
/// `desc` those are read from the last one down until there are enough
/// ObjectIds, and without it there have to be enough keys that are strings for
/// sure, or everything would be read to find that there are no more.
fn order_ids(db: &Database, prefix: &str, query: &Query, cap: usize) -> Option<OrderedIds> {
    let desc = query.order_by_id()?;
    if cap == usize::MAX || query.is_filtering() {
        return None;
    }
    let ids = query.id_range(prefix);
    let all: Vec<_> = db.range(ids.bounds()).ids_and_sizes().collect();
    let strings = || all.iter().filter(|(id, _)| !may_be_object_id(id));
    if !desc && strings().take(cap).count() < cap.min(all.len()) {
        return None;
    }
    Some(OrderedIds { all, desc })
}

/// The first `cap` documents of the ids that [`order_ids`] found, as the sort
/// would list them.
fn ordered_by_id(
    db: &Database,
    ids: OrderedIds,
    cap: usize,
) -> Result<Vec<bson::RawDocumentBuf>, DbError> {
    let is_object_id = |doc: &bson::RawDocumentBuf| {
        matches!(doc.get("_id"), Ok(Some(bson::RawBsonRef::ObjectId(_))))
    };
    // Those of the two kinds that come first among `ids`, `most` of them.
    let of_kind = |ids: Vec<(String, u32)>, object_ids: bool, most: usize| {
        read_in_groups(db, ids)
            .filter(|item| {
                let kind = item.as_ref().map(|(_, doc)| is_object_id(doc));
                kind.map_or(true, |kind| kind == object_ids)
            })
            .take(most)
            .map(|item| item.map(|(_, doc)| doc))
            .collect::<Result<Vec<_>, DbError>>()
    };
    let OrderedIds { mut all, desc } = ids;
    if !desc {
        return of_kind(all, false, cap);
    }
    all.reverse();
    let hex = all.iter().filter(|(id, _)| may_be_object_id(id));
    let mut rows = of_kind(hex.cloned().collect(), true, cap)?;
    if rows.len() < cap {
        rows.extend(of_kind(all, false, cap - rows.len())?);
    }
    Ok(rows)
}

/// An index whose range holds the documents that match, in the order of the
/// `order by`.
struct OrderedIndex {
    name: String,
    field: String,
    desc: bool,
    bounds: ValueRange,
    /// The conditions the range is of, as `explain` shows them; empty without
    /// a `where`.
    what: String,
    /// How many documents match.
    total: usize,
}

/// The index an `order by` can be read from, if the documents come out in the
/// order the sort would give them: an index on that one field, not multikey,
/// not compound. With a `where` it is used when that is a range of the same
/// field and nothing else ([`Query::order_range`]): the documents that match
/// are then those in the range, which are counted without being read, and they
/// are of one kind.
///
/// With nothing to filter the index has to have at least `cap` entries (the
/// documents without the field are last in the sort and not in the index, so
/// they are never among the first `cap`), and to hold no value of a kind
/// whose order differs. The index puts documents, arrays and binary data
/// between strings and ObjectIds, and the kinds from timestamps up (and
/// MinKey) where the sort ties them after the dates, so the index is used only
/// if it has none of those.
fn order_index(
    db: &Database,
    query: &Query,
    cap: usize,
) -> Result<Option<OrderedIndex>, CommandError> {
    use std::ops::Bound::{Excluded, Included, Unbounded};

    let Some((field, desc)) = query.order_field() else {
        return Ok(None);
    };
    if cap == usize::MAX {
        return Ok(None);
    }
    let range = query.order_range();
    if query.is_filtering() && range.is_none() {
        return Ok(None);
    }
    let Some(index) = db
        .indexes()
        .into_iter()
        .find(|i| i.spec.paths().len() == 1 && !i.spec.is_multikey() && i.spec.path() == field)
    else {
        return Ok(None);
    };
    let name = &index.name;
    if let Some((bounds, what)) = range {
        let total = db.count_index(name, bounds.clone())?;
        // Reading in the order of the index costs more for each document than
        // reading all of them, as in `pick_index`.
        if cap.min(total).saturating_mul(INDEX_SHARE) > db.count() {
            return Ok(None);
        }
        return Ok(Some(OrderedIndex {
            name: index.name,
            field,
            desc,
            bounds,
            what: format!(", {what}"),
            total,
        }));
    }
    if index.entries < cap {
        return Ok(None);
    }
    let first_oid = bson::Bson::ObjectId(bson::oid::ObjectId::from_bytes([0; 12]));
    let others = [
        db.count_index(name, bson::Bson::MinKey..=bson::Bson::MinKey)?,
        db.count_index(
            name,
            (
                Included(bson::Bson::Document(bson::Document::new())),
                Excluded(first_oid),
            ),
        )?,
        db.count_index(
            name,
            bson::Bson::Timestamp(bson::Timestamp {
                time: 0,
                increment: 0,
            })..=bson::Bson::MaxKey,
        )?,
    ];
    if others.iter().any(|&n| n > 0) {
        return Ok(None);
    }
    Ok(Some(OrderedIndex {
        name: index.name,
        field,
        desc,
        bounds: (Unbounded, Unbounded),
        what: String::new(),
        total: db.count(),
    }))
}

/// The first `cap` documents of an `order by` read from the index that
/// [`order_index`] found, as the sort would list them. Ascending, the index
/// order (value, then id) is the sort order. Descending, the last `cap`
/// entries have the ids of equal values backwards, and the group of equal
/// values at the cut may go on past them, so the documents above the cut
/// value are taken from the end and the rest are the first of the group.
fn ordered_from_index(
    db: &Database,
    query: &Query,
    order: &OrderedIndex,
    cap: usize,
) -> Result<Vec<(SortKey, bson::RawDocumentBuf)>, CommandError> {
    let name = &order.name;
    let bounds = order.bounds.clone();
    let mut rows: Vec<(String, SortKey, bson::RawDocumentBuf)> = Vec::new();
    if order.desc {
        for item in db.scan_index_last(name, bounds, cap)?.raw().rev() {
            let (id, doc) = item?;
            rows.push((id, query.sort_key(&doc), doc));
        }
        let cut = rows.last().map(|r| (r.1.clone(), r.2.clone()));
        if let Some((cut, sample)) = cut {
            rows.retain(|r| query.compare_keys(&r.1, &cut) != std::cmp::Ordering::Equal);
            let more = cap - rows.len();
            // The value of the group at the cut.
            let Some(value) = query.order_value(&sample) else {
                return Ok(Vec::new());
            };
            for item in db
                .scan_index_first(name, value.clone()..=value, more)?
                .raw()
            {
                let (id, doc) = item?;
                rows.push((id, query.sort_key(&doc), doc));
            }
        }
    } else {
        for item in db.scan_index_first(name, bounds, cap)?.raw() {
            let (id, doc) = item?;
            rows.push((id, query.sort_key(&doc), doc));
        }
    }
    rows.sort_by(|a, b| query.compare_keys(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(cap);
    Ok(rows.into_iter().map(|(_, k, d)| (k, d)).collect())
}

/// The first `cap` of the matching documents in the order of the `order by`,
/// each as `keep` makes it, and how many match. Only about twice as many as
/// that are held at a time.
fn first_in_order<T>(
    db: &Database,
    prefix: Option<&str>,
    query: &Query,
    cap: usize,
    keep: impl Fn(bson::RawDocumentBuf) -> Result<T, CommandError>,
) -> Result<(Vec<T>, usize), CommandError> {
    if let Some(ids) = order_ids(db, prefix.unwrap_or(""), query, cap) {
        let total = ids.all.len();
        let rows = ordered_by_id(db, ids, cap)?.into_iter().map(keep);
        return Ok((rows.collect::<Result<_, _>>()?, total));
    }
    // An indexed field: the first rows are read from the index, and how many
    // documents match is known without reading them.
    if prefix.is_none()
        && let Some(order) = order_index(db, query, cap)?
    {
        let rows = ordered_from_index(db, query, &order, cap)?;
        if !rows.is_empty() {
            let rows = rows.into_iter().map(|(_, doc)| keep(doc));
            return Ok((rows.collect::<Result<_, _>>()?, order.total));
        }
    }
    let mut rows: Vec<(SortKey, T)> = Vec::new();
    let mut total = 0usize;
    // Stable: documents with equal keys stay in key order.
    let cut = |rows: &mut Vec<(SortKey, T)>| {
        rows.sort_by(|a, b| query.compare_keys(&a.0, &b.0));
        rows.truncate(cap);
    };
    for item in candidates(db, prefix, query)? {
        let (_, doc) = item?;
        if !query.matches(&doc) {
            continue;
        }
        total += 1;
        rows.push((query.sort_key(&doc), keep(doc)?));
        // Only the first `cap` are ever shown: sorted now and then, the rest
        // are dropped, so the buffer stays about `cap` long.
        if rows.len() >= cap.saturating_mul(2).max(64) {
            cut(&mut rows);
        }
    }
    cut(&mut rows);
    Ok((rows.into_iter().map(|(_, doc)| doc).collect(), total))
}

/// The listing of `select` and `scan` when the line has clauses: the table of
/// the documents that match, the first 50 unless the line has a `*` or a
/// limit. The conditions are tested on the stored bytes, and only the
/// documents that are shown are decoded. Every document in the range is
/// read, when no index fits; without an `order by` a limit
/// ends the walk when it is reached, with one only as many as are shown are kept (the bytes
/// of each) to be ordered.
fn list_matching(
    db: &Database,
    prefix: Option<&str>,
    show_all: bool,
    query: &Query,
) -> Result<String, CommandError> {
    const DEFAULT_LIMIT: usize = 50;

    let ordered = query.is_ordered();
    let cap = query
        .limit
        .unwrap_or(if show_all { usize::MAX } else { DEFAULT_LIMIT });
    let (rows, total) = if ordered {
        first_in_order(db, prefix, query, cap, Ok)?
    } else if !query.is_filtering() {
        // Every document matches, and how many there are is known without
        // reading them.
        let scan = db.range(query.id_range(prefix.unwrap_or("")).bounds());
        let total = scan.len().min(query.limit.unwrap_or(usize::MAX));
        let rows = scan.raw().take(cap).map(|item| item.map(|(_, doc)| doc));
        (rows.collect::<Result<Vec<_>, DbError>>()?, total)
    } else {
        let mut rows = Vec::new();
        let mut total = 0usize;
        for item in candidates(db, prefix, query)? {
            let (_, doc) = item?;
            if query.matches(&doc) {
                total += 1;
                if rows.len() < cap {
                    rows.push(doc);
                }
                if query.limit == Some(total) {
                    break;
                }
            }
        }
        (rows, total)
    };
    let shown = rows
        .iter()
        .map(|doc| query.render(doc))
        .collect::<Result<Vec<_>, _>>()?;

    let matching = if query.is_filtering() {
        "matching "
    } else {
        ""
    };
    let with_prefix = prefix
        .map(|p| format!(" with prefix '{}'", one_line(p)))
        .unwrap_or_default();
    if total == 0 {
        return Ok(format!("No {matching}documents{with_prefix}."));
    }
    let mut output = format!("{}\n\n", render_table(&shown));
    if !ordered && query.limit == Some(total) {
        output.push_str(&format!(
            "Documents: {total} (limit {total} reached; there may be more)"
        ));
    } else if shown.len() < total {
        // The command as it takes the same listing in full.
        let again = match prefix {
            Some(p) => {
                let typed =
                    if p.trim() != p || p.starts_with('"') || p.chars().any(char::is_control) {
                        serde_json::Value::from(p).to_string()
                    } else {
                        p.to_string()
                    };
                format!("scan {typed} * ...")
            }
            None => "select * ...".to_string(),
        };
        let hint = if query.limit.is_some() {
            String::new()
        } else {
            format!(" Use '{again}' with the same clauses to show all.")
        };
        output.push_str(&format!(
            "Showing {} of {total} {matching}documents{with_prefix}.{hint}\n",
            shown.len()
        ));
    } else {
        output.push_str(&format!("Documents: {total}"));
    }
    Ok(output)
}

/// `count [<prefix>] where ...` and `count ... limit N`: how many documents
/// match, reading every document of the range (or until the limit).
fn count_matching(db: &Database, prefix: &str, query: &Query) -> Result<String, CommandError> {
    if query.shapes_output() {
        return Err(CommandError::Usage(COUNT_CLAUSES_USAGE));
    }
    let prefix = if prefix.is_empty() {
        None
    } else {
        Some(unquote_id(prefix)?)
    };
    let mut count = 0usize;
    for item in candidates(db, prefix.as_deref(), query)? {
        let (_, doc) = item?;
        if query.matches(&doc) {
            count += 1;
            if query.limit == Some(count) {
                break;
            }
        }
    }
    let mut output = documents(count);
    if query.is_filtering() {
        output.insert_str(output.find(' ').map_or(0, |i| i + 1), "matching ");
    }
    if let Some(prefix) = prefix {
        output.push_str(&format!(" with prefix '{}'", one_line(&prefix)));
    }
    if query.limit == Some(count) {
        output.push_str(&format!(" (limit {count} reached; there may be more)"));
    }
    Ok(output)
}

/// Renders documents as the table `select` and `scan` print.
fn render_table(docs_to_show: &[bson::Document]) -> Table {
    // Build table rows
    #[derive(Tabled)]
    struct Row {
        #[tabled(rename = "_id")]
        id: String,
        #[tabled(rename = "fields")]
        fields: String,
    }

    let mut rows = Vec::new();
    for doc in docs_to_show {
        let id = if let Some(bson::Bson::ObjectId(oid)) = doc.get("_id") {
            oid.to_hex()
        } else if let Some(bson::Bson::String(s)) = doc.get("_id") {
            one_line(s)
        } else {
            "unknown".to_string()
        };

        // The fields in the order the document has them, as `select <id>`
        // and `export` show them.
        let field_values: Vec<String> = doc
            .iter()
            .filter(|(field, _)| field.as_str() != "_id")
            .map(|(field, value)| format!("{}: {}", one_line(field), format_bson_value(value)))
            .collect();

        rows.push(Row {
            id,
            fields: field_values.join(", "),
        });
    }

    let mut table = Table::new(rows);
    table.with(Style::rounded());
    table
}

/// A value of a table cell, in the forms the mongo shell uses for the values
/// that JSON has no name for, and never longer than a short string is.
fn format_bson_value(value: &bson::Bson) -> String {
    use bson::spec::BinarySubtype;
    match value {
        bson::Bson::String(s) => format!("\"{}\"", shorten(s)),
        bson::Bson::Binary(bin) if bin.subtype == BinarySubtype::Uuid && bin.bytes.len() == 16 => {
            let hex: String = bin.bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!(
                "UUID(\"{}-{}-{}-{}-{}\")",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            )
        }
        bson::Bson::Binary(bin) => {
            format!(
                "Binary({}, {} bytes)",
                u8::from(bin.subtype),
                bin.bytes.len()
            )
        }
        // Past the year 9999 the conversion saturates at its last instant.
        bson::Bson::DateTime(date) => match date.try_to_rfc3339_string() {
            Ok(text) if date.timestamp_millis() <= LAST_RFC3339_MILLIS => {
                format!("ISODate(\"{text}\")")
            }
            _ => format!("DateTime({})", date.timestamp_millis()),
        },
        bson::Bson::Decimal128(d) => format!("NumberDecimal(\"{d}\")"),
        bson::Bson::Timestamp(t) => format!("Timestamp({}, {})", t.time, t.increment),
        bson::Bson::RegularExpression(re) => format!(
            "/{}/{}",
            shorten(re.pattern.as_str()),
            shorten(re.options.as_str())
        ),
        bson::Bson::Symbol(s) => format!("Symbol(\"{}\")", shorten(s)),
        bson::Bson::JavaScriptCode(code) => format!("Code(\"{}\")", shorten(code)),
        bson::Bson::JavaScriptCodeWithScope(with_scope) => format!(
            "Code(\"{}\", {{{} fields}})",
            shorten(&with_scope.code),
            with_scope.scope.len()
        ),
        // Its fields are private: read them from the extended JSON.
        bson::Bson::DbPointer(pointer) => {
            let json = bson::Bson::DbPointer(pointer.clone()).into_relaxed_extjson();
            let inner = &json["$dbPointer"];
            format!(
                "DbPointer(\"{}\", ObjectId(\"{}\"))",
                shorten(inner["$ref"].as_str().unwrap_or_default()),
                inner["$id"]["$oid"].as_str().unwrap_or_default()
            )
        }
        bson::Bson::Undefined => "undefined".to_string(),
        bson::Bson::Int32(i) => i.to_string(),
        bson::Bson::Int64(i) => i.to_string(),
        bson::Bson::Double(d) => format!("{d:?}"),
        bson::Bson::Boolean(b) => b.to_string(),
        bson::Bson::Null => "null".to_string(),
        bson::Bson::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else {
                format!("[{} items]", arr.len())
            }
        }
        bson::Bson::Document(doc) => {
            if doc.is_empty() {
                "{}".to_string()
            } else {
                format!("{{{} fields}}", doc.len())
            }
        }
        bson::Bson::ObjectId(oid) => format!("ObjectId(\"{}\")", oid.to_hex()),
        _ => format!("{:?}", value),
    }
}

/// At most 50 characters of `s`; a longer one is cut after 47 and ends in an
/// ellipsis. A newline, a tab or another control character is written as an
/// escape, so that a value stays on one line of the table.
fn shorten(s: &str) -> String {
    let cut = s.chars().nth(50).is_some();
    let kept: String = s.chars().take(if cut { 47 } else { 50 }).collect();
    let mut out = one_line(&kept);
    if cut {
        out.push_str("...");
    }
    out
}

/// `s` with a newline, a tab or another control character written as an
/// escape: an id or a field name in the table neither breaks its row nor
/// sends the terminal an escape sequence. Ids are not shortened, since the
/// table is where one is read off.
pub(crate) fn one_line(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

fn handle_info(db: &Database) -> Result<String, CommandError> {
    let info = db.info()?;
    let size_kb = info.file_size_bytes as f64 / 1024.0;
    let compacted_kb = info.estimated_compacted_size as f64 / 1024.0;
    let wasted_kb = size_kb - compacted_kb;

    let mut output = format!(
        "Database Statistics:\n\
         ├─ Format version: {}\n\
         ├─ Documents: {}\n\
         ├─ File size: {:.2} KB ({} bytes)\n\
         ├─ Estimated size after compact: {:.2} KB ({} bytes)\n\
         ├─ Fragmentation: {:.1}%",
        info.format_version,
        info.document_count,
        size_kb,
        info.file_size_bytes,
        compacted_kb,
        info.estimated_compacted_size,
        info.fragmentation_percent
    );

    // How this open found the log: why a slow open was slow.
    let report = db.open_report();
    let replayed = format!(
        "{} {} ({:.2} KB)",
        report.frames_replayed,
        if report.frames_replayed == 1 {
            "frame"
        } else {
            "frames"
        },
        report.bytes_replayed as f64 / 1024.0
    );
    output.push_str(&match (report.snapshot_offset, &report.snapshot_ignored) {
        (Some(_), _) => format!(
            "\n├─ Opened from the index snapshot ({} {}), then read {replayed}",
            report.snapshot_entries,
            if report.snapshot_entries == 1 {
                "id"
            } else {
                "ids"
            }
        ),
        (None, Some(reason)) => {
            format!("\n├─ Opened by reading {replayed}; index snapshot not used: {reason}")
        }
        (None, None) => format!("\n├─ Opened by reading {replayed}; no index snapshot"),
    });

    if db.is_read_only() {
        output
            .push_str("\n├─ Open read-only: nothing is written, and the file is as it was at open");
    }

    // What this open cut off the end of the log. Zeros are what a process
    // that was killed leaves of the space it had reserved.
    let mut lost = false;
    if let Some(cut) = db.recovery() {
        lost = !cut.all_zero;
        output.push_str(&format!(
            "\n├─ {} at the end of the file {}{}",
            match (cut.bytes_cut, cut.all_zero) {
                (1, false) => "1 byte".to_string(),
                (n, false) => format!("{n} bytes"),
                (1, true) => "1 zero byte".to_string(),
                (n, true) => format!("{n} zero bytes"),
            },
            if db.is_read_only() {
                "ignored by this open"
            } else {
                "cut off by this open"
            },
            cut.sidecar
                .as_ref()
                .map_or_else(String::new, |saved| format!(
                    " and saved to {}",
                    one_line(&saved.display().to_string())
                ))
        ));
    }

    // Add recommendation if fragmentation is high
    if info.fragmentation_percent > 30.0 {
        output.push_str(&format!(
            "\n└─ 💡 Recommendation: Run 'compact' to reclaim {:.2} KB of space",
            wasted_kb
        ));
    } else if lost {
        output.push_str(
            "\n└─ They are not a whole commit: a crash during a commit leaves such an end. Without one, the last commits may be damaged",
        );
    } else {
        output.push_str("\n└─ ✓ Database is in good shape");
    }

    Ok(output)
}

fn handle_verify(db: &Database) -> Result<String, CommandError> {
    describe_report(db.verify()?)
}

/// Checks the database file at `path` without opening it as a database, so it
/// also works on a file that `open` refuses. Nothing is repaired or cut off.
pub fn verify_path(path: &Path) -> Result<String, CommandError> {
    match Database::verify_file(path) {
        Err(DbError::Io(error)) => Err(CommandError::File {
            path: path.display().to_string(),
            error,
        }),
        report => describe_report(report?),
    }
}

/// The report as text, or the first problem as an error.
fn describe_report(report: VerifyReport) -> Result<String, CommandError> {
    if let Some(problem) = report.problem {
        let reason = match problem.kind {
            // Nothing but an unfinished header: open writes it again.
            ProblemKind::TornTail if problem.offset == 0 => {
                format!("{} (open writes the header again)", problem.reason)
            }
            ProblemKind::TornTail => {
                format!("torn tail: {} (open cuts the file here)", problem.reason)
            }
            ProblemKind::Corruption => {
                format!(
                    "{} (open refuses a file with damage like this)",
                    problem.reason
                )
            }
            _ => problem.reason,
        };
        return Err(DbError::CorruptedData {
            offset: problem.offset,
            reason,
        }
        .into());
    }
    let snapshot = match report.snapshot {
        SnapshotStatus::Disagrees { reason } => return Err(CommandError::Snapshot(reason)),
        SnapshotStatus::Agrees { entries, .. } => format!(
            "agrees with the log ({entries} {})",
            if entries == 1 { "id" } else { "ids" }
        ),
        SnapshotStatus::Ignored { reason } => format!("not one that open uses: {reason}"),
        _ => "none".to_string(),
    };
    Ok(format!(
        "Verification:\n\
         ├─ Format version: {}\n\
         ├─ Frames: {} ({} operations: {} puts, {} deletes)\n\
         ├─ Verified: {} of {} bytes\n\
         ├─ Index snapshot: {snapshot}\n\
         └─ ✓ Every checksum verified",
        report.format_version,
        report.frames,
        report.operations,
        report.puts,
        report.deletes,
        report.verified_bytes,
        report.file_size_bytes
    ))
}

/// `help`: every command; `help <command>`: what the list says about that one.
/// The entries of the list are its paragraphs, and each starts with the word
/// it is about; the one on the clauses is found by their words.
fn handle_help(topic: &str) -> Result<String, CommandError> {
    let Some(word) = topic.split_whitespace().next() else {
        return Ok(HELP.to_string());
    };
    let word = word.to_lowercase();
    let heading = match word.as_str() {
        "where" | "order" | "fields" | "limit" | "any" | "clauses" => "Clauses",
        word => word,
    };
    let mut entries = HELP
        .trim_start_matches("Available commands:\n")
        .split("\n\n");
    let entry = entries
        .find(|entry| entry.starts_with("  ") && entry.split_whitespace().next() == Some(heading))
        .ok_or_else(|| CommandError::Unknown(word.clone()))?;
    let more = if heading != "Clauses"
        && (entry.contains("where <conditions>") || entry.contains("clauses"))
    {
        "\n\nType 'help where' for the clauses."
    } else {
        ""
    };
    Ok(format!("{entry}{more}"))
}

const HELP: &str = r#"Available commands:
  insert <JSON>          Insert a new document
                         Example: insert {"name": "Alice", "age": 30}

  put <JSON>             Store a document under its _id, replacing one that exists
                         Example: put {"_id": "user-123", "name": "Bob"}

  update <id> <JSON>     Replace an existing document with <JSON>; fields not in
                         it are dropped, and an _id in it is ignored. An id
                         with spaces is written in quotes: update "my doc" {...}
                         (select and delete take a quoted id too, as "*")
                         Example: update user-123 {"name": "Bob", "age": 31}
                         update merge <JSON> where <conditions> [limit N] - set the
                         fields of <JSON> in the documents that select * where shows,
                         keeping their other fields, all or none, and say how many

  delete <id>            Delete document by ID
                         Example: delete user-123
                         delete where <conditions> [limit N] - delete the documents that
                         select * where <conditions> shows, all or none, and say how many;
                         a lone word where is still an id

  select [<id>|*]        Query and display documents
                         select          - show first 50 documents (or all if ≤50)
                         select user-123 - show one document by ID, as JSON
                                           that put takes back (an Int64 small
                                           enough comes back as an Int32;
                                           export keeps every type)
                         select *        - show all documents without limit
                         select [*] [clauses]  - only the documents that match, ordered, cut
                                           (see the clauses below)

  scan <prefix> [*]      Show the documents whose id starts with <prefix>, in key order
                         scan ws/alpha/   - the first 50 of them
                         scan ws/alpha/ * - all of them
                         A prefix with spaces at an end is quoted: scan "user " *
                         scan <prefix> [*] [clauses] - only those that match, as below

  count [<prefix>]       Count the documents whose id starts with <prefix>,
                         or all of them
                         Example: count ws/alpha/
                         count [<prefix>] where <conditions> [limit N] - only those that match

  csv <select|scan|group|distinct ...>
                         The same listing as CSV with a header line, all of it (limit
                         still applies): _id and then the fields in the order they are
                         first seen, or the fields clause; values as written, null and
                         a missing field empty, arrays and documents as JSON
                         Example: csv select where age >= 30 fields name, age

  group by <field> [where <conditions>] [limit N]
                         Each value the field has among the matching documents, with how
                         many documents have it, in the order of order by (a missing
                         field last); limit N keeps the first N values
                         Example: group by address.city where age >= 30

  distinct by <field> [where <conditions>] [limit N]
                         The values alone, as group by finds them

  Clauses of select, scan and count (export takes where and limit), in this order:
    where <conditions>     order by <field> [asc|desc]     fields <f>, <f>     limit N
  A condition is <field> <op> <value>, joined by and, or, not and parentheses
  (and binds tighter than or; not applies to the next condition or group):
    <field> is a name or a dotted path: address.city, tags.0 (a position in an
      array); a name with a dot, a space or a quote is written in quotes: "a.b".c
    <op> is one of  =  !=  <  <=  >  >=  exists  prefix  contains
    <value> is JSON, as in a document: "Alice", 30, 1.5, true, null, {"$oid": "..."};
      exists takes no value, prefix takes a string, contains a value to find
      among the items of an array field (numbers by value)
  <field> any (<conditions>) holds when some item of the array in the field is a
  document that the conditions match, all on the same item: items any (sku = "a"
  and qty >= 5). Inside the parentheses the fields are those of the item, and any
  can nest. Items that are not documents never match.
  Numbers compare by value whatever their type (Int32, Int64, Double); strings by
  their bytes; booleans, dates and ObjectIds among themselves. < <= > >= match only
  a field of the same kind as the value; = matches the same kind and value (an array
  or a document must be equal as a whole, number types included); != is the opposite
  of =, so it also matches a missing field. A field is not searched inside an array
  except by contains.
  order by sorts the matches (stably, so ties stay in key order): null, numbers,
  strings, documents, arrays, ObjectIds, booleans, dates, in that order; a missing
  field goes last, also with desc. Only the rows that are shown are kept in memory
  (the first 50, or N with a limit); with * and no limit, every match is.
  A where that is and-ed at the top level and holds field = value, a range or a prefix on a
  field with an index reads only that range of the index (explain select where ...
  says which index, or full scan); the result is the one a full scan gives. The
  same goes for _id with =, a range or prefix, which needs no index of its own.
  fields shows only _id and the fields listed, each under the name you wrote
  (select <id> fields a, b.c shows one document so). limit N stops after N matches,
  or, with order by, keeps the first N after the ordering; it replaces the default
  of 50 rows shown.
  Examples: select where age >= 30 and (address.city = "Baku" or vip exists)
            scan user- where name prefix "A" order by age desc fields name, age limit 10
            count where tags contains "red"
            export "my dump.jsonl" where age < 18
  Cost: without an index that fits, every document in the range (all of them for
  select and count, the prefix for scan) is read and its bytes checked, and only the
  documents that are shown are decoded, so the time grows with the size of the range
  and a limit without order by ends the walk early. Write an id or a prefix that
  contains the words where, limit, fields or order by in quotes

  index create <name> on <field> [unique]
                         Keep the documents ordered by a field (a dotted path), so that
                         where and order by can use it (order by with a limit reads the first rows from it, without sorting); unique refuses two documents with
                         the same value. index drop <name> removes it; it never changes
                         a document. A name or a field with a space is in quotes.
                         Example: index create by_age on age

  explain <line>         Say which index a line with where would read, or full scan;
                         changes nothing. It takes a select, scan, count, group by,
                         distinct by, csv, delete where or update merge
                         Example: explain delete where age < 18

  indexes                Show the indexes: name, field, unique, how many documents

  info                   Show database statistics and fragmentation
                         Displays live documents, file size, and compaction recommendations

  compact                Run garbage collection to reclaim space

  checkpoint             Write the index snapshot now, so that the next open
                         starts from it instead of reading the whole log

  backup <path>          Write a consistent copy of the database to <path>
                         (with its own index snapshot); reads and writes go on.
                         A file at <path> is replaced, unless it is a database
                         that is open

  export <path>          Write every document to a new file <path>, one per line
                         as extended JSON that keeps every BSON type
                         (export <path> where <conditions> [limit N] writes only the
                         documents that match, see the clauses below)
                         (a path with spaces is written in quotes, with no escapes:
                         export "C:\my dir\dump.jsonl"; one with a quote inside
                         is a JSON string, as an id is; so for import, backup)

  import <path>          Store the documents of a file written by export (or any
                         file of one JSON document per line, not a pipe); an _id replaces
                         the document stored under it. A bad line imports nothing

  verify                 Check the header and every checksum in the file, and that
                         the index snapshot beside it agrees with the log
                         Reports the first problem found; changes nothing
                         (From the shell, `--file <path> --verify` does the
                         same without opening the file, so it also works on
                         a file that cannot be opened)

  help [<command>]       Show this help message, or only what it says about one
                         command (help where: the clauses)

  exit                   Leave the REPL (or press Ctrl-D); in a script, stop
                         there without an error

Started with --read-only, the database is read, never written: insert, put, update,
delete, import, compact, checkpoint, index create and index drop fail, the other
commands work as usual.

Note: Database files are created automatically when you specify --file <path>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create_test_db() -> (Database, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.sdb");
        let db = Database::open(&db_path).unwrap();
        (db, dir)
    }

    #[test]
    fn test_insert_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, r#"insert {"name": "Alice", "age": 30}"#);
        assert!(result.is_ok());
        assert!(result.unwrap().contains("Inserted with id:"));
    }

    #[test]
    fn test_insert_invalid_json() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "insert {invalid json}");
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), CommandError::Json(_)));
    }

    #[test]
    fn test_select_specific_id() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "find-me", "data": "test"}"#).unwrap();
        execute_command(&db, r#"insert {"_id": "other-doc", "data": "other"}"#).unwrap();

        let result = execute_command(&db, "select find-me").unwrap();

        // Should return single document, not a table
        assert!(result.contains("find-me"));
        assert!(result.contains("test"));
        assert!(!result.contains("other-doc")); // Should NOT contain other documents
        assert!(!result.contains("╭")); // Should NOT be a table format
        assert!(!result.contains("Documents:")); // Should NOT have document count
    }

    #[test]
    fn test_update_command() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "update-me", "value": 1}"#).unwrap();
        let result = execute_command(&db, r#"update update-me {"value": 2}"#);
        assert!(result.is_ok());
    }

    #[test]
    fn test_delete_command() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "delete-me", "value": 1}"#).unwrap();
        let result = execute_command(&db, "delete delete-me");
        assert!(result.is_ok());
    }

    #[test]
    fn test_select_all_command() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "id1", "name": "test"}"#).unwrap();
        let result = execute_command(&db, "select");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("id1"));
    }

    #[test]
    fn test_select_cuts_long_strings_on_a_character_boundary() {
        let (db, _dir) = create_test_db();
        // Every character is two, three or four bytes, so the cut at byte 47
        // falls inside one of them.
        for (id, ch) in [
            ("two", "\u{e9}"),
            ("three", "\u{20ac}"),
            ("four", "\u{1f600}"),
        ] {
            db.insert(doc_with_string(id, &ch.repeat(60))).unwrap();
        }
        let out = execute_command(&db, "select").unwrap();
        assert!(out.contains("..."), "{out}");
        assert!(out.contains('\u{e9}'), "{out}");
        // A string of exactly 50 bytes is still shown whole.
        let (db, _dir) = create_test_db();
        db.insert(doc_with_string("fits", &"x".repeat(50))).unwrap();
        let out = execute_command(&db, "select").unwrap();
        assert!(
            out.contains(&"x".repeat(50)) && !out.contains("..."),
            "{out}"
        );
    }

    fn doc_with_string(id: &str, value: &str) -> bson::Document {
        bson::doc! { "_id": id, "text": value }
    }

    #[test]
    fn test_select_with_limit() {
        let (db, _dir) = create_test_db();
        // Insert more than 50 documents
        for i in 1..=60 {
            execute_command(
                &db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&db, "select").unwrap();
        assert!(result.contains("Showing 50 of 60 documents"));
        assert!(result.contains("select *"));
    }

    #[test]
    fn test_select_star_shows_all() {
        let (db, _dir) = create_test_db();
        // Insert more than 50 documents
        for i in 1..=60 {
            execute_command(
                &db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&db, "select *").unwrap();
        assert!(result.contains("Documents: 60"));
        assert!(!result.contains("Showing"));
    }

    #[test]
    fn test_select_nonexistent_returns_error() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "select nonexistent-id");
        assert!(result.is_err());
    }

    #[test]
    fn test_select_small_dataset_no_limit_message() {
        let (db, _dir) = create_test_db();
        // Insert exactly 50 documents (at the limit)
        for i in 1..=50 {
            execute_command(
                &db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&db, "select").unwrap();
        // Should show all without limit message
        assert!(result.contains("Documents: 50"));
        assert!(!result.contains("Showing"));
        assert!(!result.contains("select *"));
    }

    #[test]
    fn test_select_empty_database() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "select").unwrap();
        assert_eq!(result, "No documents in database.");
    }

    #[test]
    fn test_info_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "info");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("Database Statistics"));
    }

    #[test]
    fn test_info_says_how_the_database_was_opened() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("open.sdb");
        let db = Database::open(&path).unwrap();
        let info = execute_command(&db, "info").unwrap();
        assert!(info.contains("Opened by reading 0 frames"), "{info}");
        assert!(info.contains("no index snapshot"), "{info}");
        db.insert(bson::doc! { "_id": "a" }).unwrap();
        db.close().unwrap();

        let db = Database::open(&path).unwrap();
        let info = execute_command(&db, "info").unwrap();
        assert!(
            info.contains("Opened from the index snapshot (1 id), then read 0 frames"),
            "{info}"
        );
        db.insert(bson::doc! { "_id": "b" }).unwrap();
        drop(db);
        std::fs::write(format!("{}.index", path.display()), b"not a snapshot").unwrap();

        let db = Database::open(&path).unwrap();
        let info = execute_command(&db, "info").unwrap();
        assert!(info.contains("Opened by reading 2 frames"), "{info}");
        assert!(info.contains("index snapshot not used: "), "{info}");
    }

    #[test]
    fn test_checkpoint_writes_the_index_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cp.sdb");
        let index = dir.path().join("cp.sdb.index");
        let db = Database::open(&path).unwrap();
        db.insert(bson::doc! { "_id": "a" }).unwrap();
        assert!(!index.exists());
        assert!(
            execute_command(&db, "checkpoint")
                .unwrap()
                .contains("written")
        );
        assert!(index.exists());
        assert!(matches!(
            db.verify().unwrap().snapshot,
            segmentum::SnapshotStatus::Agrees { entries: 1, .. }
        ));
        assert!(execute_command(&db, "help").unwrap().contains("checkpoint"));
    }

    #[test]
    fn test_info_shows_format_version() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "info").unwrap();
        assert!(result.contains("Format version: 1"));
    }

    #[test]
    fn test_verify_command() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "a", "value": 1}"#).unwrap();
        execute_command(&db, "delete a").unwrap();
        let result = execute_command(&db, "verify").unwrap();
        assert!(result.contains("Frames: 2 (2 operations: 1 puts, 1 deletes)"));
        assert!(result.contains("Every checksum verified"));
    }

    #[test]
    fn test_verify_and_info_lines_start_at_the_left_edge() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "a", "value": 1}"#).unwrap();
        for command in ["verify", "info"] {
            let result = execute_command(&db, command).unwrap();
            for line in result.lines() {
                assert!(
                    !line.starts_with(char::is_whitespace),
                    "{command}: indented line {line:?}"
                );
            }
        }
    }

    #[test]
    fn test_update_takes_ids_with_spaces_in_quotes() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"put {"_id": "my doc", "v": 1}"#).unwrap();
        execute_command(&db, r#"put {"_id": "a \"q\" {b}", "v": 1}"#).unwrap();
        execute_command(&db, r#"update "my doc" {"v": 2}"#).unwrap();
        execute_command(&db, r#"update "a \"q\" {b}"   {"v": 3}"#).unwrap();
        assert_eq!(db.find("my doc").unwrap().unwrap().get_i32("v").unwrap(), 2);
        assert_eq!(
            db.find(r#"a "q" {b}"#)
                .unwrap()
                .unwrap()
                .get_i32("v")
                .unwrap(),
            3
        );

        // A malformed document is a JSON error, never part of the id, even
        // when a later part of it would parse on its own.
        for bad in [
            r#"update my {"a": {"v": 1}"#,
            r#"update my {"v": 1} {"w": 2}"#,
            r#"update "my doc {"v": 1}"#,
        ] {
            assert!(
                matches!(execute_command(&db, bad), Err(CommandError::Json(_))),
                "{bad}"
            );
        }
        // `my doc {nope` is not a document either: the id has a space in it.
        for bad in [
            "update my",
            "update my doc {nope",
            r#"update "my doc""#,
            r#"update "my doc"   "#,
        ] {
            assert!(
                matches!(execute_command(&db, bad), Err(CommandError::Usage(_))),
                "{bad}"
            );
        }
        assert!(matches!(
            execute_command(&db, r#"update missing {"v": 1}"#),
            Err(CommandError::Db(DbError::NotFound(_)))
        ));
    }

    #[test]
    fn test_select_and_delete_take_quoted_ids() {
        let (db, _dir) = create_test_db();
        execute_command(&db, r#"put {"_id": "*", "v": 1}"#).unwrap();
        execute_command(&db, r#"put {"_id": " padded ", "v": 2}"#).unwrap();
        execute_command(&db, r#"put {"_id": "plain doc", "v": 3}"#).unwrap();

        assert_eq!(
            execute_command(&db, r#"select "*""#).unwrap(),
            r#"{"_id":"*","v":1}"#
        );
        assert!(
            execute_command(&db, r#"select " padded ""#)
                .unwrap()
                .contains("2")
        );
        // Unquoted, the rest of the line is the id, as before.
        assert!(
            execute_command(&db, "select plain doc")
                .unwrap()
                .contains("3")
        );
        assert!(matches!(
            execute_command(&db, r#"select "unterminated"#),
            Err(CommandError::Quoted(_))
        ));

        execute_command(&db, r#"delete " padded ""#).unwrap();
        execute_command(&db, r#"delete "*""#).unwrap();
        execute_command(&db, "delete plain doc").unwrap();
        assert_eq!(db.count(), 0);
    }

    #[test]
    fn test_update_puts_the_id_first() {
        let (db, _dir) = create_test_db();
        execute_command(
            &db,
            r#"insert {"_id": "user-1", "name": "Alice", "age": 30}"#,
        )
        .unwrap();
        execute_command(&db, r#"update user-1 {"name": "Alice", "age": 31}"#).unwrap();
        assert_eq!(
            execute_command(&db, "select user-1").unwrap(),
            r#"{"_id":"user-1","name":"Alice","age":31}"#
        );

        // An `_id` in the JSON is replaced by the id of the command.
        execute_command(&db, r#"update user-1 {"age": 32, "_id": "other"}"#).unwrap();
        assert_eq!(
            execute_command(&db, "select user-1").unwrap(),
            r#"{"_id":"user-1","age":32}"#
        );
    }

    #[test]
    fn test_update_keeps_the_object_id_of_a_document_stored_without_an_id() {
        let (db, _dir) = create_test_db();
        let said = execute_command(&db, r#"insert {"name": "Alice"}"#).unwrap();
        let id = said.strip_prefix("Inserted with id: ").unwrap();
        execute_command(&db, &format!(r#"update {id} {{"name": "Bob"}}"#)).unwrap();
        let doc = db.find(id).unwrap().unwrap();
        assert_eq!(doc.get_str("name").unwrap(), "Bob");
        assert!(
            matches!(doc.get("_id"), Some(bson::Bson::ObjectId(oid)) if oid.to_hex() == id),
            "the id became {:?}",
            doc.get("_id")
        );

        // A string id that merely looks like an ObjectId stays a string.
        let hex = "0123456789abcdef01234567";
        execute_command(&db, &format!(r#"insert {{"_id": "{hex}", "n": 1}}"#)).unwrap();
        execute_command(&db, &format!(r#"update {hex} {{"n": 2}}"#)).unwrap();
        let doc = db.find(hex).unwrap().unwrap();
        assert_eq!(doc.get("_id"), Some(&bson::Bson::String(hex.to_string())));
    }

    #[test]
    fn test_compact_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "compact");
        assert!(result.is_ok());
    }

    #[test]
    fn test_help_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "help");
        assert!(result.is_ok());
        let help_text = result.unwrap();
        assert!(help_text.contains("Available commands:"));
        assert!(help_text.contains("insert"));
        assert!(help_text.contains("compact"));
    }

    #[test]
    fn test_invalid_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "invalid_command");
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_command() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, "");
        assert!(result.is_err());
    }

    #[test]
    fn test_case_insensitive_commands() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, r#"INSERT {"_id": "test1", "value": 1}"#);
        assert!(result.is_ok());
        let result = execute_command(&db, "SeLeCt test1");
        assert!(result.is_ok());
    }

    #[test]
    fn test_select_shows_json_that_put_takes_back() {
        let (db, _dir) = create_test_db();
        let doc = bson::doc! {
            "_id": bson::oid::ObjectId::from_bytes([7; 12]),
            "name": "Alice",
            "when": bson::DateTime::from_millis(1_700_000_000_000),
            "nested": { "list": [1, "two", 3.5] },
        };
        let id = db.insert(doc.clone()).unwrap();
        let shown = execute_command(&db, &format!("select {id}")).unwrap();
        assert!(
            shown.contains(r#""$oid":"070707070707070707070707""#),
            "{shown}"
        );
        db.delete(&id).unwrap();
        execute_command(&db, &format!("put {shown}")).unwrap();
        // The bytes, so that the order of the fields counts too.
        assert_eq!(
            db.find_raw(&id).unwrap().unwrap().into_bytes(),
            doc.to_vec().unwrap()
        );
    }

    #[test]
    fn test_put_inserts_and_replaces() {
        let (db, _dir) = create_test_db();
        let result = execute_command(&db, r#"put {"_id": "k", "v": 1}"#).unwrap();
        assert_eq!(result, "Stored with id: k");
        execute_command(&db, r#"put {"_id": "k", "v": 2}"#).unwrap();
        let shown = execute_command(&db, "select k").unwrap();
        assert_eq!(shown, r#"{"_id":"k","v":2}"#);
        assert_eq!(db.count(), 1);
        assert!(execute_command(&db, "put {not json").is_err());
    }

    #[test]
    fn test_backup_writes_a_copy_that_opens() {
        let (db, dir) = create_test_db();
        execute_command(&db, r#"insert {"_id": "a", "v": 1}"#).unwrap();
        let dest = dir.path().join("copy.sdb");
        let result = execute_command(&db, &format!("backup {}", dest.display())).unwrap();
        assert!(result.starts_with("Backed up "), "{result}");
        let copy = Database::open(&dest).unwrap();
        assert!(copy.find("a").unwrap().is_some());
    }

    #[test]
    fn test_missing_arguments() {
        let (db, _dir) = create_test_db();
        assert!(execute_command(&db, "put").is_err());
        assert!(execute_command(&db, "backup").is_err());
        assert!(execute_command(&db, "insert").is_err());
        assert!(execute_command(&db, "update").is_err());
        assert!(execute_command(&db, "delete").is_err());
    }

    fn fill(db: &Database, ids: &[&str]) {
        for id in ids {
            execute_command(db, &format!(r#"insert {{"_id": "{id}", "v": 1}}"#)).unwrap();
        }
    }

    #[test]
    fn test_scan_shows_the_matching_documents_in_key_order() {
        let (db, _dir) = create_test_db();
        fill(&db, &["ws/b/1", "ws/a/2", "other", "ws/a/1"]);
        let result = execute_command(&db, "scan ws/a/").unwrap();
        let first = result.find("ws/a/1").unwrap();
        let second = result.find("ws/a/2").unwrap();
        assert!(first < second);
        assert!(!result.contains("ws/b/1"));
        assert!(!result.contains("other"));
        assert!(result.contains("Documents: 2"));
    }

    #[test]
    fn test_scan_with_no_match() {
        let (db, _dir) = create_test_db();
        fill(&db, &["a"]);
        assert_eq!(
            execute_command(&db, "scan zzz").unwrap(),
            "No documents with prefix 'zzz'."
        );
    }

    #[test]
    fn test_scan_limits_to_fifty_and_star_shows_all() {
        let (db, _dir) = create_test_db();
        let ids: Vec<String> = (0..60).map(|i| format!("p/{i:02}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        fill(&db, &refs);
        fill(&db, &["q/00"]);

        let limited = execute_command(&db, "scan p/").unwrap();
        assert!(limited.contains("Showing 50 of 60 documents with prefix 'p/'"));
        assert!(limited.contains("scan p/ *"));
        assert!(limited.contains("p/49"));
        assert!(!limited.contains("p/50"));
        assert!(!limited.contains("q/00"));

        let all = execute_command(&db, "scan p/ *").unwrap();
        assert!(all.contains("Documents: 60"));
        assert!(all.contains("p/59"));
        assert!(!all.contains("Showing"));
    }

    #[test]
    fn test_scan_prefix_with_spaces_and_a_leading_star() {
        let (db, _dir) = create_test_db();
        fill(&db, &["id with spaces", "id without", "*star"]);
        let result = execute_command(&db, "scan id with s").unwrap();
        assert!(result.contains("id with spaces"));
        assert!(!result.contains("id without"));
        assert!(execute_command(&db, "scan *").unwrap().contains("*star"));
    }

    #[test]
    fn test_scan_needs_a_prefix_and_count_without_one_counts_all() {
        let (db, _dir) = create_test_db();
        assert!(matches!(
            execute_command(&db, "scan"),
            Err(CommandError::Usage(_))
        ));
        assert_eq!(execute_command(&db, "count").unwrap(), "0 documents");
        fill(&db, &["ws/a/1", "other"]);
        assert_eq!(execute_command(&db, "count").unwrap(), "2 documents");
        db.delete("other").unwrap();
        assert_eq!(execute_command(&db, "count").unwrap(), "1 document");
    }

    #[test]
    fn test_count_command() {
        let (db, _dir) = create_test_db();
        fill(&db, &["ws/a/1", "ws/a/2", "ws/b/1"]);
        assert_eq!(
            execute_command(&db, "count ws/a/").unwrap(),
            "2 documents with prefix 'ws/a/'"
        );
        assert_eq!(
            execute_command(&db, "COUNT ws/b/").unwrap(),
            "1 document with prefix 'ws/b/'"
        );
        assert_eq!(
            execute_command(&db, "count nothing").unwrap(),
            "0 documents with prefix 'nothing'"
        );
        assert_eq!(
            execute_command(&db, "count ws").unwrap(),
            "3 documents with prefix 'ws'"
        );
    }

    #[test]
    fn test_help_lists_scan_and_count() {
        let (db, _dir) = create_test_db();
        let help = execute_command(&db, "help").unwrap();
        assert!(help.contains("scan <prefix>"));
        assert!(help.contains("count [<prefix>]"));
    }

    /// The file the check read is not the file the import reads: cut short,
    /// or added to. Nothing from the last batch is stored, and the error says
    /// so.
    #[test]
    fn a_file_that_changes_between_the_two_reads_is_an_error() {
        let (db, _dir) = create_test_db();
        let lines = |n: usize| -> Lines {
            Box::new(
                (0..n)
                    .map(|i| Ok(format!("{{\"_id\": \"d{i}\"}}")))
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        };
        for (first, second) in [(3, 2), (3, 4)] {
            let calls = std::cell::Cell::new(0);
            let read = || -> Result<Lines, CommandError> {
                calls.set(calls.get() + 1);
                Ok(lines(if calls.get() == 1 { first } else { second }))
            };
            let err = import_lines(&db, "f.jsonl", &read).unwrap_err();
            assert!(
                matches!(err, CommandError::ImportStopped { imported: 0, .. }),
                "{err}"
            );
            assert!(
                err.to_string().contains("changed after it was checked"),
                "{err}"
            );
            assert_eq!(db.count(), 0);
        }
    }
}
