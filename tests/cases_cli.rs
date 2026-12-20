//! Exercise suite expansion and per-test caching through the public CLI without KVM.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command};

struct Repo(tempfile::TempDir);

impl Repo {
    fn new(config: &str, body: &str) -> Result<Self> {
        let repo = Self(tempfile::tempdir()?);
        fs::create_dir_all(repo.root().join("tests/sub"))?;
        repo.git(&["init", "-q"])?;
        for path in ["src", "tests/foo.py", "tests/sub/foo.py"] {
            repo.write(path, "initial")?;
        }
        repo.write(config, body)?;
        repo.commit()?;
        fs::write(
            repo.0.path().join("profile"),
            format!(
                "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
                "a".repeat(64)
            ),
        )?;
        Ok(repo)
    }

    fn root(&self) -> PathBuf {
        self.0.path().join("repo")
    }

    fn write(&self, path: &str, body: &str) -> std::io::Result<()> {
        fs::write(self.root().join(path), body)
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        let output = Command::new("git")
            .current_dir(self.root())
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
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn commit(&self) -> Result<()> {
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-qm", "fixture"])
    }

    fn cli(&self, action: &str) -> Command {
        let mut cmd = Command::new(
            std::env::var_os("ZIPCI_TEST_BIN")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
        );
        cmd.args([action, "--repo"]).arg(self.root());
        if matches!(action, "plan" | "run") {
            cmd.arg("--profile")
                .arg(self.0.path().join("profile"))
                .arg("--state")
                .arg(self.0.path().join("state"));
        }
        cmd
    }

    fn output(&self, action: &str, args: &[&str]) -> Result<String> {
        let out = self.cli(action).args(args).output()?;
        ensure!(
            out.status.success(),
            "{action} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    }

    fn plan(&self, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_str::<Value>(&self.output("plan", args)?)?["jobs"].take())
    }

    // A verified, empty successful result. There is no VM on the test host.
    fn seed(&self, job: &Value) -> Result<()> {
        let obj = self
            .0
            .path()
            .join("state/objects")
            .join(job["key"].as_str().unwrap());
        fs::create_dir_all(obj.join("outputs"))?;
        fs::write(
            obj.join("digest"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )?;
        Ok(())
    }
}

#[test]
fn suite_and_member_targets_preserve_dependencies_and_fan_in() -> Result<()> {
    let repo = Repo::new(
        "zipci.toml",
        r#"
[jobs.setup]
command='prepare'
inputs=[]
cache=true
[jobs.unit]
command='run "$ZIPCI_TEST"'
inputs=['src']
needs=['setup']
cache=true
cases=[
    {name='foo',test='pkg.foo',inputs=['tests/foo.py']},
    {name='bar',test='pkg.bar',inputs=['tests/sub/foo.py']},
]
[jobs.summary]
command='summarize'
inputs=[]
needs=['unit']
cache=true
[jobs.other]
command='other'
inputs=[]
"#,
    )?;
    assert!(repo.output("check", &[])?.starts_with("5 jobs valid"));
    for action in ["check", "graph"] {
        let out = repo.output(action, &["--target", "unit__foo", "--json"])?;
        let data: Value = serde_json::from_str(&out)?;
        assert_eq!(data["jobs"], 2);
        assert_eq!(data["graph"]["unit__foo"]["needs"], json!(["setup"]));
        assert_eq!(data["graph"]["setup"]["slots"], 1);
        assert_eq!(data["suites"]["unit"], json!(["unit__foo"]));
        assert!(!out.contains("prepare"));
    }
    let graph = repo.output("graph", &["--target", "summary"])?;
    assert!(!graph.contains("\"unit\"") && !graph.contains("\"other\""));
    for member in ["unit__foo", "unit__bar"] {
        assert!(graph.contains(&format!(r#""setup" -> "{member}""#)));
        assert!(graph.contains(&format!(r#""{member}" -> "summary""#)));
    }

    let suite = repo.plan(&["--target", "unit"])?;
    assert_eq!(suite.as_object().unwrap().len(), 3);
    for member in ["unit__foo", "unit__bar"] {
        assert_eq!(suite[member]["inputs"], 2);
        assert_eq!(suite[member]["waiting_for"], json!(["setup"]));
    }
    repo.seed(&suite["setup"])?;
    let single = repo.plan(&["--target", "unit__foo"])?;
    assert_eq!(single.as_object().unwrap().len(), 2);
    assert_eq!(single["setup"]["status"], "hit");
    assert_eq!(single["unit__foo"]["status"], "miss");
    repo.seed(&single["unit__foo"])?;
    let report = repo.0.path().join("report.json");
    repo.output(
        "run",
        &[
            "--target",
            "unit__foo",
            "--report",
            report.to_str().unwrap(),
        ],
    )?;
    let run: Value = serde_json::from_slice(&fs::read(report)?)?;
    assert_eq!(run["suites"], json!({"unit": ["unit__foo"]}));
    assert_eq!(run["hits"], 2);
    assert_eq!(run["executed"], 0);
    let pending = repo.plan(&["--target", "summary"])?;
    assert_eq!(pending["summary"]["waiting_for"], json!(["unit__bar"]));
    repo.seed(&pending["unit__bar"])?;
    assert_eq!(repo.plan(&[])?["summary"]["status"], "miss");
    repo.write("tests/foo.py", "changed")?;
    repo.commit()?;
    let partial = repo.plan(&[])?;
    assert_eq!(partial["unit__bar"]["status"], "hit");
    assert_eq!(partial["unit__foo"]["status"], "miss");
    assert_eq!(partial["summary"]["waiting_for"], json!(["unit__foo"]));
    Ok(())
}

#[test]
fn pipeline_errors_have_one_safe_json_document() -> Result<()> {
    let repo = Repo::new("zipci.toml", "[jobs.a]\ncommand='true'\ninputs=[]")?;
    for action in ["check", "graph", "plan", "diff", "run"] {
        let out = repo
            .cli(action)
            .args(["--target", "absent", "--json"])
            .output()?;
        assert!(!out.status.success());
        let error: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(error["ok"], false);
        assert_eq!(error["stage"], "target");
        let help: Value = serde_json::from_str(&repo.output(action, &["--help", "--json"])?)?;
        assert!(help["usage"].as_str().unwrap().contains(action));
    }
    repo.write("zipci.toml", "[jobs.a]\ncommand='canary")?;
    repo.commit()?;
    let out = repo.cli("run").arg("--json").output()?;
    let error: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(error["stage"], "pipeline");
    assert!(!error.to_string().contains("canary"));
    Ok(())
}

#[test]
fn yaml_same_inputs_isolate_members_and_test_selector_changes() -> Result<()> {
    let yaml = r#"
tasks:
  unit:
    run: 'run "$ZIPCI_TEST"'
    inputs: [src]
    cache: true
    cases:
      - {name: foo, test: pkg.foo, inputs: [tests/foo.py]}
      - {name: bar, test: pkg.bar, inputs: [tests/foo.py]}
"#;
    let repo = Repo::new("zipci.yml", yaml)?;
    let before = repo.plan(&[])?;
    let foo = &before["unit__foo"];
    let bar = &before["unit__bar"];
    assert_eq!(foo["inputs"], 2);
    assert_eq!(foo["tree"], bar["tree"]);
    assert_ne!(foo["key"], bar["key"]);
    repo.seed(foo)?;
    repo.seed(bar)?;
    repo.write("zipci.yml", &yaml.replace("pkg.foo", "pkg.new"))?;
    repo.commit()?;
    let after = repo.plan(&[])?;
    assert_eq!(after["unit__foo"]["tree"], foo["tree"]);
    assert_ne!(after["unit__foo"]["recipe"], foo["recipe"]);
    assert_eq!(after["unit__foo"]["status"], "miss");
    assert_eq!(after["unit__bar"]["status"], "hit");
    Ok(())
}

#[test]
fn discovery_uses_the_requested_commit_and_invalidates_only_affected_members() -> Result<()> {
    let repo = Repo::new(
        "zipci.toml",
        r#"
[jobs.unit]
command='run "$ZIPCI_TEST"'
inputs=['src']
cache=true
discover={dir='tests',suffix='.py'}
"#,
    )?;
    let cold = repo.plan(&[])?;
    let yaml = repo.0.path().join("alternative.yml");
    fs::write(
        &yaml,
        r#"
tasks:
  unit:
    run: 'run "$ZIPCI_TEST"'
    inputs: [src]
    cache: true
    discover: {dir: tests, suffix: .py}
"#,
    )?;
    assert_eq!(repo.plan(&["--pipeline", yaml.to_str().unwrap()])?, cold);
    let members = cold.as_object().unwrap();
    assert_eq!(members.len(), 2); // same basename in different directories
    for (name, job) in members {
        assert!(name.starts_with("unit__"));
        assert_eq!(job["inputs"], 2);
        repo.seed(job)?;
    }
    let warm = repo.plan(&[])?;
    assert!(
        warm.as_object()
            .unwrap()
            .values()
            .all(|j| j["status"] == "hit")
    );

    repo.write("tests/notes.txt", "ignored suffix")?;
    repo.write("tests-other.py", "outside directory")?;
    repo.commit()?;
    assert_eq!(repo.plan(&[])?, warm);
    repo.write("tests/aaa.py", "sorts first")?;
    assert_eq!(repo.plan(&[])?, warm); // untracked
    repo.commit()?;
    let expanded = repo.plan(&[])?;
    assert_eq!(expanded.as_object().unwrap().len(), 3);
    for name in members.keys() {
        assert_eq!(expanded[name], warm[name]);
    }
    assert_eq!(repo.plan(&["--rev", "HEAD^"])?, warm);
    fs::remove_file(repo.root().join("tests/aaa.py"))?;
    repo.commit()?;
    assert_eq!(repo.plan(&[])?, warm);

    repo.write("tests/sub/foo.py", "changed")?;
    repo.commit()?;
    let diff: Value = serde_json::from_str(&repo.output("diff", &["--base", "HEAD^"])?)?;
    let changes = diff["current_selector_changes"].as_object().unwrap();
    assert_eq!(changes.len(), 1);
    let name = changes.keys().next().unwrap();
    assert_eq!(changes[name]["modified"], json!(["tests/sub/foo.py"]));
    let partial = repo.plan(&[])?;
    for member in members.keys() {
        if member == name {
            assert_eq!(partial[name]["status"], "miss");
            assert_ne!(partial[name]["key"], warm[name]["key"]);
        } else {
            assert_eq!(partial[member], warm[member]);
        }
    }
    let single = repo.plan(&["--target", name])?;
    assert_eq!(single.as_object().unwrap().len(), 1);
    assert_eq!(single[name], partial[name]);

    repo.write("src", "shared change")?;
    repo.commit()?;
    let shared = repo.plan(&[])?;
    for member in members.keys() {
        assert_ne!(shared[member]["key"], partial[member]["key"]);
        assert_eq!(shared[member]["status"], "miss");
    }
    Ok(())
}

#[test]
fn check_rejects_ambiguous_names_and_invalid_discovery() -> Result<()> {
    let root = "[jobs.unit]\ncommand='run \"$ZIPCI_TEST\"'\ninputs=['src']\ncache=true\n";
    let cases = "cases=[{name='foo',test='pkg.foo',inputs=['tests/foo.py']}]";
    let repo = Repo::new("zipci.toml", &format!("{root}{cases}"))?;
    repo.output("check", &[])?;
    let file = repo.0.path().join("invalid.toml");
    for invalid in [
        "cases=[]",
        "cases=[{name='foo',test='a'},{name='bar',test='a'}]",
        "cases=[{name='bad.name',test='a'}]",
        "cases=[{name='foo',test='a',inputs=['../outside']}]",
        "discover={dir='tests',suffix='*.py'}",
        "cases=[{name='foo',test='a',inputs=['src']},{name='foo',test='b',inputs=['src']}]",
        &format!("{cases}\n[jobs.unit__foo]\ninputs=[]\ncommand='duplicate'"),
        &format!("{cases}\ndiscover={{dir='tests',suffix='.py'}}"),
        "discover={dir='../outside',suffix='.py'}",
        "discover={dir='tests',suffix='.missing'}",
    ] {
        fs::write(&file, format!("{root}{invalid}"))?;
        let out = repo.cli("check").arg("--pipeline").arg(&file).output()?;
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {invalid}");
        assert!(
            !error.is_empty() && !error.contains("panicked"),
            "{invalid}: {error}"
        );
    }
    Ok(())
}
