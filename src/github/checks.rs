//! Every attempt owns its own GitHub App check, including reruns of one SHA.
mod output;
use super::{Config, Phase, Run};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs::File, io::Read};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Check {
    app_id: u64,
    external_id: String,
    pub(super) id: Option<u64>,
    attempted: bool,
    #[serde(default)]
    rerequested: bool,
}

impl Check {
    pub(super) fn new(run: u64, app_id: u64) -> Result<Self> {
        let mut random = [0u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        Ok(Self {
            app_id,
            external_id: format!("zipci-{run}-{:032x}", u128::from_be_bytes(random)),
            id: None,
            attempted: false,
            rerequested: false,
        })
    }

    fn matches(&self, value: &Value, sha: &str) -> bool {
        value["app"]["id"] == self.app_id
            && value["external_id"] == self.external_id
            && value["head_sha"] == sha
            && value["id"]
                .as_u64()
                .is_some_and(|id| id > 0 && self.id.is_none_or(|old| old == id))
    }

    // Reconcile an ambiguous create (lost response or crash) before another
    // POST. Only adopt a check matching the original, persisted nonce.
    fn recover(&self, cfg: &Config, sha: &str) -> Result<Option<Value>> {
        let page = cfg.api(
            &format!(
                "commits/{sha}/check-runs?app_id={}&filter=all&per_page=100",
                self.app_id
            ),
            None,
        )?;
        let items = page["check_runs"]
            .as_array()
            .context("missing check runs")?;
        if let Some(item) = items.iter().find(|item| self.matches(item, sha)) {
            return Ok(Some(item.clone()));
        }
        ensure!(page["total_count"] == items.len(), "incomplete check list");
        Ok(None)
    }
}

fn payload(cfg: &Config, r: &Run, check: &Check) -> Value {
    let source = if r.target.review.is_some() {
        "pull-request"
    } else {
        "push"
    };
    let mut body = json!({"name":format!("zipci/{source}"),"external_id":check.external_id,
        "status":"in_progress","output":{"title":format!("ZipCI run #{}",r.id),
        "summary":format!("Attempt {} · {:?}",r.attempt,r.phase)}});
    if let Some(base) = &cfg.details_base {
        body["details_url"] = format!("{base}/{}", r.id).into();
    }
    if !r.phase.active() {
        body["output"] = output::summary(cfg, r);
        body["status"] = "completed".into();
        body["conclusion"] = match r.phase {
            Phase::Success => "success",
            Phase::Cancelled => "cancelled",
            _ => "failure",
        }
        .into();
    }
    body
}

pub(super) fn publish(cfg: &Config, r: &Run) -> Result<()> {
    // Persist the intent before making the first request. The runner's copy
    // can predate an earlier successful create or a retry.
    let mut check = cfg.update(|q| {
        let stored = q.get(r.id)?.check.as_mut().context("missing check")?;
        ensure!(
            Some(stored.app_id) == cfg.checks_app_id,
            "GitHub App changed"
        );
        let snapshot = stored.clone();
        stored.attempted = true;
        Ok(snapshot)
    })?;
    let sha = &r.target.sha;
    let mut desired = payload(cfg, r, &check);
    let known = if let Some(id) = check.id {
        Some(cfg.api(&format!("check-runs/{id}"), None)?)
    } else if check.attempted {
        check.recover(cfg, sha)?
    } else {
        None
    };
    let actual = if let Some(check) = known {
        check
    } else {
        desired["head_sha"] = sha.clone().into();
        cfg.api("check-runs", Some(&desired))?
    };
    ensure!(check.matches(&actual, sha), "wrong check identity");
    let id = actual["id"].as_u64().context("missing check ID")?;
    if check.id.is_none() {
        cfg.update(|q| {
            q.get(r.id)?.check.as_mut().context("missing check")?.id = Some(id);
            Ok(())
        })?;
        check.id = Some(id);
    }
    // GitHub appends annotations on PATCH. A retry of an acknowledged
    // terminal update must not append the same annotations again.
    if actual["status"] == "completed" || r.phase.active() {
        ensure!(
            actual["status"] == desired["status"] && actual["conclusion"] == desired["conclusion"],
            "wrong check state"
        );
        return Ok(());
    }
    let updated = cfg.github("PATCH", &format!("check-runs/{id}"), Some(&desired))?;
    ensure!(
        check.matches(&updated, sha)
            && updated["status"] == "completed"
            && updated["conclusion"] == desired["conclusion"],
        "check update rejected"
    );
    Ok(())
}

// Both HTTP receivers authenticate the unmodified body before calling us.
// Resolve the trusted target from our ledger. No webhook field can replace
// the approved review, branch, revision, or cache scope.
pub(super) fn rerequest(cfg: &Config, delivery: &str, digest: String, body: &[u8]) -> u16 {
    let Some(app_id) = cfg.checks_app_id else {
        return 204;
    };
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return 400;
    };
    let remote = &payload["check_run"];
    if payload["repository"]["full_name"] != cfg.repo
        || payload["action"] != "rerequested"
        || remote["app"]["id"] != app_id
    {
        return 204;
    }
    cfg.update(|q| {
        if q.seen(delivery, &digest) {
            return Ok(204);
        }
        for run in &mut q.runs {
            let Some(check) = &mut run.check else {
                continue;
            };
            if !run.status_sent
                || run.phase.active()
                || check.rerequested
                || check.id.is_none()
                || !check.matches(remote, &run.target.sha)
            {
                continue;
            }
            // Consume the check in the same commit as enqueue. A new
            // attempt has its own new check, which can be requested again.
            check.rerequested = true;
            let (target, parent) = (run.target.clone(), run.id);
            q.add(
                target,
                Some(delivery.to_owned()),
                Some(digest),
                Some(parent),
            )?;
            return Ok(202);
        }
        Ok(204)
    })
    .unwrap_or(503)
}
