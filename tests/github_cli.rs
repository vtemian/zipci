use std::process::Command;

#[test]
fn signed_github_workflow() {
    // Embed the offline fixture for cross-built test executables on a worker.
    let binary =
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
    let status = Command::new("python3")
        .args(["-IB", "-c", include_str!("github_cli.py")])
        .arg(binary)
        .status()
        .expect("running GitHub fixture with python3");
    assert!(status.success());
}

#[test]
fn preview_create_repeat_and_protect_listener_files() -> anyhow::Result<()> {
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let config = root.join("github.toml");
    let secret = root.join("github.toml.key");
    let token = root.join("token");
    let profile = root.join("profile");
    let init = |args: &[&str], ok: bool| -> anyhow::Result<serde_json::Value> {
        let binary = std::env::var_os("ZIPCI_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
        let out = Command::new(binary)
            .args(["server", "github", "init", "--config"])
            .arg(&config)
            .args(["--repo", "demo/app", "--branch", "main", "--token-file"])
            .arg(&token)
            .arg("--profile")
            .arg(&profile)
            .args(args)
            .arg("--json")
            .output()?;
        assert_eq!(out.status.success(), ok, "{out:?}");
        let result: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(result["ok"], ok);
        assert!(!format!("{out:?}").contains("canary"));
        Ok(result)
    };
    let preview = init(&["--dry-run"], true)?;
    assert_eq!(preview["events"], serde_json::json!(["push"]));
    init(&["--listen", "0.0.0.0:8080", "--dry-run"], false)?;
    init(&[], false)?;
    assert_eq!(fs::read_dir(root)?.count(), 0);
    fs::write(&token, "canary-status-token")?;
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
    fs::write(
        &profile,
        format!(
            "id='{}'\nfirecracker='f'\nsnapshot='s'\nmemory='m'\nrootfs='r'",
            "a".repeat(64)
        ),
    )?;
    let first = init(&[], true)?;
    assert_eq!(first["created"], true);
    let key = fs::read_to_string(&secret)?;
    assert_eq!(key.len(), 64);
    assert!(!first.to_string().contains(&key));
    for path in [&config, &secret] {
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    }
    let body = fs::read_to_string(&config)?;
    assert!(!body.contains("canary") && !body.contains(&key));
    assert_eq!(init(&[], true)?["created"], false);
    init(&["--approver", "42"], false)?;
    assert_eq!(body, fs::read_to_string(&config)?);
    assert_eq!(key, fs::read_to_string(&secret)?);
    assert!(!root.join("github.toml.state").exists());
    Ok(())
}
