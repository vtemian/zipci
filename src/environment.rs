//! Describe toolchains using data only. Project files and shell snippets are
//! never executable on the host. Lockfile transfer requires explicit consent.
use crate::{Blob, Pipeline, Repository, remote};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

const LIMIT: usize = 8 << 20;
const TOOLS: &[&str] = &["python", "node", "go", "rust", "postgres", "redis", "uv"];
const HELP: &str = "zipci server environment --tools python,node@22,redis [--dry-run] [--json]
Build or reuse a protected Firecracker snapshot after zipci server setup.
Tools: python, node, go, rust, postgres, redis, uv. For the SSH API use --stdin --json.
Creating an environment requires Ubuntu x86-64 and root or the packaged CLI
with noninteractive sudo. Reusing an existing snapshot needs no sudo.";

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub tools: BTreeSet<String>,
    #[serde(default)]
    versions: BTreeMap<String, String>,
    #[serde(default)]
    locks: BTreeMap<String, String>,
}

pub(crate) fn validate(versions: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in versions {
        ensure!(TOOLS.contains(&name.as_str()), "unknown environment tool");
        ensure!(
            value.is_empty()
                || (value.split('.').count() <= 3
                    && value.split('.').all(
                        |s| (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
                    )),
            "expected numeric environment version"
        );
    }
    Ok(())
}

fn lock_tool(name: &str) -> Option<&'static str> {
    match name {
        "package-lock.json" => Some("node"),
        "go.sum" => Some("go"),
        "Cargo.lock" => Some("rust"),
        x if x.starts_with("requirements") && x.ends_with(".txt") => Some("python"),
        _ => None,
    }
}

fn read_blob(repo: &Repository, b: &Blob, limit: u64) -> Result<String> {
    ensure!(
        b.kind == "file" && !b.entry.executable && b.entry.size <= limit,
        "expected a small, regular non-executable manifest in the commit"
    );
    let output = repo.git().args(["cat-file", "blob", &b.oid]).output()?;
    ensure!(
        output.status.success() && output.stdout.len() as u64 == b.entry.size,
        "failed to read the committed manifest"
    );
    String::from_utf8(output.stdout).context("expected a UTF-8 manifest")
}

pub(crate) fn tool(exe: &str) -> Option<&str> {
    Some(match exe {
        "python" | "python3" | "pip" | "pip3" | "pytest" | "ruff" => "python",
        "node" | "npm" | "npx" | "yarn" | "pnpm" => "node",
        "cargo" | "rustc" => "rust",
        "psql" | "pg_isready" => "postgres",
        "redis-cli" | "redis-server" => "redis",
        "uv" | "go" => exe,
        _ => return None,
    })
}

pub(crate) fn detect(
    repo: &Repository,
    pipeline: &Pipeline,
    required: &BTreeSet<String>,
    dependencies: bool,
    use_pins: bool,
) -> Result<Request> {
    let mut req = Request::default();
    for (tool, v) in &pipeline.environment {
        req.add(tool, v)?;
    }
    for exe in required {
        if let Some(t) = tool(exe) {
            req.add(t, "")?;
        }
    }
    let mut remaining = LIMIT as u64;
    for blob in &repo.tree {
        let path = blob.entry.path.as_str();
        let name = path.rsplit('/').next().unwrap();
        if path
            .split('/')
            .any(|p| matches!(p, "node_modules" | "vendor" | ".venv" | "target" | ".git"))
        {
            continue;
        }
        if let Some(tool) = lock_tool(name) {
            req.add(tool, "")?;
            if dependencies {
                ensure!(req.locks.len() < 64, "at most 64 public lockfiles");
                let contents = read_blob(repo, blob, remaining)?;
                remaining -= blob.entry.size;
                req.locks.insert(path.to_owned(), contents);
            }
            continue;
        }
        let tool = match name {
            "pyproject.toml" | "setup.py" | ".python-version" | "Pipfile" => "python",
            "uv.lock" => "uv",
            "package.json" | ".node-version" | ".nvmrc" | "pnpm-lock.yaml" | "yarn.lock" => "node",
            "Cargo.toml" | "rust-toolchain.toml" => "rust",
            "go.mod" | "go.work" => "go",
            _ => continue,
        };
        req.add(tool, "")?;
        if use_pins
            && matches!(path, ".python-version" | ".node-version" | ".nvmrc")
            && blob.kind == "file"
            && !blob.entry.executable
            && blob.entry.size <= 32
        {
            let pin = read_blob(repo, blob, 32)?;
            let pin = pin.trim().trim_start_matches('v');
            if !pin.is_empty() && pin.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                req.add(tool, pin)?;
            }
        }
    }
    if dependencies {
        ensure!(
            !req.locks.is_empty(),
            "no supported public lockfiles in HEAD"
        );
        req.check()?;
    }
    Ok(req)
}

impl Request {
    fn add(&mut self, name: &str, version: &str) -> Result<()> {
        self.tools.insert(name.to_owned());
        if name == "uv" {
            self.tools.insert("python".to_owned());
        }
        if version.is_empty() {
            return Ok(());
        }
        if let Some(old) = self.versions.get(name) {
            if old == version || old.starts_with(&format!("{version}.")) {
                return Ok(());
            }
            ensure!(
                version.starts_with(&format!("{old}.")),
                "conflicting {name} versions for one guest"
            );
        }
        self.versions.insert(name.to_owned(), version.to_owned());
        validate(&self.versions)
    }

    pub fn resolved(&self) -> Result<BTreeMap<String, String>> {
        // The first entry is the default. tests/test_runtime.py compares the
        // complete catalog with the worker's pinned downloads and APT recipes.
        let catalog: BTreeMap<&str, Vec<&str>> =
            serde_json::from_str(include_str!("../scripts/runtimes.json"))?;
        let mut selected = BTreeMap::new();
        for name in &self.tools {
            let choices = catalog.get(name.as_str()).context("unsupported runtime")?;
            let version = if let Some(requested) = self.versions.get(name) {
                let prefix = format!("{requested}.");
                let mut matches = choices
                    .iter()
                    .copied()
                    .filter(|v| v == requested || v.starts_with(&prefix));
                let first = matches.next();
                ensure!(
                    first.is_some() && matches.next().is_none(),
                    "unsupported or ambiguous {name} version, available versions are {}",
                    choices.join(", ")
                );
                first.unwrap()
            } else {
                choices[0]
            };
            selected.insert(name.clone(), version.to_owned());
        }
        Ok(selected)
    }

    fn check(&self) -> Result<()> {
        ensure!(
            !self.tools.is_empty() && self.tools.iter().all(|t| TOOLS.contains(&t.as_str())),
            "unsupported or empty environment"
        );
        validate(&self.versions)?;
        self.resolved()?;
        ensure!(
            self.versions
                .iter()
                .all(|(k, v)| self.tools.contains(k) && !v.is_empty()),
            "unexpected tool version"
        );
        ensure!(self.locks.len() <= 64, "at most 64 public lockfiles");
        for key in self.locks.keys() {
            ensure!(
                key.len() <= 512
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_@./+-".contains(&b))
                    && !key.split('/').any(|p| matches!(p, "" | "." | ".."))
                    && lock_tool(key.rsplit('/').next().unwrap())
                        .is_some_and(|t| self.tools.contains(t)),
                "invalid lockfile path or missing runtime"
            );
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= LIMIT,
            "environment request exceeds 8 MiB"
        );
        Ok(())
    }

    pub fn preview(&self, auto: bool) -> Value {
        let locks: BTreeMap<_, _> = self
            .locks
            .iter()
            .map(|(name, data)| (name, format!("{:x}", Sha256::digest(data))))
            .collect();
        json!({"automatic":auto,"tools":self.tools,"versions":self.versions,"lock_sha256":locks})
    }

    pub fn provision(&self, host: &str, program: &str) -> Result<Worker> {
        self.check()?;
        let mut ssh = remote::ssh_command(host, program);
        let version = exchange(ssh.arg("--version"), &[])?;
        ensure!(
            version == concat!("zipci ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
            "install the same ZipCI version on both sides before provisioning"
        );
        let mut remote = remote::ssh_command(host, program);
        let response = invoke(
            remote.args(["server", "environment", "--stdin", "--json"]),
            self,
        )?;
        self.worker(response)
    }

    fn worker(&self, response: Value) -> Result<Worker> {
        let reply: Worker =
            serde_json::from_value(response).context("invalid environment response")?;
        let valid_hash = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        ensure!(
            valid_hash(&reply.key)
                && valid_hash(&reply.profile_id)
                && reply.profile
                    == format!("/srv/zipci/environments/{}/bundle/profile.toml", reply.key),
            "unexpected environment identity or path"
        );
        ensure!(
            self.resolved()? == reply.versions,
            "worker did not provide the requested tools and versions"
        );
        Ok(reply)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Worker {
    pub profile: String,
    pub profile_id: String,
    key: String,
    created: bool,
    versions: BTreeMap<String, String>,
}

impl Worker {
    pub fn connection(&self, host: &str, program: &str) -> String {
        let hash = Sha256::digest(format!(
            "{host}\0{program}\0{}\0{}",
            self.key, self.profile_id
        ));
        format!("env-{:.24}", format!("{hash:x}"))
    }
}

// Drain output while writing a bounded request, including when a peer rejects
// the request before reading stdin. Never echo arbitrary worker output.
fn exchange(command: &mut Command, body: &[u8]) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting environment helper")?;
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap().take(65537);
    let mut bytes = Vec::new();
    let (status, written) = std::thread::scope(|s| -> Result<_> {
        let handle = s.spawn(move || input.write_all(body));
        let result = output.read_to_end(&mut bytes);
        if result.is_err() || bytes.len() > 65536 {
            let _ = child.kill();
        }
        let status = child.wait()?;
        result?;
        Ok((status, handle.join().unwrap()))
    })?;
    ensure!(bytes.len() <= 65536, "worker reply too large");
    if !status.success() {
        let data = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
        let reason = data["error"]
            .as_str()
            .filter(|s| s.len() <= 256 && !s.chars().any(char::is_control))
            .unwrap_or(
                "verify worker setup and noninteractive sudo, or select a reviewed --profile",
            );
        bail!("environment preparation failed: {reason}");
    }
    written?;
    Ok(bytes)
}

fn invoke(command: &mut Command, req: &Request) -> Result<Value> {
    let bytes = exchange(command, &serde_json::to_vec(req)?)?;
    let response: Value = serde_json::from_slice(&bytes).context("expected environment JSON")?;
    ensure!(response["ok"] == true, "environment build failed");
    Ok(response)
}

fn build(req: &Request) -> Result<Value> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "requires an Ubuntu x86-64 KVM worker"
    );
    let exe = env::current_exe()?;
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/")
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .args(["-I", "-c", include_str!("../scripts/runtime.py")])
        .arg(&exe)
        .args([
            include_str!("../scripts/snapshot.py"),
            include_str!("../scripts/provision.py"),
        ]);
    // SAFETY: geteuid has no arguments.
    if unsafe { libc::geteuid() } != 0 {
        let lookup = invoke(cmd.arg("--lookup"), req)?;
        match lookup["found"].as_bool() {
            Some(true) => return Ok(lookup),
            Some(false) => (),
            None => bail!("invalid worker lookup response"),
        }
        ensure!(
            exe == Path::new("/usr/bin/zipci"),
            "use the Ubuntu package for automatic sudo"
        );
        return invoke(
            Command::new("/usr/bin/sudo").args([
                "-n",
                "--",
                "/usr/bin/zipci",
                "server",
                "environment",
                "--stdin",
                "--json",
            ]),
            req,
        );
    }
    if let Some(uid) = env::var_os("SUDO_UID") {
        cmd.env("SUDO_UID", uid);
    }
    invoke(&mut cmd, req)
}

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!("{HELP}");
        return Ok(());
    }
    let structured = args.iter().any(|a| a == "--json");
    let result = (|| -> Result<Value> {
        let mut words = args.iter().map(String::as_str);
        let mut seen = BTreeSet::new();
        let mut tools = None;
        while let Some(flag) = words.next() {
            ensure!(seen.insert(flag), "duplicate environment option");
            match flag {
                "--tools" => tools = Some(words.next().context("missing tools")?),
                "--stdin" | "--dry-run" | "--json" => (),
                _ => bail!("unexpected option, see zipci server environment --help"),
            }
        }
        let req = if seen.contains("--stdin") {
            ensure!(tools.is_none(), "choose either --tools or --stdin");
            let mut buf = Vec::new();
            io::stdin().take(LIMIT as u64 + 1).read_to_end(&mut buf)?;
            ensure!(buf.len() <= LIMIT, "request exceeds 8 MiB");
            serde_json::from_slice::<Request>(&buf)
                .map_err(|_| anyhow::anyhow!("invalid environment request"))?
        } else {
            let mut req = Request::default();
            for item in tools.context("expected --tools or --stdin")?.split(',') {
                let (tool, version) = item.split_once('@').unwrap_or((item, ""));
                ensure!(!item.ends_with('@'), "missing tool version");
                req.add(tool, version)?;
            }
            req
        };
        req.check()?;
        if seen.contains("--dry-run") {
            return Ok(
                json!({"ok":true,"dry_run":true,"environment":req.preview(true),"resolved":req.resolved()?}),
            );
        }
        build(&req)
    })();
    match result {
        Ok(v) => {
            if structured || v["dry_run"] == true {
                println!("{v}");
            } else {
                println!(
                    "{} {}",
                    if v["created"] == true {
                        "Created"
                    } else {
                        "Reused"
                    },
                    v["profile"].as_str().context("missing environment path")?
                );
            }
            Ok(())
        }
        Err(e) => {
            if structured {
                println!("{}", json!({"ok":false,"error":format!("{e:#}")}));
            }
            Err(e)
        }
    }
}

pub(crate) struct Selection {
    pub profile: String,
    pub profiles: Option<String>,
    pub identity: Option<String>,
}

// Only the operator's command line can select a provider. The socket receives
// no repository paths, shell commands, credentials or manifest contents.
pub(crate) fn select(mode: &str, repo: &Repository, pipeline: &Pipeline) -> Result<Selection> {
    let Some(socket) = mode.strip_prefix("unix:") else {
        ensure!(
            matches!(mode, "tools" | "dependencies"),
            "expected --provision tools, dependencies or unix:/path/to/socket"
        );
        ensure!(
            pipeline.jobs.values().all(|job| job.profile.is_none()),
            "named profiles require a socket provider"
        );
        let req = local_request(repo, pipeline, mode == "dependencies")?;
        let worker = req.worker(build(&req)?)?;
        return Ok(Selection {
            profile: worker.profile,
            profiles: None,
            identity: Some(worker.profile_id),
        });
    };
    use std::{net::Shutdown, os::unix::net::UnixStream, time::Duration};
    ensure!(
        Path::new(socket).is_absolute(),
        "expected absolute provider socket"
    );
    let mut stream = UnixStream::connect(socket).context("connecting to environment provider")?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.set_read_timeout(Some(Duration::from_secs(3600)))?;
    let request = json!({"schema":1,"commit":repo.commit,"environment":pipeline.environment});
    writeln!(stream, "{request}")?;
    stream.shutdown(Shutdown::Write)?;
    let mut bytes = Vec::new();
    stream.take(8193).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8192, "oversized provider response");
    #[derive(Deserialize)]
    struct Response {
        schema: u32,
        commit: String,
        profile: String,
        profiles: Option<String>,
    }
    let response: Response = serde_json::from_slice(&bytes)
        .context("environment unavailable, check the provider log")?;
    ensure!(
        response.schema == 1
            && response.commit == repo.commit
            && Path::new(&response.profile).is_absolute()
            && response
                .profiles
                .as_ref()
                .is_none_or(|p| Path::new(p).is_absolute()),
        "invalid environment provider revision or path"
    );
    Ok(Selection {
        profile: response.profile,
        profiles: response.profiles,
        identity: None,
    })
}

fn local_request(repo: &Repository, pipeline: &Pipeline, dependencies: bool) -> Result<Request> {
    let required = crate::requirements::tools(pipeline);
    let req = detect(repo, pipeline, &required, dependencies, true)?;
    req.check()?;
    Ok(req)
}

#[test]
fn provision_detects_tools_in_commands_without_manifests() -> Result<()> {
    let repo = Repository {
        path: ".".into(),
        commit: String::new(),
        tree: Vec::new(),
        readers: Default::default(),
    };
    let pipeline = Pipeline::from_file("zipci.yml", "tasks:\n  test:\n    run: node --version\n")?;
    let request = local_request(&repo, &pipeline, false)?;
    assert_eq!(request.tools, BTreeSet::from(["node".to_owned()]));
    Ok(())
}
