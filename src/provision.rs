//! One command to install and verify the standard worker on a dedicated host.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{env, os::unix::process::CommandExt, process::Command};

const SCRIPT: &str = include_str!("../scripts/provision.py");
const HELP: &str = "zipci server setup [--json] [--dry-run]
Prepare this x86-64 Ubuntu KVM worker for trusted jobs. Uses sudo when needed.
Installs missing host tools, grants KVM access to the invoking user (zipci
when run directly as root), downloads pinned snapshot inputs and verifies a
sealed snapshot. Creates private service and client settings and an owner token without
starting a service. SSH access remains under your control. Repeats preserve
existing files. --dry-run prints the plan without changing the host.";

fn setup(args: &[String], structured: bool) -> Result<Value> {
    let mut dry = false;
    let mut seen = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" if !dry => dry = true,
            "--json" if !seen => seen = true,
            _ => bail!("unexpected server setup option {arg}"),
        }
    }
    if dry {
        return Ok(json!({"ok":true,"dry_run":true,"role":"server",
            "profile":"/srv/zipci/bundle/profile.toml",
            "dashboard_config":"/srv/zipci/dashboard/server.toml",
            "client_config":"/srv/zipci/dashboard/client.toml",
            "owner_token_file":"/srv/zipci/dashboard/owner.token",
            "platform":"x86_64 Linux with KVM", "firecracker":"v1.18.0",
            "steps":["check KVM","install missing host tools","grant worker KVM access",
                     "download and verify pinned inputs","build and seal a snapshot with Ubuntu Bash","verify worker",
                     "initialize private service and client files as the worker"]}));
    }
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "server setup requires x86-64 Linux with KVM"
    );
    let exe = env::current_exe()?;
    // SAFETY: geteuid has no arguments.
    if unsafe { libc::geteuid() } != 0 {
        ensure!(
            exe == std::path::Path::new("/usr/bin/zipci"),
            "use the Ubuntu package at /usr/bin/zipci for automatic sudo"
        );
        let mut sudo = Command::new("/usr/bin/sudo");
        if structured {
            sudo.arg("-n");
        }
        sudo.arg("--")
            .arg(&exe)
            .args(["server", "setup"])
            .args(args);
        if structured {
            let proc = sudo
                .stderr(std::process::Stdio::inherit())
                .output()
                .context("starting sudo")?;
            let reply: Value = serde_json::from_slice(&proc.stdout)
                .context("server setup requires noninteractive sudo or a root session")?;
            ensure!(
                proc.status.success() && reply["ok"] == true,
                "{}",
                reply["error"].as_str().unwrap_or("privileged setup failed")
            );
            return Ok(reply);
        }
        let error = sudo.exec();
        return Err(error).context("could not run sudo");
    }
    let mut process = Command::new("/usr/bin/python3");
    process
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .current_dir("/");
    if let Some(uid) = env::var_os("SUDO_UID") {
        process.env("SUDO_UID", uid);
    }
    let output = process
        .args(["-I", "-c", SCRIPT])
        .arg(exe)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("starting the Ubuntu setup helper (Python 3.10+)")?;
    let result: Value = serde_json::from_slice(&output.stdout)
        .context("server setup failed before returning a report")?;
    ensure!(
        output.status.success() && result["ok"] == true,
        "{}",
        result["error"]
            .as_str()
            .unwrap_or("worker provisioning failed")
    );
    Ok(result)
}

pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        if structured {
            println!("{}", json!({"ok":true,"usage":HELP}));
        } else {
            println!("{HELP}");
        }
        return Ok(());
    }
    let report = setup(&args, structured).inspect_err(|e| {
        if structured {
            println!(
                "{}",
                json!({"ok":false,"role":"server","error":format!("{e:#}")})
            );
        }
    })?;
    if structured {
        println!("{report}");
    } else if report["dry_run"] == true {
        println!("{HELP}");
    } else {
        println!(
            "Worker ready for trusted jobs as {}. Snapshot {}",
            report["user"].as_str().unwrap(),
            report["profile_id"].as_str().unwrap()
        );
        println!(
            "To run the service as the worker, use zipci server start --config {}",
            report["dashboard_config"].as_str().unwrap()
        );
        println!(
            "The owner token file is {}",
            report["owner_token_file"].as_str().unwrap()
        );
        if let Some(client) = report["client_config"].as_str() {
            println!(
                "From another worker shell, use zipci service status --config {client} --json"
            );
        }
        println!(
            "On the client, use an SSH alias for this account and run zipci client onboard --host ALIAS --verify"
        );
    }
    Ok(())
}
