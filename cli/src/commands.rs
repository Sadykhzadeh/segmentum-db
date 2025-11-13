use segmentum_core::{Database, DbError};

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
        "find" => handle_find(db, rest),
        "update" => handle_update(db, rest),
        "delete" => handle_delete(db, rest),
        "compact" => handle_compact(db),
        "list" => handle_list(db),
        "count" => handle_count(db),
        "info" => handle_info(db),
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

fn handle_find(db: &mut Database, args: &str) -> Result<String, DbError> {
    if args.is_empty() {
        return Err(DbError::InvalidCommand);
    }

    match db.find(args)? {
        Some(doc) => Ok(format!("{}", doc)),
        None => Err(DbError::NotFound(args.to_string())),
    }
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

fn handle_list(db: &mut Database) -> Result<String, DbError> {
    let ids = db.list();
    if ids.is_empty() {
        Ok("No documents in database.".to_string())
    } else {
        Ok(format!("Documents ({}): {}", ids.len(), ids.join(", ")))
    }
}

fn handle_count(db: &mut Database) -> Result<String, DbError> {
    let count = db.count();
    Ok(format!("Document count: {}", count))
}

fn handle_info(db: &mut Database) -> Result<String, DbError> {
    let info = db.info()?;
    let size_kb = info.file_size_bytes as f64 / 1024.0;
    Ok(format!(
        "Documents: {}, File size: {:.2} KB ({} bytes)",
        info.document_count, size_kb, info.file_size_bytes
    ))
}

fn handle_help() -> Result<String, DbError> {
    Ok(r#"Available commands:
  insert <JSON>          Insert a new document
                         Example: insert {"name": "Alice", "age": 30}

  find <id>              Find document by ID
                         Example: find user-123

  update <id> <JSON>     Update an existing document
                         Example: update user-123 {"name": "Bob", "age": 31}

  delete <id>            Delete document by ID
                         Example: delete user-123

  list                   List all document IDs

  count                  Show total document count

  info                   Show database statistics

  compact                Run garbage collection to reclaim space

  help                   Show this help message

  exit                   Exit the REPL (REPL mode only)

Note: Database files are created automatically when you specify --file <path>"#
        .to_string())
}
