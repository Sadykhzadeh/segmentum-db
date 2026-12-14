//! Arbitrary input lines never panic the command parser: every line is a
//! result, an error or a usage message. The lines are generated from a fixed
//! seed, from pieces that the parsers split on (quotes, braces, whitespace,
//! multi-byte characters), so a failure reproduces.

use segmentum::Database;
use segmentum_cli::commands::execute_command;
use tempfile::tempdir;

/// Commands that touch only the database; `backup`, `export` and `import`
/// would read or write files at whatever path the noise names.
const COMMANDS: &[&str] = &[
    "insert",
    "put",
    "update",
    "delete",
    "select",
    "scan",
    "count",
    "INFO",
    "verify",
    "compact",
    "checkpoint",
    "help",
    "nope",
];

const PIECES: &[&str] = &[
    " ",
    "  ",
    "\t",
    "\"",
    "\\",
    "\\\"",
    "{",
    "}",
    "[",
    "]",
    ":",
    ",",
    "_id",
    "\"_id\"",
    "a",
    "k",
    "1",
    "-1",
    "1e400",
    "null",
    "true",
    "é",
    "€",
    "𝄞",
    "\u{feff}",
    "\u{a0}",
    "{}",
    "{\"_id\": \"x\"}",
    "{\"_id\": 5}",
    "{\"a\": {\"b\": 1}}",
    "\"x y\"",
    "\"\\u00e9\"",
    "\"\\ud800\"",
    "'",
    "#",
    "*",
    "\0",
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
}

#[test]
fn generated_lines_never_panic() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("noise.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut rng = Rng(0x5EED_CAFE_F00D_0001);
    let mut accepted = 0;
    for _ in 0..20_000 {
        let mut line = String::from(COMMANDS[rng.below(COMMANDS.len())]);
        for _ in 0..rng.below(8) {
            line.push_str(PIECES[rng.below(PIECES.len())]);
        }
        // Whatever the outcome, it is an outcome; a panic fails the test and
        // the line is in its message.
        let outcome = std::panic::catch_unwind(|| execute_command(&db, &line).is_ok());
        accepted += usize::from(outcome.unwrap_or_else(|_| panic!("panicked on {line:?}")));
    }
    // Not only errors: a good share of the lines were valid commands.
    assert!(accepted > 1_000, "{accepted} lines accepted");
    assert!(db.count() > 0);
    // The noise wrote real documents; the file is still sound.
    assert!(db.verify().unwrap().is_clean());
}
