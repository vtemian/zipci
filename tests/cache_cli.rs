use anyhow::{Result, ensure};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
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

#[test]
fn cli_plan_is_read_only_and_respects_content_mode_and_profile() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("src/file"), "v1")?;
    fs::write(root.join("src-other"), "not a child")?;
    fs::write(
        root.join("zipci.toml"),
        r#"
[jobs.a]
command="true"
inputs=["src","src/file"]
cache=true
[jobs.b]
command="false"
inputs=[]
needs=["a"]
cache=true
[jobs.live]
command="false"
inputs=[]
"#,
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "first"])?;
    let plan = |options: &str| -> Result<Value> {
        fs::write(
            root.join("profile"),
            format!(
                "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n{options}\n",
                "a".repeat(64)
            ),
        )?;
        let output = Command::new(env!("CARGO_BIN_EXE_zipci"))
            .current_dir(root)
            .args(["plan", "--profile", "profile", "--state", "missing"])
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!root.join("missing").exists());
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["jobs"].take())
    };
    let before = plan("")?;
    assert_eq!(before["a"]["inputs"], 1);
    assert_eq!(before["a"]["status"], "miss");
    assert_eq!(before["b"]["status"], "pending");
    assert!(before["b"]["key"].is_null());
    assert_eq!(before["b"]["recipe"].as_str().unwrap().len(), 64);
    assert_eq!(before["b"]["waiting_for"][0], "a");
    assert_eq!(before["live"]["status"], "disabled");
    for option in [
        "fixed_root=true",
        "https_host='example.invalid'",
        "writable_root=true",
    ] {
        assert_ne!(before["a"]["key"], plan(option)?["a"]["key"]);
    }
    fs::write(root.join("src-other"), "changed")?;
    git(root, &["commit", "-qam", "sibling"])?;
    assert_eq!(plan("")?, before);
    git(root, &["update-index", "--chmod=+x", "src/file"])?;
    git(root, &["commit", "-qm", "mode"])?;
    assert_ne!(before["a"]["key"], plan("")?["a"]["key"]);
    Ok(())
}
