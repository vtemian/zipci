//! Offline execution parity for the supported Actions subset. The report
//! deliberately never includes scripts, values of environment variables,
//! arbitrary action names or parser excerpts from either input.
use crate::{Pipeline, agent, name_ok, workflow};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Plain,
    Baked,
    Environment,
}

#[derive(Serialize, Default)]
pub(crate) struct Row {
    pub source_job: String,
    pub needs: Vec<String>,
    pub steps: Vec<StepReport>,
    pub command_sha256: String,
    pub requirements: BTreeMap<String, String>,
    pub package_cache_review: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub service_checks: BTreeMap<String, &'static str>,
}

#[derive(Serialize)]
pub(crate) struct StepReport {
    pub index: usize,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_sha256: Option<String>,
}

pub(crate) fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

impl Row {
    pub fn require(&mut self, tool: &str, version: &str) -> Result<()> {
        merge(&mut self.requirements, tool, version)
    }
}

fn merge(tools: &mut BTreeMap<String, String>, name: &str, version: &str) -> Result<()> {
    fn covers(full: &str, prefix: &str) -> bool {
        prefix.is_empty()
            || full == prefix
            || full
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    }
    let old = tools.entry(name.to_string()).or_default();
    if covers(version, old) {
        *old = version.to_owned();
    } else {
        ensure!(
            covers(old, version),
            "conflicting tool versions for {name} in a single guest"
        );
    }
    Ok(())
}

fn guest(config: &str, rows: &BTreeMap<String, Row>) -> Result<BTreeMap<String, String>> {
    let mut tools = BTreeMap::new();
    for row in rows.values() {
        for (name, version) in &row.requirements {
            merge(&mut tools, name, version)?;
        }
    }
    for binary in crate::requirements::tools(&Pipeline::parse(config)?) {
        if let Some(name) = crate::environment::tool(&binary) {
            tools.entry(name.into()).or_default();
        }
    }
    if tools.contains_key("uv") {
        tools.entry("python".into()).or_default();
    }
    Ok(tools)
}

pub(crate) fn convert(
    text: &str,
    baked: bool,
    environment: bool,
    out: &mut Value,
) -> Result<String> {
    let mode = match (baked, environment) {
        (true, true) => anyhow::bail!("choose either --baked or --environment"),
        (true, false) => Mode::Baked,
        (false, true) => Mode::Environment,
        _ => Mode::Plain,
    };
    let result = workflow::analyze(text, mode, false).and_then(|(config, rows)| {
        let sources = rows
            .values()
            .map(|r| &r.source_job)
            .collect::<BTreeSet<_>>();
        let steps = rows.values().flat_map(|r| &r.steps);
        let runs = steps.clone().filter(|s| s.script_sha256.is_some()).count();
        let coverage = json!({
            "mode":mode,"scope":"static_execution","source_jobs":sources,
            "expanded_jobs":rows.len(),"steps":steps.count(),"run_steps":runs,"rows":rows,
            "policy_review":["triggers","permissions","concurrency","deployment"],
            "cache_default":false,"blockers":[],
        });
        out["migration"] = coverage;
        if mode == Mode::Environment {
            let tools = guest(&config, &rows)?;
            out["migration"]["requirements"] = json!(tools);
            if !tools.is_empty() {
                let mut config = toml::from_str::<toml::Table>(&config)?;
                config.insert("environment".into(), toml::Value::try_from(tools)?);
                let config = toml::to_string(&config)?;
                Pipeline::parse(&config)?;
                return Ok(config);
            }
        }
        Ok(config)
    });
    if let Err(e) = &result {
        let mut issue = agent::migration_issue(text, e);
        let reason = e.root_cause().to_string();
        if reason.starts_with("conflicting tool versions") {
            issue["code"] = json!("version_conflict");
            issue["hint"] = json!(
                "Select one compatible version per tool or split the workflow across reviewed guests."
            );
        } else if reason.starts_with("unsupported service environment") {
            issue["code"] = json!("service_configuration");
            issue["hint"] =
                json!("Use a reviewed snapshot for custom credentials, users or databases.");
        }
        if let Some(step) = e.chain().find_map(|e| {
            e.to_string()
                .strip_prefix("step ")
                .and_then(|s| s.parse::<usize>().ok())
        }) {
            issue["step"] = json!(step);
        }
        out["migration"]["blockers"] = json!([issue]);
    }
    result
}

fn differences(expected: &Pipeline, actual: &Pipeline) -> Result<BTreeMap<String, Vec<String>>> {
    let mut changes = BTreeMap::new();
    if expected.environment != actual.environment {
        changes.insert("$pipeline".into(), vec!["environment".into()]);
    }
    for (name, job) in &expected.jobs {
        let Some(other) = actual.jobs.get(name) else {
            changes.insert(name.clone(), vec!["missing".into()]);
            continue;
        };
        // Compare parsed jobs, including defaults and any fields added in
        // future. Only expose field names, never the serialized job values.
        let a = serde_json::to_value(job)?;
        let b = serde_json::to_value(other)?;
        let fields = [a.as_object().unwrap(), b.as_object().unwrap()]
            .into_iter()
            .flat_map(|obj| obj.keys())
            .filter(|k| a.get(*k) != b.get(*k))
            .cloned()
            .collect::<BTreeSet<_>>();
        if !fields.is_empty() {
            changes.insert(name.clone(), fields.into_iter().collect());
        }
    }
    for name in actual
        .jobs
        .keys()
        .filter(|n| !expected.jobs.contains_key(*n))
    {
        changes.insert(name.clone(), vec!["extra".into()]);
    }
    Ok(changes)
}

const HELP: &str = "zipci client migration --workflow FILE [--pipeline FILE]
  [--environment | --baked] [--cache-job JOB]... [--json]
Preview the execution mapping offline. With --pipeline, compare the parsed
jobs against a fresh conversion. No job runs and no files are written.";

fn inspect(args: &[String], out: &mut Value) -> Result<()> {
    let (mut workflow, mut pipeline) = (None, None);
    let (mut baked, mut environment, mut structured) = (false, false, false);
    let mut cache = BTreeSet::new();
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "--workflow" if workflow.is_none() => {
                workflow = Some(
                    words
                        .next()
                        .filter(|p| !p.starts_with('-'))
                        .context("expected workflow file")?,
                )
            }
            "--pipeline" if pipeline.is_none() => {
                pipeline = Some(
                    words
                        .next()
                        .filter(|p| !p.starts_with('-'))
                        .context("expected pipeline file")?,
                )
            }
            "--cache-job" => {
                let name = words
                    .next()
                    .filter(|s| name_ok(s) && !s.starts_with('-'))
                    .context("expected a job name")?;
                ensure!(cache.insert(name), "repeated --cache-job");
            }
            "--baked" if !baked => baked = true,
            "--environment" if !environment => environment = true,
            "--json" if !structured => structured = true,
            _ => anyhow::bail!("unexpected or repeated option, see zipci client migration --help"),
        }
    }
    ensure!(
        !(baked && environment),
        "choose either --baked or --environment"
    );
    let text = agent::read(workflow.context("--workflow is required")?)?;
    let config = convert(&text, baked, environment, out).map_err(|_| {
        anyhow!(
            "workflow requires review. {}",
            out["migration"]["blockers"][0]["hint"]
                .as_str()
                .unwrap_or("Check the migration guide.")
        )
    })?;
    let mut expected = Pipeline::parse(&config)?;
    for name in &cache {
        expected
            .jobs
            .get_mut(*name)
            .context("unknown --cache-job")?
            .cache = true;
    }
    out["cache_jobs"] = json!(cache);
    if let Some(path) = pipeline {
        let actual = Pipeline::from_file(path, &agent::read(path)?)
            .map_err(|_| anyhow!("invalid comparison pipeline"))?;
        let changes = differences(&expected, &actual)?;
        out["differences"] = json!(changes);
        out["status"] = json!(if changes.is_empty() {
            "matches"
        } else {
            "diverged"
        });
        ensure!(
            changes.is_empty(),
            "pipeline differs from the workflow conversion"
        );
    } else {
        out["status"] = json!("preview");
    }
    Ok(())
}

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let mut out = json!({"status":"blocked"});
    let result = if args.iter().any(|a| a == "--help" || a == "-h") {
        out = json!({"usage":HELP});
        Ok(())
    } else {
        inspect(&args, &mut out)
    };
    out["ok"] = json!(result.is_ok());
    if let Err(e) = &result {
        out["error"] = json!(e.to_string());
    }
    if args.iter().any(|a| a == "--json") {
        println!("{out}");
    } else if out.get("usage").is_some() {
        println!("{HELP}");
    } else if let Some(rows) = out["migration"]["rows"].as_object() {
        println!(
            "Static migration {} · {} jobs · {} steps · {} scripts",
            out["status"].as_str().unwrap(),
            rows.len(),
            out["migration"]["steps"],
            out["migration"]["run_steps"]
        );
        for (name, row) in rows {
            println!(
                "  {} → {name}   needs {}   requires {}",
                row["source_job"].as_str().unwrap(),
                row["needs"],
                row["requirements"]
            );
        }
        if out["status"] == "diverged" {
            println!("Changed fields {}", out["differences"]);
        }
    }
    result
}
