use std::sync::Arc;
use std::thread;

use bson::{Bson, doc};
use segmentum::{Database, DbError, IndexSpec, Result, WriteBatch};

const QUEUED: &str = "queued";

/// Takes the oldest queued job for `worker`, or returns `None` when there is none.
fn claim(db: &Database, worker: i32) -> Result<Option<String>> {
    loop {
        // The first queued job, read from the index without looking at the rest.
        let queued = Bson::from(QUEUED);
        let Some(item) = db
            .scan_index_first("by_status", &queued..=&queued, 1)?
            .next()
        else {
            return Ok(None);
        };
        let (id, _) = item?;
        // Another worker may have taken it since: look again inside update_with,
        // where nobody else can write, and try the next one if so. (A lost race
        // writes the job back as it was.)
        let mut won = false;
        db.update_with(&id, |job| {
            if job.get_str("status").ok() == Some(QUEUED) {
                job.insert("status", "running");
                job.insert("worker", worker);
                won = true;
            }
        })?;
        if won {
            return Ok(Some(id));
        }
    }
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Arc::new(Database::open(dir.path().join("jobs.sdb"))?);

    // The key a producer chooses for a job is unique, so submitting it twice
    // (after a retry, or a restart) leaves one job.
    db.create_index("by_key", IndexSpec::field("key").unique())?;
    db.create_index("by_status", IndexSpec::field("status"))?;

    for round in 0..2 {
        for n in 0..20 {
            let job = doc! { "key": format!("report-{n}"), "status": QUEUED };
            match db.insert(job) {
                Ok(_) => assert_eq!(round, 0),
                Err(DbError::UniqueViolation { .. }) => assert_eq!(round, 1),
                Err(other) => return Err(other),
            }
        }
    }
    assert_eq!(db.count(), 20);

    // Four workers take jobs until the queue is empty. Finishing a job changes
    // its status and records the result in one batch, so after a crash both
    // are there or neither is.
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let db = Arc::clone(&db);
            thread::spawn(move || -> Result<usize> {
                let mut done = 0;
                while let Some(id) = claim(&db, worker)? {
                    let mut job = db.find(&id)?.expect("claimed, so it exists");
                    job.insert("status", "done");
                    let mut batch = WriteBatch::new();
                    batch.update(job);
                    batch.insert(doc! { "_id": format!("result/{id}"), "worker": worker })?;
                    db.commit(batch)?;
                    done += 1;
                }
                Ok(done)
            })
        })
        .collect();
    let mut total = 0;
    for worker in workers {
        total += worker.join().expect("worker panicked")?;
    }

    // Every job ran once: 20 jobs, 20 results, nothing left in any other state.
    assert_eq!(total, 20);
    assert_eq!(db.count_prefix("result/"), 20);
    assert_eq!(db.count_by("by_status", &Bson::from("done"))?, 20);
    assert_eq!(db.count_by("by_status", &Bson::from(QUEUED))?, 0);
    Ok(())
}
