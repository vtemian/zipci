use anyhow::{Result, ensure};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

// Cross-built tests may run on a worker without the build machine's paths.
fn binary() -> Command {
    Command::new(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    )
}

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
        let output = binary()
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

#[test]
fn cli_observer_identity_follows_bytes_only_for_auto_inputs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::write(
        root.join("zipci.toml"),
        r#"
[jobs.auto]
command="true"
inputs=[]
cache=true
auto_inputs=true
[jobs.explicit]
command="true"
inputs=[]
cache=true
"#,
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "observer"])?;
    fs::write(
        root.join("profile"),
        format!(
            "id='{}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
            "a".repeat(64)
        ),
    )?;
    let invoke = |action: &str, extra: &[&str]| {
        binary()
            .current_dir(root)
            .args([action, "--profile", "profile", "--state", "state"])
            .args(extra)
            .output()
    };
    let plan = |extra: &[&str]| -> Result<Value> {
        let output = invoke("plan", extra)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["jobs"].take())
    };
    let initial = plan(&[])?;
    // The installed binary may be sealed read-only. This fixture mutates its own bytes.
    fs::write(root.join("copy"), fs::read(binary().get_program())?)?;
    let args = ["--observer", "copy"];
    assert_eq!(plan(&args)?, initial);
    // Seed valid empty results. A miss would attempt to launch the absent VM.
    for name in ["auto", "explicit"] {
        let obj = root
            .join("state/objects")
            .join(initial[name]["key"].as_str().unwrap());
        fs::create_dir_all(obj.join("outputs"))?;
        fs::write(
            obj.join("digest"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )?;
    }
    let run = invoke("run", &args)?;
    ensure!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    fs::write(root.join("copy"), "different binary")?;
    let changed = plan(&args)?;
    assert_ne!(changed["auto"]["key"], initial["auto"]["key"]);
    assert_eq!(changed["auto"]["status"], "miss");
    assert_eq!(changed["explicit"]["key"], initial["explicit"]["key"]);
    assert_eq!(changed["explicit"]["status"], "hit");
    std::os::unix::fs::symlink("copy", root.join("link"))?;
    assert!(plan(&["--observer", "link"]).is_err());
    Ok(())
}

#[test]
fn cli_yaml_named_profile_is_scoped_to_its_task() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::write(
        root.join("zipci.yml"),
        r#"
tasks:
  build:
    run: make
    cache: true
    profile: high
  lint:
    run: lint
    cache: true
"#,
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "YAML"])?;
    fs::create_dir_all(root.join("profiles/high"))?;
    let profile = |id: &str| {
        format!(
            "id='{}'\nfirecracker='fc'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n",
            id.repeat(64)
        )
    };
    fs::write(root.join("profile"), profile("a"))?;
    let args = ["plan", "--profile", "profile", "--state", "missing"];
    let missing = binary().current_dir(root).args(args).output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--profiles"));
    let plan = |id| -> Result<Value> {
        fs::write(root.join("profiles/high/profile.toml"), profile(id))?;
        let output = binary()
            .current_dir(root)
            .args(args)
            .args(["--profiles", "profiles"])
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["jobs"].take())
    };
    let before = plan("b")?;
    let after = plan("c")?;
    assert_eq!(before["build"]["profile"], "high");
    assert_ne!(before["build"]["key"], after["build"]["key"]);
    assert_eq!(before["lint"]["key"], after["lint"]["key"]);
    assert!(!root.join("missing").exists());
    Ok(())
}
