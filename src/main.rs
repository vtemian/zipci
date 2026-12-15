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
        let mut done = BTreeSet::new();
        while done.len() != p.jobs.len() {
            let ready: Vec<_> = p
                .jobs
                .iter()
                .filter(|(n, j)| !done.contains(*n) && j.needs.iter().all(|d| done.contains(d)))
                .map(|(n, _)| n.clone())
                .collect();
            ensure!(!ready.is_empty(), "pipeline contains a dependency cycle");
            done.extend(ready);
        }
        Ok(p)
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
        let mut found = vec![false; paths.len()];
        let mut blobs = Vec::new();
        for b in &self.tree {
            let mut selected = false;
            for (i, p) in paths.iter().enumerate() {
                if p == "."
                    || &b.entry.path == p
                    || b.entry
                        .path
                        .strip_prefix(p)
                        .is_some_and(|s| s.starts_with('/'))
                {
                    selected = true;
                    found[i] = true;
                }
            }
            if selected {
                ensure!(
                    b.kind == "file" && path_ok(&b.entry.path),
                    "unsupported input: {:?}",
                    b.entry.path
                );
                blobs.push(b);
            }
        }
        for (p, found) in paths.iter().zip(found) {
            ensure!(found, "input matched no tracked files: {p:?}");
        }
        blobs.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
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
        b"zipci:v1".as_slice(),
        name.as_bytes(),
        profile.as_bytes(),
        &serde_json::to_vec(j)?,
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
    let digest = match fs::read_to_string(p.join("digest")) {
        Ok(v) => v.trim().to_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !p.exists() => return Ok(None),
        Err(e) => return Err(e).context("cannot read cache record"),
    };
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "malformed cache record"
    );
    let path = p.join("outputs");
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "cache outputs are missing"
    );
    Ok(Some(Product { path, digest }))
}
struct Run<'a> {
    repo: &'a Repository,
    vm: &'a dyn Executor,
    state: &'a Path,
    scratch: &'a Path,
}
impl Run<'_> {
    fn job(
        &self,
        n: &str,
        job: &Job,
        inputs: &[&Blob],
        deps: BTreeMap<String, Product>,
    ) -> Result<Product> {
        let t = Instant::now();
        let key = cache_key(n, job, self.vm.identity(), inputs, &deps)?;
        let cache_dir = self.state.join("objects").join(&key);
        if let Some(p) = if job.cache {
            cache_read(&cache_dir)?
        } else {
            None
        } {
            eprintln!(
                "{n}: cache hit in {:.3} ms",
                t.elapsed().as_secs_f64() * 1000.0
            );
            return Ok(p);
        }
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
            let mut waiting: BTreeSet<_> = pipeline.jobs.keys().collect();
            let mut running = 0;
            let mut failed = None;
            while !waiting.is_empty() || running > 0 {
                while running < max && failed.is_none() {
                    let Some(&next) = waiting
                        .iter()
                        .find(|&&n| pipeline.jobs[n].needs.iter().all(|d| done.contains_key(d)))
                    else {
                        break;
                    };
                    waiting.remove(next);
                    let job = &pipeline.jobs[next];
                    let inputs = &selected[next];
                    let deps = job
                        .needs
                        .iter()
                        .map(|n| (n.clone(), done[n].clone()))
                        .collect();
                    let send = send.clone();
                    scope.spawn(move || {
                        let result = self
                            .job(next, job, inputs, deps)
                            .with_context(|| format!("job {next}"));
                        let _ = send.send((next, result));
                    });
                    running += 1;
                }
                if running == 0 {
                    break;
                }
                let (name, result) = receive.recv()?;
                running -= 1;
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
            Ok(done)
        })
    }
}
const HELP: &str = "zipci <run|check> [--repo DIR] [--rev COMMIT]\n  run also requires --profile FILE; options: --state DIR --jobs N --artifacts DIR\nzipci guest\nzipci fingerprint FILE [FILE ...]";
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
    ensure!(action == "run" || action == "check", "{HELP}");
    let mut cfg = BTreeMap::new();
    while let Some(k) = args.next() {
        ensure!(
            matches!(
                k.as_str(),
                "--repo" | "--rev" | "--profile" | "--state" | "--jobs" | "--artifacts"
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
    let pipeline = repo.config()?;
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
        fs::write(p.join("selected"), "v2")?;
        git(p, &["add", "selected"])?;
        commit("change input")?;
        execute("v2")?;
        assert_eq!(fake.0.load(Ordering::SeqCst), 4);
        Ok(())
    }
    #[test]
    fn rejects_cycles() {
        assert!(Pipeline::parse("[jobs.a]\ncommand='true'\ninputs=[]\nneeds=['b']\n[jobs.b]\ncommand='true'\ninputs=[]\nneeds=['a']").is_err());
    }
}
