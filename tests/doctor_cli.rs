//! Exercise the public preflight without a Git repository, network or VM.
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn cli(dir: &Path) -> Command {
    let mut command = Command::new(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    );
    command.current_dir(dir).env("PATH", dir);
    command
}

fn report(dir: &Path, args: &[&str], expected: bool) -> Result<Value> {
    let output = cli(dir).args(["doctor", "--json"]).args(args).output()?;
    ensure!(output.status.success() == expected, "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(json["ok"], expected);
    assert!(json.get("profile").is_none());
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(json["fixes"].as_array().unwrap().is_empty(), expected);
    Ok(json)
}

fn passed(json: &Value, check: &str) -> bool {
    json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == check)
        .unwrap_or_else(|| panic!("missing check {check}"))
        .get("ok")
        .unwrap()
        .as_bool()
        .unwrap()
}

fn executable(path: &Path) -> Result<()> {
    fs::write(path, "#!/bin/sh\n: > launched\n")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn manifest(id: &str) -> String {
    format!("id='{id}'\nfirecracker='binary'\nsnapshot='state'\nmemory='memory'\nrootfs='rootfs'\n")
}

#[test]
fn client_finds_tools_and_validates_only_the_manifest() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let missing = report(dir, &[], false)?;
    assert_eq!(missing["role"], "client");
    assert!(!passed(&missing, "git"));
    assert!(!passed(&missing, "ssh"));

    executable(&dir.join("git"))?;
    executable(&dir.join("ssh"))?;
    fs::write(dir.join("profile"), manifest(&"a".repeat(64)))?;
    let ready = report(dir, &["--profile", "profile"], true)?;
    for item in ["git", "ssh", "platform", "profile"] {
        assert!(passed(&ready, item));
    }
    assert_eq!(fs::read_dir(dir)?.count(), 3);
    Ok(())
}

#[test]
fn server_verifies_images_without_executing_them() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    executable(&dir.join("binary"))?;
    for name in ["state", "memory", "rootfs"] {
        fs::write(dir.join(name), name)?;
    }
    let digest = cli(dir)
        .args(["fingerprint", "binary", "state", "memory", "rootfs"])
        .output()?;
    ensure!(digest.status.success());
    fs::write(
        dir.join("profile"),
        manifest(std::str::from_utf8(&digest.stdout)?.trim()),
    )?;
    let args = ["--server", "--profile", "profile"];
    let result = report(dir, &args, false)?;
    assert_eq!(result["role"], "server");
    assert_eq!(passed(&result, "platform"), cfg!(target_os = "linux"));
    assert!(passed(&result, "fingerprint"));
    assert!(passed(&result, "firecracker"));
    // The test user owns this temporary bundle and can modify it.
    assert!(!passed(&result, "permissions"));
    if !cfg!(target_os = "linux") {
        assert!(!passed(&result, "kvm"));
    }
    fs::write(dir.join("memory"), "edited")?;
    fs::set_permissions(dir.join("binary"), fs::Permissions::from_mode(0o444))?;
    let edited = report(dir, &args, false)?;
    assert!(!passed(&edited, "fingerprint"));
    assert!(!passed(&edited, "firecracker"));
    fs::write(
        dir.join("profile"),
        format!(
            "{}https_host='https://private.example/path'\n",
            manifest(&"a".repeat(64))
        ),
    )?;
    let bad_host = report(dir, &args, false)?;
    assert!(!passed(&bad_host, "https_host"));
    assert!(!bad_host.to_string().contains("private.example"));
    assert!(!dir.join("launched").exists());
    Ok(())
}

#[test]
fn diagnostics_keep_private_manifest_and_argument_data_out_of_errors() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let secret = "PRIVATE_EXAMPLE_PLACEHOLDER";
    fs::write(dir.join(secret), format!("untrusted='{secret}'"))?;
    let output = cli(dir)
        .args(["doctor", "--profile", secret, "--json"])
        .output()?;
    assert!(!output.status.success());
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains(secret));
    }
    let result = serde_json::from_slice(&output.stdout)?;
    assert!(!passed(&result, "profile"));
    for args in [
        vec!["--profile"],
        vec!["--server", "--server"],
        vec!["--json"],
        vec!["--unknown"],
    ] {
        assert!(!passed(&report(dir, &args, false)?, "arguments"));
    }
    let help = cli(dir).args(["doctor", "--help"]).output()?;
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout)?.contains("--server"));
    let structured = report(dir, &["--help"], true)?;
    assert!(structured["usage"].as_str().unwrap().contains("--server"));
    Ok(())
}
