//! Explicit client enrollment. A repository can never choose an SSH endpoint.
use crate::{name_ok, remote, vm::Profile, workers::Pool};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
};

pub const DEFAULT_PROFILE: &str = "/srv/zipci/bundle/profile.toml";
const CLIENT: &str = "zipci setup-client --host SSH_ALIAS [--name default] [--slots 2]
    [--program /usr/bin/zipci] [--profile /srv/zipci/bundle/profile.toml] [--json]
Use a known SSH host with a dedicated non-root account. Verifies the worker
and saves its snapshot identity. No repository files are sent.";
const INIT: &str =
    "zipci init [--json]\nWrite a starter zipci.toml in this directory without committing it.";
pub(crate) const PIPELINES: [&str; 3] = ["zipci.toml", "zipci.yml", "zipci.yaml"];
pub(crate) const EXAMPLE: &str = r#"# Smoke test for the minimal guest. Add your own commands and inputs.
[jobs.build]
command = 'printf "ready\n" > "$ZIPCI_OUT/status"'
inputs = []
cache = true

[jobs.verify]
command = 'test "$(cat "$ZIPCI_DEPS/build/status")" = ready'
inputs = []
needs = ["build"]
cache = true
"#;

pub(crate) fn publish(body: &str) -> Result<()> {
    for name in PIPELINES {
        ensure!(
            matches!(fs::symlink_metadata(name), Err(e) if e.kind()==io::ErrorKind::NotFound),
            "refusing to replace {name}"
        );
    }
    let mut f = tempfile::NamedTempFile::new_in(".")?;
    f.write_all(body.as_bytes())?;
    f.persist_noclobber("zipci.toml")?;
    Ok(())
}

fn init(prefix: &str) -> Result<Value> {
    crate::Pipeline::parse(EXAMPLE)?;
    publish(EXAMPLE)?;
    Ok(
        json!({"ok":true,"file":"zipci.toml","next":format!("{prefix} check --pipeline zipci.toml")}),
    )
}

fn protected(p: &Path, directory: bool) -> Result<()> {
    let m = p
        .symlink_metadata()
        .context("missing client connection, run zipci client setup --host SSH_ALIAS")?;
    // SAFETY: geteuid has no arguments.
    ensure!(
        (if directory {
            m.is_dir()
        } else {
            m.is_file() && m.len() <= 1024 * 1024
        }) && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0,
        "expected private, user-owned connection files and directories"
    );
    Ok(())
}

fn connections_dir(create: bool) -> Result<Option<PathBuf>> {
    let mut root = PathBuf::from(env::var_os("HOME").context("HOME is unset")?);
    ensure!(root.is_absolute(), "HOME must be absolute");
    root.push(".config");
    if create {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
    }
    for part in ["zipci", "connections"] {
        root.push(part);
        if matches!(root.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            if !create {
                return Ok(None);
            }
            fs::DirBuilder::new().mode(0o700).create(&root)?;
        }
        protected(&root, true)?;
    }
    Ok(Some(root))
}

fn connection(name: &str, create: bool) -> Result<PathBuf> {
    ensure!(name_ok(name), "invalid connection name");
    Ok(connections_dir(create)?
        .context("missing client connection, run zipci client setup --host SSH_ALIAS")?
        .join(name))
}

pub(crate) fn saved(name: &str) -> Result<(Pool, Profile)> {
    let dir = connection(name, false)?;
    protected(&dir, true)?;
    let inventory = dir.join("workers.toml");
    let profile = dir.join("profile.toml");
    protected(&inventory, false)?;
    protected(&profile, false)?;
    let pool = Pool::load(&inventory)?;
    pool.single(name)?;
    Ok((pool, Profile::load(&profile)?))
}

fn connections() -> Result<Value> {
    let mut entries = BTreeMap::new();
    if let Some(dir) = connections_dir(false)? {
        for entry in fs::read_dir(dir)? {
            let Some(name) = entry?.file_name().into_string().ok().filter(|n| name_ok(n)) else {
                continue;
            };
            // An unsafe or damaged pin should neither hide healthy connections
            // nor expose parser excerpts from private files.
            let item = match saved(&name) {
                Ok((pool, profile)) => {
                    let worker = pool.single(&name)?.bind(None, &profile.id);
                    json!({"valid":true,"host":worker.host,"program":worker.program,
                        "profile":worker.profile,"profile_id":profile.id,"slots":pool.limit()})
                }
                Err(_) => {
                    json!({"valid":false,"error":"Check connection ownership, permissions and pinned files."})
                }
            };
            entries.insert(name, item);
        }
    }
    Ok(json!({"ok":true,"connections":entries}))
}

pub fn select(cfg: &mut BTreeMap<String, String>, repo: &Path) -> Result<()> {
    let Some(name) = cfg.get("--connection") else {
        return Ok(());
    };
    ensure!(
        !cfg.contains_key("--profile") && !cfg.contains_key("--workers"),
        "--connection replaces --profile and --workers"
    );
    let dir = connection(name, false)?;
    protected(&dir, true)?;
    for (flag, file) in [("--profile", "profile.toml"), ("--workers", "workers.toml")] {
        let path = dir.join(file);
        protected(&path, false)?;
        cfg.insert(
            flag.into(),
            path.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF8 connection path"))?,
        );
    }
    // A name denotes one trust boundary. Keep checkouts separate underneath it.
    let key = Sha256::digest(repo.as_os_str().as_bytes());
    cfg.entry("--state".into()).or_insert_with(|| {
        dir.join("state")
            .join(format!("{key:x}"))
            .to_string_lossy()
            .into_owned()
    });
    Ok(())
}

#[derive(Deserialize)]
struct Identity {
    id: String,
    fixed_root: bool,
    writable_root: bool,
    https_host: Option<String>,
}

pub(crate) fn setup(options: BTreeMap<&str, &str>, prefix: &str) -> Result<Value> {
    let name = options.get("--name").copied().unwrap_or("default");
    let host = options.get("--host").copied().context(CLIENT)?;
    let program = options
        .get("--program")
        .copied()
        .unwrap_or("/usr/bin/zipci");
    let path = options.get("--profile").copied().unwrap_or(DEFAULT_PROFILE);
    let slots: usize = options.get("--slots").copied().unwrap_or("2").parse()?;
    ensure!((1..=64).contains(&slots), "expected 1–64 slots");
    ensure!(
        host != "local" && name_ok(name),
        "use a valid connection name and remote SSH alias"
    );
    remote::validate(host, program, path, None)?;
    let mut child = remote::ssh_command(host, program)
        .args(["doctor", "--server", "--profile", path, "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting SSH")?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(65537)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > 65536 {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    ensure!(
        bytes.len() <= 65536,
        "worker preflight response is too large"
    );
    let reply: Value = serde_json::from_slice(&bytes)
        .context("expected worker JSON, check SSH access and the installed ZipCI path")?;
    ensure!(
        status.success() && reply["ok"] == true && reply["role"] == "server",
        "worker checks failed, run zipci server doctor --profile FILE on the worker"
    );
    ensure!(
        reply["version"] == env!("CARGO_PKG_VERSION"),
        "install the same ZipCI version on both sides"
    );
    let profile: Identity = serde_json::from_value(reply["profile"].clone())
        .context("missing verified worker identity")?;
    if let Some(expected) = options.get("--expected-id") {
        ensure!(
            profile.id == *expected,
            "environment identity changed during setup"
        );
    }
    let dir = connection(name, true)?;
    let temp = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(dir.parent().unwrap())?;
    let inventory = toml::to_string(
        &json!({"workers":[{"name":name,"host":host,"program":program,"profile":path,"slots":slots}]}),
    )?;
    let mut manifest = json!({"id":profile.id,"fixed_root":profile.fixed_root,"writable_root":profile.writable_root,"firecracker":"binary","rootfs":"rootfs","snapshot":"state","memory":"memory"});
    if let Some(h) = profile.https_host {
        manifest["https_host"] = h.into();
    }
    let files = [
        ("workers.toml", inventory),
        ("profile.toml", toml::to_string(&manifest)?),
    ];
    for (file, body) in &files {
        use std::os::unix::fs::OpenOptionsExt;
        fs::File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(temp.path().join(file))?
            .write_all(body.as_bytes())?;
    }
    Pool::load(&temp.path().join("workers.toml"))?;
    Profile::load(&temp.path().join("profile.toml"))?;
    let created = matches!(dir.symlink_metadata(),Err(e) if e.kind()==io::ErrorKind::NotFound);
    if created {
        fs::rename(temp.path(), &dir)?;
        let _ = temp.keep();
    } else {
        protected(&dir, true)?;
        for (file, body) in &files {
            protected(&dir.join(file), false)?;
            ensure!(
                fs::read_to_string(dir.join(file))? == *body,
                "connection changed, review the worker and choose another --name"
            );
        }
    }
    Ok(
        json!({"ok":true,"connection":name,"created":created,"profile_id":profile.id,"next":format!("{prefix} plan --connection {name}")}),
    )
}

pub fn run(action: &str, args: impl Iterator<Item = String>, namespaced: bool) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    // Older agents may consume the literal next command in the JSON reply.
    let legacy = structured && !namespaced;
    let prefix = if legacy { "zipci" } else { "zipci client" };
    let help = match (legacy, action) {
        (_, "connections") => "zipci client connections [--json]\nList saved workers and pinned snapshots locally without SSH or a checkout.".to_owned(),
        (true, "init") => INIT.to_owned(),
        (true, _) => CLIENT.to_owned(),
        (false, "init") => INIT.replacen("zipci init", "zipci client init", 1),
        (false, _) => CLIENT.replacen("zipci setup-client", "zipci client setup", 1),
    };
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        if structured {
            println!("{}", json!({"ok":true,"usage":help}));
        } else {
            println!("{help}");
        }
        return Ok(());
    }
    let result = (|| -> Result<Value> {
        let mut words = args.iter().map(String::as_str);
        let mut opts = BTreeMap::new();
        let mut seen = false;
        while let Some(k) = words.next() {
            if k == "--json" && !seen {
                seen = true;
                continue;
            }
            if matches!(action, "init" | "connections")
                || !matches!(
                    k,
                    "--name" | "--slots" | "--host" | "--program" | "--profile"
                )
            {
                bail!("unexpected option {k}");
            }
            let v = words
                .next()
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
                .with_context(|| format!("{k} needs a value"))?;
            ensure!(opts.insert(k, v).is_none(), "duplicate option {k}");
        }
        match action {
            "connections" => connections(),
            "init" => init(prefix),
            _ => setup(opts, prefix),
        }
    })();
    match result {
        Ok(v) => {
            if structured {
                println!("{v}");
            } else if action == "connections" {
                for (name, entry) in v["connections"].as_object().unwrap() {
                    if let Some(host) = entry["host"].as_str() {
                        println!(
                            "{name}\t{host}\t{} slots\t{}",
                            entry["slots"],
                            entry["profile_id"].as_str().unwrap()
                        );
                    } else {
                        println!("{name}\tinvalid");
                    }
                }
            } else {
                if action == "init" {
                    println!("Created zipci.toml. Review it and commit it when ready.");
                } else {
                    println!("Verified worker and saved connection {}", v["connection"]);
                }
                println!("Next, run {}", v["next"].as_str().unwrap());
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
