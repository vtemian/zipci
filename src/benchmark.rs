//! An opt-in driver for the public CLI. Keep observations inside the measured
//! subprocess so parallel trials never share counters or result caches.
use crate::{Executor, Pipeline, Profile, Repository, wire::Entry};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const METRICS: &str = "ZIPCI_BENCHMARK_METRICS";
static INPUT: AtomicU64 = AtomicU64::new(0);
static DISK: AtomicU64 = AtomicU64::new(0);
static OUTPUT: AtomicU64 = AtomicU64::new(0);
static LAUNCHES: AtomicU64 = AtomicU64::new(0);
static SETUP_US: AtomicU64 = AtomicU64::new(0);

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env::var(METRICS).is_ok_and(|v| v == "1"))
}

// Keep the same sealed profile for both sides of a transport comparison.
pub(crate) fn force_inline() -> bool {
    enabled() && env::var("ZIPCI_BENCHMARK_INLINE").is_ok_and(|v| v == "1")
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct GuestTimings {
    pub read: Duration,
    pub verify: Duration,
    pub materialize: Duration,
    pub command: Duration,
}

pub(crate) fn record_guest(t: GuestTimings) {
    // One record per guest. Durations from concurrently running VMs overlap.
    if enabled() {
        eprintln!(
            "guest timings (us): {}",
            json!({
                "read":t.read.as_micros(), "verify":t.verify.as_micros(),
                "materialize":t.materialize.as_micros(), "command":t.command.as_micros(),
            })
        );
    }
}

pub fn sent_sources(entries: &[Entry], from_disk: &[bool]) {
    if enabled() {
        let total: u64 = entries.iter().map(|e| e.size).sum();
        let disk: u64 = entries
            .iter()
            .zip(from_disk)
            .filter(|(_, d)| **d)
            .map(|(e, _)| e.size)
            .sum();
        INPUT.fetch_add(total - disk, Relaxed);
        DISK.fetch_add(disk, Relaxed);
    }
}
pub fn received(entries: &[Entry]) {
    if enabled() {
        OUTPUT.fetch_add(entries.iter().map(|e| e.size).sum(), Relaxed);
    }
}
pub fn vm_launched() {
    if enabled() {
        LAUNCHES.fetch_add(1, Relaxed);
    }
}
pub fn vm_ready(elapsed: Duration) {
    if enabled() {
        SETUP_US.fetch_add(elapsed.as_micros() as u64, Relaxed);
    }
}
// Accumulated host time per named phase. Concurrent jobs overlap, so a
// total can exceed wall time. Disabled runs pay one cached boolean check.
static PHASES: Mutex<BTreeMap<&'static str, (u64, u64)>> = Mutex::new(BTreeMap::new());

pub(crate) struct Span(Option<(&'static str, Instant)>);

pub(crate) fn span(name: &'static str) -> Span {
    Span(enabled().then(|| (name, Instant::now())))
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((name, start)) = self.0.take() {
            if let Ok(mut phases) = PHASES.lock() {
                let row = phases.entry(name).or_default();
                row.0 += start.elapsed().as_micros() as u64;
                row.1 += 1;
            }
        }
    }
}

pub fn add_metrics(summary: &mut Value) {
    if enabled() {
        let phases: BTreeMap<_, _> = PHASES
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|(name, (us, count))| (name, json!({"us":us,"count":count})))
            .collect();
        summary["benchmark"] = json!({
            "phases":phases,
            "input_bytes":INPUT.load(Relaxed),
            "source_disk_bytes":DISK.load(Relaxed),
            "output_bytes":OUTPUT.load(Relaxed),
            "vm_launches":LAUNCHES.load(Relaxed),
            "vm_setup_ms":SETUP_US.load(Relaxed) as f64/1000.0
        });
    }
}

const HELP: &str = r#"zipci client benchmark (--profile FILE [--workers FILE] | --connection NAME)
                       [--allow-remote] [--example | --repo DIR --rev BASE --change REV ...]
                       [--target JOB] [--jobs N] [--pipeline FILE] [--profiles DIR]
                       [--observer FILE] [--bundles DIR] [--batch-helper FILE] [--batch-profile NAME]
                       [--trials N] [--json]
                       [--hardware DESCRIPTION] [--toolchain FILE]
                       [--hourly-usd RATE --utilization FRACTION]
zipci client benchmark --from ZIPCI.json --compare PROVIDER.json [--compare FILE ...] [--json]

Runs trusted jobs including their side effects. A connection replaces --profile.
Each trial starts with an empty private result cache, applies each --change in
order, then repeats the last commit. Default is 3 trials. Use --example for a
throwaway source, lockfile and unrelated-file workload. Comparison is offline."#;

type Options = BTreeMap<String, String>;

pub fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut cfg = Options::new();
    let mut changes = Vec::new();
    let mut comparisons = Vec::new();
    while let Some(k) = args.next() {
        let v = match k.as_str() {
            "--help" | "-h" => {
                if cfg.contains_key("--json") || args.any(|s| s == "--json") {
                    println!("{}", json!({"ok":true,"usage":HELP}));
                } else {
                    println!("{HELP}");
                }
                return Ok(());
            }
            "--example" | "--allow-remote" | "--json" => String::new(),
            "--rev" | "--change" | "--repo" | "--pipeline" | "--target" | "--observer"
            | "--bundles" | "--batch-helper" | "--batch-profile" | "--profile" | "--profiles"
            | "--workers" | "--connection" | "--trials" | "--jobs" | "--toolchain"
            | "--hardware" | "--from" | "--compare" | "--hourly-usd" | "--utilization" => {
                args.next().with_context(|| format!("{k} needs a value"))?
            }
            _ => bail!("unknown benchmark flag {k}"),
        };
        match k.as_str() {
            "--change" => changes.push(v),
            "--compare" => comparisons.push(v),
            _ => ensure!(cfg.insert(k.clone(), v).is_none(), "duplicate flag {k}"),
        }
    }
    let json_mode = cfg.remove("--json").is_some();
    let report = if let Some(path) = cfg.remove("--from") {
        ensure!(
            cfg.is_empty() && changes.is_empty() && !comparisons.is_empty(),
            "--from requires --compare and does not accept execution flags"
        );
        compare(&path, &comparisons)?
    } else {
        ensure!(comparisons.is_empty(), "--compare requires --from");
        measure(cfg, changes)?
    };
    if json_mode {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        print_report(&report);
    }
    Ok(())
}

fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

// Build the fixture entirely under the private trial root. Avoid ambient
// hooks, signing, text conversion and index redirects for reproducible IDs.
fn example(root: &Path) -> Result<Vec<String>> {
    fs::create_dir(root)?;
    let git = |args: &[&str]| -> Result<String> {
        let mut git = Command::new("git");
        for (k, _) in env::vars_os() {
            if k.as_encoded_bytes().starts_with(b"GIT_") {
                git.env_remove(k);
            }
        }
        let out = git
            .current_dir(root)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "ZipCI")
            .env("GIT_AUTHOR_EMAIL", "benchmark@example.invalid")
            .env("GIT_COMMITTER_NAME", "ZipCI")
            .env("GIT_COMMITTER_EMAIL", "benchmark@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()?;
        ensure!(out.status.success(), "failed to create benchmark example");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "--template=", "--object-format=sha1"])?;
    fs::write(
        root.join("zipci.toml"),
        r#"[jobs.build]
command = 'cat input.txt > "$ZIPCI_OUT/value"'
inputs = ["input.txt"]
cache = true

[jobs.deps]
command = 'cat deps.lock > "$ZIPCI_OUT/value"'
inputs = ["deps.lock"]
cache = true

[jobs.test]
command = 'cat "$ZIPCI_DEPS/build/value" "$ZIPCI_DEPS/deps/value" > "$ZIPCI_OUT/value"'
inputs = []
needs = ["build","deps"]
cache = true
"#,
    )?;
    fs::write(root.join("deps.lock"), "dep=1\n")?;
    let mut revisions = Vec::new();
    for (name, data) in [
        ("input.txt", "first\n"),
        ("input.txt", "second\n"),
        ("deps.lock", "dep=2\n"),
        ("README", "unrelated\n"),
    ] {
        fs::write(root.join(name), data)?;
        git(&["add", "--all"])?;
        git(&["commit", "-qm", name])?;
        revisions.push(git(&["rev-parse", "HEAD"])?);
    }
    Ok(revisions)
}

fn pipeline(repo: &Repository, cfg: &Options) -> Result<Pipeline> {
    let mut p = match cfg.get("--pipeline") {
        Some(file) => Pipeline::from_file(file, &fs::read_to_string(file)?)?,
        None => repo.config()?,
    };
    let suites = crate::cases::expand(&mut p, repo)?;
    p.validate()?;
    if let Some(name) = cfg.get("--batch-profile") {
        p.batch_profile(name)?;
    }
    if let Some(target) = cfg.get("--target") {
        ensure!(
            p.jobs.contains_key(target) || suites.contains_key(target),
            "unknown target"
        );
        let mut pending = suites
            .get(target)
            .cloned()
            .unwrap_or_else(|| vec![target.clone()]);
        let mut keep = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if keep.insert(name.clone()) {
                pending.extend(p.jobs[&name].needs.iter().cloned());
            }
        }
        p.jobs.retain(|name, _| keep.contains(name));
    }
    repo.selections(&p)?;
    Ok(p)
}

fn snapshots(p: &Pipeline, cfg: &Options) -> Result<BTreeMap<String, String>> {
    let mut ids = BTreeMap::new();
    let default = Profile::load(Path::new(
        cfg.get("--profile")
            .context("--profile or --connection required")?,
    ))?;
    ids.insert("".into(), sha(default.identity().as_bytes()));
    for name in p.jobs.values().filter_map(|j| j.profile.as_ref()) {
        if ids.contains_key(name) {
            continue;
        }
        let root = Path::new(
            cfg.get("--profiles")
                .context("named profile requires --profiles")?,
        )
        .canonicalize()?;
        let path = root.join(name).join("profile.toml").canonicalize()?;
        ensure!(path.starts_with(&root), "profile outside --profiles");
        ids.insert(
            name.clone(),
            sha(Profile::load(&path)?.identity().as_bytes()),
        );
    }
    Ok(ids)
}

// RUSAGE_CHILDREN includes the completed CLI and its waited descendants.
// SSH worker CPU does not belong to this measurement.
fn child_cpu_ms() -> Result<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes a complete rusage on success.
    let u = unsafe {
        if libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        usage.assume_init()
    };
    Ok([u.ru_stime, u.ru_utime]
        .iter()
        .map(|t| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0)
        .sum())
}

#[derive(Deserialize)]
struct Runner {
    commit: String,
    passed: bool,
    elapsed_ms: u64,
    executed: usize,
    hits: usize,
    executor_calls: usize,
    batches: usize,
    jobs: BTreeMap<String, JobTiming>,
    benchmark: Metrics,
}
#[derive(Deserialize)]
struct Metrics {
    input_bytes: u64,
    #[serde(default)]
    source_disk_bytes: u64,
    output_bytes: u64,
    vm_launches: u64,
    vm_setup_ms: f64,
}
#[derive(Serialize, Deserialize)]
struct JobTiming {
    status: String,
    digest: String,
    elapsed_ms: u64,
    start_ms: Option<u64>,
    #[serde(default)]
    queue_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_elapsed_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Sample {
    trial: usize,
    phase: String,
    commit: String,
    passed: bool,
    wall_ms: f64,
    output_sha256: String,
    jobs: BTreeMap<String, JobTiming>,
    executed: usize,
    hits: usize,
    // Version 1 reports written before adaptive execution omit both fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    executor_calls: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batches: Option<usize>,
    scheduler_ms: u64,
    critical_path_ms: u64,
    local_cpu_ms: f64,
    input_bytes: u64,
    #[serde(default)]
    source_disk_bytes: u64,
    output_bytes: u64,
    vm_launches: Option<u64>,
    vm_setup_ms: Option<f64>,
    estimated_usd: Option<f64>,
}

#[derive(Serialize, Deserialize)]
struct Report {
    version: u32,
    provider: String,
    zipci_version: String,
    hardware: Option<String>,
    toolchain_sha256: Option<String>,
    workload_sha256: String,
    snapshot_sha256: BTreeMap<String, String>,
    trials: usize,
    revisions: Vec<String>,
    jobs: usize,
    remote: bool,
    hourly_usd: Option<f64>,
    utilization: Option<f64>,
    samples: Vec<Sample>,
}

fn outputs(jobs: &BTreeMap<String, JobTiming>) -> Result<String> {
    let artifacts: BTreeMap<_, _> = jobs.iter().map(|(name, j)| (name, &j.digest)).collect();
    Ok(sha(&serde_json::to_vec(&artifacts)?))
}

fn timed(
    cfg: &Options,
    state: &Path,
    report: &Report,
    p: &Pipeline,
    trial: usize,
    phase: String,
    commit: &str,
) -> Result<Sample> {
    let out = state.join(format!("{phase}.json"));
    let mut child = Command::new(env::current_exe()?);
    child
        .args(["client", "run", "--rev", commit])
        .arg("--state")
        .arg(state)
        .arg("--report")
        .arg(&out)
        .env(METRICS, "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (flag, value) in cfg {
        child.arg(flag).arg(value);
    }
    let before = child_cpu_ms()?;
    let start = Instant::now();
    let status = child.status()?;
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    let local_cpu_ms = (child_cpu_ms()? - before).max(0.0);
    ensure!(
        status.success(),
        "trial {trial} {phase} failed ({status}). Run the target with zipci client run to inspect private logs"
    );
    let mut result: Runner = serde_json::from_slice(&fs::read(out)?)?;
    ensure!(
        result.passed && result.commit == commit && result.jobs.keys().eq(p.jobs.keys()),
        "incomplete or mismatched run"
    );
    let mut path = BTreeMap::new();
    let mut finished = BTreeMap::new();
    for name in p.order()? {
        let job = result.jobs.get_mut(name).unwrap();
        let needs = &p.jobs[name].needs;
        let longest = needs
            .iter()
            .map(|dep| path[dep.as_str()])
            .max()
            .unwrap_or(0u64);
        let ready = needs
            .iter()
            .map(|dep| finished[dep.as_str()])
            .max()
            .unwrap_or(0u64);
        // Hits have no execution start. Report only execution on the longest
        // dependency chain. Scheduler wait includes cache lookup and dispatch.
        let (weight, finish) = if let Some(begin) = job.start_ms {
            job.queue_ms = Some(begin.saturating_sub(ready));
            (job.elapsed_ms, begin + job.elapsed_ms)
        } else {
            (0, ready)
        };
        path.insert(name, longest + weight);
        finished.insert(name, finish);
    }
    let metrics = result.benchmark;
    let measured = !report.remote || result.executed == 0;
    let estimated_usd = report
        .hourly_usd
        .zip(report.utilization)
        .map(|(rate, util)| wall_ms / 3_600_000.0 * rate / util);
    ensure!(
        estimated_usd.is_none_or(f64::is_finite),
        "invalid cost estimate"
    );
    Ok(Sample {
        trial,
        phase,
        commit: commit.to_owned(),
        passed: true,
        wall_ms,
        local_cpu_ms,
        estimated_usd,
        output_sha256: outputs(&result.jobs)?,
        jobs: result.jobs,
        executed: result.executed,
        hits: result.hits,
        executor_calls: Some(result.executor_calls),
        batches: Some(result.batches),
        scheduler_ms: result.elapsed_ms,
        critical_path_ms: path.into_values().max().unwrap_or(0),
        input_bytes: metrics.input_bytes,
        source_disk_bytes: metrics.source_disk_bytes,
        output_bytes: metrics.output_bytes,
        vm_launches: measured.then_some(metrics.vm_launches),
        vm_setup_ms: measured.then_some(metrics.vm_setup_ms),
    })
}

fn phase_name(index: usize, count: usize) -> String {
    if index == 0 {
        "cold".into()
    } else if index == count {
        "warm".into()
    } else {
        format!("change-{index}")
    }
}

fn measure(mut cfg: Options, changes: Vec<String>) -> Result<Value> {
    let temp = tempfile::Builder::new()
        .prefix("zipci-bench-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path();
    let trials: usize = cfg.remove("--trials").as_deref().unwrap_or("3").parse()?;
    ensure!((1..=100).contains(&trials), "--trials must be 1–100");
    ensure!(changes.len() <= 32, "at most 32 changes");
    let hardware = cfg.remove("--hardware");
    ensure!(
        hardware.as_ref().is_none_or(|s| valid_label(s)),
        "invalid hardware description"
    );
    let toolchain_sha256 = cfg
        .remove("--toolchain")
        .map(|f| crate::trace::fingerprint(Path::new(&f)))
        .transpose()?;
    let hourly_usd = cfg
        .remove("--hourly-usd")
        .map(|n| n.parse::<f64>())
        .transpose()?;
    let utilization = cfg
        .remove("--utilization")
        .map(|n| n.parse::<f64>())
        .transpose()?;
    if hourly_usd.is_some() || utilization.is_some() {
        ensure!(
            hardware.is_some()
                && hourly_usd.is_some_and(|n| n.is_finite() && n > 0.0)
                && utilization.is_some_and(|n| n > 0.0 && n <= 1.0),
            "cost estimates require --hardware, positive --hourly-usd and --utilization in (0,1]"
        );
    }
    let remote = cfg.contains_key("--workers") || cfg.contains_key("--connection");
    let allow = cfg.remove("--allow-remote").is_some();
    ensure!(
        !remote || allow,
        "worker execution sends inputs and may incur costs. Review the worker and pass --allow-remote"
    );
    let fixture = cfg.remove("--example").is_some();
    let refs = if fixture {
        ensure!(
            changes.is_empty()
                && ["--rev", "--repo", "--pipeline", "--target"]
                    .iter()
                    .all(|k| !cfg.contains_key(*k)),
            "--example supplies the repo, pipeline, targets and revisions"
        );
        let dir = root.join("example");
        cfg.insert("--repo".into(), dir.to_string_lossy().into());
        example(&dir)?
    } else {
        let base = cfg.remove("--rev").unwrap_or_else(|| "HEAD".into());
        std::iter::once(base).chain(changes).collect()
    };
    let repo_path = Path::new(cfg.get("--repo").map_or(".", String::as_str)).canonicalize()?;
    crate::onboard::select(&mut cfg, &repo_path)?;
    cfg.remove("--connection");
    cfg.remove("--state");
    let pool = if let Some(path) = cfg.get_mut("--workers") {
        let pool = crate::workers::Pool::load(Path::new(path))?;
        // Never allow workers to populate a production input-cache directory.
        let mut inventory: toml::Value = toml::from_str(&fs::read_to_string(&*path)?)?;
        for worker in inventory["workers"]
            .as_array_mut()
            .context("missing workers")?
        {
            worker
                .as_table_mut()
                .context("invalid worker")?
                .remove("input_cache");
        }
        let private = root.join("workers.toml");
        fs::write(&private, toml::to_string(&inventory)?)?;
        *path = private.to_string_lossy().into();
        Some(pool)
    } else {
        None
    };
    if let Some(path) = cfg.get_mut("--pipeline") {
        let private = root.join(if path.ends_with(".yml") || path.ends_with(".yaml") {
            "pipeline.yaml"
        } else {
            "pipeline.toml"
        });
        fs::copy(&*path, &private)?;
        *path = private.to_string_lossy().into();
    }
    let jobs = cfg
        .get("--jobs")
        .map(|n| n.parse::<usize>())
        .transpose()?
        .unwrap_or_else(|| pool.as_ref().map_or(2, crate::workers::Pool::limit));
    ensure!((1..=64).contains(&jobs), "--jobs must be 1–64");
    let mut revisions = Vec::new();
    let mut graph = None;
    let mut workload_sha256 = String::new();
    for revision in refs {
        let repo = Repository::open(&repo_path, &revision)?;
        if fixture {
            ensure!(repo.commit == revision, "unexpected example repository");
        }
        let p = pipeline(&repo, &cfg)?;
        let digest = sha(&serde_json::to_vec(&p)?);
        if graph.is_none() {
            if let Some(pool) = &pool {
                pool.check(&p)?;
            }
            workload_sha256 = digest;
            graph = Some(p);
        } else {
            ensure!(
                digest == workload_sha256,
                "job graph or test selection changed. Use a fixed --pipeline"
            );
        }
        ensure!(
            !revisions.contains(&repo.commit),
            "--change requires distinct commits"
        );
        revisions.push(repo.commit);
    }
    let p = graph.context("missing workload")?;
    let snapshot_sha256 = snapshots(&p, &cfg)?;
    let mut report = Report {
        version: 1,
        provider: "zipci".into(),
        zipci_version: env!("CARGO_PKG_VERSION").into(),
        hardware,
        toolchain_sha256,
        workload_sha256,
        snapshot_sha256,
        trials,
        revisions,
        jobs,
        remote,
        hourly_usd,
        utilization,
        samples: Vec::new(),
    };
    let count = report.revisions.len();
    for trial in 1..=trials {
        let state = tempfile::tempdir_in(root)?;
        for index in 0..=count {
            let commit = &report.revisions[index.min(count - 1)];
            let sample = timed(
                &cfg,
                state.path(),
                &report,
                &p,
                trial,
                phase_name(index, count),
                commit,
            )?;
            ensure!(
                snapshots(&p, &cfg)? == report.snapshot_sha256,
                "snapshot identity changed"
            );
            if fixture {
                // Invalidations alone cannot catch stale or incorrect results.
                let expected_dir = tempfile::tempdir_in(root)?;
                let input = if index == 0 { "first\n" } else { "second\n" };
                let deps = if index < 2 { "dep=1\n" } else { "dep=2\n" };
                let joined = format!("{input}{deps}");
                for (name, data) in [("build", input), ("deps", deps), ("test", &joined)] {
                    fs::write(expected_dir.path().join("value"), data)?;
                    ensure!(
                        sample.jobs[name].digest == crate::wire::tree_digest(expected_dir.path())?,
                        "incorrect example output for {name} during {}",
                        sample.phase
                    );
                }
                let executed: Vec<_> = sample
                    .jobs
                    .iter()
                    .filter(|(_, job)| job.status == "executed")
                    .map(|(n, _)| n.as_str())
                    .collect();
                let expected: &[&str] = match index {
                    0 => &["build", "deps", "test"],
                    1 => &["build", "test"],
                    2 => &["deps", "test"],
                    _ => &[],
                };
                ensure!(
                    executed == expected,
                    "unexpected cache invalidation during {}",
                    sample.phase
                );
            }
            if index == count && p.jobs.values().all(|j| j.cache) {
                ensure!(
                    sample.executed == 0 && sample.vm_launches == Some(0),
                    "fully cacheable repeat did not avoid execution"
                );
            }
            report.samples.push(sample);
        }
    }
    validate(&report)?;
    let mut out = serde_json::to_value(&report)?;
    out["summary"] = Value::Array(summary(&report));
    Ok(out)
}

fn valid_label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}
fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// One executor call may run several jobs. Only complete, internally
// consistent memberships can justify fewer VM starts than executed jobs.
fn validate_dispatches(sample: &Sample) -> Result<usize> {
    let mut groups = BTreeMap::new();
    let mut singles = 0;
    for job in sample.jobs.values() {
        match (job.batch_id, job.batch_size) {
            (None, None) if job.batch_elapsed_ms.is_none() => {
                singles += usize::from(job.status == "executed")
            }
            (Some(id), Some(size @ 2..=8)) if job.status == "executed" => {
                let (expected, elapsed, seen) =
                    groups.entry(id).or_insert((size, job.batch_elapsed_ms, 0));
                ensure!(
                    *expected == size && *elapsed == job.batch_elapsed_ms,
                    "conflicting batch metadata"
                );
                *seen += 1;
            }
            _ => bail!("invalid batch membership"),
        }
    }
    let calls = singles + groups.len();
    ensure!(
        groups
            .iter()
            .all(|(id, (expected, _, seen))| (1..=calls).contains(id) && expected == seen),
        "invalid batch ID or incomplete batch"
    );
    match (sample.executor_calls, sample.batches) {
        (None, None) if groups.is_empty() => (),
        (Some(n), Some(b)) if n == calls && b == groups.len() => (),
        _ => bail!("inconsistent executor call or batch count"),
    }
    Ok(calls)
}

fn validate(report: &Report) -> Result<()> {
    let count = report.revisions.len();
    ensure!(
        report.version == 1
            && report.provider == "zipci"
            && hex(&report.workload_sha256, 64)
            && report.toolchain_sha256.as_ref().is_none_or(|s| hex(s, 64))
            && !report.snapshot_sha256.is_empty()
            && report.snapshot_sha256.values().all(|s| hex(s, 64))
            && (1..=64).contains(&report.jobs)
            && (1..=100).contains(&report.trials)
            && (1..=33).contains(&count)
            && report.samples.len() == (count + 1) * report.trials
            && report.revisions.iter().all(|s| hex(s, 40) || hex(s, 64))
            && report.revisions.iter().collect::<BTreeSet<_>>().len() == count,
        "invalid ZipCI benchmark report"
    );
    let mut verified = BTreeMap::new();
    for (i, s) in report.samples.iter().enumerate() {
        let index = i % (count + 1);
        ensure!(
            s.trial == i / (count + 1) + 1
                && s.phase == phase_name(index, count)
                && s.commit == report.revisions[index.min(count - 1)]
                && s.passed
                && s.wall_ms.is_finite()
                && s.wall_ms > 0.0
                && !s.jobs.is_empty()
                && s.jobs.keys().eq(report.samples[0].jobs.keys())
                && s.jobs
                    .iter()
                    .all(|(name, job)| crate::name_ok(name) && hex(&job.digest, 64))
                && s.executed == s.jobs.values().filter(|j| j.status == "executed").count()
                && s.hits == s.jobs.values().filter(|j| j.status == "hit").count()
                && s.hits + s.executed == s.jobs.len()
                && s.output_sha256 == outputs(&s.jobs)?,
            "incomplete or inconsistent ZipCI sample {}",
            i + 1
        );
        let calls = validate_dispatches(s)? as u64;
        ensure!(
            if s.executed == 0 {
                s.vm_launches == Some(0)
                    && s.input_bytes == 0
                    && s.source_disk_bytes == 0
                    && s.output_bytes == 0
            } else if report.remote {
                s.vm_launches.is_none() && s.vm_setup_ms.is_none()
            } else {
                s.vm_launches
                    .is_some_and(|n| (calls..=4 * calls).contains(&n))
            },
            "inconsistent VM metrics"
        );
        if let Some(previous) = verified.insert(&s.commit, &s.output_sha256) {
            ensure!(
                *previous == s.output_sha256,
                "outputs for identical commits differ"
            );
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    version: u32,
    provider: String,
    hardware: String,
    workload_sha256: String,
    toolchain_sha256: String,
    samples: Vec<Record>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    trial: usize,
    phase: String,
    commit: String,
    wall_ms: f64,
    passed: bool,
    output_sha256: String,
    run_id: String,
}

fn statistics(mut values: Vec<f64>) -> Value {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    let median = values[(n - 1) / 2] / 2.0 + values[n / 2] / 2.0;
    json!({"median_ms":median,"min_ms":values[0],"max_ms":values[n-1],"trials":n})
}

fn summary(report: &Report) -> Vec<Value> {
    (0..=report.revisions.len())
        .map(|index| {
            let phase = phase_name(index, report.revisions.len());
            let samples: Vec<_> = report.samples.iter().filter(|s| s.phase == phase).collect();
            let mut row = statistics(samples.iter().map(|s| s.wall_ms).collect());
            row["phase"] = json!(phase);
            row["executed"] = json!(samples.iter().map(|s| s.executed).sum::<usize>());
            row["hits"] = json!(samples.iter().map(|s| s.hits).sum::<usize>());
            row["executor_calls"] = json!(
                samples
                    .iter()
                    .map(|s| s.executor_calls.unwrap_or(s.executed))
                    .sum::<usize>()
            );
            row["batches"] = json!(
                samples
                    .iter()
                    .map(|s| s.batches.unwrap_or(0))
                    .sum::<usize>()
            );
            row["vm_launches"] = json!(samples.iter().map(|s| s.vm_launches).sum::<Option<u64>>());
            row
        })
        .collect()
}

fn compare(path: &str, files: &[String]) -> Result<Value> {
    let report: Report = serde_json::from_slice(&fs::read(path)?)?;
    validate(&report)?;
    ensure!(
        report.hardware.as_ref().is_some_and(|s| valid_label(s))
            && report.toolchain_sha256.is_some(),
        "comparison requires a ZipCI report created with --toolchain and --hardware"
    );
    let mut providers = BTreeSet::new();
    let mut evidence = Vec::new();
    let mut rows = summary(&report);
    for file in files {
        let other: Evidence = serde_json::from_slice(&fs::read(file)?)?;
        ensure!(
            matches!(other.provider.as_str(), "github-actions" | "rwx")
                && providers.insert(other.provider.clone()),
            "expected one report per provider (github-actions or rwx)"
        );
        ensure!(
            other.version == 1
                && valid_label(&other.hardware)
                && other.workload_sha256 == report.workload_sha256
                && Some(&other.toolchain_sha256) == report.toolchain_sha256.as_ref()
                && other.samples.len() == report.samples.len(),
            "{} incompatible workload, toolchain or sample count",
            other.provider
        );
        let mut ids = BTreeSet::new();
        let mut observed = BTreeMap::new();
        for r in &other.samples {
            ensure!(
                r.passed
                    && valid_label(&r.run_id)
                    && ids.insert(&r.run_id)
                    && r.wall_ms.is_finite()
                    && r.wall_ms > 0.0
                    && observed.insert((r.trial, &r.phase), r).is_none(),
                "{} invalid, duplicate or unsuccessful run",
                other.provider
            );
        }
        for s in &report.samples {
            ensure!(
                observed
                    .get(&(s.trial, &s.phase))
                    .is_some_and(|r| r.commit == s.commit && r.output_sha256 == s.output_sha256),
                "{} incompatible revision, phase or output at trial {} {}",
                other.provider,
                s.trial,
                s.phase
            );
        }
        for row in &mut rows {
            let durations = other
                .samples
                .iter()
                .filter(|r| row["phase"] == r.phase)
                .map(|r| r.wall_ms)
                .collect();
            let mut stats = statistics(durations);
            let ratio = stats["median_ms"].as_f64().unwrap() / row["median_ms"].as_f64().unwrap();
            ensure!(ratio.is_finite() && ratio > 0.0, "duration out of range");
            stats["provider_over_zipci"] = json!(ratio);
            row[&other.provider] = stats;
        }
        evidence.push(other);
    }
    Ok(
        json!({"version":1,"zipci":report,"evidence":evidence,"summary":rows,
        "source":"operator-supplied results, not independently authenticated"}),
    )
}

fn print_report(report: &Value) {
    println!(
        "{:<12} {:>12} {:>10} {:>10} {:>8} {:>7} {:>7}",
        "phase", "median ms", "min ms", "max ms", "executed", "hits", "VMs"
    );
    for row in report["summary"].as_array().unwrap() {
        println!(
            "{:<12} {:12.2} {:10.2} {:10.2} {:8} {:7} {:>7}",
            row["phase"].as_str().unwrap(),
            row["median_ms"].as_f64().unwrap(),
            row["min_ms"].as_f64().unwrap(),
            row["max_ms"].as_f64().unwrap(),
            row["executed"].as_u64().unwrap(),
            row["hits"].as_u64().unwrap(),
            row["vm_launches"]
                .as_u64()
                .map_or_else(|| "unknown".into(), |n| n.to_string())
        );
        if row["batches"].as_u64().unwrap() > 0 {
            println!(
                "  {} executor calls including {} batches",
                row["executor_calls"], row["batches"]
            );
        }
        for provider in ["github-actions", "rwx"] {
            if let Some(ratio) = row[provider]["provider_over_zipci"].as_f64() {
                println!(
                    "  {provider} median {:.2} ms ({ratio:.2}× ZipCI wall time)",
                    row[provider]["median_ms"].as_f64().unwrap()
                );
            }
        }
    }
    println!("Job and VM counts are totals across trials. Use --json for individual samples.");
    if let Some(source) = report["source"].as_str() {
        println!("{source}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        let commit = "a".repeat(40);
        let digest = "b".repeat(64);
        let sample = |phase: &str, warm: bool| {
            let job = json!({"status":if warm {"hit"} else {"executed"},
                "digest":digest,"elapsed_ms":1});
            let jobs = json!({"a":job,"b":job,"c":job});
            let output = outputs(&serde_json::from_value(jobs.clone()).unwrap()).unwrap();
            json!({
                "trial":1,"phase":phase,"commit":commit,"passed":true,"wall_ms":5.0,
                "output_sha256":output,"jobs":jobs,
                "executed":if warm {0} else {3},"hits":if warm {3} else {0},
                "scheduler_ms":4,"critical_path_ms":1,"local_cpu_ms":1.0,
                "input_bytes":0,"output_bytes":0,"vm_launches":if warm {0} else {3},"vm_setup_ms":0.0
            })
        };
        serde_json::from_value(json!({
            "version":1,"provider":"zipci","zipci_version":"0.2.0","workload_sha256":digest,
            "snapshot_sha256":{"":digest},"trials":1,"revisions":[commit],"jobs":2,"remote":false,
            "samples":[sample("cold",false),sample("warm",true)]
        }))
        .unwrap()
    }

    fn grouped() -> Report {
        let mut r = report();
        let cold = &mut r.samples[0];
        for name in ["a", "b"] {
            let j = cold.jobs.get_mut(name).unwrap();
            j.batch_id = Some(2);
            j.batch_size = Some(2);
            j.batch_elapsed_ms = Some(3);
        }
        cold.vm_launches = Some(2);
        cold.executor_calls = Some(2);
        cold.batches = Some(1);
        r.samples[1].executor_calls = Some(0);
        r.samples[1].batches = Some(0);
        r
    }

    #[test]
    fn legacy_reports_still_require_a_launch_per_executed_job() -> Result<()> {
        let mut r = report();
        validate(&r)?;
        let rows = summary(&r);
        assert_eq!(rows[0]["executor_calls"], 3);
        assert_eq!(rows[0]["batches"], 0);
        r.samples[0].vm_launches = Some(2);
        assert!(validate(&r).is_err());
        Ok(())
    }

    #[test]
    fn grouped_reports_bound_retries_per_call_and_preserve_remote_unknowns() -> Result<()> {
        let mut r = grouped();
        validate(&r)?;
        let rows = summary(&r);
        assert_eq!(rows[0]["executed"], 3);
        assert_eq!(rows[0]["executor_calls"], 2);
        assert_eq!(rows[0]["batches"], 1);
        assert_eq!(rows[1]["executor_calls"], 0);
        for n in [1, 2, 3, 8, 9] {
            r.samples[0].vm_launches = Some(n);
            assert_eq!(validate(&r).is_ok(), (2..=8).contains(&n));
        }
        r.remote = true;
        r.samples[0].vm_launches = None;
        r.samples[0].vm_setup_ms = None;
        validate(&r)
    }

    #[test]
    fn incomplete_or_miscounted_memberships_cannot_reduce_launches() -> Result<()> {
        let original = serde_json::to_value(grouped())?;
        for (field, value) in [
            ("0/batches", json!(0)),
            ("0/executor_calls", json!(null)),
            ("0/executor_calls", json!(1)),
            ("0/jobs/a/batch_size", json!(null)),
            ("0/jobs/a/batch_size", json!(1)),
            ("0/jobs/a/batch_size", json!(3)),
            ("0/jobs/a/batch_id", json!(1)),
            ("0/jobs/a/batch_elapsed_ms", json!(4)),
            ("1/executor_calls", json!(1)),
        ] {
            let mut bad = original.clone();
            *bad.pointer_mut(&format!("/samples/{field}")).unwrap() = value;
            assert!(validate(&serde_json::from_value(bad)?).is_err(), "{field}");
        }
        for (index, id, size) in [(0, 0, 2), (0, 3, 2), (0, 2, 3), (1, 1, 2)] {
            let mut r = grouped();
            for name in ["a", "b"] {
                let j = r.samples[index].jobs.get_mut(name).unwrap();
                j.batch_id = Some(id);
                j.batch_size = Some(size);
            }
            assert!(validate(&r).is_err());
        }
        Ok(())
    }
}
