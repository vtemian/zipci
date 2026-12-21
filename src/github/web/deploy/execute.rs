use super::{Config, Project, archive};
use anyhow::{Context, Result};
use rusqlite::params;
use serde_json::Value;
use std::{
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

fn invoke(project: &Project, repo: &Config, id: i64, row: &Value) -> Result<bool> {
    let field = |key: &str| row[key].as_str().context("missing deployment field");
    let env = project
        .environments
        .get(field("environment")?)
        .context("unknown environment")?;
    env.validate()?;
    let run = row["run_id"].as_i64().context("missing run ID")?;
    let mut cmd = Command::new(&env.command);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .args([
            "--repo",
            &repo.repo,
            "--environment",
            &env.name,
            "--deployment-id",
            &id.to_string(),
            "--run-id",
            &run.to_string(),
            "--sha",
            field("sha")?,
            "--ref",
            field("ref")?,
        ]);

    // Keep an orphaned foreground command from racing the restarted service.
    // Only the deployment lease loses CLOEXEC, and only in this child.
    let lease = project.lease.as_raw_fd();
    // SAFETY: the descriptor stays open through spawn, and fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(lease, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(env.timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                // SAFETY: the unreaped child leads its own process group.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                child.wait()?;
                return Ok(false);
            }
        }
    }
}

fn finish(repo: &Config, id: i64, ok: bool) -> Result<()> {
    archive::open(&repo.state)?.execute(
        "UPDATE deployments SET status=?1,finished=?2
        WHERE id=?3 AND status='running'",
        params![if ok { "success" } else { "failure" }, archive::now()?, id],
    )?;
    Ok(())
}

// The running row is committed before scheduling. Disconnects cannot cancel
// the worker. A lost completion keeps the environment blocked until recovery.
pub(super) fn start(project: Arc<Project>, repo: Arc<Config>, id: i64, row: Value) {
    tokio::task::spawn_blocking(move || {
        let ok = invoke(&project, &repo, id, &row).unwrap_or(false);
        if finish(&repo, id, ok).is_err() {
            eprintln!("Failed to record deployment {id} completion");
        }
    });
}
