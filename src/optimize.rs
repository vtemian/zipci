//! Preview deterministic sharding and review input/dependency hints on a
//! pinned Git tree. This command never executes the pipeline or connects to a worker.

mod capacity;

use crate::{
    Job, Pipeline, Repository,
    cases::{self, Case, Shards},
    history, name_ok, onboard, path_ok,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const HELP: &str = "zipci client optimize [--repo DIR] [--rev COMMIT] [--pipeline FILE]
    [--target JOB] [--shards N | --shards auto --jobs N --setup-ms M]
    [--state DIR | --connection NAME] [--timings FILE]
    [--apply-hints] [--output FILE.toml] [--dry-run] [--json]

Preview a pipeline without running code. Group declared cases or discovered files
into at most N parallel jobs. Timing JSON maps suite__case names to milliseconds.
Use auto with --target to choose a count for N slots and M ms of setup per shard.
Give case times excluding setup. Auto subtracts setup from local run history.
--apply-hints adds missing inputs and dependency edges. It never removes inputs.
--output writes a new TOML file for review. Existing files are never replaced.";

const MIB: u64 = 1024 * 1024;
// A generated local manifest can repeat selectors across many jobs. Keep
// the tighter bound on timing imports and on automatic Git config loading.
const PIPELINE_LIMIT: u64 = 8 * MIB;

#[derive(Default, Serialize)]
struct Review {
    suggested_inputs: BTreeSet<String>,
    missing_inputs: Vec<String>,
    missing_needs: BTreeSet<String>,
    case_count: usize,
    measured_cases: usize,
    shards: Vec<Shard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<capacity::Decision>,
}

#[derive(Clone, Copy)]
enum Request {
    Fixed(usize),
    Auto(capacity::Budget),
}

#[derive(Serialize)]
struct Shard {
    job: String,
    cases: Vec<String>,
    estimate_ms: Option<u64>,
}

#[derive(Serialize)]
struct Report {
    ok: bool,
    commit: String,
    jobs: BTreeMap<String, Review>,
    applied_hints: bool,
    output: Option<String>,
    created: bool,
}

pub(crate) fn read_pipeline(file: &str) -> Result<Pipeline> {
    Pipeline::from_file(file, &read(file, PIPELINE_LIMIT)?)
}

fn read(file: &str, limit: u64) -> Result<String> {
    let source = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .with_context(|| format!("cannot read {file}"))?;
    let meta = source.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= limit,
        "expected a regular file up to {} MiB",
        limit / MIB
    );
    let mut body = String::new();
    source.take(limit + 1).read_to_string(&mut body)?;
    ensure!(
        body.len() as u64 <= limit,
        "file exceeds {} MiB",
        limit / MIB
    );
    Ok(body)
}

fn tracked(repo: &Repository, path: &str) -> bool {
    if !path_ok(path) || path == "." {
        return false;
    }
    if let Ok(index) = repo
        .tree
        .binary_search_by(|b| b.entry.path.as_str().cmp(path))
    {
        return repo.tree[index].kind == "file";
    }
    let dir = format!("{path}/");
    let index = repo.tree.partition_point(|b| b.entry.path < dir);
    repo.tree
        .get(index)
        .is_some_and(|b| b.entry.path.starts_with(&dir))
}

fn covered(paths: &[String], file: &str) -> bool {
    paths
        .iter()
        .any(|p| p == "." || p == file || file.strip_prefix(p).is_some_and(|s| s.starts_with('/')))
}

fn words(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(|c: char| c.is_whitespace() || "'\";|&()<>=".contains(c))
        .filter(|word| !word.is_empty())
}

fn artifact(word: &str) -> Option<&str> {
    word.strip_prefix("$ZIPCI_DEPS/")
        .or_else(|| word.strip_prefix("${ZIPCI_DEPS}/"))?
        .split('/')
        .next()
}

// Deliberately limited to literal repository paths and common root build files.
// No shell evaluation, lockfile execution, or implicit narrowing of a workspace.
fn review(
    repo: &Repository,
    pipeline: &Pipeline,
    members: &BTreeMap<String, String>,
    name: &str,
    job: &Job,
) -> Review {
    let mut hints = Review::default();
    let mut candidates = BTreeSet::new();
    let mut previous = "";
    for token in words(&job.command) {
        let path_argument = matches!(
            previous,
            "cat" | "cp" | "sort" | "sh" | "bash" | "." | "source"
        );
        previous = token;
        if let Some(id) = artifact(token) {
            let dep = members.get(id).map_or(id, String::as_str);
            if dep != name && pipeline.jobs.contains_key(dep) && !job.needs.iter().any(|n| n == dep)
            {
                hints.missing_needs.insert(dep.to_owned());
            }
            continue;
        }
        let conventional: &[&str] = match token {
            "cargo" | "rustc" => &[
                "Cargo.toml",
                "Cargo.lock",
                "rust-toolchain.toml",
                ".cargo/config.toml",
                "build.rs",
                "src",
            ],
            "npm" | "pnpm" | "yarn" | "node" | "bun" => &[
                "package.json",
                "package-lock.json",
                "pnpm-lock.yaml",
                "pnpm-workspace.yaml",
                "yarn.lock",
                "bun.lock",
                "tsconfig.json",
                "src",
            ],
            "python" | "python3" | "pytest" | "uv" | "pip" => &[
                "pyproject.toml",
                "uv.lock",
                "poetry.lock",
                "requirements.txt",
                "pytest.ini",
                "conftest.py",
                "src",
            ],
            "go" => &[
                "go.mod",
                "go.sum",
                "go.work",
                "go.work.sum",
                "internal",
                "pkg",
                "cmd",
            ],
            _ => &[],
        };
        candidates.extend(conventional.iter().copied());
        let path = token
            .strip_prefix("./")
            .unwrap_or(token)
            .trim_end_matches('/');
        if !path.is_empty()
            && !path.starts_with(['-', '/'])
            && !path.contains(['$', '*', '?', '[', ']', '@', ':'])
            && (path_argument || path.contains(['.', '/']) || token.starts_with("./"))
        {
            candidates.insert(path);
        }
    }
    for path in candidates {
        if tracked(repo, path) {
            hints.suggested_inputs.insert(path.to_owned());
            if (!covered(&job.inputs, path) || job.exclude_inputs.iter().any(|e| e == path))
                && !covered(&hints.missing_inputs, path)
            {
                hints.missing_inputs.push(path.to_owned());
            }
        }
    }
    hints
}

fn schedule(
    suite: &str,
    cases: &[Case],
    job: &mut Job,
    hints: &mut Review,
    request: Option<Request>,
    state: &Path,
    timings: &mut BTreeMap<String, u64>,
) -> Result<()> {
    hints.case_count = cases.len();
    let mut plan = Shards {
        count: match request {
            Some(Request::Fixed(n)) => n,
            _ => 1,
        },
        batch: job.shards.as_ref().is_some_and(|s| s.batch),
        timings_ms: BTreeMap::new(),
    };
    for case in cases {
        let id = format!("{suite}__{}", case.name);
        let duration = timings
            .remove(&id)
            .or_else(|| {
                let elapsed = history::estimate(state, &id)?;
                Some(match request {
                    Some(Request::Auto(budget)) => elapsed.saturating_sub(budget.setup_ms).max(1),
                    _ => elapsed,
                })
            })
            .or_else(|| job.shards.as_ref()?.timings_ms.get(&case.name).copied());
        if let Some(ms) = duration {
            plan.timings_ms.insert(case.name.clone(), ms);
        }
    }
    hints.measured_cases = plan.timings_ms.len();
    if let Some(Request::Auto(budget)) = request {
        let decision = budget.choose(job, cases, &mut plan)?;
        hints.capacity = Some(decision);
    }
    if request.is_some() {
        job.shards = Some(plan);
    } else if job.shards.is_none() {
        for case in cases {
            hints.shards.push(Shard {
                job: format!("{suite}__{}", case.name),
                cases: vec![case.name.clone()],
                estimate_ms: plan.timings_ms.get(&case.name).copied(),
            });
        }
        return Ok(());
    }
    let frozen = job.shards.as_ref().unwrap();
    hints.measured_cases = cases
        .iter()
        .filter(|case| frozen.timings_ms.contains_key(&case.name))
        .count();
    for (index, group) in frozen.assign(cases)?.into_iter().enumerate() {
        hints.shards.push(Shard {
            job: format!("{suite}__shard_{}", index + 1),
            cases: group
                .indexes
                .iter()
                .map(|&i| cases[i].name.clone())
                .collect(),
            estimate_ms: (group.estimate_ms > 0).then_some(group.estimate_ms),
        });
    }
    Ok(())
}

fn validate(repo: &Repository, mut pipeline: Pipeline) -> Result<BTreeMap<String, String>> {
    let suites = cases::expand(&mut pipeline, repo)?;
    pipeline.validate()?;
    repo.selections(&pipeline)?;
    let mut members = BTreeMap::new();
    for (name, children) in suites {
        for child in children {
            members.insert(child, name.clone());
        }
    }
    Ok(members)
}

fn optimize(args: Vec<String>) -> Result<Report> {
    let mut cfg = BTreeMap::new();
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let value = match flag.as_str() {
            "--apply-hints" | "--dry-run" | "--json" => String::new(),
            "--repo" | "--rev" | "--pipeline" | "--output" | "--shards" | "--target"
            | "--timings" | "--connection" | "--state" | "--jobs" | "--setup-ms" => args
                .next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .with_context(|| format!("missing value for {flag}"))?,
            _ => bail!("unknown option {flag}"),
        };
        ensure!(
            cfg.insert(flag.clone(), value).is_none(),
            "duplicate option {flag}"
        );
    }
    ensure!(
        !(cfg.contains_key("--state") && cfg.contains_key("--connection")),
        "use --connection or --state"
    );
    let repo = Repository::open(
        Path::new(cfg.get("--repo").map_or(".", String::as_str)),
        cfg.get("--rev").map_or("HEAD", String::as_str),
    )?;
    onboard::select(&mut cfg, &repo.path)?;
    let state = match cfg.get("--state") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var_os("HOME").context("HOME is unset, specify --state")?)
            .join(".cache/zipci"),
    };
    let pipeline = match cfg.get("--pipeline") {
        Some(file) => read_pipeline(file)?,
        None => repo.config()?,
    };
    let members = validate(&repo, pipeline.clone())?;
    let shards = cfg.get("--shards").map(String::as_str);
    ensure!(
        shards == Some("auto") || !(cfg.contains_key("--jobs") || cfg.contains_key("--setup-ms")),
        "--jobs and --setup-ms require --shards auto"
    );
    let mut timings = match cfg.get("--timings") {
        Some(file) => {
            ensure!(shards.is_some(), "--timings requires --shards");
            let values: BTreeMap<String, u64> = serde_json::from_str(&read(file, MIB)?)?;
            ensure!(
                values.len() <= 4096
                    && values
                        .iter()
                        .all(|(name, ms)| name_ok(name) && (1..=history::MAX_MS).contains(ms)),
                "expected suite__case names and positive milliseconds up to one day"
            );
            values
        }
        None => BTreeMap::new(),
    };
    let mut candidate = pipeline.clone();
    let mut report = Report {
        ok: true,
        commit: repo.commit.clone(),
        jobs: BTreeMap::new(),
        applied_hints: cfg.contains_key("--apply-hints"),
        output: cfg.get("--output").cloned(),
        created: false,
    };
    for (name, job) in &mut candidate.jobs {
        if cfg.get("--target").is_some_and(|target| target != name) {
            continue;
        }
        let hints = review(&repo, &pipeline, &members, name, job);
        if report.applied_hints {
            ensure!(
                !hints
                    .missing_inputs
                    .iter()
                    .any(|p| job.exclude_inputs.contains(p)),
                "{name}: a suggested input is explicitly excluded, review exclude_inputs"
            );
            job.inputs.extend(hints.missing_inputs.iter().cloned());
            job.needs.extend(hints.missing_needs.iter().cloned());
        }
        report.jobs.insert(name.clone(), hints);
    }
    ensure!(!report.jobs.is_empty(), "unknown target job");
    // Applied dependency hints can change which jobs compete with the suite.
    let request = match shards {
        Some("auto") => Some(Request::Auto(capacity::Budget::read(
            &cfg, &candidate, &members, &state,
        )?)),
        Some(value) => {
            let count = value
                .parse::<usize>()
                .context("expected 1–64 shards or auto")?;
            ensure!((1..=64).contains(&count), "expected 1–64 shards");
            Some(Request::Fixed(count))
        }
        None => None,
    };
    for (name, hints) in &mut report.jobs {
        let job = candidate.jobs.get_mut(name).unwrap();
        let cases = match &job.discover {
            Some(discover) => discover.collect(&repo, name, 4096)?,
            None => job.cases.clone(),
        };
        if !cases.is_empty() {
            schedule(name, &cases, job, hints, request, &state, &mut timings)?;
        }
    }
    ensure!(
        request.is_none() || report.jobs.values().any(|r| r.case_count > 0),
        "--shards requires a selected suite with cases or discover"
    );
    ensure!(
        timings.is_empty(),
        "unrecognized case identifiers in --timings"
    );
    let body = toml::to_string(&candidate)?;
    ensure!(
        body.len() as u64 <= PIPELINE_LIMIT,
        "candidate exceeds {} MiB",
        PIPELINE_LIMIT / MIB
    );
    let proposed = validate(&repo, Pipeline::parse(&body)?)?;
    // Check *all* consumers, including those outside --target. The graph
    // remains valid even when grouping changes an artifact's directory.
    if members != proposed {
        for (name, job) in &pipeline.jobs {
            for id in words(&job.command).filter_map(artifact) {
                ensure!(
                    !members.contains_key(id) || proposed.contains_key(id),
                    "{name} reads artifacts from {id}, update this path before grouping"
                );
            }
        }
    }
    if let Some(file) = &report.output {
        let path = Path::new(file);
        ensure!(file.ends_with(".toml"), "--output must be a new .toml file");
        if !cfg.contains_key("--dry-run") {
            let dir = path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(dir)?;
            temp.write_all(body.as_bytes())?;
            temp.persist_noclobber(path)
                .context("could not create candidate, choose a new path")?;
            report.created = true;
        }
    }
    Ok(report)
}

pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let json = args.iter().any(|s| s == "--json");
    if args.iter().any(|s| s == "--help" || s == "-h") {
        if json {
            println!("{}", json!({"ok":true,"usage":HELP}));
        } else {
            println!("{HELP}");
        }
        return Ok(());
    }
    let report = optimize(args).inspect_err(|err| {
        if json {
            println!("{}", json!({"ok":false,"error":err.to_string()}));
        }
    })?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        for (name, job) in &report.jobs {
            println!(
                "{name}  {} cases  {} measured",
                job.case_count, job.measured_cases
            );
            if let Some(c) = &job.capacity {
                println!(
                    "  {} shards on {} slots, ~{} ms longest including setup, {} unmeasured independent jobs",
                    c.count, c.budget.jobs, c.longest_ms, c.budget.unmeasured_jobs
                );
            }
            if !job.missing_inputs.is_empty() {
                println!("  missing inputs  {}", job.missing_inputs.join(", "));
            }
            if !job.missing_needs.is_empty() {
                println!(
                    "  missing needs   {}",
                    job.missing_needs
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            for shard in &job.shards {
                let ms = shard
                    .estimate_ms
                    .map(|n| format!("  ~{n} ms"))
                    .unwrap_or_default();
                println!("  {}{ms}  {}", shard.job, shard.cases.join(", "));
            }
        }
        if report.created {
            println!("Wrote {}", report.output.unwrap());
        } else {
            println!("Preview only");
        }
    }
    Ok(())
}
