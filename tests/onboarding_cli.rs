//! Public onboarding commands run in private homes with a fake SSH transport.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tempfile::TempDir;

const SETUP: &[&str] = &["setup-client", "--host", "ci-test"];
const CONNECTION: &str = ".config/zipci/connections/default";

fn server() -> Value {
    json!({
        "ok": true, "version": env!("CARGO_PKG_VERSION"), "role": "server",
        "profile": {
            "id": "a".repeat(64), "fixed_root": false, "writable_root": false,
            "https_host": null
        }
    })
}

fn fixture() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    fs::create_dir(home.join("repo"))?;
    let mock = home.join("ssh");
    // Keep writable executable descriptors out of concurrent test forks.
    let script = r#"#!/bin/sh
printf '%s\n' "$@" >> "$HOME/ssh.log"
printf '%s\n' "$SERVER_REPLY"
exit "$SSH_STATUS"
"#;
    let status = Command::new("/bin/sh")
        .args(["-ec", r#"printf '%s' "$1" > "$2""#, "fixture", script])
        .arg(&mock)
        .status()?;
    ensure!(status.success());
    fs::set_permissions(mock, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn command(home: &Path, name: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(name);
    let path = env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(home.to_path_buf()).chain(env::split_paths(&path));
    cmd.current_dir(home.join("repo"))
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", env::join_paths(paths).unwrap())
        .env("SERVER_REPLY", server().to_string())
        .env("SSH_STATUS", "0");
    cmd
}

fn cli(home: &Path, args: &[&str]) -> Command {
    let bin = env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
    let mut cmd = command(home, bin);
    cmd.args(args);
    cmd
}

fn report(cmd: &mut Command, ok: bool) -> Result<Value> {
    let output = cmd.arg("--json").output()?;
    ensure!(output.status.success() == ok, "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["ok"], ok);
    if !ok {
        assert!(result["error"].is_string());
    }
    Ok(result)
}

fn git(home: &Path, args: &[&str]) -> Result<String> {
    let output = command(home, "git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()?;
    ensure!(output.status.success(), "{output:?}");
    Ok(String::from_utf8(output.stdout)?)
}

fn repository(home: &Path) -> Result<()> {
    git(home, &["init", "-q"])?;
    fs::write(home.join("repo/input"), "fixture")?;
    git(home, &["add", "input"])?;
    git(home, &["commit", "-qm", "seed"])?;
    Ok(())
}

#[test]
fn init_creates_a_checkable_untracked_pipeline() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    repository(home)?;
    let head = git(home, &["rev-parse", "HEAD"])?;
    let init = report(&mut cli(home, &["init"]), true)?;
    assert_eq!(init["file"], "zipci.toml");
    assert_eq!(init["next"], "zipci check --pipeline zipci.toml");
    assert_eq!(git(home, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(home, &["status", "--porcelain"])?, "?? zipci.toml\n");
    let out = report(&mut cli(home, &["check", "--pipeline", "zipci.toml"]), true)?;
    assert_eq!(out["commit"], head.trim());
    assert_eq!(out["jobs"], 2);
    assert!(!home.join("ssh.log").exists());
    Ok(())
}

#[test]
fn init_never_replaces_any_pipeline_or_follows_dangling_links() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    repository(home)?;
    for name in ["zipci.toml", "zipci.yml", "zipci.yaml"] {
        let file = home.join("repo").join(name);
        fs::write(&file, "keep")?;
        report(&mut cli(home, &["init"]), false)?;
        assert_eq!(fs::read_to_string(&file)?, "keep");
        fs::remove_file(&file)?;
        symlink(home.join("absent"), &file)?;
        report(&mut cli(home, &["init"]), false)?;
        assert!(file.is_symlink() && !home.join("absent").exists());
        fs::remove_file(file)?;
        assert!(git(home, &["status", "--porcelain"])?.is_empty());
    }
    Ok(())
}

#[test]
fn setup_verifies_the_server_and_pins_a_private_connection() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    let created = report(&mut cli(home, SETUP), true)?;
    assert_eq!(created["created"], true);
    assert_eq!(created["profile_id"], server()["profile"]["id"]);
    assert_eq!(created["connection"], "default");
    let call = fs::read_to_string(home.join("ssh.log"))?;
    assert!(call.contains("-oBatchMode=yes\n") && call.contains("-oStrictHostKeyChecking=yes\n"));
    assert!(call.ends_with(
        "--\nci-test\n/usr/bin/zipci\ndoctor\n--server\n--profile\n/srv/zipci/bundle/profile.toml\n--json\n"
    ), "{call}");
    let dir = home.join(CONNECTION);
    let meta = dir.symlink_metadata()?;
    assert!(meta.is_dir());
    assert_eq!(meta.uid(), home.metadata()?.uid());
    assert_eq!(meta.mode() & 0o777, 0o700);
    for file in ["workers.toml", "profile.toml"] {
        let metadata = dir.join(file).symlink_metadata()?;
        assert!(metadata.is_file());
        assert_eq!(metadata.mode() & 0o777, 0o600);
    }
    let read = || -> Result<_> {
        Ok((
            fs::read_to_string(dir.join("workers.toml"))?,
            fs::read_to_string(dir.join("profile.toml"))?,
        ))
    };
    let saved = read()?;
    let workers: toml::Value = toml::from_str(&saved.0)?;
    assert_eq!(workers["workers"][0]["host"].as_str(), Some("ci-test"));
    let profile: toml::Value = toml::from_str(&saved.1)?;
    assert_eq!(profile["id"].as_str().unwrap(), "a".repeat(64));
    assert_eq!(report(&mut cli(home, SETUP), true)?["created"], false);
    let mut changed = server();
    changed["profile"]["id"] = json!("b".repeat(64));
    report(
        cli(home, SETUP).env("SERVER_REPLY", changed.to_string()),
        false,
    )?;
    report(&mut cli(home, &["setup-client", "--host", "other"]), false)?;
    assert_eq!(read()?, saved);
    Ok(())
}

#[test]
fn list_connections_is_offline_and_isolates_invalid_pins() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    let list = || report(&mut cli(home, &["client", "connections"]), true);
    assert_eq!(list()?["connections"], json!({}));
    assert!(!home.join(".config").exists());
    report(&mut cli(home, SETUP), true)?;
    report(
        cli(home, SETUP).args(["--name", "lab", "--slots", "4"]),
        true,
    )?;
    let ssh = fs::read(home.join("ssh.log"))?;
    let root = home.join(".config/zipci/connections");
    symlink(root.join("lab"), root.join("redirect"))?;
    fs::write(
        home.join(CONNECTION).join("profile.toml"),
        "private-canary!",
    )?;
    let result = list()?;
    let items = &result["connections"];
    assert_eq!(
        items["lab"],
        json!({"valid":true,"host":"ci-test",
        "program":"/usr/bin/zipci","profile":"/srv/zipci/bundle/profile.toml",
        "profile_id":"a".repeat(64),"slots":4})
    );
    assert_eq!(items["redirect"]["valid"], false);
    assert_eq!(items["default"]["valid"], false);
    assert!(!result.to_string().contains("canary"));
    assert_eq!(fs::read(home.join("ssh.log"))?, ssh);
    Ok(())
}

#[test]
fn bad_setup_arguments_are_rejected_before_ssh() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    for host in ["local", "-F", "host;echo", "user@host"] {
        report(&mut cli(home, &["setup-client", "--host", host]), false)?;
    }
    for pair in [
        ["--name", "../other"],
        ["--program", "relative"],
        ["--profile", "/path/../file"],
        ["--slots", "0"],
        ["--slots", "65"],
        ["--host", "duplicate"],
    ] {
        report(cli(home, SETUP).args(pair), false)?;
    }
    assert!(!home.join("ssh.log").exists());
    assert!(!home.join(CONNECTION).exists());
    Ok(())
}

#[test]
fn failed_transport_or_bad_preflight_never_installs_a_connection() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    report(cli(home, SETUP).env("SSH_STATUS", "42"), false)?;
    for (field, value) in [
        ("ok", json!(false)),
        ("version", json!("incompatible")),
        ("role", json!("client")),
    ] {
        let mut reply = server();
        reply[field] = value;
        report(
            cli(home, SETUP).env("SERVER_REPLY", reply.to_string()),
            false,
        )?;
    }
    let mut invalid = server();
    invalid["profile"]["id"] = json!("invalid");
    for reply in [invalid.to_string(), "garbage".into()] {
        report(cli(home, SETUP).env("SERVER_REPLY", reply), false)?;
    }
    assert!(!home.join(CONNECTION).exists());
    Ok(())
}

#[test]
fn plan_uses_the_named_connection_offline_and_rejects_mixed_routing() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    repository(home)?;
    fs::write(
        home.join("repo/zipci.toml"),
        "[jobs.test]\ncommand='true'\ninputs=['input']\ncache=true\n",
    )?;
    git(home, &["add", "zipci.toml"])?;
    git(home, &["commit", "-qm", "pipeline"])?;
    let mut fixed = server();
    fixed["profile"]["fixed_root"] = json!(true);
    let program = "/opt/bin/zipci";
    let profile = "/srv/build/profile.toml";
    report(
        cli(home, SETUP)
            .args([
                "--name",
                "lab",
                "--slots",
                "3",
                "--program",
                program,
                "--profile",
                profile,
            ])
            .env("SERVER_REPLY", fixed.to_string()),
        true,
    )?;
    let dir = home.join(".config/zipci/connections/lab");
    let workers: toml::Value = toml::from_str(&fs::read_to_string(dir.join("workers.toml"))?)?;
    let worker = &workers["workers"][0];
    assert_eq!(worker["slots"].as_integer(), Some(3));
    assert_eq!(worker["program"].as_str(), Some(program));
    assert_eq!(worker["profile"].as_str(), Some(profile));
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(dir.join("profile.toml"))?)?;
    assert_eq!(manifest["fixed_root"].as_bool(), Some(true));
    fs::remove_file(home.join("ssh.log"))?;
    let plan = || cli(home, &["plan", "--connection", "lab", "--json"]);
    let out = plan().output()?;
    ensure!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["jobs"]["test"]["status"], "miss");
    for (flag, name) in [("--workers", "workers.toml"), ("--profile", "profile.toml")] {
        assert!(
            !plan()
                .arg(flag)
                .arg(dir.join(name))
                .output()?
                .status
                .success()
        );
    }
    assert!(!dir.join("state").exists());
    // An exact hit through the client namespace must not need a connection.
    let obj = home
        .join("repo/state/objects")
        .join(result["jobs"]["test"]["key"].as_str().unwrap());
    fs::create_dir_all(obj.join("outputs"))?;
    fs::write(
        obj.join("digest"),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    )?;
    let run = cli(
        home,
        &[
            "client",
            "run",
            "--connection",
            "lab",
            "--json",
            "--state",
            "state",
        ],
    )
    .output()?;
    ensure!(run.status.success(), "{run:?}");
    let status: Value = serde_json::from_slice(&run.stdout)?;
    assert_eq!(status["passed"], true);
    assert_eq!(status["executed"], 0);
    let file = dir.join("workers.toml");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    assert!(!plan().output()?.status.success());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    fs::rename(&file, home.join("inventory"))?;
    symlink(home.join("inventory"), &file)?;
    assert!(!plan().output()?.status.success());
    assert!(!home.join("ssh.log").exists());
    Ok(())
}

#[test]
fn command_help_and_preflight_are_scoped_to_the_requested_role() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    for role in ["client", "server"] {
        let help = cli(home, &[role, "--help"]).output()?;
        ensure!(help.status.success(), "{help:?}");
        let text = String::from_utf8(help.stdout)?;
        assert!(text.contains(&format!("zipci {role} setup")));
        assert!(!text.contains("setup-server"));
        let doctor = cli(home, &[role, "doctor", "--help", "--json"]).output()?;
        ensure!(doctor.status.success(), "{doctor:?}");
        let value: Value = serde_json::from_slice(&doctor.stdout)?;
        assert_eq!(value["role"], role);
    }
    for args in [
        ["client", "guest"],
        ["server", "init"],
        ["client", "worker"],
    ] {
        assert!(!cli(home, &args).output()?.status.success());
    }
    assert!(!home.join("ssh.log").exists());
    Ok(())
}

#[test]
fn client_commands_share_the_legacy_pipeline_and_keep_json_next_steps_usable() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    repository(home)?;
    let init = report(&mut cli(home, &["client", "init"]), true)?;
    assert_eq!(init["next"], "zipci client check --pipeline zipci.toml");
    let setup = report(
        &mut cli(home, &["client", "setup", "--host", "ci-test"]),
        true,
    )?;
    assert_eq!(setup["next"], "zipci client plan --connection default");
    assert_eq!(
        report(&mut cli(home, SETUP), true)?["next"],
        "zipci plan --connection default"
    );
    git(home, &["add", "zipci.toml"])?;
    git(home, &["commit", "-qm", "pipeline"])?;
    fs::write(
        home.join("repo/ci.yml"),
        "jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
    )?;
    fs::remove_file(home.join("ssh.log"))?;
    for args in [
        &["check", "--json"][..],
        &["graph"],
        &["plan", "--connection", "default", "--json"],
        &["diff", "--base", "HEAD~1"],
        &["import", "ci.yml"],
    ] {
        let old = cli(home, args).output()?;
        let new = cli(home, &["client"]).args(args).output()?;
        ensure!(
            old.status.success() && new.status.success(),
            "{old:?} {new:?}"
        );
        assert_eq!(old.stdout, new.stdout);
    }
    assert!(!home.join("ssh.log").exists());
    Ok(())
}

#[test]
fn server_setup_dry_run_needs_no_privileges_or_host_tools() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    let preview = report(
        cli(home, &["server", "setup", "--dry-run"]).env("PATH", ""),
        true,
    )?;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["role"], "server");
    assert_eq!(preview["profile"], "/srv/zipci/bundle/profile.toml");
    assert_eq!(
        preview["dashboard_config"],
        "/srv/zipci/dashboard/server.toml"
    );
    assert_eq!(preview["client_config"], "/srv/zipci/dashboard/client.toml");
    assert_eq!(
        preview["owner_token_file"],
        "/srv/zipci/dashboard/owner.token"
    );
    assert!(!preview["steps"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_dir(home.join("repo"))?.count(), 0);
    assert!(!home.join(".config").exists());
    assert!(!home.join("ssh.log").exists());
    Ok(())
}

#[test]
fn github_controls_route_only_validated_arguments_over_enrolled_ssh() -> Result<()> {
    let tmp = fixture()?;
    let home = tmp.path();
    let invoke = |action: &str, options: &[&str], reply: Value, ok: bool| {
        report(
            cli(home, &["client", "github", action])
                .args(options)
                .env("SERVER_REPLY", reply.to_string()),
            ok,
        )
    };
    let args = ["--connection", "default", "--config", "/private/ci.toml"];
    let success = json!({"ok":true,"runs":[]});
    invoke("list", &args, success.clone(), false)?;
    assert!(!home.join("ssh.log").exists());
    report(&mut cli(home, SETUP), true)?;
    let path = home.join("ssh.log");
    let before = fs::read(&path)?;
    for (action, opts) in [
        ("list", vec!["--config", "/private/ci.toml"]),
        ("serve", args.to_vec()),
        ("connect", args.to_vec()),
        (
            "list",
            vec!["--connection", "default", "--config", "/ci;false"],
        ),
        (
            "rerun",
            [args.as_slice(), &["--id", "1", "--target", "a;false"]].concat(),
        ),
        ("cancel", [args.as_slice(), &["--id", "1;false"]].concat()),
    ] {
        invoke(action, &opts, success.clone(), false)?;
    }
    assert_eq!(before, fs::read(&path)?);
    let check =
        json!({"ok":true,"profile":"/srv/zipci/bundle/profile.toml","profile_id":"a".repeat(64)});
    assert_eq!(
        invoke("check", &args, check, true)?["matches_connection"],
        true
    );
    assert_eq!(invoke("list", &args, success.clone(), true)?, success);
    for action in ["show", "cancel", "logs"] {
        let options = [args.as_slice(), &["--id", "2"]].concat();
        invoke(action, &options, success.clone(), true)?;
        assert!(fs::read_to_string(&path)?.ends_with(&format!(
            "server\ngithub\n{action}\n--config\n/private/ci.toml\n--json\n--id\n2\n"
        )));
    }
    let retry = [args.as_slice(), &["--id", "1", "--target", "unit__case"]].concat();
    let error = json!({"ok":false,"error":"unknown run ID"});
    assert_eq!(invoke("rerun", &retry, error.clone(), false)?, error);
    let calls = fs::read_to_string(&path)?;
    assert_eq!(calls.matches("\nrerun\n").count(), 1);
    assert!(calls.ends_with("--\nci-test\n/usr/bin/zipci\nserver\ngithub\nrerun\n--config\n/private/ci.toml\n--json\n--id\n1\n--target\nunit__case\n"));
    Ok(())
}
