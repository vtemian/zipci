use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tempfile::TempDir;

// This peer exercises the public worker transport without Firecracker or SSH.
// A barrier inside the two producers proves overlap without timing the CLI.
const PEER: &str = r#"#!/usr/bin/env python3
import json
import signal
import sys
import time
from pathlib import Path

signal.alarm(30)
program = Path(__file__).resolve()
root = program.parent
with (root / "calls").open("a") as calls:
    print(program.name, file=calls)
assert sys.argv[1:3] == ["worker", "--profile"]
assert Path(sys.argv[3]).resolve() == root / "worker.toml"
reader, writer = sys.stdin.buffer, sys.stdout.buffer

def receive():
    size = int.from_bytes(reader.read(4), "big")
    return json.loads(reader.read(size))

def send(obj):
    frame = json.dumps(obj).encode()
    writer.write(len(frame).to_bytes(4, "big") + frame)
    writer.flush()

hello = receive()
assert hello["version"] == 1 and hello.get("named") is None
fingerprint = Path(sys.argv[3]).read_text().split("'")[1]
identity = json.dumps([1, fingerprint, False, False, None], separators=(",", ":"))
send({"Ready": {"version": 1, "identity": identity}})
if not reader.peek(1):
    sys.exit(0)
(root / "submitted").touch()
job = receive()
name = job["command"]
assert 0 < job["timeout_ms"] <= 600000
(root / (name + ".worker")).write_text(program.name)
files = {e["path"]: (reader.read(e["size"]), e["executable"]) for e in receive()}

if name == "merge":
    assert files == {"deps/left/bin/result": (b"left\0input\n", True),
                     "deps/right/bin/result": (b"right\0input\n", False)}
    data = b"merged"
else:
    assert files == {"src/input": (b"\0input\n", False)}
    data = name.encode() + files["src/input"][0]
    if name in ("left", "right"):
        (root / (program.name + ".ready")).touch()
        while not all((root / (p + ".ready")).exists() for p in ("first", "second")):
            time.sleep(0.01)

if (root / "guest-failure").exists():
    send({"Reply": {"code": 23, "log": "deliberate guest failure"}})
else:
    send({"Reply": {"code": 0, "log": "finished " + name}})
    send([{"path": "bin/result", "size": len(data), "executable": name == "left"}])
    writer.write(data)
"#;

fn profile(id: &str) -> String {
    format!(
        "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
        id.repeat(64)
    )
}

fn fixture(pipeline: &str) -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("zipci.toml"), pipeline)?;
    fs::write(root.join("input"), b"\0input\n")?;
    for args in [
        &["init", "-q"][..],
        &["add", "input", "zipci.toml"],
        &["commit", "-qm", "test"],
    ] {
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
    }
    fs::write(root.join("profile.toml"), profile("a"))?;
    let remote = root.join("worker.toml");
    fs::write(&remote, profile("a"))?;
    let mut workers = String::new();
    for name in ["first", "second"] {
        let program = root.join(name);
        fs::write(&program, PEER)?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        workers.push_str(&format!(
            "[[workers]]\nname='{name}'\nhost='local'\nprogram={program:?}\nprofile={remote:?}\nslots=1\n"
        ));
    }
    fs::write(root.join("workers.toml"), workers)?;
    Ok(dir)
}

fn coordinator(root: &Path) -> Command {
    let mut cmd = Command::new(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    );
    cmd.current_dir(root).args([
        "run",
        "--workers",
        "workers.toml",
        "--profile",
        "profile.toml",
        "--state",
        "state",
    ]);
    cmd
}

fn run(root: &Path, label: &str, success: bool) -> Result<(Value, String)> {
    let report = format!("{label}.json");
    let output = coordinator(root)
        .args(["--report", &report, "--artifacts", label])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    ensure!(output.status.success() == success, "{label}: {stderr}");
    let json: Value = serde_json::from_slice(
        &fs::read(root.join(report)).with_context(|| format!("{label}: {stderr}"))?,
    )?;
    assert_eq!(json["passed"], success, "{stderr}");
    Ok((json, stderr))
}

#[test]
fn workers_run_in_parallel_transfer_artifacts_and_skip_warm_launches() -> Result<()> {
    let dir = fixture(
        r#"
[jobs.left]
command = "left"
inputs = ["input"]
cache = true
[jobs.right]
command = "right"
inputs = ["input"]
cache = true
[jobs.merge]
command = "merge"
needs = ["left", "right"]
inputs = []
cache = true
"#,
    )?;
    let root = dir.path();
    // The coordinator must use the sum of worker slots when --jobs is absent.
    let (cold, _) = run(root, "cold", true)?;
    assert_eq!(cold["executed"], 3);
    assert_eq!(cold["hits"], 0);
    let jobs = &cold["jobs"];
    for name in ["left", "right", "merge"] {
        let peer = fs::read_to_string(root.join(format!("{name}.worker")))?;
        assert!(matches!(peer.as_str(), "first" | "second"));
        assert_eq!(jobs[name]["worker"], peer);
        assert_eq!(jobs[name]["status"], "executed");
    }
    assert_ne!(jobs["left"]["worker"], jobs["right"]["worker"]);
    for name in ["first", "second"] {
        fs::remove_file(root.join(name))?;
    }
    let (warm, _) = run(root, "warm", true)?;
    assert_eq!(warm["executed"], 0);
    assert_eq!(warm["hits"], 3);
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 3);
    for label in ["cold", "warm"] {
        let artifacts = root.join(label);
        assert_eq!(fs::read(artifacts.join("merge/bin/result"))?, b"merged");
        let left = artifacts.join("left/bin/result");
        assert_eq!(fs::read(&left)?, b"left\0input\n");
        assert_ne!(fs::metadata(left)?.permissions().mode() & 0o111, 0);
    }
    Ok(())
}

const PROBE: &str = r#"
[jobs.probe]
command = "probe"
inputs = ["input"]
cache = true
"#;

#[test]
fn mismatched_profile_rejected_before_submission_without_retry() -> Result<()> {
    let dir = fixture(PROBE)?;
    let root = dir.path();
    fs::write(root.join("worker.toml"), profile("b"))?;
    let (report, stderr) = run(root, "mismatch", false)?;
    assert!(
        stderr.contains("profile") || stderr.contains("identity"),
        "{stderr}"
    );
    assert_eq!(report["jobs"]["probe"]["status"], "failed");
    assert_eq!(report["jobs"]["probe"]["reason"], "execution_error");
    assert!(report["jobs"]["probe"].get("exit_code").is_none());
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 1);
    assert!(!root.join("submitted").exists());
    Ok(())
}

#[test]
fn failed_run_reports_guest_exit_and_every_unstarted_job() -> Result<()> {
    let dir = fixture(&format!(
        "{PROBE}
priority=5
[jobs.verify]
command='verify'
inputs=[]
needs=['probe']
[jobs.other]
command='other'
inputs=[]
"
    ))?;
    let root = dir.path();
    fs::write(root.join("guest-failure"), "")?;
    let out = coordinator(root).args(["--jobs", "1", "--json"]).output()?;
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["executed"], 1);
    assert_eq!(report["hits"], 0);
    assert_eq!(report["skipped"], 2);
    let jobs = &report["jobs"];
    assert_eq!(jobs["probe"]["reason"], "guest_exit");
    assert_eq!(jobs["probe"]["exit_code"], 23);
    assert_eq!(jobs["verify"]["status"], "skipped");
    assert_eq!(jobs["verify"]["waiting_for"], serde_json::json!(["probe"]));
    assert_eq!(jobs["other"]["reason"], "fail_fast");
    assert!(!report.to_string().contains("deliberate guest failure"));
    Ok(())
}

#[test]
fn failed_guest_is_neither_retried_nor_cached() -> Result<()> {
    let dir = fixture(PROBE)?;
    let root = dir.path();
    fs::write(root.join("guest-failure"), "")?;
    let (report, stderr) = run(root, "failure", false)?;
    assert!(stderr.contains("deliberate guest failure"), "{stderr}");
    assert_eq!(report["jobs"]["probe"]["status"], "failed");
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 1);
    fs::remove_file(root.join("guest-failure"))?;
    let (retry, _) = run(root, "retry", true)?;
    assert_eq!(retry["executed"], 1);
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 2);
    Ok(())
}

fn local_worker(root: &Path, cache: &Path) -> Result<()> {
    let program = root.join("zipci-worker");
    if !program.exists() {
        fs::copy(coordinator(root).get_program(), &program)?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
    }
    let profile = root.join("worker.toml");
    fs::write(
        root.join("workers.toml"),
        format!(
            "[[workers]]\nname='local-test'\nhost='local'\nprogram={program:?}\nprofile={profile:?}\ninput_cache={cache:?}\nslots=1\n"
        ),
    )?;
    Ok(())
}

#[test]
fn real_worker_reuses_verified_inputs_after_vm_startup_failure() -> Result<()> {
    let dir = fixture(PROBE)?;
    let root = dir.path();
    let cache = root.join("inputs");
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    local_worker(root, &cache)?;
    let input = b"\0input\n";
    let blob = cache.join(format!("{:x}", Sha256::digest(input)));

    // Both runs reach the absent Firecracker binary. Only the source blob
    // survives that failure. No successful job result may be reused.
    for (label, transfer) in [
        ("initial", "input cache: 7/7 bytes sent, 0/1 files reused"),
        ("repeat", "input cache: 0/7 bytes sent, 1/1 files reused"),
    ] {
        let (report, stderr) = run(root, label, false)?;
        assert!(stderr.lines().any(|line| line == transfer), "{stderr}");
        assert!(
            stderr.contains("worker execution failed") && stderr.contains("os error 2"),
            "{stderr}"
        );
        assert_eq!(report["hits"], 0);
        assert_eq!(report["jobs"]["probe"]["worker"], "local-test");
        assert_eq!(report["jobs"]["probe"]["status"], "failed");
        assert_eq!(fs::read(&blob)?, input);
        assert_eq!(fs::metadata(&blob)?.permissions().mode() & 0o777, 0o400);
    }

    // A cached file with the right length and mode must still match its hash.
    fs::remove_file(&blob)?;
    fs::write(&blob, b"changed")?;
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o400))?;
    let (_, stderr) = run(root, "corrupt", false)?;
    assert!(stderr.contains("corrupt input cache blob"), "{stderr}");
    assert!(!stderr.contains("bytes sent"), "{stderr}");
    Ok(())
}

#[test]
fn worker_input_cache_requires_an_absolute_private_directory() -> Result<()> {
    let dir = fixture(PROBE)?;
    let root = dir.path();
    local_worker(root, Path::new("relative"))?;
    let output = coordinator(root).output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("invalid input cache path"), "{stderr}");

    let cache = root.join("shared");
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o750))?;
    local_worker(root, &cache)?;
    let (_, stderr) = run(root, "insecure", false)?;
    assert!(stderr.contains("owned mode 0700 directory"), "{stderr}");
    assert!(!stderr.contains("bytes sent"), "{stderr}");
    assert!(fs::read_dir(cache)?.next().is_none());
    Ok(())
}

// Exercise coordinator → real worker → simulated VMM with the input cache
// enabled. The peer deliberately returns raw, split values to test the
// coordinator's independent filter even if a guest omits its own masking.
const PROTECTED_VM: &str = r#"#!/usr/bin/env python3
import json, os, signal, socket, sys
from pathlib import Path
signal.alarm(20)
root = Path(__file__).parent
mode = (root / "mode").read_text()
assert "ZIPCI_SECRETS_DIR" not in os.environ
with (root / "launches").open("a") as out:
    print(mode, file=out)

def listen(path):
    s = socket.socket(socket.AF_UNIX)
    s.bind(path)
    s.listen(1)
    return s

api = listen(sys.argv[2])
http, _ = api.accept()
headers = http.makefile("rb")
assert headers.readline().startswith(b"PUT /snapshot/load ")
fields = dict(row.strip().split(b": ", 1) for row in iter(headers.readline, b"\r\n"))
load = json.loads(headers.read(int(fields[b"Content-Length"])))
vsock = listen(load["vsock_override"]["uds_path"])
http.sendall(b"HTTP/1.1 204 No Content\r\n\r\n")
guest, _ = vsock.accept()
reader = guest.makefile("rb")
assert reader.readline() == b"CONNECT 5252\n"
guest.sendall(b"OK 5252\n")

def recv():
    return json.loads(reader.read(int.from_bytes(reader.read(4), "big")))

def send(obj):
    body = json.dumps(obj).encode()
    guest.sendall(len(body).to_bytes(4, "big") + body)

job = recv()
assert job["version"] == 2 and job["live"] == 1
assert job["command"] == 'test -n "$DEPLOY_TOKEN"'
guest.sendall(b"ZIPCI_SECRETS 1\n")
assert reader.read(1) == b"\x01"
name_size = reader.read(1)[0]
size = int.from_bytes(reader.read(2), "big")
assert reader.read(name_size) == b"DEPLOY_TOKEN"
token = reader.read(size)
assert len(token) >= 10 and token not in repr(dict(os.environ)).encode()
assert token not in repr(sys.argv).encode()
assert token not in json.dumps(job).encode()
assert recv() == [{"path": "src/input", "size": 7, "executable": False}]
assert reader.read(7) == b"\x00input\n"
if mode == "initial":
    assert job["extended_logs"] is True
    guest.sendall(b"\xff" * 4)
    for _ in range(34):
        guest.sendall((0x80000000 | 8192).to_bytes(4, "big") + b"x" * 8192)
for chunk in [b"begin " + token[:3], token[3:] + b" end\n"]:
    guest.sendall((0x80000000 | len(chunk)).to_bytes(4, "big") + chunk)
send({"code": 0, "log": ""})
name = token.decode() if mode == "path" else "report"
body = b"safe" if mode != "body" else b"X" * 8190 + token
send([{"path": name, "size": len(body), "executable": False}])
guest.sendall(body)
"#;

#[test]
fn protected_jobs_filter_logs_and_artifacts_across_the_worker_boundary() -> Result<()> {
    let dir = fixture(
        r#"
[jobs.deploy]
inputs = ["input"]
secrets = ["DEPLOY_TOKEN"]
command = 'test -n "$DEPLOY_TOKEN"'
"#,
    )?;
    let root = dir.path();
    let cache = root.join("inputs");
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    local_worker(root, &cache)?;
    fs::write(root.join("absent"), PROTECTED_VM)?;
    fs::set_permissions(root.join("absent"), fs::Permissions::from_mode(0o700))?;

    let store = tempfile::tempdir()?;
    fs::set_permissions(store.path(), fs::Permissions::from_mode(0o700))?;
    let execute = |label: &str| {
        coordinator(root)
            .env("ZIPCI_SECRETS_DIR", store.path())
            .env("ZIPCI_LIVE", "0")
            .args(["--json", "--artifacts", label])
            .output()
    };
    assert!(!execute("missing")?.status.success());
    assert!(!root.join("launches").exists());

    let key = store.path().join("DEPLOY_TOKEN");
    let canary = format!(
        "fixture-{}",
        store.path().file_name().unwrap().to_string_lossy()
    );
    fs::write(&key, &canary)?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    for (mode, passed) in [
        ("initial", true),
        ("repeat", true),
        ("path", false),
        ("body", false),
    ] {
        fs::write(root.join("mode"), mode)?;
        let output = execute(mode)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains(&canary));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&canary));
        assert_eq!(output.status.success(), passed, "{stderr}");
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["passed"], passed);
        assert_eq!(report["hits"], 0);
        if mode == "initial" {
            assert!(stderr.len() > 256 * 1024);
        }
        if passed {
            assert!(stderr.contains("***"));
            assert_eq!(fs::read(root.join(mode).join("deploy/report"))?, b"safe");
        } else {
            assert!(!root.join(mode).exists());
        }
    }
    assert_eq!(
        fs::read_to_string(root.join("launches"))?.lines().count(),
        4
    );
    assert_eq!(fs::read_dir(root.join("state/objects"))?.count(), 0);
    assert_eq!(fs::read_dir(&cache)?.count(), 1);
    let blob = cache.join(format!("{:x}", Sha256::digest(b"\0input\n")));
    assert_eq!(fs::read(blob)?, b"\0input\n");
    Ok(())
}
