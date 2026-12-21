use super::{
    App, Config, Environment, Extension, Grant, Http, Json, Path, Project, State, archive,
    principal, state, view,
};
use crate::github::web::Code;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::github::web) struct Request {
    environment: String,
    run_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::github::web) struct Empty {}

enum Action {
    Request(Request),
    Review(i64, bool),
    Reconcile(i64, bool),
    Rollback(i64),
}

fn internal<E>(_: E) -> Code {
    Code::INTERNAL_SERVER_ERROR
}

fn request_run(
    db: &Connection,
    repo: &Config,
    project: &Project,
    user: &Grant,
    request: Request,
) -> Http<i64> {
    let env = project
        .environments
        .get(&request.environment)
        .ok_or(Code::NOT_FOUND)?;
    if !env.access(user).0 {
        return Err(Code::FORBIDDEN);
    }
    let state = state(db, &env.name).map_err(internal)?;
    if state.blocked() {
        return Err(Code::CONFLICT);
    }
    // Never use a caller-provided ref, SHA, or output artifact.
    let raw: String = db
        .query_row(
            "SELECT summary FROM runs WHERE id=?1",
            [request.run_id],
            |row| row.get(0),
        )
        .map_err(|_| Code::NOT_FOUND)?;
    let run: Value = serde_json::from_str(&raw).map_err(internal)?;
    let sha = run["target"]["sha"].as_str().ok_or(Code::CONFLICT)?;
    // A successful retry of one job covers only that job and its dependencies.
    if run["phase"] != "success"
        || !run["job"].is_null()
        || run["id"] != request.run_id
        || run["target"].get("review") != Some(&Value::Null)
        || sha.len() != 40
        || !sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || sha.bytes().all(|b| b == b'0')
    {
        return Err(Code::CONFLICT);
    }
    let target = Revision {
        run_id: request.run_id,
        sha: sha.into(),
        reference: format!("refs/heads/{}", repo.branch),
    };
    queue(db, env, user, target, state.current, None)
}

struct Revision {
    run_id: i64,
    sha: String,
    reference: String,
}

fn rollback(db: &Connection, project: &Project, user: &Grant, id: i64) -> Http<i64> {
    let source = view(db, project, user, id).map_err(|_| Code::NOT_FOUND)?;
    let name = source["environment"].as_str().ok_or(Code::NOT_FOUND)?;
    let env = project.environments.get(name).ok_or(Code::NOT_FOUND)?;
    if !env.access(user).0 {
        return Err(Code::FORBIDDEN);
    }
    if source["can_rollback"] != true {
        return Err(Code::CONFLICT);
    }
    let previous = source["previous_id"].as_i64().ok_or(Code::CONFLICT)?;
    // Pull all three fields from the previous success in this environment.
    // The branch can move and the original run can age out of the ledger.
    let target = db
        .query_row(
            "SELECT run_id,sha,ref FROM deployments
         WHERE id=?1 AND environment=?2 AND status='success'",
            params![previous, name],
            |r| {
                Ok(Revision {
                    run_id: r.get(0)?,
                    sha: r.get(1)?,
                    reference: r.get(2)?,
                })
            },
        )
        .map_err(internal)?;
    queue(db, env, user, target, Some(id), Some(id))
}

fn queue(
    db: &Connection,
    env: &Environment,
    user: &Grant,
    target: Revision,
    previous: Option<i64>,
    rollback_of: Option<i64>,
) -> Http<i64> {
    let now = archive::now().map_err(internal)?;
    db.execute(
        "INSERT INTO deployments(environment, run_id, sha, ref, status, requester, created,
         previous_id, started, rollback_of) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            env.name,
            target.run_id,
            target.sha,
            target.reference,
            if env.approval { "pending" } else { "running" },
            principal(user),
            now,
            previous,
            (!env.approval).then_some(now),
            rollback_of,
        ],
    )
    .map_err(internal)?;
    Ok(db.last_insert_rowid())
}

fn review(db: &Connection, project: &Project, user: &Grant, id: i64, approve: bool) -> Http<i64> {
    let item = view(db, project, user, id).map_err(|_| Code::NOT_FOUND)?;
    if item["status"] != "pending" {
        return Err(Code::CONFLICT);
    }
    let permission = if approve { "can_approve" } else { "can_reject" };
    if item[permission] != true {
        return Err(Code::FORBIDDEN);
    }
    db.execute(
        if approve {
            "UPDATE deployments SET reviewer=?1, started=?2, status='running' WHERE id=?3"
        } else {
            "UPDATE deployments SET reviewer=?1, finished=?2, status='rejected' WHERE id=?3"
        },
        params![principal(user), archive::now().map_err(internal)?, id],
    )
    .map_err(internal)?;
    Ok(id)
}

// The caller holds an IMMEDIATE transaction. Confirm only the recorded
// release, with no caller-supplied target and no command invocation.
fn reconcile(
    db: &Connection,
    project: &Project,
    user: &Grant,
    id: i64,
    applied: bool,
) -> Http<i64> {
    let item = view(db, project, user, id).map_err(|_| Code::NOT_FOUND)?;
    if item["status"] != "uncertain" {
        return Err(Code::CONFLICT);
    }
    if item["can_reconcile"] != true {
        return Err(Code::FORBIDDEN);
    }
    db.execute(
        "INSERT INTO deployment_reconciliations(deployment_id,reconciler,reconciled,applied)
         VALUES(?1,?2,?3,?4)",
        params![
            id,
            principal(user),
            archive::now().map_err(internal)?,
            applied
        ],
    )
    .map_err(internal)?;
    db.execute(
        "UPDATE deployments SET status=?1 WHERE id=?2 AND status='uncertain'",
        params![if applied { "success" } else { "unchanged" }, id],
    )
    .map_err(internal)?;
    Ok(id)
}

async fn update(app: App, user: Grant, alias: String, action: Action) -> Http<Json<Value>> {
    let repo = app.repo(&user, &alias)?;
    if !user.write.contains(&alias) {
        return Err(Code::FORBIDDEN);
    }
    let project = app
        .deployments
        .get(&alias)
        .cloned()
        .ok_or(Code::NOT_FOUND)?;
    tokio::task::spawn_blocking(move || {
        let mut db = archive::open(&repo.state).map_err(internal)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let id = match action {
            Action::Request(body) => request_run(&tx, &repo, &project, &user, body)?,
            Action::Rollback(id) => rollback(&tx, &project, &user, id)?,
            Action::Reconcile(id, applied) => reconcile(&tx, &project, &user, id, applied)?,
            Action::Review(id, approve) => review(&tx, &project, &user, id, approve)?,
        };
        let row = view(&tx, &project, &user, id).map_err(internal)?;
        tx.commit().map_err(internal)?;
        if row["status"] == "running" {
            super::execute::start(project, repo, id, row.clone());
        }
        Ok(Json(row))
    })
    .await
    .map_err(internal)?
}

pub(in crate::github::web) async fn request(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Path(alias): Path<String>,
    Json(body): Json<Request>,
) -> Http<Json<Value>> {
    update(app, user, alias, Action::Request(body)).await
}

pub(in crate::github::web) async fn action(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Path((alias, id, name)): Path<(String, i64, String)>,
    Json(_): Json<Empty>,
) -> Http<Json<Value>> {
    let action = match name.as_str() {
        "rollback" => Action::Rollback(id),
        "confirm-applied" => Action::Reconcile(id, true),
        "confirm-unchanged" => Action::Reconcile(id, false),
        "reject" => Action::Review(id, false),
        "approve" => Action::Review(id, true),
        _ => return Err(Code::NOT_FOUND),
    };
    update(app, user, alias, action).await
}
