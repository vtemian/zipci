//! Create only service-owned files. A repeat never changes a trust decision.
use super::*;
use std::collections::BTreeMap;

const USAGE: &str =
    "zipci server github init --config /absolute/FILE --repo OWNER/REPO --branch BRANCH
    --token-file /private/STATUS_TOKEN [--secret-file /private/EXISTING_KEY]
    [--listen 127.0.0.1:8080] [--state DIR] [--profile FILE] [--pipeline FILE]
    [--jobs N] [--approver USER_ID]... [--dry-run] [--json]
Run as the service user. Defaults to FILE.state and a new random FILE.key.
Use an administrator-controlled directory outside the repository. No network calls.
Preview validates settings only. Apply also checks the worker profile and private files.";

fn create(path: &Path, contents: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
    tmp.write_all(contents)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .context("cannot publish private file without replacing existing data")?;
    Ok(())
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut flags = BTreeMap::new();
    let mut approvers = vec![];
    while let Some(k) = args.next() {
        let v = match k.as_str() {
            "--dry-run" | "--json" | "--help" | "-h" => String::new(),
            "--config" | "--repo" | "--branch" | "--listen" | "--state" | "--profile"
            | "--pipeline" | "--token-file" | "--secret-file" | "--jobs" | "--approver" => args
                .next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .context(USAGE)?,
            _ => bail!("{USAGE}"),
        };
        if k == "--approver" {
            approvers.push(v.parse()?);
        } else {
            ensure!(flags.insert(k, v).is_none(), "duplicate option");
        }
    }
    let structured = flags.contains_key("--json");
    if flags.contains_key("--help") || flags.contains_key("-h") {
        if structured {
            println!("{}", json!({"ok":true,"usage":USAGE}));
        } else {
            println!("{USAGE}");
        }
        return Ok(());
    }
    let dry = flags.contains_key("--dry-run");
    let file = flags.remove("--config").context(USAGE)?;
    let path = Path::new(&file);
    ensure!(path.is_absolute(), "use an absolute --config path");
    let generate = !flags.contains_key("--secret-file");
    let cfg = Config {
        details_base: None,
        record_only: false,
        https_fetch: false,
        execution: Default::default(),
        installation_token: Default::default(),
        installation_id: None,
        app_private_key_file: None,
        checks_app_id: None,
        retention_attempts: None,
        trusted_pr_authors: vec![],
        repo: flags.remove("--repo").context(USAGE)?,
        branch: flags.remove("--branch").context(USAGE)?,
        token_file: Some(flags.remove("--token-file").context(USAGE)?.into()),
        secret_file: Some(
            flags
                .remove("--secret-file")
                .unwrap_or_else(|| format!("{file}.key"))
                .into(),
        ),
        state: flags
            .remove("--state")
            .unwrap_or_else(|| format!("{file}.state"))
            .into(),
        listen: flags
            .remove("--listen")
            .unwrap_or_else(|| "127.0.0.1:8080".into()),
        profile: flags.remove("--profile").map(Into::into),
        pipeline: flags.remove("--pipeline").map(Into::into),
        jobs: flags.remove("--jobs").map(|v| v.parse()).transpose()?,
        approvers,
    };
    cfg.validate()?;
    let key = cfg.secret_file.as_deref().context("missing webhook key")?;
    ensure!(
        cfg.state != key && cfg.state != path,
        "use a dedicated state directory"
    );
    let serialized = toml::to_string(&cfg)?;
    let exists = path.try_exists()?;
    if exists {
        ensure!(
            toml::to_string(&Config::read(path)?)? == serialized,
            "existing config differs, review it or use a new path"
        );
    }
    let mut result = if dry {
        cfg.settings()
    } else {
        token(cfg.token_file.as_deref().context("missing token")?)
            .context("check the private status token file")?;
        let report = cfg.policy_report()?;
        if !exists && generate {
            let mut random = [0; 32];
            File::open("/dev/urandom")?.read_exact(&mut random)?;
            create(key, format!("{:x}", Sha256::digest(random)).as_bytes()).context(
                "cannot create webhook key, use --secret-file for an existing reviewed secret",
            )?;
        }
        cfg.webhook_key()?;
        if !exists {
            create(path, serialized.as_bytes())?;
        }
        report
    };
    result["config"] = json!(path);
    result["dry_run"] = dry.into();
    result["created"] = (!dry && !exists).into();
    result["secret_file"] = json!(cfg.secret_file);
    if structured {
        println!("{result}");
    } else {
        let verb = if dry {
            "Previewed"
        } else if exists {
            "Verified"
        } else {
            "Created"
        };
        println!(
            "{verb} {} for {} ({})",
            path.display(),
            cfg.repo,
            cfg.branch
        );
    }
    Ok(())
}
