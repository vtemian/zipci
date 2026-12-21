//! Public CLI through a local Firecracker protocol peer and the real guest
//! batch helper. The peer accepts only this test's known command and files.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

const JOBS: usize = 8;
const RECIPE: &str = r#"set -- parts/*
test "$#" -eq 1
test "$(cat common)" = clean
test ! -e "$HOME/marker"
test -z "$ZIPCI_BENCHMARK_METRICS"
test ! -e "$ZIPCI_DEPS/.zipci/batch.json"
test ! -e "$ZIPCI_DEPS/.zipci/batch-runner"
echo dirty > common
touch "$HOME/marker"
cat "$1" > "$ZIPCI_OUT/value"
if test "$(cat "$1")" = bad; then exit 23; fi"#;

const PEER: &str = r#"#!/usr/bin/env python3
import json, os, re, signal, socket, subprocess, sys, tempfile
from pathlib import Path

signal.alarm(30)
root = Path(__file__).resolve().parent
assert sys.argv[1] == "--api-sock"
with (root / "launches").open("a") as f:
    print("vm", file=f)

def listen(path):
    s = socket.socket(socket.AF_UNIX)
    s.bind(path)
    s.listen(1)
    return s

api = listen(sys.argv[2])
request, _ = api.accept()
headers = request.makefile("rb")
assert headers.readline().startswith(b"PUT /snapshot/load ")
fields = dict(row.strip().split(b": ", 1) for row in iter(headers.readline, b"\r\n"))
load = json.loads(headers.read(int(fields[b"Content-Length"])))
vsock = listen(load["vsock_override"]["uds_path"])
request.sendall(b"HTTP/1.1 204 No Content\r\n\r\n")
guest, _ = vsock.accept()
reader = guest.makefile("rb")
assert reader.readline() == b"CONNECT 5252\n"
guest.sendall(b"OK 5252\n")

def receive():
    size = int.from_bytes(reader.read(4), "big")
    return json.loads(reader.read(size))

def send(obj):
    frame = json.dumps(obj).encode()
    guest.sendall(len(frame).to_bytes(4, "big") + frame)

job = receive()
assert job["version"] == 1
home = Path(tempfile.mkdtemp(dir=root))
src, deps, out = (home / name for name in ["src", "deps", "out"])
for folder in [src, deps, out]:
    folder.mkdir()
helper = Path(os.environ["TEST_CLI"])
frame = receive()
extents = {}
if isinstance(frame, dict):
    assert "drive_overrides" not in load
    extents = {i: (offset, sha) for i, offset, sha in frame["disk"]}
    frame = frame["entries"]
    assert [frame[i]["path"] for i in extents] == ["src/common"]
for i, entry in enumerate(frame):
    name = entry["path"]
    if i in extents:
        import hashlib
        offset, sha = extents[i]
        with (root / "source.img").open("rb") as f:
            f.seek(offset)
            data = f.read(entry["size"])
        assert hashlib.sha256(data).hexdigest() == sha
    else:
        data = reader.read(entry["size"])
    if name == "deps/.zipci/batch-runner":
        assert entry["executable"] and data == helper.read_bytes()
    else:
        assert name in ["src/common", "deps/.zipci/batch.json"] or re.fullmatch("src/parts/[0-7]", name)
    path = home / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)

recipe = (root / "recipe").read_text()
manifest = deps / ".zipci" / "batch.json"
if manifest.exists():
    assert job["command"] == 'ZIPCI_BENCHMARK_METRICS=1 exec "$ZIPCI_DEPS/.zipci/batch-runner" batch-guest'
    members = json.loads(manifest.read_bytes())
    assert len(members) >= 2 and all(m["command"] == recipe for m in members)
    cmd = [helper, "batch-guest"]
else:
    assert job["command"] == recipe
    cmd = ["/bin/sh", "-ec", recipe]
with (root / "sizes").open("a") as f:
    print(len(members) if manifest.exists() else 1, file=f)
env = dict(PATH="/usr/local/bin:/usr/bin:/bin", LC_ALL="C", HOME=home, ZIPCI_OUT=out, ZIPCI_DEPS=deps)
if manifest.exists():
    env["ZIPCI_BENCHMARK_METRICS"] = "1"
proc = subprocess.run(cmd, cwd=src, env=env, stdin=subprocess.DEVNULL,
                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=20)
if manifest.exists() and (root / "malformed").exists():
    for result in out.glob("*/result.json"):
        result.write_text("{}")
send({"code": proc.returncode, "log": proc.stdout.decode()})
if proc.returncode == 0:
    paths = sorted(p for p in out.rglob("*") if p.is_file())
    send([{"path": str(p.relative_to(out)), "size": p.stat().st_size, "executable": False} for p in paths])
    for p in paths:
        guest.sendall(p.read_bytes())
"#;

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Tests",
            "-c",
            "user.email=tests@example.invalid",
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

fn fixture() -> Result<TempDir> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("parts"))?;
    fs::write(root.join("common"), "clean\n")?;
    let mut pipeline = String::new();
    for i in 0..JOBS {
        fs::write(root.join(format!("parts/{i}")), format!("part {i}"))?;
        pipeline.push_str(&format!(
            "[jobs.job{i}]\ncommand = '''{RECIPE}'''\ninputs = ['common', 'parts/{i}']\ncache = true\nbatch_group = 'checks'\n"
        ));
    }
    fs::write(root.join("zipci.toml"), pipeline)?;
    git(root, &["init", "-q"])?;
    git(root, &["add", "zipci.toml", "parts", "common"])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("recipe"), RECIPE)?;
    fs::write(root.join("peer"), PEER)?;
    fs::set_permissions(root.join("peer"), fs::Permissions::from_mode(0o700))?;
    fs::write(
        root.join("profile"),
        format!(
            "id='{}'\nfirecracker='peer'\nsnapshot='snapshot'\nmemory='memory'\nrootfs='rootfs'\n",
            "a".repeat(64)
        ),
    )?;
    Ok(temp)
}

fn cli() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    )
    .canonicalize()?)
}

fn run(root: &Path, phase: &str, success: bool) -> Result<Value> {
    run_with_transport(root, phase, success, false)
}

fn run_with_transport(root: &Path, phase: &str, success: bool, inline: bool) -> Result<Value> {
    let cli = cli()?;
    let report = format!("{phase}.json");
    let launches = || {
        fs::read_to_string(root.join("launches"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let before = launches();
    let output = Command::new(&cli)
        .current_dir(root)
        .env("TEST_CLI", &cli)
        .env("ZIPCI_BENCHMARK_METRICS", "1")
        .env("ZIPCI_BENCHMARK_INLINE", if inline { "1" } else { "0" })
        .args([
            "run",
            "--jobs",
            "1",
            "--profile",
            "profile",
            "--state",
            if inline { "inline-state" } else { "state" },
            "--artifacts",
            phase,
            "--report",
            &report,
            "--batch-helper",
        ])
        .arg(&cli)
        .output()?;
    let err = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success() == success, "{phase}: {err}");
    let result: Value = serde_json::from_slice(
        &fs::read(root.join(report)).with_context(|| format!("{phase}: {err}"))?,
    )?;
    assert_eq!(result["passed"], success, "{err}");
    let actual = launches() - before;
    assert_eq!(result["executor_calls"], actual, "{err}");
    let sizes = fs::read_to_string(root.join("sizes"))?;
    let sizes: Vec<_> = sizes
        .lines()
        .skip(before)
        .map(str::parse::<usize>)
        .collect::<Result<_, _>>()?;
    assert_eq!(sizes.len(), actual, "{err}");
    assert_eq!(result["batches"], sizes.iter().filter(|&&n| n > 1).count());
    assert_eq!(result["executed"], sizes.iter().sum::<usize>());
    if success {
        let timings: Vec<_> = err
            .lines()
            .filter_map(|line| line.strip_prefix("batch member timings (us): "))
            .collect();
        assert_eq!(
            timings.len(),
            sizes.iter().filter(|&&n| n > 1).sum::<usize>()
        );
        for line in timings {
            let t: Value = serde_json::from_str(line)?;
            for field in ["project", "command", "cleanup"] {
                assert!(t[field].is_u64(), "{line}");
            }
        }
    }
    Ok(result)
}

#[test]
fn batch_members_have_private_inputs_independent_results_and_individual_hits() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let cold = run(root, "cold", true)?;
    assert_eq!(cold["executed"], JOBS);
    assert_eq!(cold["hits"], 0);
    assert!(cold["batches"].as_u64().unwrap() > 0);
    assert!(cold["executor_calls"].as_u64().unwrap() < JOBS as u64);
    let mut digests = BTreeSet::new();
    for i in 0..JOBS {
        let job = &cold["jobs"][format!("job{i}")];
        assert_eq!(job["status"], "executed");
        assert!(digests.insert(job["digest"].as_str().unwrap()));
        assert_eq!(
            fs::read_to_string(root.join(format!("cold/job{i}/value")))?,
            format!("part {i}")
        );
    }
    assert!(
        cold["jobs"]
            .as_object()
            .unwrap()
            .values()
            .any(|v| v["batch_size"].as_u64().unwrap_or_default() > 1)
    );
    fs::write(root.join("parts/3"), "changed")?;
    git(root, &["commit", "-qam", "one changed input"])?;
    let partial = run(root, "partial", true)?;
    assert_eq!(partial["executor_calls"], 1);
    assert_eq!(partial["batches"], 0);
    assert_eq!(partial["hits"], JOBS - 1);
    fs::remove_file(root.join("peer"))?;
    let warm = run(root, "warm", true)?;
    assert_eq!(warm["hits"], JOBS);
    assert_eq!(warm["executor_calls"], 0);
    for i in 0..JOBS {
        let name = format!("job{i}");
        let after = &partial["jobs"][&name];
        assert_eq!(after["status"], if i == 3 { "executed" } else { "hit" });
        assert_eq!(after["digest"] != cold["jobs"][&name]["digest"], i == 3);
        assert_eq!(warm["jobs"][&name]["status"], "hit");
        assert_eq!(warm["jobs"][&name]["digest"], after["digest"]);
        let expected = if i == 3 {
            String::from("changed")
        } else {
            format!("part {i}")
        };
        for phase in ["partial", "warm"] {
            assert_eq!(
                fs::read_to_string(root.join(phase).join(&name).join("value"))?,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn failed_member_is_retried_and_successful_peers_remain_cached() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("parts/0"), "bad")?;
    git(root, &["commit", "-qam", "deliberate failure"])?;
    let first = run(root, "first", false)?;
    assert_eq!(first["jobs"]["job0"]["status"], "failed");
    assert_eq!(first["jobs"].as_object().unwrap().len(), JOBS);
    assert!(first["jobs"]["job0"]["exit_code"].is_i64());
    assert!(first["jobs"]["job0"]["batch_size"].as_u64().unwrap() > 1);
    // Failure stops later dispatches. Plan sees every job, even the cached
    // siblings that a failing retry may not get around to scheduling.
    let plan = Command::new(cli()?)
        .current_dir(root)
        .args(["plan", "--state", "state", "--profile", "profile"])
        .output()?;
    ensure!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let jobs = serde_json::from_slice::<Value>(&plan.stdout)?["jobs"].take();
    assert_eq!(jobs["job0"]["status"], "miss");
    let mut reused = 0;
    for (name, job) in first["jobs"].as_object().unwrap() {
        if job["status"] == "executed" {
            assert_eq!(jobs[name]["status"], "hit");
            reused += 1;
        }
    }
    assert!(reused > 0);
    let second = run(root, "second", false)?;
    assert_eq!(second["jobs"]["job0"]["status"], "failed");
    Ok(())
}

#[test]
fn malformed_guest_results_never_populate_the_cache() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("malformed"), "")?;
    let first = run(root, "malformed-run", false)?;
    assert_eq!(first["batches"], 1);
    for job in first["jobs"].as_object().unwrap().values() {
        if job.get("batch_id").is_some() {
            assert_eq!(job["elapsed_ms"], 0);
            assert!(job["batch_elapsed_ms"].is_u64());
        }
    }
    assert_eq!(first["hits"], 0);
    fs::remove_file(root.join("malformed"))?;
    let retry = run(root, "retry", true)?;
    assert_eq!(retry["hits"], 0);
    assert_eq!(retry["executed"], JOBS);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn helper_reaps_orphans_that_escape_the_members_process_group() -> Result<()> {
    // A test runner or observer can start a new session. Run the actual helper
    // as a dedicated child so subreaping never affects the Cargo test process.
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let deps = root.join("deps");
    let out = root.join("out");
    fs::create_dir(root.join("src"))?;
    fs::create_dir_all(deps.join(".zipci"))?;
    fs::create_dir(&out)?;
    let spawn = r#"setsid sh -c 'echo $$ > "$ZIPCI_OUT/pid"; exec sleep 20' </dev/null >/dev/null 2>&1 &
while [ ! -s "$ZIPCI_OUT/pid" ]; do sleep 0.01; done"#;
    let manifest = serde_json::json!([
        {"command":spawn,"omit":[],"timeout_secs":3},
        {"command":"true","omit":[],"timeout_secs":3}
    ]);
    fs::write(
        deps.join(".zipci/batch.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    let run = Command::new(cli()?)
        .current_dir(root.join("src"))
        .env("ZIPCI_DEPS", deps)
        .env("ZIPCI_OUT", &out)
        .arg("batch-guest")
        .output()?;
    ensure!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    for i in 0..2 {
        let reply: Value =
            serde_json::from_slice(&fs::read(out.join(format!("{i}/result.json")))?)?;
        assert_eq!(reply["code"], 0, "{reply}");
    }
    let pid: u32 = fs::read_to_string(out.join("0/outputs/pid"))?
        .trim()
        .parse()?;
    assert!(
        !Path::new(&format!("/proc/{pid}")).try_exists()?,
        "orphan {pid} survived"
    );
    Ok(())
}

fn named_profile(root: &Path, name: &str, digit: &str) -> Result<()> {
    let dir = root.join("profiles").join(name);
    fs::create_dir_all(&dir)?;
    let profile = fs::read_to_string(root.join("profile"))?
        .replace(&"a".repeat(64), &digit.repeat(64))
        .replace("'peer'", "'../../peer'");
    fs::write(dir.join("profile.toml"), profile)?;
    Ok(())
}

#[test]
fn plan_resolves_batch_defaults_before_cache_lookup() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    named_profile(root, "small", "b")?;
    named_profile(root, "other", "c")?;
    let pipeline = fs::read_to_string(root.join("zipci.toml"))?.replacen(
        "batch_group = 'checks'",
        "profile = 'other'\nbatch_group = 'checks'",
        1,
    );
    fs::write(
        root.join("test.toml"),
        format!("{pipeline}\n[jobs.plain]\ninputs=[]\ncommand='true'\ncache=true\n"),
    )?;
    let bin = cli()?;
    let plan = |args: &[&str]| {
        Command::new(&bin)
            .current_dir(root)
            .args([
                "plan",
                "--state",
                "state",
                "--pipeline",
                "test.toml",
                "--profile",
                "profile",
                "--profiles",
                "profiles",
            ])
            .args(args)
            .output()
    };
    let jobs = |args: &[&str]| -> Result<Value> {
        let output = plan(args)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["jobs"].take())
    };
    let default = jobs(&[])?;
    let small = jobs(&["--batch-profile", "small"])?;
    let target = jobs(&["--batch-profile", "small", "--target", "job1"])?;
    assert_eq!(small["job0"]["profile"], "other");
    assert_eq!(small["job0"]["key"], default["job0"]["key"]);
    assert_eq!(small["plain"]["key"], default["plain"]["key"]);
    assert_eq!(small["job1"]["profile"], "small");
    assert_ne!(small["job1"]["key"], default["job1"]["key"]);
    assert_eq!(small["job1"]["key"], target["job1"]["key"]);
    for bad in ["../small", "missing"] {
        assert!(!plan(&["--batch-profile", bad])?.status.success());
    }
    Ok(())
}

#[test]
fn benchmark_distinguishes_logical_jobs_from_physical_launches() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("parts/5"), "changed")?;
    git(root, &["commit", "-qam", "one changed input"])?;
    named_profile(root, "small", "b")?;
    // Both the cold groups and the single partial miss must use small.
    let profile = root.join("profile");
    fs::write(
        &profile,
        fs::read_to_string(&profile)?.replace("'peer'", "'missing'"),
    )?;
    let bin = cli()?;
    let output = Command::new(&bin)
        .env("TEST_CLI", &bin)
        .current_dir(root)
        .args([
            "client",
            "benchmark",
            "--rev",
            "HEAD^",
            "--change",
            "HEAD",
            "--trials",
            "1",
            "--jobs",
            "1",
            "--profile",
            "profile",
            "--profiles",
            "profiles",
            "--batch-profile",
            "small",
            "--json",
            "--batch-helper",
        ])
        .arg(&bin)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert!(report["snapshot_sha256"]["small"].is_string());
    let samples = report["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 3);
    let count = samples[0]["vm_launches"].as_u64().unwrap();
    assert!(count > 0 && count < JOBS as u64);
    assert!(samples[0]["batches"].as_u64().unwrap() > 0);
    for (i, (jobs, launches)) in [(JOBS, count), (1, 1), (0, 0)].into_iter().enumerate() {
        assert_eq!(samples[i]["executed"], jobs);
        assert_eq!(samples[i]["hits"], JOBS - jobs);
        assert_eq!(samples[i]["vm_launches"], launches);
        assert_eq!(samples[i]["executor_calls"], launches);
    }
    assert_eq!(
        fs::read_to_string(root.join("launches"))?.lines().count(),
        count as usize + 1
    );
    assert_ne!(samples[0]["output_sha256"], samples[1]["output_sha256"]);
    assert_eq!(samples[1]["output_sha256"], samples[2]["output_sha256"]);
    Ok(())
}

#[test]
fn shared_source_disk_projects_only_selected_files_across_runs() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    // A broad selector with exclusions must behave identically to the
    // individual "parts/N" selectors in the original fixture.
    let mut pipeline = fs::read_to_string(root.join("zipci.toml"))?;
    for i in 0..JOBS {
        let omit: Vec<_> = (0..JOBS)
            .filter(|n| *n != i)
            .map(|n| format!("parts/{n}"))
            .collect();
        pipeline = pipeline.replace(
            &format!("inputs = ['common', 'parts/{i}']"),
            &format!(
                "inputs = ['common', 'parts']\nexclude_inputs = {}",
                serde_json::to_string(&omit)?
            ),
        );
    }
    fs::write(root.join("zipci.toml"), pipeline)?;
    git(root, &["commit", "-qam", "reviewed inputs"])?;
    let output = Command::new(cli()?)
        .current_dir(root)
        .args([
            "server",
            "source-disk",
            "--group",
            "checks",
            "--output",
            "source.img",
            "--json",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(receipt["files"], 1);
    let pin = receipt["index_sha256"].as_str().context("missing pin")?;
    let profile = root.join("profile");
    let source = serde_json::to_string(&root.join("source.img"))?;
    let config = fs::read_to_string(&profile)?;
    fs::write(
        profile,
        format!("{config}fixed_root=true\nsource_disk={{path={source},index_sha256='{pin}'}}\n"),
    )?;
    let cold = run(root, "disk-cold", true)?;
    assert_eq!(cold["executed"], JOBS);
    assert_eq!(
        cold["benchmark"]["source_disk_bytes"],
        6 * cold["executor_calls"].as_u64().unwrap()
    );
    let inline = run_with_transport(root, "inline-cold", true, true)?;
    assert_eq!(inline["executed"], JOBS);
    assert_eq!(inline["benchmark"]["source_disk_bytes"], 0);
    assert_eq!(
        inline["benchmark"]["input_bytes"],
        cold["benchmark"]["input_bytes"].as_u64().unwrap()
            + cold["benchmark"]["source_disk_bytes"].as_u64().unwrap()
    );
    for (name, job) in cold["jobs"].as_object().unwrap() {
        assert_eq!(inline["jobs"][name]["digest"], job["digest"]);
    }
    fs::write(root.join("parts/3"), "edited")?;
    git(root, &["commit", "-qam", "edit one file"])?;
    let diff = Command::new(cli()?)
        .current_dir(root)
        .args(["client", "diff", "--base", "HEAD~1", "--json"])
        .output()?;
    ensure!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let report: Value = serde_json::from_slice(&diff.stdout)?;
    let jobs = report["current_selector_changes"]
        .as_object()
        .context("missing diff")?;
    assert_eq!(jobs.len(), 1);
    assert!(jobs.contains_key("job3"));
    let partial = run(root, "disk-partial", true)?;
    assert_eq!(partial["executor_calls"], 1);
    assert_eq!(partial["hits"], JOBS - 1);
    assert_eq!(partial["benchmark"]["source_disk_bytes"], 6);
    assert_eq!(fs::read(root.join("disk-partial/job3/value"))?, b"edited");
    // All hits must bypass even opening the disk index.
    fs::remove_file(root.join("source.img"))?;
    let warm = run(root, "disk-warm", true)?;
    assert_eq!(warm["hits"], JOBS);
    assert_eq!(warm["executor_calls"], 0);
    assert_eq!(warm["benchmark"]["source_disk_bytes"], 0);
    Ok(())
}
