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

/// Lines that are right, for the noise to break.
const LINES: &[&str] = &[
    "select * where a = 1 and ( b.c exists or not k prefix \"x\" ) order by a desc fields a , b.c limit 3",
    "scan \"x\" * where tags contains 1 and _id >= \"a\" order by k limit 2",
    "count x where items any ( k = 1 and a any ( b != null ) ) limit 4",
    "csv select where _id prefix \"x\" fields \"a.b\" . c , tags.0",
    "csv scan x where a < 1.5",
    "group by a.b where a > {\"$oid\":\"507f1f77bcf86cd799439011\"} limit 3",
    "distinct by \"a b\" where a <= true",
    "csv distinct by a",
    "explain select where a >= -1 and a < 7 order by a limit 5",
    "explain delete where a = 1 and k exists",
    "delete where a = 9 and k = \"é\" limit 1",
    "update merge {\"k\":{\"b\":[1]}} where a = 3 or not a exists limit 2",
    "index create by_a on a",
    "index create \"by k\" on \"k\" unique",
    "index drop by_a",
    "indexes",
    "help where",
    "put {\"a\":3,\"k\":\"x\",\"tags\":[1,\"é\"],\"items\":[{\"k\":1}]}",
];

/// The clauses, `any`, quoted names and values: each line is one of `LINES`
/// with a few of its words dropped, doubled, moved, replaced by a word of
/// another line or cut in the middle.
#[test]
fn broken_clauses_never_panic() {
    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("clauses.sdb")).unwrap();
    db.set_sync_on_write(false);
    let words = |line: &str| -> Vec<String> { line.split(' ').map(str::to_string).collect() };
    let vocabulary: Vec<String> = LINES.iter().flat_map(|line| words(line)).collect();
    let mut rng = Rng(0x5EED_CAFE_F00D_0002);
    let (mut accepted, mut refused) = (0, 0);
    for _ in 0..20_000 {
        let mut line = words(LINES[rng.below(LINES.len())]);
        for _ in 0..rng.below(4) {
            // The first word stays, so that the line reaches its command.
            if line.len() < 2 {
                break;
            }
            let at = 1 + rng.below(line.len() - 1);
            match rng.below(5) {
                0 => {
                    line.remove(at);
                }
                1 => line.insert(at, line[at].clone()),
                2 => {
                    let word = line.remove(at);
                    line.insert(1 + rng.below(line.len()), word);
                }
                3 => line[at] = vocabulary[rng.below(vocabulary.len())].clone(),
                _ => {
                    let keep = rng.below(line[at].chars().count() + 1);
                    line[at] = line[at].chars().take(keep).collect();
                }
            }
        }
        let line = line.join([" ", " ", "  ", "\t"][rng.below(4)]);
        let outcome = std::panic::catch_unwind(|| execute_command(&db, &line).is_ok());
        match outcome.unwrap_or_else(|_| panic!("panicked on {line:?}")) {
            true => accepted += 1,
            false => refused += 1,
        }
    }
    // Both sides of the parsers were reached.
    assert!(accepted > 5_000, "{accepted} lines accepted");
    assert!(refused > 2_000, "{refused} lines refused");
    assert!(db.verify().unwrap().is_clean());
}
