//! Index the most recently completed attempts even after
//! the dispatch ledger retires them. Expiration never removes run metadata.
use super::Ledger;
use anyhow::Result;
use rusqlite::Connection;

pub(super) fn index(db: &Connection, ledger: &Ledger) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS completed(
           id INTEGER PRIMARY KEY REFERENCES runs(id), finished INTEGER NOT NULL,
           expired INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS retained ON completed(finished DESC,id DESC)
           WHERE expired=0;
         CREATE TABLE IF NOT EXISTS retention_cursor(
           singleton INTEGER PRIMARY KEY CHECK(singleton=1), upper_id INTEGER NOT NULL);
         INSERT OR IGNORE INTO retention_cursor SELECT 1,coalesce(max(id),0) FROM runs;",
    )?;
    // The ledger gets rewritten when a status is delivered. Never revive
    // expired entries, even if they are still in that ledger.
    let mut add = db.prepare("INSERT OR IGNORE INTO completed(id,finished) VALUES(?1,?2)")?;
    for run in &ledger.runs {
        if !run.phase.active() {
            add.execute((run.id, run.finished.unwrap_or(run.created)))?;
        }
    }
    backfill(db)?;
    Ok(())
}

// A long-running attempt may finish while migrating older history. Keep a
// separate cursor so that an early completion ID cannot skip a whole page.
fn backfill(db: &Connection) -> Result<bool> {
    let high: u64 = db.query_row("SELECT upper_id FROM retention_cursor", [], |row| {
        row.get(0)
    })?;
    if high == 0 {
        return Ok(false);
    }
    let next: u64 = db.query_row(
        "SELECT coalesce((SELECT id FROM runs WHERE id<=?1 ORDER BY id DESC LIMIT 1 OFFSET 128),0)",
        [high],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT OR IGNORE INTO completed(id,finished)
         SELECT id,coalesce(json_extract(summary,'$.finished'),json_extract(summary,'$.created'),0)
         FROM runs WHERE id>?1 AND id<=?2
         AND json_extract(summary,'$.phase') IN ('success','failure','cancelled','error','stale')",
        (next, high),
    )?;
    db.execute("UPDATE retention_cursor SET upper_id=?1", [next])?;
    Ok(next != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Phase, Target, archive};

    #[test]
    fn bounded_migration_preserves_active_and_expired_records() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let db = archive::open(root)?;
        db.execute_batch(
            "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<302)
             INSERT INTO runs SELECT id,json_object('phase','success','created',id) FROM ids;",
        )?;
        let mut ledger = Ledger {
            repo: "demo/app".into(),
            branch: "main".into(),
            runs: vec![],
        };
        let target = Target {
            sha: "a".repeat(40),
            review: None,
        };
        ledger.add(target.clone(), None, None, None)?;
        ledger.runs[0].id = 2;
        ledger.add(target, None, None, None)?;
        let last = 303;
        ledger.runs[1].id = last;
        ledger.get(last)?.phase = Phase::Cancelled;
        ledger.get(last)?.finished = Some(350);
        archive::record(root, &ledger)?;
        let count = || {
            db.query_row("SELECT count(*) FROM completed", [], |row| {
                row.get::<_, u64>(0)
            })
        };
        assert_eq!(count()?, 128);
        db.execute("UPDATE completed SET expired=1 WHERE id=303", [])?;
        let run = ledger.get(2)?;
        run.phase = Phase::Failure;
        run.finished = Some(360);
        archive::record(root, &ledger)?;
        assert_eq!(count()?, 257);
        assert!(!backfill(&db)?);
        assert_eq!(count()?, 303);
        let mut retained = db.prepare(
            "SELECT id FROM completed WHERE expired=0 ORDER BY finished DESC,id DESC LIMIT 3",
        )?;
        let latest = retained
            .query_map([], |row| row.get::<_, u64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(latest, [2, 302, 301]);
        Ok(())
    }
}
