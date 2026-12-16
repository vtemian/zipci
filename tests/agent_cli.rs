//! Exercise noninteractive onboarding through the installed command surface.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{env, fs, os::unix::fs::symlink, path::PathBuf, process::Command};
use tempfile::TempDir;

const CI: &str = ".github/workflows/ci.yml";
const WORKFLOW: &str = r#"on: [push]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: touch must-not-run
  test:
    runs-on: ubuntu-latest
    needs: build
    steps:
      - run: make test
"#;

// Pin both proof commands and every input byte. This peer never runs shell
// commands and rejects a checkout, workflow script or extra payload on the wire.
const SSH: &str = r#"#!/usr/bin/env python3
import json
import signal
import sys
from pathlib import Path

signal.alarm(15)
home = Path.home()
args = sys.argv[sys.argv.index("--") + 1:]
with (home / "ssh.log").open("a") as log:
    print(*args, file=log)
assert args[:2] == ["ci-test", "/usr/bin/zipci"]
profile = "/srv/zipci/bundle/profile.toml"
server = json.loads((home / "doctor.json").read_text())
if args[2:] == ["doctor", "--server", "--profile", profile, "--json"]:
    print(json.dumps(server))
    sys.exit(0)

assert args[2:] == ["worker", "--profile", profile]
reader, writer = sys.stdin.buffer, sys.stdout.buffer

def receive():
    size = int.from_bytes(reader.read(4), "big")
    return json.loads(reader.read(size))

def send(obj):
    frame = json.dumps(obj).encode()
    writer.write(len(frame).to_bytes(4, "big") + frame)
    writer.flush()

assert receive() == {"version": 1, "named": None}
identity = json.dumps([1, server["profile"]["id"], False, False, None], separators=(",", ":"))
send({"Ready": {"version": 1, "identity": identity}})
job = receive()
assert set(job) == {"command", "timeout_ms"} and 0 < job["timeout_ms"] <= 30000
marker = b"zipci-onboard-v1\n"
if job["command"] == r'''printf '%s\n' zipci-onboard-v1 > "$ZIPCI_OUT/marker"''':
    assert receive() == []
    path, data = "marker", marker
else:
    assert job["command"] == r'''IFS= read -r marker < "$ZIPCI_DEPS/probe/marker"
test "$marker" = zipci-onboard-v1
for tool in bash bun cargo cat cc clang cmake composer curl docker dotnet env gcc git go grep java javac make mvn node npm npx pg_isready php pip pip3 pnpm pre-commit pytest python python3 redis-cli ruby ruff rustc sh sha256sum sort uv yarn; do
    if test -n "$(command -v "$tool")"; then printf '%s\n' "$tool"; fi
done > "$ZIPCI_OUT/tools"
'''
    assert receive() == [{"path": "deps/probe/marker", "size": len(marker), "executable": False}]
    assert reader.read(len(marker)) == marker
    path, data = "tools", b"bash\nenv\nsh\n"
assert reader.read() == b""
send({"Reply": {"code": 0, "log": ""}})
send([{"path": path, "size": len(data), "executable": False}])
writer.write(data)
"#;

struct Repo(TempDir);

impl Repo {
    fn new(files: &[(&str, &str)]) -> Result<Self> {
        let repo = Self(tempfile::tempdir()?);
        fs::create_dir_all(repo.path(".github/workflows"))?;
        fs::write(repo.path("input"), "fixture")?;
        for (path, text) in files {
            fs::write(repo.path(path), text)?;
        }
        fs::write(
            repo.0.path().join("doctor.json"),
            json!({
                "ok": true, "version": env!("CARGO_PKG_VERSION"), "role": "server",
                "profile": {"id": "a".repeat(64), "fixed_root": false, "writable_root": false}
            })
            .to_string(),
        )?;
        // Create the executable in a child to avoid writable handles in concurrent forks.
        let status = repo
            .command("/bin/sh")
            .args([
                "-ec",
                r#"printf '%s' "$1" > "$HOME/ssh"; chmod 700 "$HOME/ssh""#,
                "fixture",
                SSH,
            ])
            .status()?;
        ensure!(status.success());
        repo.git(&["init", "-q"])?;
        repo.git(&["add", "."])?;
        repo.git(&["commit", "-qm", "seed"])?;
        Ok(repo)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join("repo").join(name)
    }

    fn command(&self, executable: impl AsRef<std::ffi::OsStr>) -> Command {
        let home = self.0.path();
        let path = env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(home.to_owned()).chain(env::split_paths(&path));
        let mut cmd = Command::new(executable);
        cmd.current_dir(self.path(""))
            .env_clear()
            .env("HOME", home)
            .env("PATH", env::join_paths(paths).unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = self
            .command("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?)
    }

    fn onboard(&self, args: &[&str], ok: bool) -> Result<Value> {
        let bin =
            env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
        let output = self
            .command(bin)
            .args(["client", "onboard"])
            .args(args)
            .arg("--json")
            .output()?;
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("PRIVATE_FIXTURE"));
        }
        ensure!(output.status.success() == ok, "{output:?}");
        let v: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(v["ok"], ok);
        if ok {
            assert!(v["next"].as_str().is_some_and(|s| !s.is_empty()));
        } else {
            assert!(v["error"].as_str().is_some_and(|s| !s.is_empty()));
        }
        assert!(!self.path("must-not-run").exists());
        Ok(v)
    }

    fn assert_offline(&self) {
        assert!(!self.0.path().join("ssh.log").exists());
        assert!(!self.0.path().join(".config").exists());
    }
}

#[test]
fn preview_then_convert_and_enroll_without_running_or_committing() -> Result<()> {
    let repo = Repo::new(&[(CI, WORKFLOW)])?;
    let head = repo.git(&["rev-parse", "HEAD"])?;
    let preview = repo.onboard(&["--host", "ci-test", "--dry-run"], true)?;
    assert_eq!(preview["mode"], "github-actions");
    assert_eq!(preview["jobs"], 2);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["created"], false);
    assert!(repo.git(&["status", "--porcelain"])?.is_empty());
    repo.assert_offline();

    let applied = repo.onboard(&["--host", "ci-test"], true)?;
    assert_eq!(applied["file"], "zipci.toml");
    assert_eq!(applied["created"], true);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(repo.git(&["rev-parse", "HEAD"])?, head);
    assert_eq!(repo.git(&["status", "--porcelain"])?, "?? zipci.toml\n");
    assert_eq!(fs::read_to_string(repo.path(CI))?, WORKFLOW);
    let home = repo.0.path();
    let calls = fs::read_to_string(home.join("ssh.log"))?;
    assert_eq!(calls.lines().count(), 1);
    assert!(calls.contains("ci-test") && calls.contains("doctor"));
    assert!(
        home.join(".config/zipci/connections/default/workers.toml")
            .is_file()
    );

    let generated = fs::read_to_string(repo.path("zipci.toml"))?;
    let config: toml::Value = toml::from_str(&generated)?;
    let test = &config["jobs"]["test"];
    assert_eq!(test["needs"][0].as_str(), Some("build"));
    assert!(test["command"].as_str().unwrap().contains("make test"));
    assert_eq!(test["cache"].as_bool(), Some(false));
    let again = repo.onboard(&[], true)?;
    assert_eq!(again["mode"], "existing");
    assert_eq!(again["created"], false);
    repo.onboard(&["--workflow", CI], false)?;
    assert_eq!(fs::read_to_string(repo.path("zipci.toml"))?, generated);
    Ok(())
}

#[test]
fn verify_probes_only_the_worker_and_reuses_both_cached_artifacts() -> Result<()> {
    let repo = Repo::new(&[(CI, WORKFLOW), ("private", "PRIVATE_FIXTURE")])?;
    let preview = repo.onboard(&["--host", "ci-test", "--verify", "--dry-run"], true)?;
    assert_eq!(preview["status"], "preview");
    assert!(preview.get("verification").is_none());
    repo.assert_offline();

    let result = repo.onboard(&["--host", "ci-test", "--verify"], true)?;
    let proof = &result["verification"];
    assert_eq!(proof["ok"], true);
    assert_eq!(proof["cold"]["executed"], 2);
    assert_eq!(proof["cold"]["hits"], 0);
    assert_eq!(proof["warm"]["executed"], 0);
    assert_eq!(proof["warm"]["hits"], 2);
    assert_eq!(result["status"], "review_tools");
    assert_eq!(result["missing_tools"], json!(["make"]));
    assert!(result.get("run_command").is_none());

    let log = fs::read_to_string(repo.0.path().join("ssh.log"))?;
    let calls: Vec<_> = log
        .lines()
        .map(|line| line.split_whitespace().nth(2).unwrap())
        .collect();
    assert_eq!(calls, ["doctor", "worker", "worker"]);
    Ok(())
}

#[test]
fn choose_explicitly_among_sorted_workflows() -> Result<()> {
    let other = ".github/workflows/release.yaml";
    let repo = Repo::new(&[(other, WORKFLOW), (CI, "jobs: {}")])?;
    let error = repo.onboard(&[], false)?;
    assert_eq!(error["workflows"], json!([CI, other]));
    assert!(repo.git(&["status", "--porcelain"])?.is_empty());
    let selected = repo.onboard(&["--workflow", other], true)?;
    assert_eq!(selected["mode"], "github-actions");
    assert_eq!(selected["jobs"], 2);
    assert_eq!(repo.git(&["status", "--porcelain"])?, "?? zipci.toml\n");
    repo.assert_offline();
    Ok(())
}

#[test]
fn starter_only_when_no_workflow_or_pipeline_exists() -> Result<()> {
    let repo = Repo::new(&[])?;
    repo.onboard(&["--workflow", CI], false)?;
    let starter = repo.onboard(&[], true)?;
    assert_eq!(starter["mode"], "starter");
    assert_eq!(starter["jobs"], 2);
    assert_eq!(starter["created"], true);
    let bad = "[jobs.test]\ncommand='true'\ninputs=[]\nneeds=['absent']\n";
    fs::write(repo.path("zipci.toml"), bad)?;
    repo.onboard(&[], false)?;
    assert_eq!(fs::read_to_string(repo.path("zipci.toml"))?, bad);
    repo.assert_offline();
    Ok(())
}

#[test]
fn unsupported_workflows_and_invalid_graphs_fail_before_enrollment() -> Result<()> {
    for invalid in [
        WORKFLOW.replace("make test", "echo ${{ secrets.PRIVATE_FIXTURE }}"),
        WORKFLOW.replace("make test", "make test\n        if: always()"),
        WORKFLOW.replace("needs: build", "needs: missing"),
        WORKFLOW.replace("needs: build", "needs: test"),
    ] {
        let repo = Repo::new(&[(CI, &invalid)])?;
        repo.onboard(&["--host", "ci-test"], false)?;
        assert!(repo.git(&["status", "--porcelain"])?.is_empty());
        repo.assert_offline();
    }
    Ok(())
}

#[test]
fn never_follow_workflow_or_pipeline_symlinks() -> Result<()> {
    let repo = Repo::new(&[])?;
    let outside = repo.0.path().join("outside");
    fs::write(&outside, WORKFLOW)?;
    symlink(&outside, repo.path(CI))?;
    repo.onboard(&[], false)?;
    repo.onboard(&["--workflow", CI], false)?;
    assert!(!repo.path("zipci.toml").exists());
    fs::remove_file(repo.path(CI))?;
    let target = repo.0.path().join("missing");
    symlink(&target, repo.path("zipci.toml"))?;
    repo.onboard(&[], false)?;
    assert!(repo.path("zipci.toml").is_symlink());
    assert!(!target.exists());
    repo.assert_offline();
    Ok(())
}

#[test]
fn expands_static_axes_fans_in_and_caches_only_requested_jobs() -> Result<()> {
    let source = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        version: [3.10, "3.11"]
        backend: [sqlite, postgres]
    env:
      VERSION: ${{ matrix.version }}
    steps:
      - name: Run ${{ matrix.backend }}
        run: ./test ${{ matrix.backend }}
  report:
    needs: test
    runs-on: ubuntu-latest
    steps: [{run: echo done}]
"#;
    let repo = Repo::new(&[(CI, source)])?;
    let preview = repo.onboard(&["--dry-run"], true)?;
    assert_eq!(preview["jobs"], 5);
    let ids = json!(["test__1", "test__2", "test__3", "test__4"]);
    assert_eq!(preview["graph"]["report"]["needs"], ids);
    repo.onboard(&["--cache-job", "unknown"], false)?;
    let checked = repo.onboard(&["--cache-job", "test__1", "--cache-job", "test__3"], true)?;
    assert_eq!(checked["graph"]["test__1"]["cache"], true);
    assert_eq!(checked["graph"]["report"]["cache"], false);
    let config: toml::Value = toml::from_str(&fs::read_to_string(repo.path("zipci.toml"))?)?;
    assert_eq!(config["jobs"]["test__3"]["cache"].as_bool(), Some(true));
    let jobs = config["jobs"].as_table().unwrap();
    let mut commands = jobs
        .values()
        .filter_map(|j| j["command"].as_str())
        .collect::<Vec<_>>();
    commands.sort();
    assert_eq!(
        commands
            .iter()
            .filter(|s| s.contains("VERSION=3.10"))
            .count(),
        2
    );
    assert_eq!(
        commands
            .iter()
            .filter(|s| s.contains("test postgres"))
            .count(),
        2
    );
    assert!(!commands.iter().any(|s| s.contains("${{")));
    repo.assert_offline();
    Ok(())
}

#[test]
fn refuses_unsafe_or_ambiguous_matrix_expansion() -> Result<()> {
    let template = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {version: [1, 2]}}
    steps: [{run: 'echo ${{ matrix.version }}'}]
  finish:
    runs-on: ubuntu-latest
    steps: [{run: echo ok}]
"#;
    for invalid in [
        template.replace("[1, 2]", "['$(touch must-not-run)']"),
        template.replace("[1, 2]", "[]"),
        template.replace("matrix.version", "secrets.PRIVATE_FIXTURE"),
        template.replace("matrix.version", "matrix.unknown"),
        template.replace("finish:", "test__1:"),
        template.replace("strategy: {", "strategy: {max-parallel: 1, "),
        template.replace("version: [1, 2]", "include: [{version: 1}]"),
        template
            .replace("echo ${{ matrix.version }}", "echo ok")
            .replacen(
                "runs-on: ubuntu-latest",
                "runs-on: ubuntu-latest\n    needs: '${{ matrix.version }}'",
                1,
            ),
    ] {
        let repo = Repo::new(&[(CI, &invalid)])?;
        repo.onboard(&[], false)?;
        assert!(!repo.path("zipci.toml").exists());
        repo.assert_offline();
    }
    Ok(())
}
