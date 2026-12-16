//! Offline distribution of the same skill that ships in the repository.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

const SKILL: &str = include_str!("../skills/zipci/SKILL.md");
const HELP: &str = "zipci client skill [--install codex|claude|agents] [--dry-run] [--json]
Print the agent skill or install it for the current user. Existing edits are never replaced.
codex uses $CODEX_HOME/skills (default ~/.codex/skills), claude uses ~/.claude/skills
and agents uses ~/.agents/skills. Restart the agent to discover the new skill.";

fn metadata(p: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn install(target: &str, dry: bool) -> Result<Value> {
    let home = PathBuf::from(env::var_os("HOME").context("HOME is unset")?);
    ensure!(home.is_absolute(), "HOME must be absolute");
    let base = match target {
        "codex" => env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex")),
        "claude" => home.join(".claude"),
        "agents" => home.join(".agents"),
        _ => bail!("choose codex, claude or agents"),
    };
    ensure!(
        base.is_absolute(),
        "agent configuration directory must be absolute"
    );
    let mut path = base;
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    for part in ["", "skills", "zipci"] {
        if !part.is_empty() {
            path.push(part);
        }
        if !dry && metadata(&path)?.is_none() {
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        if let Some(m) = metadata(&path)? {
            ensure!(
                m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0,
                "agent directory must be a user-owned directory without group or public write access"
            );
        }
    }
    let file = path.join("SKILL.md");
    let exists = if let Some(m) = metadata(&file)? {
        ensure!(
            m.is_file()
                && m.uid() == uid
                && m.mode() & 0o022 == 0
                && m.len() == SKILL.len() as u64
                && fs::read(&file)? == SKILL.as_bytes(),
            "existing skill differs or is unsafe, review it before installing"
        );
        true
    } else {
        false
    };
    if !dry && !exists {
        let mut f = tempfile::NamedTempFile::new_in(&path)?;
        f.write_all(SKILL.as_bytes())?;
        f.persist_noclobber(&file)?;
    }
    Ok(
        json!({"ok":true,"agent":target,"file":file,"dry_run":dry,"created":!dry && !exists,"installed":exists||!dry}),
    )
}

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    let result = (|| -> Result<Value> {
        let mut args = args.iter().map(String::as_str);
        let (mut target, mut dry, mut seen) = (None, false, false);
        while let Some(flag) = args.next() {
            match flag {
                "--install" if target.is_none() => {
                    target = Some(args.next().context("--install needs an agent")?)
                }
                "--dry-run" if !dry => dry = true,
                "--json" if !seen => seen = true,
                "--help" | "-h" => return Ok(json!({"ok":true,"usage":HELP})),
                _ => bail!("unexpected or repeated option, see zipci client skill --help"),
            }
        }
        match target {
            Some(target) => install(target, dry),
            None if !dry => Ok(json!({"ok":true,"name":"zipci","content":SKILL})),
            None => bail!("--dry-run requires --install"),
        }
    })();
    match result {
        Ok(v) => {
            if structured {
                println!("{v}");
            } else if let Some(text) = v.get("usage").or_else(|| v.get("content")) {
                println!("{}", text.as_str().unwrap());
            } else {
                let action = if v["created"] == true {
                    "Installed"
                } else if v["installed"] == true {
                    "Already installed"
                } else {
                    "Would install"
                };
                println!("{action} {}", v["file"].as_str().unwrap());
                if v["created"] == true {
                    println!("Restart the agent and ask it to onboard your repository with ZipCI.");
                }
            }
            Ok(())
        }
        Err(e) => {
            if structured {
                println!("{}", json!({"ok":false,"error":format!("{e:#}")}));
            }
            Err(e)
        }
    }
}
