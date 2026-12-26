//! What recovery tells a program that logs warnings: which database it was and
//! where the bytes are that it cut off. A logger is set once for a process, so
//! this is a test binary of its own.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use bson::doc;
use segmentum::Database;
use tempfile::tempdir;

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Collect;

impl log::Log for Collect {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            WARNINGS.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

fn append(path: &Path, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn a_warning_about_a_cut_tail_names_the_database_and_the_saved_bytes() {
    log::set_logger(&Collect).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let dir = tempdir().unwrap();
    let path = dir.path().join("shop.sdb");
    let db = Database::open(&path).unwrap();
    db.insert(doc! { "_id": "a" }).unwrap();
    let end = db.info().unwrap().file_size_bytes;
    drop(db);
    assert!(WARNINGS.lock().unwrap().is_empty());
    let warning = |open: fn(&Path) -> segmentum::Result<Database>| {
        drop(open(&path).unwrap());
        let mut warnings = std::mem::take(&mut *WARNINGS.lock().unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        warnings.remove(0)
    };
    let name = path.display();

    append(&path, b"a torn write");
    let text = warning(|path| Database::open_read_only(path));
    assert!(
        text.starts_with(&format!("{name}: ignored 12 bytes")),
        "{text}"
    );
    let text = warning(|path| Database::open(path));
    assert!(text.starts_with(&format!("{name}: cut 12 bytes")), "{text}");
    assert!(text.contains(&format!("(offset {end})")), "{text}");
    assert!(text.ends_with(&format!("saved in {name}.torn.")), "{text}");

    append(&path, &[0; 100]);
    let text = warning(|path| Database::open(path));
    assert!(
        text.starts_with(&format!("{name}: cut 100 bytes")),
        "{text}"
    );
    assert!(text.ends_with("They were all zero."), "{text}");
}
