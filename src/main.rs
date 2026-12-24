mod adaptive;
mod affinity;
mod agent;
mod batch_guest;
mod benchmark;
mod blob_cache;
mod cases;
mod client_api;
mod doctor;
mod environment;
mod explain;
mod fixture;
mod github;
mod history;
mod hook;
mod input_cache;
mod live;
mod merkle;
mod migration;
mod observe;
mod onboard;
mod optimize;
mod proof;
mod provision;
mod remote;
mod requirements;
mod results;
mod secrets;
mod setup_server;
mod skill;
mod source_disk;
mod store;
mod trace;
mod vm;
mod wire;
mod workers;
mod workflow;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map},
    env, fs,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use vm::{Executor, Profile};
use wire::{Entry, mix, path_ok};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pipeline {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    environment: BTreeMap<String, String>,
    jobs: BTreeMap<String, Job>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Job {
    command: String,
    profile: Option<String>,
    inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exclude_inputs: Vec<String>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    cache: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    secrets: Vec<String>,
    #[serde(default = "timeout_default")]
    timeout_secs: u64,
    #[serde(default = "one_slot")]
    slots: usize,
    #[serde(default)]
    priority: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch_group: Option<String>,
    #[serde(default)]
    auto_inputs: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    content_only: Vec<String>,
    #[serde(default)]
    bundles: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture: Option<fixture::Fixture>,
    #[serde(
        default,
        deserialize_with = "crate::cases::nonempty",
        skip_serializing_if = "Vec::is_empty"
    )]
    cases: Vec<crate::cases::Case>,
    discover: Option<crate::cases::Discover>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shards: Option<crate::cases::Shards>,
}
type Selectors<'a> = (&'a [String], &'a [String]);

impl Job {
    fn selectors(&self) -> Selectors<'_> {
        (&self.inputs, &self.exclude_inputs)
    }
}

fn one_slot() -> usize {
    1
}
fn timeout_default() -> u64 {
    600
}
fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
impl Pipeline {
    // Resolve placement before cache lookup. A job must use the same
    // snapshot even when its peers hit the cache and it runs alone.
    fn batch_profile(&mut self, name: &str) -> Result<()> {
        ensure!(name_ok(name), "invalid --batch-profile name");
        for job in self.jobs.values_mut() {
            if job.batch_group.is_some() && job.profile.is_none() {
                job.profile = Some(name.to_owned());
            }
        }
        Ok(())
    }

    fn from_file(path: &str, text: &str) -> Result<Self> {
        if path.ends_with(".yml") || path.ends_with(".yaml") {
            Self::parse(&workflow::yaml(text)?)
        } else {
            Self::parse(text)
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let p: Self = toml::from_str(text)?;
        ensure!(
            !p.jobs.is_empty() && p.jobs.len() <= 256,
            "expected 1–256 jobs"
        );
        p.validate()?;
        Ok(p)
    }
    fn validate(&self) -> Result<()> {
        environment::validate(&self.environment)?;
        let p = self;
        for (name, j) in &p.jobs {
            if let Some(profile) = &j.profile {
                ensure!(name_ok(profile), "{name}: invalid profile name");
            }
            ensure!(name_ok(name), "invalid job name {name:?}");
            if !j.secrets.is_empty() {
                secrets::validate(&j.secrets).with_context(|| format!("job {name}"))?;
                ensure!(
                    !j.cache && j.batch_group.is_none(),
                    "{name}: jobs with secrets cannot be cached or batched"
                );
            }
            ensure!((1..=64).contains(&j.slots), "{name}: expected 1–64 slots");
            ensure!(
                !j.command.is_empty() && j.command.len() <= 128 * 1024,
                "{name}: invalid command length"
            );
            ensure!(
                (1..=86400).contains(&j.timeout_secs),
                "{name}: invalid timeout"
            );
            ensure!(
                j.inputs.iter().all(|s| s == "." || path_ok(s)),
                "{name}: invalid input path"
            );
            ensure!(
                !j.auto_inputs || j.cache,
                "{name}: auto_inputs requires cache=true"
            );
            ensure!(
                j.content_only.is_empty() || j.auto_inputs,
                "{name}: content_only requires auto_inputs=true"
            );
            if let Some(group) = &j.batch_group {
                ensure!(
                    name_ok(group) && j.cache && j.slots == 1,
                    "{name}: batch_group needs a valid group name, cache=true and one slot"
                );
                ensure!(
                    !j.bundles.contains_key("batch-runner"),
                    "{name}: batch-runner is reserved"
                );
            }
            if !j.exclude_inputs.is_empty() {
                let includes: BTreeSet<_> = j.inputs.iter().collect();
                let mut seen = BTreeSet::new();
                for path in &j.exclude_inputs {
                    ensure!(
                        path_ok(path) && !includes.contains(path) && seen.insert(path),
                        "{name}: invalid, explicitly included or duplicate exclusion {path:?}"
                    );
                }
            }
            let mut reviewed = BTreeSet::new();
            for path in &j.content_only {
                ensure!(
                    (path == "." || path_ok(path)) && reviewed.insert(path),
                    "{name}: invalid or duplicate content_only path {path:?}"
                );
            }
            if let Some(contract) = &j.fixture {
                contract
                    .validate(j)
                    .with_context(|| format!("job {name}"))?;
            }
            for (file, pin) in &j.bundles {
                ensure!(
                    file != "observer"
                        && name_ok(file)
                        && pin.len() == 64
                        && pin.bytes().all(|c| c.is_ascii_hexdigit()),
                    "{name}: invalid bundle name or SHA-256"
                );
            }
            let mut needs = BTreeSet::new();
            for n in &j.needs {
                ensure!(
                    p.jobs.contains_key(n) && needs.insert(n),
                    "{name}: unknown or duplicate dependency {n:?}"
                );
            }
        }
        p.order()?;
        Ok(())
    }
    fn order(&self) -> Result<Vec<&str>> {
        let mut order = vec![];
        let mut done = BTreeSet::new();
        while done.len() != self.jobs.len() {
            let ready: Vec<_> = self
                .jobs
                .iter()
                .filter(|(n, j)| {
                    !done.contains(n.as_str()) && j.needs.iter().all(|d| done.contains(d.as_str()))
                })
                .map(|(n, _)| n.as_str())
                .collect();
            ensure!(!ready.is_empty(), "pipeline contains a dependency cycle");
            order.extend(&ready);
            done.extend(ready);
        }
        Ok(order)
    }
}

#[derive(Clone, Debug)]
struct Blob {
    entry: Entry,
    oid: String,
    kind: String,
}
struct Repository {
    path: PathBuf,
    commit: String,
    tree: Vec<Blob>,
    // Idle `git cat-file --batch` processes, each with no reply pending.
    readers: Mutex<Vec<GitBlobs>>,
}
impl Repository {
    fn git(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.env_remove("ZIPCI_SECRETS_DIR")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("-C")
            .arg(&self.path);
        cmd
    }
    fn open(path: &Path, revision: &str) -> Result<Self> {
        let mut repo = Self {
            path: path.canonicalize()?,
            commit: String::new(),
            tree: vec![],
            readers: Default::default(),
        };
        let timer = benchmark::span("git_rev_parse");
        let r = repo
            .git()
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{revision}^{{commit}}"))
            .output()?;
        ensure!(
            r.status.success(),
            "not a commit: {}",
            String::from_utf8_lossy(&r.stderr).trim()
        );
        repo.commit = String::from_utf8(r.stdout)?.trim().to_owned();
        drop(timer);
        let _timer = benchmark::span("git_ls_tree");
        let r = repo
            .git()
            .args(["ls-tree", "-r", "-z", "-l", "--full-tree", &repo.commit])
            .output()?;
        ensure!(r.status.success(), "git ls-tree failed");
        for row in r.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let row = std::str::from_utf8(row).context("tracked paths must be UTF-8")?;
            let (fields, path) = row.split_once('\t').context("malformed ls-tree record")?;
            let fields: Vec<_> = fields.split_whitespace().collect();
            ensure!(fields.len() == 4, "malformed ls-tree fields");
            let kind = if fields[0] == "100644" || fields[0] == "100755" {
                "file"
            } else {
                fields[0]
            };
            repo.tree.push(Blob {
                entry: Entry {
                    path: path.into(),
                    size: fields[3].parse().unwrap_or(0),
                    executable: fields[0] == "100755",
                },
                oid: fields[2].into(),
                kind: kind.into(),
            });
        }
        repo.tree.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
        Ok(repo)
    }
    fn config(&self) -> Result<Pipeline> {
        let mut files = self.tree.iter().filter(|b| {
            matches!(
                b.entry.path.as_str(),
                "zipci.toml" | "zipci.yaml" | "zipci.yml"
            ) && b.kind == "file"
        });
        let blob = files
            .next()
            .context("missing tracked zipci.toml or zipci.yml")?;
        ensure!(
            files.next().is_none(),
            "multiple pipelines, choose one with --pipeline"
        );
        ensure!(
            blob.entry.size <= 1024 * 1024,
            "pipeline config exceeds 1 MiB"
        );
        let o = self.git().args(["cat-file", "blob", &blob.oid]).output()?;
        ensure!(o.status.success(), "cannot read zipci.toml from commit");
        Pipeline::from_file(&blob.entry.path, std::str::from_utf8(&o.stdout)?)
    }
    fn select<'a>(&'a self, paths: &[String]) -> Result<Vec<&'a Blob>> {
        // The repository is sorted by full path once at open. Resolve each
        // literal path by binary search rather than scanning the tree for
        // every selector in a generated pipeline.
        let mut blobs = Vec::new();
        for p in paths {
            let before = blobs.len();
            if p == "." {
                blobs.extend(&self.tree);
            } else if let Ok(i) = self.tree.binary_search_by(|b| b.entry.path.cmp(p)) {
                blobs.push(&self.tree[i]);
            } else {
                let prefix = format!("{p}/");
                let i = self.tree.partition_point(|b| b.entry.path < prefix);
                blobs.extend(
                    self.tree[i..]
                        .iter()
                        .take_while(|b| b.entry.path.starts_with(&prefix)),
                );
            }
            ensure!(
                blobs.len() > before,
                "input matched no tracked files: {p:?}"
            );
        }
        for b in &blobs {
            ensure!(
                b.kind == "file" && path_ok(&b.entry.path),
                "unsupported input: {:?}",
                b.entry.path
            );
        }
        blobs.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
        blobs.dedup_by_key(|b| &b.entry.path);
        Ok(blobs)
    }

    // Resolve positive selectors first. An exclusion is one reviewed file,
    // never a directory, glob or permission to ignore a file still sent to a VM.
    fn project(&self, job: &Job) -> Result<Vec<&Blob>> {
        let mut files = self.select(&job.inputs)?;
        if !job.exclude_inputs.is_empty() {
            let omit: BTreeSet<_> = job.exclude_inputs.iter().collect();
            for path in &omit {
                ensure!(
                    files.binary_search_by(|b| b.entry.path.cmp(*path)).is_ok(),
                    "exclude_inputs must match a selected regular file: {path:?}"
                );
            }
            files.retain(|b| !omit.contains(&b.entry.path));
            ensure!(!files.is_empty(), "exclude_inputs removed every input");
        }
        Ok(files)
    }

    // Share selections only within this pipeline and immutable Git revision.
    fn selections<'r, 'p>(
        &'r self,
        pipeline: &'p Pipeline,
    ) -> Result<BTreeMap<Selectors<'p>, Inputs<'r>>> {
        let mut selected = BTreeMap::new();
        for (name, job) in &pipeline.jobs {
            let inputs = match selected.entry(job.selectors()) {
                btree_map::Entry::Vacant(slot) => slot.insert(Inputs {
                    blobs: self.project(job).with_context(|| format!("job {name}"))?,
                    root: OnceLock::new(),
                }),
                btree_map::Entry::Occupied(slot) => slot.into_mut(),
            };
            for selector in &job.content_only {
                ensure!(
                    inputs.includes(selector),
                    "job {name}: content_only path matched no selected files: {selector:?}"
                );
            }
        }
        Ok(selected)
    }
}

#[derive(Default)]
struct Inputs<'a> {
    blobs: Vec<&'a Blob>,
    root: OnceLock<String>,
}
impl Inputs<'_> {
    fn includes(&self, selector: &str) -> bool {
        if selector == "." {
            return !self.blobs.is_empty();
        }
        if self
            .blobs
            .binary_search_by(|b| b.entry.path.as_str().cmp(selector))
            .is_ok()
        {
            return true;
        }
        let prefix = format!("{selector}/");
        let i = self.blobs.partition_point(|b| b.entry.path < prefix);
        self.blobs
            .get(i)
            .is_some_and(|b| b.entry.path.starts_with(&prefix))
    }
    fn root(&self) -> &str {
        self.root.get_or_init(|| merkle::root(&self.blobs))
    }
}

#[derive(Clone)]
struct Product {
    path: PathBuf,
    digest: String,
}
fn cache_key(
    name: &str,
    j: &Job,
    profile: &str,
    observer: Option<&trace::Observer>,
    inputs: &Inputs<'_>,
    needs: &BTreeMap<String, Product>,
) -> Result<String> {
    let mut h = Sha256::new();
    for field in [
        if j.fixture.is_some() {
            b"zipci:fixture:v1".as_slice()
        } else {
            b"zipci:v2".as_slice()
        },
        name.as_bytes(),
        profile.as_bytes(),
        // Only the resolved files affect the guest. Different spellings,
        // order or overlap of input selectors must give the same result.
        &serde_json::to_vec(&(&j.command, j.timeout_secs))?,
    ] {
        mix(&mut h, field);
    }
    if let Some(contract) = &j.fixture {
        mix(&mut h, &serde_json::to_vec(contract)?);
    }
    if j.auto_inputs || !j.bundles.is_empty() {
        mix(&mut h, b"zipci:extensions:v1");
        mix(&mut h, &serde_json::to_vec(&j.bundles)?);
        if j.auto_inputs {
            mix(&mut h, observer.context("missing observer")?.id.as_bytes());
        }
        mix(&mut h, inputs.root().as_bytes());
    } else {
        // Preserve the v2 cache keys of explicitly scoped jobs.
        for b in &inputs.blobs {
            mix(&mut h, b.entry.path.as_bytes());
            mix(&mut h, b.oid.as_bytes());
            h.update([u8::from(b.entry.executable)]);
        }
    }
    for (n, v) in needs {
        mix(&mut h, n.as_bytes());
        mix(&mut h, v.digest.as_bytes());
    }
    Ok(format!("{:x}", h.finalize()))
}
#[derive(Clone)]
enum Source<'a> {
    Git(&'a Blob),
    File(PathBuf),
    Observer(&'a [u8]),
}
fn transfer_files<'a>(
    blobs: &[&'a Blob],
    needs: &BTreeMap<String, Product>,
    extra: &[(Entry, Source<'a>)],
) -> Result<Vec<(Entry, Source<'a>)>> {
    let mut files = extra.to_vec();
    for blob in blobs {
        let mut entry = blob.entry.clone();
        entry.path = format!("src/{}", entry.path);
        files.push((entry, Source::Git(blob)));
    }
    for (n, v) in needs {
        for mut entry in wire::scan_cache(&v.path)? {
            let path = v.path.join(&entry.path);
            entry.path = format!("deps/{n}/{}", entry.path);
            files.push((entry, Source::File(path)));
        }
    }
    files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    Ok(files)
}

// One `git cat-file --batch`. Git answers in request order and flushes
// after every object, so a process that has answered everything it was
// asked can serve the next job.
struct GitBlobs {
    child: process::Child,
    input: Option<process::ChildStdin>,
    output: BufReader<process::ChildStdout>,
}
impl GitBlobs {
    fn open(repo: &Repository) -> Result<Self> {
        if let Some(idle) = repo.readers.lock().unwrap().pop() {
            return Ok(idle);
        }
        let mut child = repo
            .git()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(Self {
            input: child.stdin.take(),
            output: BufReader::with_capacity(TRANSFER_BUFFER, child.stdout.take().unwrap()),
            child,
        })
    }
    fn request(&mut self, blob: &Blob) -> Result<()> {
        let input = self.input.as_mut().context("Git requests are queued")?;
        writeln!(input, "{}", blob.oid)?;
        Ok(())
    }
    // Check every header against the tree.
    fn read(&mut self, blob: &Blob, target: &mut dyn Write) -> Result<()> {
        let mut line = String::new();
        (&mut self.output).take(256).read_line(&mut line)?;
        let expected = format!("{} blob {}", blob.oid, blob.entry.size);
        ensure!(line.trim_end() == expected, "Git blob header mismatch");
        let mut remaining = blob.entry.size;
        while remaining > 0 {
            let chunk = self.output.fill_buf()?;
            ensure!(!chunk.is_empty(), "short Git blob");
            let n = chunk
                .len()
                .min(usize::try_from(remaining).unwrap_or(usize::MAX));
            target.write_all(&chunk[..n])?;
            self.output.consume(n);
            remaining -= n as u64;
        }
        let mut end = [0];
        self.output.read_exact(&mut end)?;
        ensure!(end == [b'\n'], "missing Git blob delimiter");
        Ok(())
    }
    // Keep a process only when every request was answered in full. After
    // any failure its stream position is unknown, so it is killed.
    fn release(self, repo: &Repository, answered: bool) {
        if answered && self.input.is_some() && self.output.buffer().is_empty() {
            repo.readers.lock().unwrap().push(self);
        }
    }
}
impl Drop for GitBlobs {
    fn drop(&mut self) {
        // Git may be blocked on a reply nobody will read.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const TRANSFER_BUFFER: usize = 256 * 1024;

fn transfer(
    repo: &Repository,
    selected: blob_cache::Selection<'_, '_>,
    needs: &BTreeMap<String, Product>,
    extra: &[(Entry, Source<'_>)],
    disk: Option<&source_disk::Disk>,
    s: &mut dyn Write,
) -> Result<()> {
    let files = {
        let _timer = benchmark::span("input_manifest");
        transfer_files(selected.blobs, needs, extra)?
    };
    let _timer = benchmark::span("input_send");
    let skip = source_disk::send(s, &files, disk)?;
    // A blob shared between jobs may already be in memory when its turn
    // comes, so only it is requested on demand. Queue every other blob up
    // front and let Git stream them without a round trip per file.
    let queued: Vec<&Blob> = files
        .iter()
        .zip(&skip)
        .filter_map(|((_, source), on_disk)| match source {
            Source::Git(b) if !on_disk && !selected.cache.shares(b) => Some(*b),
            _ => None,
        })
        .collect();
    let mut stream = if queued.is_empty() {
        None
    } else {
        Some(GitBlobs::open(repo)?)
    };
    let mut single = None;
    // Each small write would otherwise become its own vsock packet.
    let mut out = io::BufWriter::with_capacity(TRANSFER_BUFFER, s);
    let requests = stream.as_mut().and_then(|git| git.input.take());
    let result = thread::scope(|scope| {
        let writer = requests.map(|pipe| {
            let queued = &queued;
            scope.spawn(move || -> io::Result<process::ChildStdin> {
                let mut pipe = io::BufWriter::new(pipe);
                for blob in queued {
                    pipe.write_all(blob.oid.as_bytes())?;
                    pipe.write_all(b"\n")?;
                }
                Ok(pipe.into_inner()?)
            })
        });
        let mut sent = (|| {
            let mut buffer = vec![0; TRANSFER_BUFFER];
            for ((e, source), on_disk) in files.iter().zip(&skip) {
                if *on_disk {
                    continue;
                }
                match source {
                    Source::Observer(bytes) => out.write_all(bytes)?,
                    Source::File(path) => {
                        let mut file = File::open(path)?.take(e.size);
                        let mut total = 0;
                        loop {
                            let n = file.read(&mut buffer)?;
                            if n == 0 {
                                break;
                            }
                            out.write_all(&buffer[..n])?;
                            total += n as u64;
                        }
                        ensure!(total == e.size, "short dependency file");
                    }
                    Source::Git(b) if selected.cache.shares(b) => {
                        selected.cache.copy(b, &mut out, |target| {
                            let git = match &mut single {
                                Some(git) => git,
                                None => single.insert(GitBlobs::open(repo)?),
                            };
                            git.request(b)?;
                            git.read(b, target)
                        })?
                    }
                    Source::Git(b) => stream
                        .as_mut()
                        .context("missing Git blob stream")?
                        .read(b, &mut out)?,
                }
            }
            out.flush()?;
            Ok(())
        })();
        // A stopped reader can leave Git blocked on a full pipe, which in
        // turn blocks the request writer. Kill before joining.
        if sent.is_err() {
            if let Some(git) = &mut stream {
                let _ = git.child.kill();
            }
        }
        if let Some(writer) = writer {
            let queued = writer
                .join()
                .map_err(|_| anyhow::anyhow!("Git request writer panicked"))?;
            match queued {
                Ok(pipe) => stream.as_mut().unwrap().input = Some(pipe),
                Err(e) if sent.is_ok() => {
                    sent = Err(e).context("queueing Git blob requests");
                }
                Err(_) => {}
            }
        }
        sent
    });
    for git in [stream, single].into_iter().flatten() {
        git.release(repo, result.is_ok());
    }
    result
}
fn cache_read(p: &Path) -> Result<Option<Product>> {
    let _timer = benchmark::span("cache_verify");
    // Check for absence once. A writer may atomically publish between
    // calls, in which case the post-lock lookup observes the new result.
    match p.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => ensure!(meta?.is_dir(), "invalid cache entry: {}", p.display()),
    }
    let record = p.join("digest");
    ensure!(record.symlink_metadata()?.is_file(), "invalid cache record");
    let digest = fs::read_to_string(&record)?.trim().to_owned();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "malformed cache record"
    );
    let path = p.join("outputs");
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "cache outputs are missing"
    );
    ensure!(
        wire::tree_digest_cache(&path)? == digest,
        "cache artifact digest mismatch in {} (remove this entry before retrying)",
        p.display()
    );
    Ok(Some(Product { path, digest }))
}
#[derive(Clone, Copy, Default)]
struct Options<'a> {
    observer: Option<&'a trace::Observer>,
    batch_helper: Option<&'a trace::Observer>,
    shared: Option<&'a Path>,
    bundles: Option<&'a Path>,
    report: Option<&'a Path>,
    summary: Option<&'a OnceLock<serde_json::Value>>,
    profiles: Option<&'a BTreeMap<String, Profile>>,
    pool: Option<&'a workers::Pool>,
    suites: Option<&'a BTreeMap<String, Vec<String>>>,
}
impl<'a> Options<'a> {
    fn executor(&self, job: &Job, default: &'a dyn Executor) -> Result<&'a dyn Executor> {
        match &job.profile {
            None => Ok(default),
            Some(name) => Ok(self
                .profiles
                .and_then(|m| m.get(name))
                .with_context(|| format!("unavailable profile {name}"))?),
        }
    }
    fn extras(&self, job: &Job) -> Result<Vec<(Entry, Source<'a>)>> {
        let mut files = vec![];
        if job.auto_inputs {
            let bytes = self
                .observer
                .context("missing observer")?
                .verified_bytes()?;
            files.push((
                Entry {
                    path: "deps/.zipci/observer".into(),
                    size: bytes.len() as u64,
                    executable: true,
                },
                Source::Observer(bytes),
            ));
        }
        for (name, pin) in &job.bundles {
            let path = self
                .bundles
                .context("job requires --bundles DIR")?
                .join(name);
            ensure!(
                trace::fingerprint(&path)? == pin.to_ascii_lowercase(),
                "bundle {name} SHA-256 mismatch"
            );
            files.push((
                Entry {
                    path: format!("deps/.zipci/{name}"),
                    size: path.metadata()?.len(),
                    executable: false,
                },
                Source::File(path),
            ));
        }
        Ok(files)
    }
}
struct Run<'a> {
    options: Options<'a>,
    repo: &'a Repository,
    vm: &'a dyn Executor,
    state: &'a Path,
    scratch: &'a Path,
}
// Serialize identical misses across concurrent CLI runs. Keep a bounded set
// of persistent lock files so waiters always lock the same inode.
fn try_cache_lock(state: &Path, key: &str) -> Result<Option<File>> {
    use std::os::fd::AsRawFd;
    let locks = state.join("locks");
    fs::create_dir_all(&locks)?;
    let file = File::options()
        .create(true)
        .append(true)
        .open(locks.join(&key[..4]))?;
    loop {
        // SAFETY: the File owns a live descriptor until the job returns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
}

struct Prepared {
    fixture: Option<fixture::Fixture>,
    key: String,
    deps: BTreeMap<String, Product>,
    since: Instant,
    index_base: Option<String>,
    index: OnceLock<String>,
    content_only: Vec<String>,
    content_index: OnceLock<String>,
    // A local result verified for this key moments ago, for one lookup.
    ahead: Mutex<Option<Product>>,
}
impl Prepared {
    fn new(
        name: &str,
        job: &Job,
        vm: &dyn Executor,
        observer: Option<&trace::Observer>,
        inputs: &Inputs<'_>,
        done: &BTreeMap<String, Product>,
    ) -> Result<Self> {
        let since = Instant::now();
        let deps = job
            .needs
            .iter()
            .map(|n| (n.clone(), done[n].clone()))
            .collect();
        let key = cache_key(name, job, vm.identity(), observer, inputs, &deps)?;
        let index_base = if job.auto_inputs {
            Some(cache_key(
                name,
                job,
                vm.identity(),
                observer,
                &Inputs::default(),
                &deps,
            )?)
        } else {
            None
        };
        Ok(Self {
            key,
            deps,
            since,
            index_base,
            index: OnceLock::new(),
            content_only: job.content_only.clone(),
            fixture: job.fixture.clone(),
            content_index: OnceLock::new(),
            ahead: Mutex::new(None),
        })
    }
    fn strict_index(&self, inputs: &[&Blob]) -> Option<&str> {
        let base = self.index_base.as_ref()?;
        Some(self.index.get_or_init(|| trace::index(base, inputs)))
    }
    fn reviewed_index(&self, inputs: &[&Blob]) -> Option<&str> {
        let base = self.index_base.as_ref()?;
        if self.content_only.is_empty() {
            return None;
        }
        Some(
            self.content_index
                .get_or_init(|| trace::content_index(base, inputs, &self.content_only)),
        )
    }
    fn lookup(
        &self,
        state: &Path,
        shared: Option<&Path>,
        inputs: &[&Blob],
        dry: bool,
    ) -> Result<Option<(Product, &'static str, usize)>> {
        let _timer = benchmark::span("lookup");
        let verify = |product: &Product| -> Result<()> {
            if let Some(contract) = &self.fixture {
                contract.check(&product.path)?;
            }
            Ok(())
        };
        let local = match self.ahead.lock().unwrap().take() {
            Some(verified) => Some(verified),
            None => cache_read(&self.path(state))?,
        };
        if let Some(p) = local {
            verify(&p)?;
            if let Some(root) = shared.filter(|_| !dry) {
                store::offer(root, &self.key, p.clone())?
            }
            // An opt-in can reuse the complete trace from a verified exact run.
            // Plans, unobserved products and shared imports cannot seed it.
            if !dry && !self.content_only.is_empty() {
                let base = self
                    .index_base
                    .as_deref()
                    .context("missing observation index")?;
                trace::seed_content(
                    state,
                    base,
                    &self.content_only,
                    &self.key,
                    &p.digest,
                    inputs,
                )?;
            }
            return Ok(Some((p, "local", inputs.len())));
        }
        if let Some(root) = shared {
            let found = if dry {
                store::peek(root, &self.key)?
            } else {
                store::fetch(state, root, &self.key)?
            };
            if let Some(p) = found {
                verify(&p)?;
                return Ok(Some((p, "shared", inputs.len())));
            }
        }
        // Reuse lazy indices across lock retries. Always prefer a strict hit.
        let observed = |index: &str, source| -> Result<_> {
            let Some((key, count, made)) = trace::lookup(state, index, inputs) else {
                return Ok(None);
            };
            let Some(p) = cache_read(&state.join("objects").join(key))? else {
                return Ok(None);
            };
            // The key may now hold another worker's result for the same
            // recipe. Only the artifact this trace observed can stand in.
            if made.is_some_and(|digest| digest != p.digest) {
                return Ok(None);
            }
            verify(&p)?;
            Ok(Some((p, source, count)))
        };
        if let Some(strict) = self.strict_index(inputs) {
            if let Some(hit) = observed(strict, "observed")? {
                return Ok(Some(hit));
            }
        }
        if let Some(reviewed) = self.reviewed_index(inputs) {
            return observed(reviewed, "observed-content");
        }
        Ok(None)
    }
    fn path(&self, state: &Path) -> PathBuf {
        state.join("objects").join(&self.key)
    }
}

// Read only. An upstream miss can still produce byte-identical artifacts.
// Defer its dependants until the exact output digests become available.
fn plan(
    repo: &Repository,
    vm: &dyn Executor,
    state: &Path,
    pipeline: &Pipeline,
    options: Options<'_>,
) -> Result<serde_json::Value> {
    let explanations = explain::History::new(repo, state, options.observer);
    let estimates = history::estimates(state, pipeline);
    let selected = repo.selections(pipeline)?;
    let mut done = BTreeMap::new();
    let mut jobs = BTreeMap::new();
    for n in pipeline.order()? {
        let job = &pipeline.jobs[n];
        let vm = options.executor(job, vm)?;
        let inputs = &selected[&job.selectors()];
        let missing: Vec<_> = job
            .needs
            .iter()
            .filter(|d| !done.contains_key(*d))
            .collect();
        let mut key = None;
        let mut source = None;
        let mut observed = None;
        let (status, explanation) = if !job.cache {
            ("disabled", explain::Finding::simple("disabled"))
        } else if !missing.is_empty() {
            ("pending", explain::Finding::simple("pending"))
        } else {
            let item = Prepared::new(n, job, vm, options.observer, inputs, &done)?;
            let product = item
                .lookup(state, options.shared, &inputs.blobs, true)
                .with_context(|| format!("job {n}"))?;
            let decision = if let Some((product, kind, count)) = product {
                source = Some(kind);
                if matches!(kind, "observed" | "observed-content") {
                    observed = Some(count);
                }
                done.insert(n.to_string(), product);
                ("hit", explain::Finding::simple("hit"))
            } else {
                ("miss", explanations.miss(n, job, vm, inputs, &item))
            };
            key = Some(item.key);
            decision
        };
        // This projection is comparable even on a worker with no cache.
        // Include dependency names without guessing their output digests.
        let mut recipe = Sha256::new();
        mix(
            &mut recipe,
            cache_key(
                n,
                job,
                vm.identity(),
                options.observer,
                inputs,
                &BTreeMap::new(),
            )?
            .as_bytes(),
        );
        for dep in job.needs.iter().collect::<BTreeSet<_>>() {
            mix(&mut recipe, dep.as_bytes());
        }
        jobs.insert(
            n,
            serde_json::json!({
                "status":status,
                "cache_explanation":explanation,
                "source":source,
                "profile":job.profile,
                "tree":inputs.root(),
                "observed_files":observed,
                "estimate_ms":estimates[n],
                "inputs":inputs.blobs.len(),
                "recipe":format!("{:x}",recipe.finalize()),
                "key":key,
                "waiting_for":missing
            }),
        );
    }
    let mut report = serde_json::json!({"commit":repo.commit,"jobs":jobs});
    if let Some(suites) = options.suites {
        report["suites"] = serde_json::to_value(suites)?;
    }
    Ok(report)
}

#[derive(Debug)]
struct GuestExit(i32);

impl std::fmt::Display for GuestExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "guest exited with {}", self.0)
    }
}

impl std::error::Error for GuestExit {}

impl Run<'_> {
    fn job(
        &self,
        n: &str,
        job: &Job,
        selected: blob_cache::Selection<'_, '_>,
        item: Prepared,
        _lock: Option<File>,
        worker: Option<&workers::Worker>,
    ) -> Result<Product> {
        let t = Instant::now();

        let keys = secrets::load(
            &job.secrets,
            &self.repo.path,
            self.state,
            self.options.shared,
        )?;
        let extras = self.options.extras(job)?;
        let command = if job.auto_inputs {
            trace::command(&job.command)
        } else {
            job.command.clone()
        };
        let deps = &item.deps;
        eprintln!("{n}: start");
        let stage = tempfile::Builder::new()
            .prefix("job-")
            .tempdir_in(self.scratch)?;
        let output = stage.path().join("outputs");
        fs::create_dir(&output)?;
        let executor = self.options.executor(job, self.vm)?;
        let timeout = Duration::from_secs(job.timeout_secs);
        let disk = worker.is_none().then(|| executor.source_disk()).flatten();
        let mut send = |s: &mut dyn Write| transfer(self.repo, selected, deps, &extras, disk, s);
        let names = [n];
        let mut logs = match keys.as_ref() {
            Some(keys) => live::Output::Local(&names, Some(keys)),
            None => live::Output::local(&names),
        };
        let reply = if let Some(w) = worker {
            eprintln!("{n}: worker {}", w.name);
            w.bind(job.profile.as_deref(), executor.identity())
                .execute(&command, timeout, &output, &mut send, &mut logs)
                .with_context(|| format!("worker {}", w.name))?
        } else {
            executor.execute(&command, timeout, &output, &mut |s| send(s), &mut logs)?
        };
        self.finish(
            n,
            job,
            selected,
            &item,
            adaptive::Delivered {
                reply,
                output,
                duration: t.elapsed(),
            },
        )
    }

    fn finish(
        &self,
        n: &str,
        job: &Job,
        selected: blob_cache::Selection<'_, '_>,
        item: &Prepared,
        delivery: adaptive::Delivered,
    ) -> Result<Product> {
        let adaptive::Delivered {
            reply,
            output,
            duration,
        } = delivery;
        let cache_dir = item.path(self.state);
        live::fallback(n, &reply.log)?;
        if reply.failed_outputs {
            if job.auto_inputs {
                trace::take(&output)?;
            }
            github::jobs::export(n, &output)?;
        }
        ensure!(reply.code == 0, GuestExit(reply.code));
        // Only final outputs, not the VM disk or temporary state, enter cache.
        let observation = if job.auto_inputs {
            trace::take(&output)?
        } else {
            None
        };
        if let Some(contract) = &job.fixture {
            contract.check(&output)?;
        }
        // Validate the report before the result is visible anywhere.
        let reads = observation
            .map(|paths| trace::reads(selected.blobs, paths))
            .transpose()?;
        let digest = {
            let _timer = benchmark::span("output_digest");
            wire::tree_digest(&output)?
        };
        let persisted = if job.cache {
            let _timer = benchmark::span("output_store");
            store::deduplicate(self.state, &output)?;
            let install = tempfile::Builder::new()
                .prefix(".publish-")
                .tempdir_in(self.state.join("objects"))?;
            let staged = install.path().join("outputs");
            fs::rename(&output, &staged)?;
            fs::write(install.path().join("digest"), &digest)?;
            // A forced retry can meet an entry an earlier run left under
            // this key. Find a conflict before anyone else can import ours.
            if let Some(other) = cache_read(&cache_dir)? {
                ensure!(
                    other.digest == digest,
                    "concurrent result differs for one key; disable cache on nondeterministic jobs"
                );
            }
            // Every step that can still fail the job runs while the result
            // is staged. A trace for a key that never appears resolves to
            // nothing, and one bound to this digest cannot match another.
            match (item.index.get(), reads) {
                (Some(index), Some(reads)) => {
                    let inputs = selected.blobs;
                    eprintln!("{n}: observed {} of {} files", reads.len(), inputs.len());
                    trace::save(self.state, index, &item.key, &digest, reads)?;
                    if let Some(reviewed) = item.content_index.get() {
                        trace::promote(self.state, index, reviewed, &item.key, &digest, inputs)?;
                    }
                }
                _ if job.auto_inputs => {
                    eprintln!("{n}: incomplete observation, using exact key only");
                }
                _ => {}
            }
            if let Some(shared) = self.options.shared {
                let _timer = benchmark::span("shared_publish");
                let staged = Product {
                    path: staged,
                    digest: digest.clone(),
                };
                store::offer(shared, &item.key, staged)?;
            }
            // The rename is the last step. A job reported as failed leaves
            // no local entry for the next run to reuse.
            match fs::rename(install.path(), &cache_dir) {
                Ok(()) => Product {
                    path: cache_dir.join("outputs"),
                    digest,
                },
                Err(e) => {
                    let other = cache_read(&cache_dir)?.ok_or(e)?;
                    ensure!(
                        other.digest == digest,
                        "concurrent result differs for one key; disable cache on nondeterministic jobs"
                    );
                    other
                }
            }
        } else {
            // The run-level temporary directory owns this result after the job returns.
            let keep = self.scratch.join(format!("outputs-{n}"));
            fs::rename(output, &keep)?;
            Product { path: keep, digest }
        };
        history::record(self.state, n, duration);
        eprintln!("{n}: success in {:.3}s", duration.as_secs_f64());
        Ok(persisted)
    }

    // The scheduler looks results up one at a time, and verifying a cached
    // result hashes every byte of it. Hash the results of all ready jobs on
    // up to `max` threads first. Anything but a verified local result is
    // left for the ordinary lookup to find, report or reject.
    fn verify_ahead<'p>(
        &self,
        pipeline: &'p Pipeline,
        selected: &BTreeMap<Selectors<'p>, Inputs<'_>>,
        done: &BTreeMap<String, Product>,
        ready: Vec<&'p String>,
        max: usize,
    ) -> Vec<(&'p String, Prepared)> {
        if ready.len() < 2 || max < 2 {
            return Vec::new();
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = || {
            let mut found = Vec::new();
            while let Some(&name) =
                ready.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
            {
                let job = &pipeline.jobs[name];
                let inputs = &selected[&job.selectors()];
                let Ok(vm) = self.options.executor(job, self.vm) else {
                    continue;
                };
                let Ok(item) = Prepared::new(name, job, vm, self.options.observer, inputs, done)
                else {
                    continue;
                };
                // A miss keeps its key, so the serial pass does not
                // walk the selected inputs a second time.
                if let Ok(Some(product)) = cache_read(&item.path(self.state)) {
                    *item.ahead.lock().unwrap() = Some(product);
                }
                found.push((name, item));
            }
            found
        };
        thread::scope(|scope| {
            let helpers: Vec<_> = (1..max.min(ready.len()))
                .map(|_| scope.spawn(work))
                .collect();
            let mut found = work();
            for helper in helpers {
                found.extend(helper.join().unwrap_or_default());
            }
            found
        })
    }

    fn all(&self, pipeline: &Pipeline, max: usize) -> Result<BTreeMap<String, Product>> {
        let recorder = github::jobs::Recorder::begin(pipeline, &self.repo.commit)?;
        let timer = benchmark::span("selections");
        let selected = self.repo.selections(pipeline)?;
        drop(timer);
        let blobs = &blob_cache::Cache::new(
            pipeline
                .jobs
                .values()
                .map(|job| selected[&job.selectors()].blobs.as_slice())
                .collect(),
        )?;
        let report_file = self
            .options
            .report
            .map(File::create_new)
            .transpose()
            .context("report must name a new file")?;
        let explanations = explain::History::new(self.repo, self.state, self.options.observer);
        let ranks = history::order(pipeline, self.state);
        thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let mut done = BTreeMap::<String, Product>::new();
            // Priority is only a scheduling hint. A narrower worker can
            // always run an oversized job by giving it the entire budget.
            let mut waiting: BTreeSet<_> = pipeline
                .jobs
                .iter()
                .map(|(n, job)| (std::cmp::Reverse((job.priority, ranks[n])), n))
                .collect();
            let started = Instant::now();
            let mut report = BTreeMap::new();
            let mut occupied = 0;
            let mut capacity = workers::Capacity::new(self.options.pool);
            let mut failed = None;
            let mut blocked = BTreeMap::<&String, Prepared>::new();
            let mut staged = BTreeMap::<&String, Prepared>::new();
            let mut launched = 0;
            let mut executor_calls = 0usize;
            let mut batches = 0usize;
            let mut planner = adaptive::Planner::new(pipeline, max);
            let mut shared = 0;
            let mut observed = 0;
            let mut coalesced = 0;
            const RETRY: Duration = Duration::from_millis(50);
            while !waiting.is_empty() || occupied > 0 {
                // A competing run may own a key for minutes. Keep other
                // ready jobs runnable, even with a single execution slot.
                if failed.is_none() {
                    let ready = waiting.iter().map(|&(_, n)| n).filter(|n| {
                        let j = &pipeline.jobs[*n];
                        j.cache
                            && !blocked.contains_key(n)
                            && !staged.contains_key(n)
                            && j.needs.iter().all(|d| done.contains_key(d))
                    });
                    staged.extend(self.verify_ahead(
                        pipeline,
                        &selected,
                        &done,
                        ready.collect(),
                        max,
                    ));
                }
                let mut visited = BTreeSet::new();
                while occupied < max && failed.is_none() {
                    let Some((choice @ (_, next), index)) =
                        waiting.iter().find_map(|&candidate @ (_, n)| {
                            let j = &pipeline.jobs[n];
                            if visited.contains(n)
                                || j.slots.min(max) > max - occupied
                                || !j.needs.iter().all(|d| done.contains_key(d))
                            {
                                return None;
                            }
                            capacity
                                .available(j.slots, j.profile.is_some())
                                .map(|i| (candidate, i))
                        })
                    else {
                        break;
                    };
                    visited.insert(next);
                    let job = &pipeline.jobs[next];
                    let inputs = &selected[&job.selectors()];
                    let prior = blocked.remove(next);
                    let waited = prior.is_some();
                    let item = match prior.or_else(|| staged.remove(next)) {
                        Some(item) => item,
                        None => Prepared::new(
                            next,
                            job,
                            self.options.executor(job, self.vm)?,
                            self.options.observer,
                            inputs,
                            &done,
                        )?,
                    };
                    if !waited && job.secrets.is_empty() {
                        if let Some(rec) = &recorder {
                            if let Some(product) = rec.prepare(next, &item.key)? {
                                let ms = item.since.elapsed().as_millis() as u64;
                                rec.finish(next, ms, Some(&product), Some("previous attempt"))?;
                                report.insert(next.clone(),serde_json::json!({"status":"hit","source":"previous attempt","elapsed_ms":ms,"digest":product.digest}));
                                done.insert(next.clone(), product);
                                waiting.remove(&choice);
                                continue;
                            }
                        }
                    }
                    let retry_failure = match &recorder {
                        Some(rec) => rec.must_execute(next)?,
                        None => false,
                    };
                    let mut lock = None;
                    if job.cache {
                        let lookup = || {
                            if retry_failure {
                                return Ok(None);
                            }
                            item.lookup(self.state, self.options.shared, &inputs.blobs, false)
                                .with_context(|| format!("job {next}"))
                        };
                        let mut product = lookup()?;
                        if product.is_none() {
                            lock = try_cache_lock(self.state, &item.key)?;
                            if lock.is_none() {
                                if !waited {
                                    eprintln!("{next}: waiting for shared cache key");
                                }
                                blocked.insert(next, item);
                                continue;
                            }
                            product = lookup()?;
                        }
                        if let Some((product, source, _)) = product {
                            shared += usize::from(source == "shared");
                            observed +=
                                usize::from(matches!(source, "observed" | "observed-content"));
                            let label = if waited {
                                coalesced += 1;
                                " after waiting"
                            } else {
                                ""
                            };
                            eprintln!(
                                "{next}: cache hit{label} in {:.3} ms ({source})",
                                item.since.elapsed().as_secs_f64() * 1000.0
                            );
                            report.insert(next.clone(),serde_json::json!({"status":"hit","cache_explanation":explain::Finding::simple("hit"),"source":source,"waited":waited,"elapsed_ms":item.since.elapsed().as_millis(),"digest":product.digest}));
                            if let Some(rec) = &recorder {
                                rec.finish(
                                    next,
                                    item.since.elapsed().as_millis() as u64,
                                    Some(&product),
                                    Some(source),
                                )?;
                            }
                            done.insert(next.clone(), product);
                            waiting.remove(&choice);
                            continue;
                        }
                    }
                    waiting.remove(&choice);
                    let explanation = if retry_failure {
                        explain::Finding::simple("retry_failed_job")
                    } else if job.cache {
                        explanations.miss(
                            next,
                            job,
                            self.options.executor(job, self.vm)?,
                            inputs,
                            &item,
                        )
                    } else {
                        explain::Finding::simple("disabled")
                    };
                    explanation.announce(next);
                    let mut tasks = vec![adaptive::Ticket {
                        name: next,
                        job,
                        selected: blobs.select(&inputs.blobs),
                        item,
                        lock,
                        reason: explanation,
                    }];
                    if self.options.batch_helper.is_some()
                        && job.batch_group.is_some()
                        && !recorder.as_ref().is_some_and(|r| r.retrying())
                    {
                        let peers = planner.peers(choice, &waiting, |name, other| {
                            let inputs = &selected[&other.selectors()];
                            let probe = adaptive::probe(self, name, other, inputs, &done)?;
                            Ok(probe
                                .lookup(self.state, self.options.shared, &inputs.blobs, true)?
                                .is_none())
                        })?;
                        for candidate in peers {
                            let name = candidate.1;
                            if blocked.contains_key(name) {
                                continue;
                            }
                            let other = &pipeline.jobs[name];
                            let inputs = &selected[&other.selectors()];
                            let item = adaptive::probe(self, name, other, inputs, &done)?;
                            let Some(lock) = try_cache_lock(self.state, &item.key)? else {
                                continue;
                            };
                            // A concurrent run may have published between the
                            // dry probe and acquiring this member's key lock.
                            if item
                                .lookup(self.state, self.options.shared, &inputs.blobs, false)?
                                .is_some()
                            {
                                continue;
                            }
                            let reason = explanations.miss(
                                name,
                                other,
                                self.options.executor(other, self.vm)?,
                                inputs,
                                &item,
                            );
                            waiting.remove(&candidate);
                            tasks.push(adaptive::Ticket {
                                name,
                                job: other,
                                selected: blobs.select(&inputs.blobs),
                                item,
                                lock: Some(lock),
                                reason,
                            });
                        }
                    }
                    let batch = self.prepare_batch(&tasks)?;
                    if batch.is_none() {
                        // A union can exceed the wire budget even when its
                        // members fit individually. Release their key locks.
                        for peer in tasks.drain(1..) {
                            waiting.insert((
                                std::cmp::Reverse((peer.job.priority, ranks[peer.name])),
                                peer.name,
                            ));
                        }
                    }
                    for peer in &tasks[1..] {
                        if let Some(rec) = &recorder {
                            rec.prepare(peer.name, &peer.item.key)?;
                        }
                        peer.reason.announce(peer.name);
                    }
                    let send = send.clone();
                    let worker = capacity.reserve(index, job.slots);
                    if let Some(rec) = &recorder {
                        for task in &tasks {
                            rec.running(
                                task.name,
                                worker.map(|w| w.name.as_str()),
                                &serde_json::to_value(&task.reason)?,
                            )?;
                        }
                    }
                    let size = tasks.len();
                    launched += size;
                    executor_calls += 1;
                    let id = executor_calls;
                    if size > 1 {
                        batches += 1;
                        eprintln!("batch {id}: {size} jobs, one guest");
                    }
                    scope.spawn(move || {
                        let scheduled = started.elapsed();
                        let group = self.dispatch(tasks, worker, batch);
                        let _ = send.send((
                            group,
                            scheduled,
                            started.elapsed(),
                            index,
                            worker.map(|w| w.name.as_str()),
                            job.slots,
                            id,
                        ));
                    });
                    occupied += job.slots.min(max);
                }
                if occupied == 0 {
                    if failed.is_none() && !blocked.is_empty() {
                        thread::sleep(RETRY);
                        continue;
                    }
                    break;
                }
                let (group, begin, end, index, worker, slots, id) =
                    if occupied < max && !blocked.is_empty() && failed.is_none() {
                        match receive.recv_timeout(RETRY) {
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            other => other?,
                        }
                    } else {
                        receive.recv()?
                    };
                occupied -= slots.min(max);
                capacity.release(index, slots);
                let size = group.len();
                let mut offset = begin;
                for adaptive::Completed {
                    name,
                    result,
                    reason: explanation,
                    duration,
                } in group
                {
                    if result.is_ok() {
                        explanation.save();
                    }
                    let result = result.with_context(|| format!("job {name}"));
                    let mut row = serde_json::json!({
                        "status": if result.is_ok() {"executed"} else {"failed"},
                        "cache_explanation": explanation,
                        "start_ms": begin.as_millis(),
                        "elapsed_ms": (end-begin).as_millis(),
                        "digest": result.as_ref().ok().map(|p|&p.digest)
                    });
                    if let Err(error) = &result {
                        // Keep guest output and transport diagnostics out of structured reports.
                        if let Some(exit) = error.downcast_ref::<GuestExit>() {
                            row["reason"] = "guest_exit".into();
                            row["exit_code"] = exit.0.into();
                        } else {
                            row["reason"] = "execution_error".into();
                        }
                    }
                    if size > 1 {
                        row["batch_id"] = id.into();
                        row["batch_size"] = size.into();
                        row["batch_elapsed_ms"] = serde_json::json!((end - begin).as_millis());
                        row["start_ms"] = serde_json::json!(offset.as_millis());
                        row["elapsed_ms"] = serde_json::json!(duration.as_millis());
                        offset += duration;
                    }
                    if let Some(worker) = worker {
                        row["worker"] = worker.into();
                    }
                    if let Some(rec) = &recorder {
                        if let Err(e) = &result {
                            github::logs::emit(name, &format!("\n{e:#}\n"))?;
                        }
                        rec.finish(
                            name,
                            duration.as_millis() as u64,
                            result.as_ref().ok(),
                            None,
                        )?;
                    }
                    report.insert(name.clone(), row);
                    match result {
                        Ok(product) => {
                            done.insert(name.clone(), product);
                        }
                        Err(e) if failed.is_none() => {
                            failed = Some(e);
                        }
                        Err(e) => eprintln!("{e:#}"),
                    }
                }
            }
            blobs.report();
            if report_file.is_some() || self.options.summary.is_some() {
                let hits = report.len() - launched;
                let skipped = pipeline.jobs.len() - report.len();
                for (_, name) in waiting {
                    let missing: Vec<_> = pipeline.jobs[name]
                        .needs
                        .iter()
                        .filter(|dep| !done.contains_key(*dep))
                        .collect();
                    report.insert(
                        name.clone(),
                        serde_json::json!({
                            "status":"skipped",
                            "reason":if missing.is_empty() {"fail_fast"} else {"dependency"},
                            "waiting_for":missing,
                        }),
                    );
                }
                let mut summary = serde_json::json!({
                    "commit":self.repo.commit,"jobs":report,"executed":launched,
                    "executor_calls":executor_calls,"batches":batches,
                    "hits":hits,"skipped":skipped,"shared_hits":shared,"observed_hits":observed,
                    "waited_hits":coalesced,"elapsed_ms":started.elapsed().as_millis(),
                    "passed":failed.is_none() && done.len()==pipeline.jobs.len()
                });
                benchmark::add_metrics(&mut summary);
                if let Some(suites) = self.options.suites {
                    summary["suites"] = serde_json::to_value(suites)?;
                }
                if let Some(mut out) = report_file {
                    // Unbuffered, this costs a system call per JSON token.
                    let mut out = io::BufWriter::new(&mut out);
                    serde_json::to_writer_pretty(&mut out, &summary)?;
                    out.flush()?;
                }
                if let Some(output) = self.options.summary {
                    let _ = output.set(summary);
                }
            }
            if let Some(e) = failed {
                return Err(e);
            }
            ensure!(
                done.len() == pipeline.jobs.len(),
                "scheduler stopped before all jobs finished"
            );
            eprintln!(
                "{} cache hits ({shared} shared, {observed} observed, {coalesced} after waiting), {launched} executed",
                done.len() - launched
            );
            Ok(done)
        })
    }
}
const HELP: &str = "ZipCI

  zipci deploy --help                  Inspect deployments and manage approvals
  zipci service --help                 Connect GitHub, review and approve repositories
  zipci runs [--sha SHA]               List recent runs on a ZipCI service
  zipci start [--sha SHA] [--target JOB] Start CI on the configured branch
  zipci status ID                      Inspect a run and its jobs
  zipci wait ID [--timeout SECONDS]    Wait for CI and exit zero on success
  zipci stop ID                        Request cancellation
  zipci show ID                        Inspect a run and its jobs as JSON
  zipci results ID                     List test results and artifacts as JSON
  zipci artifact ID --path JOB/FILE --output NEW_FILE  Download one artifact
  zipci logs ID [--job NAME] [--follow | --page] Read remote logs
  zipci rerun ID [--failed | --target JOB] Request another attempt
  zipci cancel ID                      Request cancellation
  zipci client setup --host SSH_ALIAS   Connect to an existing worker
  zipci client onboard --host ci --verify   Connect and test a worker with sample jobs
  zipci client skill                    Get the agent onboarding instructions
  zipci client init                     Create a starter pipeline
  zipci client run --connection default Run a trusted commit
  zipci server setup                    Prepare a Linux KVM worker

Use zipci --help --json for run commands, permissions, phases and exit codes.
Run commands accept --config FILE, --repo ALIAS and --json.
Use zipci client --help or zipci server --help for other commands.
Other commands include worker, listen, guest, fingerprint and --version.";

const CLIENT_HELP: &str = "ZipCI client

  zipci client deploy --help
  zipci client service <status|connect|discover|preview|approve|repos> [--config FILE] [--json]
  zipci client runs [--repo ALIAS] [--sha SHA] [--before ID] [--config FILE] [--json]
  zipci client artifact ID --path JOB/FILE --output NEW_FILE [--repo ALIAS] [--config FILE] [--json]
  zipci client start [--sha SHA] [--target JOB] [--repo ALIAS] [--config FILE] [--json]
  zipci client status ID [--repo ALIAS] [--config FILE] [--json]
  zipci client wait ID [--timeout SECONDS] [--repo ALIAS] [--config FILE] [--json]
  zipci client stop ID [--repo ALIAS] [--config FILE] [--json]
  zipci client show ID [--repo ALIAS] [--config FILE] [--json]
  zipci client results ID [--repo ALIAS] [--config FILE] [--json]
  zipci client logs ID [--job NAME] [--follow | --page] [--offset N] [--repo ALIAS] [--config FILE] [--json]
  zipci client rerun ID [--failed | --target JOB] [--repo ALIAS] [--config FILE] [--json]
  zipci client cancel ID [--repo ALIAS] [--config FILE] [--json]
  zipci client doctor [--profile FILE] [--json]
  zipci client setup --host SSH_ALIAS [--name NAME] [--slots N] [--json]
  zipci client connections [--json]
  zipci client github <check|list|show|logs|cancel|rerun> --connection NAME --config FILE [--id ID] [--json]
  zipci client onboard [--workflow FILE] [--host SSH_ALIAS [--slots N]] [--verify] [--dry-run] [--json]
                       [--environment | --no-provision] [--dependencies]
  zipci client verify [--connection NAME] [--json]
  zipci client migration --workflow FILE [--pipeline FILE] [--environment] [--json]
  zipci client optimize [--shards N] [--target SUITE] [--output FILE] [--json]
  zipci client benchmark (--profile FILE | --connection NAME --allow-remote) [--example] [--change REV] [--trials N] [--json]
  zipci client skill [--install codex|claude|agents] [--dry-run] [--json]
  zipci client init [--json]
  zipci client check [--json]
  zipci client graph [--json]
  zipci client diff --base COMMIT [--json]
  zipci client plan --connection NAME [--json]
  zipci client run --connection NAME [--jobs N] [--artifacts DIR] [--report FILE] [--json]
  zipci client import FILE [--cache] [--baked]

Pipeline commands accept --pipeline FILE, --target JOB, --repo DIR and --rev COMMIT.
For local execution use --profile FILE in place of --connection NAME.
For a local run with a committed workflow, --provision tools, dependencies or
unix:/path/to/socket selects an environment instead of --profile.
For a worker pool use --profile FILE and --workers FILE.
Run and plan also accept --state DIR, --shared-cache DIR, --bundles DIR,
--profiles DIR, --batch-profile NAME, --observer FILE and --batch-helper LINUX_ZIPCI.";

const SERVER_HELP: &str = "ZipCI server (Linux KVM)

  zipci server start [--config FILE] [--viewer-only] [--record-source ALIAS=DIR]
  zipci server cloudflare setup --help
  zipci server cloudflare plan --config FILE [--tunnel UUID] [--access-team SLUG --access-aud AUD]
      [--public-app HOST=IP:PORT ...] [--validate] [--json]
  zipci server setup [--dry-run] [--json]
  zipci server source-disk --output FILE [--group NAME] [--repo DIR] [--rev COMMIT] [--pipeline FILE] [--json]
  zipci server environment --tools python,node [--dry-run] [--json]
  zipci server github <init|check|connect|serve|list|history|show|logs|cancel|rerun> --config FILE [--id ID] [--json]
  zipci server github record --config FILE (--recover | --sha SHA -- COMMAND [ARG...])
  zipci server results --artifacts DIR [[--previous DIR ...] --json | --download JOB/FILE]
  zipci server doctor [--profile FILE] [--json]

Default profile: /srv/zipci/bundle/profile.toml
Connect from a client with zipci client setup --host SSH_ALIAS.";

fn cli() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut action = args.next().unwrap_or_default();
    if matches!(action.as_str(), "" | "--help" | "-h") {
        if args.any(|a| a == "--json") {
            return client_api::help_json(HELP);
        }
        println!("{HELP}");
        return Ok(());
    }
    let client = action == "client";
    if client || action == "server" {
        let help = if client { CLIENT_HELP } else { SERVER_HELP };
        action = args.next().unwrap_or_default();
        if matches!(action.as_str(), "" | "-h" | "--help") {
            if args.any(|a| a == "--json") {
                if client {
                    return client_api::help_json(help);
                }
                println!("{}", serde_json::json!({"ok":true,"usage":help}));
            } else {
                println!("{help}");
            }
            return Ok(());
        }
        // Keep each role's public commands explicit. Never fall through to
        // internal guest/worker entry points for an unknown subcommand.
        match (client, action.as_str()) {
            (false, "setup") => return provision::run(args),
            (false, "start") => return github::web::start(args),
            (false, "cloudflare") => return github::web::cloudflare::run(args),
            (false, "results") => return results::run(args),
            (false, "source-disk") => return source_disk::build(args),
            (false, "doctor") => {
                let mut options = vec!["--server".into()];
                options.extend(args);
                if !options.iter().any(|a| a == "--profile") {
                    options.extend(["--profile".into(), onboard::DEFAULT_PROFILE.into()]);
                }
                return doctor::run(options.into_iter());
            }
            (true, "doctor") => {
                let options: Vec<_> = args.collect();
                ensure!(
                    !options.iter().any(|a| a == "--server"),
                    "use zipci server doctor"
                );
                return doctor::run(options.into_iter());
            }
            (true, "skill") => return skill::run(args),
            (true, "verify") => return agent::verify(args),
            (true, "onboard") => return agent::run(args),
            (true, "optimize") => return optimize::run(args),
            (true, "migration") => return migration::run(args),
            (true, "benchmark") => return benchmark::run(args),
            (_, "github") => return github::run(args, client),
            (false, "environment") => return environment::run(args),
            (true, "setup") => action = "setup-client".into(),
            (true, "connections") => return onboard::run(&action, args, true),
            (true, name) if client_api::supports(name) => {}
            (true, "init" | "run" | "plan" | "graph" | "diff" | "check" | "import") => {}
            _ => anyhow::bail!("{help}"),
        }
    }
    if client_api::supports(&action) {
        return client_api::run(&action, args);
    }
    if action == "--version" {
        println!("zipci {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(action.as_str(), "init" | "setup-client") {
        return onboard::run(&action, args, client);
    }
    if action == "doctor" {
        return doctor::run(args);
    }
    if action == "setup-server" {
        return setup_server::run(args);
    }
    if action == "worker" {
        affinity::configure()?;
        return remote::worker(args);
    }
    if action == "listen" {
        return hook::listen(args);
    }
    if action == "batch-guest" {
        ensure!(args.next().is_none(), "batch-guest takes no arguments");
        return batch_guest::guest();
    }
    if action == "observe" {
        let command = args.next().context("missing job command")?;
        ensure!(args.next().is_none(), "unexpected arguments");
        return observe::guest(&command);
    }
    if action == "import" {
        let path = args.next().context("specify an Actions workflow path")?;
        let (mut baked, mut cache) = (false, false);
        for opt in args {
            match opt.as_str() {
                "--baked" => baked = true,
                "--cache" => cache = true,
                _ => anyhow::bail!("unknown import option {opt}"),
            }
        }
        print!(
            "{}",
            workflow::import(&fs::read_to_string(path)?, baked, cache)?
        );
        return Ok(());
    }
    if action == "guest" {
        ensure!(args.next().is_none(), "guest takes no options");
        return vm::guest();
    }
    if action == "fingerprint" {
        let mut h = Sha256::new();
        let mut count = 0;
        for path in args {
            let mut f = File::open(path)?;
            h.update(f.metadata()?.len().to_le_bytes());
            io::copy(&mut f, &mut h)?;
            count += 1;
        }
        ensure!(count > 0, "fingerprint requires at least one file");
        println!("{:x}", h.finalize());
        return Ok(());
    }
    ensure!(
        matches!(action.as_str(), "run" | "plan" | "check" | "graph" | "diff"),
        "{HELP}"
    );
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        if structured {
            println!("{}", serde_json::json!({"ok":true,"usage":CLIENT_HELP}));
        } else {
            println!("{CLIENT_HELP}");
        }
        return Ok(());
    }
    // Emit exactly one document, even on a failed job or artifact export.
    // Never echo raw parser excerpts, commands or logs in a preflight error.
    let summary = OnceLock::new();
    let mut stage = "options";
    let result = pipeline_cli(
        &action,
        args.into_iter(),
        structured.then_some(&summary),
        &mut stage,
    );
    if structured {
        let error = serde_json::json!({"ok":false, "stage":stage,
            "error":format!("{action} failed during {stage}. Inspect private stderr for details.")});
        if let Some(mut output) = summary.into_inner() {
            if result.is_err() && output["passed"] == true {
                output
                    .as_object_mut()
                    .unwrap()
                    .extend(error.as_object().unwrap().clone());
            }
            println!("{output}");
        } else if result.is_err() {
            println!("{error}");
        }
    }
    result
}

fn pipeline_cli(
    action: &str,
    mut args: impl Iterator<Item = String>,
    summary: Option<&OnceLock<serde_json::Value>>,
    stage: &mut &'static str,
) -> Result<()> {
    let mut cfg = BTreeMap::new();
    let mut json = false;
    while let Some(k) = args.next() {
        if k == "--json" {
            ensure!(!json, "unexpected --json");
            json = true;
            continue;
        }
        ensure!(
            matches!(
                k.as_str(),
                "--target"
                    | "--pipeline"
                    | "--repo"
                    | "--rev"
                    | "--provision"
                    | "--profile"
                    | "--profiles"
                    | "--connection"
                    | "--workers"
                    | "--state"
                    | "--jobs"
                    | "--artifacts"
                    | "--shared-cache"
                    | "--bundles"
                    | "--observer"
                    | "--batch-helper"
                    | "--batch-profile"
                    | "--report"
                    | "--base"
            ),
            "unknown flag {k}"
        );
        let v = args
            .next()
            .filter(|v| !v.starts_with("--"))
            .with_context(|| format!("{k} needs a value"))?;
        ensure!(cfg.insert(k.clone(), v).is_none(), "duplicate flag {k}");
    }
    if cfg.contains_key("--provision") {
        ensure!(
            action == "run"
                && [
                    "--connection",
                    "--workers",
                    "--profile",
                    "--profiles",
                    "--pipeline"
                ]
                .iter()
                .all(|k| !cfg.contains_key(*k)),
            "--provision requires a local run with a committed workflow and no explicit profiles"
        );
    }
    *stage = "repository";
    let repo = Repository::open(
        Path::new(cfg.get("--repo").map_or(".", String::as_str)),
        cfg.get("--rev").map_or("HEAD", String::as_str),
    )?;
    if cfg.contains_key("--connection") {
        *stage = "connection";
        ensure!(
            matches!(action, "run" | "plan"),
            "--connection is for run and plan"
        );
        onboard::select(&mut cfg, &repo.path)?;
    }
    *stage = "pipeline";
    let timer = benchmark::span("pipeline_config");
    let mut pipeline = match cfg.get("--pipeline") {
        Some(file) => Pipeline::from_file(file, &fs::read_to_string(file)?)?,
        None => repo.config()?,
    };
    let mut suites = cases::expand(&mut pipeline, &repo)?;
    if !suites.is_empty() {
        pipeline.validate()?;
    }
    drop(timer);
    if let Some(name) = cfg.get("--batch-profile") {
        ensure!(
            matches!(action, "plan" | "run"),
            "--batch-profile is for run and plan"
        );
        pipeline.batch_profile(name)?;
    }
    if let Some(target) = cfg.get("--target") {
        *stage = "target";
        ensure!(
            pipeline.jobs.contains_key(target) || suites.contains_key(target),
            "unknown target {target}"
        );
        let mut pending = suites
            .get(target)
            .cloned()
            .unwrap_or_else(|| vec![target.clone()]);
        let mut required = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if required.insert(name.clone()) {
                pending.extend(pipeline.jobs[&name].needs.iter().cloned());
            }
        }
        pipeline.jobs.retain(|name, _| required.contains(name));
        suites.retain(|_, names| {
            names.retain(|n| required.contains(n));
            !names.is_empty()
        });
    }
    if action == "diff" {
        *stage = "diff";
        let before = Repository::open(&repo.path, cfg.get("--base").context("--base required")?)?;
        let old = before.select(&[".".into()])?;
        let new = repo.select(&[".".into()])?;
        let mut jobs = BTreeMap::new();
        let projections = repo.selections(&pipeline)?;
        for (name, job) in &pipeline.jobs {
            let selected = &projections[&job.selectors()];
            let omit: BTreeSet<_> = job.exclude_inputs.iter().collect();
            let previous: Vec<_> = old
                .iter()
                .copied()
                .filter(|b| !omit.contains(&b.entry.path))
                .filter(|b| {
                    job.inputs.iter().any(|p| {
                        p == "."
                            || p == &b.entry.path
                            || b.entry
                                .path
                                .strip_prefix(p)
                                .is_some_and(|s| s.starts_with('/'))
                    })
                })
                .collect();
            if selected.root() != merkle::root(&previous) {
                jobs.insert(name, merkle::changes(&previous, &selected.blobs));
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"base":before.commit,"commit":repo.commit,"changes":merkle::changes(&old,&new),"current_selector_changes":jobs})
            )?
        );
        return Ok(());
    }
    if action == "graph" && !json {
        println!("digraph zipci {{");
        for (name, job) in &pipeline.jobs {
            println!(r#"  "{name}";"#);
            for dep in &job.needs {
                println!(r#"  "{dep}" -> "{name}";"#);
            }
        }
        println!("}}");
        return Ok(());
    }
    if matches!(action, "check" | "graph") {
        *stage = "inputs";
        repo.selections(&pipeline)?;
        if json {
            let graph: BTreeMap<_, _> = pipeline
                .jobs
                .iter()
                .map(|(name, j)| {
                    (
                        name,
                        serde_json::json!({"needs":j.needs,"cache":j.cache,"slots":j.slots,
                    "profile":j.profile,"timeout_secs":j.timeout_secs,"priority":j.priority}),
                    )
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({"ok":true,"commit":repo.commit,"jobs":graph.len(),
                    "graph":graph,"suites":suites})
            );
        } else {
            println!("{} jobs valid for {}", pipeline.jobs.len(), repo.commit);
        }
        return Ok(());
    }
    let expected = if let Some(mode) = cfg.get("--provision") {
        *stage = "environment";
        repo.selections(&pipeline)?;
        if let Some(jobs) = cfg.get("--jobs") {
            ensure!(
                (1..=64).contains(&jobs.parse::<usize>()?),
                "--jobs must be 1–64"
            );
        }
        let selection = environment::select(mode, &repo, &pipeline)?;
        cfg.insert("--profile".into(), selection.profile);
        if let Some(dir) = selection.profiles {
            cfg.insert("--profiles".into(), dir);
        }
        selection.identity
    } else {
        None
    };
    *stage = "worker";
    let profile = Profile::load(Path::new(
        cfg.get("--profile").context("--profile required")?,
    ))?;
    if let Some(id) = expected {
        ensure!(profile.id == id, "provisioned profile identity mismatch");
    }
    let pool = cfg
        .get("--workers")
        .map(|p| workers::Pool::load(Path::new(p)))
        .transpose()?;
    if let Some(workers) = &pool {
        workers.check(&pipeline)?;
    } else if action == "run" {
        affinity::configure()?;
    }
    let max = cfg
        .get("--jobs")
        .map(|n| n.parse())
        .transpose()?
        .unwrap_or_else(|| pool.as_ref().map_or(2, workers::Pool::limit));
    ensure!((1..=64).contains(&max), "--jobs must be 1–64");
    let state: PathBuf = if let Some(s) = cfg.get("--state") {
        s.into()
    } else {
        PathBuf::from(env::var_os("HOME").context("HOME is unset; specify --state")?)
            .join(".cache/zipci")
    };
    let mut profiles = BTreeMap::new();
    for name in pipeline.jobs.values().filter_map(|j| j.profile.as_ref()) {
        if profiles.contains_key(name) {
            continue;
        }
        let root = Path::new(
            cfg.get("--profiles")
                .context("named profiles require --profiles DIR")?,
        )
        .canonicalize()?;
        let path = root
            .join(name)
            .join("profile.toml")
            .canonicalize()
            .with_context(|| format!("missing profile {name}"))?;
        ensure!(path.starts_with(&root), "profile {name} outside --profiles");
        profiles.insert(name.clone(), Profile::load(&path)?);
    }
    let observer = if pipeline.jobs.values().any(|j| j.auto_inputs) {
        Some(
            trace::Observer::load(cfg.get("--observer").map(Path::new))
                .context("loading observer")?,
        )
    } else {
        None
    };
    // The guest needs an executable for its own architecture. On other
    // platforms an explicit Linux helper opts in. Without it run standalone.
    let helper = cfg.get("--batch-helper").map(Path::new);
    let batch_helper = if action == "run"
        && pipeline.jobs.values().any(|j| j.batch_group.is_some())
        && (helper.is_some() || setup_server::static_elf(&std::env::current_exe()?)?)
    {
        Some(trace::Observer::load(helper).context("loading batch helper")?)
    } else {
        None
    };
    let options = Options {
        batch_helper: batch_helper.as_ref(),
        observer: observer.as_ref(),
        profiles: Some(&profiles),
        pool: pool.as_ref(),
        suites: (!suites.is_empty()).then_some(&suites),
        shared: cfg.get("--shared-cache").map(Path::new),
        bundles: cfg.get("--bundles").map(Path::new),
        report: cfg.get("--report").map(Path::new),
        summary,
    };
    if let Some(shared) = options.shared {
        ensure!(
            shared.symlink_metadata()?.is_dir(),
            "shared cache must be an existing directory"
        );
        ensure!(
            state.canonicalize().ok() != Some(shared.canonicalize()?),
            "shared cache and local state must be distinct"
        );
    }
    if action == "plan" {
        *stage = "plan";
        println!(
            "{}",
            serde_json::to_string_pretty(&plan(&repo, &profile, &state, &pipeline, options)?)?
        );
        return Ok(());
    }
    *stage = "execution";
    fs::create_dir_all(state.join("objects"))?;
    let state = state.canonicalize()?;
    let scratch = tempfile::Builder::new().prefix("run-").tempdir_in(&state)?;
    let start = Instant::now();
    eprintln!("commit: {}", repo.commit);
    let run = Run {
        options,
        repo: &repo,
        vm: &profile,
        state: &state,
        scratch: scratch.path(),
    };
    let done = run.all(&pipeline, max)?;
    if let Some(a) = cfg.get("--artifacts") {
        *stage = "artifacts";
        let dest = Path::new(a);
        fs::create_dir(dest).context("--artifacts must name a new directory")?;
        for (n, p) in &done {
            wire::copy_tree_cache(&p.path, &dest.join(n))?;
        }
    }
    eprintln!(
        "{} jobs complete in {:.3}s",
        done.len(),
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
fn main() {
    if let Err(e) = cli() {
        // A worker can share stderr with its coordinator.
        let _ = io::stderr().write_all(format!("zipci: {e:#}\n").as_bytes());
        process::exit(
            e.downcast_ref::<client_api::WaitExit>()
                .map_or(1, |exit| exit.code()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Fake(AtomicUsize);
    impl Executor for Fake {
        fn identity(&self) -> &str {
            "fixture-image-v1"
        }
        fn execute(
            &self,
            command: &str,
            _: Duration,
            out: &Path,
            send: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
            _: &mut live::Output,
        ) -> Result<wire::Reply> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let dir = tempfile::tempdir()?;
            let (mut client, mut guest) = UnixStream::pair()?;
            thread::scope(|scope| -> Result<()> {
                let read = scope.spawn(|| wire::receive_files(&mut guest, dir.path()));
                send(&mut client)?;
                read.join().unwrap()
            })?;
            let data = if command == "producer" {
                fs::read(dir.path().join("src/selected"))?
            } else {
                fs::read(dir.path().join("deps/a/result"))?
            };
            fs::write(out.join("result"), data)?;
            Ok(wire::Reply {
                failed_outputs: false,
                code: 0,
                log: String::new(),
            })
        }
    }
    fn git(root: &Path, args: &[&str]) -> Result<()> {
        let o = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()?;
        ensure!(
            o.status.success(),
            "git fixture: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        Ok(())
    }
    #[test]
    fn exact_exclusions_project_the_same_files_for_keys_and_guests() -> Result<()> {
        let root = tempfile::tempdir()?;
        let p = root.path();
        git(p, &["init", "-q"])?;
        fs::create_dir(p.join("lib"))?;
        fs::write(p.join("lib/a"), "production")?;
        fs::write(p.join("lib/a.test"), "first")?;
        git(p, &["add", "lib"])?;
        let commit = || {
            git(
                p,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qam",
                    "edit",
                ],
            )
        };
        commit()?;
        let pipeline = Pipeline::from_file(
            "ci.yaml",
            r#"
tasks:
  build:
    run: "cat lib/a"
    inputs: [lib]
    exclude_inputs: [lib/a.test]
    cache: true
  suite:
    run: "cat lib/a.test"
    inputs: [lib]
    cache: true
"#,
        )?;
        let keys = || -> Result<_> {
            let repo = Repository::open(p, "HEAD")?;
            let selected = repo.selections(&pipeline)?;
            assert_eq!(selected.len(), 2);
            let mut keys = BTreeMap::new();
            for (name, job) in &pipeline.jobs {
                let input = &selected[&job.selectors()];
                if name == "build" {
                    let files = transfer_files(&input.blobs, &BTreeMap::new(), &[])?;
                    assert_eq!(files.len(), 1);
                    assert_eq!(files[0].0.path, "src/lib/a");
                }
                keys.insert(
                    name.clone(),
                    cache_key(name, job, "vm", None, input, &BTreeMap::new())?,
                );
            }
            Ok(keys)
        };
        let base = keys()?;
        fs::write(p.join("lib/a.test"), "edited title")?;
        commit()?;
        let partial = keys()?;
        assert_eq!(base["build"], partial["build"]);
        assert_ne!(base["suite"], partial["suite"]);
        fs::write(p.join("lib/a"), "production edit")?;
        commit()?;
        let runtime = keys()?;
        assert_ne!(partial["build"], runtime["build"]);
        assert_ne!(partial["suite"], runtime["suite"]);
        let repo = Repository::open(p, "HEAD")?;
        for excluded in [
            "['.']",
            "['../a']",
            "['lib']",
            "['lib/a','lib/a']",
            "['lib/missing']",
            "['lib/a','lib/a.test']",
        ] {
            let text =
                format!("[jobs.x]\ninputs=['lib']\ncommand='true'\nexclude_inputs={excluded}");
            assert!(
                Pipeline::parse(&text)
                    .and_then(|p| repo.selections(&p).map(|_| ()))
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn cache_skips_executor_and_tracks_selected_blobs_and_dependencies() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let p = repo.path();
        git(p, &["init", "-q"])?;
        fs::write(p.join("selected"), "v1")?;
        fs::write(p.join("irrelevant"), "x")?;
        fs::write(
            p.join("zipci.toml"),
            r#"
[jobs.a]
command = "producer"
inputs = ["selected"]
cache = true
[jobs.b]
command = "consumer"
inputs = []
needs = ["a"]
cache = true
"#,
        )?;
        git(p, &["add", "."])?;
        let commit = |m| {
            git(
                p,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qm",
                    m,
                ],
            )
        };
        commit("first")?;
        fs::write(p.join("selected"), "untracked edit must not be used")?;
        let state = tempfile::tempdir()?;
        fs::create_dir(state.path().join("objects"))?;
        let fake = Fake(AtomicUsize::new(0));
        let execute = |expect: &str| -> Result<()> {
            let repo = Repository::open(p, "HEAD")?;
            let config = repo.config()?;
            let scratch = tempfile::tempdir_in(state.path())?;
            let r = Run {
                options: Options::default(),
                repo: &repo,
                vm: &fake,
                state: state.path(),
                scratch: scratch.path(),
            };
            let result = r.all(&config, 2)?;
            assert_eq!(fs::read_to_string(result["b"].path.join("result"))?, expect);
            Ok(())
        };
        execute("v1")?;
        execute("v1")?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 2);
        fs::write(p.join("irrelevant"), "y")?;
        git(p, &["add", "irrelevant"])?;
        commit("unrelated")?;
        execute("v1")?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 2);
        // Change upstream selection without changing produced bytes. The
        // dependent's key cannot be decided until the producer finishes.
        let mut config = Repository::open(p, "HEAD")?.config()?;
        config
            .jobs
            .get_mut("a")
            .unwrap()
            .inputs
            .push("irrelevant".into());
        let repo = Repository::open(p, "HEAD")?;
        let report = plan(&repo, &fake, state.path(), &config, Options::default())?;
        assert_eq!(report["jobs"]["a"]["status"], "miss");
        assert_eq!(report["jobs"]["b"]["status"], "pending");
        let scratch = tempfile::tempdir_in(state.path())?;
        let r = Run {
            options: Options::default(),
            repo: &repo,
            vm: &fake,
            state: state.path(),
            scratch: scratch.path(),
        };
        r.all(&config, 2)?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 3);
        // Overlapping selectors and changes to their order are immaterial.
        config.jobs.get_mut("a").unwrap().inputs =
            vec!["irrelevant".into(), "selected".into(), "selected".into()];
        let report = plan(&repo, &fake, state.path(), &config, Options::default())?;
        assert_eq!(report["jobs"]["a"]["status"], "hit");
        assert_eq!(report["jobs"]["b"]["status"], "hit");
        fs::write(p.join("selected"), "v2")?;
        git(p, &["add", "selected"])?;
        commit("change input")?;
        execute("v2")?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 5);
        // A new fixture version reruns generation, while an identical output
        // digest lets the downstream consumer skip its VM.
        let mut fixture = config.clone();
        let producer = fixture.jobs.get_mut("a").unwrap();
        producer.fixture = Some(toml::from_str("version='v2'\noutputs=['result']")?);
        r.all(&fixture, 2)?;
        r.all(&fixture, 2)?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 6);
        fixture.jobs.get_mut("a").unwrap().fixture =
            Some(toml::from_str("version='v3'\noutputs=['missing']")?);
        let error = r
            .all(&fixture, 2)
            .err()
            .context("unexpected fixture success")?;
        assert!(format!("{error:#}").contains("missing fixture output"));
        let failed = plan(&repo, &fake, state.path(), &fixture, Options::default())?;
        assert_eq!(failed["jobs"]["a"]["status"], "miss");
        assert_eq!(failed["jobs"]["b"]["status"], "pending");
        assert_eq!(fake.0.load(Ordering::SeqCst), 7);

        let done = r.all(&config, 2)?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            done["a"].path.join("result"),
            fs::Permissions::from_mode(0o600),
        )?;
        fs::write(done["a"].path.join("result"), "corrupted")?;
        assert!(plan(&repo, &fake, state.path(), &config, Options::default()).is_err());
        assert!(r.all(&config, 2).is_err());
        assert_eq!(fake.0.load(Ordering::SeqCst), 7);
        Ok(())
    }
    fn input_repo() -> Repository {
        Repository {
            path: PathBuf::new(),
            commit: "fixture".into(),
            tree: [("src/a", "first"), ("src/b", "second")]
                .into_iter()
                .map(|(path, oid)| Blob {
                    entry: Entry {
                        path: path.into(),
                        executable: false,
                        size: 3,
                    },
                    oid: oid.into(),
                    kind: "file".into(),
                })
                .collect(),
            readers: Default::default(),
        }
    }

    #[test]
    fn shared_selectors_preserve_explicit_and_bundled_keys() -> Result<()> {
        let repo = input_repo();
        let pipeline = Pipeline::parse(
            "[jobs.a]
command='test'
inputs=['src']
cache=true
[jobs.b]
command='test'
inputs=['src']
cache=true
[jobs.b.bundles]
archive='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
        )?;
        let selected = repo.selections(&pipeline)?;
        assert_eq!(selected.len(), 1);
        let inputs = &selected[&pipeline.jobs["a"].selectors()];
        let key = |n: &str| {
            cache_key(
                n,
                &pipeline.jobs[n],
                "fixture",
                None,
                inputs,
                &BTreeMap::new(),
            )
        };
        assert_eq!(
            key("a")?,
            "93740a8ac0e835d69510dc5a5c592be06d836f7898f39515c84457a495d37a60"
        );
        assert!(inputs.root.get().is_none());
        assert_eq!(
            key("b")?,
            "d58fa05707ad5aec4f3c212f416e74593df4e1e47826ae32be9aaf968af0922d"
        );
        let second = &selected[&pipeline.jobs["b"].selectors()];
        assert!(std::ptr::eq(inputs, second));
        assert_eq!(second.root.get().unwrap(), &merkle::root(&inputs.blobs));
        Ok(())
    }

    #[test]
    fn observation_index_is_lazy_and_reusable_only_for_unchanged_reads() -> Result<()> {
        let state = tempfile::tempdir()?;
        let root = state.path();
        fs::create_dir(root.join("objects"))?;
        let mut repo = input_repo();
        let pipeline = Pipeline::parse(
            "[jobs.observe]
command='read-a'
inputs=['src']
cache=true
auto_inputs=true",
        )?;
        let job = &pipeline.jobs["observe"];
        let (send, receive) = mpsc::channel();
        let vm = Recorder(send);
        let host_path = root.join("host-observer");
        fs::write(&host_path, b"old")?;
        let observer = trace::Observer::load(Some(&host_path))?;
        let options = Options {
            observer: Some(&observer),
            ..Options::default()
        };
        let run = Run {
            options,
            repo: &repo,
            vm: &vm,
            state: root,
            scratch: root,
        };
        run.all(&pipeline, 1)?;
        assert_eq!(receive.try_recv()?, trace::command("read-a"));

        let selected = repo.selections(&pipeline)?;
        let inputs = &selected[&job.selectors()];
        let item = Prepared::new(
            "observe",
            job,
            &vm,
            options.observer,
            inputs,
            &BTreeMap::new(),
        )?;
        let empty = tempfile::tempdir()?;
        let local = item.lookup(root, None, &inputs.blobs, true)?.unwrap();
        assert_eq!(local.1, "local");
        let shared = item
            .lookup(empty.path(), Some(root), &inputs.blobs, true)?
            .unwrap();
        assert_eq!(shared.1, "shared");
        assert!(item.index.get().is_none());
        assert!(
            item.lookup(empty.path(), None, &inputs.blobs, true)?
                .is_none()
        );
        assert!(item.index.get().is_some());

        let check = |repo: &Repository| plan(repo, &vm, root, &pipeline, options);
        repo.tree[1].oid = "unread-change".into();
        let report = check(&repo)?;
        assert_eq!(report["jobs"]["observe"]["source"], "observed");
        assert_eq!(report["jobs"]["observe"]["observed_files"], 1);
        let extra = options.extras(job)?;
        fs::write(&host_path, b"new")?;
        assert!(options.extras(job).is_err());
        let replacement = trace::Observer::load(Some(&host_path))?;
        let updated = Options {
            observer: Some(&replacement),
            ..options
        };
        let report = plan(&repo, &vm, root, &pipeline, updated)?;
        assert_eq!(report["jobs"]["observe"]["status"], "miss");

        // A replacement after verification cannot affect the bytes sent.
        let (mut host, mut guest) = UnixStream::pair()?;
        transfer(
            &repo,
            blob_cache::Cache::default().select(&[]),
            &BTreeMap::new(),
            &extra,
            None,
            &mut host,
        )?;
        let entries: Vec<Entry> = wire::recv(&mut guest)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "deps/.zipci/observer");
        assert!(entries[0].executable);
        let mut bytes = [0; 3];
        guest.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"old");
        repo.tree[0].oid = "read-change".into();
        assert_eq!(check(&repo)?["jobs"]["observe"]["status"], "miss");
        Ok(())
    }

    #[test]
    fn only_a_verified_run_can_promote_a_strict_observation() -> Result<()> {
        let state = tempfile::tempdir()?;
        let root = state.path();
        fs::create_dir(root.join("objects"))?;
        let mut repo = input_repo();
        let base = "[jobs.observe]\ncommand='read-a'\ninputs=['src']\ncache=true\nauto_inputs=true";
        let strict = Pipeline::parse(base)?;
        let opted = Pipeline::parse(&format!("{base}\ncontent_only=['src/b']"))?;
        let (send, receive) = mpsc::channel();
        let vm = Recorder(send);
        let host_path = root.join("host-observer");
        fs::write(&host_path, b"observer")?;
        let observer = trace::Observer::load(Some(&host_path))?;
        let options = Options {
            observer: Some(&observer),
            ..Options::default()
        };
        let execute = |repo: &Repository, pipeline: &Pipeline| {
            Run {
                options,
                repo,
                vm: &vm,
                state: root,
                scratch: root,
            }
            .all(pipeline, 1)
        };
        let probe = |repo: &Repository, pipeline: &Pipeline| -> Result<_> {
            Ok(plan(repo, &vm, root, pipeline, options)?["jobs"]["observe"].clone())
        };

        execute(&repo, &strict)?;
        assert_eq!(receive.try_recv()?, trace::command("read-a"));
        assert_eq!(probe(&repo, &opted)?["source"], "local");
        let mut edited = input_repo();
        edited.tree[1].entry.size += 3;
        edited.tree[1].oid = "larger".into();
        assert_eq!(probe(&edited, &opted)?["status"], "miss");

        execute(&repo, &opted)?;
        let hit = probe(&edited, &opted)?;
        assert_eq!(hit["source"], "observed-content");
        assert_eq!(hit["observed_files"], 1);
        execute(&edited, &opted)?;
        assert!(receive.try_recv().is_err());
        assert_eq!(probe(&edited, &strict)?["status"], "miss");

        // A genuine read change must execute, and the next unread resize
        // must reuse that new observation, even without an exact warm-up.
        edited.tree[0].oid = "different".into();
        assert_eq!(probe(&edited, &opted)?["status"], "miss");
        execute(&edited, &opted)?;
        assert_eq!(receive.try_recv()?, trace::command("read-a"));
        repo.tree[0].oid = "different".into();
        assert_eq!(probe(&repo, &opted)?["source"], "observed-content");
        Ok(())
    }

    struct Recorder(mpsc::Sender<String>);
    impl Executor for Recorder {
        fn identity(&self) -> &str {
            "fixture"
        }
        fn execute(
            &self,
            command: &str,
            _: Duration,
            out: &Path,
            _: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
            _: &mut live::Output,
        ) -> Result<wire::Reply> {
            self.0.send(command.into())?;
            if command == trace::command("read-a") {
                fs::write(out.join(".zipci-reads-v1"), r#"["src/a"]"#)?;
            }
            Ok(wire::Reply {
                failed_outputs: false,
                code: i32::from(command == "fail"),
                log: String::new(),
            })
        }
    }

    #[test]
    fn lock_waiter_does_not_consume_only_slot_and_rechecks_after_publication() -> Result<()> {
        let state = tempfile::tempdir()?;
        let root = state.path();
        fs::create_dir(root.join("objects"))?;
        let repo = Repository {
            path: root.to_owned(),
            commit: "unused".into(),
            tree: vec![],
            readers: Default::default(),
        };
        let pipeline = Pipeline::parse(
            "[jobs.a]
command='a'
inputs=[]
cache=true
[jobs.b]
command='b'
inputs=[]
cache=true",
        )?;
        let (send, receive) = mpsc::channel();
        let recorder = Recorder(send);
        let run = Run {
            options: Options::default(),
            repo: &repo,
            vm: &recorder,
            state: root,
            scratch: root,
        };
        let item = Prepared::new(
            "a",
            &pipeline.jobs["a"],
            &recorder,
            None,
            &Inputs::default(),
            &BTreeMap::new(),
        )?;
        let lock = try_cache_lock(root, &item.key)?.unwrap();
        assert!(try_cache_lock(root, &item.key)?.is_none());
        thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| run.all(&pipeline, 1));
            // Always release the lock on timeout, so regressions fail without hanging.
            let first = receive.recv_timeout(Duration::from_secs(5));
            let published = run.job(
                "a",
                &pipeline.jobs["a"],
                blob_cache::Cache::default().select(&[]),
                item,
                Some(lock),
                None,
            )?;
            assert_eq!(first?, "b");
            assert_eq!(receive.recv_timeout(Duration::from_secs(5))?, "a");
            assert_eq!(other.join().unwrap()?["a"].path, published.path);
            assert!(receive.try_recv().is_err());
            Ok(())
        })
    }

    #[test]
    fn failures_are_never_published_or_used_by_dependants() -> Result<()> {
        let state = tempfile::tempdir()?;
        let root = state.path();
        fs::create_dir(root.join("objects"))?;
        let repo = Repository {
            path: root.to_owned(),
            commit: "unused".into(),
            tree: vec![],
            readers: Default::default(),
        };
        let pipeline = Pipeline::parse(
            "[jobs.a]
command='fail'
inputs=[]
cache=true
[jobs.b]
command='b'
inputs=[]
cache=true
needs=['a']",
        )?;
        let (send, receive) = mpsc::channel();
        let recorder = Recorder(send);
        let run = Run {
            options: Options::default(),
            repo: &repo,
            vm: &recorder,
            state: root,
            scratch: root,
        };
        for _ in 0..2 {
            assert!(run.all(&pipeline, 2).is_err());
            assert_eq!(receive.try_recv()?, "fail");
            assert!(receive.try_recv().is_err());
            assert_eq!(fs::read_dir(root.join("objects"))?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn priority_and_slots_change_order_without_invalidating_results() -> Result<()> {
        let state = tempfile::tempdir()?;
        let root = state.path();
        fs::create_dir(root.join("objects"))?;
        let repo = Repository {
            path: root.to_owned(),
            commit: "unused".into(),
            tree: vec![],
            readers: Default::default(),
        };
        let mut pipeline = Pipeline::parse(
            "[jobs.a]
command='a'
inputs=[]
cache=true
[jobs.b]
command='b'
inputs=[]
cache=true
slots=5
priority=10",
        )?;
        let (send, receive) = mpsc::channel();
        let recorder = Recorder(send);
        let run = Run {
            options: Options::default(),
            repo: &repo,
            vm: &recorder,
            state: root,
            scratch: root,
        };
        run.all(&pipeline, 2)?;
        assert_eq!(receive.try_recv()?, "b");
        assert_eq!(receive.try_recv()?, "a");
        let job = pipeline.jobs.get_mut("b").unwrap();
        job.priority = 0;
        job.slots = 1;
        run.all(&pipeline, 2)?;
        assert!(receive.try_recv().is_err());
        assert!(
            Pipeline::parse(
                "[jobs.a]
command='a'
inputs=[]
slots=0"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_cycles() {
        assert!(Pipeline::parse("[jobs.a]\ncommand='true'\ninputs=[]\nneeds=['b']\n[jobs.b]\ncommand='true'\ninputs=[]\nneeds=['a']").is_err());
    }
}
