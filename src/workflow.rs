//! Native task YAML and offline import of the supported Actions subset.
//! Both formats share the TOML pipeline validator and scheduler.
use crate::Pipeline;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use serde_yaml_ng::Value;
use std::collections::BTreeMap;

fn full_tree() -> Vec<String> {
    vec![".".into()]
}

fn needs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Dependencies {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Dependencies::deserialize(d)? {
        Dependencies::One(name) => vec![name],
        Dependencies::Many(names) => names,
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Task {
    #[serde(rename(deserialize = "run"))]
    command: String,
    #[serde(default = "full_tree")]
    inputs: Vec<String>,
    #[serde(default, deserialize_with = "needs")]
    needs: Vec<String>,
    #[serde(default)]
    cache: bool,
    timeout_secs: Option<u64>,
    slots: Option<usize>,
    priority: Option<u32>,
    auto_inputs: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    content_only: Vec<String>,
    profile: Option<String>,
    bundles: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "crate::cases::nonempty",
        skip_serializing_if = "Vec::is_empty"
    )]
    cases: Vec<crate::cases::Case>,
    discover: Option<crate::cases::Discover>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tasks {
    #[serde(rename(deserialize = "tasks"))]
    jobs: BTreeMap<String, Task>,
}

impl Tasks {
    fn validated_toml(&self) -> Result<String> {
        let config = toml::to_string(self)?;
        Pipeline::parse(&config)?;
        Ok(config)
    }
}

// Decode into Value first so duplicate keys are rejected instead of
// silently overwriting one of the jobs or environment variables. Decode
// the typed fields from the original text to preserve scalars like 3.10.
fn validate_yaml(text: &str, section: &str) -> Result<()> {
    fn inspect(value: &Value) -> Result<()> {
        match value {
            Value::String(s) => {
                ensure!(!s.contains('\0'), "NUL in YAML field");
                ensure!(!s.contains("${{"), "unresolved GitHub expression");
            }
            Value::Mapping(map) => {
                for (key, value) in map {
                    inspect(key)?;
                    inspect(value)?;
                }
            }
            Value::Sequence(items) => {
                for item in items {
                    inspect(item)?;
                }
            }
            Value::Tagged(_) => bail!("unsupported YAML tag"),
            _ => {}
        }
        Ok(())
    }
    let doc: Value = serde_yaml_ng::from_str(text)?;
    let jobs = doc
        .get(section)
        .with_context(|| format!("missing {section}"))?;
    inspect(jobs)
}

pub fn yaml(text: &str) -> Result<String> {
    validate_yaml(text, "tasks")?;
    serde_yaml_ng::from_str::<Tasks>(text)?.validated_toml()
}

type Fields = BTreeMap<String, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Actions {
    jobs: BTreeMap<String, ActionJob>,
    #[serde(rename = "name")]
    _name: Option<IgnoredAny>,
    #[serde(rename = "on")]
    _on: Option<IgnoredAny>,
    #[serde(rename = "concurrency")]
    _concurrency: Option<IgnoredAny>,
    #[serde(rename = "permissions")]
    _permissions: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct ActionJob {
    #[serde(rename = "name")]
    _name: Option<String>,
    runs_on: String,
    timeout_minutes: Option<u64>,
    #[serde(default, deserialize_with = "needs")]
    needs: Vec<String>,
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    #[serde(default)]
    services: BTreeMap<String, Service>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    image: String,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    options: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    #[serde(rename = "name")]
    _name: Option<String>,
    uses: Option<String>,
    run: Option<String>,
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    #[serde(default)]
    with: Fields,
}

// Retain the source order when building shell argv. Reordering otherwise
// identical job environment assignments would change existing cache keys.
type Env = Vec<(String, String)>;

fn env_fields<'de, D: Deserializer<'de>>(d: D) -> Result<Env, D::Error> {
    struct EnvVisitor;
    impl<'de> serde::de::Visitor<'de> for EnvVisitor {
        type Value = Env;
        fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
            out.write_str("a mapping of environment variables")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Env, A::Error> {
            let mut fields = Vec::new();
            while let Some(pair) = map.next_entry::<String, String>()? {
                fields.push(pair);
            }
            Ok(fields)
        }
    }
    d.deserialize_map(EnvVisitor)
}

fn validate_env(env: &Env) -> Result<()> {
    for (name, _) in env {
        let mut bytes = name.bytes();
        ensure!(
            bytes
                .next()
                .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
                && bytes.all(|c| c == b'_' || c.is_ascii_alphanumeric()),
            "invalid environment variable name"
        );
    }
    Ok(())
}

fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn service_check(name: &str, service: &Service, baked: bool) -> Result<&'static str> {
    ensure!(baked, "services require a reviewed --baked snapshot");
    let (port, command) = match name {
        "postgres" => ("5432", "pg_isready -h 127.0.0.1"),
        "redis" => ("6379", "redis-cli ping | grep -qx PONG"),
        _ => bail!("unsupported service {name:?}"),
    };
    let image = service.image.split([':', '@']).next();
    ensure!(image == Some(name), "unsupported image for {name}");
    ensure!(
        service.ports.iter().all(|p| p == &format!("{port}:{port}")),
        "unsupported port mapping for {name}"
    );
    validate_env(&service.env)?;
    if let Some(options) = &service.options {
        ensure!(
            options
                .split_whitespace()
                .filter(|s| s.starts_with('-'))
                .all(|flag| flag.starts_with("--health-")),
            "only service health checks can be replaced by snapshot readiness checks"
        );
    }
    eprintln!("Verify the baked {name} service, version, environment, port and health check.");
    Ok(command)
}

fn setup_action(action: &str, options: &Fields, commands: &mut Vec<String>) -> Result<()> {
    let option = match action {
        "actions/setup-node" => "node-version",
        "actions/setup-python" => "python-version",
        "astral-sh/setup-uv" => "version",
        _ => bail!("unsupported action {action:?}"),
    };
    ensure!(
        options.keys().all(|k| k == option),
        "unsupported options on {action}"
    );
    if action == "actions/setup-node" {
        let version = options.get(option).context("pin the full Node version")?;
        let parts: Vec<_> = version.split('.').collect();
        ensure!(
            parts.len() == 3
                && parts
                    .iter()
                    .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())),
            "pin the full numeric Node version"
        );
        commands.push(format!("test \"$(node --version)\" = v{version}"));
    } else {
        eprintln!("Verify the baked toolchain for {action} {options:?}.");
    }
    Ok(())
}

impl ActionJob {
    fn convert(self, baked: bool, cache: bool) -> Result<Task> {
        ensure!(
            self.runs_on.starts_with("ubuntu-"),
            "requires an Ubuntu runner"
        );
        validate_env(&self.env)?;
        let mut commands = Vec::new();
        if baked {
            commands.push("export PATH=/opt/venv/bin:$PATH".to_owned());
        }
        for (name, service) in &self.services {
            commands.push(service_check(name, service, baked)?.into());
        }

        let mut checkout = false;
        let mut ran = false;
        for step in self.steps {
            match (step.uses, step.run) {
                (Some(uses), None) => {
                    ensure!(
                        step.env.is_empty(),
                        "environment on an action requires manual migration"
                    );
                    let (action, reference) =
                        uses.split_once('@').context("missing action revision")?;
                    ensure!(!reference.trim().is_empty(), "empty action revision");
                    if action == "actions/checkout" {
                        ensure!(
                            !ran && !checkout
                                && step
                                    .with
                                    .iter()
                                    .all(|(k, v)| k == "persist-credentials" && v == "false"),
                            "unsupported checkout configuration"
                        );
                        checkout = true;
                    } else {
                        ensure!(baked, "unsupported action {action:?} without --baked");
                        setup_action(action, &step.with, &mut commands)?;
                    }
                }
                (None, Some(script)) => {
                    ensure!(step.with.is_empty(), "unexpected 'with' on a run step");
                    validate_env(&step.env)?;
                    ensure!(!script.trim().is_empty(), "empty run step");
                    ensure!(
                        !["$GITHUB_", "${GITHUB_", "$RUNNER_", "${RUNNER_"]
                            .iter()
                            .any(|name| script.contains(name)),
                        "GitHub runner variables require manual migration"
                    );
                    ran = true;
                    if baked && script.trim() == "uv pip install --system -r dev-requirements.txt" {
                        ensure!(
                            step.env.is_empty(),
                            "custom installation environment requires manual migration"
                        );
                        commands.push("sha256sum --quiet -c /etc/zipci-dependencies".into());
                        continue;
                    }
                    let mut env = self.env.clone();
                    for (key, value) in step.env {
                        if let Some((_, prior)) = env.iter_mut().find(|(name, _)| name == &key) {
                            *prior = value;
                        } else {
                            env.push((key, value));
                        }
                    }
                    let mut argv = vec!["env".to_owned()];
                    argv.extend(
                        env.iter()
                            .map(|(name, value)| quote(&format!("{name}={value}"))),
                    );
                    argv.extend(["bash".to_owned(), "-ec".to_owned(), quote(&script)]);
                    commands.push(argv.join(" "));
                }
                _ => bail!("each step requires exactly one of 'run' or 'uses'"),
            }
        }
        ensure!(ran, "job has no runnable steps");
        let minutes = self.timeout_minutes.unwrap_or(360);
        ensure!((1..=1440).contains(&minutes), "invalid job timeout");
        Ok(Task {
            command: commands.join("\n"),
            inputs: full_tree(),
            needs: self.needs,
            cache,
            timeout_secs: Some(minutes * 60),
            slots: None,
            priority: None,
            auto_inputs: None,
            content_only: vec![],
            profile: None,
            bundles: None,
            cases: vec![],
            discover: None,
        })
    }
}

/// Import execution steps only. Trigger and permission policy stay external.
pub fn import(text: &str, baked: bool, cache: bool) -> Result<String> {
    validate_yaml(text, "jobs")?;
    let actions: Actions = serde_yaml_ng::from_str(text)?;
    let mut jobs = BTreeMap::new();
    for (name, job) in actions.jobs {
        let task = job
            .convert(baked, cache)
            .with_context(|| format!("job {name:?}"))?;
        jobs.insert(name, task);
    }
    Tasks { jobs }.validated_toml()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tasks_share_toml_defaults_and_dag_validation() -> Result<()> {
        let config = yaml(
            r#"
tasks:
  install: {run: npm ci}
  lint: {run: npm run lint, needs: install, priority: 2}
  test:
    run: npm test
    needs: [install]
    inputs: [src, tests]
    cache: true
    slots: 3
    timeout_secs: 30
"#,
        )?;
        let pipeline = Pipeline::parse(&config)?;
        let jobs = &pipeline.jobs;
        assert_eq!(jobs["install"].inputs, ["."]);
        assert!(!jobs["install"].cache);
        assert_eq!(jobs["lint"].priority, 2);
        assert_eq!(jobs["lint"].needs, ["install"]);
        assert_eq!(jobs["test"].needs, ["install"]);
        assert_eq!(jobs["test"].command, "npm test");
        assert_eq!(jobs["test"].inputs, ["src", "tests"]);
        assert!(jobs["test"].cache);
        assert_eq!(jobs["test"].slots, 3);
        assert_eq!(jobs["test"].timeout_secs, 30);
        for bad in [
            "tasks: {a: {run: lint, needs: a}}",
            "tasks: {a: {run: lint, needs: missing}}",
            "tasks: {a: {run: lint, cachee: true}}",
            "tasks: {a: {run: lint, inputs: ['../escape']}}",
            "tasks: {a: {run: lint}, a: {run: test}}",
        ] {
            assert!(yaml(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn optional_input_policy_and_bundle_pins_survive_conversion() -> Result<()> {
        let pin = "f".repeat(64);
        let source = format!(
            "tasks:\n  build:\n    run: make\n    cache: true\n    auto_inputs: true\n    bundles:\n      sdk: '{pin}'\n"
        );
        let tasks: Tasks = serde_yaml_ng::from_str(&source)?;
        let config: toml::Value = toml::from_str(&toml::to_string(&tasks)?)?;
        let build = &config["jobs"]["build"];
        assert_eq!(build["auto_inputs"].as_bool(), Some(true));
        assert_eq!(build["bundles"]["sdk"].as_str(), Some(pin.as_str()));
        Ok(())
    }

    #[test]
    fn credential_free_checkout_and_named_profiles() -> Result<()> {
        let config = "jobs: {build: {runs-on: ubuntu-latest, steps: [{uses: actions/checkout@v4, with: {persist-credentials: false}}, {run: make}]}}";
        let parsed = Pipeline::parse(&import(config, false, false)?)?;
        assert!(parsed.jobs["build"].command.contains("make"));
        assert!(import(&config.replace("false", "true"), false, false).is_err());
        let tasks = "tasks: {test: {run: make, profile: big}}";
        let pipeline = Pipeline::parse(&yaml(tasks)?)?;
        assert_eq!(pipeline.jobs["test"].profile.as_deref(), Some("big"));
        assert!(yaml(&tasks.replace("big", "../bad")).is_err());
        Ok(())
    }

    #[test]
    fn preserves_literal_environment_values_and_dependencies() -> Result<()> {
        let config = import(
            r#"
on: push
jobs:
  compile:
    runs-on: ubuntu-latest
    steps: [{uses: actions/checkout@v4}, {run: make}]
  check:
    runs-on: ubuntu-latest
    needs: compile
    env:
      DEMO: old
      VERSION: 3.10
      A_LAST: end
    timeout-minutes: 2
    steps:
      - run: echo "$DEMO"
        env:
          DEMO: "it's $(a literal)"
"#,
            false,
            false,
        )?;
        let pipeline = Pipeline::parse(&config)?;
        let job = &pipeline.jobs["check"];
        assert_eq!(job.needs, ["compile"]);
        assert_eq!(job.timeout_secs, 120);
        assert!(!job.cache);
        assert_eq!(
            job.command,
            r#"env 'DEMO=it'"'"'s $(a literal)' VERSION=3.10 A_LAST=end bash -ec 'echo "$DEMO"'"#
        );
        Ok(())
    }

    #[test]
    fn baked_checks_require_explicit_opt_in() -> Result<()> {
        let workflow = r#"
on: [pull_request]
concurrency:
  group: ci-${{ github.ref }}
jobs:
  test:
    runs-on: ubuntu-latest
    services:
      postgres: {image: "postgres:16", ports: ["5432:5432"]}
      redis: {image: redis, ports: ["6379:6379"]}
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with: {python-version: "3.11"}
      - uses: astral-sh/setup-uv@v3
        with: {version: "0.5.2"}
      - run: uv pip install --system -r dev-requirements.txt
      - uses: actions/setup-node@v4
        with: {node-version: 22.1.0}
      - run: make check
"#;
        assert!(import(workflow, false, false).is_err());
        assert!(import(&workflow.replace("22.1.0", "22.x"), true, true).is_err());
        let pipeline = Pipeline::parse(&import(workflow, true, true)?)?;
        let job = &pipeline.jobs["test"];
        for required in [
            "pg_isready",
            "redis-cli ping",
            "sha256sum --quiet -c /etc/zipci-dependencies",
            "v22.1.0",
            "env bash -ec 'make check'",
        ] {
            assert!(job.command.contains(required), "missing {required}");
        }
        assert!(job.cache);
        Ok(())
    }

    #[test]
    fn rejects_unsupported_workflow_semantics() {
        for step in [
            "{run: make, if: success()}",
            "{uses: actions/cache@v4}",
            "{uses: actions/checkout@v4, with: {ref: other}}",
            "{run: make, uses: actions/checkout@v4}",
            "{run: 'echo ${{ secrets.VALUE }}'}",
            "{run: make, env: {'invalid name': x}}",
            "{run: make, continue-on-error: true}",
            "{run: make, working-directory: subdir}",
            "{run: 'echo ready >> $GITHUB_ENV'}",
            "{run: 'cat ${RUNNER_TEMP}/status'}",
        ] {
            let workflow = format!(
                "jobs:\n  a:\n    runs-on: ubuntu-latest\n    steps: [{step}, {{run: test}}]"
            );
            assert!(import(&workflow, true, false).is_err(), "{step}");
        }
    }
}
