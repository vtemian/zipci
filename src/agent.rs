//! Only a command-line host can trigger enrollment after local validation.
//! Optional verification sends a fixed example. Project commands never run here.
use crate::{Pipeline, Repository, cases, environment, migration, name_ok, onboard, remote};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const HELP: &str =
    "zipci client onboard [--workflow .github/workflows/ci.yml] [--host SSH_ALIAS [--slots N]]
    [--connection NAME] [--verify] [--cache-job JOB]... [--baked] [--dry-run] [--json]
    [--environment | --no-provision] [--dependencies]
    [--program /usr/bin/zipci] [--profile /srv/zipci/bundle/profile.toml]
Run in a Git repository root. Check an existing pipeline, convert one GitHub
Actions workflow, or create a starter if there are none. Never runs project jobs.
--verify runs built-in jobs twice to check the worker and local cache. With no
--host it uses a saved connection (default unless --connection is provided).
Use --dry-run to inspect without writing files or contacting a worker.
With --host, provision detected toolchains and services on a trusted worker.
Use --slots to set the worker budget (1–64, default 2).
Use --environment for offline migration or --no-provision to keep the default guest.
--dependencies also sends supported committed public lockfiles to the worker.
Use --cache-job only for deterministic jobs and --baked only with a reviewed
snapshot containing the workflow's requested tools and services.";
const DIR: &str = ".github/workflows";
const LIMIT: u64 = 1024 * 1024;

#[derive(Default)]
struct Options<'a> {
    workflow: Option<&'a str>,
    host: Option<&'a str>,
    slots: Option<&'a str>,
    program: Option<&'a str>,
    profile: Option<&'a str>,
    connection: Option<&'a str>,
    verify: bool,
    cache: BTreeSet<&'a str>,
    dry: bool,
    baked: bool,
    environment: bool,
    no_provision: bool,
    dependencies: bool,
}

impl Options<'_> {
    fn automatic(&self) -> bool {
        !self.baked
            && !self.no_provision
            && self.profile.is_none()
            && (self.host.is_some() || self.environment || self.dependencies)
    }
}

fn options(args: &[String]) -> Result<Options<'_>> {
    let mut opts = Options::default();
    let mut seen = BTreeSet::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        ensure!(
            flag == "--cache-job" || seen.insert(flag),
            "duplicate option"
        );
        let mut value = || {
            args.next()
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
                .context("missing option value")
        };
        match flag {
            "--workflow" => opts.workflow = Some(value()?),
            "--host" => {
                let host = value()?;
                ensure!(host != "local", "use a remote SSH alias");
                opts.host = Some(host);
            }
            "--verify" => opts.verify = true,
            "--slots" => opts.slots = Some(value()?),
            "--program" => opts.program = Some(value()?),
            "--profile" => opts.profile = Some(value()?),
            "--connection" => {
                let name = value()?;
                ensure!(name_ok(name), "invalid connection name");
                opts.connection = Some(name);
            }
            "--cache-job" => {
                let job = value()?;
                ensure!(
                    name_ok(job) && opts.cache.insert(job),
                    "invalid or repeated cache job"
                );
            }
            "--dry-run" => opts.dry = true,
            "--baked" => opts.baked = true,
            "--environment" => opts.environment = true,
            "--no-provision" => opts.no_provision = true,
            "--dependencies" => opts.dependencies = true,
            "--json" => (),
            _ => bail!("unknown option, see zipci client onboard --help"),
        }
    }
    if let Some(host) = opts.host {
        remote::validate(
            host,
            opts.program.unwrap_or("/usr/bin/zipci"),
            opts.profile.unwrap_or(onboard::DEFAULT_PROFILE),
            None,
        )?;
    } else {
        ensure!(
            opts.program.is_none() && opts.profile.is_none() && opts.slots.is_none(),
            "--program, --profile and --slots require --host"
        );
    }
    ensure!(
        !(opts.dependencies || opts.environment) || opts.automatic(),
        "--environment and --dependencies conflict with --baked, --profile and --no-provision"
    );
    ensure!(
        !opts.dependencies || opts.host.is_some() || opts.dry,
        "--dependencies requires --host or --dry-run"
    );
    ensure!(
        !opts.environment
            || opts.host.is_some()
            || opts.dry
            || (!opts.verify && opts.connection.is_none()),
        "provisioning a connection requires --host"
    );
    Ok(opts)
}

fn metadata(path: &str) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn discover() -> Result<Vec<String>> {
    for parent in [".github", DIR] {
        let Some(m) = metadata(parent)? else {
            return Ok(vec![]);
        };
        ensure!(m.is_dir(), "expected a real directory at {parent}");
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(DIR)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF8 workflow filename"))?;
        if name.ends_with(".yml") || name.ends_with(".yaml") {
            ensure!(
                !name.chars().any(char::is_control),
                "control character in workflow filename"
            );
            names.push(format!("{DIR}/{name}"));
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) fn read(path: &str) -> Result<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("cannot open configuration as a regular file")?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.len() <= LIMIT,
        "expected a regular file up to 1 MiB"
    );
    let mut data = String::new();
    file.take(LIMIT + 1).read_to_string(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, "configuration exceeds 1 MiB");
    Ok(data)
}

// Never relay a parser excerpt, command, secret expression or environment value
// in the agent report. Return a category and a location where possible.
pub(crate) fn migration_issue(text: &str, err: &anyhow::Error) -> Value {
    let message = format!("{err:#}");
    let mut code = "unsupported_workflow";
    let mut fix =
        "Review runner, steps, dependencies and unsupported settings against the migration guide.";
    for (needle, category, hint) in [
        (
            "expression",
            "expression",
            "Resolve GitHub expressions explicitly. Keep secrets outside the pipeline.",
        ),
        (
            "matrix",
            "matrix",
            "Expand matrix combinations into concrete jobs and review their dependencies.",
        ),
        (
            "pre-commit/action",
            "git_metadata",
            "Use a test command that works without a Git index.",
        ),
        (
            "without --baked",
            "toolchain",
            "Review the requested tools before using --baked with a matching snapshot.",
        ),
        (
            "services require",
            "services",
            "Verify service versions and readiness in a matching snapshot before using --baked.",
        ),
        (
            "unsupported action",
            "action",
            "Replace unsupported actions with equivalent reviewed guest commands.",
        ),
        (
            "numeric",
            "version",
            "Pin a supported numeric tool version in the workflow or review the toolchain manually.",
        ),
        (
            "unknown field `if`",
            "condition",
            "Preserve the conditional behavior before converting the job.",
        ),
        ("Ubuntu runner", "runner", "Choose a Linux-compatible job."),
        ("cycle", "dependency", "Remove cycles in the job graph."),
        (
            "dependency",
            "dependency",
            "Check needs against the job names in this workflow.",
        ),
        (
            "runner variables",
            "runner_variables",
            "Replace runner-specific paths and output handling.",
        ),
    ] {
        if message.contains(needle) {
            (code, fix) = (category, hint);
            break;
        }
    }
    let mut issue = json!({"code":code,"hint":fix});
    if let Some(yaml) = err.downcast_ref::<serde_yaml_ng::Error>() {
        if let Some(loc) = yaml.location() {
            issue["line"] = json!(loc.line());
            issue["column"] = json!(loc.column());
        }
    }
    if let Ok(doc) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text) {
        if let Some(jobs) = doc.get("jobs").and_then(|j| j.as_mapping()) {
            for id in jobs
                .keys()
                .filter_map(|k| k.as_str())
                .filter(|id| name_ok(id))
            {
                if message.starts_with(&format!("job {id:?}"))
                    || message.starts_with(&format!("jobs.{id}:"))
                {
                    issue["job"] = json!(id);
                    break;
                }
            }
        }
    }
    issue
}

fn convert(path: &str, opts: &Options<'_>, out: &mut Value) -> Result<String> {
    let text = read(path)?;
    let source = migration::convert(&text, opts.baked, opts.automatic(), out).map_err(|e| {
        let issue = out
            .pointer("/migration/blockers/0")
            .cloned()
            .unwrap_or_else(|| migration_issue(&text, &e));
        let hint = issue["hint"].as_str().unwrap().to_owned();
        out["issue"] = issue;
        anyhow::anyhow!("workflow requires review. {hint}")
    })?;
    if opts.cache.is_empty() {
        return Ok(source);
    }
    let mut config = toml::from_str::<toml::Table>(&source)?;
    let jobs = config
        .get_mut("jobs")
        .and_then(toml::Value::as_table_mut)
        .context("missing jobs")?;
    for name in &opts.cache {
        let job = jobs
            .get_mut(*name)
            .and_then(toml::Value::as_table_mut)
            .context("unknown --cache-job")?;
        job.insert("cache".into(), true.into());
    }
    Ok(toml::to_string(&config)?)
}

fn prepare(opts: Options<'_>, out: &mut Value) -> Result<()> {
    out["dry_run"] = json!(opts.dry);
    let repo = Repository::open(Path::new("."), "HEAD")
        .map_err(|_| anyhow::anyhow!("onboarding requires a Git repository with a commit"))?;
    let prefix = repo.git().args(["rev-parse", "--show-prefix"]).output()?;
    ensure!(
        prefix.status.success() && prefix.stdout == b"\n",
        "run from the repository root"
    );
    out["commit"] = json!(repo.commit);

    let mut current = None;
    for name in onboard::PIPELINES {
        if let Some(m) = metadata(name)? {
            ensure!(m.is_file(), "refusing a non-regular pipeline file");
            ensure!(
                current.replace(name).is_none(),
                "multiple ZipCI pipelines, keep one before onboarding"
            );
        } else {
            ensure!(
                !repo.tree.iter().any(|b| b.entry.path == name),
                "a tracked pipeline is absent from the working tree"
            );
        }
    }
    let importing = opts.workflow.is_some() || opts.baked || !opts.cache.is_empty();
    let (mode, file, body) = if let Some(file) = current {
        ensure!(!importing, "refusing to replace an existing pipeline");
        ("existing", file, read(file)?)
    } else {
        let names = discover()?;
        out["workflows"] = json!(names);
        let selected = match opts.workflow {
            Some(path) => Some(
                names
                    .iter()
                    .find(|p| Path::new(p) == Path::new(path))
                    .context("select a workflow from the discovered paths")?,
            ),
            None => match names.as_slice() {
                [] => None,
                [one] => Some(one),
                _ => bail!("multiple GitHub Actions workflows, select one with --workflow FILE"),
            },
        };
        if let Some(path) = selected {
            out["workflow"] = json!(path);
            out["warnings"] = json!([
                "Only job steps and dependencies are converted. Keep triggers, permissions and concurrency policy under review.",
                "Verify guest tools and service versions before executing trusted jobs. Imported jobs use the full tracked tree."
            ]);
            ("github-actions", "zipci.toml", convert(path, &opts, out)?)
        } else {
            ensure!(!importing, "no GitHub Actions workflow to import");
            ensure!(
                !repo
                    .tree
                    .iter()
                    .any(|b| b.entry.path.starts_with(".github/workflows/")
                        && (b.entry.path.ends_with(".yml") || b.entry.path.ends_with(".yaml"))),
                "tracked workflows are absent from this checkout"
            );
            ("starter", "zipci.toml", onboard::EXAMPLE.to_owned())
        }
    };
    ensure!(body.len() as u64 <= LIMIT, "pipeline exceeds 1 MiB");
    let mut pipeline = Pipeline::from_file(file, &body)
        .map_err(|_| anyhow::anyhow!("invalid pipeline, review its format and dependencies"))?;
    cases::expand(&mut pipeline, &repo)?;
    pipeline.validate()?;
    repo.selections(&pipeline)?;
    let graph: BTreeMap<_, _> = pipeline
        .jobs
        .iter()
        .map(|(name, j)| (name, json!({"needs":j.needs,"cache":j.cache})))
        .collect();
    out["mode"] = json!(mode);
    out["file"] = json!(file);
    out["jobs"] = json!(graph.len());
    out["graph"] = json!(graph);
    let required_slots = pipeline.jobs.values().map(|j| j.slots).max().unwrap_or(1);
    out["required_slots"] = json!(required_slots);
    if opts.host.is_some() {
        let slots: usize = opts
            .slots
            .unwrap_or("2")
            .parse()
            .context("expected --slots 1–64")?;
        ensure!((1..=64).contains(&slots), "expected --slots 1–64");
        out["slots"] = json!(slots);
        ensure!(
            slots >= required_slots,
            "worker budget too small, review capacity before using --slots {required_slots}"
        );
        ensure!(
            pipeline.jobs.values().all(|j| j.profile.is_none()),
            "named job profiles require an explicit worker pool with --workers and --profiles"
        );
    }
    let required = crate::requirements::tools(&pipeline);
    out["required_tools"] = json!(required);
    out["status"] = json!(if opts.dry { "preview" } else { "validated" });
    let program = opts.program.unwrap_or("/usr/bin/zipci");
    let request = environment::detect(
        &repo,
        &pipeline,
        &required,
        opts.dependencies,
        opts.automatic(),
    )?;
    let automatic = opts.automatic() && !request.tools.is_empty();
    out["environment"] = request.preview(automatic);
    if automatic {
        out["environment"]["resolved"] = json!(request.resolved()?);
    }
    let provisioning = if let Some(host) = opts.host.filter(|_| automatic && !opts.dry) {
        let reply = request.provision(host, program)?;
        out["environment"]["worker"] = json!(reply);
        Some(reply)
    } else {
        None
    };
    let default_name = match (opts.host, &provisioning) {
        (Some(host), Some(reply)) => reply.connection(host, program),
        _ => "default".to_owned(),
    };
    let connection = opts.connection.unwrap_or(&default_name);
    let connected = opts.host.is_some() || opts.connection.is_some() || opts.verify;
    if connected {
        if opts.dry && automatic && opts.connection.is_none() {
            // Derivation uses the worker's verified profile ID. A saved
            // default could point to a completely unrelated host.
            out["connection_pending"] = json!(true);
        } else {
            out["connection"] = json!(connection);
        }
    }
    out["verify_requested"] = json!(opts.verify);
    if !opts.dry {
        if let Some(host) = opts.host {
            let mut cfg = BTreeMap::from([("--host", host), ("--name", connection)]);
            if let Some(slots) = opts.slots {
                cfg.insert("--slots", slots);
            }
            if let Some(program) = opts.program {
                cfg.insert("--program", program);
            }
            if let Some(reply) = &provisioning {
                cfg.insert("--profile", &reply.profile);
                cfg.insert("--expected-id", &reply.profile_id);
            } else if let Some(profile) = opts.profile {
                cfg.insert("--profile", profile);
            }
            out["worker"] = onboard::setup(cfg, "zipci client")?;
        }
        if connected {
            let mut cfg = BTreeMap::from([("--connection".to_owned(), connection.to_owned())]);
            onboard::select(&mut cfg, &repo.path)?;
            crate::workers::Pool::load(Path::new(&cfg["--workers"]))?.check(&pipeline)?;
            out["status"] = json!("configured");
        }
        if opts.verify {
            let proof = crate::proof::verify(connection)?;
            let tools = proof["tools"]
                .as_array()
                .context("missing guest tool inventory")?;
            let missing: Vec<_> = required
                .iter()
                .filter(|name| !tools.iter().any(|t| t.as_str() == Some(name.as_str())))
                .cloned()
                .collect();
            out["verification"] = proof;
            out["missing_tools"] = json!(missing);
            if missing.is_empty() {
                out["status"] = json!("worker_verified");
            } else {
                out["status"] = json!("review_tools");
                out["warnings"].as_array_mut().unwrap().push(json!(format!(
                    "The worker passed the smoke test. These commands were not found on the guest PATH: {}. Review the snapshot before running this pipeline.",missing.join(", "))));
            }
        }
        if current.is_none() {
            onboard::publish(&body)?;
            out["created"] = json!(true);
        }
    }
    // Only fixed file names and validated connection IDs enter suggested commands.
    let next = if opts.dry {
        "Review the graph and rerun without --dry-run".to_owned()
    } else if connected {
        if out["status"] != "review_tools" {
            out["run_command"] = json!(format!(
                "zipci client run --connection {connection} --pipeline {file}"
            ));
        }
        format!("zipci client plan --connection {connection} --pipeline {file}")
    } else {
        format!("zipci client check --pipeline {file}")
    };
    out["next"] = json!(next);
    Ok(())
}

fn show_proof(v: &Value) {
    println!(
        "Worker verified with sample jobs. Cold run executed {} jobs in {} ms. Repeat had {} cache hits and {} executions.",
        v["cold"]["executed"], v["cold"]["elapsed_ms"], v["warm"]["hits"], v["warm"]["executed"]
    );
}

const VERIFY_HELP: &str = "zipci client verify [--connection NAME] [--json]
Run two built-in jobs on a configured worker and repeat from a fresh local cache.
No repository, project code or credentials are sent to the guest.";

pub fn verify(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    let result = (|| -> Result<Value> {
        let mut words = args.iter().map(String::as_str);
        let mut connection = None;
        let mut seen = false;
        while let Some(flag) = words.next() {
            match flag {
                "--json" if !seen => seen = true,
                "--connection" if connection.is_none() => {
                    connection = Some(
                        words
                            .next()
                            .filter(|n| name_ok(n) && !n.starts_with('-'))
                            .context("expected a connection name")?,
                    )
                }
                "--help" | "-h" => return Ok(json!({"ok":true,"usage":VERIFY_HELP})),
                _ => bail!("unexpected or repeated option, see zipci client verify --help"),
            }
        }
        let name = connection.unwrap_or("default");
        let mut v = crate::proof::verify(name)?;
        v["connection"] = json!(name);
        Ok(v)
    })();
    match result {
        Ok(v) => {
            if structured {
                println!("{v}");
            } else if v.get("usage").is_some() {
                println!("{VERIFY_HELP}");
            } else {
                show_proof(&v);
                println!(
                    "Guest tools: {}",
                    v["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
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

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    let mut out = json!({"ok":false,"created":false,"workflows":[],"warnings":[]});
    let result = if args.iter().any(|a| a == "--help" || a == "-h") {
        out["usage"] = json!(HELP);
        Ok(())
    } else {
        options(&args).and_then(|opts| prepare(opts, &mut out))
    };
    out["ok"] = json!(result.is_ok());
    if let Err(e) = &result {
        out["status"] = json!("blocked");
        out["error"] = json!(format!("{e:#}"));
    }
    if structured {
        println!("{out}");
    } else if out.get("usage").is_some() {
        println!("{HELP}");
    } else if result.is_ok() {
        let verb = if out["created"] == true {
            "Created"
        } else if out["mode"] == "existing" {
            "Validated"
        } else {
            "Previewed"
        };
        println!(
            "{} {} ({} jobs)",
            verb,
            out["file"].as_str().unwrap(),
            out["jobs"]
        );
        if let Some(worker) = out["environment"].get("worker") {
            println!(
                "{} worker snapshot for {}",
                if worker["created"] == true {
                    "Built"
                } else {
                    "Reused"
                },
                worker["versions"]
            );
        } else if out["environment"]["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
        {
            println!("Environment tools: {}", out["environment"]["tools"]);
        }
        if let Some(v) = out.get("verification") {
            show_proof(v);
        }
        if let Some(tools) = out["required_tools"].as_array() {
            println!(
                "Detected tools: {}",
                tools
                    .iter()
                    .filter_map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for warning in out["warnings"].as_array().unwrap() {
            println!("{}", warning.as_str().unwrap());
        }
        println!("Next, {}", out["next"].as_str().unwrap());
        if let Some(cmd) = out.get("run_command").and_then(Value::as_str) {
            println!("After review, run trusted jobs with {cmd}");
        }
    } else if let Some(paths) = out["workflows"].as_array() {
        for p in paths {
            eprintln!("  {}", p.as_str().unwrap());
        }
    }
    result
}
