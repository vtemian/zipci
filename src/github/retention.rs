//! Index the most recently completed attempts even after
//! the dispatch ledger retires them. Expiration never removes run metadata.
use super::{Config, Ledger, archive, logs};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS completed(
       id INTEGER PRIMARY KEY REFERENCES runs(id), finished INTEGER NOT NULL,
       expired INTEGER NOT NULL DEFAULT 0);
     CREATE INDEX IF NOT EXISTS retained ON completed(finished DESC,id DESC)
       WHERE expired=0;
     CREATE TABLE IF NOT EXISTS retention_cursor(
       singleton INTEGER PRIMARY KEY CHECK(singleton=1), upper_id INTEGER NOT NULL);";

pub(super) fn index(db: &Connection, ledger: &Ledger) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO retention_cursor SELECT 1,coalesce(max(id),0) FROM runs",
        [],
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

pub(super) fn tick(cfg: &Config) -> Instant {
    let delay = match sweep(cfg) {
        Ok(true) => 1,
        Ok(false) => 60,
        Err(error) => {
            eprintln!("Attempt retention deferred: {error}");
            60
        }
    };
    Instant::now() + Duration::from_secs(delay)
}

// Only the repository worker performs cleanup. Process one attempt per pass.
// Make its outputs unavailable under the same lock used to enqueue retries,
// then release the lock before recursively deleting potentially large trees.
fn sweep(cfg: &Config) -> Result<bool> {
    let keep = cfg.retention_attempts.unwrap_or(100);
    if keep == 0 {
        return Ok(false);
    }
    let mut trash = None;
    let more = cfg.update(|q| {
        let root = super::private_meta(&cfg.state)?;
        ensure!(root.is_dir(), "invalid state directory");
        let db = archive::open(&cfg.state)?;
        let migrating = backfill(&db)?;
        // At most 64 active attempts can pin earlier successes. Look one
        // further so protected attempts cannot block cleanup of older ones.
        let mut candidates = db.prepare(
            "SELECT id FROM completed WHERE expired=0
             AND (finished,id)<(SELECT finished,id FROM completed WHERE expired=0
               ORDER BY finished DESC,id DESC LIMIT 1 OFFSET ?1)
             ORDER BY finished,id LIMIT 65",
        )?;
        let mut rows = candidates.query([keep - 1])?;
        while let Some(row) = rows.next()? {
            let id: u64 = row.get(0)?;
            if q.runs.iter().any(|r| {
                r.phase.active() && (r.id == id || (r.failed_only && r.rerun_of == Some(id)))
            }) {
                continue;
            }
            detach(cfg, &db, &root, id, &mut trash)?;
            db.execute("UPDATE completed SET expired=1 WHERE id=?1", [id])?;
            return Ok(true);
        }
        Ok(migrating)
    })?;
    if let Some(dir) = trash {
        dir.close()?;
    }
    Ok(more)
}

// State is private to the service account. Check every ancestor below it
// without following links and only move directories belonging to known jobs.
fn managed(root: &fs::Metadata, path: &Path, directory: bool) -> Result<bool> {
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    Ok(m.uid() == root.uid()
        && m.dev() == root.dev()
        && if directory {
            m.is_dir()
        } else {
            m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0
        })
}

fn detach(
    cfg: &Config,
    db: &Connection,
    root: &fs::Metadata,
    id: u64,
    trash: &mut Option<tempfile::TempDir>,
) -> Result<()> {
    let run = logs::attempt(&cfg.state, id);
    if !managed(root, &cfg.state.join("attempts"), true)? || !managed(root, &run, true)? {
        return Ok(());
    }
    let logs = run.join("logs");
    let artifacts = run.join("artifacts");
    let has_logs = managed(root, &logs, true)?;
    let has_outputs = managed(root, &artifacts, true)?;
    let remove_log = |path: &Path| -> Result<()> {
        if managed(root, path, false)? {
            fs::remove_file(path)?;
        }
        Ok(())
    };
    if has_logs && managed(root, &logs.join("@runner.gz"), false)? {
        remove_log(&cfg.log(id))?;
        remove_log(&logs.join("@runner.gz"))?;
    }
    let mut jobs = db.prepare("SELECT name FROM jobs WHERE run=?1")?;
    for name in jobs.query_map([id], |row| row.get::<_, String>(0))? {
        let name = name?;
        ensure!(crate::name_ok(&name), "invalid archived job name");
        if has_logs {
            remove_log(&logs.join(format!("{name}.gz")))?;
        }
        if has_outputs && managed(root, &artifacts.join(&name), true)? {
            if trash.is_none() {
                *trash = Some(tempfile::tempdir_in(&cfg.state)?);
            }
            fs::rename(
                artifacts.join(&name),
                trash.as_ref().unwrap().path().join(&name),
            )?;
        }
    }
    // Unknown files may be present. Only remove empty containers.
    if has_logs {
        let _ = fs::remove_dir(logs);
    }
    if has_outputs {
        let _ = fs::remove_dir(artifacts);
    }
    let _ = fs::remove_dir(run);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Phase, Target};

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
            record_only: false,
            last_ping: None,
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

    fn fixture(root: &Path) -> Result<Config> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let cfg: Config = toml::from_str(&format!(
            "repo='demo/app'\nbranch='main'\nlisten='127.0.0.1:8080'\nstate='{}'\nsecret_file='/unused'\ntoken_file='/unused'",
            root.display()
        ))?;
        cfg.update(|q| {
            for _ in 1..=4 {
                let id = q.add(
                    Target {
                        sha: "a".repeat(40),
                        review: None,
                    },
                    None,
                    None,
                    None,
                )?;
                let run = q.get(id)?;
                run.phase = Phase::Failure;
                run.finished = Some(id);
            }
            Ok(())
        })?;
        let db = archive::open(root)?;
        for id in 1..=4 {
            db.execute(
                "INSERT INTO jobs(run,name,needs,status) VALUES (?1,'unit','[]','passed')",
                [id],
            )?;
            logs::append(root, id, "@runner", "runner")?;
            logs::append(root, id, "unit", "test")?;
            let dir = logs::attempt(root, id).join("artifacts/unit");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("result"), "ok")?;
            fs::write(cfg.log(id), "runner")?;
            fs::set_permissions(cfg.log(id), fs::Permissions::from_mode(0o600))?;
        }
        Ok(cfg)
    }

    #[test]
    fn pin_retry_parents_until_terminal_then_keep_metadata() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = fixture(root)?;
        assert!(!sweep(&cfg)?);
        cfg.retention_attempts = Some(0);
        assert!(!sweep(&cfg)?);
        cfg.retention_attempts = Some(1);
        cfg.update(|q| {
            for (id, phase) in [
                (1, Phase::Queued),
                (2, Phase::Running),
                (3, Phase::Cancelling),
            ] {
                let target = q.get(id)?.target.clone();
                let next = q.add(target, None, None, Some(id))?;
                let run = q.get(next)?;
                run.phase = phase;
                run.failed_only = true;
            }
            Ok(())
        })?;
        assert!(!sweep(&cfg)?);
        for id in 1..=4 {
            assert!(
                logs::attempt(root, id)
                    .join("artifacts/unit/result")
                    .is_file()
            );
        }
        cfg.control(5, false, false)?;
        assert!(sweep(&cfg)?);
        assert!(!logs::attempt(root, 1).exists());
        assert!(!cfg.log(1).exists());
        assert_eq!(archive::detail(root, 1)?["jobs"][0]["status"], "passed");
        assert_eq!(archive::detail(root, 1)?["data_expired"], true);
        assert_eq!(archive::detail(root, 2)?["data_expired"], false);
        assert_eq!(logs::page(root, 1, "unit", 0)?.text, logs::EXPIRED);
        assert!(sweep(&cfg)?);
        assert!(!sweep(&cfg)?);
        assert!(logs::attempt(root, 2).exists() && logs::attempt(root, 3).exists());
        assert!(!logs::attempt(root, 4).exists());
        Ok(())
    }

    #[test]
    fn only_known_jobs_are_removed_without_following_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = fixture(root)?;
        cfg.retention_attempts = Some(1);
        let one = logs::attempt(root, 1);
        let two = logs::attempt(root, 2);
        let three = logs::attempt(root, 3);
        let latest = logs::attempt(root, 4);
        fs::rename(&one, root.join("saved"))?;
        symlink(&latest, &one)?;
        fs::rename(two.join("logs"), two.join("saved"))?;
        symlink(latest.join("logs"), two.join("logs"))?;
        fs::rename(two.join("artifacts/unit"), two.join("artifacts/extra"))?;
        symlink(latest.join("artifacts/unit"), two.join("artifacts/unit"))?;
        symlink(&latest, three.join("artifacts/unit/link"))?;
        fs::write(three.join("logs/manual.gz"), "operator data")?;
        fs::write(three.join("notes"), "notes")?;
        for _ in 0..3 {
            assert!(sweep(&cfg)?);
        }
        assert!(!sweep(&cfg)?);
        assert!(latest.join("artifacts/unit/result").is_file());
        assert_eq!(logs::page(root, 4, "unit", 0)?.text, "test");
        assert_eq!(logs::page(root, 1, "unit", 0)?.text, logs::EXPIRED);
        assert!(two.join("artifacts/extra/result").is_file());
        assert!(two.join("artifacts/unit").is_symlink());
        assert!(three.join("logs/manual.gz").is_file());
        assert!(three.join("notes").is_file());
        assert!(!three.join("artifacts/unit").exists());
        Ok(())
    }
}
