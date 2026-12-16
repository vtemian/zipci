//! Public CLI against a disposable Git repository and a framed SSH worker peer.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{env, fs, os::unix::fs::symlink, path::Path, process::Command};
use tempfile::TempDir;

const PIPELINE: &str = r#"
[jobs.build]
command = "private-command-marker"
inputs = ["code"]
cache = true
[jobs.test]
command = "test"
inputs = []
needs = ["build"]
cache = true
[jobs.live]
command = "live"
inputs = []
"#;

// Only emit the selected file. Other source changes can force a rebuild
// without invalidating the consumer.
const SSH: &str = r#"#!/usr/bin/env python3
import json, signal, sys
from pathlib import Path
signal.alarm(15)
assert sys.argv[sys.argv.index("--") + 1:] == ["mock-ci", "/bin/zipci", "worker", "--profile", "/profile"]
root = Path.home()
reader, writer = sys.stdin.buffer, sys.stdout.buffer

def receive():
    size = int.from_bytes(reader.read(4), "big")
    return json.loads(reader.read(size))

def send(obj):
    frame = json.dumps(obj).encode()
    writer.write(len(frame).to_bytes(4, "big") + frame)
    writer.flush()

assert receive() == {"version":1,"named":None}
identity = json.dumps([1, "a"*64, False, False, None], separators=(",",":"))
send({"Ready":{"version":1,"identity":identity}})
job = receive()
with (root / "calls").open("a") as out:
    print("job", file=out)
files = {e["path"]: reader.read(e["size"]) for e in receive()}
data = files["deps/build/result" if job["command"] == "test" else "src/code/input"]
if (root / "fail").exists():
    send({"Reply":{"code":3,"log":"expected failure"}})
else:
    send({"Reply":{"code":0,"log":""}})
    send([{"path":"result","size":len(data),"executable":False}])
    writer.write(data)
"#;

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn profile(root: &Path, digit: &str) -> Result<()> {
    fs::write(
        root.join("profile"),
        format!(
            "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
            digit.repeat(64)
        ),
    )?;
    Ok(())
}

fn repo() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::create_dir(root.join("code"))?;
    for name in ["code/input", "code/removed", "code/mode", "code-other"] {
        fs::write(root.join(name), "original")?;
    }
    fs::write(root.join("zipci.toml"), PIPELINE)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial"])?;
    profile(root, "a")?;
    fs::write(
        root.join("pool"),
        "[[workers]]\nname='one'\nhost='mock-ci'\nprogram='/bin/zipci'\nprofile='/profile'\nslots=1\n",
    )?;
    // Close all write handles before concurrent tests fork.
    ensure!(
        Command::new("/bin/sh")
            .current_dir(root)
            .args([
                "-ec",
                r#"printf '%s' "$1" > ssh && chmod 700 ssh"#,
                "sh",
                SSH
            ])
            .status()?
            .success()
    );
    Ok(dir)
}

fn cli(root: &Path, action: &str) -> Result<Value> {
    let mut cmd = Command::new(
        env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    );
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_path_buf())
                    .chain(env::split_paths(&env::var_os("PATH").unwrap())),
            )?,
        )
        .args([
            "client",
            action,
            "--json",
            "--state",
            "state",
            "--profile",
            "profile",
        ]);
    if action == "run" {
        cmd.args(["--workers", "pool", "--target", "test"]);
    }
    let output = cmd.output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success() == (action == "plan" || !root.join("fail").exists()),
        "{stderr}"
    );
    ensure!(!output.stdout.is_empty(), "{stderr}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn cli_explains_changes_from_the_last_success_without_invalidating_identical_outputs() -> Result<()>
{
    let dir = repo()?;
    let root = dir.path();
    let first = cli(root, "plan")?;
    for (job, reason) in [
        ("build", "first_run"),
        ("test", "pending"),
        ("live", "disabled"),
    ] {
        assert_eq!(
            first["jobs"][job]["cache_explanation"],
            json!({"reasons":[reason]})
        );
    }
    assert!(!root.join("state").exists());
    let run = cli(root, "run")?;
    for job in ["build", "test"] {
        assert_eq!(
            run["jobs"][job]["cache_explanation"]["reasons"],
            json!(["first_run"])
        );
    }
    let warm = cli(root, "run")?;
    assert_eq!(warm["executed"], 0);
    assert_eq!(
        warm["jobs"]["test"]["cache_explanation"],
        json!({"reasons":["hit"]})
    );
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 2);
    fs::write(root.join("code-other"), "unselected")?;
    fs::remove_file(root.join("code/removed"))?;
    fs::write(root.join("code/added"), "new")?;
    fs::write(root.join("code/input"), "changed")?;
    git(root, &["add", "code", "code-other"])?;
    git(root, &["update-index", "--chmod=+x", "code/mode"])?;
    git(root, &["commit", "-qm", "inputs"])?;
    let expected = json!({
        "reasons":["inputs_changed"],"previous_commit":run["commit"],
        "changes":{"added":["code/added"],"removed":["code/removed"],"modified":["code/input","code/mode"]}
    });
    let plan = cli(root, "plan")?;
    assert_eq!(plan["jobs"]["build"]["cache_explanation"], expected);
    fs::write(root.join("fail"), "")?;
    let failed = cli(root, "run")?;
    assert_eq!(failed["passed"], false);
    assert_eq!(failed["jobs"]["build"]["cache_explanation"], expected);
    fs::remove_file(root.join("fail"))?;
    let retried = cli(root, "run")?;
    assert_eq!(retried["jobs"]["build"]["cache_explanation"], expected);
    assert_eq!(
        retried["jobs"]["test"]["cache_explanation"],
        json!({
            "reasons":["upstream_changed"],"upstream":["build"],"previous_commit":run["commit"]
        })
    );
    fs::write(root.join("code/added"), "rebuild only")?;
    git(root, &["commit", "-qam", "harmless"])?;
    let partial = cli(root, "run")?;
    assert_eq!(partial["executed"], 1);
    assert_eq!(partial["jobs"]["test"]["status"], "hit");
    Ok(())
}

#[test]
fn cli_distinguishes_eviction_recipe_and_unusable_history() -> Result<()> {
    let dir = repo()?;
    let root = dir.path();
    cli(root, "run")?;
    let hints = root.join("state/explain-v1");
    for entry in fs::read_dir(&hints)? {
        assert!(!fs::read_to_string(entry?.path())?.contains("private-command-marker"));
    }
    let plan = cli(root, "plan")?;
    let key = plan["jobs"]["build"]["key"].as_str().unwrap();
    fs::remove_dir_all(root.join("state/objects").join(key))?;
    assert_eq!(
        cli(root, "plan")?["jobs"]["build"]["cache_explanation"]["reasons"],
        json!(["result_missing"])
    );
    profile(root, "b")?;
    let updated = PIPELINE
        .replace("private-command-marker", "updated")
        .replace(
            "inputs = [\"code\"]",
            "timeout_secs = 10\ninputs = [\"code/input\"]",
        );
    fs::write(root.join("zipci.toml"), updated)?;
    git(root, &["commit", "-qam", "recipe"])?;
    let reason = cli(root, "plan")?["jobs"]["build"]["cache_explanation"].clone();
    assert_eq!(
        reason["reasons"],
        json!([
            "runtime_changed",
            "command_changed",
            "timeout_changed",
            "inputs_changed",
            "selection_changed"
        ])
    );
    assert_eq!(reason["details_limited"], true);
    profile(root, "a")?;
    fs::rename(&hints, root.join("previous"))?;
    symlink(root.join("previous"), &hints)?;
    let run = cli(root, "run")?;
    assert_eq!(
        run["jobs"]["build"]["cache_explanation"]["reasons"],
        json!(["history_unavailable"])
    );
    assert_eq!(cli(root, "run")?["executed"], 0);
    Ok(())
}

#[test]
fn cli_bounds_changed_paths() -> Result<()> {
    let dir = repo()?;
    let root = dir.path();
    cli(root, "run")?;
    for i in 0..21 {
        fs::write(root.join(format!("code/new-{i:02}")), "additional")?;
    }
    git(root, &["add", "code"])?;
    git(root, &["commit", "-qm", "large"])?;
    let plan = cli(root, "plan")?;
    let details = &plan["jobs"]["build"]["cache_explanation"];
    assert_eq!(details["changes"]["added"].as_array().unwrap().len(), 16);
    assert_eq!(details["details_limited"], true);
    Ok(())
}
