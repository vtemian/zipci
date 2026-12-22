//! Manage the shared service without a browser session.
use super::{Client, print_json, read};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::path::PathBuf;

pub(super) const HELP: &str = "zipci service repos
zipci service status
zipci service connect --github-token-file FILE
zipci service discover [--page N]
zipci service preview --repository OWNER/REPO --branch BRANCH
zipci service approve --repository OWNER/REPO --branch BRANCH --alias NAME --digest SHA256
    [--approver ID]... [--trusted-pr-author ID]... [--webhook-key-file FILE]
All accept [--config FILE] [--json] and return JSON. Default ~/.config/zipci/client.toml
contains server (HTTPS or loopback HTTP) and token_file (private service credential).
Review the preview before approving. The webhook key stays on the server.";

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let action = args.next().context(HELP)?;
    if matches!(action.as_str(), "-h" | "--help") {
        println!("{HELP}");
        return Ok(());
    }
    let target = matches!(action.as_str(), "preview" | "approve");
    let approve = action == "approve";
    let (mut config, mut token, mut page) = (None, None, None);
    let (mut authors, mut approvers, mut key) = (Vec::new(), Vec::new(), None);
    let (mut repo, mut branch, mut alias, mut digest) = (None, None, None, None);
    while let Some(flag) = args.next() {
        let mut next = || {
            args.next()
                .filter(|v| !v.starts_with('-') && !v.is_empty())
                .with_context(|| format!("{flag} requires a value"))
        };
        match flag.as_str() {
            "--help" | "-h" => return print_json(&json!({"usage":HELP})),
            "--json" => (),
            "--config" if config.is_none() => config = Some(PathBuf::from(next()?)),
            "--github-token-file" if action == "connect" && token.is_none() => {
                token = Some(PathBuf::from(next()?))
            }
            "--page" if action == "discover" && page.is_none() => {
                page = Some(next()?.parse::<u32>()?)
            }
            "--repository" if target && repo.is_none() => repo = Some(next()?),
            "--branch" if target && branch.is_none() => branch = Some(next()?),
            "--trusted-pr-author" if approve => authors.push(next()?.parse::<u64>()?),
            "--approver" if approve => approvers.push(next()?.parse::<u64>()?),
            "--webhook-key-file" if approve && key.is_none() => key = Some(PathBuf::from(next()?)),
            "--alias" if approve && alias.is_none() => alias = Some(next()?),
            "--digest" if approve && digest.is_none() => digest = Some(next()?),
            _ => bail!("{HELP}"),
        }
    }
    let client = Client::load(config)?;
    let result = match action.as_str() {
        "repos" => client.api("repos", None)?,
        "status" => {
            let status = client.api("setup", None)?;
            json!({"connected":status["connected"],"public_url":status["public_url"]})
        }
        "connect" => {
            let path = token.context("--github-token-file required")?;
            let auth = read(&path, true).context("reading GitHub token")?;
            let auth = auth.trim_end_matches(['\r', '\n']);
            ensure!(
                !auth.is_empty() && auth.bytes().all(|b| b.is_ascii_graphic()),
                "invalid GitHub token"
            );
            let reply = client.api("setup", Some(&json!({"token":auth})))?;
            ensure!(
                reply["connected"] == true,
                "missing connection confirmation"
            );
            json!({"connected":true})
        }
        "discover" => {
            let page = page.unwrap_or(1);
            ensure!(page > 0, "page must be positive");
            client.api(&format!("setup/repos?page={page}"), None)?
        }
        "preview" | "approve" => {
            let repo = repo.context("--repository required")?;
            let branch = branch.context("--branch required")?;
            let mut body = json!({"repo":repo,"branch":branch});
            if approve {
                let name = alias.context("--alias required")?;
                ensure!(crate::name_ok(&name), "invalid repository alias");
                let hash = digest.context("--digest required")?;
                ensure!(
                    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid digest"
                );
                body["alias"] = json!(name);
                body["digest"] = json!(hash.to_ascii_lowercase());
                if !authors.is_empty() {
                    body["trusted_pr_authors"] = json!(authors);
                }
                if !approvers.is_empty() {
                    body["approvers"] = json!(approvers);
                }
                if let Some(path) = key {
                    let text = read(&path, true).context("reading webhook key")?;
                    let key = text.trim_end_matches(['\r', '\n']);
                    ensure!(
                        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                        "expected 64 hex digits for webhook key"
                    );
                    body["webhook_key"] = json!(key);
                }
                let reply = client.api("setup/approve", Some(&body))?;
                ensure!(
                    reply["alias"] == name && reply["webhook"].is_string(),
                    "missing approval confirmation"
                );
                // The web API also returns a webhook secret. Never print it.
                json!({"alias":name,"webhook":reply["webhook"]})
            } else {
                client.api("setup/preview", Some(&body))?
            }
        }
        _ => bail!("{HELP}"),
    };
    print_json(&result)
}
