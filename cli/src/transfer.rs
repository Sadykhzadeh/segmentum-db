//! `export` and `import`: the documents of a database as a file of one JSON
//! document per line, and back.

use bson::{Bson, Document};
use segmentum::{
    Database, DbError, IndexSpec, MAX_BATCH_BYTES, MAX_DOCUMENT_SIZE, MAX_ID_LENGTH, WriteBatch,
};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use crate::commands::{
    CommandError, Source, candidates, documents, one_line, out_of_range_integer, path_argument,
    pick_index,
};
use crate::filter::{Query, split_clauses};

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

/// `export <path>`: every document, in key order, one per line as canonical
/// extended JSON, which keeps every BSON type (an Int64 stays an Int64, a date
/// a date), so that `import` gives back the same documents. An existing file
/// is never overwritten: `<path>` could be the database itself or one of its
/// own files, and truncating that would destroy it. The documents go to a file
/// of another name first (see [`create_partial`]), so that `<path>` is never a
/// part of an export: every line of one is whole, and it would import as if
/// nothing were missing.
pub(crate) fn handle_export(db: &Database, args: &str) -> Result<String, CommandError> {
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
    let target = Path::new(path);
    // Looked at now so that nothing is read in vain, and once more when the
    // file gets its name.
    if target.symlink_metadata().is_ok() {
        return Err(CommandError::Exists(path.to_string()));
    }
    if let Some(database) = side_file_of(target) {
        return Err(io(std::io::Error::other(format!(
            "this is the name of a file that the database {database} keeps beside itself; export to another name"
        ))));
    }
    let (file, partial) = create_partial(target).map_err(io)?;
    let written = (|| -> Result<usize, CommandError> {
        let mut out = std::io::BufWriter::new(file);
        let mut count = 0usize;
        let mut line = Line::default();
        for item in to_look_at(db, &query)? {
            let (id, doc) = item?;
            if !query.matches(&doc) {
                continue;
            }
            line.write(&doc).map_err(|e| match e {
                Unwritten::Bson(e) => DbError::from(e).into(),
                Unwritten::TooDeep => io(std::io::Error::other(format!(
                    "the document '{id}' is nested deeper than the {MAX_DEPTH} levels of JSON that import reads"
                ))),
                Unwritten::Ambiguous => io(std::io::Error::other(format!(
                    "the document '{id}' has a field with a name that extended JSON keeps for itself ('$oid', '$date', ...), so import would not give it back"
                ))),
            })?;
            line.json.push(b'\n');
            out.write_all(&line.json).map_err(io)?;
            count += 1;
            if query.limit == Some(count) {
                break;
            }
        }
        out.into_inner()
            .map_err(|e| io(e.into_error()))?
            .sync_all()
            .map_err(io)?;
        put_in_place(&partial, target).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => CommandError::Exists(path.to_string()),
            _ => io(e),
        })?;
        Ok(count)
    })();
    let count = written.inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })?;
    Ok(format!(
        "Exported {} to {}",
        documents(count),
        one_line(path)
    ))
}

/// The most bytes of documents an export reads into memory to put them in key
/// order.
const SORTED_IN_MEMORY: u64 = 64 * 1024 * 1024;

/// The documents a `where` of an export has to test, in key order: those in
/// the range of an index, as for `select`, unless they are too large to hold
/// at once. An export may be of more than fits in memory, and a scan of the
/// whole file holds a few documents at a time.
fn to_look_at(db: &Database, query: &Query) -> Result<Source, CommandError> {
    if let Some((choice, _)) = pick_index(db, query)? {
        let found = db.scan_index(&choice.name, choice.bounds)?;
        let bytes: u64 = found.ids_and_sizes().map(|(_, size)| u64::from(size)).sum();
        if bytes <= SORTED_IN_MEMORY {
            return candidates(db, None, query);
        }
    }
    Ok(Box::new(db.scan_prefix("").raw()))
}

/// What the library adds to the name of a database file for the files it keeps
/// beside it, and [`Database::backup`] while it writes one.
const SIDE_FILES: [&str; 8] = [
    ".lock",
    ".index",
    ".index.tmp",
    ".secondary",
    ".secondary.tmp",
    ".torn",
    ".compact",
    ".partial",
];

/// The database that would take a file at `path` for its own: one with an
/// export in its `.secondary` does not open again, and the other files are
/// written over. A file next to a `.lock` of its name is a database.
fn side_file_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    SIDE_FILES.iter().find_map(|suffix| {
        let (database, end) = name.split_at_checked(name.len().checked_sub(suffix.len())?)?;
        let beside = |name: &str| path.with_file_name(name).is_file();
        // On some file systems a name is the same in any case.
        (end.eq_ignore_ascii_case(suffix)
            && !database.is_empty()
            && beside(database)
            && beside(&format!("{database}.lock")))
        .then(|| database.to_string())
    })
}

/// Creates the file an export is written to until it is whole: `<path>.partial`,
/// or `<path>.1.partial` and so on if there is one. An export that was killed
/// leaves its file behind, and another one may be writing to it right now. A
/// name with no room for the ending is left out: `export.partial`.
fn create_partial(target: &Path) -> std::io::Result<(File, PathBuf)> {
    let mut stem = target.file_name().unwrap_or_default();
    let mut tries = 0;
    loop {
        let mut name = stem.to_os_string();
        if tries > 0 {
            name.push(format!(".{tries}"));
        }
        name.push(".partial");
        let partial = target.with_file_name(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
        {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => tries += 1,
            Err(e) if e.kind() == ErrorKind::InvalidFilename && stem != "export" => {
                stem = "export".as_ref();
            }
            opened => return Ok((opened?, partial)),
        }
    }
}

/// Gives the file `partial`, written and synced, the name `target`, and never
/// takes that name from a file that has got it meanwhile, which a rename
/// alone would do. On success the name survives a power failure too.
fn put_in_place(partial: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(partial, target) {
        Ok(()) => {
            let _ = std::fs::remove_file(partial);
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(e),
        // A file system without hard links, FAT for one.
        Err(_) => claim_and_rename(partial, target)?,
    }
    sync_directory_of(target).inspect_err(|_| {
        let _ = std::fs::remove_file(target);
    })
}

/// [`put_in_place`] without a hard link: an empty file takes the name, if no
/// other has it, and is then replaced.
fn claim_and_rename(partial: &Path, target: &Path) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    std::fs::rename(partial, target).inspect_err(|_| {
        let _ = std::fs::remove_file(target);
    })
}

/// Makes the name of a new file durable. Its bytes are synced already, so a
/// directory that cannot be synced, because it may be written but not read or
/// because its file system has no such call, is as good as it gets there.
#[cfg(unix)]
fn sync_directory_of(path: &Path) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    match File::open(dir).and_then(|dir| dir.sync_all()) {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::InvalidInput | ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        synced => synced,
    }
}

/// Windows cannot open a directory as a file; NTFS journals the name itself.
#[cfg(not(unix))]
fn sync_directory_of(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The objects and arrays inside each other that `serde_json` reads, and so
/// what `import` takes: it refuses the 128th.
const MAX_DEPTH: usize = 127;

/// The names that make an object extended JSON, whatever else is in it: `bson`
/// reads it as a value of that type or refuses it. Any other name that starts
/// with `$` (`$gt`, `$set`) is a name like any.
const EXTENDED_NAMES: [&str; 16] = [
    "$oid",
    "$symbol",
    "$regularExpression",
    "$numberInt",
    "$numberLong",
    "$numberDouble",
    "$numberDecimal",
    "$binary",
    "$uuid",
    "$code",
    "$timestamp",
    "$date",
    "$minKey",
    "$maxKey",
    "$dbPointer",
    "$undefined",
];

/// Why a document is not written.
enum Unwritten {
    /// It goes on past [`MAX_DEPTH`]. Nothing deeper is looked at: it may go
    /// far enough to run out of stack.
    TooDeep,
    /// It has a document such as `{"$oid": "..."}`, which is also how extended
    /// JSON writes a value that is not a document.
    Ambiguous,
    Bson(bson::error::Error),
}

impl From<bson::error::Error> for Unwritten {
    fn from(e: bson::error::Error) -> Self {
        Unwritten::Bson(e)
    }
}

/// A document as canonical extended JSON, written from its stored bytes
/// without decoding them into a tree, byte for byte as
/// `Bson::into_canonical_extjson` and `serde_json` write it.
#[derive(Default)]
struct Line {
    json: Vec<u8>,
    /// The most objects and arrays inside each other, maybe a few more than
    /// [`MAX_DEPTH`].
    deepest: usize,
}

impl Line {
    /// Makes this the line of `doc`.
    fn write(&mut self, doc: &bson::raw::RawDocument) -> Result<(), Unwritten> {
        self.json.clear();
        self.deepest = 0;
        self.document(doc, 1)?;
        if self.deepest > MAX_DEPTH {
            return Err(Unwritten::TooDeep);
        }
        Ok(())
    }

    /// Appends a document whose own object is at level `depth`, from 1.
    fn document(&mut self, doc: &bson::raw::RawDocument, depth: usize) -> Result<(), Unwritten> {
        if depth > MAX_DEPTH {
            return Err(Unwritten::TooDeep);
        }
        self.deepest = self.deepest.max(depth);
        self.json.push(b'{');
        for (i, item) in doc.iter().enumerate() {
            let (key, value) = item?;
            if i > 0 {
                self.json.push(b',');
            }
            if EXTENDED_NAMES.contains(&key.as_str()) {
                return Err(Unwritten::Ambiguous);
            }
            self.push(key.as_str());
            self.json.push(b':');
            self.value(value, depth)?;
        }
        self.json.push(b'}');
        Ok(())
    }

    /// Appends a value inside `depth` objects and arrays. A value of a kind
    /// that is not written here (binary, regular expressions, ...) is
    /// converted one at a time.
    fn value(&mut self, value: bson::raw::RawBsonRef<'_>, depth: usize) -> Result<(), Unwritten> {
        use bson::raw::RawBsonRef;
        // Extended JSON writes most scalars as an object.
        let levels = match value {
            RawBsonRef::Document(doc) => return self.document(doc, depth + 1),
            RawBsonRef::Array(items) => {
                if depth == MAX_DEPTH {
                    return Err(Unwritten::TooDeep);
                }
                self.json.push(b'[');
                for (i, item) in items.into_iter().enumerate() {
                    if i > 0 {
                        self.json.push(b',');
                    }
                    self.value(item?, depth + 1)?;
                }
                self.json.push(b']');
                1
            }
            RawBsonRef::JavaScriptCodeWithScope(code) => {
                self.text(format_args!("{{\"$code\":"));
                self.push(code.code);
                self.text(format_args!(",\"$scope\":"));
                self.document(code.scope, depth + 2)?;
                self.json.push(b'}');
                1
            }
            RawBsonRef::String(s) => {
                self.push(s);
                0
            }
            RawBsonRef::Int32(n) => {
                self.text(format_args!("{{\"$numberInt\":\"{n}\"}}"));
                1
            }
            RawBsonRef::Int64(n) => {
                self.text(format_args!("{{\"$numberLong\":\"{n}\"}}"));
                1
            }
            RawBsonRef::Double(f) if f.is_normal() => {
                let fraction = if f.fract() == 0.0 { ".0" } else { "" };
                self.text(format_args!("{{\"$numberDouble\":\"{f}{fraction}\"}}"));
                1
            }
            RawBsonRef::Double(f) if f == 0.0 => {
                let zero = if f.is_sign_negative() { "-0.0" } else { "0.0" };
                self.text(format_args!("{{\"$numberDouble\":\"{zero}\"}}"));
                1
            }
            RawBsonRef::Boolean(b) => {
                self.text(format_args!("{b}"));
                0
            }
            RawBsonRef::Null => {
                self.text(format_args!("null"));
                0
            }
            RawBsonRef::DateTime(d) => {
                let millis = d.timestamp_millis();
                self.text(format_args!(
                    "{{\"$date\":{{\"$numberLong\":\"{millis}\"}}}}"
                ));
                2
            }
            RawBsonRef::ObjectId(id) => {
                self.text(format_args!("{{\"$oid\":\"{}\"}}", id.to_hex()));
                1
            }
            other => {
                let value = bson::Bson::try_from(other)?.into_canonical_extjson();
                self.push(&value);
                levels_of(&value)
            }
        };
        self.deepest = self.deepest.max(depth + levels);
        Ok(())
    }

    /// Appends a string or a value as JSON; writing to memory does not fail.
    fn push<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
        serde_json::to_writer(&mut self.json, value).expect("a JSON value is written to memory");
    }

    fn text(&mut self, text: std::fmt::Arguments<'_>) {
        self.json
            .write_fmt(text)
            .expect("text is written to memory");
    }
}

/// The objects inside each other in the JSON of one scalar.
fn levels_of(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(fields) => 1 + fields.values().map(levels_of).max().unwrap_or(0),
        _ => 0,
    }
}

/// Documents an import commits together, at most; a batch is also kept under
/// the library's limit on the bytes of one commit.
const IMPORT_BATCH: usize = 1000;

/// `import <path>`: documents from a file of one JSON document per line, as
/// `export` writes it (extended JSON, canonical or relaxed, or plain JSON).
/// A document with an `_id` replaces the one stored under it; one without
/// gets a new ObjectId. The whole file is read and every document checked
/// (that it is an object, its `_id`, its size, the unique indexes) before
/// anything is written, so a bad line imports nothing.
pub(crate) fn handle_import(db: &Database, args: &str) -> Result<String, CommandError> {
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
        let file = File::open(path).map_err(io)?;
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
            ErrorKind::InvalidData => CommandError::Import {
                line: i + 1,
                reason: e.to_string(),
            },
            _ => io(e),
        })
    };
    let mut checked = 0usize;
    // The documents of the file that a later line replaces are lines of it, but
    // not documents of the database afterwards.
    let mut ids = HashSet::new();
    let mut replaced = 0usize;
    let mut unique = UniqueValues::new(db);
    for (i, line) in read()?.enumerate() {
        let line = text_of(i, line)?;
        if !line.trim().is_empty() {
            let doc = parse_line(&line, i + 1)?;
            check_document(&doc, i + 1)?;
            let id = id_of(&doc);
            unique.add(&doc, id.as_deref(), i + 1)?;
            if id.is_some_and(|id| !ids.insert(id)) {
                replaced += 1;
            }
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
    let imported = format!(
        "Imported {} from {}",
        documents(count - replaced),
        one_line(path)
    );
    Ok(match replaced {
        0 => imported,
        1 => format!("{imported}; 1 line was replaced by a later one with the same _id"),
        n => format!("{imported}; {n} lines were replaced by a later one with the same _id"),
    })
}

/// The id a checked document is stored under, `None` if it will get one.
fn id_of(doc: &Document) -> Option<String> {
    match doc.get("_id")? {
        Bson::ObjectId(id) => Some(id.to_hex()),
        id => id.as_str().map(str::to_string),
    }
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

/// The values that the lines read so far would have in the unique indexes, so
/// that two documents with the same one are found before anything is stored.
/// What is decided here for a line is what the database would decide if every
/// line before it had been stored.
struct UniqueValues<'a> {
    db: &'a Database,
    indexes: Vec<UniqueIndex>,
}

struct UniqueIndex {
    name: String,
    spec: IndexSpec,
    /// Who has each value among the documents of the file.
    holders: HashMap<Vec<u8>, Holder>,
    /// The values of each document of the file that has an `_id`. A later line
    /// may replace it, and the stored document it replaces has none any more.
    values: HashMap<String, Vec<Vec<u8>>>,
}

struct Holder {
    /// `None` for a document that will get its `_id` when it is stored.
    id: Option<String>,
    line: usize,
}

impl<'a> UniqueValues<'a> {
    fn new(db: &'a Database) -> Self {
        let indexes = db
            .indexes()
            .into_iter()
            .filter(|index| index.spec.is_unique())
            .map(|index| UniqueIndex {
                name: index.name,
                spec: index.spec,
                holders: HashMap::new(),
                values: HashMap::new(),
            })
            .collect();
        UniqueValues { db, indexes }
    }

    /// Adds the document of line `line`, which is stored under `id`.
    fn add(&mut self, doc: &Document, id: Option<&str>, line: usize) -> Result<(), CommandError> {
        for index in &mut self.indexes {
            let mut keys = Vec::new();
            for values in indexed_values(doc, &index.spec) {
                let key = index_key(&values)?;
                let holder = match index.holders.get(&key) {
                    Some(holder) => {
                        (id.is_none() || holder.id.as_deref() != id).then(|| match &holder.id {
                            Some(id) => format!("the document '{id}' on line {}", holder.line),
                            None => format!("the document on line {}", holder.line),
                        })
                    }
                    None => self
                        .db
                        .find_by_values(&index.name, &values)?
                        .ids_and_sizes()
                        .map(|(stored, _)| stored)
                        .find(|stored| {
                            id != Some(stored.as_str()) && !index.values.contains_key(stored)
                        })
                        .map(|stored| format!("the stored document '{stored}'")),
                };
                if let Some(holder) = holder {
                    return Err(CommandError::Rejected {
                        line,
                        reason: format!(
                            "it has the same value in the unique index '{}' as {holder}",
                            index.name
                        ),
                    });
                }
                keys.push(key);
            }
            if let Some(id) = id {
                for key in index.values.remove(id).unwrap_or_default() {
                    index.holders.remove(&key);
                }
                index.values.insert(id.to_string(), keys.clone());
            }
            for key in keys {
                let id = id.map(str::to_string);
                index.holders.insert(key, Holder { id, line });
            }
        }
        Ok(())
    }
}

/// The entries of `doc` in an index, each with a value for every field: one,
/// or none if a field is missing, or one for each item of the array in a
/// multikey index.
fn indexed_values(doc: &Document, spec: &IndexSpec) -> Vec<Vec<Bson>> {
    let field = |path: &String| {
        let (parents, name) = path.rsplit_once('.').unwrap_or(("", path));
        let parents = parents.split('.').filter(|name| !name.is_empty());
        let mut doc = doc;
        for parent in parents {
            doc = doc.get(parent)?.as_document()?;
        }
        doc.get(name).cloned()
    };
    let values: Option<Vec<Bson>> = spec.paths().iter().map(field).collect();
    match values {
        None => Vec::new(),
        Some(mut values) if spec.is_multikey() => match values.pop() {
            Some(Bson::Array(items)) => items.into_iter().map(|item| vec![item]).collect(),
            value => value.map(|value| vec![value]).into_iter().collect(),
        },
        Some(values) => vec![values],
    }
}

/// Bytes that are the same for two entries when they are the same entry to an
/// index: numbers by their exact value whatever their type, a symbol as the
/// string of its text, everything else by its content.
fn index_key(values: &[Bson]) -> Result<Vec<u8>, CommandError> {
    fn plain(value: &Bson) -> Bson {
        match value {
            Bson::Int32(n) => Bson::Int64(i64::from(*n)),
            // Every whole double in this range is an integer exactly; it
            // makes -0.0 a 0 too.
            Bson::Double(f) if f.fract() == 0.0 && (-TWO_63..TWO_63).contains(f) => {
                Bson::Int64(*f as i64)
            }
            Bson::Double(f) if f.is_nan() => Bson::Double(f64::NAN),
            Bson::Symbol(text) => Bson::String(text.clone()),
            Bson::Array(items) => Bson::Array(items.iter().map(plain).collect()),
            Bson::Document(doc) => Bson::Document(fields(doc)),
            Bson::JavaScriptCodeWithScope(code) => {
                Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                    code: code.code.clone(),
                    scope: fields(&code.scope),
                })
            }
            other => other.clone(),
        }
    }
    fn fields(doc: &Document) -> Document {
        doc.iter().map(|(k, v)| (k.clone(), plain(v))).collect()
    }
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;

    let entry = bson::doc! { "": values.iter().map(plain).collect::<Vec<_>>() };
    Ok(entry.to_vec().map_err(DbError::from)?)
}

/// A JSON value read into BSON as `Bson::try_from(serde_json::Value)` reads
/// one, without the tree of the whole line in between: an integer is an Int32
/// if it fits, else an Int64, any other number a Double, and an object that
/// starts with a `$` name is extended JSON. It fails for some values that the
/// tree gives, and never gives another one.
struct DirectJson(bson::Bson);

impl<'de> serde::Deserialize<'de> for DirectJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = DirectJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<DirectJson, E> {
                Ok(DirectJson(bson::Bson::Boolean(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<DirectJson, E> {
                Ok(DirectJson(match i32::try_from(v) {
                    Ok(n) => bson::Bson::Int32(n),
                    Err(_) => bson::Bson::Int64(v),
                }))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<DirectJson, E> {
                match i64::try_from(v) {
                    Ok(n) => self.visit_i64(n),
                    Err(_) => Ok(DirectJson(bson::Bson::Double(v as f64))),
                }
            }

            fn visit_f64<E>(self, v: f64) -> Result<DirectJson, E> {
                Ok(DirectJson(bson::Bson::Double(v)))
            }

            fn visit_str<E>(self, v: &str) -> Result<DirectJson, E> {
                Ok(DirectJson(bson::Bson::String(v.to_string())))
            }

            fn visit_string<E>(self, v: String) -> Result<DirectJson, E> {
                Ok(DirectJson(bson::Bson::String(v)))
            }

            fn visit_unit<E>(self) -> Result<DirectJson, E> {
                Ok(DirectJson(bson::Bson::Null))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<DirectJson, A::Error> {
                let mut items = Vec::new();
                while let Some(DirectJson(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(DirectJson(bson::Bson::Array(items)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<DirectJson, A::Error> {
                let mut doc = bson::Document::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.starts_with('$') {
                        if !doc.is_empty() {
                            return Err(serde::de::Error::custom("a $ name after other names"));
                        }
                        return extended_json(key, map).map(DirectJson);
                    }
                    let DirectJson(value) = map.next_value()?;
                    doc.insert(key, value);
                }
                Ok(DirectJson(bson::Bson::Document(doc)))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

/// The value of an object whose first name, `key`, starts with `$`, with the
/// rest of it in `map`. The forms that make up nearly all of an exported file
/// are read here, and any other by `bson`.
fn extended_json<'de, A: serde::de::MapAccess<'de>>(
    key: String,
    mut map: A,
) -> Result<Bson, A::Error> {
    use serde_json::Value;

    let value: Value = map.next_value()?;
    let mut next = map.next_key::<String>()?;
    if next.is_none() {
        let read = match (key.as_str(), &value) {
            ("$numberInt", Value::String(n)) => n.parse().ok().map(Bson::Int32),
            ("$numberLong", Value::String(n)) => n.parse().ok().map(Bson::Int64),
            ("$numberDouble", Value::String(n)) => n.parse().ok().map(Bson::Double),
            ("$oid", Value::String(id)) => id.parse().ok().map(Bson::ObjectId),
            ("$date", Value::Object(date)) if date.len() == 1 => date
                .get("$numberLong")
                .and_then(|n| n.as_str()?.parse().ok())
                .map(|n| Bson::DateTime(bson::DateTime::from_millis(n))),
            _ => None,
        };
        if let Some(read) = read {
            return Ok(read);
        }
    }
    let mut fields = serde_json::Map::new();
    fields.insert(key, value);
    while let Some(key) = next {
        fields.insert(key, map.next_value()?);
        next = map.next_key()?;
    }
    Bson::try_from(fields).map_err(serde::de::Error::custom)
}

/// What to say of a file that is one array, as many tools write one.
const NOT_AN_ARRAY: &str = "; import takes one document on each line, not an array of documents";

/// One line of an import file as a document.
fn parse_line(line: &str, number: usize) -> Result<bson::Document, CommandError> {
    let fail = |reason: String| CommandError::Import {
        line: number,
        reason,
    };
    // `Bson::try_from` would store an integer outside `i64` as a double,
    // rounded; `put` refuses it, and so does import.
    let integer = out_of_range_integer(line);
    if integer.is_none()
        && let Ok(DirectJson(Bson::Document(doc))) = serde_json::from_str(line)
    {
        return Ok(doc);
    }
    // A line that is refused, or in the rare layout that is not read directly:
    // the tree of the line decides, and has the words.
    let json = serde_json::from_str::<serde_json::Value>(line).map_err(|e| {
        let said = e.to_string();
        // The parser's own limit, which it words for programmers.
        fail(if said.starts_with("recursion limit exceeded") {
            format!("{said}: it is nested deeper than {MAX_DEPTH} levels of JSON")
        } else if line.trim_start().starts_with('[') {
            format!("{said}{NOT_AN_ARRAY}")
        } else if e.is_eof() {
            format!("{said}; a document has to be on one line")
        } else {
            said
        })
    })?;
    if let Some(n) = integer {
        return Err(fail(format!(
            "the integer {n} does not fit in a 64-bit signed integer"
        )));
    }
    match bson::Bson::try_from(json).map_err(|e| fail(e.to_string()))? {
        bson::Bson::Document(doc) => Ok(doc),
        bson::Bson::Array(_) => Err(fail(format!(
            "a JSON object was expected, found Array{NOT_AN_ARRAY}"
        ))),
        other => Err(fail(format!(
            "a JSON object was expected, found {:?}",
            other.element_type()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file the check read is not the file the import reads: cut short,
    /// or added to. Nothing from the last batch is stored, and the error says
    /// so.
    #[test]
    fn a_file_that_changes_between_the_two_reads_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("db.sdb")).unwrap();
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

    #[test]
    fn a_file_gets_its_name_with_and_without_hard_links() {
        for place in [put_in_place, claim_and_rename] {
            let dir = tempfile::tempdir().unwrap();
            let partial = dir.path().join("out.partial");
            let target = dir.path().join("out");
            std::fs::write(&partial, "new").unwrap();
            place(&partial, &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
            assert!(!partial.exists());

            std::fs::write(&partial, "newer").unwrap();
            let e = place(&partial, &target).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
        }
    }
}
