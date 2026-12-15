//! Public CLI checks for the optional content_only observation policy.
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

fn fixture() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir_all(root.join("fixtures/sub"))?;
    for path in ["src", "fixtures/a", "fixtures/sub/b", "fixtures-other"] {
        fs::write(root.join(path), path)?;
    }
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "fixture"],
    ] {
        let out = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::write(
        root.join("profile"),
        format!(
            "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
            "a".repeat(64)
        ),
    )?;
    fs::write(root.join("observer"), "fixed observer bytes")?;
    fs::write(root.join("fixtures/untracked"), "not in HEAD")?;
    Ok(dir)
}

fn invoke(root: &Path, action: &str, file: &str, config: &str, args: &[&str]) -> Result<Output> {
    let pipeline = root.join(file);
    fs::write(&pipeline, config)?;
    let mut cli = Command::new(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    );
    cli.args([action, "--repo"])
        .arg(root)
        .arg("--pipeline")
        .arg(pipeline);
    if action == "plan" {
        cli.arg("--state")
            .arg(root.join("state"))
            .arg("--profile")
            .arg(root.join("profile"))
            .arg("--observer")
            .arg(root.join("observer"));
    }
    Ok(cli.args(args).output()?)
}

fn plan(out: Output) -> Result<Value> {
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice::<Value>(&out.stdout)?["jobs"].take())
}

fn rejected(out: Output, config: &str) {
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "accepted invalid config: {config}");
    assert!(
        !error.contains("panicked")
            && (error.contains("content_only") || error.contains("auto_inputs")),
        "{config}: {error}"
    );
}

const JOB: &str = r#"
[jobs.unit]
command='test'
inputs=['src','fixtures/sub/b']
cache=true
auto_inputs=true
"#;

#[test]
fn content_only_does_not_change_the_exact_key_or_guest_inputs() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let baseline = plan(invoke(root, "plan", "job.toml", JOB, &[])?)?;
    assert_eq!(baseline["unit"]["inputs"], 2);
    assert_eq!(baseline["unit"]["status"], "miss");
    assert_eq!(baseline["unit"]["key"].as_str().unwrap().len(), 64);
    for selector in ["fixtures/sub/b", "fixtures", "."] {
        let config = format!("{JOB}content_only=['{selector}']");
        let out = invoke(root, "check", "job.toml", &config, &[])?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let jobs = plan(invoke(root, "plan", "job.toml", &config, &[])?)?;
        for field in ["inputs", "key", "tree"] {
            assert_eq!(
                jobs["unit"][field], baseline["unit"][field],
                "{selector}: {field}"
            );
        }
    }
    Ok(())
}

#[test]
fn content_only_requires_cached_observation_and_valid_unique_paths() -> Result<()> {
    let dir = fixture()?;
    let valid = format!("{JOB}content_only=['fixtures']");
    for config in [
        valid.replace("auto_inputs=true", "auto_inputs=false"),
        valid.replace("cache=true", "cache=false"),
        valid.replace("['fixtures']", "['fixtures','fixtures']"),
        valid.replace("['fixtures']", "['../fixtures']"),
    ] {
        rejected(
            invoke(dir.path(), "check", "job.toml", &config, &[])?,
            &config,
        );
    }
    Ok(())
}

#[test]
fn plan_checks_every_path_against_each_jobs_selected_git_files() -> Result<()> {
    let dir = fixture()?;
    // The jobs reuse one selection. Its second consumer still needs validation.
    let first = JOB
        .replace("jobs.unit", "jobs.first")
        .replace("fixtures/sub/b", "fixtures-other");
    let second = JOB.replace("fixtures/sub/b", "fixtures-other");
    for invalid in ["fixtures", "fixtures/a", "missing"] {
        let config = format!("{first}{second}content_only=['src','{invalid}']");
        rejected(
            invoke(dir.path(), "plan", "job.toml", &config, &[])?,
            &config,
        );
    }
    for config in [
        format!("{JOB}content_only=['fixtures/untracked']").replace("fixtures/sub/b", "fixtures"),
        format!("{JOB}content_only=['.']").replace("['src','fixtures/sub/b']", "[]"),
    ] {
        rejected(
            invoke(dir.path(), "plan", "job.toml", &config, &[])?,
            &config,
        );
    }
    Ok(())
}

#[test]
fn yaml_cases_inherit_content_only_and_validate_it_after_expansion() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let yaml = r#"
tasks:
  unit:
    run: 'test "$ZIPCI_TEST"'
    inputs: [src]
    cache: true
    auto_inputs: true
    content_only: [fixtures]
    cases:
      - {name: a, test: pkg.a, inputs: [fixtures/a]}
      - {name: b, test: pkg.b, inputs: [fixtures/sub/b]}
"#;
    let jobs = plan(invoke(root, "plan", "suite.yml", yaml, &[])?)?;
    for member in ["unit__a", "unit__b"] {
        assert_eq!(jobs[member]["inputs"], 2);
        assert_eq!(jobs[member]["status"], "miss");
    }
    let narrow = yaml.replace("[fixtures]", "[fixtures/a]");
    let single = plan(invoke(
        root,
        "plan",
        "suite.yml",
        &narrow,
        &["--target", "unit__a"],
    )?)?;
    assert_eq!(single["unit__a"]["key"], jobs["unit__a"]["key"]);
    rejected(invoke(root, "plan", "suite.yml", &narrow, &[])?, &narrow);
    Ok(())
}
