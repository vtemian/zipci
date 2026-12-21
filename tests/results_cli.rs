use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn results(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zipci"));
    cmd.args(["server", "results", "--artifacts"]).arg(dir);
    cmd
}

fn report(dir: &Path) -> Value {
    let output = results(dir).arg("--json").output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn lists_and_downloads_only_private_regular_outputs() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("artifacts");
    assert_eq!(report(&dir)["artifacts"], json!([]));
    fs::create_dir_all(dir.join("unit/run"))?;
    let bytes = b"\0\xffpayload";
    fs::write(dir.join("unit/run/a file"), bytes)?;
    fs::File::create(dir.join("unit/b"))?.set_len(33 << 20)?;
    let listing = report(&dir);
    assert_eq!(
        listing["artifacts"],
        json!([
            {"job":"unit","path":"unit/b","bytes":33<<20,"downloadable":false},
            {"job":"unit","path":"unit/run/a file","bytes":bytes.len(),"downloadable":true}
        ])
    );
    let payload = results(&dir)
        .args(["--download", "unit/run/a file"])
        .output()?;
    assert!(payload.status.success());
    assert_eq!(payload.stdout, bytes);
    assert!(
        !results(&dir)
            .args(["--download", "unit/b"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn unsafe_paths_and_link_swaps_cannot_expose_other_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("artifacts");
    fs::create_dir_all(dir.join("unit"))?;
    fs::write(temp.path().join("outside"), "hidden")?;
    fs::write(dir.join("unit/plain"), "ok")?;
    assert_eq!(report(&dir)["artifacts"][0]["path"], "unit/plain");
    fs::remove_file(dir.join("unit/plain"))?;
    symlink("../../outside", dir.join("unit/plain"))?;
    symlink("../..", dir.join("unit/sub"))?;
    fs::hard_link(temp.path().join("outside"), dir.join("unit/hard"))?;
    let listing = report(&dir);
    assert_eq!(listing["artifacts"], json!([]));
    assert!(!listing["warnings"].as_array().unwrap().is_empty());
    for name in [
        "unit/hard",
        "unit/plain",
        "unit/sub/outside",
        "unit/../../outside",
        "/etc/passwd",
        "unit//a",
        "unit/./b",
        r"unit\file",
    ] {
        let output = results(&dir).args(["--download", name]).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let alias = temp.path().join("alias");
    symlink(&dir, &alias)?;
    assert!(!results(&alias).output()?.status.success());
    Ok(())
}

#[test]
fn junit_counts_cases_across_jobs_without_copying_test_logs() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join("api"))?;
    fs::create_dir_all(dir.join("ui/reports"))?;
    fs::write(
        dir.join("api/a.xml"),
        r#"<?xml version="1.0"?>
<testsuites><testsuite name="outer" tests="77"><testsuite name="suite">
    <testcase classname="C" name="a &amp; b" time="1.2346"/>
    <testcase name="b" time="0.5"><failure message="private">private</failure></testcase>
    <testcase name="c"><skipped/></testcase>
</testsuite></testsuite></testsuites>"#,
    )?;
    fs::write(
        dir.join("ui/reports/b.XML"),
        r#"<testsuite><testcase name="d"><error><![CDATA[private]]></error></testcase></testsuite>"#,
    )?;
    let listing = report(dir);
    assert!(!listing.to_string().contains("private"));
    let tests = &listing["tests"];
    assert_eq!(tests["total"], 4);
    assert_eq!(tests["passed"], 1);
    assert_eq!(tests["failed"], 2);
    assert_eq!(tests["skipped"], 1);
    assert_eq!(tests["duration_ms"], 1735);
    let first = &tests["cases"][0];
    assert_eq!(first["name"], "a & b");
    assert_eq!(first["suite"], "suite");
    assert_eq!(first["class"], "C");
    assert_eq!(first["duration_ms"], 1235);
    assert_eq!(tests["cases"][3]["path"], "ui/reports/b.XML");
    assert_eq!(tests["cases"][3]["status"], "failed");
    Ok(())
}

#[test]
fn malformed_or_oversized_xml_cannot_contribute_partial_cases() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let job = temp.path().join("unit");
    fs::create_dir(&job)?;
    let good = r#"<testsuite><testcase name="a"/></testsuite>"#;
    fs::write(job.join("valid.xml"), good)?;
    fs::write(job.join("partial.xml"), format!("{good}<testsuite>"))?;
    fs::write(
        job.join("external.xml"),
        format!(r#"<!DOCTYPE testsuite SYSTEM "file:///etc/passwd">{good}"#),
    )?;
    fs::write(
        job.join("invalid.xml"),
        r#"<testsuite><testcase name="nan" time="NaN"/></testsuite>"#,
    )?;
    fs::write(job.join("ignored.xml"), r#"<other><testsuite/></other>"#)?;
    fs::File::create(job.join("large.xml"))?.set_len(3 << 20)?;
    let listing = report(temp.path());
    assert_eq!(listing["tests"]["total"], 1);
    assert_eq!(listing["artifacts"].as_array().unwrap().len(), 6);
    assert_eq!(listing["warnings"].as_array().unwrap().len(), 4);
    Ok(())
}

#[test]
fn history_matches_unique_cases_by_job_report_suite_class_and_name() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    for dir in ["now", "recent", "older"] {
        fs::create_dir_all(root.join(dir).join("unit"))?;
    }
    let write = |path: &str, body: &str| {
        fs::write(
            root.join(path),
            format!(r#"<testsuite name="s">{body}</testsuite>"#),
        )
    };
    write(
        "now/unit/a.xml",
        r#"
        <testcase name="first"/>
        <testcase name="second"><failure/></testcase>
        <testcase name="third" classname="x"/>
        <testcase name="fourth"/>
        <testcase name="repeated"/>
        <testcase name="repeated"/>
        <testcase name="different-suite"/>
    "#,
    )?;
    write(
        "recent/unit/a.xml",
        r#"
        <testcase name="first"><skipped/></testcase>
        <testcase name="second"/>
        <testcase name="third"><failure/></testcase>
        <testcase name="fourth"><failure/></testcase>
        <testcase name="fourth"/>
        <testcase name="repeated"><failure/></testcase>
        <testsuite name="s2"><testcase name="different-suite"><failure/></testcase></testsuite>
    "#,
    )?;
    write(
        "older/unit/a.xml",
        r#"<testcase name="first"><error/></testcase>"#,
    )?;
    fs::create_dir(root.join("older/other"))?;
    write(
        "older/other/a.xml",
        r#"<testcase name="fourth"><error/></testcase>"#,
    )?;
    write(
        "older/unit/b.xml",
        r#"<testcase name="fourth"><error/></testcase>"#,
    )?;
    fs::write(root.join("older/unit/private.xml"), "<")?;
    let output = results(&root.join("now"))
        .current_dir(root)
        .args([
            "--previous",
            "recent",
            "--previous",
            "missing",
            "--previous",
            "older",
            "--json",
        ])
        .output()?;
    assert!(output.status.success());
    let doc: Value = serde_json::from_slice(&output.stdout)?;
    assert!(!doc.to_string().contains("private"));
    assert_eq!(doc["warnings"].as_array().unwrap().len(), 1);
    let tests = &doc["tests"];
    assert_eq!(tests["flaky"], 2);
    assert_eq!(tests["failed"], 1);
    let cases = tests["cases"].as_array().unwrap();
    assert_eq!(cases[0]["history"], json!(["skipped", "failed"]));
    assert_eq!(cases[0]["flaky"], true);
    assert_eq!(cases[1]["history"], json!(["passed"]));
    for case in &cases[2..] {
        assert_eq!(case["history"], json!([]));
        assert_eq!(case["flaky"], false);
    }
    Ok(())
}

#[test]
fn history_checks_only_ten_previous_attempts() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir_all(root.join("now/unit"))?;
    fs::create_dir_all(root.join("old/unit"))?;
    fs::write(
        root.join("now/unit/a.xml"),
        r#"<testsuite><testcase name="a"/></testsuite>"#,
    )?;
    fs::write(
        root.join("old/unit/a.xml"),
        r#"<testsuite><testcase name="a"><error/></testcase></testsuite>"#,
    )?;
    let mut cmd = results(&root.join("now"));
    for i in 0..10 {
        cmd.arg("--previous").arg(root.join(i.to_string()));
    }
    let output = cmd
        .arg("--previous")
        .arg(root.join("old"))
        .arg("--json")
        .output()?;
    assert!(output.status.success());
    let doc: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(doc["tests"]["flaky"], 0);
    assert_eq!(doc["warnings"].as_array().unwrap().len(), 1);
    Ok(())
}
