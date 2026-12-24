//! Try to make the public CLI report a false green. A local Firecracker protocol
//! peer interprets each command as a pure function of the bytes it receives, so
//! a stale, corrupt or borrowed result differs from a cold run of the same
//! revision. No KVM, network or hosted service is involved.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

// Command tokens are part of the cache key. Files under flags/ are not, so they
// can change the behaviour of one execution without changing its recipe.
const PEER: &str = r##"
import fcntl, hashlib, json, os, shutil, signal, socket, sys, time
from pathlib import Path

signal.alarm(120)
root = Path(__file__).parent
parent = os.getppid()
assert sys.argv[1] == "--api-sock"

def note(name, line):
    with (root / name).open("a") as f:
        f.write(line + "\n")

def listen(path):
    s = socket.socket(socket.AF_UNIX)
    s.bind(path)
    s.listen(1)
    return s

note("launches", "vm")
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
pending = root / "disconnect"
if pending.exists() and int(pending.read_text()) > 0:
    pending.write_text(str(int(pending.read_text()) - 1))
    sys.exit(0)
guest.sendall(b"OK 5252\n")

def receive():
    size = int.from_bytes(reader.read(4), "big")
    return json.loads(reader.read(size))

def frame(obj):
    data = json.dumps(obj).encode()
    guest.sendall(len(data).to_bytes(4, "big") + data)

job = receive()
assert job["version"] == 1
command = job["command"]
prefix = 'exec "$ZIPCI_DEPS/.zipci/observer" observe \''
observed = command.startswith(prefix)
if observed:
    command = command[len(prefix):-1]
entries = receive()
files = []
for e in entries:
    data = reader.read(e["size"])
    assert len(data) == e["size"]
    files.append((e["path"], e["executable"], data))
assert observed == any(p == "deps/.zipci/observer" for p, _, _ in files)
files = [f for f in files if f[0] != "deps/.zipci/observer"]
tokens = dict((t.split("=", 1) + [""])[:2] for t in command.split())
ident = tokens["id"]
byname = {p: (x, d) for p, x, d in files}

def flag(kind):
    return root / "flags" / (kind + "." + ident)

def mix(h, data):
    h.update(len(data).to_bytes(8, "little") + data)

everything = hashlib.sha256()
for path, executable, data in files:
    for part in [path.encode(), bytes([executable]), data]:
        mix(everything, part)
note("calls", json.dumps({
    "id": ident,
    "sha": everything.hexdigest(),
    "files": [p for p, _, _ in files],
    "deps": {p: hashlib.sha256(d).hexdigest() for p, _, d in files if p.startswith("deps/")},
}))

def wait_release():
    note("held." + ident, "held")
    while not (root / "release").exists():
        time.sleep(0.005)
    if os.getppid() != parent:
        shutil.rmtree(os.path.dirname(sys.argv[2]), ignore_errors=True)
        sys.exit(0)

if flag("drop").exists():
    sys.exit(0)
if flag("hold").exists():
    wait_release()
if "sleep" in tokens:
    time.sleep(float(tokens["sleep"]))
if "barrier" in tokens:
    (root / "barrier").mkdir(exist_ok=True)
    (root / "barrier" / str(os.getpid())).write_text("")
    while len(list((root / "barrier").iterdir())) < int(tokens["barrier"]):
        time.sleep(0.005)

code = int(tokens.get("fail", "0"))
if flag("fail").exists():
    code = 3
if flag("once").exists():
    flag("once").unlink()
    code = 4

def visible(data):
    if "comments" not in tokens:
        return data
    return b"".join(l for l in data.splitlines(True) if not l.startswith(b"#"))

# An honest observed job depends on the names and modes of its inputs, but only
# on the contents of the files it says it read (and on upstream artifacts).
reads = tokens["reads"].split(",") if "reads" in tokens else None
result = hashlib.sha256()
mix(result, command.encode())
for path, executable, data in files:
    mix(result, path.encode())
    mix(result, bytes([executable]))
    if reads is None or path.startswith("deps/") or path[len("src/"):] in reads:
        mix(result, visible(data))
if "salt" in tokens:
    mix(result, (root / "flags" / ("salt." + ident)).read_bytes())
if "nondet" in tokens:
    with (root / "counter").open("a+") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        f.seek(0)
        n = int(f.read() or "0") + 1
        f.seek(0)
        f.truncate()
        f.write(str(n))
    mix(result, str(n).encode())
out = result.hexdigest().encode()
if "cat" in tokens:
    out = visible(byname[tokens["cat"]][1])
if "const" in tokens:
    out = tokens["const"].encode()
executable = byname[tokens["mode"]][0] if "mode" in tokens else False

outputs = [("out", executable, out)]
marker = tokens.get("marker", "reads")
if observed and marker == "garbage":
    outputs.append((".zipci-reads-v1", False, b"{not json"))
elif observed and marker != "reads":
    outputs.append((".zipci-reads-v1", False, json.dumps(marker.split(",")).encode()))
elif observed and reads is not None:
    listed = [] if reads == ["-"] else reads
    outputs.append((".zipci-reads-v1", False, json.dumps(listed).encode()))
outputs.sort()
manifest = [{"path": p, "size": len(d), "executable": x} for p, x, d in outputs]

if code != 0:
    partial = bool(job.get("failed_outputs"))
    frame({"code": code, "log": "", **({"failed_outputs": True} if partial else {})})
    if partial:
        note("partial", ident)
        frame([{"path": "out", "size": 7, "executable": False}])
        guest.sendall(b"PARTIAL")
    sys.exit(0)
if flag("unsafe").exists():
    manifest = [{"path": "../escape", "size": 1, "executable": False}]
    outputs = [("../escape", False, b"x")]
frame({"code": 0, "log": ""})
if flag("noout").exists():
    sys.exit(0)
frame(manifest)
if flag("stall").exists():
    guest.sendall(outputs[0][2][: len(outputs[0][2]) // 2])
    wait_release()
    sys.exit(0)
if flag("truncate").exists():
    guest.sendall(outputs[0][2][: len(outputs[0][2]) // 2])
    sys.exit(0)
for _, _, data in outputs:
    guest.sendall(data)
"##;

/// Write the interpreter once, before any test can have spawned a child, and
/// hard link it into each rig. That avoids ETXTBSY between parallel tests and
/// skips slow interpreter shims.
fn peer_script() -> &'static Path {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let found = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("python3 is required");
        let python = String::from_utf8(found.stdout).unwrap();
        let text = format!("#!{} -S{PEER}", python.trim());
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let path = dir.join(format!("adversarial-peer-{}", &sha(text.as_bytes())[..16]));
        if !path.exists() {
            let staged = path.with_extension(std::process::id().to_string());
            fs::write(&staged, text).unwrap();
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
            fs::rename(staged, &path).unwrap();
        }
        path
    })
}

fn binary() -> PathBuf {
    std::env::var_os("ZIPCI_TEST_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into())
        .into()
}

fn profile(id: char, extra: &str) -> String {
    format!(
        "id='{}'\nfirecracker='peer'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n{extra}\n",
        id.to_string().repeat(64)
    )
}

type Artifacts = BTreeMap<String, (Vec<u8>, bool)>;

#[derive(Debug)]
struct Outcome {
    ok: bool,
    stderr: String,
    report: Value,
    artifacts: Artifacts,
}

impl Outcome {
    fn status(&self, job: &str) -> &str {
        self.report["jobs"][job]["status"].as_str().unwrap_or("")
    }
    fn jobs_with(&self, status: &str) -> BTreeSet<String> {
        self.report["jobs"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, row)| row["status"] == status)
            .map(|(name, _)| name.clone())
            .collect()
    }
    fn artifact(&self, job: &str) -> &[u8] {
        &self.artifacts[&format!("{job}/out")].0
    }
    fn passed(&self) -> &Self {
        assert!(self.ok, "{}", self.stderr);
        assert_eq!(self.report["passed"], true, "{}", self.report);
        self
    }
    fn rejected(&self, reason: &str) -> &Self {
        assert!(!self.ok, "unexpected success: {}", self.report);
        assert!(!self.stderr.contains("panicked"), "{}", self.stderr);
        assert!(self.stderr.contains(reason), "{reason}: {}", self.stderr);
        assert!(self.artifacts.is_empty());
        self
    }
}

#[derive(Clone, Default)]
struct Opts {
    state: Option<PathBuf>,
    profile: Option<&'static str>,
    extra: Vec<String>,
    env: Vec<(&'static str, &'static str)>,
}

impl Opts {
    fn state(name: &str) -> Self {
        Self {
            state: Some(name.into()),
            ..Self::default()
        }
    }
    fn arg(mut self, key: &str, value: impl AsRef<Path>) -> Self {
        self.extra.push(key.into());
        self.extra.push(value.as_ref().display().to_string());
        self
    }
}

struct Rig {
    dir: TempDir,
}

impl Rig {
    fn new() -> Result<Self> {
        let script = peer_script();
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let rig = Self { dir };
        for name in ["repo", "vm/flags", "oracle/flags"] {
            fs::create_dir_all(rig.path(name))?;
        }
        for vm in ["vm", "oracle"] {
            fs::hard_link(script, rig.path(vm).join("peer"))?;
            fs::write(rig.path(vm).join("profile"), profile('a', ""))?;
        }
        fs::write(rig.path("observer"), "observer v1")?;
        rig.git(&["init", "-q"])?;
        Ok(rig)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .current_dir(self.path("repo"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fileMode=true",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> Result<()> {
        let path = self.path("repo").join(name);
        fs::create_dir_all(path.parent().context("parent")?)?;
        fs::write(path, data)?;
        Ok(())
    }

    fn commit(&self) -> Result<()> {
        self.git(&["add", "-A"])?;
        self.commit_index()
    }

    fn commit_index(&self) -> Result<()> {
        self.git(&["commit", "-qm", "step", "--allow-empty"])?;
        Ok(())
    }

    fn edit(&self, name: &str, data: &str) -> Result<()> {
        self.write(name, data)?;
        self.commit()
    }

    fn pipeline(&self, toml: &str) -> Result<()> {
        self.edit("zipci.toml", toml)
    }

    fn command(&self, vm: &str, opts: &Opts) -> (Command, PathBuf, PathBuf) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let report = self.path(&format!("report-{n}.json"));
        let artifacts = self.path(&format!("artifacts-{n}"));
        let mut cli = Command::new(binary());
        for name in [
            "ZIPCI_RUN_STATE",
            "ZIPCI_LIVE",
            "ZIPCI_FAILED_OUTPUTS",
            "ZIPCI_BENCHMARK_METRICS",
        ] {
            cli.env_remove(name);
        }
        cli.env("HOME", self.dir.path())
            .envs(opts.env.iter().copied())
            .args(["run", "--repo"])
            .arg(self.path("repo"))
            .arg("--state")
            .arg(
                self.dir
                    .path()
                    .join(opts.state.as_deref().unwrap_or("state".as_ref())),
            )
            .arg("--profile")
            .arg(self.path(vm).join(opts.profile.unwrap_or("profile")))
            .arg("--observer")
            .arg(self.path("observer"))
            .arg("--report")
            .arg(&report)
            .arg("--artifacts")
            .arg(&artifacts)
            .args(&opts.extra)
            .stdin(Stdio::null());
        (cli, report, artifacts)
    }

    fn outcome(out: Output, report: &Path, artifacts: &Path) -> Result<Outcome> {
        // A preflight or lookup error can leave the report empty.
        let report = fs::read(report)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let mut files = Artifacts::new();
        if artifacts.exists() {
            collect(artifacts, artifacts, &mut files)?;
        }
        Ok(Outcome {
            ok: out.status.success(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            report,
            artifacts: files,
        })
    }

    fn run_with(&self, opts: &Opts) -> Result<Outcome> {
        let (mut cli, report, artifacts) = self.command("vm", opts);
        Self::outcome(cli.output()?, &report, &artifacts)
    }

    fn run(&self) -> Result<Outcome> {
        self.run_with(&Opts::default())
    }

    fn spawn(&self, opts: &Opts) -> Result<Running> {
        let (mut cli, report, artifacts) = self.command("vm", opts);
        let child = cli.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        Ok(Running {
            child: Some(child),
            report,
            artifacts,
        })
    }

    /// The same revision from a brand-new state, on a separate peer so that its
    /// executions never appear in the log under test.
    fn oracle_with(&self, opts: &Opts) -> Result<Artifacts> {
        for entry in fs::read_dir(self.path("vm/flags"))? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with("salt.") {
                fs::copy(
                    entry.path(),
                    self.path("oracle/flags").join(entry.file_name()),
                )?;
            }
        }
        let fresh = tempfile::tempdir_in(self.dir.path())?;
        let mut opts = opts.clone();
        opts.state = Some(fresh.path().to_owned());
        if let Some(at) = opts.extra.iter().position(|a| a == "--shared-cache") {
            opts.extra.drain(at..at + 2);
        }
        let (mut cli, report, artifacts) = self.command("oracle", &opts);
        let result = Self::outcome(cli.output()?, &report, &artifacts)?;
        result.passed();
        Ok(result.artifacts)
    }

    fn oracle(&self) -> Result<Artifacts> {
        self.oracle_with(&Opts::default())
    }

    /// Run the cached state and require exactly these executions, hits for every
    /// other job, and artifacts identical to a cold run.
    fn expect(&self, executed: &[&str]) -> Result<Outcome> {
        self.expect_with(&Opts::default(), executed)
    }

    fn expect_with(&self, opts: &Opts, executed: &[&str]) -> Result<Outcome> {
        let result = self.run_with(opts)?;
        result.passed();
        let wanted: BTreeSet<String> = executed.iter().map(|s| s.to_string()).collect();
        assert_eq!(result.jobs_with("executed"), wanted, "{}", result.stderr);
        let all = result.report["jobs"].as_object().context("jobs")?.len();
        assert_eq!(result.jobs_with("hit").len(), all - wanted.len());
        assert_eq!(result.report["executed"], wanted.len());
        assert_eq!(result.report["hits"], all - wanted.len());
        assert_eq!(result.artifacts, self.oracle_with(opts)?);
        Ok(result)
    }

    fn calls(&self) -> Vec<Value> {
        fs::read_to_string(self.path("vm/calls"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn count(&self, job: &str) -> usize {
        self.calls().iter().filter(|c| c["id"] == job).count()
    }

    fn launches(&self) -> usize {
        fs::read_to_string(self.path("vm/launches"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn flag(&self, name: &str, value: &str) -> Result<()> {
        fs::write(self.path("vm/flags").join(name), value)?;
        Ok(())
    }

    fn unflag(&self, name: &str) -> Result<()> {
        fs::remove_file(self.path("vm/flags").join(name))?;
        Ok(())
    }

    /// Exact keys for the current revision, as the public planner reports them.
    fn key(&self, state: &str, job: &str) -> Result<String> {
        let out = Command::new(binary())
            .args(["plan", "--repo"])
            .arg(self.path("repo"))
            .arg("--state")
            .arg(self.path(state))
            .arg("--profile")
            .arg(self.path("vm/profile"))
            .arg("--observer")
            .arg(self.path("observer"))
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan: Value = serde_json::from_slice(&out.stdout)?;
        Ok(plan["jobs"][job]["key"].as_str().context("key")?.to_owned())
    }

    /// Published entries, ignoring private staging directories.
    fn entries(&self, state: &str) -> usize {
        fs::read_dir(self.path(state).join("objects"))
            .map(|d| {
                d.filter(|e| {
                    !e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with('.')
                })
                .count()
            })
            .unwrap_or(0)
    }

    fn wait_for(&self, name: &str) -> Result<()> {
        let path = self.path("vm").join(name);
        let start = Instant::now();
        while !path.exists() {
            ensure!(start.elapsed() < Duration::from_secs(90), "no {name}");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

/// Kill the child if an assertion unwinds, so a failing test cannot leave runs.
struct Running {
    child: Option<Child>,
    report: PathBuf,
    artifacts: PathBuf,
}

impl Running {
    fn finish(mut self) -> Result<Outcome> {
        let out = self.child.take().context("child")?.wait_with_output()?;
        Rig::outcome(out, &self.report, &self.artifacts)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn collect(root: &Path, dir: &Path, out: &mut Artifacts) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            collect(root, &path, out)?;
        } else {
            ensure!(meta.is_file(), "unexpected artifact type");
            out.insert(
                path.strip_prefix(root)?.display().to_string(),
                (fs::read(&path)?, meta.permissions().mode() & 0o111 != 0),
            );
        }
    }
    Ok(())
}

fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn job(name: &str, command: &str, inputs: &[&str], extra: &str) -> String {
    format!(
        "[jobs.{name}]\ncommand='id={name} {command}'\ninputs={inputs:?}\ncache=true\n{extra}\n"
    )
}

// ---------------------------------------------------------------- stale inputs

fn sources() -> Result<(Rig, String)> {
    let rig = Rig::new()?;
    for (name, data) in [("src/a", "alpha"), ("src/b", "bravo"), ("other", "o")] {
        rig.write(name, data)?;
    }
    let pipeline = job("build", "", &["src"], "")
        + &job("test", "", &[], "needs=['build']")
        + &job("side", "", &["other"], "");
    rig.pipeline(&pipeline)?;
    rig.expect(&["build", "side", "test"])?;
    rig.expect(&[])?;
    Ok((rig, pipeline))
}

#[test]
fn content_edits_execute_and_reverts_return_the_original_artifact() -> Result<()> {
    let (rig, _) = sources()?;
    let original = rig.run()?.artifacts;
    for data in ["alpha and more", "ALPHA", "", "alpha\n"] {
        rig.edit("src/a", data)?;
        let edited = rig.expect(&["build", "test"])?;
        assert_ne!(edited.artifacts["test/out"], original["test/out"]);
        rig.edit("src/a", "alpha")?;
        assert_eq!(rig.expect(&[])?.artifacts, original);
    }
    // Moving a byte across a file boundary keeps the concatenated payload.
    rig.write("src/a", "alphab")?;
    rig.edit("src/b", "ravo")?;
    rig.expect(&["build", "test"])?;
    Ok(())
}

#[test]
fn mode_rename_add_and_remove_under_a_directory_invalidate() -> Result<()> {
    let (rig, _) = sources()?;
    rig.git(&["update-index", "--chmod=+x", "src/a"])?;
    rig.commit_index()?;
    rig.expect(&["build", "test"])?;
    rig.git(&["update-index", "--chmod=-x", "src/a"])?;
    rig.commit_index()?;
    rig.expect(&[])?;
    rig.git(&["mv", "src/b", "src/c"])?;
    rig.commit()?;
    rig.expect(&["build", "test"])?;
    rig.git(&["mv", "src/c", "src/b"])?;
    rig.commit()?;
    rig.expect(&[])?;
    rig.edit("src/deep/new", "")?;
    rig.expect(&["build", "test"])?;
    fs::remove_file(rig.path("repo/src/deep/new"))?;
    fs::remove_file(rig.path("repo/src/b"))?;
    rig.commit()?;
    rig.expect(&["build", "test"])?;
    // A sibling sharing the prefix is not under the selected directory.
    rig.edit("src-sibling", "x")?;
    rig.expect(&[])?;
    Ok(())
}

#[test]
fn only_committed_blobs_count_not_the_worktree_index_or_replace_refs() -> Result<()> {
    let (rig, _) = sources()?;
    let original = rig.run()?.artifacts;
    rig.write("src/a", "dirty")?;
    rig.write("src/untracked", "untracked")?;
    assert_eq!(rig.run()?.passed().artifacts, original);
    rig.git(&["add", "-A"])?;
    assert_eq!(rig.run()?.passed().artifacts, original);
    rig.git(&["reset", "-q", "--hard"])?;
    let old = rig.git(&["rev-parse", "HEAD:src/a"])?;
    rig.write("scratch", "replacement")?;
    let new = rig.git(&["hash-object", "-w", "scratch"])?;
    fs::remove_file(rig.path("repo/scratch"))?;
    rig.git(&["replace", &old, &new])?;
    assert_eq!(rig.expect(&[])?.artifacts, original);
    Ok(())
}

#[test]
fn excluded_file_edits_hit_while_included_siblings_execute() -> Result<()> {
    let rig = Rig::new()?;
    rig.write("lib/code", "code")?;
    rig.write("lib/notes", "notes")?;
    rig.pipeline(&job("build", "", &["lib"], "exclude_inputs=['lib/notes']"))?;
    rig.expect(&["build"])?;
    assert_eq!(rig.calls()[0]["files"], serde_json::json!(["src/lib/code"]));
    rig.edit("lib/notes", "rewritten notes")?;
    rig.expect(&[])?;
    rig.git(&["update-index", "--chmod=+x", "lib/notes"])?;
    rig.commit_index()?;
    rig.expect(&[])?;
    rig.edit("lib/code", "edoc")?;
    rig.expect(&["build"])?;
    // Dropping the exclusion must not reuse the narrower projection.
    rig.pipeline(&job("build", "", &["lib"], ""))?;
    rig.expect(&["build"])?;
    Ok(())
}

#[test]
fn symlinks_and_submodules_are_rejected_even_after_a_cached_success() -> Result<()> {
    let (rig, _) = sources()?;
    let calls = rig.calls().len();
    fs::remove_file(rig.path("repo/src/a"))?;
    symlink("b", rig.path("repo/src/a"))?;
    rig.commit()?;
    rig.run()?.rejected("unsupported input");
    fs::remove_file(rig.path("repo/src/a"))?;
    rig.edit("src/a", "alpha")?;
    rig.expect(&[])?;
    let head = rig.git(&["rev-parse", "HEAD"])?;
    let entry = format!("160000,{head},src/module");
    rig.git(&["update-index", "--add", "--cacheinfo", &entry])?;
    rig.commit_index()?;
    rig.run()?.rejected("unsupported input");
    assert_eq!(rig.calls().len(), calls);
    Ok(())
}

#[test]
fn command_timeout_and_job_name_are_part_of_the_recipe() -> Result<()> {
    let (rig, base) = sources()?;
    let build = |pipeline: &str| rig.pipeline(pipeline);
    build(&base.replace("command='id=build '", "command='id=build v=2'"))?;
    // The new command changes the artifact, so the dependant runs too.
    rig.expect(&["build", "test"])?;
    build(&base)?;
    rig.expect(&[])?;
    build(&base.replace("[jobs.side]\n", "[jobs.side]\ntimeout_secs=599\n"))?;
    rig.expect(&["side"])?;
    build(&base.replace("[jobs.side]\n", "[jobs.side]\ntimeout_secs=600\n"))?;
    rig.expect(&[])?;
    build(&base.replace("[jobs.side]\n", "[jobs.side]\nslots=2\npriority=9\n"))?;
    rig.expect(&[])?;
    build(&base.replace("[jobs.side]", "[jobs.side2]"))?;
    rig.expect(&["side2"])?;
    build(&base)?;
    rig.expect(&[])?;
    Ok(())
}

// ----------------------------------------------------------- runner identity

#[test]
fn changed_snapshot_or_disk_policy_executes_but_a_moved_profile_hits() -> Result<()> {
    let (rig, _) = sources()?;
    for vm in ["vm", "oracle"] {
        for (name, text) in [
            ("id", profile('b', "")),
            ("fixed", profile('a', "fixed_root=true")),
            ("https", profile('a', "https_host='example.invalid'")),
            ("writable", profile('a', "writable_root=true")),
        ] {
            fs::write(rig.path(vm).join(name), text)?;
        }
    }
    for name in ["id", "fixed", "https"] {
        let opts = Opts {
            profile: Some(name),
            ..Opts::default()
        };
        rig.expect_with(&opts, &["build", "side", "test"])?;
        rig.expect_with(&opts, &[])?;
        rig.expect(&[])?;
    }
    // Writable roots need a Linux reflink of the (absent) image. Whether that
    // fails or runs, the read-only result must not be reused.
    let writable = rig.run_with(&Opts {
        profile: Some("writable"),
        ..Opts::default()
    })?;
    assert!(writable.report["jobs"].is_object(), "{}", writable.stderr);
    assert!(writable.jobs_with("hit").is_empty(), "{}", writable.report);

    fs::create_dir_all(rig.path("elsewhere/deeper"))?;
    fs::hard_link(peer_script(), rig.path("elsewhere/deeper/peer"))?;
    fs::write(rig.path("elsewhere/deeper/profile"), profile('a', ""))?;
    let (mut cli, report, artifacts) = rig.command("elsewhere/deeper", &Opts::default());
    let moved = Rig::outcome(cli.output()?, &report, &artifacts)?;
    assert_eq!(moved.passed().jobs_with("hit").len(), 3);
    assert!(!rig.path("elsewhere/deeper/launches").exists());
    Ok(())
}

#[test]
fn named_profile_changes_only_invalidate_the_jobs_that_use_it() -> Result<()> {
    let (rig, base) = sources()?;
    rig.pipeline(&base.replace("[jobs.side]\n", "[jobs.side]\nprofile='special'\n"))?;
    fs::create_dir_all(rig.path("profiles/special"))?;
    let named = |id: char| {
        let text = profile(id, "").replace(
            "firecracker='peer'",
            &format!("firecracker={:?}", rig.path("vm/peer")),
        );
        fs::write(rig.path("profiles/special/profile.toml"), text)
    };
    let opts = Opts::default().arg("--profiles", rig.path("profiles"));
    named('c')?;
    rig.expect_with(&opts, &["side"])?;
    named('d')?;
    rig.expect_with(&opts, &["side"])?;
    named('c')?;
    rig.expect_with(&opts, &[])?;
    Ok(())
}

// --------------------------------------------------------- concurrent writers

fn diamondish(rig: &Rig) -> Result<()> {
    rig.write("in", "data")?;
    rig.pipeline(
        &(job("a", "sleep=0.2", &["in"], "")
            + &job("b", "", &[], "needs=['a']")
            + &job("c", "sleep=0.1", &["in"], "")),
    )
}

#[test]
fn simultaneous_runs_on_one_state_execute_each_job_exactly_once() -> Result<()> {
    let rig = Rig::new()?;
    diamondish(&rig)?;
    let running: Vec<_> = (0..5)
        .map(|_| rig.spawn(&Opts::default()))
        .collect::<Result<_>>()?;
    let results: Vec<_> = running
        .into_iter()
        .map(Running::finish)
        .collect::<Result<_>>()?;
    let oracle = rig.oracle()?;
    let mut executed = 0;
    for result in &results {
        assert_eq!(result.passed().artifacts, oracle);
        executed += result.jobs_with("executed").len();
        for name in ["a", "b", "c"] {
            assert_eq!(
                result.report["jobs"][name]["digest"],
                results[0].report["jobs"][name]["digest"]
            );
        }
    }
    assert_eq!(executed, 3);
    for name in ["a", "b", "c"] {
        assert_eq!(rig.count(name), 1, "{name}");
    }
    assert_eq!(rig.entries("state"), 3);
    Ok(())
}

#[test]
fn separate_states_racing_on_a_shared_cache_only_see_complete_objects() -> Result<()> {
    let rig = Rig::new()?;
    diamondish(&rig)?;
    fs::create_dir(rig.path("shared"))?;
    let states = ["s0", "s1", "s2", "s3", "s4"];
    let running: Vec<_> = states
        .iter()
        .map(|s| rig.spawn(&Opts::state(s).arg("--shared-cache", rig.path("shared"))))
        .collect::<Result<_>>()?;
    let oracle = rig.oracle()?;
    for run in running {
        assert_eq!(run.finish()?.passed().artifacts, oracle);
    }
    assert_eq!(rig.entries("shared"), 3);
    let leftovers = fs::read_dir(rig.path("shared/objects"))?.count();
    assert_eq!(leftovers, 3, "private staging directory left behind");
    let calls = rig.calls().len();
    let consumer = Opts::state("consumer").arg("--shared-cache", rig.path("shared"));
    let result = rig.expect_with(&consumer, &[])?;
    assert_eq!(result.report["shared_hits"], 3);
    assert_eq!(rig.calls().len(), calls);
    Ok(())
}

fn divergent_writers() -> Result<(Rig, &'static str, Outcome, Outcome)> {
    let rig = Rig::new()?;
    rig.pipeline(&job("n", "nondet barrier=2", &[], ""))?;
    fs::create_dir(rig.path("shared"))?;
    let shared = |s| Opts::state(s).arg("--shared-cache", rig.path("shared"));
    let left = rig.spawn(&shared("left"))?;
    let right = rig.spawn(&shared("right"))?;
    let (left, right) = (left.finish()?, right.finish()?);
    assert_ne!(left.ok, right.ok, "{}\n{}", left.stderr, right.stderr);
    assert_eq!(rig.count("n"), 2);
    let (loser, winner, lost) = if left.ok {
        ("right", left, right)
    } else {
        ("left", right, left)
    };
    Ok((rig, loser, winner, lost))
}

#[test]
fn divergent_writers_on_a_shared_cache_fail_loudly_and_keep_one_result() -> Result<()> {
    let (rig, loser, winner, lost) = divergent_writers()?;
    winner.passed();
    lost.rejected("workers produced different outputs");
    assert_eq!(lost.status("n"), "failed");
    // The loser withdrew its own result, so it imports the published one.
    let again = rig.run_with(&Opts::state(loser).arg("--shared-cache", rig.path("shared")))?;
    assert_eq!(again.status("n"), "hit");
    assert_eq!(again.passed().artifacts, winner.artifacts);
    let reader = rig.run_with(&Opts::state("reader").arg("--shared-cache", rig.path("shared")))?;
    assert_eq!(reader.passed().artifacts, winner.artifacts);
    assert_eq!(rig.count("n"), 2);
    Ok(())
}

#[test]
fn a_result_rejected_as_divergent_is_not_cached_locally() -> Result<()> {
    let (rig, loser, winner, lost) = divergent_writers()?;
    winner.passed();
    lost.rejected("workers produced different outputs");
    let local = rig.run_with(&Opts::state(loser))?;
    assert_ne!(
        local.status("n"),
        "hit",
        "the failed job was reused, differing from the shared result: {}",
        local.artifact("n") != winner.artifact("n")
    );
    Ok(())
}

#[test]
fn a_conflicting_local_entry_is_found_before_anything_is_published() -> Result<()> {
    let rig = Rig::new()?;
    rig.pipeline(&(job("k", "", &[], "") + &job("d", "", &[], "")))?;
    fs::create_dir(rig.path("shared"))?;
    let shared = Opts::default().arg("--shared-cache", rig.path("shared"));
    rig.flag("hold.k", "")?;
    let running = rig.spawn(&shared)?;
    rig.wait_for("held.k")?;
    // While the guest of `k` is still working, plant the complete result of
    // `d` under the key of `k`, as an earlier divergent execution would.
    let objects = rig.path("state/objects");
    let donor = objects.join(rig.key("state", "d")?);
    let start = Instant::now();
    while !donor.join("digest").exists() {
        ensure!(
            start.elapsed() < Duration::from_secs(90),
            "d never finished"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let planted = objects.join(rig.key("state", "k")?);
    fs::create_dir_all(planted.join("outputs"))?;
    fs::copy(donor.join("outputs/out"), planted.join("outputs/out"))?;
    fs::copy(donor.join("digest"), planted.join("digest"))?;
    let published = rig.entries("shared");
    fs::write(rig.path("vm/release"), "")?;
    running
        .finish()?
        .rejected("concurrent result differs for one key");
    // Only `d` is in the shared cache. No other worker can import `k`.
    assert_eq!((published, rig.entries("shared")), (1, 1));
    Ok(())
}

fn kill_midway(flag: &str) -> Result<()> {
    let rig = Rig::new()?;
    rig.pipeline(&job("k", "", &[], ""))?;
    rig.flag(flag, "")?;
    let mut victim = rig.spawn(&Opts::default())?;
    rig.wait_for("held.k")?;
    let child = victim.child.as_mut().context("child")?;
    child.kill()?;
    ensure!(!child.wait()?.success());
    fs::write(rig.path("vm/release"), "")?;
    rig.unflag(flag)?;
    assert_eq!(rig.entries("state"), 0);
    rig.expect(&["k"])?;
    rig.expect(&[])?;
    Ok(())
}

#[test]
fn a_writer_killed_before_the_reply_leaves_no_hit() -> Result<()> {
    kill_midway("hold.k")
}

#[test]
fn a_writer_killed_while_receiving_outputs_leaves_no_hit() -> Result<()> {
    kill_midway("stall.k")
}

#[test]
fn a_waiter_takes_over_when_the_lock_owner_is_killed() -> Result<()> {
    let rig = Rig::new()?;
    rig.pipeline(&job("k", "", &[], ""))?;
    rig.flag("stall.k", "")?;
    let mut owner = rig.spawn(&Opts::default())?;
    rig.wait_for("held.k")?;
    rig.unflag("stall.k")?;
    let mut waiter = rig.spawn(&Opts::default())?;
    let child = waiter.child.as_mut().context("child")?;
    let mut lines = BufReader::new(child.stderr.take().context("stderr")?).lines();
    let waiting = lines
        .by_ref()
        .map_while(Result::ok)
        .any(|l| l.contains("waiting for shared cache key"));
    ensure!(waiting, "waiter never blocked on the key");
    owner.child.as_mut().context("child")?.kill()?;
    let drain = thread::spawn(move || lines.map_while(Result::ok).count());
    let result = waiter.finish()?;
    drain.join().unwrap();
    fs::write(rig.path("vm/release"), "")?;
    assert_eq!(result.passed().status("k"), "executed");
    assert_eq!(result.artifacts, rig.oracle()?);
    assert_eq!(rig.count("k"), 2);
    Ok(())
}

// ------------------------------------------------------- observed (auto) keys

fn observing(command: &str, extra: &str) -> Result<Rig> {
    let rig = Rig::new()?;
    rig.write("pkg/a", "aaaa")?;
    rig.write("pkg/b", "bbbb")?;
    rig.write("outside", "zzzz")?;
    rig.pipeline(
        &(job(
            "o",
            command,
            &["pkg"],
            &format!("auto_inputs=true\n{extra}"),
        ) + &job("down", "", &[], "needs=['o']")),
    )?;
    Ok(rig)
}

#[test]
fn a_complete_observation_reuses_only_unread_same_size_edits() -> Result<()> {
    let rig = observing("reads=pkg/a", "")?;
    rig.expect(&["down", "o"])?;
    rig.edit("pkg/b", "BBBB")?;
    let hit = rig.expect(&[])?;
    assert_eq!(hit.report["jobs"]["o"]["source"], "observed");
    rig.edit("pkg/a", "AAAA")?;
    rig.expect(&["down", "o"])?;
    rig.edit("pkg/a", "aaaa")?;
    // The reverted read yields the original artifact again, which cuts off early.
    rig.expect(&["o"])?;
    // Without an explicit policy, sizes, modes and topology remain significant.
    rig.edit("pkg/b", "longer")?;
    rig.expect(&["o"])?;
    rig.git(&["update-index", "--chmod=+x", "pkg/b"])?;
    rig.commit_index()?;
    rig.expect(&["down", "o"])?;
    rig.write("pkg/c", "")?;
    rig.git(&["add", "pkg/c"])?;
    rig.commit_index()?;
    rig.expect(&["down", "o"])?;
    Ok(())
}

#[test]
fn a_subset_of_reads_still_tracks_every_listed_file() -> Result<()> {
    let rig = observing("reads=pkg/a,pkg/b", "")?;
    rig.expect(&["down", "o"])?;
    for (file, data) in [("pkg/b", "BBBB"), ("pkg/a", "AAAA"), ("pkg/b", "bbbb")] {
        rig.edit(file, data)?;
        rig.expect(&["down", "o"])?;
    }
    let none = observing("reads=-", "")?;
    none.expect(&["down", "o"])?;
    none.edit("pkg/a", "AAAA")?;
    none.expect(&[])?;
    Ok(())
}

#[test]
fn content_only_allows_unread_resizes_but_not_read_ones() -> Result<()> {
    let rig = observing("reads=pkg/a", "content_only=['pkg']")?;
    rig.expect(&["down", "o"])?;
    rig.edit("pkg/b", "a much longer unread file")?;
    let hit = rig.expect(&[])?;
    assert_eq!(hit.report["jobs"]["o"]["source"], "observed-content");
    rig.edit("pkg/a", "a much longer read file")?;
    rig.expect(&["down", "o"])?;
    rig.git(&["mv", "pkg/b", "pkg/renamed"])?;
    rig.commit()?;
    rig.expect(&["down", "o"])?;
    Ok(())
}

#[test]
fn a_missing_marker_falls_back_to_exact_keys() -> Result<()> {
    let rig = observing("", "")?;
    rig.expect(&["down", "o"])?;
    rig.expect(&[])?;
    rig.edit("pkg/b", "BBBB")?;
    rig.expect(&["down", "o"])?;
    assert!(!rig.path("state/observed-v1").exists());
    Ok(())
}

#[test]
fn a_garbage_marker_fails_the_job_and_caches_nothing() -> Result<()> {
    let rig = observing("reads=pkg/a marker=garbage", "")?;
    for n in 1..=2 {
        let result = rig.run()?;
        result.rejected("invalid type: map");
        assert_eq!(result.status("o"), "failed");
        assert_eq!(result.status("down"), "skipped");
        assert_eq!(rig.count("o"), n);
        assert_eq!(rig.entries("state"), 0);
    }
    Ok(())
}

#[test]
fn a_marker_outside_the_selection_fails_and_records_no_observation() -> Result<()> {
    for marker in ["outside", "pkg/missing", "../pkg/a", "src/pkg/a"] {
        let rig = observing(&format!("reads=pkg/a marker={marker}"), "")?;
        rig.run()?.rejected("observation path");
        assert!(!rig.path("state/observed-v1").exists(), "{marker}");
        rig.edit("pkg/b", "BBBB")?;
        rig.run()?.rejected("observation path");
        assert_eq!(rig.count("o"), 2, "{marker}");
        assert_eq!(rig.count("down"), 0, "{marker}");
    }
    Ok(())
}

#[test]
fn a_job_reported_failed_for_its_marker_is_not_cached() -> Result<()> {
    let rig = observing("reads=pkg/a marker=outside", "")?;
    let first = rig.run()?;
    first.rejected("unexpected observation path");
    assert_eq!(first.status("o"), "failed");
    let second = rig.run()?;
    assert_ne!(
        second.status("o"),
        "hit",
        "same revision turned green without executing: passed={}",
        second.report["passed"]
    );
    Ok(())
}

#[test]
fn a_job_failed_for_its_marker_never_reaches_the_shared_cache() -> Result<()> {
    let rig = observing("reads=pkg/a marker=outside", "")?;
    fs::create_dir(rig.path("shared"))?;
    let shared = |state| Opts::state(state).arg("--shared-cache", rig.path("shared"));
    rig.run_with(&shared("state"))?
        .rejected("unexpected observation path");
    assert_eq!(rig.entries("state"), 0);
    assert_eq!(rig.entries("shared"), 0);
    // Neither this worker nor a fresh one may import the rejected result.
    for state in ["state", "other"] {
        let again = rig.run_with(&shared(state))?;
        again.rejected("unexpected observation path");
        assert_eq!(again.status("o"), "failed");
    }
    assert_eq!(rig.count("o"), 3);
    assert_eq!(rig.count("down"), 0);
    Ok(())
}

#[test]
fn a_changed_observer_binary_executes() -> Result<()> {
    let rig = observing("reads=pkg/a", "")?;
    rig.expect(&["down", "o"])?;
    fs::write(rig.path("observer"), "observer v2")?;
    rig.expect(&["o"])?;
    rig.edit("pkg/b", "BBBB")?;
    fs::write(rig.path("observer"), "observer v3")?;
    rig.expect(&["o"])?;
    Ok(())
}

fn trace_file(rig: &Rig) -> Result<PathBuf> {
    let files: Vec<_> = fs::read_dir(rig.path("state/observed-v1"))?.collect::<Result<_, _>>()?;
    ensure!(files.len() == 1, "expected one trace");
    Ok(files[0].path())
}

#[test]
fn unusable_trace_files_execute_without_panicking() -> Result<()> {
    let rig = observing("reads=pkg/a", "")?;
    let original = rig.expect(&["down", "o"])?.artifacts;
    let valid: Value = serde_json::from_slice(&fs::read(trace_file(&rig)?)?)?;
    let with = |key: &str, value: Value| {
        let mut changed = valid.clone();
        changed[key] = value;
        serde_json::to_vec(&changed).unwrap()
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("garbage", b"\xff\x00{".to_vec()),
        ("truncated", serde_json::to_vec(&valid)?[..40].to_vec()),
        ("oversized", vec![b' '; 16 * 1024 * 1024 + 1]),
        ("short key", with("key", "ab".into())),
        (
            "path key",
            with("key", format!("../{}", "a".repeat(61)).into()),
        ),
        ("absent key", with("key", "0".repeat(64).into())),
        (
            "unknown read",
            with("reads", serde_json::json!({"nope": "1"})),
        ),
        (
            "wrong oid",
            with("reads", serde_json::json!({"pkg/a": "1"})),
        ),
        ("symlink", vec![]),
        ("directory", vec![]),
    ];
    for (i, (name, bytes)) in cases.into_iter().enumerate() {
        rig.edit("pkg/b", &format!("{i:04}"))?;
        let path = trace_file(&rig)?;
        fs::remove_file(&path)?;
        match name {
            "symlink" => {
                let copy = rig.path("trace-copy");
                fs::write(&copy, serde_json::to_vec(&valid)?)?;
                symlink(copy, &path)?;
            }
            "directory" => fs::create_dir(&path)?,
            _ => fs::write(&path, bytes)?,
        }
        let result = rig.run()?;
        assert!(!result.stderr.contains("panicked"), "{name}");
        if name == "directory" {
            // The result is published before the unwritable trace is reported.
            result.rejected("directory");
            assert_eq!(result.status("o"), "failed");
            fs::remove_dir(&path)?;
        } else {
            assert_eq!(result.passed().status("o"), "executed", "{name}");
            assert_eq!(result.artifacts, original, "{name}");
        }
    }
    Ok(())
}

/// A trace is bound to the artifact it observed, but the state directory is
/// trusted and nothing signs the list of reads. These assertions pin that
/// boundary, so a future change shows up here.
#[test]
fn a_trace_borrowing_another_result_is_ignored_but_edited_reads_are_trusted() -> Result<()> {
    let rig = observing("reads=pkg/a", "")?;
    rig.expect(&["down", "o"])?;
    let other = rig.key("state", "down")?;
    let path = trace_file(&rig)?;
    let valid: Value = serde_json::from_slice(&fs::read(&path)?)?;

    let mut borrowed = valid.clone();
    borrowed["key"] = other.into();
    fs::write(&path, serde_json::to_vec(&borrowed)?)?;
    rig.edit("pkg/b", "BBBB")?;
    // The record carries the digest of the artifact it observed, so a key
    // that resolves to a different artifact is a miss.
    let result = rig.run()?;
    assert_eq!(result.passed().status("o"), "executed");
    assert_eq!(result.artifacts, rig.oracle()?);

    let mut blind = valid.clone();
    blind["reads"] = serde_json::json!({});
    fs::write(&path, serde_json::to_vec(&blind)?)?;
    rig.edit("pkg/a", "AAAA")?;
    let result = rig.run()?;
    assert_eq!(result.passed().status("o"), "hit");
    assert_ne!(result.artifacts, rig.oracle()?);
    assert_eq!(rig.count("o"), 2);
    Ok(())
}

#[test]
fn an_observed_hit_still_verifies_the_object_it_names() -> Result<()> {
    let rig = observing("reads=pkg/a", "")?;
    rig.expect(&["down", "o"])?;
    let file = rig
        .path("state/objects")
        .join(rig.key("state", "o")?)
        .join("outputs/out");
    overwrite(&file, b"corrupt")?;
    rig.edit("pkg/b", "BBBB")?;
    rig.run()?.rejected("digest mismatch");
    assert_eq!((rig.count("o"), rig.count("down")), (1, 1));
    Ok(())
}

// ------------------------------------------------------ corrupt cache entries

/// Replace a read-only cached file's bytes, restoring its mode so that only the
/// content digest can notice.
fn overwrite(file: &Path, data: &[u8]) -> Result<()> {
    let mode = file.metadata()?.permissions().mode();
    fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
    fs::write(file, data)?;
    fs::set_permissions(file, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn damage(entry: &Path, kind: &str) -> Result<()> {
    let file = entry.join("outputs/out");
    let outputs = entry.join("outputs");
    let digest = entry.join("digest");
    let data = || fs::read(&file);
    match kind {
        "flip" => {
            let mut bytes = data()?;
            bytes[0] ^= 1;
            overwrite(&file, &bytes)?;
        }
        "truncate" => overwrite(&file, &data()?[..10])?,
        "same size" => overwrite(&file, &vec![b'x'; data()?.len()])?,
        "new inode" => {
            fs::remove_file(&file)?;
            fs::write(&file, "replacement")?;
        }
        "executable" => fs::set_permissions(&file, fs::Permissions::from_mode(0o500))?,
        "writable link" => fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?,
        "delete file" => fs::remove_file(&file)?,
        "extra file" => fs::write(outputs.join("extra"), "x")?,
        "rename file" => fs::rename(&file, outputs.join("renamed"))?,
        "symlink file" => {
            let copy = entry.join("copy");
            fs::write(&copy, data()?)?;
            fs::remove_file(&file)?;
            symlink(copy, &file)?;
        }
        "delete digest" => fs::remove_file(&digest)?,
        "malformed digest" => fs::write(&digest, "not a digest")?,
        "other digest" => fs::write(&digest, "0".repeat(64))?,
        "uppercase digest" => {
            let text = fs::read_to_string(&digest)?.to_uppercase();
            fs::write(&digest, text)?;
        }
        "symlink digest" => {
            fs::rename(&digest, entry.join("record"))?;
            symlink("record", &digest)?;
        }
        "delete outputs" => fs::remove_dir_all(&outputs)?,
        "symlink outputs" => {
            fs::rename(&outputs, entry.join("moved"))?;
            symlink("moved", &outputs)?;
        }
        "outputs is file" => {
            fs::remove_dir_all(&outputs)?;
            fs::write(&outputs, "x")?;
        }
        "empty entry" => {
            fs::remove_dir_all(entry)?;
            fs::create_dir(entry)?;
        }
        "entry is file" => {
            fs::remove_dir_all(entry)?;
            fs::write(entry, "x")?;
        }
        "symlink entry" => {
            let moved = entry.with_extension("moved");
            fs::rename(entry, &moved)?;
            symlink(moved, entry)?;
        }
        other => anyhow::bail!("unknown damage {other}"),
    }
    Ok(())
}

fn chain() -> Result<Rig> {
    let rig = Rig::new()?;
    rig.write("in", "payload")?;
    rig.pipeline(&(job("up", "", &["in"], "") + &job("down", "", &[], "needs=['up']")))?;
    Ok(rig)
}

/// Damage the upstream entry and remove the downstream one, so that accepting
/// the damaged bytes would visibly send them to a new guest.
fn corrupt_local(kinds: &[&str]) -> Result<()> {
    let rig = chain()?;
    let states: [&'static str; 8] = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"];
    assert!(kinds.len() <= states.len());
    for (kind, state) in kinds.iter().zip(states) {
        let opts = Opts::state(state);
        rig.run_with(&opts)?.passed();
        let up = rig.path(state).join("objects").join(rig.key(state, "up")?);
        let down = rig
            .path(state)
            .join("objects")
            .join(rig.key(state, "down")?);
        damage(&up, kind)?;
        fs::remove_dir_all(down)?;
        let calls = rig.calls().len();
        let result = rig.run_with(&opts)?;
        assert!(!result.ok, "{kind}: {}", result.report);
        assert!(!result.stderr.contains("panicked"), "{kind}");
        assert!(
            result.stderr.contains("job up"),
            "{kind}: {}",
            result.stderr
        );
        assert!(result.jobs_with("hit").is_empty(), "{kind}");
        assert!(result.artifacts.is_empty(), "{kind}");
        assert_eq!(rig.calls().len(), calls, "{kind}");
    }
    Ok(())
}

// Several results are ready at once, so the scheduler verifies them on
// more than one thread before it looks any of them up.
fn wide() -> Result<Rig> {
    let rig = Rig::new()?;
    let mut text = String::new();
    for i in 0..6 {
        rig.write(&format!("in{i}"), format!("payload {i}"))?;
        text += &job(&format!("w{i}"), "", &[&format!("in{i}")], "");
    }
    text += &job("join", "", &[], "needs=['w0','w1','w2','w3','w4','w5']");
    rig.pipeline(&text)?;
    Ok(rig)
}

#[test]
fn one_corrupt_result_among_many_ready_ones_fails_closed() -> Result<()> {
    let kinds = [
        "flip",
        "same size",
        "truncate",
        "delete digest",
        "other digest",
        "delete file",
        "extra file",
        "symlink outputs",
    ];
    let rig = wide()?;
    for (n, kind) in kinds.into_iter().enumerate() {
        let state = format!("wide{n}");
        let opts = Opts::state(&state).arg("--jobs", "4");
        rig.run_with(&opts)?.passed();
        rig.expect_with(&opts, &[])?;
        let entry = rig.path(&state).join("objects");
        damage(&entry.join(rig.key(&state, "w3")?), kind)?;
        let calls = rig.calls().len();
        let result = rig.run_with(&opts)?;
        assert!(!result.ok, "{kind}: {}", result.report);
        assert!(!result.stderr.contains("panicked"), "{kind}");
        assert!(
            result.stderr.contains("job w3"),
            "{kind}: {}",
            result.stderr
        );
        assert!(result.artifacts.is_empty(), "{kind}");
        assert_eq!(rig.calls().len(), calls, "{kind}");
    }
    Ok(())
}

#[test]
fn one_missing_result_among_many_ready_ones_runs_only_that_job() -> Result<()> {
    let rig = wide()?;
    let opts = Opts::default().arg("--jobs", "4");
    rig.run_with(&opts)?.passed();
    fs::remove_dir_all(rig.path("state/objects").join(rig.key("state", "w3")?))?;
    // Its rebuilt artifact is identical, so the dependant still hits.
    rig.expect_with(&opts, &["w3"])?;
    rig.expect_with(&opts, &[])?;
    Ok(())
}

#[test]
fn corrupt_cached_file_contents_fail_closed() -> Result<()> {
    corrupt_local(&[
        "flip",
        "truncate",
        "same size",
        "new inode",
        "executable",
        "writable link",
        "symlink file",
    ])
}

#[test]
fn corrupt_cache_records_fail_closed() -> Result<()> {
    corrupt_local(&[
        "delete digest",
        "malformed digest",
        "other digest",
        "uppercase digest",
        "symlink digest",
    ])
}

#[test]
fn corrupt_cache_layout_fails_closed() -> Result<()> {
    corrupt_local(&[
        "delete file",
        "extra file",
        "rename file",
        "delete outputs",
        "symlink outputs",
        "outputs is file",
        "empty entry",
        "entry is file",
    ])?;
    corrupt_local(&["symlink entry"])
}

#[test]
fn stray_staging_directories_are_never_read_as_entries() -> Result<()> {
    let rig = chain()?;
    let key = rig.key("state", "up")?;
    for prefix in [".publish-stray", ".transfer-stray"] {
        let stray = rig.path("state/objects").join(prefix);
        fs::create_dir_all(stray.join("outputs"))?;
        fs::write(stray.join("outputs/out"), "partial")?;
        fs::write(stray.join("digest"), "0".repeat(64))?;
    }
    rig.expect(&["down", "up"])?;
    rig.expect(&[])?;
    // Losing the real entry while the strays remain is an ordinary miss.
    fs::remove_dir_all(rig.path("state/objects").join(key))?;
    rig.expect(&["up"])?;
    Ok(())
}

#[test]
fn a_corrupt_shared_entry_is_never_imported() -> Result<()> {
    let rig = chain()?;
    let states: [&'static str; 8] = ["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let shares = ["h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7"];
    let kinds = [
        "flip",
        "truncate",
        "extra file",
        "delete digest",
        "other digest",
        "delete outputs",
        "symlink outputs",
        "empty entry",
    ];
    for ((kind, state), share) in kinds.iter().zip(states).zip(shares) {
        fs::create_dir(rig.path(share))?;
        let producer = Opts::state(state).arg("--shared-cache", rig.path(share));
        rig.run_with(&producer)?.passed();
        let key = rig.key(state, "up")?;
        damage(&rig.path(share).join("objects").join(&key), kind)?;
        let calls = rig.calls().len();
        let opts = Opts::default()
            .arg("--shared-cache", rig.path(share))
            .arg("--jobs", "1");
        // Each import needs an empty local state.
        let _ = fs::remove_dir_all(rig.path("state"));
        let result = rig.run_with(&opts)?;
        assert!(!result.ok, "{kind}: {}", result.report);
        assert!(!result.stderr.contains("panicked"), "{kind}");
        assert!(
            result.stderr.contains("job up"),
            "{kind}: {}",
            result.stderr
        );
        assert!(result.artifacts.is_empty(), "{kind}");
        assert_eq!(rig.calls().len(), calls, "{kind}");
        assert!(!rig.path("state/objects").join(&key).exists(), "{kind}");
    }
    Ok(())
}

#[test]
fn a_corrupt_content_blob_blocks_publication() -> Result<()> {
    let rig = Rig::new()?;
    rig.pipeline(&job("one", "const=same", &[], ""))?;
    rig.expect(&["one"])?;
    let bucket = fs::read_dir(rig.path("state/blobs"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    let bucket = bucket
        .iter()
        .find(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .context("bucket")?;
    let blob = fs::read_dir(bucket)?.next().context("blob")??.path();
    // A new inode leaves the first object intact but poisons the shared name.
    fs::remove_file(&blob)?;
    fs::write(&blob, "evil")?;
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o400))?;
    rig.expect(&[])?;
    rig.pipeline(&job("two", "const=same", &[], ""))?;
    for _ in 0..2 {
        rig.run()?.rejected("corrupt cache blob");
    }
    assert_eq!(rig.count("two"), 2);
    assert_eq!(rig.entries("state"), 1);
    Ok(())
}

/// Entries are addressed by recipe and verified against their own digest only.
#[test]
fn a_self_consistent_entry_moved_under_another_key_is_trusted() -> Result<()> {
    let rig = chain()?;
    rig.run()?.passed();
    let up = rig.path("state/objects").join(rig.key("state", "up")?);
    let down = rig.path("state/objects").join(rig.key("state", "down")?);
    fs::remove_dir_all(&down)?;
    fs::create_dir_all(down.join("outputs"))?;
    fs::copy(up.join("outputs/out"), down.join("outputs/out"))?;
    fs::set_permissions(down.join("outputs/out"), fs::Permissions::from_mode(0o644))?;
    fs::copy(up.join("digest"), down.join("digest"))?;
    let result = rig.run()?;
    assert_eq!(result.passed().status("down"), "hit");
    assert_eq!(result.artifact("down"), result.artifact("up"));
    Ok(())
}

// ------------------------------------------------------------------- failures

#[test]
fn disconnects_before_submission_retry_and_run_the_job_once() -> Result<()> {
    let rig = chain()?;
    fs::write(rig.path("vm/disconnect"), "2")?;
    rig.expect(&["down", "up"])?;
    assert_eq!(rig.launches(), 4);
    assert_eq!(rig.calls().len(), 2);
    Ok(())
}

#[test]
fn failures_after_submission_are_not_retried_or_cached() -> Result<()> {
    for flag in ["drop.up", "noout.up", "truncate.up", "unsafe.up"] {
        let rig = chain()?;
        rig.flag(flag, "")?;
        let result = rig.run()?;
        assert!(!result.ok, "{flag}");
        assert!(!result.stderr.contains("panicked"), "{flag}");
        assert_eq!(result.status("up"), "failed", "{flag}");
        assert_eq!(result.status("down"), "skipped", "{flag}");
        assert_eq!(rig.launches(), 1, "{flag} was retried");
        assert_eq!(rig.entries("state"), 0, "{flag}");
        rig.unflag(flag)?;
        rig.expect(&["down", "up"])?;
    }
    Ok(())
}

#[test]
fn a_timeout_is_not_cached() -> Result<()> {
    let rig = Rig::new()?;
    rig.pipeline(&job("slow", "", &[], "timeout_secs=1"))?;
    rig.flag("hold.slow", "")?;
    let result = rig.run()?;
    assert!(!result.ok);
    assert_eq!(result.status("slow"), "failed");
    assert_eq!(rig.entries("state"), 0);
    rig.unflag("hold.slow")?;
    rig.expect(&["slow"])?;
    Ok(())
}

#[test]
fn failed_jobs_rerun_and_only_the_eventual_pass_is_cached() -> Result<()> {
    let rig = chain()?;
    rig.flag("fail.up", "")?;
    for n in 1..=2 {
        let result = rig.run()?;
        result.rejected("guest exited with 3");
        assert_eq!(result.status("up"), "failed");
        assert_eq!(result.status("down"), "skipped");
        assert_eq!(result.report["passed"], false);
        assert_eq!((rig.count("up"), rig.count("down")), (n, 0));
        assert_eq!(rig.entries("state"), 0);
    }
    rig.unflag("fail.up")?;
    rig.flag("once.up", "")?;
    rig.run()?.rejected("guest exited with 4");
    rig.expect(&["down", "up"])?;
    rig.expect(&[])?;
    assert_eq!((rig.count("up"), rig.count("down")), (4, 1));
    // A failing downstream keeps the upstream pass and nothing of its own.
    rig.edit("in", "changed")?;
    rig.flag("fail.down", "")?;
    rig.run()?.rejected("guest exited with 3");
    rig.unflag("fail.down")?;
    rig.expect(&["down"])?;
    Ok(())
}

#[test]
fn partial_outputs_of_a_failed_job_never_reach_a_later_result() -> Result<()> {
    let rig = chain()?;
    rig.flag("fail.up", "")?;
    let opts = Opts {
        env: vec![("ZIPCI_LIVE", "1"), ("ZIPCI_FAILED_OUTPUTS", "1")],
        ..Opts::default()
    };
    rig.run_with(&opts)?.rejected("guest exited with 3");
    assert!(rig.path("vm/partial").exists(), "guest sent no diagnostics");
    assert_eq!(rig.entries("state"), 0);
    rig.unflag("fail.up")?;
    let result = rig.expect(&["down", "up"])?;
    assert_ne!(result.artifact("up"), b"PARTIAL");
    Ok(())
}

// ------------------------------------------- uncached prerequisites and graphs

fn uncached_upstream(upstream: &str) -> Result<Rig> {
    let rig = Rig::new()?;
    rig.write("in", "data")?;
    rig.write("unrelated", "data")?;
    rig.pipeline(
        &(job("up", upstream, &["in"], "").replace("cache=true", "cache=false")
            + &job("down", "", &[], "needs=['up']")
            + &job("extra", "", &["unrelated"], "")),
    )?;
    Ok(rig)
}

#[test]
fn a_cached_dependant_follows_the_actual_output_of_an_uncached_job() -> Result<()> {
    let rig = uncached_upstream("salt")?;
    rig.flag("salt.up", "first")?;
    let first = rig.expect(&["down", "extra", "up"])?;
    rig.expect(&["up"])?;
    rig.flag("salt.up", "second")?;
    let second = rig.expect(&["down", "up"])?;
    assert_ne!(first.artifact("down"), second.artifact("down"));
    let calls = rig.calls();
    let down = calls.iter().rev().find(|c| c["id"] == "down").unwrap();
    assert_eq!(down["deps"]["deps/up/out"], sha(second.artifact("up")));
    rig.flag("salt.up", "first")?;
    assert_eq!(rig.expect(&["up"])?.artifacts, first.artifacts);
    Ok(())
}

#[test]
fn a_nondeterministic_uncached_job_reexecutes_its_dependant() -> Result<()> {
    let rig = uncached_upstream("nondet")?;
    let mut seen = BTreeSet::new();
    for _ in 0..3 {
        let result = rig.run()?;
        assert_eq!(result.passed().status("down"), "executed");
        let calls = rig.calls();
        let down = calls.iter().rev().find(|c| c["id"] == "down").unwrap();
        assert_eq!(down["deps"]["deps/up/out"], sha(result.artifact("up")));
        assert!(seen.insert(result.artifacts["down/out"].clone()));
    }
    Ok(())
}

#[test]
fn a_target_runs_its_closure_and_matches_a_cold_run() -> Result<()> {
    let rig = uncached_upstream("")?;
    let target = Opts::default().arg("--target", "down");
    let result = rig.expect_with(&target, &["down", "up"])?;
    assert_eq!(result.report["jobs"].as_object().unwrap().len(), 2);
    assert_eq!(rig.count("extra"), 0);
    rig.expect(&["extra", "up"])?;
    rig.edit("in", "edit")?;
    rig.expect_with(&target, &["down", "up"])?;
    rig.expect(&["up"])?;
    Ok(())
}

#[test]
fn upstream_bytes_reach_dependants_and_identical_bytes_cut_off_early() -> Result<()> {
    let rig = Rig::new()?;
    rig.write("x", "# v1\nvalue\n")?;
    rig.pipeline(
        &(job("up", "comments cat=src/x", &["x"], "") + &job("down", "", &[], "needs=['up']")),
    )?;
    rig.expect(&["down", "up"])?;
    rig.edit("x", "# only a comment changed\nvalue\n")?;
    rig.expect(&["up"])?;
    rig.edit("x", "# v2\nVALUE\n")?;
    rig.expect(&["down", "up"])?;
    let calls = rig.calls();
    let down = calls.iter().rev().find(|c| c["id"] == "down").unwrap();
    assert_eq!(down["deps"]["deps/up/out"], sha(b"VALUE\n"));
    Ok(())
}

#[test]
fn an_executable_bit_change_in_an_artifact_reexecutes_dependants() -> Result<()> {
    let rig = Rig::new()?;
    rig.write("flag", "f")?;
    rig.pipeline(
        &(job("up", "const=tool mode=src/flag", &["flag"], "")
            + &job("down", "", &[], "needs=['up']")),
    )?;
    assert!(!rig.expect(&["down", "up"])?.artifacts["up/out"].1);
    rig.git(&["update-index", "--chmod=+x", "flag"])?;
    rig.commit_index()?;
    let result = rig.expect(&["down", "up"])?;
    assert!(result.artifacts["up/out"].1);
    assert_eq!(result.artifact("up"), b"tool");
    Ok(())
}

#[test]
fn a_diamond_reexecutes_exactly_the_changed_paths() -> Result<()> {
    let rig = Rig::new()?;
    for name in ["a", "b", "c"] {
        rig.write(name, name)?;
    }
    rig.pipeline(
        &(job("a", "", &["a"], "")
            + &job("b", "", &["b"], "needs=['a']")
            + &job("c", "cat=src/c comments", &["c"], "needs=['a']")
            + &job("d", "", &[], "needs=['b','c']")),
    )?;
    rig.expect(&["a", "b", "c", "d"])?;
    rig.edit("b", "B")?;
    rig.expect(&["b", "d"])?;
    rig.edit("c", "#c\nc")?;
    rig.expect(&["c"])?;
    rig.edit("c", "C")?;
    rig.expect(&["c", "d"])?;
    rig.edit("a", "A")?;
    // c copies its own input, so only the branch that hashes a changes d.
    rig.expect(&["a", "b", "c", "d"])?;
    Ok(())
}

#[test]
fn two_upstreams_exchanging_bytes_reexecute_the_dependant() -> Result<()> {
    let rig = Rig::new()?;
    rig.write("x", "one")?;
    rig.write("y", "two")?;
    rig.pipeline(
        &(job("left", "cat=src/x", &["x"], "")
            + &job("right", "cat=src/y", &["y"], "")
            + &job("down", "", &[], "needs=['left','right']")),
    )?;
    let first = rig.expect(&["down", "left", "right"])?;
    rig.write("x", "two")?;
    rig.edit("y", "one")?;
    let swapped = rig.expect(&["down", "left", "right"])?;
    assert_ne!(first.artifact("down"), swapped.artifact("down"));
    Ok(())
}

// ------------------------------------------------------- randomized histories

struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// name, inputs, needs, cache, command
type Node = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    bool,
    &'static str,
);

const DAG: [Node; 8] = [
    ("a", &["p/a"], &[], true, ""),
    ("b", &["p/b"], &[], false, ""),
    ("c", &["p/c"], &["a"], true, "comments"),
    ("d", &[], &["a", "b"], true, ""),
    ("e", &["p/e", "shared"], &[], true, ""),
    ("f", &["p/c"], &["c", "e"], false, ""),
    ("g", &["p/g"], &["d", "f"], true, ""),
    ("h", &["p"], &[], true, ""),
];

type Tree = BTreeMap<String, (String, bool)>;

fn selected(path: &str, selectors: &[&str]) -> bool {
    selectors
        .iter()
        .any(|s| path == *s || path.starts_with(&format!("{s}/")))
}

fn random_history(seed: u64) -> Result<()> {
    let rig = Rig::new()?;
    let mut rng = XorShift(seed);
    let mut tree = Tree::new();
    for dir in ["a", "b", "c", "e", "g"] {
        tree.insert(format!("p/{dir}/base"), (dir.into(), false));
    }
    tree.insert("shared".into(), ("s".into(), false));
    tree.insert("unrelated".into(), ("u".into(), false));
    let pipeline: String = DAG
        .iter()
        .map(|(name, inputs, needs, cache, command)| {
            let needs = format!("needs={needs:?}");
            let text = job(name, command, inputs, &needs);
            if *cache {
                text
            } else {
                text.replace("cache=true", "cache=false")
            }
        })
        .collect();
    rig.write("zipci.toml", &pipeline)?;
    // Few distinct values make reverts, comment-only and no-op edits common.
    let values = ["", "x", "y", "#note\nx", "#other\nx", "longer value"];
    let opts = Opts::default().arg("--jobs", "8");
    let mut seen: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let (mut hits, mut executions) = (0, 0);
    for step in 0..11 {
        if step > 0 {
            let dir = ["a", "b", "c", "e", "g"][rng.below(5)];
            let paths: Vec<_> = tree.keys().cloned().collect();
            let path = paths[rng.below(paths.len())].clone();
            match rng.below(6) {
                0 | 1 => tree.get_mut(&path).unwrap().0 = values[rng.below(6)].into(),
                2 => {
                    let entry = tree.get_mut(&path).unwrap();
                    entry.1 = !entry.1;
                }
                3 => {
                    let name = format!("p/{dir}/extra{}", rng.below(2));
                    tree.insert(name, (values[rng.below(6)].into(), false));
                }
                4 => {
                    if path.contains("/extra") {
                        tree.remove(&path);
                    }
                }
                _ => tree.get_mut("unrelated").unwrap().0 = step.to_string(),
            }
        }
        let _ = fs::remove_dir_all(rig.path("repo/p"));
        for (path, (data, executable)) in &tree {
            rig.write(path, data)?;
            let mode = if *executable { 0o755 } else { 0o644 };
            fs::set_permissions(
                rig.path("repo").join(path),
                fs::Permissions::from_mode(mode),
            )?;
        }
        rig.commit()?;

        let result = rig.run_with(&opts)?;
        result.passed();
        assert_eq!(result.artifacts, rig.oracle_with(&opts)?, "step {step}");
        // The fingerprint is everything that can legitimately affect a job.
        let mut prints = BTreeMap::<&str, String>::new();
        for (name, inputs, needs, cache, _) in DAG {
            let own: Vec<_> = tree.iter().filter(|(p, _)| selected(p, inputs)).collect();
            let upstream: Vec<_> = needs.iter().map(|n| &prints[n]).collect();
            let print = sha(format!("{own:?}{upstream:?}").as_bytes());
            let new = seen.entry(name).or_default().insert(print.clone());
            prints.insert(name, print);
            match result.status(name) {
                "executed" => {
                    assert!(!cache || new, "step {step}: {name} re-executed unchanged");
                    executions += 1;
                }
                "hit" => {
                    assert!(cache, "step {step}: uncached {name} hit");
                    hits += 1;
                }
                other => panic!("step {step}: {name} is {other:?}"),
            }
        }
    }
    assert!(hits > 8 && executions > 30, "{hits} {executions}");
    Ok(())
}

// Ten edits per seed, run as separate tests so they overlap.
#[test]
fn random_history_one_matches_cold_runs() -> Result<()> {
    random_history(0x5eed_1234_abcd_ef01)
}

#[test]
fn random_history_two_matches_cold_runs() -> Result<()> {
    random_history(0x9e37_79b9_7f4a_7c15)
}

#[test]
fn random_history_three_matches_cold_runs() -> Result<()> {
    random_history(0x0123_4567_89ab_cdef)
}

#[test]
fn random_history_four_matches_cold_runs() -> Result<()> {
    random_history(0xd1b5_4a32_d192_ed03)
}
