//! Record scheduler decisions as they happen, including jobs that never ran.
use super::archive;
use crate::{Pipeline, Product};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS jobs(
        run INTEGER NOT NULL REFERENCES runs(id), name TEXT NOT NULL, needs TEXT NOT NULL,
        status TEXT NOT NULL, worker TEXT, elapsed_ms INTEGER, reason TEXT,
        object TEXT, source_run INTEGER, PRIMARY KEY(run,name));
     CREATE TABLE IF NOT EXISTS snapshots(
        run INTEGER NOT NULL REFERENCES runs(id), name TEXT NOT NULL, recipe TEXT NOT NULL,
        digest TEXT, PRIMARY KEY(run,name));
     CREATE INDEX IF NOT EXISTS producers ON jobs(name,object,run) WHERE status='passed';";

pub(crate) struct Recorder {
    db: Connection,
    id: u64,
    retry: Option<(u64, PathBuf)>,
}

pub(crate) fn context() -> Result<Option<(PathBuf, u64)>> {
    let Some(state) = env::var_os("ZIPCI_RUN_STATE") else {
        return Ok(None);
    };
    let id = env::var("ZIPCI_RUN_ID")?.parse()?;
    Ok(Some((state.into(), id)))
}

// Publish a complete copy for the attempt. A failed job never contributes
// to the result cache, even when it emits test XML or screenshots.
pub(crate) fn export(name: &str, output: &Path) -> Result<()> {
    let Some((state, id)) = context()? else {
        return Ok(());
    };
    ensure!(crate::name_ok(name), "invalid job name");
    let run = super::logs::attempt(&state, id);
    let artifacts = run.join("artifacts");
    std::fs::create_dir_all(&artifacts)?;
    let tmp = tempfile::tempdir_in(&run)?;
    let copy = tmp.path().join("outputs");
    crate::wire::copy_tree_cache(output, &copy)?;
    std::fs::rename(copy, artifacts.join(name))?;
    Ok(())
}

impl Recorder {
    pub(crate) fn begin(pipeline: &Pipeline, commit: &str) -> Result<Option<Self>> {
        let Some((state, id)) = context()? else {
            return Ok(None);
        };
        let run = archive::detail(&state, id)?;
        ensure!(
            run["phase"] == "running" && run["target"]["sha"] == commit,
            "run identity mismatch"
        );
        let mut db = archive::open(&state)?;
        let tx = db.transaction()?;
        for (name, job) in &pipeline.jobs {
            tx.execute(
                "INSERT INTO jobs(run,name,needs,status) VALUES (?1,?2,?3,'pending')",
                (id, name, serde_json::to_string(&job.needs)?),
            )?;
        }
        tx.commit()?;
        let retry = if run["failed_only"] == true {
            let parent = run["rerun_of"].as_u64().context("missing retry parent")?;
            Some((
                parent,
                super::logs::attempt(&state, parent).join("artifacts"),
            ))
        } else {
            None
        };
        Ok(Some(Self { db, id, retry }))
    }

    pub(crate) fn retrying(&self) -> bool {
        self.retry.is_some()
    }

    // A hit published after the failure must not turn a requested retry
    // green without executing the failed command. Interrupted jobs can
    // remain "running" in storage and are shown as failed in history.
    pub(crate) fn must_execute(&self, name: &str) -> Result<bool> {
        let Some((parent, _)) = &self.retry else {
            return Ok(false);
        };
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE run=?1 AND name=?2
             AND status IN ('failed','running'))",
            (parent, name),
            |r| r.get(0),
        )?)
    }

    // Only the explicit retry of this attempt may use its successful
    // siblings. This is separate from publishing an ordinary cache entry.
    pub(crate) fn prepare(&self, name: &str, key: &str) -> Result<Option<Product>> {
        self.db.execute(
            "INSERT INTO snapshots(run,name,recipe) VALUES (?1,?2,?3)",
            (self.id, name, key),
        )?;
        let Some((parent, dir)) = &self.retry else {
            return Ok(None);
        };
        let digest: Option<String> = self
            .db
            .query_row(
                "SELECT digest FROM snapshots JOIN jobs USING(run,name)
             WHERE run=?1 AND name=?2 AND recipe=?3 AND digest IS NOT NULL
             AND status IN ('passed','cached')
             AND NOT EXISTS (SELECT 1 FROM completed WHERE id=?1 AND expired=1)",
                (parent, name, key),
                |row| row.get(0),
            )
            .optional()?;
        let Some(digest) = digest else {
            return Ok(None);
        };
        let path = dir.join(name);
        if !path.try_exists()? || crate::wire::tree_digest(&path)? != digest {
            return Ok(None);
        }
        Ok(Some(Product { path, digest }))
    }

    pub(crate) fn running(&self, name: &str, worker: Option<&str>, reason: &Value) -> Result<()> {
        let summary = reason["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        self.db.execute(
            "UPDATE jobs SET status='running', worker=?3, reason=?4
            WHERE run=?1 AND name=?2",
            (self.id, name, worker, summary),
        )?;
        Ok(())
    }

    pub(crate) fn finish(
        &self,
        name: &str,
        ms: u64,
        product: Option<&Product>,
        hit: Option<&str>,
    ) -> Result<()> {
        if let Some(p) = product {
            export(name, &p.path)?;
            self.db.execute(
                "UPDATE snapshots SET digest=?3 WHERE run=?1 AND name=?2",
                (self.id, name, &p.digest),
            )?;
        }
        // Use the actual object path, not a digest of the outputs. Distinct
        // tests often have identical empty outputs. Paths include PR scope.
        let object = product
            .and_then(|p| p.path.parent())
            .filter(|p| p.parent().and_then(Path::file_name) == Some("objects".as_ref()))
            .and_then(Path::to_str);
        let source: Option<u64> = if hit == Some("previous attempt") {
            self.retry.as_ref().map(|(id, _)| *id)
        } else if hit.is_some() {
            self.db
                .query_row(
                    "SELECT run FROM jobs WHERE run<?1 AND name=?2 AND object=?3
                AND status='passed' ORDER BY run DESC LIMIT 1",
                    (self.id, name, object),
                    |r| r.get(0),
                )
                .optional()?
        } else {
            None
        };
        let status = if hit.is_some() {
            "cached"
        } else if product.is_some() {
            "passed"
        } else {
            "failed"
        };
        self.db.execute(
            "UPDATE jobs SET status=?3,elapsed_ms=?4,object=?5,source_run=?6,
            reason=coalesce(?7,reason) WHERE run=?1 AND name=?2",
            (self.id, name, status, ms, object, source, hit),
        )?;
        Ok(())
    }
}

pub(super) fn detail(db: &Connection, id: u64, phase: &str) -> Result<Vec<Value>> {
    let mut list = Vec::new();
    let mut q = db.prepare(
        "SELECT name,needs,status,worker,elapsed_ms,reason,source_run
        FROM jobs WHERE run=?1 ORDER BY name",
    )?;
    let mut rows = q.query([id])?;
    while let Some(row) = rows.next()? {
        let mut status: String = row.get(2)?;
        let mut reason: Option<String> = row.get(5)?;
        if !matches!(phase, "queued" | "running" | "cancelling") {
            match status.as_str() {
                "pending" => {
                    status = "blocked".into();
                    reason = Some("The run stopped before this job started".into());
                }
                "running" => {
                    status = if phase == "cancelled" {
                        "cancelled"
                    } else {
                        "failed"
                    }
                    .into();
                    reason = Some("The runner stopped before reporting a result".into());
                }
                _ => {}
            }
        }
        list.push(json!({
            "name":row.get::<_,String>(0)?,
            "needs":serde_json::from_str::<Vec<String>>(&row.get::<_,String>(1)?).context("invalid stored dependencies")?,
            "status":status,"worker":row.get::<_,Option<String>>(3)?,
            "elapsed_ms":row.get::<_,Option<u64>>(4)?,
            "reason":reason,"source_run":row.get::<_,Option<u64>>(6)?
        }));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_require_success_and_verified_unchanged_inputs_and_outputs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = archive::open(temp.path())?;
        let dir = temp.path().join("unit");
        std::fs::create_dir(&dir)?;
        let digest = crate::wire::tree_digest(&dir)?;
        for id in 1..=6 {
            db.execute("INSERT INTO runs(id,summary) VALUES (?1,'{}')", [id])?;
        }
        db.execute(
            "INSERT INTO snapshots VALUES (1,'unit','recipe',?1)",
            [digest],
        )?;
        db.execute(
            "INSERT INTO jobs(run,name,needs,status) VALUES (1,'unit','[]','passed')",
            [],
        )?;
        let mut rec = Recorder {
            db,
            id: 2,
            retry: Some((1, temp.path().into())),
        };
        assert!(!rec.must_execute("unit")?);
        assert!(rec.prepare("unit", "recipe")?.is_some());
        rec.id = 3;
        assert!(rec.prepare("unit", "changed")?.is_none());
        rec.id = 4;
        rec.db.execute("UPDATE jobs SET status='running'", [])?;
        assert!(rec.must_execute("unit")?);
        rec.db.execute("UPDATE jobs SET status='failed'", [])?;
        assert!(rec.must_execute("unit")?);
        assert!(rec.prepare("unit", "recipe")?.is_none());
        rec.id = 5;
        rec.db.execute("UPDATE jobs SET status='passed'", [])?;
        rec.db.execute("INSERT INTO completed VALUES(1,1,1)", [])?;
        assert!(rec.prepare("unit", "recipe")?.is_none());
        rec.db.execute("UPDATE completed SET expired=0", [])?;
        rec.id = 6;
        std::fs::write(dir.join("data"), "changed")?;
        assert!(rec.prepare("unit", "recipe")?.is_none());
        Ok(())
    }

    #[test]
    fn exact_object_origin_only_and_interrupted_jobs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = archive::open(temp.path())?;
        for id in 1..=4 {
            db.execute("INSERT INTO runs(id,summary) VALUES (?1,'{}')", [id])?;
            db.execute(
                "INSERT INTO jobs(run,name,needs,status) VALUES (?1,'test','[]','pending')",
                [id],
            )?;
        }
        let mut rec = Recorder {
            db,
            id: 1,
            retry: None,
        };
        let product = |scope: &str| Product {
            path: PathBuf::from(scope).join("objects/key/outputs"),
            digest: "same".into(),
        };
        rec.finish("test", 1000, Some(&product("main")), None)?;
        rec.id = 2;
        rec.finish("test", 1, Some(&product("pr")), Some("local"))?;
        rec.id = 3;
        rec.finish("test", 1, Some(&product("main")), Some("observed"))?;
        assert_eq!(detail(&rec.db, 3, "success")?[0]["source_run"], 1);
        assert!(detail(&rec.db, 2, "success")?[0]["source_run"].is_null());
        assert_eq!(detail(&rec.db, 4, "failure")?[0]["status"], "blocked");
        rec.id = 4;
        rec.running("test", Some("worker"), &json!({}))?;
        assert_eq!(detail(&rec.db, 4, "cancelled")?[0]["status"], "cancelled");
        Ok(())
    }
}
