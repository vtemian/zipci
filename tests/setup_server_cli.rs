//! The setup preflight only reads input bytes. No Linux host or VM is needed.
use anyhow::{Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into()),
    );
    cmd.current_dir(dir).args(["setup-server", "--json"]);
    cmd
}

fn report(cmd: &mut Command, ok: bool) -> Result<Value> {
    let output = cmd.output()?;
    ensure!(
        output.status.success() == ok,
        "unexpected status: {:?}",
        output
    );
    let data: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(data["ok"], ok);
    if !ok {
        assert!(data["error"].is_string());
    }
    Ok(data)
}

fn inputs(dir: &Path) -> Result<Command> {
    inputs_at(dir, Path::new("new worker"))
}

fn inputs_at(dir: &Path, out: &Path) -> Result<Command> {
    let mut cmd = cli(dir);
    cmd.args(["--dry-run", "--output"]).arg(out);
    for name in ["firecracker", "kernel", "busybox"] {
        fs::write(dir.join(name), name)?;
        cmd.arg(format!("--{name}"))
            .arg(name)
            .arg(format!("--{name}-sha256"))
            .arg(format!("{:x}", Sha256::digest(name.as_bytes())));
    }
    Ok(cmd)
}

#[test]
fn preflight_is_read_only_and_does_not_run_tools() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let help = report(cli(root).arg("--help"), true)?;
    assert!(help["usage"].as_str().unwrap().contains("--dry-run"));
    let data = report(inputs(root)?.env("PATH", ""), true)?;
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["firecracker_commit"], help["firecracker_commit"]);
    assert_eq!(
        Path::new(data["profile"].as_str().unwrap()),
        root.canonicalize()?.join("new worker/bundle/profile.toml")
    );
    assert_eq!(fs::read_dir(root)?.count(), 3);
    Ok(())
}

#[test]
fn rejects_missing_mismatched_and_duplicate_pins() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for name in ["firecracker", "kernel", "busybox"] {
        let mut cmd = inputs(root)?;
        fs::write(root.join(name), "changed")?;
        let data = report(&mut cmd, false)?;
        assert!(
            data["error"]
                .as_str()
                .unwrap()
                .contains(&format!("SHA-256 mismatch for --{name}"))
        );
    }
    report(inputs(root)?.args(["--guest", "kernel"]), false)?;
    report(
        inputs(root)?.args(["--guest-sha256", &"0".repeat(64)]),
        false,
    )?;
    report(
        inputs(root)?.args(["--guest", "kernel", "--guest-sha256", &"0".repeat(64)]),
        false,
    )?;
    report(
        inputs(root)?.args(["--kernel-sha256", &"0".repeat(64)]),
        false,
    )?;
    report(inputs(root)?.arg("--unknown"), false)?;
    assert!(!root.join("new worker").exists());
    Ok(())
}

#[test]
fn never_follows_an_input_link_or_replaces_a_destination() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let out = root.join("new worker");
    let mut cmd = inputs(root)?;
    symlink("firecracker", root.join("guest"))?;
    let digest = format!("{:x}", Sha256::digest(b"firecracker"));
    report(
        cmd.args(["--guest", "guest", "--guest-sha256", &digest]),
        false,
    )?;
    fs::create_dir(&out)?;
    fs::write(out.join("keep"), "keep")?;
    report(&mut inputs(root)?, false)?;
    assert_eq!(fs::read_to_string(out.join("keep"))?, "keep");
    fs::rename(&out, root.join("old"))?;
    symlink("absent", &out)?;
    report(&mut inputs(root)?, false)?;
    assert_eq!(fs::read_link(out)?, Path::new("absent"));
    Ok(())
}

#[test]
fn fixed_root_requires_an_absolute_permanent_path() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let err = report(inputs(root)?.arg("--fixed-root"), false)?;
    assert!(err["error"].as_str().unwrap().contains("absolute"));
    let dst = root.canonicalize()?.join("new worker");
    let data = report(inputs_at(root, &dst)?.arg("--fixed-root"), true)?;
    assert_eq!(data["firecracker_commit"], "v1.18.0");
    assert_eq!(data["fixed_root"], true);
    assert_eq!(
        data["profile"].as_str().unwrap(),
        dst.join("bundle/profile.toml").to_str().unwrap()
    );
    assert!(!dst.exists());
    Ok(())
}

#[test]
fn ubuntu_runtime_is_opt_in_and_checked_without_starting_tools() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    assert_eq!(
        report(inputs(root)?.env("PATH", ""), true)?["ubuntu_bash"],
        false
    );
    report(
        inputs(root)?.args(["--ubuntu-bash", "--ubuntu-bash"]),
        false,
    )?;
    let ubuntu = cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && fs::read_to_string("/etc/os-release").is_ok_and(|s| s.lines().any(|l| l == "ID=ubuntu"));
    if ubuntu || !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let check = report(inputs(root)?.arg("--ubuntu-bash").env("PATH", ""), ubuntu)?;
        if ubuntu {
            assert_eq!(check["ubuntu_bash"], true);
        } else {
            assert!(
                check["error"]
                    .as_str()
                    .unwrap()
                    .contains("requires x86_64 Ubuntu")
            );
        }
    }
    assert_eq!(fs::read_dir(root)?.count(), 3);
    Ok(())
}
