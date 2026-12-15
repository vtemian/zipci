mod vm;
mod wire;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use vm::{Executor, Profile};
use wire::{Entry, mix, path_ok};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pipeline {
    jobs: BTreeMap<String, Job>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Job {
    command: String,
    inputs: Vec<String>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    cache: bool,
    #[serde(default = "timeout_default")]
    timeout_secs: u64,
    #[serde(default = "one_slot")]
    slots: usize,
    #[serde(default)]
    priority: u32,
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
    fn parse(text: &str) -> Result<Self> {
        let p: Self = toml::from_str(text)?;
        ensure!(
            !p.jobs.is_empty() && p.jobs.len() <= 256,
            "expected 1–256 jobs"
        );
        for (name, j) in &p.jobs {
            ensure!(name_ok(name), "invalid job name {name:?}");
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
            let mut needs = BTreeSet::new();
            for n in &j.needs {
                ensure!(
                    p.jobs.contains_key(n) && needs.insert(n),
                    "{name}: unknown or duplicate dependency {n:?}"
                );
            }
        }
        p.order()?;
        Ok(p)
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
}
impl Repository {
    fn git(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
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
        };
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
        let blob = self
            .tree
            .iter()
            .find(|b| b.entry.path == "zipci.toml" && b.kind == "file")
            .context("zipci.toml must be a regular tracked file")?;
        ensure!(
            blob.entry.size <= 1024 * 1024,
            "pipeline config exceeds 1 MiB"
        );
        let o = self.git().args(["cat-file", "blob", &blob.oid]).output()?;
        ensure!(o.status.success(), "cannot read zipci.toml from commit");
        Pipeline::parse(std::str::from_utf8(&o.stdout)?)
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
    blobs: &[&Blob],
    needs: &BTreeMap<String, Product>,
) -> Result<String> {
    let mut h = Sha256::new();
    for field in [
        b"zipci:v2".as_slice(),
        name.as_bytes(),
        profile.as_bytes(),
        // Only the resolved files affect the guest. Different spellings,
        // order or overlap of input selectors must give the same result.
        &serde_json::to_vec(&(&j.command, j.timeout_secs))?,
    ] {
        mix(&mut h, field);
    }
    for b in blobs {
        mix(&mut h, b.entry.path.as_bytes());
        mix(&mut h, b.oid.as_bytes());
        h.update([u8::from(b.entry.executable)]);
    }
    for (n, v) in needs {
        mix(&mut h, n.as_bytes());
        mix(&mut h, v.digest.as_bytes());
    }
    Ok(format!("{:x}", h.finalize()))
}
enum Source<'a> {
    Git(&'a Blob),
    File(PathBuf),
}
fn transfer(
    repo: &Repository,
    blobs: &[&Blob],
    needs: &BTreeMap<String, Product>,
    s: &mut UnixStream,
) -> Result<()> {
    let mut files = vec![];
    for blob in blobs {
        let mut entry = blob.entry.clone();
        entry.path = format!("src/{}", entry.path);
        files.push((entry, Source::Git(blob)));
    }
    for (n, v) in needs {
        for mut entry in wire::scan(&v.path)? {
            let path = v.path.join(&entry.path);
            entry.path = format!("deps/{n}/{}", entry.path);
            files.push((entry, Source::File(path)));
        }
    }
    files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    let entries: Vec<_> = files.iter().map(|(e, _)| e.clone()).collect();
    wire::validate_entries(&entries)?;
    wire::send(s, &entries)?;
    let mut git = if blobs.is_empty() {
        None
    } else {
        Some(
            repo.git()
                .args(["cat-file", "--batch"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        )
    };
    let result = (|| {
        let mut pipe = git.as_mut().map(|p| {
            (
                p.stdin.take().unwrap(),
                BufReader::new(p.stdout.take().unwrap()),
            )
        });
        for (e, source) in files {
            match source {
                Source::File(path) => {
                    ensure!(
                        io::copy(&mut File::open(path)?.take(e.size), s)? == e.size,
                        "short dependency file"
                    );
                }
                Source::Git(b) => {
                    let (input, output) = pipe.as_mut().context("missing Git subprocess")?;
                    writeln!(input, "{}", b.oid)?;
                    let mut line = String::new();
                    output.read_line(&mut line)?;
                    let expected = format!("{} blob {}", b.oid, e.size);
                    ensure!(line.trim_end() == expected, "Git blob header mismatch");
                    ensure!(
                        io::copy(&mut output.take(e.size), s)? == e.size,
                        "short Git blob"
                    );
                    let mut end = [0];
                    output.read_exact(&mut end)?;
                    ensure!(end == [b'\n'], "missing Git blob delimiter");
                }
            }
        }
        Ok(())
    })();
    if let Some(mut git) = git {
        if result.is_err() {
            let _ = git.kill();
        }
        let status = git.wait()?;
        if result.is_ok() {
            ensure!(status.success(), "git cat-file failed");
        }
    }
    result
}
fn cache_read(p: &Path) -> Result<Option<Product>> {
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
        wire::tree_digest(&path)? == digest,
        "cache artifact digest mismatch in {} (remove this entry before retrying)",
        p.display()
    );
    Ok(Some(Product { path, digest }))
}
struct Run<'a> {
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
    key: String,
    deps: BTreeMap<String, Product>,
    since: Instant,
}
impl Prepared {
    fn new(
        name: &str,
        job: &Job,
        vm: &dyn Executor,
        inputs: &[&Blob],
        done: &BTreeMap<String, Product>,
    ) -> Result<Self> {
        let since = Instant::now();
        let deps = job
            .needs
            .iter()
            .map(|n| (n.clone(), done[n].clone()))
            .collect();
        let key = cache_key(name, job, vm.identity(), inputs, &deps)?;
        Ok(Self { key, deps, since })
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
) -> Result<serde_json::Value> {
    let mut done = BTreeMap::new();
    let mut jobs = BTreeMap::new();
    for n in pipeline.order()? {
        let job = &pipeline.jobs[n];
        let inputs = repo
            .select(&job.inputs)
            .with_context(|| format!("job {n}"))?;
        let missing: Vec<_> = job
            .needs
            .iter()
            .filter(|d| !done.contains_key(*d))
            .collect();
        let mut key = None;
        let status = if !job.cache {
            "disabled"
        } else if !missing.is_empty() {
            "pending"
        } else {
            let item = Prepared::new(n, job, vm, &inputs, &done)?;
            let product = cache_read(&item.path(state)).with_context(|| format!("job {n}"))?;
            key = Some(item.key);
            if let Some(product) = product {
                done.insert(n.to_string(), product);
                "hit"
            } else {
                "miss"
            }
        };
        // This projection is comparable even on a worker with no cache.
        // Include dependency names without guessing their output digests.
        let mut recipe = Sha256::new();
        mix(
            &mut recipe,
            cache_key(n, job, vm.identity(), &inputs, &BTreeMap::new())?.as_bytes(),
        );
        for dep in job.needs.iter().collect::<BTreeSet<_>>() {
            mix(&mut recipe, dep.as_bytes());
        }
        jobs.insert(
            n,
            serde_json::json!({
                "status":status,
                "inputs":inputs.len(),
                "recipe":format!("{:x}",recipe.finalize()),
                "key":key,
                "waiting_for":missing
            }),
        );
    }
    Ok(serde_json::json!({"commit":repo.commit,"jobs":jobs}))
}

impl Run<'_> {
    fn job(
        &self,
        n: &str,
        job: &Job,
        inputs: &[&Blob],
        item: Prepared,
        _lock: Option<File>,
    ) -> Result<Product> {
        let t = Instant::now();
        let cache_dir = item.path(self.state);
        let deps = item.deps;
        eprintln!("{n}: start");
        let stage = tempfile::Builder::new()
            .prefix("job-")
            .tempdir_in(self.scratch)?;
        let output = stage.path().join("outputs");
        fs::create_dir(&output)?;
        let reply = self.vm.execute(
            &job.command,
            Duration::from_secs(job.timeout_secs),
            &output,
            &mut |s| transfer(self.repo, inputs, &deps, s),
        )?;
        let log: String = reply
            .log
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        if !log.is_empty() {
            eprintln!("[{n}]\n{}", log.trim_end());
        }
        ensure!(reply.code == 0, "guest exited with {}", reply.code);
        // Only final outputs, not the VM disk or temporary state, enter cache.
        let digest = wire::tree_digest(&output)?;
        let persisted = if job.cache {
            let install = tempfile::Builder::new()
                .prefix(".publish-")
                .tempdir_in(self.state.join("objects"))?;
            fs::rename(&output, install.path().join("outputs"))?;
            fs::write(install.path().join("digest"), &digest)?;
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
        eprintln!("{n}: success in {:.3}s", t.elapsed().as_secs_f64());
        Ok(persisted)
    }

    fn all(&self, pipeline: &Pipeline, max: usize) -> Result<BTreeMap<String, Product>> {
        let selected = pipeline
            .jobs
            .iter()
            .map(|(n, j)| {
                Ok((
                    n,
                    self.repo
                        .select(&j.inputs)
                        .with_context(|| format!("job {n}"))?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let mut done = BTreeMap::<String, Product>::new();
            // Priority is only a scheduling hint. A narrower worker can
            // always run an oversized job by giving it the entire budget.
            let mut waiting: BTreeSet<_> = pipeline
                .jobs
                .iter()
                .map(|(n, job)| (std::cmp::Reverse(job.priority), n))
                .collect();
            let mut occupied = 0;
            let mut failed = None;
            let mut blocked = BTreeMap::<&String, Prepared>::new();
            let mut launched = 0;
            let mut shared = 0;
            const RETRY: Duration = Duration::from_millis(50);
            while !waiting.is_empty() || occupied > 0 {
                // A competing run may own a key for minutes. Keep other
                // ready jobs runnable, even with a single execution slot.
                let mut visited = BTreeSet::new();
                while occupied < max && failed.is_none() {
                    let Some(&choice @ (_, next)) = waiting.iter().find(|&&(_, n)| {
                        !visited.contains(n)
                            && pipeline.jobs[n].slots.min(max) <= max - occupied
                            && pipeline.jobs[n].needs.iter().all(|d| done.contains_key(d))
                    }) else {
                        break;
                    };
                    visited.insert(next);
                    let job = &pipeline.jobs[next];
                    let inputs = &selected[next];
                    let prior = blocked.remove(next);
                    let waited = prior.is_some();
                    let item = match prior {
                        Some(item) => item,
                        None => Prepared::new(next, job, self.vm, inputs, &done)?,
                    };
                    let mut lock = None;
                    if job.cache {
                        let path = item.path(self.state);
                        let mut product =
                            cache_read(&path).with_context(|| format!("job {next}"))?;
                        if product.is_none() {
                            lock = try_cache_lock(self.state, &item.key)?;
                            if lock.is_none() {
                                if !waited {
                                    eprintln!("{next}: waiting for shared cache key");
                                }
                                blocked.insert(next, item);
                                continue;
                            }
                            product = cache_read(&path).with_context(|| format!("job {next}"))?;
                        }
                        if let Some(product) = product {
                            let label = if waited {
                                shared += 1;
                                " after waiting"
                            } else {
                                ""
                            };
                            eprintln!(
                                "{next}: cache hit{label} in {:.3} ms",
                                item.since.elapsed().as_secs_f64() * 1000.0
                            );
                            done.insert(next.clone(), product);
                            waiting.remove(&choice);
                            continue;
                        }
                    }
                    waiting.remove(&choice);
                    let send = send.clone();
                    scope.spawn(move || {
                        let result = self
                            .job(next, job, inputs, item, lock)
                            .with_context(|| format!("job {next}"));
                        let _ = send.send((next, result));
                    });
                    occupied += job.slots.min(max);
                    launched += 1;
                }
                if occupied == 0 {
                    if failed.is_none() && !blocked.is_empty() {
                        thread::sleep(RETRY);
                        continue;
                    }
                    break;
                }
                let (name, result) = if occupied < max && !blocked.is_empty() && failed.is_none() {
                    match receive.recv_timeout(RETRY) {
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        other => other?,
                    }
                } else {
                    receive.recv()?
                };
                occupied -= pipeline.jobs[name].slots.min(max);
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
            if let Some(e) = failed {
                return Err(e);
            }
            ensure!(
                done.len() == pipeline.jobs.len(),
                "scheduler stopped before all jobs finished"
            );
            eprintln!(
                "{} cache hits ({shared} shared), {launched} executed",
                done.len() - launched
            );
            Ok(done)
        })
    }
}
const HELP: &str = "zipci <run|plan|check|graph> [--pipeline FILE] [--target JOB] [--repo DIR] [--rev COMMIT]\n  run and plan require --profile FILE and accept --state DIR\n  run also accepts --jobs N --artifacts DIR\nzipci guest\nzipci fingerprint FILE [FILE ...]";
fn cli() -> Result<()> {
    let mut args = env::args().skip(1);
    let Some(action) = args.next() else {
        println!("{HELP}");
        return Ok(());
    };
    if action == "--help" || action == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if action == "--version" {
        println!("zipci {}", env!("CARGO_PKG_VERSION"));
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
        matches!(action.as_str(), "run" | "plan" | "check" | "graph"),
        "{HELP}"
    );
    let mut cfg = BTreeMap::new();
    while let Some(k) = args.next() {
        ensure!(
            matches!(
                k.as_str(),
                "--target"
                    | "--pipeline"
                    | "--repo"
                    | "--rev"
                    | "--profile"
                    | "--state"
                    | "--jobs"
                    | "--artifacts"
            ),
            "unknown flag {k}"
        );
        let v = args.next().with_context(|| format!("{k} needs a value"))?;
        ensure!(cfg.insert(k.clone(), v).is_none(), "duplicate flag {k}");
    }
    let repo = Repository::open(
        Path::new(cfg.get("--repo").map_or(".", String::as_str)),
        cfg.get("--rev").map_or("HEAD", String::as_str),
    )?;
    let mut pipeline = match cfg.get("--pipeline") {
        Some(file) => Pipeline::parse(&fs::read_to_string(file)?)?,
        None => repo.config()?,
    };
    if let Some(target) = cfg.get("--target") {
        ensure!(
            pipeline.jobs.contains_key(target),
            "unknown target {target}"
        );
        let mut pending = vec![target.clone()];
        let mut required = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if required.insert(name.clone()) {
                pending.extend(pipeline.jobs[&name].needs.iter().cloned());
            }
        }
        pipeline.jobs.retain(|name, _| required.contains(name));
    }
    if action == "graph" {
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
    if action == "check" {
        for (name, job) in &pipeline.jobs {
            repo.select(&job.inputs)
                .with_context(|| format!("job {name}"))?;
        }
        println!("{} jobs valid for {}", pipeline.jobs.len(), repo.commit);
        return Ok(());
    }
    let profile = Profile::load(Path::new(
        cfg.get("--profile").context("--profile required")?,
    ))?;
    let max = cfg
        .get("--jobs")
        .map(|n| n.parse())
        .transpose()?
        .unwrap_or(2);
    ensure!((1..=64).contains(&max), "--jobs must be 1–64");
    let state: PathBuf = if let Some(s) = cfg.get("--state") {
        s.into()
    } else {
        PathBuf::from(env::var_os("HOME").context("HOME is unset; specify --state")?)
            .join(".cache/zipci")
    };
    if action == "plan" {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan(&repo, &profile, &state, &pipeline)?)?
        );
        return Ok(());
    }
    fs::create_dir_all(state.join("objects"))?;
    let state = state.canonicalize()?;
    let scratch = tempfile::Builder::new().prefix("run-").tempdir_in(&state)?;
    let start = Instant::now();
    eprintln!("commit: {}", repo.commit);
    let run = Run {
        repo: &repo,
        vm: &profile,
        state: &state,
        scratch: scratch.path(),
    };
    let done = run.all(&pipeline, max)?;
    if let Some(a) = cfg.get("--artifacts") {
        let dest = Path::new(a);
        fs::create_dir(dest).context("--artifacts must name a new directory")?;
        for (n, p) in &done {
            wire::copy_tree(&p.path, &dest.join(n))?;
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
        eprintln!("zipci: {e:#}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let report = plan(&repo, &fake, state.path(), &config)?;
        assert_eq!(report["jobs"]["a"]["status"], "miss");
        assert_eq!(report["jobs"]["b"]["status"], "pending");
        let scratch = tempfile::tempdir_in(state.path())?;
        let r = Run {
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
        let report = plan(&repo, &fake, state.path(), &config)?;
        assert_eq!(report["jobs"]["a"]["status"], "hit");
        assert_eq!(report["jobs"]["b"]["status"], "hit");
        fs::write(p.join("selected"), "v2")?;
        git(p, &["add", "selected"])?;
        commit("change input")?;
        execute("v2")?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 5);
        let done = r.all(&config, 2)?;
        fs::write(done["a"].path.join("result"), "corrupted")?;
        assert!(plan(&repo, &fake, state.path(), &config).is_err());
        assert!(r.all(&config, 2).is_err());
        assert_eq!(fake.0.load(Ordering::SeqCst), 5);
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
            _: &Path,
            _: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
        ) -> Result<wire::Reply> {
            self.0.send(command.into())?;
            Ok(wire::Reply {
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
            repo: &repo,
            vm: &recorder,
            state: root,
            scratch: root,
        };
        let item = Prepared::new("a", &pipeline.jobs["a"], &recorder, &[], &BTreeMap::new())?;
        let lock = try_cache_lock(root, &item.key)?.unwrap();
        assert!(try_cache_lock(root, &item.key)?.is_none());
        thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| run.all(&pipeline, 1));
            // Always release the lock on timeout, so regressions fail without hanging.
            let first = receive.recv_timeout(Duration::from_secs(5));
            let published = run.job("a", &pipeline.jobs["a"], &[], item, Some(lock))?;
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
