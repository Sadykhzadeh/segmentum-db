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

fn handle_info(db: &mut Database) -> Result<String, DbError> {
    let info = db.info()?;
    let size_kb = info.file_size_bytes as f64 / 1024.0;
    let compacted_kb = info.estimated_compacted_size as f64 / 1024.0;
    let wasted_kb = size_kb - compacted_kb;

    let mut output = format!(
        "Database Statistics:\n\
         ├─ Documents: {}\n\
         ├─ File size: {:.2} KB ({} bytes)\n\
         ├─ Estimated size after compact: {:.2} KB ({} bytes)\n\
         ├─ Fragmentation: {:.1}%",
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

  info                   Show database statistics and fragmentation
                         Displays live documents, file size, and compaction recommendations

  compact                Run garbage collection to reclaim space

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
    fn test_find_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "find-me", "data": "test"}"#).unwrap();
        let result = execute_command(&mut db, "find find-me");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("find-me"));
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
    fn test_list_command() {
        let (mut db, _dir) = create_test_db();
        execute_command(&mut db, r#"insert {"_id": "id1", "value": 1}"#).unwrap();
        let result = execute_command(&mut db, "list");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("id1"));
    }

    #[test]
    fn test_info_command() {
        let (mut db, _dir) = create_test_db();
        let result = execute_command(&mut db, "info");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("Database Statistics"));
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
        let result = execute_command(&mut db, "FiNd test1");
        assert!(result.is_ok());
    }

    #[test]
    fn test_missing_arguments() {
        let (mut db, _dir) = create_test_db();
        assert!(execute_command(&mut db, "insert").is_err());
        assert!(execute_command(&mut db, "find").is_err());
        assert!(execute_command(&mut db, "update").is_err());
        assert!(execute_command(&mut db, "delete").is_err());
    }
}
