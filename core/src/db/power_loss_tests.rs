//! Power loss: a database runs on a disk that is modelled beside the real one.
//! The model keeps apart what was synced and what was only written, and after
//! every single file operation the power goes: what was not synced is lost, or
//! some of it, and so are the names given to files since the directory was last
//! synced. What is left has to open and to hold every commit that had returned.
//!
//! The fault-injection tests cannot see a sync that is missing, because the
//! files they look at are those of a machine that goes on running.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use bson::doc;
use tempfile::tempdir;

use super::*;
use crate::io::Traced;

/// What a disk writes whole or not at all.
const SECTOR: usize = 512;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// A change of a file that no sync has covered yet.
#[derive(Clone)]
enum Unsynced {
    Write { offset: usize, bytes: Vec<u8> },
    SetLen(usize),
}

impl Unsynced {
    /// Makes the change to `content`; of a write only the sectors `keep` says.
    fn apply(&self, content: &mut Vec<u8>, mut keep: impl FnMut() -> bool) {
        match self {
            Unsynced::SetLen(len) => content.resize(*len, 0),
            Unsynced::Write { offset, bytes } => {
                let mut from = 0;
                while from < bytes.len() {
                    // Sectors are those of the file, not of the write.
                    let to = (SECTOR - (offset + from) % SECTOR + from).min(bytes.len());
                    if keep() {
                        let end = offset + to;
                        content.resize(content.len().max(end), 0);
                        content[offset + from..end].copy_from_slice(&bytes[from..to]);
                    }
                    from = to;
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct Node {
    synced: Vec<u8>,
    unsynced: Vec<Unsynced>,
}

impl Node {
    fn content(&self) -> Vec<u8> {
        let mut content = self.synced.clone();
        for change in &self.unsynced {
            change.apply(&mut content, || true);
        }
        content
    }
}

#[derive(Clone)]
enum NameChange {
    Create(PathBuf, usize),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
}

type Names = BTreeMap<PathBuf, usize>;

fn change_name(names: &mut Names, change: &NameChange) {
    match change {
        NameChange::Create(path, node) => {
            names.insert(path.clone(), *node);
        }
        NameChange::Rename(from, to) => {
            if let Some(node) = names.remove(from) {
                names.insert(to.clone(), node);
            }
        }
        NameChange::Remove(path) => {
            names.remove(path);
        }
    }
}

/// The files of one directory, as they are and as they are on the disk.
#[derive(Default)]
struct Disk {
    nodes: Vec<Node>,
    names: Names,
    synced_names: Names,
    unsynced_names: Vec<NameChange>,
    by_inode: HashMap<u64, usize>,
}

/// What a power failure leaves of the changes that were not synced.
#[derive(Clone, Copy, Debug)]
enum Loss {
    /// Nothing at all.
    Everything,
    /// The names, as of a rename that got ahead of the data of its file.
    Data,
    /// The data, as of files whose directory was not written.
    Names,
    /// Nothing is lost: the machine only stopped.
    Nothing,
    /// The first few changes of each file and of the directory, the last of
    /// them in part.
    Suffix,
    /// The first few names, and any of the sectors that were written.
    Sectors,
}

impl Disk {
    /// The disk that holds the files of `dir`, all synced.
    fn of(dir: &Path) -> Disk {
        let mut disk = Disk::default();
        for path in files_in(dir) {
            let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&path).unwrap());
            let node = disk.add(inode);
            disk.nodes[node].synced = fs::read(&path).unwrap();
            disk.names.insert(path.clone(), node);
            disk.synced_names.insert(path, node);
        }
        disk
    }

    fn add(&mut self, inode: u64) -> usize {
        self.nodes.push(Node::default());
        self.by_inode.insert(inode, self.nodes.len() - 1);
        self.nodes.len() - 1
    }

    fn rename(&mut self, change: NameChange) {
        change_name(&mut self.names, &change);
        self.unsynced_names.push(change);
    }

    fn apply(&mut self, operation: &Traced) {
        match operation {
            Traced::Open { path, inode, len } => match self.names.get(path) {
                Some(&node) => {
                    if *len == 0 && !self.nodes[node].content().is_empty() {
                        self.nodes[node].unsynced.push(Unsynced::SetLen(0));
                    }
                }
                // The inode number may have been that of a file that is gone.
                None => {
                    let node = self.add(*inode);
                    self.rename(NameChange::Create(path.clone(), node));
                }
            },
            Traced::Write {
                inode,
                offset,
                bytes,
            } => {
                let node = self.by_inode[inode];
                self.nodes[node].unsynced.push(Unsynced::Write {
                    offset: *offset as usize,
                    bytes: bytes.clone(),
                });
            }
            Traced::SetLen { inode, len } => {
                let node = self.by_inode[inode];
                self.nodes[node]
                    .unsynced
                    .push(Unsynced::SetLen(*len as usize));
            }
            Traced::Sync { inode } => {
                let node = &mut self.nodes[self.by_inode[inode]];
                node.synced = node.content();
                node.unsynced.clear();
            }
            Traced::Rename { from, to } => {
                self.rename(NameChange::Rename(from.clone(), to.clone()));
            }
            Traced::Remove { path } => self.rename(NameChange::Remove(path.clone())),
            Traced::SyncDir => {
                self.synced_names = self.names.clone();
                self.unsynced_names.clear();
            }
        }
    }

    /// Writes what the disk holds after a power failure into `dir`.
    fn fail(&self, loss: Loss, rng: &mut Rng, dir: &Path) {
        let mut names = self.synced_names.clone();
        let kept = match loss {
            Loss::Everything | Loss::Names => 0,
            Loss::Data | Loss::Nothing => self.unsynced_names.len(),
            Loss::Suffix | Loss::Sectors => rng.below(self.unsynced_names.len() + 1),
        };
        for change in &self.unsynced_names[..kept] {
            change_name(&mut names, change);
        }
        for (path, &node) in &names {
            let node = &self.nodes[node];
            let mut content = node.synced.clone();
            match loss {
                Loss::Everything | Loss::Data => {}
                Loss::Names | Loss::Nothing => content = node.content(),
                Loss::Suffix => {
                    let kept = rng.below(node.unsynced.len() + 1);
                    for change in &node.unsynced[..kept] {
                        change.apply(&mut content, || true);
                    }
                    if let Some(torn) = node.unsynced.get(kept) {
                        let mut whole = true;
                        torn.apply(&mut content, || {
                            whole = whole && rng.below(3) > 0;
                            whole
                        });
                    }
                }
                Loss::Sectors => {
                    for change in &node.unsynced {
                        if matches!(change, Unsynced::Write { .. }) || rng.below(2) == 0 {
                            change.apply(&mut content, || rng.below(2) == 0);
                        }
                    }
                }
            }
            fs::write(dir.join(path.file_name().unwrap()), content).unwrap();
        }
    }
}

/// The files in `dir` but for the lock files, which nothing depends on.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_none_or(|ext| ext != "lock"))
        .collect()
}

/// Everything a user can see: the documents, and the names of the indexes.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    documents: BTreeMap<String, Vec<u8>>,
    indexes: Vec<String>,
}

fn seen(db: &Database) -> Seen {
    Seen {
        documents: db
            .scan_prefix("")
            .map(|item| item.unwrap())
            .map(|(id, doc)| (id, doc.to_vec().unwrap()))
            .collect(),
        indexes: db.indexes().into_iter().map(|index| index.name).collect(),
    }
}

type Run = dyn Fn(&Database, &Path);

/// One call on the database.
struct Step {
    name: &'static str,
    /// Once it has returned, it and everything before it is on the disk.
    durable: bool,
    run: Box<Run>,
}

fn step(name: &'static str, run: impl Fn(&Database, &Path) + 'static) -> Step {
    Step {
        name,
        durable: true,
        run: Box::new(run),
    }
}

/// A step that a power failure may undo even after it has returned.
fn unsynced(name: &'static str, run: impl Fn(&Database, &Path) + 'static) -> Step {
    Step {
        durable: false,
        ..step(name, run)
    }
}

/// Opens what a power failure left of the database `name` in `dir`.
fn open_after(dir: &Path, name: &str, what: &str) -> Seen {
    let db = Database::open(dir.join(name))
        .unwrap_or_else(|e| panic!("{what}: {name} does not open: {e}"));
    // A snapshot gets its name when it is on the disk and what it covers is
    // too, so what is found is whole; only that of a file which a compaction
    // or a backup has replaced since is not for this one.
    let ignored = db.open_report().snapshot_ignored.as_deref();
    assert!(
        ignored.is_none_or(|reason| reason.contains("different id")),
        "{what}: the snapshot of {name} was ignored: {ignored:?}"
    );
    let report = db.verify().unwrap();
    assert!(report.is_clean(), "{what}: {report:?}");
    assert!(
        !matches!(report.snapshot, SnapshotStatus::Disagrees { .. }),
        "{what}: {report:?}"
    );
    seen(&db)
}

/// Runs `steps` on the database `db.sdb`, which `prepare` may have put in the
/// directory, fails the power after every file operation, and checks what is
/// left with `check` as well.
fn walk(name: &str, prepare: impl Fn(&Path), steps: Vec<Step>, check: impl Fn(&str, &Path, usize)) {
    // Without a sync between them, commits can reach the disk in any order, and
    // a bad frame before a good one is damage to `open` and not a torn write.
    let in_order = steps.iter().any(|step| !step.durable);
    let dir = tempdir().unwrap();
    prepare(dir.path());
    let mut disk = Disk::of(dir.path());
    let io = Io::default();
    io.start_trace();
    let path = dir.path().join("db.sdb");
    let db = Database::open_through(io.clone(), &path, Options::new()).unwrap();
    // What was visible after each step, and how much had been done by then. The
    // first is the open itself, which changes nothing that can be seen.
    let mut states = vec![seen(&db)];
    let mut ends = vec![io.traced().len()];
    for step in &steps {
        (step.run)(&db, dir.path());
        states.push(seen(&db));
        ends.push(io.traced().len());
    }
    drop(db);
    let trace = io.traced();

    let mut runs = 0;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for point in 0..=trace.len() {
        // The steps that had returned; what the power interrupted is the next.
        let done = ends.iter().filter(|end| **end <= point).count().max(1) - 1;
        let floor = (0..=done)
            .rev()
            .find(|&i| i == 0 || steps[i - 1].durable)
            .unwrap();
        let allowed = &states[floor..=(done + 1).min(steps.len())];
        let mut losses = vec![Loss::Everything, Loss::Data, Loss::Names, Loss::Nothing];
        losses.extend([Loss::Suffix; 3]);
        if !in_order {
            losses.extend([Loss::Sectors; 3]);
        }
        for loss in losses {
            let what = format!(
                "{name}: power lost after operation {point} of {} ({}), {} done, losing {loss:?}",
                trace.len(),
                point.checked_sub(1).map_or("none", |i| kind(&trace[i])),
                done.checked_sub(1).map_or("open", |i| steps[i].name),
            );
            let left = tempdir().unwrap();
            disk.fail(loss, &mut rng, left.path());
            check(&what, left.path(), done);
            let got = open_after(left.path(), "db.sdb", &what);
            assert!(
                allowed.iter().any(|s| s.documents == got.documents),
                "{what}: documents {:?}, expected one of {:?}",
                got.documents.keys(),
                allowed
                    .iter()
                    .map(|s| s.documents.keys())
                    .collect::<Vec<_>>()
            );
            assert!(
                allowed.iter().any(|s| s.indexes == got.indexes),
                "{what}: indexes {:?}",
                got.indexes
            );
            runs += 1;
        }
        if let Some(operation) = trace.get(point) {
            disk.apply(operation);
        }
    }
    println!("{name}: {} operations, {runs} power failures", trace.len());
}

fn kind(operation: &Traced) -> &'static str {
    match operation {
        Traced::Open { .. } => "open",
        Traced::Write { .. } => "write",
        Traced::SetLen { .. } => "set_len",
        Traced::Sync { .. } => "sync",
        Traced::Rename { .. } => "rename",
        Traced::Remove { .. } => "remove",
        Traced::SyncDir => "sync directory",
    }
}

fn nothing(_: &Path) {}

fn no_check(_: &str, _: &Path, _: usize) {}

fn put(db: &Database, id: &str, n: i32) {
    // Over a sector long, so that a frame can be torn in its middle.
    db.put(doc! { "_id": id, "n": n, "pad": "x".repeat(700) })
        .unwrap();
}

#[test]
fn commits_on_a_new_database() {
    walk(
        "commits",
        nothing,
        vec![
            step("put a", |db, _| put(db, "a", 1)),
            step("put b", |db, _| put(db, "b", 1)),
            step("put a again", |db, _| put(db, "a", 2)),
            step("batch", |db, _| {
                let mut batch = WriteBatch::new();
                batch.put(doc! { "_id": "c", "n": 3 }).unwrap();
                batch.put(doc! { "_id": "d", "n": 4 }).unwrap();
                batch.delete("b");
                db.commit(batch).unwrap();
            }),
            step("delete", |db, _| assert!(db.delete("a").unwrap())),
        ],
        no_check,
    );
}

#[test]
fn commits_before_and_after_a_compaction() {
    walk(
        "compaction",
        nothing,
        vec![
            step("put a", |db, _| put(db, "a", 1)),
            step("put a again", |db, _| put(db, "a", 2)),
            step("compact", |db, _| db.compact().unwrap()),
            step("put b", |db, _| put(db, "b", 1)),
            step("delete a", |db, _| assert!(db.delete("a").unwrap())),
            step("compact again", |db, _| db.compact().unwrap()),
            step("put c", |db, _| put(db, "c", 1)),
        ],
        no_check,
    );
}

#[test]
fn commits_that_are_synced_by_a_call_after_them() {
    walk(
        "unsynced commits",
        nothing,
        vec![
            step("put a", |db, _| put(db, "a", 1)),
            unsynced("sync off", |db, _| db.set_sync_on_write(false)),
            unsynced("put b", |db, _| put(db, "b", 1)),
            unsynced("put a again", |db, _| put(db, "a", 2)),
            step("checkpoint", |db, _| db.checkpoint().unwrap()),
            unsynced("put c", |db, _| put(db, "c", 1)),
            step("sync", |db, _| db.sync().unwrap()),
            unsynced("delete c", |db, _| assert!(db.delete("c").unwrap())),
            unsynced("put d", |db, _| put(db, "d", 1)),
            step("compact", |db, _| db.compact().unwrap()),
            unsynced("put e", |db, _| put(db, "e", 1)),
            step("checkpoint again", |db, _| db.checkpoint().unwrap()),
        ],
        no_check,
    );
}

/// The unique index rests on a commit that was not synced when it was made.
#[test]
fn index_definitions() {
    walk(
        "index definitions",
        nothing,
        vec![
            step("put a", |db, _| put(db, "a", 1)),
            step("put b", |db, _| put(db, "b", 1)),
            unsynced("sync off", |db, _| db.set_sync_on_write(false)),
            unsynced("put b apart", |db, _| put(db, "b", 2)),
            step("create unique", |db, _| {
                db.create_index("u", IndexSpec::field("n").unique())
                    .unwrap();
            }),
            step("sync on", |db, _| db.set_sync_on_write(true)),
            step("create another", |db, _| {
                db.create_index("pad", IndexSpec::field("pad")).unwrap();
            }),
            step("put c", |db, _| put(db, "c", 3)),
            step("drop unique", |db, _| assert!(db.drop_index("u").unwrap())),
            // Which the index would have refused.
            step("put d", |db, _| put(db, "d", 3)),
        ],
        no_check,
    );
}

/// A backup, and a second one over it. The first has an index that the documents
/// of the second would break, so data and definitions must not be mixed.
#[test]
fn backups() {
    const FIRST: usize = 3;
    const SECOND: usize = 7;
    walk(
        "backup",
        nothing,
        vec![
            step("put a", |db, _| put(db, "a", 1)),
            step("create unique", |db, _| {
                db.create_index("u", IndexSpec::field("n").unique())
                    .unwrap();
            }),
            step("backup", |db, dir| {
                db.backup(dir.join("copy.sdb")).unwrap();
            }),
            step("drop unique", |db, _| assert!(db.drop_index("u").unwrap())),
            step("put b", |db, _| put(db, "b", 1)),
            step("create another", |db, _| {
                db.create_index("n", IndexSpec::field("n")).unwrap();
            }),
            step("backup again", |db, dir| {
                db.backup(dir.join("copy.sdb")).unwrap();
            }),
        ],
        |what, dir, done| {
            if !dir.join("copy.sdb").exists() {
                assert!(done < FIRST, "{what}: the backup is gone");
                return;
            }
            let copy = open_after(dir, "copy.sdb", what);
            let ids: Vec<&str> = copy.documents.keys().map(String::as_str).collect();
            let index = copy.indexes.first().map(String::as_str);
            match done {
                SECOND => assert_eq!((&ids[..], index), (&["a", "b"][..], Some("n")), "{what}"),
                // Its definitions are the last thing a copy gets.
                _ if ids == ["a", "b"] => {
                    assert!(done == SECOND - 1 && index != Some("u"), "{what}");
                }
                _ => {
                    assert_eq!(ids, ["a"], "{what}");
                    let named = (FIRST..SECOND - 1).contains(&done);
                    assert!(index == Some("u") || !named, "{what}: {index:?}");
                }
            }
        },
    );
}

/// The bytes that recovery cuts off are on the disk elsewhere before they are
/// cut.
#[test]
fn a_torn_tail_is_saved_before_it_is_cut() {
    let base = {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sdb");
        let db = Database::open(&path).unwrap();
        put(&db, "a", 1);
        drop(db);
        fs::read(&path).unwrap()
    };
    let tail: Vec<u8> = (0..1500).map(|i| (i % 251) as u8 + 1).collect();
    let torn = [&base[..], &tail].concat();
    let end = base.len();
    let saved = tail.clone();
    walk(
        "torn tail",
        move |dir| fs::write(dir.join("db.sdb"), &torn).unwrap(),
        vec![step("put b", |db, _| put(db, "b", 1))],
        move |what, dir, _| {
            let log = fs::read(dir.join("db.sdb")).unwrap();
            if log[end..].starts_with(&saved) {
                return;
            }
            let sidecar = fs::read(dir.join("db.sdb.torn")).unwrap_or_default();
            assert!(sidecar == saved, "{what}: the torn tail is lost");
        },
    );
}
