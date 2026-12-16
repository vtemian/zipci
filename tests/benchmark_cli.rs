//! Exercise the real CLI and cache through ZipCI's local worker protocol.
//! No VM, SSH server, external account, or hosted runner is involved.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

const PEER: &str = r#"#!/usr/bin/env python3
import json, socket, sys
from pathlib import Path
assert '--input-cache' not in sys.argv
root=Path(__file__).parent
local_vm=sys.argv[1]=='--api-sock'
if local_vm:
    with (root/'launches').open('a') as f:
        f.write('start\n')
    def listen(path):
        server=socket.socket(socket.AF_UNIX)
        server.bind(path)
        server.listen(1)
        return server
    api=listen(sys.argv[2])
    request,_=api.accept()
    stream=request.makefile("rb")
    assert stream.readline().startswith(b"PUT /snapshot/load ")
    headers={}
    for line in iter(stream.readline, b"\r\n"):
        name,value=line.split(b":",1)
        headers[name]=value.strip()
    load=json.loads(stream.read(int(headers[b"Content-Length"])))
    assert load["resume_vm"] and load["drive_overrides"][0]["drive_id"]=="rootfs"
    vsock=listen(load["vsock_override"]["uds_path"])
    request.sendall(b"HTTP/1.1 204 No Content\r\n\r\n")
    guest,_=vsock.accept()
    reader=guest.makefile("rb")
    writer=guest.makefile("wb")
    assert reader.readline()==b"CONNECT 5252\n"
    try:
        (root/"retry-once").unlink()
    except FileNotFoundError:
        guest.sendall(b"OK 5252\n")
    else:
        sys.exit(0)  # Disconnect before submission and exercise the retry.
else:
    reader=sys.stdin.buffer
    writer=sys.stdout.buffer
def receive():
    size=int.from_bytes(reader.read(4),'big')
    return json.loads(reader.read(size))
def send(o):
    data=json.dumps(o).encode()
    writer.write(len(data).to_bytes(4,'big') + data)
    writer.flush()
assert receive()['version']==1
if not local_vm:
    identity=json.dumps([1,'a'*64,False,False,None],separators=(',',':'))
    send({'Ready':{'version':1,'identity':identity}})
    receive()
entries=receive()
data=b''.join(reader.read(entry['size']) for entry in entries)
with (root/'calls').open('a') as f:
    f.write('run\n')
fail=(root/'fail').exists()
reply={'code':2 if fail else 0,'log':'private sentinel'}
send(reply if local_vm else {'Reply':reply})
if not fail:
    send([{'path':'value','size':len(data),'executable':False}])
    writer.write(data)
    writer.flush()
"#;

fn fixture() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let worker = root.join("peer");
    let profile = root.join("profile.toml");
    let input_cache = root.join("production");
    fs::write(&worker, PEER)?;
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
    fs::write(
        &profile,
        format!(
            "id='{}'\nfirecracker='peer'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
            "a".repeat(64)
        ),
    )?;
    fs::write(
        root.join("workers.toml"),
        format!(
            "[[workers]]\nname='peer'\nhost='local'\nprofile={profile:?}\nprogram={worker:?}\nslots=2\ninput_cache={input_cache:?}\n"
        ),
    )?;
    fs::write(root.join("pins"), "example pinned toolchain\n")?;
    Ok(dir)
}

fn cli(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_zipci"));
    c.current_dir(root)
        .env("HOME", root)
        .args(["client", "benchmark", "--json"]);
    c
}

fn example(root: &Path) -> Command {
    let mut c = cli(root);
    c.args([
        "--example",
        "--profile",
        "profile.toml",
        "--workers",
        "workers.toml",
        "--hardware",
        "test peer",
        "--toolchain",
        "pins",
        "--trials",
        "2",
    ]);
    c
}

fn success(out: Output) -> Result<Value> {
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let text = String::from_utf8(out.stdout)?;
    assert!(!text.contains("private sentinel") && !text.contains("ZIPCI_OUT"));
    Ok(serde_json::from_str(&text)?)
}

fn failed(out: Output, reason: &str) {
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains(reason), "{err}");
    assert!(!err.contains("private sentinel"), "{err}");
}

fn evidence(data: &Value, provider: &str) -> Value {
    let rows: Vec<_> = data["samples"].as_array().unwrap().iter().enumerate().map(|(i,s)|
        json!({"trial":s["trial"],"phase":s["phase"],"commit":s["commit"],"passed":true,
            "wall_ms":100.0+i as f64,"run_id":format!("run-{i}"),"output_sha256":s["output_sha256"]})
    ).collect();
    json!({"version":1,"provider":provider,"hardware":"external peer",
        "toolchain_sha256":data["toolchain_sha256"],"workload_sha256":data["workload_sha256"],"samples":rows})
}

#[test]
fn isolated_trials_and_matched_offline_comparisons() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let report = success(
        example(root)
            .args([
                "--allow-remote",
                "--hourly-usd",
                "2",
                "--utilization",
                "0.5",
            ])
            .output()?,
    )?;
    assert_eq!(report["version"], 1);
    assert_eq!(report["samples"].as_array().unwrap().len(), 10);
    assert_eq!(report["summary"][4]["hits"], 6);
    assert_eq!(report["summary"][4]["vm_launches"], 0);
    for trial in 0..2 {
        let start = trial * 5;
        let samples = &report["samples"];
        for (i, n) in [3, 2, 2, 0, 0].into_iter().enumerate() {
            let row = &samples[start + i];
            assert_eq!(row["executed"], n);
            assert_eq!(row["hits"], 3 - n);
            assert!(row["wall_ms"].as_f64().unwrap() > 0.0);
            assert!(row["estimated_usd"].as_f64().unwrap() > 0.0);
            if n == 0 {
                assert_eq!(row["vm_launches"], 0);
                assert_eq!(row["input_bytes"], 0);
                assert_eq!(row["output_bytes"], 0);
            } else {
                assert!(row["vm_launches"].is_null());
                assert!(row["vm_setup_ms"].is_null());
            }
        }
        assert_eq!(samples[start]["input_bytes"], 24);
        assert_eq!(samples[start]["output_bytes"], 24);
        assert_eq!(samples[start + 1]["jobs"]["deps"]["status"], "hit");
        assert_eq!(samples[start + 2]["jobs"]["build"]["status"], "hit");
        assert_eq!(
            samples[start + 3]["output_sha256"],
            samples[start + 4]["output_sha256"]
        );
    }
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 14);
    assert!(!root.join(".cache").exists() && !root.join("production").exists());
    assert!(!report.to_string().contains(root.to_str().unwrap()));
    fs::write(root.join("zip.json"), report.to_string())?;
    let github = evidence(&report, "github-actions");
    fs::write(root.join("gha.json"), github.to_string())?;
    fs::write(root.join("rwx.json"), evidence(&report, "rwx").to_string())?;
    let compare = || {
        cli(root)
            .args([
                "--from",
                "zip.json",
                "--compare",
                "gha.json",
                "--compare",
                "rwx.json",
            ])
            .output()
    };
    let comparison = success(compare()?)?;
    assert_eq!(
        comparison["summary"][0]["github-actions"]["median_ms"],
        102.5
    );
    assert!(
        comparison["summary"][0]["rwx"]["provider_over_zipci"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    for (pointer, value) in [
        ("/samples/0/commit", json!("0".repeat(40))),
        ("/samples/0/phase", json!("warm")),
        ("/samples/0/run_id", json!("run-1")),
        ("/samples/0/wall_ms", json!(0)),
        ("/samples/0/passed", json!(false)),
        ("/samples/0/output_sha256", json!("0".repeat(64))),
        ("/toolchain_sha256", json!("0".repeat(64))),
        ("/workload_sha256", json!("0".repeat(64))),
    ] {
        let mut bad = github.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        fs::write(root.join("gha.json"), bad.to_string())?;
        failed(compare()?, "github-actions");
    }
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 14);
    Ok(())
}

#[test]
fn refuses_implicit_remote_and_persistent_caches_and_suppresses_logs() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    failed(example(root).output()?, "--allow-remote");
    failed(
        example(root).arg("--state").arg("production").output()?,
        "unknown benchmark flag",
    );
    failed(
        example(root)
            .arg("--shared-cache")
            .arg("production")
            .output()?,
        "unknown benchmark flag",
    );
    failed(
        cli(root).args(["--compare", "rwx.json"]).output()?,
        "--from",
    );
    failed(
        example(root)
            .args(["--from", "zip.json", "--compare", "rwx.json"])
            .output()?,
        "execution flags",
    );
    assert!(!root.join("calls").exists());
    fs::write(root.join("fail"), "")?;
    failed(
        example(root).arg("--allow-remote").output()?,
        "trial 1 cold failed",
    );
    Ok(())
}

#[test]
fn pinned_target_ignores_dirty_tree_and_preflights_every_revision() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let repo = root.join("repo");
    fs::create_dir(&repo)?;
    let git = |args: &[&str]| -> Result<String> {
        let out = Command::new("git")
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=ZipCI",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        ensure!(out.status.success(), "git command failed");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    fs::write(repo.join("input"), "base")?;
    fs::write(
        repo.join("zipci.toml"),
        "[jobs.build]\ncommand='run'\ncache=true\ninputs=['input']\n[jobs.unrelated]\ncommand='skip'\ninputs=[]\n",
    )?;
    git(&["init", "-q"])?;
    git(&["add", "--all"])?;
    git(&["commit", "-qm", "first"])?;
    fs::write(repo.join("input"), "change")?;
    git(&["commit", "-qam", "second"])?;
    fs::write(repo.join("input"), "dirty")?;
    let bench = || {
        let mut c = cli(root);
        c.args([
            "--repo",
            "repo",
            "--rev",
            "HEAD~1",
            "--change",
            "HEAD",
            "--target",
            "build",
            "--profile",
            "profile.toml",
            "--workers",
            "workers.toml",
            "--allow-remote",
            "--trials",
            "1",
        ]);
        c
    };
    failed(
        bench().args(["--change", "absent-revision"]).output()?,
        "not a commit",
    );
    assert!(!root.join("calls").exists());
    let report = success(bench().output()?)?;
    assert_eq!(report["samples"][0]["input_bytes"], 4);
    assert_eq!(report["samples"][1]["input_bytes"], 6);
    assert_eq!(report["samples"][2]["hits"], 1);
    assert_eq!(report["samples"][2]["commit"], git(&["rev-parse", "HEAD"])?);
    assert_eq!(fs::read_to_string(repo.join("input"))?, "dirty");
    assert_eq!(git(&["status", "--porcelain"])?, "M input");
    Ok(())
}

#[test]
fn local_vmm_protocol_counts_retries_and_zero_warm_starts() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("retry-once"), "")?;
    let report = success(
        cli(root)
            .args(["--profile", "profile.toml", "--example", "--trials", "1"])
            .output()?,
    )?;
    let samples = &report["samples"];
    assert_eq!(samples[0]["executed"], 3);
    assert!(samples[0]["vm_launches"].as_u64().unwrap() >= 4);
    assert!(samples[0]["vm_setup_ms"].as_f64().unwrap() >= 250.0);
    // Count actual process starts, including additional OS-level retries.
    let starts: u64 = samples
        .as_array()
        .unwrap()
        .iter()
        .map(|sample| sample["vm_launches"].as_u64().unwrap())
        .sum();
    assert_eq!(
        starts,
        fs::read_to_string(root.join("launches"))?.lines().count() as u64
    );
    assert_eq!(samples[3]["vm_launches"], 0);
    assert_eq!(samples[4]["vm_launches"], 0);
    assert_eq!(fs::read_to_string(root.join("calls"))?.lines().count(), 7);
    Ok(())
}
