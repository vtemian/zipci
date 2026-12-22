//! GitHub is a trigger and status sink. A delivery never supplies a remote,
//! host command, worker, credential, pipeline path or cache namespace.
mod archive;
mod auth;
mod checks;
mod connect;
mod delivery;
mod execution;
mod init;
pub(crate) mod jobs;
pub(crate) mod logs;
mod record;
mod retention;
pub(crate) mod web;
use crate::hook;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::{Read, Write},
    net::TcpListener,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const HELP: &str =
    "zipci server github <init|check|connect|serve|list|history|show|logs|cancel|rerun> --config FILE [--id ID] [--json]
Use init --help for noninteractive setup and preview.
Use connect --url https://HOST/github [--admin-token-file FILE] [--dry-run]
to register a webhook. Apply requires a separate private Webhooks write token.
Use check for offline validation and the latest signed ping. Add --online to
verify GitHub API repository access and the configured branch using the configured Git transport.
zipci server github record --config FILE (--recover | --sha SHA -- COMMAND [ARG...])
Use a private TOML file with repo, branch, listen and state. For local recording set
record_only=true. For dispatch add secret_file and token_file.
For App authentication replace token_file with checks_app_id, installation_id and app_private_key_file.
Optional profile, jobs, pipeline and approvers (GitHub user IDs). Pushes run on
the configured branch. PRs require same-repo code and a trusted review or explicit trusted_pr_authors opt-in.
Logs accept --job NAME and --follow. History accepts --before ID or --id ID. Show, logs, cancel and rerun use --id. Use rerun --target JOB to select a reported job and its dependencies. Reruns check trust again. Use rerun --failed to reuse verified successes.";
const HISTORY: usize = 256;
const MAX_LOG: usize = 2 * 1024 * 1024;
static STOP: AtomicBool = AtomicBool::new(false);

pub(crate) fn valid_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && sha.bytes().any(|b| b != b'0')
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(skip)]
    details_base: Option<String>,
    repo: String,
    branch: String,
    listen: String,
    state: PathBuf,
    #[serde(default)]
    record_only: bool,
    secret_file: Option<PathBuf>,
    #[serde(default)]
    https_fetch: bool,
    #[serde(default)]
    execution: execution::Policy,
    token_file: Option<PathBuf>,
    app_private_key_file: Option<PathBuf>,
    installation_id: Option<u64>,
    #[serde(skip)]
    installation_token: auth::Cache,
    checks_app_id: Option<u64>,
    profile: Option<PathBuf>,
    pipeline: Option<PathBuf>,
    jobs: Option<usize>,
    retention_attempts: Option<u16>,
    #[serde(default)]
    approvers: Vec<u64>,
    #[serde(default)]
    trusted_pr_authors: Vec<u64>,
}

fn private_meta(path: &Path) -> Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
        "{} must be private and owned by the service user",
        path.display()
    );
    Ok(m)
}

impl Config {
    fn validate_target(repo: &str, branch: &str) -> Result<()> {
        let valid = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.len() <= 100
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        };
        ensure!(
            repo.split_once('/')
                .is_some_and(|(o, r)| valid(o) && valid(r)),
            "expected OWNER/REPO"
        );
        ensure!(
            !branch.starts_with('-')
                && branch.split('/').all(valid)
                && git()
                    .args(["check-ref-format", &format!("refs/heads/{branch}")])
                    .status()?
                    .success(),
            "invalid branch"
        );
        Ok(())
    }

    fn read(path: &Path) -> Result<Self> {
        ensure!(
            private_meta(path)?.is_file(),
            "expected a regular config file"
        );
        let cfg: Self = toml::from_str(&fs::read_to_string(path)?)
            .map_err(|_| anyhow::anyhow!("invalid GitHub config"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn load(path: &Path) -> Result<Self> {
        let cfg = Self::read(path)?;
        cfg.ensure_state()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        Self::validate_target(&self.repo, &self.branch)?;
        ensure!(self.checks_app_id != Some(0), "invalid checks_app_id");
        hook::loopback(&self.listen)?;
        ensure!(
            (1..=64).contains(&self.jobs.unwrap_or(2)),
            "jobs must be 1..64"
        );
        ensure!(
            self.approvers
                .iter()
                .chain(&self.trusted_pr_authors)
                .all(|&id| id > 0),
            "invalid trusted GitHub user ID"
        );
        if self.record_only {
            ensure!(
                self.secret_file.is_none()
                    && self.token_file.is_none()
                    && self.app_private_key_file.is_none()
                    && self.installation_id.is_none()
                    && self.checks_app_id.is_none(),
                "omit GitHub credentials for record_only state"
            );
        } else {
            ensure!(self.secret_file.is_some(), "missing secret_file");
            self.validate_auth()?;
        }
        for file in std::iter::once(&self.state)
            .chain(self.secret_file.iter())
            .chain(self.token_file.iter())
            .chain(self.app_private_key_file.iter())
            .chain(self.profile.iter())
            .chain(self.pipeline.iter())
        {
            ensure!(
                file.is_absolute(),
                "use absolute paths in the GitHub config"
            );
        }
        self.execution.validate()?;
        if self.state.try_exists()? {
            ensure!(
                private_meta(&self.state)?.is_dir(),
                "expected a private state directory"
            );
        }
        Ok(())
    }

    fn ensure_state(&self) -> Result<()> {
        if !self.state.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&self.state)?;
        }
        ensure!(
            private_meta(&self.state)?.is_dir(),
            "expected a private state directory"
        );
        // Repair a crash between replacing the dispatch ledger and indexing it.
        self.update(|q| archive::record(&self.state, q))
    }

    fn pr_matches(&self, pr: &Value, n: u64, sha: &str) -> bool {
        pr["number"] == n
            && pr["state"] == "open"
            && pr["draft"] == false
            && pr["base"]["ref"] == self.branch
            && pr["base"]["repo"]["full_name"] == self.repo
            && pr["head"]["repo"]["full_name"] == self.repo
            && pr["head"]["sha"] == sha
    }
    fn approved(&self, review: &Value, id: u64, sha: &str) -> bool {
        review["id"] == id
            && review["state"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("approved"))
            && review["commit_id"] == sha
            && review["user"]["id"]
                .as_u64()
                .is_some_and(|u| self.approvers.contains(&u))
    }
    fn event(&self, event: &str, body: &[u8]) -> Result<Option<Target>> {
        let v: Value = serde_json::from_slice(body)?;
        if v["repository"]["full_name"] != self.repo {
            return Ok(None);
        }
        let target = match event {
            "push"
                if v["ref"] == format!("refs/heads/{}", self.branch) && v["deleted"] == false =>
            {
                Target {
                    sha: v["after"].as_str().context("missing commit")?.into(),
                    review: None,
                }
            }
            "pull_request"
                if !self.trusted_pr_authors.is_empty()
                    && matches!(v["action"].as_str(), Some("opened" | "synchronize")) =>
            {
                let pr = &v["pull_request"];
                let Some(author) = pr["user"]["id"].as_u64() else {
                    return Ok(None);
                };
                let Some(number) = pr["number"].as_u64() else {
                    return Ok(None);
                };
                let sha = pr["head"]["sha"].as_str().context("missing head")?;
                if number == 0
                    || !self.trusted_pr_authors.contains(&author)
                    || v["sender"]["id"] != author
                    || !self.pr_matches(pr, number, sha)
                    || (v["action"] == "synchronize" && v["after"] != sha)
                {
                    return Ok(None);
                }
                Target {
                    sha: sha.into(),
                    review: Some(Review {
                        number,
                        id: None,
                        author: Some(author),
                    }),
                }
            }
            "pull_request_review" if v["action"] == "submitted" && !self.approvers.is_empty() => {
                let pr = &v["pull_request"];
                let n = pr["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .context("missing PR number")?;
                let id = v["review"]["id"]
                    .as_u64()
                    .filter(|id| *id > 0)
                    .context("missing review ID")?;
                let sha = pr["head"]["sha"].as_str().context("missing head")?;
                if !self.pr_matches(pr, n, sha) || !self.approved(&v["review"], id, sha) {
                    return Ok(None);
                }
                Target {
                    sha: sha.into(),
                    review: Some(Review {
                        number: n,
                        id: Some(id),
                        author: None,
                    }),
                }
            }
            _ => return Ok(None),
        };
        ensure!(valid_sha(&target.sha), "invalid commit");
        Ok(Some(target))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Review {
    number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<u64>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Target {
    sha: String,
    review: Option<Review>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase {
    Queued,
    Running,
    Cancelling,
    Cancelled,
    Stale,
    Error,
    Failure,
    Success,
}
impl Phase {
    pub(crate) fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Cancelling)
    }
    fn github(self) -> &'static str {
        match self {
            Self::Queued | Self::Running | Self::Cancelling => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            _ => "error",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Run {
    id: u64,
    target: Target,
    phase: Phase,
    created: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    started: Option<u64>,
    #[serde(default)]
    finished: Option<u64>,
    #[serde(default)]
    attempt: u64,
    #[serde(default)]
    failed_only: bool,
    rerun_of: Option<u64>,
    #[serde(default)]
    job: Option<String>,
    #[serde(default)]
    failure_stage: Option<String>,
    delivery: Option<String>,
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<checks::Check>,
    status_sent: bool,
    #[serde(default)]
    status_pending: bool,
}

impl Run {
    fn covers_branch(&self, sha: &str, job: Option<&str>) -> bool {
        matches!(self.phase, Phase::Queued | Phase::Running)
            && self.target.review.is_none()
            && self.target.sha == sha
            && self.job.as_deref() == job
            && !self.failed_only
    }

    // A partial success must never satisfy or supersede the full check.
    fn context(&self) -> String {
        let base = if self.target.review.is_some() {
            "zipci/pull-request"
        } else {
            "zipci/push"
        };
        match &self.job {
            Some(job) => format!("{base}/{job}"),
            None => base.into(),
        }
    }

    fn summary(&self) -> Value {
        json!({"id":self.id,"target":self.target,"phase":self.phase,"created":self.created,"title":self.title,
            "failure_stage":self.failure_stage,"job":self.job,"context":self.context(),
            "check_run_id": self.check.as_ref().and_then(|c|c.id),
            "failed_only":self.failed_only,"started":self.started,"finished":self.finished,"attempt":self.attempt.max(1),
            "rerun_of":self.rerun_of,"status_sent":self.status_sent,"status_pending":self.status_pending})
    }
}

#[derive(Serialize, Deserialize)]
struct Ping {
    hook_id: u64,
    received_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Ledger {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_ping: Option<Ping>,
    #[serde(default)]
    record_only: bool,
    repo: String,
    branch: String,
    runs: Vec<Run>,
}
impl Ledger {
    fn seen(&self, id: &str, digest: &str) -> bool {
        self.runs
            .iter()
            .any(|r| r.delivery.as_deref() == Some(id) || r.tag.as_deref() == Some(digest))
    }

    // A GitHub status belongs to a SHA and context, not a local run ID.
    // Once a newer run writes this context, never replay its predecessor.
    fn discard_superseded(&mut self) {
        let mut seen = BTreeSet::new();
        for r in self.runs.iter_mut().rev() {
            if r.check.is_none()
                && (r.status_pending || r.status_sent)
                && !seen.insert((&r.target.sha, r.context()))
            {
                r.status_pending = false;
            }
        }
    }

    fn get(&mut self, id: u64) -> Result<&mut Run> {
        self.runs
            .iter_mut()
            .find(|r| r.id == id)
            .context("unknown run ID")
    }
    fn add(
        &mut self,
        target: Target,
        delivery: Option<String>,
        tag: Option<String>,
        rerun_of: Option<u64>,
    ) -> Result<u64> {
        ensure!(
            self.runs.iter().filter(|r| r.phase.active()).count() < 64,
            "queue full"
        );
        let id = self
            .runs
            .last()
            .map_or(0, |r| r.id)
            .checked_add(1)
            .context("ID overflow")?;
        self.runs.push(Run {
            id,
            target,
            delivery,
            tag,
            rerun_of,
            job: None,
            failure_stage: None,
            phase: Phase::Queued,
            created: archive::now()?,
            title: None,
            started: None,
            failed_only: false,
            finished: None,
            attempt: archive::attempt(
                rerun_of.and_then(|id| self.runs.iter().find(|r| r.id == id)),
            ),
            check: None,
            status_sent: false,
            status_pending: false,
        });
        Ok(id)
    }
}

// Separate stable lock inode so replacing the JSON snapshot never unlocks a
// concurrent update. The API token and the webhook payload never enter it.
fn lock(path: &Path, nonblock: bool) -> Result<File> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .write(true)
        .open(path)?;
    let flags = libc::LOCK_EX | if nonblock { libc::LOCK_NB } else { 0 };
    // SAFETY: f owns the live descriptor throughout the call and until drop.
    if unsafe { libc::flock(f.as_raw_fd(), flags) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(f)
}

impl Config {
    fn report_path(&self, id: u64) -> PathBuf {
        self.state.join(format!("run-{id}.json"))
    }

    fn report(&self, run: &Run) -> Result<Value> {
        // A killed runner can leave a partial report. Never read a live writer.
        if !matches!(run.phase, Phase::Success | Phase::Failure) {
            return Ok(Value::Null);
        }
        let path = self.report_path(run.id);
        if !path.try_exists()? || path.metadata()?.len() == 0 {
            return Ok(Value::Null); // older attempt or runner preflight failure
        }
        let report: Value = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            report["commit"] == run.target.sha && report["jobs"].is_object(),
            "invalid run report"
        );
        Ok(report)
    }

    #[cfg(test)]
    fn control(&self, id: u64, rerun: bool, failed_only: bool) -> Result<Run> {
        self.control_target(id, rerun, failed_only, None)
    }

    fn control_target(
        &self,
        id: u64,
        rerun: bool,
        failed_only: bool,
        job: Option<String>,
    ) -> Result<Run> {
        ensure!(
            !(failed_only && job.is_some()),
            "choose --failed or --target"
        );
        ensure!(!self.record_only, "local recordings are read-only");
        self.update(|q| {
            if rerun {
                // Older attempts can outlive the dispatch ledger. The worker
                // still rechecks the head and approval for the original SHA.
                let saved = archive::detail(&self.state, id)?;
                let phase: Phase = serde_json::from_value(saved["phase"].clone())?;
                ensure!(!phase.active(), "cannot rerun an active job");
                if failed_only {
                    ensure!(
                        saved["jobs"]
                            .as_array()
                            .is_some_and(|jobs| jobs.iter().any(|j| j["status"] == "failed")),
                        "no failed job to retry"
                    );
                }
                if let Some(name) = &job {
                    ensure!(
                        self.report(q.get(id)?)?["jobs"].get(name).is_some(),
                        "target missing from original job report"
                    );
                }
                let selected: Option<String> = serde_json::from_value(saved["job"].clone())?;
                let target = serde_json::from_value(saved["target"].clone())?;
                let next = q.add(target, None, None, Some(id))?;
                let r = q.get(next)?;
                r.attempt = saved["attempt"].as_u64().unwrap_or(1).saturating_add(1);
                r.failed_only = failed_only;
                r.job = job.or(selected);
                return Ok(r.clone());
            }
            ensure!(!failed_only, "cancel takes no retry option");
            let run = q.get(id)?;
            run.phase = match run.phase {
                Phase::Queued => Phase::Cancelled,
                Phase::Running | Phase::Cancelling => Phase::Cancelling,
                _ => bail!("run already finished"),
            };
            Ok(run.clone())
        })
    }

    fn log(&self, id: u64) -> PathBuf {
        self.state.join(format!("run-{id}.log"))
    }
    fn update<T>(&self, change: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
        let _lock = lock(&self.state.join("runs.lock"), false)?;
        let file = self.state.join("runs.json");
        let mut ledger: Ledger = if file.exists() {
            serde_json::from_slice(&fs::read(&file)?)?
        } else {
            Ledger {
                record_only: self.record_only,
                repo: self.repo.clone(),
                branch: self.branch.clone(),
                last_ping: None,
                runs: vec![],
            }
        };
        ensure!(
            ledger.repo == self.repo && ledger.branch == self.branch,
            "use separate state for each repository and branch"
        );
        ensure!(
            ledger.record_only == self.record_only,
            "use separate state for local recordings and GitHub dispatch"
        );
        let before = serde_json::to_vec(&ledger)?;
        let active: BTreeSet<_> = ledger
            .runs
            .iter()
            .filter(|r| r.phase.active())
            .map(|r| r.id)
            .collect();
        let result = change(&mut ledger)?;
        for r in &mut ledger.runs {
            if !r.phase.active() && active.contains(&r.id) {
                r.finished = Some(archive::now()?);
            }
        }
        let retired = ledger.retire()?;
        let bytes = serde_json::to_vec(&ledger)?;
        if before != bytes || !file.exists() {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.state)?;
            tmp.write_all(&bytes)?;
            tmp.as_file().sync_all()?;
            tmp.persist(file)?;
            File::open(&self.state)?.sync_all()?;
            archive::record(&self.state, &ledger)?;
            for id in retired {
                let _ = fs::remove_file(self.log(id));
                let _ = fs::remove_file(self.report_path(id));
            }
        }
        Ok(result)
    }
    fn enqueue(&self, event: &str, id: &str, tag: [u8; 32], body: &[u8]) -> u16 {
        if event == "ping" {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return 400;
            };
            let Some(hook_id) = v["hook_id"].as_u64().filter(|id| *id > 0) else {
                return 400;
            };
            if v["repository"]["full_name"] != self.repo {
                return 400;
            }
            return self
                .update(|q| {
                    q.last_ping = Some(Ping {
                        hook_id,
                        received_at: archive::now()?,
                    });
                    Ok(204)
                })
                .unwrap_or(503);
        }
        let digest = format!("{:x}", Sha256::digest(tag));
        if event == "check_run" {
            return checks::rerequest(self, id, digest, body);
        }
        let target = match self.event(event, body) {
            Ok(Some(t)) => t,
            Ok(None) => return 204,
            Err(_) => return 400,
        };
        self.update(|q| {
            // The same PR head can arrive via multiple webhook deliveries.
            // Retrying that revision requires an explicit control action.
            let repeat = target.review.as_ref().is_some_and(|pr| {
                pr.author.is_some()
                    && q.runs.iter().any(|r| {
                        r.target.sha == target.sha
                            && r.target.review.as_ref().is_some_and(|prior| {
                                prior.number == pr.number && prior.author == pr.author
                            })
                    })
            });
            if repeat || q.seen(id, &digest) {
                return Ok(204);
            }
            // A manual branch start can beat its push webhook. Record the
            // delivery on that full run so later replays stay deduplicated.
            if target.review.is_none() {
                if let Some(run) = q.runs.iter_mut().rev().find(|r| {
                    r.covers_branch(&target.sha, None)
                        && r.rerun_of.is_none()
                        && r.delivery.is_none()
                        && r.tag.is_none()
                }) {
                    run.delivery = Some(id.into());
                    run.tag = Some(digest);
                    return Ok(204);
                }
            }
            q.add(target, Some(id.into()), Some(digest), None)?;
            Ok(202)
        })
        .unwrap_or(503)
    }
}

// Keep credentials out of argv, subprocess environments and diagnostics.
// Pass both the header and the JSON body through stdin. Disable user curl settings.
fn command(name: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(name);
    cmd.env_clear()
        .env(
            "PATH",
            env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("LANG", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::null());
    cmd
}

fn git() -> Command {
    let mut cmd = command("git");
    cmd.args(["-c", "core.hooksPath=/dev/null"]);
    cmd
}

fn commit_subject(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

fn git_ssh() -> Command {
    let mut cmd = git();
    cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=2");
    if let Some(sock) = env::var_os("SSH_AUTH_SOCK") {
        cmd.env("SSH_AUTH_SOCK", sock);
    }
    cmd
}

fn token(path: &Path) -> Result<String> {
    ensure!(
        private_meta(path)?.is_file(),
        "expected a private token file"
    );
    let s = String::from_utf8(hook::read_secret(path)?)
        .map_err(|_| anyhow::anyhow!("invalid GitHub token"))?;
    auth::validate_token(&s)?;
    Ok(s)
}

impl Config {
    fn api(&self, path: &str, payload: Option<&Value>) -> Result<Value> {
        self.github(
            if payload.is_some() { "POST" } else { "GET" },
            path,
            payload,
        )
    }

    fn api_as(&self, auth: &str, path: &str, payload: Option<&Value>) -> Result<Value> {
        Self::request(
            if payload.is_some() { "POST" } else { "GET" },
            &format!("repos/{}/{path}", self.repo),
            payload,
            auth,
        )
    }

    fn github(&self, method: &str, path: &str, payload: Option<&Value>) -> Result<Value> {
        let auth = self.api_token()?;
        Self::request(
            method,
            &format!("repos/{}/{path}", self.repo),
            payload,
            &auth,
        )
    }

    fn request(method: &str, path: &str, payload: Option<&Value>, auth: &str) -> Result<Value> {
        let mut cmd = command("curl");
        cmd.args([
            "--disable",
            "--request",
            method,
            "--silent",
            "--proto",
            "=https",
            "--max-time",
            "15",
            "--max-filesize",
            "2097152",
            "--config",
            "-",
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            "X-GitHub-Api-Version: 2026-03-10",
            "--write-out",
            "\n%{http_code}",
        ]);
        // token() accepts only a restricted alphabet. Quote the serialized
        // JSON again so its backslashes and quotes survive curl config parsing.
        let mut input = format!("header = \"Authorization: Bearer {auth}\"\n");
        if let Some(data) = payload {
            cmd.args(["--header", "Content-Type: application/json"]);
            input.push_str(&format!("data-binary = {}\n", json!(data.to_string())));
        }
        let mut child = cmd
            .arg(format!("https://api.github.com/{path}").trim_end_matches('/'))
            .stderr(Stdio::null())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting curl")?;
        let sent = child.stdin.take().unwrap().write_all(input.as_bytes());
        let output = child.wait_with_output()?;
        sent?;
        ensure!(output.status.success(), "GitHub API transport failed");
        let text = std::str::from_utf8(&output.stdout)?;
        let (body, status) = text
            .rsplit_once('\n')
            .context("missing GitHub response status")?;
        ensure!(
            status == if method == "POST" { "201" } else { "200" },
            "GitHub request failed (HTTP {})",
            status.parse::<u16>().unwrap_or_default()
        );
        if path.split('/').nth(3) == Some("statuses") && method == "POST" {
            Ok(Value::Null)
        } else {
            Ok(serde_json::from_str(body)?)
        }
    }

    fn post(&self, r: &Run) -> bool {
        let mut payload = json!({"context":r.context(),"state":r.phase.github(),
            "description":format!("ZipCI run #{}: {:?}",r.id,r.phase)});
        if let Some(base) = &self.details_base {
            payload["target_url"] = format!("{base}/{}", r.id).into();
        }
        for i in 0..3 {
            let sent = if r.check.is_some() {
                checks::publish(self, r)
            } else {
                self.api(&format!("statuses/{}", r.target.sha), Some(&payload))
                    .map(|_| ())
            };
            if sent.is_ok() {
                return true;
            }
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            if i < 2 {
                thread::sleep(Duration::from_millis(300 << i));
            }
        }
        eprintln!("GitHub status failed for run #{} ({:?})", r.id, r.phase);
        false
    }

    fn trusted(&self, target: &Target) -> Result<bool> {
        let Some(pr) = &target.review else {
            return Ok(true);
        };
        let current = self.api(&format!("pulls/{}", pr.number), None)?;
        if !self.pr_matches(&current, pr.number, &target.sha) {
            return Ok(false);
        }
        match (pr.id, pr.author) {
            (Some(id), None) => {
                let review = self.api(&format!("pulls/{}/reviews/{id}", pr.number), None)?;
                Ok(self.approved(&review, id, &target.sha))
            }
            (None, Some(author)) => {
                Ok(self.trusted_pr_authors.contains(&author) && current["user"]["id"] == author)
            }
            _ => Ok(false),
        }
    }

    fn cancelled(&self, id: u64) -> Result<bool> {
        if STOP.load(Ordering::Relaxed) {
            return Ok(true);
        }
        self.update(|q| Ok(q.get(id)?.phase == Phase::Cancelling))
    }

    // Only the service thread owns the process and it never signals PIDs
    // read from disk. Poll cancellation during both fetch and execution.
    fn supervise(&self, id: u64, cmd: &mut Command, limit: Duration) -> Result<Phase> {
        Self::watch(cmd, limit, || self.cancelled(id))
    }

    fn watch(
        cmd: &mut Command,
        limit: Duration,
        cancelled: impl Fn() -> Result<bool>,
    ) -> Result<Phase> {
        let deadline = Instant::now() + limit;
        let mut child = cmd.process_group(0).spawn()?;
        let mut check_cancel = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(if status.success() {
                    Phase::Success
                } else {
                    Phase::Failure
                });
            }
            // Keep short cache hits fast without reading the ledger on every poll.
            let now = Instant::now();
            let cancel = if now >= check_cancel {
                check_cancel = now + Duration::from_millis(180);
                cancelled()
            } else {
                Ok(false)
            };
            if !matches!(cancel, Ok(false)) || now >= deadline {
                // SAFETY: this live, unreaped child leads a private process group.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                child.wait()?;
                ensure!(cancel?, "execution timed out");
                return Ok(Phase::Cancelled);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn git_remote(&self) -> Result<(Command, String)> {
        if self.https_fetch {
            let mut fetch = git();
            use base64::{Engine, engine::general_purpose::STANDARD};
            let auth = STANDARD.encode(format!("x-access-token:{}", self.api_token()?));
            // Scoped to this fetch. Never put credentials in the URL, process
            // arguments, mirror config or a job, and never follow a rename.
            fetch
                .args(["-c", "http.followRedirects=false"])
                .env("GIT_ALLOW_PROTOCOL", "https")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"));
            Ok((fetch, format!("https://github.com/{}.git", self.repo)))
        } else {
            Ok((git_ssh(), format!("git@github.com:{}.git", self.repo)))
        }
    }

    fn fetch(&self, r: &Run, repo: &Path) -> Result<Phase> {
        if !repo.exists() {
            ensure!(
                git()
                    .args(["init", "--quiet", "--bare", "--template="])
                    .arg(repo)
                    .status()?
                    .success(),
                "cannot initialize mirror"
            );
        }
        let reference = match &r.target.review {
            // The synthetic refs/pull/N/head may lag a signed delivery. trusted()
            // checks this exact same-repository head both before and after fetch.
            Some(_) => {
                ensure!(
                    r.target.sha.len() == 40 && r.target.sha.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid PR head"
                );
                r.target.sha.clone()
            }
            None => format!("refs/heads/{}", self.branch),
        };
        let (mut fetch, url) = self.git_remote()?;
        fetch
            .arg("-C")
            .arg(repo)
            .args([
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                &url,
                &format!("+{reference}:refs/zipci/incoming"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The object can take time to reach the Git server serving this worker.
        // Keep the original deadline and require the exact verified head on every attempt.
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut delays = [1, 3].into_iter();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "fetch timed out");
            let phase = self.supervise(r.id, &mut fetch, remaining)?;
            if phase == Phase::Cancelled {
                return Ok(phase);
            }
            if phase == Phase::Success {
                let output = git()
                    .arg("-C")
                    .arg(repo)
                    .args(["rev-parse", "--verify", "refs/zipci/incoming^{commit}"])
                    .output()?;
                ensure!(output.status.success(), "missing fetched commit");
                if String::from_utf8(output.stdout)?.trim() == r.target.sha {
                    return Ok(Phase::Success);
                }
            }
            if let Some(seconds) = delays.next().filter(|_| r.target.review.is_some()) {
                for _ in 0..seconds * 5 {
                    if self.cancelled(r.id)? {
                        return Ok(Phase::Cancelled);
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    ensure!(!remaining.is_zero(), "fetch timed out");
                    thread::sleep(Duration::from_millis(200).min(remaining));
                }
                continue;
            }
            if phase == Phase::Success {
                return Ok(Phase::Stale);
            }
            let transport = if self.https_fetch {
                "HTTPS token and Contents read permission"
            } else {
                "SSH access"
            };
            bail!("fetch failed, check GitHub {transport} and the requested ref");
        }
    }

    fn profile_path(&self) -> &Path {
        self.profile
            .as_deref()
            .unwrap_or_else(|| Path::new(crate::onboard::DEFAULT_PROFILE))
    }

    // The operator controls the owner and all ancestor directories. Reject
    // obvious unsafe overrides before the runner reads host-side policy.
    fn check_policy(&self) -> Result<()> {
        for path in std::iter::once(self.profile_path()).chain(self.pipeline.as_deref()) {
            let metadata = path
                .symlink_metadata()
                .with_context(|| format!("reading policy {}", path.display()))?;
            ensure!(
                metadata.is_file() && metadata.mode() & 0o022 == 0,
                "{} must be a regular file without group or other writes",
                path.display()
            );
        }
        Ok(())
    }

    fn execute(&self, run: &Run, stage: &mut &'static str) -> Result<Phase> {
        *stage = "approval";
        if !self.trusted(&run.target)? {
            return Ok(Phase::Stale);
        }
        let repo = self.state.join("mirror.git");
        *stage = "fetch";
        let fetched = self.fetch(run, &repo)?;
        if fetched != Phase::Success {
            return Ok(fetched);
        }
        if self.cancelled(run.id)? {
            return Ok(Phase::Cancelled);
        }
        *stage = "approval";
        if !self.trusted(&run.target)? {
            return Ok(Phase::Stale);
        }
        let subject = git()
            .arg("-C")
            .arg(&repo)
            .args([
                "show",
                "-s",
                "--no-show-signature",
                "--format=%s",
                &run.target.sha,
            ])
            .output()?;
        if subject.status.success() {
            let title = commit_subject(&subject.stdout);
            self.update(|q| {
                q.get(run.id)?.title = Some(title);
                Ok(())
            })?;
        }
        *stage = "pending_status";
        ensure!(self.post(run), "cannot publish pending status");
        if self.cancelled(run.id)? {
            return Ok(Phase::Cancelled);
        }
        *stage = "approval";
        // Publishing can take several attempts. A review dismissed while
        // GitHub was responding must stop execution and close pending.
        ensure!(
            self.trusted(&run.target)?,
            "approval or PR head changed during status publication"
        );
        if self.cancelled(run.id)? {
            return Ok(Phase::Cancelled);
        }
        *stage = "policy";
        self.check_policy()?;
        *stage = "runner";
        let scope = run
            .target
            .review
            .as_ref()
            .map_or_else(|| "push".into(), |pr| format!("pr-{}", pr.number));
        let mut cmd = command(env::current_exe()?);
        cmd.arg("run")
            .arg("--repo")
            .arg(&repo)
            .arg("--rev")
            .arg(&run.target.sha)
            .arg("--profile")
            .arg(self.profile_path())
            .arg("--state")
            .arg(self.state.join("caches").join(scope))
            .arg("--report")
            .arg(self.report_path(run.id));
        self.execution
            .apply(&mut cmd, run.target.review.is_none())?;
        if let Some(jobs) = self.jobs {
            cmd.arg("--jobs").arg(jobs.to_string());
        }
        if let Some(name) = &run.job {
            cmd.arg("--target").arg(name);
        }
        if let Some(p) = &self.pipeline {
            cmd.arg("--pipeline").arg(p);
        }
        self.capture(run.id, cmd, |cmd| {
            self.supervise(run.id, cmd, Duration::from_secs(24 * 3600))
        })
    }

    fn capture<T>(
        &self,
        run_id: u64,
        mut cmd: Command,
        execute: impl FnOnce(&mut Command) -> Result<T>,
    ) -> Result<T> {
        cmd.env("ZIPCI_LIVE", "1")
            .env("ZIPCI_FAILED_OUTPUTS", "1")
            .env("ZIPCI_RUN_STATE", &self.state)
            .env("ZIPCI_RUN_ID", run_id.to_string());
        let mut log = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.log(run_id))?;
        let (mut output, writer) = std::os::unix::net::UnixStream::pair()?;
        let fd: std::os::fd::OwnedFd = writer.into();
        cmd.stdout(Stdio::from(fd.try_clone()?))
            .stderr(Stdio::from(fd));
        let state = self.state.clone();
        let capture = thread::spawn(move || -> Result<()> {
            let mut buffer = [0; 16384];
            let mut left = MAX_LOG;
            let mut truncated = false;
            loop {
                let read = output.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                let bytes = &buffer[..read];
                logs::append(&state, run_id, "@runner", &String::from_utf8_lossy(bytes))?;
                let take = left.min(read);
                log.write_all(&bytes[..take])?;
                left -= take;
                if take < read && !truncated {
                    writeln!(log, "\n[log truncated]")?;
                    truncated = true;
                }
            }
            Ok(())
        });
        let result = execute(&mut cmd);
        drop(cmd);
        capture
            .join()
            .map_err(|_| anyhow::anyhow!("log collector stopped"))??;
        result
    }

    fn worker(&self) -> Result<()> {
        // A service restart cannot reconstruct the old exit code. Keep logs,
        // never reuse a stale PID and require an explicit rerun.
        self.update(|q| {
            for run in &mut q.runs {
                if matches!(run.phase, Phase::Running | Phase::Cancelling) {
                    run.phase = Phase::Error;
                    run.failure_stage = Some("interrupted".into());
                }
                // Also recover terminal records from ledgers predating
                // status_pending. Queued cancellations and stale runs never post.
                if matches!(run.phase, Phase::Success | Phase::Failure | Phase::Error)
                    && !run.status_sent
                {
                    run.status_pending = true;
                }
            }
            q.discard_superseded();
            Ok(())
        })?;
        let mut schedule = delivery::Schedule::default();
        let mut maintenance = Instant::now() + Duration::from_secs(5);
        while !STOP.load(Ordering::Relaxed) {
            if Instant::now() >= maintenance {
                maintenance = retention::tick(self);
            }
            let item = self.update(|q| schedule.pick(q, self.checks_app_id))?;
            let Some(mut r) = item else {
                // Webhook acceptance unparks this thread immediately. Local
                // reruns arrive through the ledger from a separate process.
                thread::park_timeout(Duration::from_millis(350));
                continue;
            };
            if r.phase == Phase::Running {
                let mut stage = "listener";
                r.phase = match self.execute(&r, &mut stage) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("GitHub run #{}: {err}", r.id);
                        Phase::Error
                    }
                };
                // Commit the result and publication obligation together.
                self.update(|q| {
                    let stored = q.get(r.id)?;
                    if stored.phase == Phase::Cancelling {
                        r.phase = Phase::Cancelled;
                    }
                    r.status_pending = r.phase != Phase::Stale;
                    // Persist only fixed categories. Never copy API or process errors
                    // into the ledger or require parsing the service journal.
                    if matches!(r.phase, Phase::Error | Phase::Failure | Phase::Stale) {
                        stored.failure_stage = Some(stage.into());
                    }
                    stored.phase = r.phase;
                    stored.status_pending = r.status_pending;
                    q.discard_superseded();
                    Ok(())
                })?;
                maintenance = Instant::now();
            }
            if !r.status_pending {
                continue;
            }
            if self.post(&r) {
                self.update(|q| {
                    let stored = q.get(r.id)?;
                    stored.status_sent = true;
                    stored.status_pending = false;
                    Ok(())
                })?;
            } else {
                schedule.defer(r.id);
            }
        }
        Ok(())
    }
}

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

impl Config {
    fn webhook_key(&self) -> Result<Vec<u8>> {
        let file = self
            .secret_file
            .as_ref()
            .context("set dispatch=false for local recordings")?;
        self.check_policy()?;
        ensure!(
            private_meta(file)?.is_file(),
            "expected a private secret file"
        );
        let secret = hook::read_secret(file)?;
        ensure!(
            secret.len() >= 32 && self.independent(&secret)?,
            "use an independent webhook secret of at least 32 bytes"
        );
        Ok(secret)
    }

    fn events(&self) -> Vec<&'static str> {
        let mut events = vec!["push"];
        if !self.approvers.is_empty() {
            events.push("pull_request_review");
        }
        if !self.trusted_pr_authors.is_empty() {
            events.push("pull_request");
        }
        if self.checks_app_id.is_some() {
            events.push("check_run");
        }
        events
    }

    fn check(&self) -> Result<Value> {
        self.webhook_key()?;
        self.policy_report()
    }

    fn listener_active(&self) -> Result<bool> {
        let path = self.state.join("serve.lock");
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        // SAFETY: this live descriptor owns the probe lock only until drop.
        // An existing lock file survives shutdown, only a held lock counts.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            return Ok(false);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            Ok(true)
        } else {
            Err(err.into())
        }
    }

    fn policy_report(&self) -> Result<Value> {
        self.check_policy()?;
        let profile = crate::vm::Profile::load(self.profile_path())
            .map_err(|_| anyhow::anyhow!("invalid worker profile, run zipci server doctor"))?;
        if let Some(path) = self.pipeline.as_deref() {
            let file = path.to_str().context("invalid pipeline path")?;
            crate::Pipeline::from_file(file, &crate::agent::read(file)?)
                .map_err(|_| anyhow::anyhow!("invalid pinned pipeline"))?;
        }
        let mut report = self.settings();
        report["listener_active"] = self.listener_active()?.into();
        report["last_ping"] = Value::Null;
        let ledger = self.state.join("runs.json");
        if ledger.try_exists()? {
            let q: Ledger = serde_json::from_slice(&fs::read(ledger)?)?;
            ensure!(
                q.repo == self.repo && q.branch == self.branch,
                "use separate state for each repository and branch"
            );
            ensure!(
                q.record_only == self.record_only,
                "use separate state for local recordings and GitHub dispatch"
            );
            report["last_ping"] = json!(q.last_ping);
        }
        report["profile_id"] = profile.id.into();
        Ok(report)
    }

    fn settings(&self) -> Value {
        json!({"ok":true,"repo":self.repo,"branch":self.branch,
            "listen":self.listen,"state":self.state,"profile":self.profile_path(),
            "pipeline":self.pipeline,"jobs":self.jobs.unwrap_or(2),
            "approvers":self.approvers,"events":self.events(),"path":"/github",
            "online":false})
    }

    fn serve(self) -> Result<()> {
        let _owner = lock(&self.state.join("serve.lock"), true)
            .context("another GitHub listener owns this state")?;
        self.update(|_| Ok(()))?;
        let secret = self.webhook_key()?;
        let listener = TcpListener::bind(hook::loopback(&self.listen)?)?;
        listener.set_nonblocking(true)?;
        // SAFETY: this process only serves this listener. The C handler just
        // changes an atomic flag so the worker can reap its own child.
        unsafe {
            libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        }
        let cfg = std::sync::Arc::new(self);
        let runner = cfg.clone();
        let worker = thread::Builder::new()
            .name("zipci-github".into())
            .spawn(move || runner.worker())?;
        let wake = worker.thread().clone();
        let rx = hook::Receiver::new(
            &[
                "ping",
                "push",
                "pull_request",
                "pull_request_review",
                "check_run",
            ],
            secret,
            move |event, id, tag, body| {
                let code = cfg.enqueue(event, id, tag, body);
                if code == 202 {
                    wake.unpark();
                }
                code
            },
        );
        eprintln!("Listening for GitHub events on {}", listener.local_addr()?);
        let result = hook::serve(listener, rx, || {
            STOP.load(Ordering::Relaxed) || worker.is_finished()
        });
        STOP.store(true, Ordering::Relaxed);
        worker.thread().unpark();
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("GitHub worker stopped"))??;
        result
    }
}

const CLIENT_HELP: &str = "zipci client github <check|list|show|logs|cancel|rerun>
    --connection NAME --config /absolute/worker/FILE [--id ID] [--json]
Use a saved SSH connection and a service-user config path on the worker.
Use check [--online] for configuration and list for run IDs. Show, logs,
cancel and rerun require --id. Rerun accepts --target JOB. Returns JSON.
Use zipci server github --help on the worker for setup and registration.";

pub fn run(args: impl Iterator<Item = String>, client: bool) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    dispatch(args.into_iter(), client).inspect_err(|err| {
        if structured || client {
            println!("{}", json!({"ok":false, "error":err.to_string()}));
        }
    })
}

fn dispatch(mut args: impl Iterator<Item = String>, client: bool) -> Result<()> {
    let usage = if client { CLIENT_HELP } else { HELP };
    let mut connection = None;
    let action = args.next().unwrap_or_default();
    if !client && action == "init" {
        return init::run(args);
    }
    let mut url = None;
    let mut admin = None;
    let mut dry = false;
    let mut online = false;
    if !client && action == "record" {
        return record::run(args);
    }
    let mut config = None;
    let mut id = None;
    let mut before = None;
    let mut job = None;
    let mut follow = false;
    let mut failed_only = false;
    let mut structured = false;
    let mut help = matches!(action.as_str(), "" | "-h" | "--help");
    while let Some(a) = args.next() {
        match a.as_str() {
            "--online" if action == "check" && !online => online = true,
            "--dry-run" if action == "connect" && !dry => dry = true,
            "--url" if action == "connect" && url.is_none() => {
                url = Some(args.next().context("--url requires HTTPS endpoint")?)
            }
            "--admin-token-file" if action == "connect" && admin.is_none() => {
                admin = Some(PathBuf::from(
                    args.next().context("--admin-token-file requires FILE")?,
                ))
            }
            "--connection" if client && connection.is_none() => {
                connection = Some(
                    args.next()
                        .filter(|n| crate::name_ok(n) && !n.starts_with('-'))
                        .context("--connection requires NAME")?,
                );
            }
            "--config" if config.is_none() => {
                config = Some(args.next().context("--config requires FILE")?)
            }
            "--target" if action == "rerun" && job.is_none() => {
                job = Some(
                    args.next()
                        .filter(|n| crate::name_ok(n) && !n.starts_with('-'))
                        .context("--target requires a job name")?,
                );
            }
            "--failed" if !client && action == "rerun" && !failed_only => failed_only = true,
            "--job" if !client && action == "logs" && job.is_none() => {
                job = Some(args.next().context("--job requires NAME")?)
            }
            "--follow" if !client && action == "logs" && !follow => follow = true,
            "--before" if !client && before.is_none() && action == "history" => {
                before = Some(
                    args.next()
                        .context("--before requires ID")?
                        .parse::<u64>()?,
                )
            }
            "--id" if id.is_none() => {
                id = Some(args.next().context("--id requires ID")?.parse::<u64>()?)
            }
            "--json" if !structured => structured = true,
            "-h" | "--help" => help = true,
            _ => bail!("{usage}"),
        }
    }
    if help {
        if structured {
            println!("{}", json!({"ok":true,"usage":usage}))
        } else {
            println!("{usage}")
        }
        return Ok(());
    }
    ensure!(
        (!client && action == "history" && !(id.is_some() && before.is_some()))
            || matches!(
                action.as_str(),
                "connect" | "check" | "serve" | "show" | "logs" | "list" | "cancel" | "rerun"
            ) && id.is_some() == matches!(action.as_str(), "show" | "logs" | "cancel" | "rerun"),
        "{usage}"
    );
    let config = config.context(usage)?;
    if client {
        ensure!(!matches!(action.as_str(), "connect" | "serve"), "{usage}");
        return remote(
            &connection.context(usage)?,
            &config,
            &action,
            id,
            job.as_deref(),
            online,
        );
    }
    let cfg = Config::read(Path::new(&config))?;
    if action == "connect" {
        let result = cfg.connect(&url.context("--url required")?, admin.as_deref(), dry)?;
        println!("{result}");
        return Ok(());
    }
    if action == "check" {
        let mut result = cfg.check()?;
        if online {
            result["branch_sha"] = cfg.check_access()?.into();
            result["online"] = true.into();
        }
        if structured {
            println!("{result}");
        } else if online {
            println!(
                "Verified repository {} and branch {} at {}",
                cfg.repo, cfg.branch, result["branch_sha"]
            );
        } else {
            println!(
                "Local configuration valid for {} ({}) on {}. GitHub access and delivery untested.",
                cfg.repo, cfg.branch, cfg.listen
            );
        }
        return Ok(());
    }
    cfg.ensure_state()?;
    if action == "serve" {
        return cfg.serve();
    }
    if action == "history" {
        if let Some(id) = id {
            let mut detail = archive::detail(&cfg.state, id)?;
            detail["ok"] = true.into();
            println!("{detail}");
        } else {
            println!(
                "{}",
                json!({"ok":true,"runs":archive::page(&cfg.state,before,None)?})
            );
        }
        return Ok(());
    }
    if action == "list" {
        let runs = cfg.update(|q| Ok(q.runs.clone()))?;
        if structured {
            println!(
                "{}",
                json!({"ok":true,"repo":cfg.repo,"branch":cfg.branch,"runs":runs.iter().map(Run::summary).collect::<Vec<_>>()})
            )
        } else {
            for r in runs.iter().rev() {
                let source = r
                    .target
                    .review
                    .as_ref()
                    .map_or_else(|| cfg.branch.clone(), |p| format!("PR #{}", p.number));
                println!("{}\t{:?}\t{}\t{}", r.id, r.phase, source, r.target.sha);
            }
        }
        return Ok(());
    }
    let id = id.context(usage)?;
    if action == "show" {
        let result = cfg.update(|q| {
            let run = q.get(id)?;
            Ok(json!({"ok":true,"repo":cfg.repo,"branch":cfg.branch,"run":run.summary(),"report":cfg.report(run)?}))
        })?;
        println!("{result}");
        return Ok(());
    }
    if action == "logs" && (job.is_some() || follow) {
        let mut cursor = 0;
        loop {
            let page = logs::page(&cfg.state, id, job.as_deref().unwrap_or("@runner"), cursor)?;
            if structured {
                let mut result = serde_json::to_value(&page)?;
                result["ok"] = true.into();
                println!("{result}");
            } else {
                print!("{}", page.text);
                std::io::stdout().flush()?;
            }
            if page.done || (!follow && page.offset == cursor) {
                break;
            }
            if page.offset == cursor {
                thread::sleep(Duration::from_millis(300))
            }
            cursor = page.offset;
        }
        return Ok(());
    }
    if action == "logs" {
        let bytes = cfg.update(|q| {
            q.get(id)?;
            if archive::detail(&cfg.state, id)?["data_expired"] == true {
                return Ok(logs::EXPIRED.as_bytes().to_vec());
            }
            let path = cfg.log(id);
            if path.exists() {
                Ok(fs::read(path)?)
            } else {
                Ok(Vec::new())
            }
        })?;
        let text = String::from_utf8_lossy(&bytes);
        if structured {
            println!("{}", json!({"ok":true,"id":id,"log":text}))
        } else {
            let safe: String = text
                .chars()
                .filter(|ch| !ch.is_control() || matches!(ch, '\t' | '\n'))
                .collect();
            print!("{safe}");
        }
        return Ok(());
    }
    let run = cfg.control_target(id, action == "rerun", failed_only, job)?;
    if structured {
        println!("{}", json!({"ok":true,"run":run.summary()}))
    } else {
        println!("Run #{}: {:?}", run.id, run.phase);
    }
    Ok(())
}

// OpenSSH passes argv through a shell. Only forward validated flags and
// values. Never retry a mutation after a transport failure.
fn remote(
    name: &str,
    config: &str,
    action: &str,
    id: Option<u64>,
    job: Option<&str>,
    online: bool,
) -> Result<()> {
    ensure!(
        crate::remote::path_ok(config),
        "use a simple absolute config path on the worker"
    );
    let (pool, profile) = crate::onboard::saved(name)
        .map_err(|_| anyhow::anyhow!("invalid connection, check zipci client connections"))?;
    let worker = pool.single(name)?.bind(None, &profile.id);
    let mut cmd = crate::remote::ssh_command(worker.host, worker.program);
    cmd.args(["server", "github", action, "--config", config, "--json"]);
    if let Some(id) = id {
        cmd.arg("--id").arg(id.to_string());
    }
    if let Some(job) = job {
        cmd.args(["--target", job]);
    }
    if online {
        cmd.arg("--online");
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting SSH")?;
    let mut bytes = vec![];
    const MAX: u64 = 64 * 1024 * 1024;
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(MAX + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > MAX {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    ensure!((bytes.len() as u64) <= MAX, "worker reply too large");
    let mut reply: Value = serde_json::from_slice(&bytes)
        .context("expected worker JSON, check SSH and matching ZipCI versions")?;
    ensure!(
        status.success() && reply["ok"] == true,
        "{}",
        reply["error"]
            .as_str()
            .unwrap_or("worker command failed, inspect list before retrying")
    );
    if action == "check" {
        reply["matches_connection"] =
            json!(reply["profile_id"] == profile.id && reply["profile"] == worker.profile);
    }
    println!("{reply}");
    Ok(())
}
