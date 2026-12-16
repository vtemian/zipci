//! Verify a saved connection without executing a project's pipeline or sending
//! its files. The temporary checkout, cache and exported artifacts die together.
use crate::{name_ok, requirements::ALLOWLIST};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{Read, Seek},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MARKER: &str = "zipci-onboard-v1";

fn pipeline() -> String {
    // All interpolated values are compile-time constants. Use only sh builtins
    // so the check also works on the minimal guest without env or Bash.
    format!(
        r#"[jobs.probe]
inputs = []
timeout_secs = 30
cache = true
command = '''printf '%s\n' {MARKER} > "$ZIPCI_OUT/marker"'''

[jobs.verify]
inputs = []
needs = ["probe"]
timeout_secs = 30
cache = true
command = '''
IFS= read -r marker < "$ZIPCI_DEPS/probe/marker"
test "$marker" = {MARKER}
for tool in {}; do
    if test -n "$(command -v "$tool")"; then printf '%s\n' "$tool"; fi
done > "$ZIPCI_OUT/tools"
'''
"#,
        ALLOWLIST.join(" ")
    )
}

// A caller may be running inside a Git hook. In particular, never inherit
// GIT_DIR, a custom index, injected config or a hook/credential helper.
fn command(program: impl AsRef<std::ffi::OsStr>, dir: &Path) -> Result<Command> {
    let path = env::var_os("PATH").context("PATH is unset")?;
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env(
            "PATH",
            env::join_paths(env::split_paths(&path).filter(|p| p.is_absolute()))?,
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Ok(cmd)
}

// Keep the stdout report separate from guest and transport logs. Bound the
// outer invocation as well as each job's own transport and VM timeout.
fn execute(cmd: &mut Command, dir: &Path, seconds: u64) -> Result<Vec<u8>> {
    let mut report = tempfile::tempfile_in(dir)?;
    let mut child = cmd.stdout(report.try_clone()?).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "verification command failed");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("verification timed out");
        }
        thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        report.metadata()?.len() <= 65536,
        "oversized verification report"
    );
    report.rewind()?;
    let mut bytes = vec![];
    report.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn init(dir: &Path) -> Result<()> {
    for args in [
        &["init", "-q", "--template="][..],
        &[
            "-c",
            "user.name=ZipCI",
            "-c",
            "user.email=check@example.invalid",
            "commit",
            "-qm",
            "Worker check",
            "--allow-empty",
        ],
    ] {
        execute(
            command("git", dir)?
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(args),
            dir,
            10,
        )?;
    }
    fs::write(dir.join("proof.toml"), pipeline())?;
    Ok(())
}

fn summary(run: &Value, warm: bool) -> Result<Value> {
    let hits = if warm { 2 } else { 0 };
    ensure!(
        run["passed"] == true
            && run["hits"] == hits
            && run["executed"] == 2 - hits
            && run["elapsed_ms"].is_u64()
            && run["jobs"].as_object().is_some_and(|j| j.len() == 2),
        "unexpected verification counts"
    );
    for name in ["probe", "verify"] {
        let job = &run["jobs"][name];
        if warm {
            ensure!(
                job["status"] == "hit" && job["source"] == "local",
                "expected a local cache hit"
            );
        } else {
            ensure!(
                job["status"] == "executed" && job["worker"].is_string(),
                "expected a worker execution"
            );
        }
    }
    Ok(json!({"executed":run["executed"], "hits":run["hits"], "elapsed_ms":run["elapsed_ms"]}))
}

fn artifact(dir: &Path) -> Result<BTreeSet<String>> {
    let expected = format!("{MARKER}\n");
    let path = dir.join("probe/marker");
    ensure!(
        path.metadata()?.len() == expected.len() as u64 && fs::read(path)? == expected.as_bytes(),
        "invalid marker from probe"
    );
    let path = dir.join("verify/tools");
    ensure!(path.metadata()?.len() <= 4096, "oversized guest tool list");
    let mut tools = BTreeSet::new();
    for tool in fs::read_to_string(path)?.lines() {
        ensure!(
            ALLOWLIST.contains(&tool) && tools.insert(tool.to_owned()),
            "invalid guest tool list"
        );
    }
    ensure!(tools.contains("sh"), "guest did not report sh");
    Ok(tools)
}

pub(crate) fn verify(connection: &str) -> Result<Value> {
    ensure!(name_ok(connection), "invalid connection name");
    let tmp = tempfile::Builder::new()
        .prefix("zipci-check-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let dir = tmp.path();
    init(dir).context("could not initialize verification checkout")?;
    let run = |dest: &str, warm: bool| -> Result<_> {
        let mut cmd = command(env::current_exe()?, dir)?;
        cmd.env("HOME", env::var_os("HOME").context("HOME is unset")?)
            .args([
                "client",
                "run",
                "--pipeline",
                "proof.toml",
                "--connection",
                connection,
                "--state",
                "state",
                "--artifacts",
                dest,
                "--json",
            ]);
        if let Some(socket) = env::var_os("SSH_AUTH_SOCK") {
            cmd.env("SSH_AUTH_SOCK", socket);
        }
        let bytes = execute(&mut cmd, dir, 75)?;
        let report: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid verification report"))?;
        Ok((summary(&report, warm)?, artifact(&dir.join(dest))?))
    };
    let (cold, tools) = run("cold", false)
        .context("worker check failed, check SSH access and the worker profile")?;
    let (warm, cached) = run("warm", true).context("local cache verification failed")?;
    ensure!(cached == tools, "cached artifacts changed");
    Ok(json!({"ok":true,"cold":cold,"warm":warm,"tools":tools}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_round_trip_requires_the_expected_marker() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let p = crate::Pipeline::parse(&pipeline())?;
        assert_eq!(p.jobs["verify"].needs, ["probe"]);
        for name in ["probe", "verify"] {
            let job = &p.jobs[name];
            assert!(job.inputs.is_empty() && job.cache && job.timeout_secs == 30);
            fs::create_dir(root.join(name))?;
        }
        let shell = |name: &str| {
            Command::new("/bin/sh")
                .current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("ZIPCI_OUT", root.join(name))
                .env("ZIPCI_DEPS", root)
                .args(["-ec", &p.jobs[name].command])
                .status()
        };
        assert!(shell("probe")?.success() && shell("verify")?.success());
        assert!(artifact(root)?.contains("sh"));
        fs::write(root.join("verify/tools"), "sh\nunexpected\n")?;
        assert!(artifact(root).is_err());
        fs::write(root.join("probe/marker"), "wrong\n")?;
        assert!(!shell("verify")?.success());
        Ok(())
    }

    #[test]
    fn rejects_remote_hits_and_unexpected_executions() -> Result<()> {
        let mut run = json!({"passed":true,"hits":2,"executed":0,"elapsed_ms":1,
            "jobs":{"probe":{"status":"hit","source":"local"},"verify":{"status":"hit","source":"local"}}});
        assert_eq!(summary(&run, true)?["hits"], 2);
        assert!(summary(&run, false).is_err());
        run["jobs"]["probe"]["source"] = "shared".into();
        assert!(summary(&run, true).is_err());
        run["hits"] = 0.into();
        run["executed"] = 2.into();
        for name in ["probe", "verify"] {
            run["jobs"][name] = json!({"status":"executed","worker":"default"});
        }
        assert_eq!(summary(&run, false)?["executed"], 2);
        assert!(summary(&run, true).is_err());
        Ok(())
    }
}
