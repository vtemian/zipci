//! Operator-defined environments. A build can never choose a command.
mod actions;
mod execute;
use super::{
    App, Config, Extension, Grant, History, Http, Json, Path, Query, State, archive, query,
};
pub(super) use actions::{action, request};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Environment {
    repo: String,
    name: String,
    command: PathBuf,
    #[serde(default = "required")]
    approval: bool,
    #[serde(default = "timeout")]
    timeout_secs: u64,
}

fn required() -> bool {
    true
}
fn timeout() -> u64 {
    600
}

impl Environment {
    fn validate(&self) -> Result<()> {
        ensure!(crate::name_ok(&self.name), "invalid environment name");
        ensure!(
            self.approval || self.name == "test",
            "only test permits automatic approval"
        );
        ensure!(
            (1..=3600).contains(&self.timeout_secs),
            "invalid deployment timeout"
        );
        ensure!(
            self.command.is_absolute(),
            "use absolute deployment commands"
        );
        let meta = self.command.symlink_metadata()?;
        // SAFETY: geteuid has no arguments.
        ensure!(
            meta.is_file()
                && (meta.uid() == 0 || meta.uid() == unsafe { libc::geteuid() })
                && meta.mode() & 0o6022 == 0
                && meta.mode() & 0o111 != 0,
            "expected a trusted deployment executable"
        );
        Ok(())
    }

    fn access(&self, grant: &Grant) -> (bool, bool) {
        let write = grant.write.contains(&self.repo);
        (
            write && grant.deploy.contains(&self.repo),
            write && grant.approve.contains(&self.repo),
        )
    }
}

pub(super) struct Project {
    lease: File,
    environments: BTreeMap<String, Environment>,
}

fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS deployments(
        id INTEGER PRIMARY KEY, environment TEXT NOT NULL, run_id INTEGER NOT NULL,
        sha TEXT NOT NULL, ref TEXT NOT NULL, status TEXT NOT NULL,
        requester BLOB NOT NULL, reviewer BLOB,
        created INTEGER NOT NULL, started INTEGER, finished INTEGER,
        previous_id INTEGER, rollback_of INTEGER);
        CREATE UNIQUE INDEX IF NOT EXISTS deploying ON deployments(environment)
            WHERE status IN ('pending','running');
        CREATE INDEX IF NOT EXISTS deployed ON deployments(environment,status,id);
        CREATE TABLE IF NOT EXISTS deployment_reconciliations(
            deployment_id INTEGER PRIMARY KEY REFERENCES deployments(id),
            reconciler BLOB NOT NULL, reconciled INTEGER NOT NULL, applied INTEGER NOT NULL);",
    )?;
    // A restart can change both permissions and commands. Never execute an
    // old request in a new policy context, or replay an uncertain side effect.
    // Older versions also called started deployments interrupted. Recover
    // these on upgrade without assuming whether a release actually took effect.
    db.execute(
        "UPDATE deployments
         SET status=CASE WHEN status='pending' AND started IS NULL THEN 'interrupted' ELSE 'uncertain' END,
             finished=coalesce(finished,?1)
         WHERE status IN ('pending','running') OR (status='interrupted' AND started IS NOT NULL)",
        [archive::now()?],
    )?;
    Ok(())
}

pub(super) fn load(
    items: Vec<Environment>,
    repos: &BTreeMap<String, Arc<Config>>,
) -> Result<BTreeMap<String, Arc<Project>>> {
    let mut groups = BTreeMap::<String, BTreeMap<String, Environment>>::new();
    for env in items {
        env.validate()?;
        ensure!(
            groups
                .entry(env.repo.clone())
                .or_default()
                .insert(env.name.clone(), env)
                .is_none(),
            "duplicate deployment environment"
        );
    }
    let mut result = BTreeMap::new();
    for (alias, environments) in groups {
        let repo = repos
            .get(&alias)
            .context("unknown environment repository")?;
        ensure!(!repo.record_only, "local recordings cannot be deployed");
        let state = &repo.state;
        let lease = crate::github::lock(&state.join("deploy.lock"), true)?;
        init(&archive::open(state)?)?;
        result.insert(
            alias,
            Arc::new(Project {
                lease,
                environments,
            }),
        );
    }
    Ok(result)
}

fn principal(grant: &Grant) -> Vec<u8> {
    Sha256::digest(grant.file.as_os_str().as_encoded_bytes()).to_vec()
}

struct ReleaseState {
    current: Option<i64>,
    active: bool,
    uncertain: Option<i64>,
}

impl ReleaseState {
    fn blocked(&self) -> bool {
        self.active || self.uncertain.is_some()
    }
}

fn state(db: &Connection, env: &str) -> Result<ReleaseState> {
    // Older services could have accepted several actions after a crash.
    // Reconcile those in order before trusting the rollback chain again.
    Ok(db.query_row(
        "SELECT
        (SELECT max(id) FROM deployments WHERE environment=?1 AND status='success'),
        EXISTS(SELECT 1 FROM deployments WHERE environment=?1 AND status IN ('pending','running')),
        (SELECT min(id) FROM deployments WHERE environment=?1 AND status='uncertain')",
        [env],
        |r| {
            let uncertain: Option<i64> = r.get(2)?;
            Ok(ReleaseState {
                current: if uncertain.is_none() { r.get(0)? } else { None },
                active: r.get(1)?,
                uncertain,
            })
        },
    )?)
}

fn view(db: &Connection, project: &Project, user: &Grant, id: i64) -> Result<Value> {
    let (mut value, requester) = db.query_row(
        "SELECT d.*,r.reconciled FROM deployments d
             LEFT JOIN deployment_reconciliations r ON d.id=r.deployment_id WHERE d.id=?1",
        [id],
        |r| {
            let mut row = Value::Object(Default::default());
            for key in [
                "id",
                "run_id",
                "created",
                "started",
                "finished",
                "reconciled",
                "previous_id",
                "rollback_of",
            ] {
                row[key] = json!(r.get::<_, Option<i64>>(key)?);
            }
            for key in ["environment", "sha", "ref", "status"] {
                row[key] = Value::String(r.get(key)?);
            }
            Ok((row, r.get::<_, Vec<u8>>("requester")?))
        },
    )?;
    let name = value["environment"]
        .as_str()
        .context("missing environment")?;
    let (deploy, approve) = project
        .environments
        .get(name)
        .map(|env| env.access(user))
        .unwrap_or_default();
    let state = state(db, name)?;
    // A legacy success could have been recorded while an earlier release
    // was still uncertain. Preserve the recorded link in the audit trail
    // but derive the rollback target from all confirmed outcomes.
    if value["status"] == "success" || value["status"] == "uncertain" {
        let previous: Option<i64> = db.query_row(
            "SELECT max(id) FROM deployments WHERE environment=?1 AND id<?2 AND status='success'",
            (name, id),
            |r| r.get(0),
        )?;
        value["previous_id"] = json!(previous);
    }
    let independent = approve && requester != principal(user);
    let review = independent && value["status"] == "pending" && state.uncertain.is_none();
    value["can_reconcile"] = json!(independent && !state.active && state.uncertain == Some(id));
    value["can_approve"] = json!(review);
    value["can_reject"] = json!(review);
    value["can_rollback"] = json!(
        deploy && !state.blocked() && state.current == Some(id) && !value["previous_id"].is_null()
    );
    Ok(value)
}

pub(super) async fn history(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Path(alias): Path<String>,
    Query(q): Query<History>,
) -> Http<Json<Value>> {
    let repo = app.repo(&user, &alias)?;
    let Some(project) = app.deployments.get(&alias).cloned() else {
        return Ok(Json(json!({"environments":[],"deployments":[]})));
    };
    query(move || {
        let mut db = archive::open(&repo.state)?;
        let tx = db.transaction()?;
        let mut environments = Vec::new();
        for env in project.environments.values() {
            let state = state(&tx, &env.name)?;
            let uncertain = state
                .uncertain
                .map(|id| view(&tx, &project, &user, id))
                .transpose()?;
            let (deploy, approve) = env.access(&user);
            environments.push(
                json!({"name":env.name,"approval":env.approval,"current":state.current,
                "uncertain":uncertain, "can_deploy":deploy && !state.blocked(),"can_approve":approve}),
            );
        }
        let mut select =
            tx.prepare("SELECT id FROM deployments WHERE id<?1 ORDER BY id DESC LIMIT 50")?;
        let mut deployments = Vec::new();
        for id in select.query_map([q.before.unwrap_or(i64::MAX as u64)], |row| {
            row.get::<_, i64>(0)
        })? {
            deployments.push(view(&tx, &project, &user, id?)?);
        }
        Ok(json!({"environments":environments,"deployments":deployments}))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn production_requires_approval_and_a_trusted_command() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let command = temp.path().join("trusted");
        fs::write(&command, "")?;
        let mut env: Environment =
            toml::from_str("repo='demo'\nname='production'\ncommand='relative'")?;
        assert!(env.validate().is_err());
        env.command = command.clone();
        fs::set_permissions(&command, fs::Permissions::from_mode(0o777))?;
        assert!(env.validate().is_err());
        fs::set_permissions(command, fs::Permissions::from_mode(0o700))?;
        env.validate()?;
        env.approval = false;
        assert!(env.validate().is_err());
        env.name = "test".into();
        env.validate()?;
        let user: Grant =
            toml::from_str("file='/user'\nread=['demo']\ndeploy=['demo']\napprove=['demo']")?;
        assert_eq!(env.access(&user), (false, false));
        Ok(())
    }

    #[test]
    fn restart_preserves_history_without_replaying_work() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let add = |name: &str, status: &str| {
            db.execute(
                "INSERT INTO deployments(environment,run_id,sha,ref,status,requester,created)
             VALUES(?1,1,'a','main',?2,X'00',1)",
                [name, status],
            )
        };
        add("production", "success")?;
        add("production", "pending")?;
        assert!(add("production", "running").is_err());
        add("test", "running")?;
        add("legacy", "interrupted")?;
        db.execute(
            "UPDATE deployments SET started=1 WHERE environment='legacy'",
            [],
        )?;
        assert!(state(&db, "production")?.blocked());
        for _ in 0..2 {
            init(&db)?;
            let prod = state(&db, "production")?;
            assert_eq!(prod.current, Some(1));
            assert!(!prod.blocked());
            for (env, id) in [("test", 3), ("legacy", 4)] {
                let recovered = state(&db, env)?;
                assert_eq!(recovered.uncertain, Some(id));
                assert_eq!(recovered.current, None);
                assert!(recovered.blocked());
            }
        }
        let n: i64 = db.query_row(
            "SELECT count(*) FROM deployments WHERE status='interrupted' AND finished IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(n, 1);
        Ok(())
    }
}
