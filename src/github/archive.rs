//! The small delivery ledger is authoritative for dispatch. Mirror public run
//! metadata under the same lock, retaining attempts after the ledger rolls over.
use super::{Ledger, Run, private_meta};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde_json::Value;
use std::{
    fs::File,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub(super) fn open(state: &Path) -> Result<Connection> {
    let path = state.join("history.sqlite3");
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    ensure!(private_meta(&path)?.is_file(), "invalid history path");
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY, summary TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS runs_by_sha ON runs(json_extract(summary,'$.target.sha'),id);
         CREATE TABLE IF NOT EXISTS project(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            repo TEXT NOT NULL, branch TEXT NOT NULL);",
    )?;
    db.execute_batch(super::jobs::SCHEMA)?;
    db.execute_batch(super::retention::SCHEMA)?;
    Ok(db)
}

pub(super) fn record(state: &Path, ledger: &Ledger) -> Result<()> {
    let mut db = open(state)?;
    let tx = db.transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO project VALUES (1,?1,?2)",
        [&ledger.repo, &ledger.branch],
    )?;
    let (repo, branch): (String, String) =
        tx.query_row("SELECT repo,branch FROM project", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    ensure!(
        repo == ledger.repo && branch == ledger.branch,
        "history belongs to another project"
    );
    let last: u64 = tx.query_row("SELECT COALESCE(MAX(id),0) FROM runs", [], |row| row.get(0))?;
    ensure!(
        last <= ledger.runs.last().map_or(0, |r| r.id),
        "ledger behind run history"
    );
    {
        let mut insert = tx.prepare(
            "INSERT INTO runs(id,summary) VALUES (?1,?2)
             ON CONFLICT(id) DO UPDATE SET summary=excluded.summary
             WHERE runs.summary<>excluded.summary",
        )?;
        for run in &ledger.runs {
            insert.execute((run.id, run.summary().to_string()))?;
        }
    }
    super::retention::index(&tx, ledger)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn page(state: &Path, before: Option<u64>, sha: Option<&str>) -> Result<Vec<Value>> {
    let db = open(state)?;
    let before = before.unwrap_or(i64::MAX as u64);
    let mut query;
    let mut rows = if let Some(sha) = sha {
        query = db.prepare("SELECT summary FROM runs WHERE id<?1 AND json_extract(summary,'$.target.sha')=?2 ORDER BY id DESC LIMIT 50")?;
        query.query((before, sha))?
    } else {
        query = db.prepare("SELECT summary FROM runs WHERE id<?1 ORDER BY id DESC LIMIT 50")?;
        query.query([before])?
    };
    let mut runs = Vec::new();
    while let Some(row) = rows.next()? {
        runs.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
    }
    Ok(runs)
}

pub(super) fn detail(state: &Path, id: u64) -> Result<Value> {
    let db = open(state)?;
    let (raw, expired): (String, bool) = db
        .query_row(
            "SELECT summary,coalesce(expired,0) FROM runs LEFT JOIN completed USING(id) WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .context("unknown run ID")?;
    let mut result: Value = serde_json::from_str(&raw)?;
    let phase = result["phase"].as_str().context("missing phase")?;
    result["jobs"] = Value::Array(super::jobs::detail(&db, id, phase)?);
    result["data_expired"] = expired.into();
    Ok(result)
}

pub(super) fn attempt(previous: Option<&Run>) -> u64 {
    previous.map_or(1, |r| r.attempt.max(1) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Phase, Target};
    #[test]
    fn history_survives_retirement_and_excludes_delivery_secrets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut q = Ledger {
            record_only: false,
            last_ping: None,
            repo: "demo/app".into(),
            branch: "main".into(),
            runs: vec![],
        };
        for n in 1..=53 {
            let prev = (n > 1).then_some(n - 1);
            let id = q.add(
                Target {
                    sha: "a".repeat(40),
                    review: None,
                },
                Some("secret".into()),
                None,
                prev,
            )?;
            q.get(id)?.phase = Phase::Failure;
        }
        q.get(1)?.target.sha = "b".repeat(40);
        record(root, &q)?;
        q.runs.drain(..50);
        record(root, &q)?;
        let first = page(root, None, None)?;
        assert_eq!(first.len(), 50);
        assert_eq!(first[0]["attempt"], 53);
        let older = page(root, first.last().unwrap()["id"].as_u64(), None)?;
        assert_eq!(older.len(), 3);
        assert_eq!(older[2]["id"], detail(root, 1)?["id"]);
        let sha = "b".repeat(40);
        assert_eq!(page(root, None, Some(&sha))?, vec![older[2].clone()]);
        assert!(page(root, Some(1), Some(&sha))?.is_empty());
        assert!(!older[2].to_string().contains("secret"));
        q.branch = "other".into();
        assert!(record(root, &q).is_err());
        Ok(())
    }
}
