//! `export` writes no line that `import` cannot read back for its nesting, and
//! says which document would have been one.

use bson::{Bson, Document, JavaScriptCodeWithScope, doc};
use segmentum::Database;
use segmentum_cli::commands::execute_command;
use std::path::Path;
use tempfile::tempdir;

/// `value` inside `levels` documents, or arrays and documents in turn.
fn nested(levels: usize, arrays: bool, mut value: Bson) -> Bson {
    for i in 0..levels {
        value = if arrays && i % 2 == 0 {
            Bson::Array(vec![value])
        } else {
            Bson::Document(doc! { "d": value })
        };
    }
    value
}

fn put(db: &Database, id: &str, value: Bson) {
    let mut doc: Document = doc! { "_id": id };
    doc.insert("d", value);
    db.put(doc).unwrap();
}

fn export(db: &Database, file: &Path) -> Result<String, String> {
    let _ = std::fs::remove_file(file);
    execute_command(db, &format!("export \"{}\"", file.display())).map_err(|e| e.to_string())
}

#[test]
fn what_export_writes_import_reads_at_every_depth_near_the_limit() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("out.jsonl");
    let scope = Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
        code: "x".into(),
        scope: doc! { "x": 1 },
    });
    // With the levels of JSON that each takes inside the document it is in.
    let scalars = [
        (Bson::String("s".into()), 0),
        (Bson::Int32(1), 1),
        (Bson::Double(f64::NAN), 1),
        (Bson::DateTime(bson::DateTime::from_millis(0)), 2),
        (
            Bson::Timestamp(bson::Timestamp {
                time: 1,
                increment: 1,
            }),
            2,
        ),
        (scope, 3),
        (Bson::Array(vec![]), 1),
        (Bson::Document(doc! {}), 1),
    ];
    for (i, (value, levels)) in scalars.into_iter().enumerate() {
        for arrays in [false, true] {
            for around in 120..=130 {
                let case = format!("value {i}, arrays {arrays}, {around} levels around it");
                let from = dir.path().join(format!("from-{i}-{arrays}-{around}.sdb"));
                let from = Database::open(from).unwrap();
                put(&from, "deep", nested(around, arrays, value.clone()));
                let fits = 1 + around + levels <= 127;
                match export(&from, &file) {
                    Ok(_) => {
                        assert!(fits, "{case}");
                        let to = dir.path().join(format!("to-{i}-{arrays}-{around}.sdb"));
                        let to = Database::open(to).unwrap();
                        execute_command(&to, &format!("import \"{}\"", file.display()))
                            .unwrap_or_else(|e| panic!("{case}: {e}"));
                        assert_eq!(
                            to.find_raw("deep").unwrap().unwrap().into_bytes(),
                            from.find_raw("deep").unwrap().unwrap().into_bytes(),
                            "{case}"
                        );
                    }
                    Err(e) => {
                        assert!(!fits, "{case}: {e}");
                        assert!(e.contains("'deep' is nested deeper than"), "{case}: {e}");
                        assert!(!file.exists(), "{case}");
                    }
                }
            }
        }
    }
}

/// Twenty thousand levels took the whole process down with its stack.
#[test]
fn a_document_nested_without_end_is_an_error_that_names_it() {
    const LEVELS: usize = 20_000;
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    // Building, storing and dropping the tree needs a large stack; reading
    // the stored bytes must not.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn_scoped(scope, || {
                put(&db, "bottomless", nested(LEVELS, false, Bson::Null));
                let code = Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                    code: "x".into(),
                    scope: doc! { "d": nested(LEVELS, true, Bson::Null) },
                });
                put(&db, "code", code);
            })
            .unwrap()
            .join()
            .unwrap();
    });
    put(&db, "flat", Bson::Null);
    let file = dir.path().join("out.jsonl");
    let e = export(&db, &file).unwrap_err();
    assert!(e.contains("'bottomless' is nested deeper than"), "{e}");
    db.delete("bottomless").unwrap();
    let e = export(&db, &file).unwrap_err();
    assert!(e.contains("'code' is nested deeper than"), "{e}");
    db.delete("code").unwrap();
    export(&db, &file).unwrap();
}

#[test]
fn import_says_that_a_line_is_nested_too_deep() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("db.sdb")).unwrap();
    let file = dir.path().join("in.jsonl");
    for line in [
        format!("{}1{}", "{\"d\":".repeat(200), "}".repeat(200)),
        format!(
            "{}{{\"$numberInt\":\"1\"}}{}",
            "{\"d\":".repeat(127),
            "}".repeat(127)
        ),
    ] {
        std::fs::write(&file, line).unwrap();
        let e = execute_command(&db, &format!("import \"{}\"", file.display())).unwrap_err();
        let e = e.to_string();
        assert!(
            e.starts_with("Line 1 ") && e.contains("nested deeper than 127 levels"),
            "{e}"
        );
    }
}
