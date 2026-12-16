//! End-to-end static migration checks. No external tools, credentials or
//! worker are needed other than Git for the onboarding round trip.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

const CI: &str = ".github/workflows/ci.yml";
const WORKFLOW: &str = r#"on: [push]
jobs:
  verify:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        suite: [unit, integration]
    steps:
      - uses: actions/checkout@v4
      - run: echo PRIVATE_FIXTURE ${{ matrix.suite }}
  finish:
    needs: verify
    runs-on: ubuntu-latest
    steps: [{run: 'touch must-not-execute'}]
"#;

fn run(root: &Path, cmd: &str, args: &[&str], ok: bool) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_zipci"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .args(["client", cmd])
        .args(args)
        .arg("--json")
        .output()?;
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("PRIVATE_FIXTURE"));
    }
    ensure!(output.status.success() == ok, "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["ok"], ok);
    Ok(report)
}

fn repo(workflow: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::create_dir_all(dir.path().join(".github/workflows"))?;
    fs::write(dir.path().join(CI), workflow)?;
    for args in [
        vec!["init", "-q"],
        vec!["add", CI],
        vec!["commit", "-qm", "fixture"],
    ] {
        ensure!(
            Command::new("git")
                .current_dir(dir.path())
                .env_clear()
                .env("HOME", dir.path())
                .env("PATH", "/usr/bin:/bin")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false"
                ])
                .args(args)
                .status()?
                .success()
        );
    }
    Ok(dir)
}

#[test]
fn preview_then_compare_all_execution_fields_offline() -> Result<()> {
    let dir = repo(WORKFLOW)?;
    let root = dir.path();
    let preview = run(root, "migration", &["--workflow", CI], true)?;
    assert_eq!(preview["status"], "preview");
    let report = &preview["migration"];
    assert_eq!(report["source_jobs"], json!(["finish", "verify"]));
    assert_eq!(report["expanded_jobs"], 3);
    assert_eq!(report["steps"], 5);
    assert_eq!(report["run_steps"], 3);
    let rows = &report["rows"];
    assert_eq!(rows["finish"]["needs"], json!(["verify__1", "verify__2"]));
    assert_eq!(rows["verify__1"]["source_job"], "verify");
    assert_eq!(rows["verify__1"]["steps"][0]["kind"], "checkout");
    let hash = &rows["verify__1"]["steps"][1]["script_sha256"];
    assert_eq!(hash.as_str().unwrap().len(), 64);
    assert_ne!(*hash, rows["verify__2"]["steps"][1]["script_sha256"]);
    let pipeline = root.join("zipci.toml");
    assert!(!pipeline.exists());
    let converted = run(root, "onboard", &["--cache-job", "verify__1"], true)?;
    assert_eq!(converted["migration"], *report);
    let args = [
        "--workflow",
        CI,
        "--pipeline",
        "zipci.toml",
        "--cache-job",
        "verify__1",
    ];
    let parity = run(root, "migration", &args, true)?;
    assert_eq!(parity["status"], "matches");
    assert_eq!(parity["cache_jobs"], json!(["verify__1"]));
    let unexpected_cache = run(root, "migration", &args[..4], false)?;
    assert_eq!(
        unexpected_cache["differences"]["verify__1"],
        json!(["cache"])
    );

    let mut source = toml::from_str::<toml::Table>(&fs::read_to_string(&pipeline)?)?;
    let jobs = source["jobs"].as_table_mut().unwrap();
    jobs["finish"]["needs"] = toml::Value::Array(vec![]);
    jobs["finish"]["timeout_secs"] = toml::Value::Integer(20);
    jobs["verify__1"]["command"] = "echo PRIVATE_FIXTURE changed".into();
    jobs["verify__1"]["inputs"] = toml::Value::Array(vec!["src".into()]);
    let moved = jobs.remove("verify__2").unwrap();
    jobs.insert("replacement".into(), moved);
    fs::write(&pipeline, toml::to_string(&source)?)?;
    let drift = run(root, "migration", &args, false)?;
    assert_eq!(drift["status"], "diverged");
    assert_eq!(
        drift["differences"],
        json!({
            "finish":["needs","timeout_secs"],
            "verify__1":["command","inputs"],
            "verify__2":["missing"],
            "replacement":["extra"],
        })
    );
    assert!(!root.join("must-not-execute").exists());
    assert_eq!(fs::read_to_string(root.join(CI))?, WORKFLOW);
    Ok(())
}

#[test]
fn guest_mapping_round_trip_preserves_installation_and_detects_pin_drift() -> Result<()> {
    let dir = repo(
        r#"jobs:
  test:
    runs-on: ubuntu-24.04
    services:
      postgres:
        image: postgres:16
        ports: ["5432:5432"]
        env: {POSTGRES_USER: postgres}
        options: >-
          --health-cmd "pg_isready -U postgres"
          --health-timeout 5s
          --health-interval=10s
          --health-retries 5
      redis: {image: "redis:7", ports: ["6379:6379"]}
    steps:
      - uses: actions/setup-python@v5
        with: {python-version: "3.12", cache: pip}
      - uses: astral-sh/setup-uv@v6
        with: {version: "0.8.22"}
      - uses: actions/setup-go@v5
        with: {go-version: "1.22.x"}
      - uses: dtolnay/rust-toolchain@1.91
      - uses: actions/setup-node@v4
        with: {node-version: "22.x", cache: npm}
      - run: uv pip install --system -r dev-requirements.txt
      - run: npm ci
      - run: touch must-not-execute
"#,
    )?;
    let root = dir.path();
    let created = run(root, "onboard", &["--environment"], true)?;
    let expected = json!({"python":"3.12","uv":"0.8.22","go":"1.22","rust":"1.91","node":"22","postgres":"16","redis":"7"});
    assert_eq!(created["migration"]["requirements"], expected);
    assert_eq!(
        created["migration"]["rows"]["test"]["package_cache_review"],
        true
    );
    let row = &created["migration"]["rows"]["test"];
    assert_eq!(row["steps"][0]["tool"], "python");
    assert_eq!(row["steps"][5]["kind"], "venv_install");
    assert_eq!(row["service_checks"]["postgres"], "readiness_and_version");
    let path = root.join("zipci.toml");
    let mut pipeline = toml::from_str::<toml::Table>(&fs::read_to_string(&path)?)?;
    assert_eq!(serde_json::to_value(&pipeline["environment"])?, expected);
    assert_eq!(pipeline["jobs"]["test"]["cache"].as_bool(), Some(false));
    let cmd = pipeline["jobs"]["test"]["command"].as_str().unwrap();
    for piece in [
        "pg_isready",
        "psql",
        "redis-cli",
        "Python 3.12",
        "uv 0.8.22",
        "go version go1.22",
        "rustc 1.91",
        "v22",
        "uv pip install --python /opt/venv/bin/python",
        "npm ci",
    ] {
        assert!(cmd.contains(piece), "missing {piece}");
    }
    assert!(!cmd.contains("zipci-dependencies"));
    let args = [
        "--workflow",
        CI,
        "--pipeline",
        "zipci.toml",
        "--environment",
    ];
    assert_eq!(run(root, "migration", &args, true)?["status"], "matches");
    pipeline["environment"]["node"] = "20".into();
    fs::write(&path, toml::to_string(&pipeline)?)?;
    assert_eq!(
        run(root, "migration", &args, false)?["differences"]["$pipeline"],
        json!(["environment"])
    );
    assert!(!root.join("must-not-execute").exists());
    Ok(())
}

#[test]
fn unsupported_inputs_and_incompatible_matrix_versions_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("ci.yml");
    let args = ["--workflow", "ci.yml", "--environment"];
    for invalid in [
        "uses: unknown/PRIVATE_FIXTURE@v1",
        "uses: actions/setup-python@v5, with: {token: PRIVATE_FIXTURE}",
        "uses: actions/setup-node@v4, with: {node-version: '22; PRIVATE_FIXTURE'}",
        "uses: dtolnay/rust-toolchain@nightly",
        "run: 'echo ${{ secrets.PRIVATE_FIXTURE }}'",
        "run: test, if: success()",
    ] {
        fs::write(
            &path,
            format!(
                "jobs: {{ci: {{runs-on: ubuntu-latest, steps: [{{{invalid}}}, {{run: test}}]}}}}"
            ),
        )?;
        let report = run(root, "migration", &args, false)?;
        assert_eq!(report["status"], "blocked");
        let issue = &report["migration"]["blockers"][0];
        assert!(issue["hint"].is_string());
        if invalid.starts_with("uses: unknown") {
            assert_eq!(issue["job"], "ci");
            assert_eq!(issue["step"], 1);
        }
    }
    fs::write(
        &path,
        "jobs: {ci: {runs-on: ubuntu-latest, services: {postgres: {image: postgres, env: {POSTGRES_PASSWORD: PRIVATE_FIXTURE}}}, steps: [{run: test}]}}",
    )?;
    let issue = run(root, "migration", &args, false)?;
    assert_eq!(
        issue["migration"]["blockers"][0]["code"],
        "service_configuration"
    );
    fs::write(
        &path,
        r#"jobs:
  ci:
    runs-on: ubuntu-latest
    strategy:
      matrix: {python: ["3.1","3.10"]}
    steps:
      - uses: actions/setup-python@v5
        with: {python-version: "${{ matrix.python }}"}
      - run: test
"#,
    )?;
    let report = run(root, "migration", &args, false)?;
    assert_eq!(
        report["migration"]["blockers"][0]["code"],
        "version_conflict"
    );
    assert_eq!(
        report["migration"]["rows"]["ci__2"]["requirements"]["python"],
        "3.10"
    );
    symlink("ci.yml", root.join("link.yml"))?;
    run(root, "migration", &["--workflow", "link.yml"], false)?;
    run(
        root,
        "migration",
        &["--workflow", "ci.yml", "--environment", "--baked"],
        false,
    )?;
    assert!(!root.join("zipci.toml").exists());
    Ok(())
}
