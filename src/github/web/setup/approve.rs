use super::{
    App, Code, Extension, Grant, Http, Json, PathBuf, State, TOKEN, Target, blocking, directory,
    token,
};
use crate::github::{Config, lock, private_meta, web::session};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
};

const CONFIG: &str = "repo.toml";

pub(in crate::github::web) fn discover(
    root: &Path,
    repos: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    let path = root.join("repositories");
    if !path.try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(&path)?;
    }
    ensure!(
        private_meta(&path)?.is_dir(),
        "invalid repository directory"
    );
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let alias = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid alias"))?;
        if alias.starts_with('.') {
            continue;
        }
        ensure!(
            crate::name_ok(&alias)
                && private_meta(&entry.path())?.is_dir()
                && repos.insert(alias, entry.path().join(CONFIG)).is_none(),
            "invalid or duplicate managed repository"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::github::web) struct Request {
    alias: String,
    repo: String,
    branch: String,
    digest: String,
    #[serde(default)]
    trusted_pr_authors: Vec<u64>,
    #[serde(default)]
    approvers: Vec<u64>,
    webhook_key: Option<String>,
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn install(
    root: &Path,
    alias: &str,
    target: &Target,
    secret: &str,
    pipeline: &str,
    profile: &Path,
    policy: &Request,
) -> Result<Config> {
    let m = profile.symlink_metadata()?;
    ensure!(
        profile.is_absolute() && m.is_file() && m.mode() & 0o022 == 0,
        "invalid onboarding profile"
    );
    let parent = root.join("repositories");
    let dest = parent.join(alias);
    let temp = tempfile::Builder::new()
        .prefix(".adding-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)?;
    let spec = json!({
        "repo":target.repo,"branch":target.branch,"listen":"127.0.0.1:0","https_fetch":true,"profile":profile,
        "trusted_pr_authors":policy.trusted_pr_authors,"approvers":policy.approvers,
        "state":dest.join("state"),"secret_file":dest.join("webhook.key"),
        "token_file":root.join(TOKEN),"pipeline":dest.join("pipeline.toml")
    });
    let config = toml::to_string(&spec)?;
    save(&temp.path().join(CONFIG), config.as_bytes())?;
    save(&temp.path().join("pipeline.toml"), pipeline.as_bytes())?;
    save(&temp.path().join("webhook.key"), secret.as_bytes())?;
    File::open(temp.path())?.sync_all()?;
    // One directory rename publishes all files together. No caller supplies a path.
    fs::rename(temp.path(), &dest)?;
    File::open(parent)?.sync_all()?;
    Config::load(&dest.join(CONFIG))
}

pub(in crate::github::web) async fn approve(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Json(req): Json<Request>,
) -> Http<Json<Value>> {
    let root = directory(&app, &user)?;
    if !crate::name_ok(&req.alias)
        || req
            .trusted_pr_authors
            .iter()
            .chain(&req.approvers)
            .any(|&id| id == 0 || id > i64::MAX as u64)
    {
        return Err(Code::BAD_REQUEST);
    }
    blocking(move || {
        let auth = token(&root.join(TOKEN)).map_err(|_| Code::CONFLICT)?;
        let alias = req.alias.clone();
        let target = Target {
            repo: req.repo.clone(),
            branch: req.branch.clone(),
        };
        let preview = target.preview(&auth)?;
        if preview.digest != req.digest {
            return Err(Code::CONFLICT);
        }
        let secret = match &req.webhook_key {
            Some(key)
                if key.len() == 64
                    && key.bytes().all(|b| b.is_ascii_hexdigit())
                    && *key != auth
                    && !app.tokens.contains_key(Sha256::digest(key).as_slice()) =>
            {
                key.clone()
            }
            Some(_) => return Err(Code::BAD_REQUEST),
            None => session::nonce()?,
        };
        let base = app.public_url.as_deref().unwrap_or("");
        let _guard = lock(&root.join("onboard.lock"), true).map_err(|_| Code::CONFLICT)?;
        let mut registry = app
            .registry
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        if registry
            .secrets
            .values()
            .any(|key| key == secret.as_bytes())
            || registry.repos.contains_key(&alias)
            || root
                .join("repositories")
                .join(&alias)
                .symlink_metadata()
                .is_ok()
            || registry
                .repos
                .values()
                .any(|r| r.repo == target.repo && r.branch == target.branch)
        {
            return Err(Code::CONFLICT);
        }
        let mut config = install(
            &root,
            &alias,
            &target,
            &secret,
            &preview.pipeline,
            &app.onboarding_profile,
            &req,
        )
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        let key = config
            .webhook_key()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        config.details_base = app.public_url.as_ref().map(|b| format!("{b}/runs/{alias}"));
        let repo = Arc::new(config);
        let owner = lock(&repo.state.join("serve.lock"), true).map_err(|_| Code::CONFLICT)?;
        registry
            .start(repo.clone(), owner)
            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
        registry.secrets.insert(alias.clone(), key);
        registry.repos.insert(alias.clone(), repo);
        let mut reply = json!({"alias":alias,"webhook":format!("{base}/github/{alias}")});
        if req.webhook_key.is_none() {
            reply["secret"] = json!(secret);
        }
        Ok(reply)
    })
    .await
}
