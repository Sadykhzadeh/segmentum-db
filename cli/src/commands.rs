use segmentum_core::{Database, DbError, ProblemKind, VerifyReport};
use std::collections::BTreeSet;
use std::path::Path;
use tabled::{Table, Tabled, settings::Style};

/// Parses and executes a single command line.
pub fn execute_command(db: &mut Database, line: &str) -> Result<String, DbError> {
    let line = line.trim();
    if line.is_empty() {
        return Err(DbError::InvalidCommand);
    }

    let (cmd, rest) = match line.split_once(char::is_whitespace) {
        Some((c, r)) => (c.to_lowercase(), r.trim()),
        None => (line.to_lowercase(), ""),
    };

    match cmd.as_str() {
        "insert" => handle_insert(db, rest),
        "update" => handle_update(db, rest),
        "delete" => handle_delete(db, rest),
        "compact" => handle_compact(db),
        "select" => handle_select(db, rest),
        "info" => handle_info(db),
        "verify" => handle_verify(db),
        "help" => handle_help(),
        _ => Err(DbError::InvalidCommand),
    }
}

fn handle_insert(db: &mut Database, args: &str) -> Result<String, DbError> {
    if args.is_empty() {
        return Err(DbError::InvalidCommand);
    }

    let bson_doc: bson::Document =
        serde_json::from_str(args).map_err(|_| DbError::InvalidCommand)?;
    let id = db.insert(bson_doc)?;
    Ok(format!("Inserted with id: {}", id))
}

fn handle_update(db: &mut Database, args: &str) -> Result<String, DbError> {
    let (id, json) = args
        .split_once(char::is_whitespace)
        .ok_or(DbError::InvalidCommand)?;

    let mut doc: bson::Document =
        serde_json::from_str(json.trim()).map_err(|_| DbError::InvalidCommand)?;

    // Ensure _id matches provided id
    doc.insert("_id", id);
    db.update(doc)?;
    Ok(format!("Updated doc {}", id))
}

fn handle_delete(db: &mut Database, args: &str) -> Result<String, DbError> {
    if args.is_empty() {
        return Err(DbError::InvalidCommand);
    }

    if db.delete(args)? {
        Ok(format!("Deleted doc {}", args))
    } else {
        Err(DbError::NotFound(args.to_string()))
    }
}

fn handle_compact(db: &mut Database) -> Result<String, DbError> {
    db.compact()?;
    Ok("Compaction successful.".to_string())
}

fn handle_select(db: &mut Database, args: &str) -> Result<String, DbError> {
    const DEFAULT_LIMIT: usize = 50;

    let args = args.trim();

    // Case 1: select <id> - show specific document (replaces find)
    if !args.is_empty() && args != "*" {
        match db.find(args)? {
            Some(doc) => return Ok(format!("{}", doc)),
            None => return Err(DbError::NotFound(args.to_string())),
        }
    }

    // Case 2: select or select * - show all documents in table
    let docs = db.get_all_documents()?;

    if docs.is_empty() {
        return Ok("No documents in database.".to_string());
    }

    let total_docs = docs.len();
    let show_all = args == "*";
    let limited = !show_all && total_docs > DEFAULT_LIMIT;
    let docs_to_show = if limited {
        &docs[..DEFAULT_LIMIT]
    } else {
        &docs[..]
    };

    // Collect all unique field names across documents to show
    let mut all_fields = BTreeSet::new();
    all_fields.insert("_id".to_string()); // Always show _id first

    for doc in docs_to_show {
        for key in doc.keys() {
            if key != "_id" {
                all_fields.insert(key.clone());
            }
        }
    }

    let field_list: Vec<String> = all_fields.into_iter().collect();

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
            s.clone()
        } else {
            "unknown".to_string()
        };

        // Build field values
        let mut field_values = Vec::new();
        for field in &field_list[1..] {
            // Skip _id as it's already shown
            if let Some(value) = doc.get(field) {
                let val_str = format_bson_value(value);
                field_values.push(format!("{}: {}", field, val_str));
            }
        }

        rows.push(Row {
            id,
            fields: field_values.join(", "),
        });
    }

    let mut table = Table::new(rows);
    table.with(Style::rounded());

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

fn format_bson_value(value: &bson::Bson) -> String {
    match value {
        bson::Bson::String(s) => {
            if s.len() > 50 {
                format!("\"{}...\"", &s[..47])
            } else {
                format!("\"{}\"", s)
            }
        }
        bson::Bson::Int32(i) => i.to_string(),
        bson::Bson::Int64(i) => i.to_string(),
        bson::Bson::Double(d) => format!("{:.2}", d),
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
        bson::Bson::ObjectId(oid) => oid.to_hex(),
        _ => format!("{:?}", value),
    }
}

fn handle_info(db: &mut Database) -> Result<String, DbError> {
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

    // Add recommendation if fragmentation is high
    if info.fragmentation_percent > 30.0 {
        output.push_str(&format!(
            "\n└─ 💡 Recommendation: Run 'compact' to reclaim {:.2} KB of space",
            wasted_kb
        ));
    } else {
        output.push_str("\n└─ ✓ Database is in good shape");
    }

    Ok(output)
}

fn handle_verify(db: &mut Database) -> Result<String, DbError> {
    describe_report(db.verify()?)
}

/// Checks the database file at `path` without opening it as a database, so it
/// also works on a file that `open` refuses. Nothing is repaired or cut off.
pub fn verify_path(path: &Path) -> Result<String, DbError> {
    describe_report(Database::verify_file(path)?)
}

/// The report as text, or the first problem as an error.
fn describe_report(report: VerifyReport) -> Result<String, DbError> {
    if let Some(problem) = report.problem {
        let reason = match problem.kind {
            ProblemKind::TornTail => {
                format!("torn tail: {} (open cuts the file here)", problem.reason)
            }
            ProblemKind::Corruption => {
                format!(
                    "{} (open refuses a file with damage like this)",
                    problem.reason
                )
            }
        };
        return Err(DbError::CorruptedData {
            offset: problem.offset,
            reason,
        });
    }
    Ok(format!(
        "Verification:
         ├─ Format version: {}
         ├─ Frames: {} ({} operations: {} puts, {} deletes)
         ├─ Verified: {} of {} bytes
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

fn handle_help() -> Result<String, DbError> {
    Ok(r#"Available commands:
  insert <JSON>          Insert a new document
                         Example: insert {"name": "Alice", "age": 30}

  update <id> <JSON>     Update an existing document
                         Example: update user-123 {"name": "Bob", "age": 31}

  delete <id>            Delete document by ID
                         Example: delete user-123

  select [<id>|*]        Query and display documents
                         select          - show first 50 documents (or all if ≤50)
                         select user-123 - show specific document by ID
                         select *        - show all documents without limit

  info                   Show database statistics and fragmentation
                         Displays live documents, file size, and compaction recommendations

  compact                Run garbage collection to reclaim space

  verify                 Check the header and every checksum in the file
                         Reports the first problem found; changes nothing
                         (From the shell, `--file <path> --verify` does the
                         same without opening the file, so it also works on
                         a file that cannot be opened)

  help                   Show this help message

  exit                   Exit the REPL (REPL mode only)

Note: Database files are created automatically when you specify --file <path>"#
        .to_string())
}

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
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, r#"insert {"name": "Alice", "age": 30}"#);
        assert!(result.is_ok());
        assert!(result.unwrap().contains("Inserted with id:"));
    }

    #[test]
    fn test_insert_invalid_json() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "insert {invalid json}");
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DbError::InvalidCommand));
    }

    #[test]
    fn test_select_specific_id() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "find-me", "data": "test"}"#).unwrap();
        execute_command(&mut db, r#"insert {"_id": "other-doc", "data": "other"}"#).unwrap();

        let result = execute_command(&mut db, "select find-me").unwrap();

        // Should return single document, not a table
        assert!(result.contains("find-me"));
        assert!(result.contains("test"));
        assert!(!result.contains("other-doc")); // Should NOT contain other documents
        assert!(!result.contains("╭")); // Should NOT be a table format
        assert!(!result.contains("Documents:")); // Should NOT have document count
    }

    #[test]
    fn test_update_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "update-me", "value": 1}"#).unwrap();
        let result = execute_command(&mut db, r#"update update-me {"value": 2}"#);
        assert!(result.is_ok());
    }

    #[test]
    fn test_delete_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "delete-me", "value": 1}"#).unwrap();
        let result = execute_command(&mut db, "delete delete-me");
        assert!(result.is_ok());
    }

    #[test]
    fn test_select_all_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "id1", "name": "test"}"#).unwrap();
        let result = execute_command(&mut db, "select");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("id1"));
    }

    #[test]
    fn test_select_with_limit() {
        let (mut db, _dir) = create_test_db();
        // Insert more than 50 documents
        for i in 1..=60 {
            execute_command(
                &mut db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&mut db, "select").unwrap();
        assert!(result.contains("Showing 50 of 60 documents"));
        assert!(result.contains("select *"));
    }

    #[test]
    fn test_select_star_shows_all() {
        let (mut db, _dir) = create_test_db();
        // Insert more than 50 documents
        for i in 1..=60 {
            execute_command(
                &mut db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&mut db, "select *").unwrap();
        assert!(result.contains("Documents: 60"));
        assert!(!result.contains("Showing"));
    }

    #[test]
    fn test_select_nonexistent_returns_error() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "select nonexistent-id");
        assert!(result.is_err());
    }

    #[test]
    fn test_select_small_dataset_no_limit_message() {
        let (mut db, _dir) = create_test_db();
        // Insert exactly 50 documents (at the limit)
        for i in 1..=50 {
            execute_command(
                &mut db,
                &format!(r#"insert {{"_id": "doc-{}", "value": {}}}"#, i, i),
            )
            .unwrap();
        }
        let result = execute_command(&mut db, "select").unwrap();
        // Should show all without limit message
        assert!(result.contains("Documents: 50"));
        assert!(!result.contains("Showing"));
        assert!(!result.contains("select *"));
    }

    #[test]
    fn test_select_empty_database() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "select").unwrap();
        assert_eq!(result, "No documents in database.");
    }

    #[test]
    fn test_info_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "info");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("Database Statistics"));
    }

    #[test]
    fn test_info_shows_format_version() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "info").unwrap();
        assert!(result.contains("Format version: 1"));
    }

    #[test]
    fn test_verify_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "a", "value": 1}"#).unwrap();
        execute_command(&mut db, "delete a").unwrap();
        let result = execute_command(&mut db, "verify").unwrap();
        assert!(result.contains("Frames: 2 (2 operations: 1 puts, 1 deletes)"));
        assert!(result.contains("Every checksum verified"));
    }

    #[test]
    fn test_compact_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "compact");
        assert!(result.is_ok());
    }

    #[test]
    fn test_help_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "help");
        assert!(result.is_ok());
        let help_text = result.unwrap();
        assert!(help_text.contains("Available commands:"));
        assert!(help_text.contains("insert"));
        assert!(help_text.contains("compact"));
    }

    #[test]
    fn test_invalid_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "invalid_command");
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "");
        assert!(result.is_err());
    }

    #[test]
    fn test_case_insensitive_commands() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, r#"INSERT {"_id": "test1", "value": 1}"#);
        assert!(result.is_ok());
        let result = execute_command(&mut db, "SeLeCt test1");
        assert!(result.is_ok());
    }

    #[test]
    fn test_missing_arguments() {
        let (mut db, _dir) = create_test_db();
        assert!(execute_command(&mut db, "insert").is_err());
        assert!(execute_command(&mut db, "update").is_err());
        assert!(execute_command(&mut db, "delete").is_err());
    }
}
