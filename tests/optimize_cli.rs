use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, process::Command};

struct Fixture(tempfile::TempDir);

const SUITE: &str = r#"
[jobs.build]
command="true"
cache=true
inputs=["src"]

[jobs.unit]
command='cargo test "$ZIPCI_TEST" && cat "${ZIPCI_DEPS}/build/version"'
inputs=["src"]
cache=true
cases=[
    {name="a", test="unit::a",inputs=["tests/a.rs"]},
    {name="b", test="unit::b",inputs=["tests/b.rs"]},
    {name="c", test="unit::c",inputs=["tests/c.rs"]},
    {name="d", test="unit::d",inputs=["tests/d.rs"]},
]

[jobs.report]
command="true"
needs=["unit"]
inputs=[]
"#;

impl Fixture {
    fn repo(&self) -> PathBuf {
        self.0.path().join("repo")
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        let out = Command::new("git")
            .current_dir(self.repo())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=ZipCI", "-c", "user.email=ci@example.org"])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn commit(&self) -> Result<()> {
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-qm", "test fixture"])
    }

    fn new(pipeline: &str) -> Result<Self> {
        let fixture = Self(tempfile::tempdir()?);
        fs::create_dir_all(fixture.repo().join("src"))?;
        fs::create_dir_all(fixture.repo().join("tests"))?;
        fixture.git(&["init", "-q"])?;
        for name in [
            "src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
            "tests/a.rs",
            "tests/b.rs",
            "tests/c.rs",
            "tests/d.rs",
        ] {
            fs::write(fixture.repo().join(name), "fixture")?;
        }
        fs::write(fixture.repo().join("zipci.toml"), pipeline)?;
        fixture.commit()?;
        Ok(fixture)
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(
            std::env::var_os("ZIPCI_TEST_BIN")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
        );
        cmd.current_dir(self.0.path())
            .args(["client", action, "--repo", "repo"]);
        cmd
    }

    fn optimize(&self, args: &[&str], success: bool) -> Result<Value> {
        let out = self
            .command("optimize")
            .args(["--json", "--state", "state"])
            .args(args)
            .output()?;
        ensure!(
            out.status.success() == success,
            "optimize {args:?} stdout {} stderr {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["ok"], success);
        Ok(report)
    }

    fn plan(&self) -> Result<Value> {
        fs::write(
            self.0.path().join("profile"),
            format!(
                "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
                "a".repeat(64)
            ),
        )?;
        let out = self
            .command("plan")
            .args([
                "--profile",
                "profile",
                "--state",
                "state",
                "--pipeline",
                "candidate.toml",
                "--json",
            ])
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&out.stdout)?["jobs"].take())
    }

    fn timing(&self, name: &str, ms: u64) -> Result<()> {
        let history = self.0.path().join("state/history-v1");
        fs::create_dir_all(&history)?;
        let key = Sha256::digest(name.as_bytes());
        fs::write(
            history.join(format!("{key:x}.json")),
            json!({"samples":2,"last_ms":1,"estimate_ms":ms}).to_string(),
        )?;
        Ok(())
    }
}

#[test]
fn historical_balancing_coverage_inference_and_cache_boundaries() -> Result<()> {
    let fixture = Fixture::new(SUITE)?;
    let dir = fixture.0.path();
    for (name, ms) in [
        ("unit__a", 90),
        ("unit__b", 60),
        ("unit__c", 40),
        ("unit__d", 10),
    ] {
        fixture.timing(name, ms)?;
    }
    let args = [
        "--target",
        "unit",
        "--shards",
        "2",
        "--apply-hints",
        "--output",
        "candidate.toml",
    ];
    let file = dir.join("candidate.toml");
    let preview = fixture.optimize(&[&args[..], &["--dry-run"]].concat(), true)?;
    assert!(!file.exists());
    assert_eq!(preview["created"], false);
    let result = fixture.optimize(&args, true)?;
    assert_eq!(result["created"], true);
    assert_eq!(preview["jobs"], result["jobs"]);
    let unit = &result["jobs"]["unit"];
    assert_eq!(unit["missing_needs"], json!(["build"]));
    assert_eq!(unit["missing_inputs"], json!(["Cargo.lock", "Cargo.toml"]));
    assert_eq!(unit["measured_cases"], 4);
    assert_eq!(
        unit["shards"],
        json!([
            {"job":"unit__shard_1","cases":["a","d"],"estimate_ms":100},
            {"job":"unit__shard_2","cases":["b","c"],"estimate_ms":100}
        ])
    );
    let body = fs::read_to_string(&file)?;
    assert_eq!(
        fs::read_to_string(fixture.repo().join("zipci.toml"))?,
        SUITE
    );
    fixture.optimize(&args, false)?;
    assert_eq!(fs::read_to_string(&file)?, body);
    let graph = fixture
        .command("graph")
        .args(["--pipeline", "candidate.toml"])
        .output()?;
    ensure!(
        graph.status.success(),
        "{}",
        String::from_utf8_lossy(&graph.stderr)
    );
    let dot = String::from_utf8(graph.stdout)?;
    for shard in ["unit__shard_1", "unit__shard_2"] {
        assert!(dot.contains(&format!("\"build\" -> \"{shard}\"")));
        assert!(dot.contains(&format!("\"{shard}\" -> \"report\"")));
    }
    // A verified, empty cached prerequisite makes downstream keys available
    // without requiring a VM on the developer machine.
    let pending = fixture.plan()?;
    assert_eq!(pending["unit__shard_1"]["waiting_for"], json!(["build"]));
    let obj = dir
        .join("state/objects")
        .join(pending["build"]["key"].as_str().unwrap());
    fs::create_dir_all(obj.join("outputs"))?;
    fs::write(obj.join("digest"), format!("{:x}", Sha256::digest([])))?;
    let before = fixture.plan()?;
    assert_eq!(before["build"]["status"], "hit");
    assert!(before["unit__shard_2"]["key"].is_string());
    fs::write(fixture.repo().join("tests/a.rs"), "changed")?;
    fixture.commit()?;
    let after = fixture.plan()?;
    assert_ne!(
        before["unit__shard_1"]["key"],
        after["unit__shard_1"]["key"]
    );
    assert_eq!(
        before["unit__shard_2"]["key"],
        after["unit__shard_2"]["key"]
    );
    Ok(())
}

#[test]
fn discovery_stays_live_and_unknown_timings_do_not_hide_cases() -> Result<()> {
    let fixture = Fixture::new(
        r#"
[jobs.unit]
command='run "$ZIPCI_TEST"'
cache=true
inputs=["src"]
discover={dir="tests",suffix=".rs"}
"#,
    )?;
    let dir = fixture.0.path();
    let first = fixture.optimize(&["--shards", "2", "--output", "candidate.toml"], true)?;
    let shards = &first["jobs"]["unit"]["shards"];
    assert_eq!(shards[0]["estimate_ms"], Value::Null);
    assert_eq!(shards[0]["cases"].as_array().unwrap().len(), 2);
    assert_eq!(shards[1]["cases"].as_array().unwrap().len(), 2);
    fs::write(fixture.repo().join("tests/e.rs"), "new")?;
    let args = ["--pipeline", "candidate.toml"];
    assert_eq!(
        fixture.optimize(&args, true)?["jobs"]["unit"]["case_count"],
        4
    );
    fixture.commit()?;
    let updated = fixture.optimize(&args, true)?;
    assert_eq!(updated["jobs"]["unit"]["case_count"], 5);
    assert_eq!(
        updated["jobs"]["unit"]["shards"].as_array().unwrap().len(),
        2
    );
    assert!(fs::read_to_string(dir.join("candidate.toml"))?.contains("discover"));
    Ok(())
}

#[test]
fn explicit_costs_and_advisory_hints_are_safe_by_default() -> Result<()> {
    let fixture = Fixture::new(&format!("[environment]\nnode='22'\n{SUITE}"))?;
    let file = fixture.0.path().join("costs.json");
    fs::write(&file, r#"{"unit__a":50,"unit__b":20,"unit__c":20}"#)?;
    let result = fixture.optimize(
        &[
            "--shards",
            "2",
            "--timings",
            "costs.json",
            "--output",
            "out.toml",
        ],
        true,
    )?;
    let unit = &result["jobs"]["unit"];
    assert_eq!(unit["measured_cases"], 3);
    assert_eq!(unit["shards"][0]["estimate_ms"], 50);
    assert_eq!(unit["shards"][1]["estimate_ms"], 60);
    let candidate: toml::Value =
        toml::from_str(&fs::read_to_string(fixture.0.path().join("out.toml"))?)?;
    assert_eq!(
        candidate["jobs"]["unit"]["inputs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        candidate["jobs"]["unit"]["needs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(candidate["environment"]["node"].as_str(), Some("22"));
    assert!(!fixture.0.path().join("state").exists());
    for invalid in [
        r#"{"unit__z":9}"#,
        r#"{"unit__a":0}"#,
        r#"{"unit__a":86400001}"#,
    ] {
        fs::write(&file, invalid)?;
        fixture.optimize(
            &[
                "--shards",
                "2",
                "--timings",
                "costs.json",
                "--output",
                "bad.toml",
            ],
            false,
        )?;
    }
    for args in [
        ["--target", "missing"],
        ["--shards", "0"],
        ["--shards", "65"],
        ["--output", "invalid.yaml"],
    ] {
        fixture.optimize(&args, false)?;
    }
    assert!(!fixture.0.path().join("bad.toml").exists());
    Ok(())
}

#[test]
fn inferred_cycles_never_reach_disk() -> Result<()> {
    let fixture = Fixture::new(
        r#"
[jobs.a]
command='cat "$ZIPCI_DEPS/b/value"'
inputs=[]
[jobs.b]
command='cat "$ZIPCI_DEPS/a/value"'
inputs=[]
"#,
    )?;
    let preview = fixture.optimize(&[], true)?;
    assert_eq!(preview["jobs"]["a"]["missing_needs"], json!(["b"]));
    let invalid = fixture.optimize(&["--apply-hints", "--output", "bad.toml"], false)?;
    assert!(invalid["error"].as_str().unwrap().contains("cycle"));
    assert!(!fixture.0.path().join("bad.toml").exists());
    Ok(())
}

#[test]
fn literal_member_outputs_are_detected_even_outside_target() -> Result<()> {
    let suite = SUITE.replace(
        "command=\"true\"\nneeds=[\"unit\"]",
        "command='cat message \"$ZIPCI_DEPS/unit__a/value\"'",
    );
    let fixture = Fixture::new(&suite)?;
    fs::write(fixture.repo().join("message"), "data")?;
    fixture.commit()?;
    let result = fixture.optimize(&[], true)?;
    assert_eq!(result["jobs"]["report"]["missing_needs"], json!(["unit"]));
    assert_eq!(
        result["jobs"]["report"]["missing_inputs"],
        json!(["message"])
    );
    let failure = fixture.optimize(
        &["--target", "unit", "--shards", "2", "--output", "bad.toml"],
        false,
    )?;
    assert!(failure["error"].as_str().unwrap().contains("unit__a"));
    assert!(!fixture.0.path().join("bad.toml").exists());
    Ok(())
}

#[test]
fn optimization_preserves_batch_and_per_shard_cache_boundaries() -> Result<()> {
    let source = SUITE
        .replace("cargo test \"$ZIPCI_TEST\"", "run-tests -- \"$@\"")
        .replace("cases=[", "shards = {count = 1, batch = true}\ncases=[");
    let fixture = Fixture::new(&source)?;
    let args = [
        "--target",
        "unit",
        "--shards",
        "2",
        "--output",
        "candidate.toml",
    ];
    let result = fixture.optimize(&args, true)?;
    let groups = result["jobs"]["unit"]["shards"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    let path = fixture.0.path().join("candidate.toml");
    let frozen: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
    assert_eq!(
        frozen["jobs"]["unit"]["shards"]["batch"].as_bool(),
        Some(true)
    );
    let before = fixture.plan()?;
    fs::write(fixture.repo().join("tests/a.rs"), "changed")?;
    fixture.commit()?;
    let after = fixture.plan()?;
    for group in groups {
        let name = group["job"].as_str().unwrap();
        let touched = group["cases"].as_array().unwrap().iter().any(|c| c == "a");
        assert_eq!(before[name]["tree"] != after[name]["tree"], touched);
        assert!(before[name]["recipe"].is_string());
        assert_eq!(before[name]["recipe"] != after[name]["recipe"], touched);
    }
    Ok(())
}

const AUTO: &[&str] = &[
    "--target",
    "unit",
    "--shards",
    "auto",
    "--jobs",
    "4",
    "--setup-ms",
    "10",
];

#[test]
fn auto_freezes_batch_members_and_plan_keys_for_run() -> Result<()> {
    let suite = SUITE
        .replace("cargo test \"$ZIPCI_TEST\"", "run-tests -- \"$@\"")
        .replace("cases=[", "slots=2\nshards={count=1,batch=true}\ncases=[");
    let f = Fixture::new(&suite)?;
    for id in ["unit__a", "unit__b", "unit__c", "unit__d"] {
        f.timing(id, 110)?;
    }
    let args = [AUTO, &["--output", "candidate.toml"]].concat();
    let result = f.optimize(&args, true)?;
    let review = &result["jobs"]["unit"];
    assert_eq!(review["capacity"]["count"], 2);
    assert_eq!(review["capacity"]["longest_ms"], 210);
    assert_eq!(review["capacity"]["score_ms"], 215);
    assert_eq!(review["capacity"]["unmeasured_jobs"], 1);
    assert_eq!(review["shards"][0]["cases"], json!(["a", "c"]));
    assert_eq!(review["shards"][1]["cases"], json!(["b", "d"]));
    let dir = f.0.path();
    let source = fs::read_to_string(dir.join("candidate.toml"))?;
    let toml: toml::Value = toml::from_str(&source)?;
    let plan = &toml["jobs"]["unit"]["shards"];
    assert_eq!(plan["count"].as_integer(), Some(2));
    assert_eq!(plan["batch"].as_bool(), Some(true));
    assert_eq!(plan["timings_ms"]["a"].as_integer(), Some(100));
    let jobs = f.plan()?;
    for name in ["unit__shard_1", "unit__shard_2"] {
        let obj = dir
            .join("state/objects")
            .join(jobs[name]["key"].as_str().unwrap());
        fs::create_dir_all(obj.join("outputs"))?;
        fs::write(obj.join("digest"), format!("{:x}", Sha256::digest([])))?;
    }
    f.timing("unit__a", 9000)?;
    f.timing("build", 50000)?;
    let hinted = f.optimize(&[AUTO, &["--apply-hints"]].concat(), true)?;
    assert_eq!(hinted["jobs"]["unit"]["capacity"]["parallel_slot_ms"], 0);
    let frozen = f.optimize(&["--pipeline", "candidate.toml"], true)?;
    assert_eq!(frozen["jobs"]["unit"]["shards"], review["shards"]);
    let run = f
        .command("run")
        .args([
            "--pipeline",
            "candidate.toml",
            "--target",
            "unit",
            "--state",
            "state",
            "--profile",
            "profile",
            "--jobs",
            "4",
            "--report",
            "run.json",
        ])
        .output()?;
    ensure!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: Value = serde_json::from_slice(&fs::read(dir.join("run.json"))?)?;
    assert_eq!(
        report["suites"]["unit"],
        json!(["unit__shard_1", "unit__shard_2"])
    );
    assert_eq!(report["hits"], 2);
    assert_eq!(report["executed"], 0);
    Ok(())
}

#[test]
fn auto_charges_setup_and_only_independent_work() -> Result<()> {
    let suite = SUITE.replace(
        "cases=[",
        r#"
slots=2
needs=["build"]
shards={count=1,timings_ms={a=100,b=100,c=100,d=100}}
cases=["#,
    );
    let f = Fixture::new(&format!(
        "{suite}\n[jobs.other]\nslots=2\ninputs=[]\ncommand='true'"
    ))?;
    f.timing("build", 8000)?;
    f.timing("report", 8000)?;
    let preview = f.optimize(AUTO, true)?;
    assert_eq!(preview["jobs"]["unit"]["capacity"]["parallel_slot_ms"], 0);
    assert_eq!(preview["jobs"]["unit"]["capacity"]["count"], 2);
    let mut costly = AUTO.to_vec();
    *costly.last_mut().unwrap() = "500";
    let overhead = f.optimize(&costly, true)?;
    assert_eq!(overhead["jobs"]["unit"]["capacity"]["count"], 1);
    f.timing("other", 1000)?;
    let busy = f.optimize(AUTO, true)?;
    assert_eq!(busy["jobs"]["unit"]["capacity"]["parallel_slot_ms"], 2000);
    assert_eq!(busy["jobs"]["unit"]["capacity"]["count"], 1);
    Ok(())
}

#[test]
fn auto_rejects_missing_costs_invalid_capacity_and_impossible_timeouts() -> Result<()> {
    let f = Fixture::new(&SUITE.replace("cases=[", "timeout_secs=1\nslots=2\ncases=["))?;
    f.optimize(AUTO, false)?;
    f.timing("unit__a", 900)?;
    f.optimize(AUTO, false)?;
    f.timing("unit__a", 300)?;
    assert_eq!(
        f.optimize(AUTO, true)?["jobs"]["unit"]["capacity"]["count"],
        2
    );
    f.optimize(&AUTO[2..], false)?;
    f.optimize(&AUTO[..6], false)?;
    f.optimize(&["--shards", "2", "--jobs", "4"], false)?;
    for (jobs, setup) in [("1", "0"), ("65", "0"), ("4", "86400001")] {
        let bad = [&AUTO[..4], &["--jobs", jobs, "--setup-ms", setup]].concat();
        f.optimize(&bad, false)?;
    }
    Ok(())
}

#[test]
fn explicit_large_pipeline_round_trips_with_separate_timing_limit() -> Result<()> {
    let f = Fixture::new(SUITE)?;
    let dir = f.0.path();
    let mut large = SUITE.to_string();
    for index in 0..10 {
        large.push_str(&format!(
            "\n[jobs.extra_{index}]\ninputs=[]\ncommand='{}'\n",
            "x".repeat(110_000)
        ));
    }
    fs::write(dir.join("large.toml"), large)?;
    f.optimize(
        &["--pipeline", "large.toml", "--output", "result.toml"],
        true,
    )?;
    assert!(dir.join("result.toml").metadata()?.len() > 1024 * 1024);
    f.optimize(&["--pipeline", "result.toml"], true)?;
    fs::File::create(dir.join("oversize.toml"))?.set_len(8 * 1024 * 1024 + 1)?;
    f.optimize(&["--pipeline", "oversize.toml"], false)?;
    let padded = format!("{{}}{}", " ".repeat(1024 * 1024));
    fs::write(dir.join("times.json"), padded)?;
    f.optimize(&["--shards", "2", "--timings", "times.json"], false)?;
    std::os::unix::fs::symlink("large.toml", dir.join("link.toml"))?;
    f.optimize(&["--pipeline", "link.toml"], false)?;
    Ok(())
}

#[test]
fn parent_hints_cannot_hide_explicit_exclusions() -> Result<()> {
    let f = Fixture::new("[jobs.unit]\ninputs=[]\ncommand='true'\n")?;
    fs::create_dir(f.repo().join("src/pkg"))?;
    fs::write(f.repo().join("src/pkg/main.js"), "")?;
    fs::write(f.repo().join("src/pkg/t.js"), "")?;
    fs::write(
        f.repo().join("zipci.toml"),
        r#"[jobs.unit]
inputs=["src/pkg"]
exclude_inputs=["src/pkg/t.js"]
command="node src/pkg/t.js"
cache=true
"#,
    )?;
    f.commit()?;
    let result = f.optimize(&["--apply-hints", "--output", "output.toml"], false)?;
    assert!(
        result["error"]
            .as_str()
            .unwrap_or_default()
            .contains("exclude_inputs")
    );
    Ok(())
}
