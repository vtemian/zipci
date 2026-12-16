//! Public skill distribution must work offline in a private home.
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn invoke(home: &Path, args: &[&str], ok: bool) -> Result<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_zipci"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .current_dir(home)
        .args(["client", "skill"])
        .args(args)
        .arg("--json")
        .output()?;
    ensure!(out.status.success() == ok, "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(v["ok"], ok);
    Ok(v)
}

#[test]
fn print_preview_install_repeat_and_preserve_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let contents = include_str!("../skills/zipci/SKILL.md");
    assert_eq!(invoke(home, &[], true)?["content"], contents);
    assert_eq!(
        invoke(home, &["--install", "codex", "--dry-run"], true)?["installed"],
        false
    );
    assert_eq!(fs::read_dir(home)?.count(), 0);
    for name in ["codex", "claude", "agents"] {
        let args = ["--install", name];
        let first = invoke(home, &args, true)?;
        assert_eq!(first["created"], true);
        let path = home.join(format!(".{name}/skills/zipci/SKILL.md"));
        assert_eq!(fs::read_to_string(&path)?, contents);
        assert_eq!(invoke(home, &args, true)?["created"], false);
        fs::write(&path, "local edits")?;
        invoke(home, &args, false)?;
        assert_eq!(fs::read_to_string(&path)?, "local edits");
    }
    Ok(())
}

#[test]
fn installation_rejects_redirects_and_unknown_agents() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let other = home.join("other");
    fs::create_dir(&other)?;
    symlink(&other, home.join(".codex"))?;
    invoke(home, &["--install", "codex"], false)?;
    invoke(home, &["--install", "../other"], false)?;
    assert_eq!(fs::read_dir(other)?.count(), 0);
    Ok(())
}
