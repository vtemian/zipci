//! Offline repository onboarding. No job is executed here. Only an explicit
//! command-line host can trigger enrollment, after local validation succeeds.
use crate::{Pipeline, Repository, cases, name_ok, onboard, remote, workflow};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const HELP: &str = "zipci client onboard [--workflow .github/workflows/ci.yml] [--host SSH_ALIAS]
    [--cache-job JOB]... [--baked] [--dry-run] [--json]
Run in a Git repository root. Check an existing pipeline, convert one GitHub
Actions workflow, or create a starter if there are none. No jobs are run.
Use --dry-run to inspect without writing files or contacting a worker.
Use --cache-job only for deterministic jobs and --baked only with a reviewed
snapshot containing the workflow's requested tools and services.";
const DIR: &str = ".github/workflows";
const LIMIT: u64 = 1024 * 1024;

#[derive(Default)]
struct Options<'a> {
    workflow: Option<&'a str>,
    host: Option<&'a str>,
    cache: BTreeSet<&'a str>,
    dry: bool,
    baked: bool,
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
                remote::validate(host, "/usr/bin/zipci", onboard::DEFAULT_PROFILE, None)?;
                ensure!(host != "local", "use a remote SSH alias");
                opts.host = Some(host);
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
            "--json" => (),
            _ => bail!("unknown option, see zipci client onboard --help"),
        }
    }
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

fn read(path: &str) -> Result<String> {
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
fn migration_issue(text: &str, err: &anyhow::Error) -> Value {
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
    let source = workflow::import(&text, opts.baked, false).map_err(|e| {
        let issue = migration_issue(&text, &e);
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
    if !opts.dry {
        if let Some(host) = opts.host {
            out["worker"] = onboard::setup(BTreeMap::from([("--host", host)]), "zipci client")?;
        }
        if current.is_none() {
            onboard::publish(&body)?;
            out["created"] = json!(true);
        }
    }
    let next = if opts.dry && current.is_none() {
        "Review the graph and rerun without --dry-run".to_owned()
    } else if out.get("worker").is_some() {
        format!("zipci client plan --connection default --pipeline {file}")
    } else {
        format!("zipci client check --pipeline {file}")
    };
    out["next"] = json!(next);
    Ok(())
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
        for warning in out["warnings"].as_array().unwrap() {
            println!("{}", warning.as_str().unwrap());
        }
        println!("Next, {}", out["next"].as_str().unwrap());
    } else if let Some(paths) = out["workflows"].as_array() {
        for p in paths {
            eprintln!("  {}", p.as_str().unwrap());
        }
    }
    result
}
