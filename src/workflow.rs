//! Native task YAML and offline import of the supported Actions subset.
//! Both formats share the TOML pipeline validator and scheduler.
mod matrix;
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
fn inspect(value: &Value, matrix: bool) -> Result<()> {
    match value {
        Value::String(s) => {
            ensure!(!s.contains('\0'), "NUL in YAML field");
            ensure!(matrix || !s.contains("${{"), "unresolved GitHub expression");
        }
        Value::Mapping(map) => {
            for (key, value) in map {
                inspect(key, false)?;
                inspect(value, matrix)?;
            }
        }
        Value::Sequence(items) => {
            for item in items {
                inspect(item, matrix)?;
            }
        }
        Value::Tagged(_) => bail!("unsupported YAML tag"),
        _ => {}
    }
    Ok(())
}
fn validate_yaml(text: &str, section: &str) -> Result<()> {
    let doc: Value = serde_yaml_ng::from_str(text)?;
    let jobs = doc
        .get(section)
        .with_context(|| format!("missing {section}"))?;
    if section == "jobs" {
        for (name, job) in jobs.as_mapping().context("expected job mapping")? {
            inspect(name, false)?;
            let has_matrix = job.get("strategy").is_some_and(|s| s.is_mapping());
            inspect(job, has_matrix)?;
        }
        // Only execution fields are imported. Trigger policy can legitimately
        // contain expressions that stay on GitHub.
        for key in ["env", "defaults"] {
            if let Some(value) = doc.get(key) {
                inspect(value, false)?;
            }
        }
    } else {
        inspect(jobs, false)?;
    }
    Ok(())
}

pub fn yaml(text: &str) -> Result<String> {
    validate_yaml(text, "tasks")?;
    serde_yaml_ng::from_str::<Tasks>(text)?.validated_toml()
}

type Fields = BTreeMap<String, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Actions {
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    #[serde(default)]
    defaults: Defaults,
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct ActionJob {
    #[serde(rename = "name")]
    _name: Option<String>,
    runs_on: String,
    #[serde(skip_serializing)]
    strategy: Option<matrix::Strategy>,
    #[serde(default)]
    defaults: Defaults,
    timeout_minutes: Option<u64>,
    #[serde(default, deserialize_with = "needs")]
    needs: Vec<String>,
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    #[serde(default)]
    services: BTreeMap<String, Service>,
    steps: Vec<Step>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Service {
    image: String,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default, deserialize_with = "env_fields")]
    env: Env,
    options: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    run: RunDefaults,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RunDefaults {
    #[serde(default, deserialize_with = "shell")]
    shell: Option<Shell>,
    #[serde(default, deserialize_with = "working_directory")]
    working_directory: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
enum Shell {
    Bash,
    Sh,
}

fn shell<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Shell>, D::Error> {
    match Value::deserialize(d)?.as_str() {
        Some("bash") => Ok(Some(Shell::Bash)),
        Some("sh") => Ok(Some(Shell::Sh)),
        _ => Err(serde::de::Error::custom(
            "only bash and sh shells are supported",
        )),
    }
}

fn working_directory<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let bad_path = || serde::de::Error::custom("expected a safe relative working-directory");
    let value = Value::deserialize(d)?;
    let path = value.as_str().ok_or_else(bad_path)?;
    if matches!(path, "." | "./") {
        return Ok(Some(".".into()));
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);
    if !crate::wire::path_ok(path) {
        return Err(bad_path());
    }
    // A ./ prefix prevents cd from interpreting options or consulting CDPATH.
    Ok(Some(format!("./{path}")))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Step {
    #[serde(rename = "name")]
    _name: Option<String>,
    uses: Option<String>,
    run: Option<String>,
    #[serde(default, deserialize_with = "shell")]
    shell: Option<Shell>,
    #[serde(default, deserialize_with = "working_directory")]
    working_directory: Option<String>,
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

fn merge_env(parent: &Env, overrides: Env) -> Env {
    let mut env = parent.clone();
    for (key, value) in overrides {
        if let Some((_, prior)) = env.iter_mut().find(|(name, _)| name == &key) {
            *prior = value;
        } else {
            env.push((key, value));
        }
    }
    env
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
    let Some(version) = options.get(option) else {
        ensure!(action != "actions/setup-node", "pin the full Node version");
        let binary = if action == "actions/setup-python" {
            "python"
        } else {
            "uv"
        };
        commands.push(format!("{binary} --version"));
        return Ok(());
    };
    let parts: Vec<_> = version.split('.').collect();
    ensure!(
        (1..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())),
        "pin a numeric tool version"
    );
    if action == "actions/setup-node" {
        ensure!(parts.len() == 3, "pin the full numeric Node version");
        commands.push(format!("test \"$(node --version)\" = v{version}"));
    } else {
        let (binary, prefix) = if action == "actions/setup-python" {
            ("python", "Python")
        } else {
            ("uv", "uv")
        };
        let expected = format!("{prefix} {version}");
        // uv can append a parenthesized build identifier. Match complete
        // numeric components, so Python 3.1 never accepts 3.10.
        let suffix = if parts.len() < 3 {
            format!(" | '{expected}.'*")
        } else {
            String::new()
        };
        commands.push(format!("case \"$({binary} --version)\" in '{expected}' | '{expected} '*{suffix}) ;; *) echo 'Expected {expected}' >&2; exit 1 ;; esac"));
    }
    Ok(())
}

impl ActionJob {
    fn convert(
        self,
        workflow_env: &Env,
        defaults: &RunDefaults,
        baked: bool,
        cache: bool,
    ) -> Result<Task> {
        ensure!(
            self.runs_on.starts_with("ubuntu-"),
            "requires an Ubuntu runner"
        );
        validate_env(&self.env)?;
        let job_env = merge_env(workflow_env, self.env);
        let shell = self.defaults.run.shell.or(defaults.shell);
        let directory = self
            .defaults
            .run
            .working_directory
            .as_deref()
            .or(defaults.working_directory.as_deref());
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
                        step.shell.is_none() && step.working_directory.is_none(),
                        "shell and working-directory are only valid on run steps"
                    );
                    ensure!(
                        step.env.is_empty(),
                        "environment on an action requires manual migration"
                    );
                    let (action, reference) =
                        uses.split_once('@').context("missing action revision")?;
                    ensure!(!reference.trim().is_empty(), "empty action revision");
                    ensure!(
                        action != "pre-commit/action",
                        "pre-commit/action requires a Git index, which is absent from the guest workspace"
                    );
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
                        ensure!(
                            matches!(
                                action,
                                "actions/setup-python"
                                    | "astral-sh/setup-uv"
                                    | "actions/setup-node"
                            ),
                            "unsupported action {action:?}"
                        );
                        ensure!(baked, "cannot assume installed toolchain without --baked");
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
                    let dir = step
                        .working_directory
                        .as_deref()
                        .or(directory)
                        .unwrap_or(".");
                    if baked && script.trim() == "uv pip install --system -r dev-requirements.txt" {
                        ensure!(
                            step.env.is_empty() && workflow_env.is_empty() && dir == ".",
                            "custom installation environment or directory requires manual migration"
                        );
                        commands.push("sha256sum --quiet -c /etc/zipci-dependencies".into());
                        continue;
                    }
                    let env = merge_env(&job_env, step.env);
                    let mut argv = vec!["env".to_owned()];
                    argv.extend(
                        env.iter()
                            .map(|(name, value)| quote(&format!("{name}={value}"))),
                    );
                    // GitHub enables pipefail only for explicitly selected Bash.
                    let interpreter = match step.shell.or(shell) {
                        None => "bash -ec",
                        Some(Shell::Bash) => "bash --noprofile --norc -eo pipefail -c",
                        Some(Shell::Sh) => "sh -ec",
                    };
                    argv.extend([interpreter.to_owned(), quote(&script)]);
                    let command = argv.join(" ");
                    commands.push(if dir == "." {
                        command
                    } else {
                        // Each step starts in the workspace, regardless of earlier cd calls.
                        format!("(cd {} && {command})", quote(dir))
                    });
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
    validate_env(&actions.env)?;
    let mut jobs = BTreeMap::new();
    for (name, job) in matrix::expand(actions.jobs)? {
        let task = job
            .convert(&actions.env, &actions.defaults.run, baked, cache)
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
            "Python 3.11",
            "uv 0.5.2",
            "env bash -ec 'make check'",
        ] {
            assert!(job.command.contains(required), "missing {required}");
        }
        assert!(job.cache);
        Ok(())
    }

    fn run_in_guest_shell(job: &crate::Job, dir: &std::path::Path) -> Result<std::process::Output> {
        Ok(std::process::Command::new("/bin/sh")
            .args(["-ec", &job.command])
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()?)
    }

    #[test]
    fn baked_matrix_checks_the_actual_tool_version() -> Result<()> {
        let source = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        version: [3.1, 3.10]
    steps:
      - uses: actions/setup-python@v5
        with:
          python-version: ${{ matrix.version }}
      - run: echo ok
"#;
        let p = Pipeline::parse(&import(source, true, false)?)?;
        let temp = tempfile::tempdir()?;
        for (id, success) in [("test__1", false), ("test__2", true)] {
            let mut j = p.jobs[id].clone();
            j.command = format!("python() {{ echo 'Python 3.10.2'; }}\n{}", j.command);
            let output = run_in_guest_shell(&j, temp.path())?;
            assert_eq!(output.status.success(), success, "{output:?}");
        }
        Ok(())
    }

    #[test]
    fn imports_literal_env_and_run_defaults_by_specificity() -> Result<()> {
        let config = import(
            r#"
env:
  SCOPE: workflow
  VERSION: 3.10
  LITERAL: "it's $(touch injected)"
defaults:
  run: {shell: sh, working-directory: "./pkg's $(touch extra)/"}
jobs:
  inherited:
    runs-on: ubuntu-latest
    steps:
      - run: test -f marker && echo "$SCOPE"
  test:
    runs-on: ubuntu-latest
    env: {SCOPE: job}
    defaults: {run: {shell: bash}}
    steps:
      - uses: actions/checkout@v4
      - run: test -f marker && echo "$SCOPE $VERSION $LITERAL"
      - run: test ! -f marker && echo "$SCOPE"
        shell: sh
        working-directory: .
        env: {SCOPE: step}
      - run: test -f marker && echo "$SCOPE"
"#,
            false,
            false,
        )?;
        let p = Pipeline::parse(&config)?;
        let dir = tempfile::tempdir()?;
        let pkg = dir.path().join("pkg's $(touch extra)");
        std::fs::create_dir(&pkg)?;
        std::fs::write(pkg.join("marker"), "")?;
        let inherited = &p.jobs["inherited"];
        assert!(inherited.command.contains(" sh -ec "));
        assert!(!inherited.command.contains("bash"));
        let output = run_in_guest_shell(inherited, dir.path())?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"workflow\n");
        let test = &p.jobs["test"];
        assert_eq!(test.command.matches(" -eo pipefail -c ").count(), 2);
        assert_eq!(test.command.matches(" sh -ec ").count(), 1);
        let output = run_in_guest_shell(test, dir.path())?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stdout,
            b"job 3.10 it's $(touch injected)\nstep\njob\n"
        );
        assert!(!dir.path().join("extra").exists());
        assert!(!pkg.join("injected").exists());
        Ok(())
    }

    #[test]
    fn explicit_bash_propagates_pipeline_failure_and_missing_directories_fail() -> Result<()> {
        let config = import(
            r#"
defaults: {run: {shell: bash}}
jobs:
  explicit:
    runs-on: ubuntu-latest
    steps: [{run: 'false | true'}, {run: 'echo unsafe'}]
  missing:
    runs-on: ubuntu-latest
    defaults: {run: {working-directory: missing}}
    steps: [{run: 'echo unsafe'}, {run: 'echo unsafe', working-directory: .}]
"#,
            false,
            false,
        )?;
        let dir = tempfile::tempdir()?;
        for job in Pipeline::parse(&config)?.jobs.values() {
            let output = run_in_guest_shell(job, dir.path())?;
            assert!(!output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_and_unresolved_settings_even_if_overridden() {
        let jobs = "jobs:\n  a:\n    runs-on: ubuntu-latest\n    steps: [{run: test, shell: sh, working-directory: .}]";
        for bad in [
            "env: {BAD-KEY: value}",
            "env: {TOKEN: '${{ secrets.VALUE }}'}",
            "env: {A: first, A: second}",
            "defaults: {run: {shell: pwsh}}",
            "defaults: {run: {working-directory: '${{ matrix.path }}'}}",
            "defaults: {run: {working-directory: /tmp}}",
            "defaults: {run: {working-directory: './dir/../escape'}}",
            "defaults: {run: {working-directory: '.git/config'}}",
            "defaults: {run: {working-directory: ''}}",
            "defaults: {run: {working-directory: null}}",
            "defaults: {run: {shell: null}}",
            "defaults: {run: {unknown: x}}",
        ] {
            assert!(
                import(&format!("{bad}\n{jobs}"), false, false).is_err(),
                "{bad}"
            );
            let local = jobs.replace("    steps:", &format!("    {bad}\n    steps:"));
            assert!(import(&local, false, false).is_err(), "{bad}");
        }
    }

    #[test]
    fn pre_commit_requires_a_git_index_even_on_baked_workers() {
        let source =
            "jobs: {test: {runs-on: ubuntu-latest, steps: [{uses: pre-commit/action@v3.0.1}]}}";
        let err = import(source, true, false).unwrap_err();
        assert!(format!("{err:#}").contains("Git index"));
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
            "{run: make, working-directory: ../subdir}",
            "{run: make, shell: 'bash -ec'}",
            "{uses: actions/checkout@v4, shell: bash}",
            "{uses: actions/checkout@v4, working-directory: .}",
            "{run: uv pip install --system -r dev-requirements.txt, working-directory: subdir}",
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
