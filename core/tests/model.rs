//! Model test: a deterministic pseudo-random sequence of inserts, updates,
//! puts, deletes, batches (valid and invalid), compactions and reopens, mirrored in
//! a `BTreeMap` and compared after every step.

mod common;

use std::collections::btree_map::Entry;
use std::fs;
use std::ops::Bound;
use std::path::PathBuf;

use bson::{Document, doc};
use common::{Rng, State, bytes_of, state_of};
use segmentum::{Database, DbError, Options, WriteBatch};
use tempfile::{TempDir, tempdir};

const ID_POOL: u64 = 24;

struct Harness {
    _dir: TempDir,
    path: PathBuf,
    db: Option<Database>,
    model: State,
    rng: Rng,
    counter: i64,
    sync: bool,
    /// Decides the snapshot actions (checkpoints and the ways of reopening),
    /// separately from `rng` so that the operation sequence of each seed is
    /// the one the model test always had.
    snap_rng: Rng,
    /// Decides which inserts and updates are made as puts instead, on its own
    /// for the same reason.
    put_rng: Rng,
    /// Picks which updates go through `update_with`, apart from `rng`, so
    /// that the main sequence of a seed stays what it was.
    with_rng: Rng,
}

impl Harness {
    fn new(seed: u64, sync: bool) -> Self {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model.sdb");
        let db = Database::open(&path).unwrap();
        db.set_sync_on_write(sync);
        Harness {
            _dir: dir,
            path,
            db: Some(db),
            model: State::new(),
            rng: Rng::new(seed),
            counter: 0,
            sync,
            snap_rng: Rng::new(seed ^ 0x5EED_5EED),
            put_rng: Rng::new(seed ^ 0x0BAD_CAFE),
            with_rng: Rng::new(seed ^ 0x5EED_0F0F),
        }
    }

    fn db(&mut self) -> &mut Database {
        self.db.as_mut().unwrap()
    }

    fn file_len(&self) -> u64 {
        fs::metadata(&self.path).unwrap().len()
    }

    fn pick_id(&mut self) -> String {
        format!("id-{}", self.rng.below(ID_POOL))
    }

    fn make_doc(&mut self, id: &str) -> Document {
        self.counter += 1;
        let pad = match self.rng.below(20) {
            0 => 3000,
            1..=6 => 0,
            _ => self.rng.below(120) as usize,
        };
        doc! { "_id": id, "n": self.counter, "pad": "p".repeat(pad) }
    }

    fn step(&mut self) {
        // Compact after commits too, so that the policy runs among everything
        // else (and again after every reopen, which resets it to the default).
        self.db()
            .set_auto_compaction(Some(segmentum::CompactionPolicy::new(0.4, 3000)));
        let roll = self.rng.below(100);
        match roll {
            0..=27 => self.insert(),
            28..=45 => self.update(),
            46..=58 => self.delete(),
            59..=84 => self.batch(),
            85..=87 => self.compact(),
            88..=92 => self.reopen(),
            93..=95 => self.verify(),
            96 => {
                // An empty batch writes nothing.
                let len = self.file_len();
                self.db().commit(WriteBatch::new()).unwrap();
                assert_eq!(self.file_len(), len);
            }
            _ => self.insert_without_id(),
        }
    }

    /// One time in four, an insert or an update is made as a put.
    fn as_put(&mut self) -> bool {
        self.put_rng.below(4) == 0
    }

    /// A put never fails: the model gets the document whether the id existed.
    fn put(&mut self, id: String, doc: Document) {
        assert_eq!(self.db().put(doc.clone()).unwrap(), id);
        self.model.insert(id, bytes_of(&doc));
    }

    fn insert(&mut self) {
        let id = self.pick_id();
        let doc = self.make_doc(&id);
        if self.as_put() {
            return self.put(id, doc);
        }
        let len = self.file_len();
        let result = self.db().insert(doc.clone());
        match self.model.entry(id.clone()) {
            Entry::Occupied(_) => {
                assert!(
                    matches!(result, Err(DbError::AlreadyExists(_))),
                    "{result:?}"
                );
                assert_eq!(self.file_len(), len, "a failed insert wrote bytes");
            }
            Entry::Vacant(slot) => {
                assert_eq!(result.unwrap(), id);
                slot.insert(bytes_of(&doc));
            }
        }
    }

    fn insert_without_id(&mut self) {
        self.counter += 1;
        let doc = doc! { "n": self.counter };
        let id = self.db().insert(doc.clone()).unwrap();
        let stored = self.db().find(&id).unwrap().unwrap();
        assert_eq!(stored.get_i64("n").unwrap(), self.counter);
        self.model.insert(id, bytes_of(&stored));
    }

    fn update(&mut self) {
        let id = self.pick_id();
        let doc = self.make_doc(&id);
        if self.as_put() {
            return self.put(id, doc);
        }
        let len = self.file_len();
        if self.with_rng.below(3) == 0 {
            // The closure replaces the stored document; it is not called for
            // a missing id.
            let replacement = doc.clone();
            let found = self
                .db()
                .update_with(&id, |stored| *stored = replacement)
                .unwrap();
            assert_eq!(found, self.model.contains_key(&id));
            if found {
                self.model.insert(id, bytes_of(&doc));
            } else {
                assert_eq!(self.file_len(), len);
            }
            return;
        }
        let result = self.db().update(doc.clone());
        match self.model.entry(id) {
            Entry::Occupied(mut slot) => {
                result.unwrap();
                slot.insert(bytes_of(&doc));
            }
            Entry::Vacant(_) => {
                assert!(matches!(result, Err(DbError::NotFound(_))), "{result:?}");
                assert_eq!(self.file_len(), len);
            }
        }
    }

    fn delete(&mut self) {
        let id = self.pick_id();
        let existed = self.model.remove(&id).is_some();
        assert_eq!(self.db().delete(&id).unwrap(), existed);
    }

    fn batch(&mut self) {
        let count = 1 + self.rng.below(6) as usize;
        let mut plan: Vec<String> = Vec::new();
        let mut batch = WriteBatch::new();
        // The model as the batch's own earlier operations leave it, and the
        // first operation that must be rejected, if any.
        let mut after = self.model.clone();
        let mut first_error: Option<usize> = None;

        for index in 0..count {
            let id = self.pick_id();
            let exists = after.contains_key(&id);
            let kind = self.rng.below(3);
            if kind < 2 && self.as_put() {
                let doc = self.make_doc(&id);
                batch.put(doc.clone()).unwrap();
                if first_error.is_none() {
                    after.insert(id.clone(), bytes_of(&doc));
                }
                plan.push(format!("put {id}"));
                continue;
            }
            match kind {
                0 => {
                    let doc = self.make_doc(&id);
                    batch.insert(doc.clone()).unwrap();
                    if exists {
                        first_error.get_or_insert(index);
                    } else if first_error.is_none() {
                        after.insert(id.clone(), bytes_of(&doc));
                    }
                    plan.push(format!("insert {id}"));
                }
                1 => {
                    let doc = self.make_doc(&id);
                    batch.update(doc.clone());
                    if !exists {
                        first_error.get_or_insert(index);
                    } else if first_error.is_none() {
                        after.insert(id.clone(), bytes_of(&doc));
                    }
                    plan.push(format!("update {id}"));
                }
                _ => {
                    batch.delete(id.clone());
                    if !exists {
                        first_error.get_or_insert(index);
                    } else if first_error.is_none() {
                        after.remove(&id);
                    }
                    plan.push(format!("delete {id}"));
                }
            }
        }

        let len = self.file_len();
        let result = self.db().commit(batch);
        match first_error {
            None => {
                result.unwrap_or_else(|e| panic!("valid batch {plan:?} failed: {e}"));
                self.model = after;
            }
            Some(index) => {
                match result {
                    Err(DbError::BatchOperation { index: got, .. }) => {
                        assert_eq!(got, index, "plan {plan:?}")
                    }
                    other => panic!("batch {plan:?} should fail at {index}, got {other:?}"),
                }
                assert_eq!(self.file_len(), len, "a rejected batch wrote bytes");
            }
        }
    }

    fn compact(&mut self) {
        self.db().compact().unwrap();
    }

    fn reopen(&mut self) {
        self.db = None;
        let db = Database::open(&self.path).unwrap();
        // Alternate the durability mode now and then; the format is the same.
        if self.rng.below(4) == 0 {
            self.sync = !self.sync;
        }
        db.set_sync_on_write(self.sync);
        self.db = Some(db);
    }

    /// After a step: now and then write a snapshot, and now and then reopen the
    /// database in one of three ways. Whatever way it was opened, the state
    /// has to be the model's (`check` follows).
    fn snapshot_action(&mut self) {
        match self.snap_rng.below(30) {
            0 | 1 => self.db().checkpoint().unwrap(),
            2 => {
                // A checkpoint, then a reopen that has to use it and read no frame.
                self.db().checkpoint().unwrap();
                self.db = None;
                let db = Database::open(&self.path).unwrap();
                let report = db.open_report();
                assert_eq!(report.snapshot_offset, Some(self.file_len()));
                assert_eq!(report.frames_replayed, 0);
                db.set_sync_on_write(self.sync);
                self.db = Some(db);
            }
            3 => {
                // A reopen without a checkpoint: whichever snapshot is there,
                // possibly an old one, plus the frames after it.
                self.db = None;
                let db = Database::open(&self.path).unwrap();
                db.set_sync_on_write(self.sync);
                self.db = Some(db);
            }
            4 => {
                // A reopen that ignores the snapshot altogether.
                self.db = None;
                let db = Database::open_with(&self.path, Options::new().full_walk(true)).unwrap();
                assert!(db.open_report().snapshot_offset.is_none());
                db.set_sync_on_write(self.sync);
                self.db = Some(db);
            }
            5 => {
                // Close, which writes a snapshot, and open again.
                let db = self.db.take().unwrap();
                db.close().unwrap();
                let db = Database::open(&self.path).unwrap();
                assert_eq!(db.open_report().frames_replayed, 0);
                db.set_sync_on_write(self.sync);
                self.db = Some(db);
            }
            6 => {
                // Delete a prefix.
                let prefixes = ["id-1", "id-2", "id-", "x", "id-23", "id-9"];
                let prefix = prefixes[self.snap_rng.below(prefixes.len() as u64) as usize];
                let want = self.model.keys().filter(|k| k.starts_with(prefix)).count();
                assert_eq!(self.db().delete_prefix(prefix).unwrap(), want, "{prefix:?}");
                self.model.retain(|k, _| !k.starts_with(prefix));
            }
            7 => {
                // Delete a range, of any of the forms, possibly backwards.
                let ends = [
                    "", "id-", "id-0", "id-1", "id-12", "id-2", "id-5", "id-9", "z",
                ];
                let a = ends[self.snap_rng.below(ends.len() as u64) as usize];
                let b = ends[self.snap_rng.below(ends.len() as u64) as usize];
                let low = match self.snap_rng.below(3) {
                    0 => Bound::Included(a),
                    1 => Bound::Excluded(a),
                    _ => Bound::Unbounded,
                };
                let high = match self.snap_rng.below(3) {
                    0 => Bound::Included(b),
                    1 => Bound::Excluded(b),
                    _ => Bound::Unbounded,
                };
                let inside = |id: &str| {
                    (match low {
                        Bound::Included(l) => id >= l,
                        Bound::Excluded(l) => id > l,
                        Bound::Unbounded => true,
                    }) && (match high {
                        Bound::Included(h) => id <= h,
                        Bound::Excluded(h) => id < h,
                        Bound::Unbounded => true,
                    })
                };
                // A backwards range is empty, whatever `inside` says of it.
                let backwards = match (low, high) {
                    (Bound::Included(l), Bound::Included(h))
                    | (Bound::Included(l), Bound::Excluded(h))
                    | (Bound::Excluded(l), Bound::Included(h)) => l > h,
                    (Bound::Excluded(l), Bound::Excluded(h)) => l >= h,
                    _ => false,
                };
                let want = if backwards {
                    0
                } else {
                    self.model.keys().filter(|k| inside(k)).count()
                };
                assert_eq!(
                    self.db().delete_range((low, high)).unwrap(),
                    want,
                    "{low:?} {high:?}"
                );
                if !backwards {
                    self.model.retain(|k, _| !inside(k));
                }
            }
            _ => {}
        }
    }

    fn verify(&mut self) {
        let report = self.db().verify().unwrap();
        assert!(report.is_clean(), "{report:?}");
        // A snapshot that exists never disagrees with the log.
        assert!(
            !matches!(report.snapshot, segmentum::SnapshotStatus::Disagrees { .. }),
            "{report:?}"
        );
        assert_eq!(report.verified_bytes, report.file_size_bytes);
        let live = self.model.len() as u64;
        assert!(report.puts >= live);
        let info = self.db().info().unwrap();
        assert!(info.estimated_compacted_size <= info.file_size_bytes);
    }

    /// The model's entries whose id passes `keep`, as the scans return them.
    fn expected(&self, keep: impl Fn(&str) -> bool) -> Vec<(String, Vec<u8>)> {
        self.model
            .iter()
            .filter(|(id, _)| keep(id))
            .map(|(id, bytes)| (id.clone(), bytes.clone()))
            .collect()
    }

    /// Prefix scans, ranges, id lists and counts against the model, in both
    /// directions, with the last-n variants and with the sizes.
    fn check_scans(&mut self, step: usize) {
        fn read(
            scan: impl Iterator<Item = segmentum::Result<(String, Document)>>,
        ) -> Vec<(String, Vec<u8>)> {
            scan.map(|item| {
                let (id, doc) = item.unwrap();
                (id, bytes_of(&doc))
            })
            .collect()
        }
        /// Read from the back, and put in key order again for comparing.
        fn read_rev(scan: segmentum::Scan) -> Vec<(String, Vec<u8>)> {
            let mut items = read(scan.rev());
            items.reverse();
            items
        }
        fn sizes(want: &[(String, Vec<u8>)]) -> Vec<(String, u32)> {
            want.iter()
                .map(|(id, bytes)| (id.clone(), bytes.len() as u32))
                .collect()
        }
        fn last(want: &[(String, Vec<u8>)], n: usize) -> Vec<(String, Vec<u8>)> {
            want[want.len().saturating_sub(n)..].to_vec()
        }

        for prefix in [
            "", "id-", "id-1", "id-2", "id-23", "id-9", "i", "x", "id-1x",
        ] {
            let want = self.expected(|id| id.starts_with(prefix));
            let ids: Vec<String> = want.iter().map(|(id, _)| id.clone()).collect();
            let db = self.db();
            assert_eq!(
                read(db.scan_prefix(prefix)),
                want,
                "scan {prefix:?}, step {step}"
            );
            assert_eq!(
                db.ids_with_prefix(prefix),
                ids,
                "ids {prefix:?}, step {step}"
            );
            assert_eq!(
                db.count_prefix(prefix),
                ids.len(),
                "count {prefix:?}, step {step}"
            );
            assert_eq!(read_rev(db.scan_prefix(prefix)), want, "rev {prefix:?}");
            assert_eq!(
                db.scan_prefix(prefix).ids_and_sizes().collect::<Vec<_>>(),
                sizes(&want),
                "sizes {prefix:?}, step {step}"
            );
            for n in [0, 1, 3, 100] {
                assert_eq!(
                    read(db.scan_prefix_last(prefix, n)),
                    last(&want, n),
                    "last {n} of {prefix:?}, step {step}"
                );
            }
        }

        // Ends are ids, near ids, or beyond them; the pair may be backwards. A
        // generator of its own keeps the operation sequence of each seed as it was.
        let mut rng = Rng::new(step as u64 * 7919 + 13);
        let ends = [
            "", "id-", "id-0", "id-1", "id-12", "id-2", "id-5", "id-9", "id-99", "z",
        ];
        for _ in 0..4 {
            let a = ends[rng.below(ends.len() as u64) as usize].to_string();
            let b = ends[rng.below(ends.len() as u64) as usize].to_string();
            let low = match rng.below(3) {
                0 => Bound::Included(a.as_str()),
                1 => Bound::Excluded(a.as_str()),
                _ => Bound::Unbounded,
            };
            let high = match rng.below(3) {
                0 => Bound::Included(b.as_str()),
                1 => Bound::Excluded(b.as_str()),
                _ => Bound::Unbounded,
            };
            let want = self.expected(|id| {
                (match low {
                    Bound::Included(l) => id >= l,
                    Bound::Excluded(l) => id > l,
                    Bound::Unbounded => true,
                }) && (match high {
                    Bound::Included(h) => id <= h,
                    Bound::Excluded(h) => id < h,
                    Bound::Unbounded => true,
                })
            });
            let db = self.db();
            assert_eq!(
                read(db.range((low, high))),
                want,
                "range {low:?} {high:?}, step {step}"
            );
            assert_eq!(read_rev(db.range((low, high))), want, "rev range");
            let mut back: Vec<_> = db.range((low, high)).ids_and_sizes().rev().collect();
            back.reverse();
            assert_eq!(
                back,
                sizes(&want),
                "sizes of range {low:?} {high:?}, step {step}"
            );
            let n = rng.below(5) as usize;
            assert_eq!(
                read(db.range_last((low, high), n)),
                last(&want, n),
                "last {n} of range {low:?} {high:?}, step {step}"
            );
        }
        let want = self.expected(|id| ("id-1".."id-2").contains(&id));
        assert_eq!(read(self.db().range("id-1".."id-2")), want, "step {step}");
        let want = self.expected(|id| ("id-1"..="id-2").contains(&id));
        assert_eq!(read(self.db().range("id-1"..="id-2")), want, "step {step}");
        let want = self.expected(|_| true);
        assert_eq!(read(self.db().range(..)), want, "step {step}");
    }

    /// `contains` and `get_many` against the model, with ids in an order of
    /// their own, some repeated and some that are not there.
    fn check_point_reads(&mut self, step: usize) {
        let mut rng = Rng::new(step as u64 * 104_729 + 5);
        let ids: Vec<String> = (0..12)
            .map(|_| format!("id-{}", rng.below(ID_POOL + 6)))
            .collect();
        let want: Vec<Option<Vec<u8>>> = ids.iter().map(|id| self.model.get(id).cloned()).collect();
        let db = self.db();
        for (id, want) in ids.iter().zip(&want) {
            assert_eq!(
                db.contains(id),
                want.is_some(),
                "contains {id}, step {step}"
            );
        }
        let got: Vec<Option<Vec<u8>>> = db
            .get_many(&ids)
            .unwrap()
            .iter()
            .map(|doc| doc.as_ref().map(bytes_of))
            .collect();
        assert_eq!(got, want, "get_many {ids:?}, step {step}");
        assert!(db.get_many::<&str>(&[]).unwrap().is_empty());
    }

    fn check(&mut self, step: usize) {
        let state = state_of(self.db());
        assert_eq!(state, self.model, "state differs after step {step}");
        assert_eq!(self.db().count(), self.model.len());
        let expected: Vec<String> = self.model.keys().cloned().collect();
        assert_eq!(self.db().list(), expected);
        let all = self.db().get_all_documents().unwrap();
        assert_eq!(all.len(), self.model.len());
        self.check_scans(step);
        self.check_point_reads(step);
    }
}

fn run(seed: u64, steps: usize, sync: bool) {
    let mut h = Harness::new(seed, sync);
    for step in 0..steps {
        h.step();
        h.snapshot_action();
        h.check(step);
    }
    // Finish with a reopen and a compaction and compare once more.
    h.reopen();
    h.check(steps);
    h.compact();
    h.check(steps + 1);
    h.reopen();
    h.check(steps + 2);
    h.verify();
}

#[test]
fn model_seed_1() {
    run(1, 4000, false);
}

#[test]
fn model_seed_2() {
    run(0x9E37_79B9_7F4A_7C15, 4000, false);
}

#[test]
fn model_seed_3() {
    run(20_261_114, 4000, false);
}

#[test]
fn model_seed_4() {
    run(0xDEAD_BEEF, 4000, false);
}

#[test]
fn model_with_fsync_on_every_commit() {
    run(77, 600, true);
}
