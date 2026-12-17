//! What `select` and `scan` print for documents whose field names sort in
//! unusual places.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

#[test]
fn fields_whose_names_sort_before_the_id_are_shown() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("table.sdb")).unwrap();
    // Upper-case letters and digits sort before `_`, so a field list that
    // assumes `_id` comes first loses the first of these.
    execute_command(
        &db,
        r#"put {"_id": "a", "Name": "Alice", "1st": 1, "name": "al"}"#,
    )
    .unwrap();

    for command in ["select", "select *", "select a", "scan a", "scan a *"] {
        let out = execute_command(&db, command).unwrap();
        for shown in ["Name: \"Alice\"", "1st: 1", "name: \"al\""] {
            if command == "select a" {
                // The document itself, not a table.
                assert!(out.contains(shown.split(':').next().unwrap()), "{out}");
            } else {
                assert!(
                    out.contains(shown),
                    "{command}: {shown} missing from\n{out}"
                );
            }
        }
        if command != "select a" {
            assert!(
                !out.contains("_id: "),
                "{command}: the id is shown as a field\n{out}"
            );
        }
    }
}

#[test]
fn doubles_are_shown_with_their_shortest_round_trip_digits() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("doubles.sdb")).unwrap();
    execute_command(
        &db,
        r#"put {"_id": "a", "small": 0.001, "third": 0.3333333333333333, "whole": 2.0, "big": 1e300, "tiny": 1.5e-7}"#,
    )
    .unwrap();
    let out = execute_command(&db, "select").unwrap();
    for shown in [
        "small: 0.001",
        "third: 0.3333333333333333",
        "whole: 2.0",
        "big: 1e300",
        "tiny: 1.5e-7",
    ] {
        assert!(out.contains(shown), "{shown} missing from\n{out}");
    }
}

#[test]
fn values_json_has_no_name_for_are_shown_in_the_forms_of_the_mongo_shell() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("types.sdb")).unwrap();
    let blob = "A".repeat(1_400_000);
    execute_command(
        &db,
        &format!(
            r#"put {{"_id": "a",
                "blob": {{"$binary": {{"base64": "{blob}", "subType": "00"}}}},
                "small": {{"$binary": {{"base64": "AAECAwQ=", "subType": "80"}}}},
                "uuid": {{"$binary": {{"base64": "EjRWeJCrEjRWeJCrEjRWeA==", "subType": "04"}}}},
                "date": {{"$date": "2026-12-13T10:20:30.123Z"}},
                "dec": {{"$numberDecimal": "1.50"}},
                "ts": {{"$timestamp": {{"t": 1700000000, "i": 3}}}},
                "re": {{"$regularExpression": {{"pattern": "^a.*z$", "options": "i"}}}},
                "oid": {{"$oid": "0123456789abcdef01234567"}},
                "sym": {{"$symbol": "s"}},
                "code": {{"$code": "x + 1"}}}}"#
        ),
    )
    .unwrap();
    for command in ["select", "scan a"] {
        let out = execute_command(&db, command).unwrap();
        for shown in [
            "blob: Binary(0, 1050000 bytes)",
            "small: Binary(128, 5 bytes)",
            "uuid: UUID(\"12345678-90ab-1234-5678-90ab12345678\")",
            "date: ISODate(\"2026-12-13T10:20:30.123Z\")",
            "dec: NumberDecimal(\"1.50\")",
            "ts: Timestamp(1700000000, 3)",
            "re: /^a.*z$/i",
            "oid: ObjectId(\"0123456789abcdef01234567\")",
            "sym: Symbol(\"s\")",
            "code: Code(\"x + 1\")",
        ] {
            assert!(
                out.contains(shown),
                "{command}: {shown} missing from\n{out}"
            );
        }
        assert!(
            out.len() < 20_000,
            "{command}: {} bytes of output",
            out.len()
        );
    }
}

#[test]
fn a_long_pattern_or_code_is_cut_with_an_ellipsis() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("long.sdb")).unwrap();
    let long = "x".repeat(200);
    execute_command(
        &db,
        &format!(
            r#"put {{"_id": "a",
                "re": {{"$regularExpression": {{"pattern": "{long}", "options": "i"}}}},
                "code": {{"$code": "{long}"}}}}"#
        ),
    )
    .unwrap();
    let out = execute_command(&db, "select").unwrap();
    let cut = format!("{}...", "x".repeat(47));
    assert!(out.contains(&format!("re: /{cut}/i")), "{out}");
    assert!(out.contains(&format!("code: Code(\"{cut}\")")), "{out}");
    assert!(!out.contains(&"x".repeat(60)), "{out}");
}

#[test]
fn strings_are_cut_by_characters_and_stay_on_one_line() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("strings.sdb")).unwrap();
    // Fifty characters of two bytes each is a hundred bytes, and fits.
    let fits = "\u{436}".repeat(50);
    let cut = "\u{436}".repeat(51);
    let doc = format!(
        r#"put {{"_id": "a", "fits": "{fits}", "cut": "{cut}", "lines": "one\ntwo\tthree\r", "bell": "a\u0007b"}}"#
    );
    execute_command(&db, &doc).unwrap();
    let out = execute_command(&db, "select").unwrap();
    assert!(out.contains(&format!("fits: \"{fits}\"")), "{out}");
    assert!(
        out.contains(&format!("cut: \"{}...\"", "\u{436}".repeat(47))),
        "{out}"
    );
    assert!(out.contains(r#"lines: "one\ntwo\tthree\r""#), "{out}");
    assert!(out.contains(r#"bell: "a\u{7}b""#), "{out}");
    // A header, a rule, one row and a rule below it, and the count.
    assert_eq!(out.lines().filter(|l| l.starts_with('\u{2502}')).count(), 2);
}

/// The table shows each document's fields in the order the document has
/// them, as `select <id>` and `export` do, not sorted by name.
#[test]
fn the_table_keeps_the_order_of_the_fields() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("order.sdb")).unwrap();
    execute_command(&db, r#"put {"_id": "a", "zeta": 1, "alpha": 2, "mid": 3}"#).unwrap();
    execute_command(&db, r#"put {"_id": "b", "mid": 4}"#).unwrap();
    for command in ["select", "scan a"] {
        let out = execute_command(&db, command).unwrap();
        assert!(
            out.contains("zeta: 1, alpha: 2, mid: 3"),
            "{command}: {out}"
        );
    }
    assert!(
        execute_command(&db, "select")
            .unwrap()
            .contains("│ mid: 4 ")
    );
}

/// An id or a field name with a newline or a terminal escape is shown escaped,
/// on one line, like a value.
#[test]
fn ids_and_field_names_stay_on_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let db = segmentum::Database::open(dir.path().join("db.sdb")).unwrap();
    segmentum_cli::commands::execute_command(&db, r#"put {"_id": "a\nb", "x\u001b[2J": 1}"#)
        .unwrap();
    let out = segmentum_cli::commands::execute_command(&db, "select").unwrap();
    assert!(out.contains(r"a\nb"), "{out}");
    assert!(out.contains(r"x\u{1b}[2J: 1"), "{out}");
    assert!(!out.contains('\u{1b}'), "{out}");
}

/// A value is never longer in the table than a short string is, whatever its
/// type: a DbPointer's namespace is cut like any other string.
#[test]
fn a_long_db_pointer_namespace_is_cut() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("table.sdb")).unwrap();
    let namespace = "n".repeat(500);
    execute_command(
        &db,
        &format!(
            r#"put {{"_id": "a", "p": {{"$dbPointer": {{"$ref": "{namespace}", "$id": {{"$oid": "507f1f77bcf86cd799439011"}}}}}}}}"#
        ),
    )
    .unwrap();
    let out = execute_command(&db, "select").unwrap();
    assert!(!out.contains(&"n".repeat(60)), "{out}");
    assert!(
        out.contains("DbPointer(") && out.contains("507f1f77bcf86cd799439011"),
        "{out}"
    );
}
