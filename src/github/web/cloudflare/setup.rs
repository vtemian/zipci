use super::{api::Api, routes, tunnel_id};
use crate::github::command;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, os::unix::process::CommandExt, path::Path};

const HELP: &str = "zipci server cloudflare setup --config VIEWER.toml --account ID --zone ID
  --api-token-file FILE (--tunnel NAME_OR_UUID | --create NAME) [--dry-run]
  [--public-app HOST=IP:PORT ...] [--access-email EMAIL ... | --access-team SLUG --access-aud AUD]
  [--local-config CLOUDFLARED.yml [--confirm-reloaded]] [--json] [--run]

--create reuses an exact name if present. --run starts cloudflared in the foreground.
Omit --run for a connector already running on the viewer host.";

fn missing_dns(api: &Api, host: &str, id: &str) -> Result<bool> {
    let records = api.list(&format!("zones/{}/dns_records?name={host}", api.zone))?;
    if records.is_empty() {
        return Ok(true);
    }
    let r = &records[0];
    ensure!(
        records.len() == 1
            && r["name"] == host
            && r["type"] == "CNAME"
            && r["content"] == format!("{id}.cfargotunnel.com")
            && r["proxied"] == true,
        "conflicting DNS for {host}, leaving existing records untouched"
    );
    Ok(false)
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let (mut flags, mut apps, mut dry, mut json) = (BTreeMap::new(), vec![], false, false);
    let mut run_connector = false;
    let mut reloaded = false;
    let mut emails = std::collections::BTreeSet::new();
    while let Some(k) = args.next() {
        match k.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--dry-run" if !dry => dry = true,
            "--run" if !run_connector => run_connector = true,
            "--confirm-reloaded" if !reloaded => reloaded = true,
            "--access-email" => {
                let email = args.next().context(HELP)?.to_ascii_lowercase();
                ensure!(
                    email
                        .split_once('@')
                        .is_some_and(|(user, domain)| !user.is_empty()
                            && user
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
                            && domain.contains('.')
                            && domain.split('.').all(super::label)),
                    "expected an email address"
                );
                emails.insert(email);
            }
            "--json" if !json => json = true,
            "--public-app" => apps.push(args.next().context(HELP)?),
            "--config" | "--account" | "--zone" | "--api-token-file" | "--tunnel" | "--create"
            | "--access-team" | "--access-aud" | "--local-config" => {
                ensure!(flags.insert(k, args.next().context(HELP)?).is_none(), HELP);
            }
            _ => anyhow::bail!(HELP),
        }
    }
    ensure!(
        emails.is_empty()
            || !(flags.contains_key("--access-team") || flags.contains_key("--access-aud")),
        "choose either email grants or an existing Access audience"
    );
    let routes = routes(
        Path::new(&flags.remove("--config").context(HELP)?),
        apps,
        flags.remove("--access-team"),
        flags.remove("--access-aud"),
    )?;
    let (selector, create) = match (flags.remove("--tunnel"), flags.remove("--create")) {
        (Some(t), None) => (t, false),
        (None, Some(name)) if !tunnel_id(&name) => (name, true),
        _ => anyhow::bail!(HELP),
    };
    if run_connector && !dry {
        ensure!(
            command("cloudflared")
                .arg("--version")
                .output()
                .context("--run requires cloudflared")?
                .status
                .success(),
            "cloudflared check failed"
        );
    }
    let api = Api::new(
        flags.remove("--account").context(HELP)?,
        flags.remove("--zone").context(HELP)?,
        Path::new(&flags.remove("--api-token-file").context(HELP)?),
    )?;
    let zone = api.get(&format!("zones/{}", api.zone))?;
    let suffix = zone["name"]
        .as_str()
        .context("missing Cloudflare zone name")?;
    ensure!(
        zone["account"]["id"] == api.account
            && zone["id"] == api.zone
            && routes
                .hosts()
                .all(|h| h == suffix || h.ends_with(&format!(".{suffix}"))),
        "hostname or account does not match the Cloudflare zone"
    );

    let file = flags.remove("--local-config");
    ensure!(
        !create || file.is_none(),
        "--local-config requires --tunnel"
    );
    let mut id = find_tunnel(&api, &selector, file.is_some())?;
    let creating = id.is_none();
    ensure!(create || !creating, "no live tunnel with that name");
    let collection = format!("accounts/{}/cfd_tunnel", api.account);
    let local = file
        .map(|f| super::local::Local::read(Path::new(&f), id.as_deref().unwrap()))
        .transpose()?;
    let before = if let Some(l) = &local {
        json!({"config":l.config})
    } else if let Some(id) = &id {
        snapshot(&api, &format!("{collection}/{id}/configurations"))?
    } else {
        json!({"config":empty_config()})
    };
    let config = &before["config"];
    let mut next = routes.merge(config)?;
    ensure!(
        !reloaded || (local.is_some() && next == *config),
        "--confirm-reloaded requires an unchanged local config"
    );
    let mut dns = vec![];
    for host in routes.hosts() {
        if missing_dns(&api, host, id.as_deref().unwrap_or_default())? {
            dns.push(host)
        }
    }
    // Older connectors may still send every unrecognized host to another
    // service. Saving YAML alone does not mean all replicas have reloaded.
    let mut pending = vec![];
    if let Some(l) = &local {
        let fallback = config["ingress"].as_array().unwrap().last().unwrap();
        if !reloaded
            && !fallback["service"]
                .as_str()
                .unwrap()
                .starts_with("http_status:")
        {
            pending = std::mem::take(&mut dns);
        }
        if !emails.is_empty() && !dry {
            l.save(&next, true)?;
        }
    }
    let mut create_access = false;
    if !emails.is_empty() {
        let host = routes.hosts().next().unwrap();
        if local.is_some() {
            ensure!(
                !config["ingress"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["hostname"]
                        .as_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(host))
                        && r["originRequest"]["access"].is_null()),
                "refusing to alter an existing local route"
            );
        }
        let rule = next["ingress"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| {
                r["hostname"]
                    .as_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case(host))
            })
            .context("missing viewer rule")?;
        ensure!(
            rule["originRequest"].is_null() || rule["originRequest"].is_object(),
            "invalid viewer origin settings"
        );
        create_access = super::access::configure(&api, host, emails, rule, dry)?;
    }
    let backup = if let Some(l) = &local {
        l.save(&next, dry)?
    } else {
        None
    };
    if let Some(saved) = &backup {
        eprintln!(
            "Saved the previous cloudflared config at {}",
            saved.display()
        );
    }
    if !dry {
        if creating {
            let created = api.write(
                "POST",
                &collection,
                &json!({"config_src":"cloudflare","name":selector}),
            )?;
            id = Some(
                created["id"]
                    .as_str()
                    .filter(|s| tunnel_id(s))
                    .context("invalid ID returned for the new tunnel")?
                    .to_owned(),
            );
        }
        let current = id.as_deref().context("missing tunnel ID")?;
        let path = format!("{collection}/{current}/configurations");
        if local.is_none() {
            publish(&api, &path, &before, &next)?;
        }
        publish_dns(&api, &dns, current)?;
    }
    if json {
        println!(
            "{}",
            json!({"ok":true,"dry_run":dry,"tunnel_id":id,"create_tunnel":creating,
            "backup":backup, "create_access":create_access, "update_ingress":create_access || next!=*config,
            "create_dns":dns,"pending_dns":pending,"viewer":routes.base})
        );
    } else {
        println!(
            "{} for {}\nCreate tunnel: {}\nCreate Access app: {}\nUpdate ingress: {}\nCreate DNS: {}\nViewer: {}",
            if dry {
                "Dry run"
            } else if !pending.is_empty() {
                "Staged local configuration"
            } else {
                "Verified configuration"
            },
            id.as_deref().unwrap_or(&selector),
            creating,
            create_access,
            create_access || next != *config,
            dns.join(", "),
            routes.base
        );
    }
    if !pending.is_empty() {
        eprintln!(
            "DNS deferred for {}. After every local connector reloads the updated config, rerun with --confirm-reloaded.",
            pending.join(", ")
        );
    }
    if run_connector && !dry {
        if let Some(l) = local {
            return Err(command("cloudflared")
                .args(["tunnel", "--config"])
                .arg(l.path)
                .arg("run")
                .exec())
            .context("starting the local cloudflared connector");
        }
        let id = id.context("missing connector tunnel")?;
        let token = api.get(&format!("{collection}/{id}/token"))?;
        let token = token
            .as_str()
            .filter(|t| !t.is_empty())
            .context("missing connector token")?;
        // exec replaces setup and drops the API token. The narrowly scoped
        // connector credential never appears in argv, stdout or a file.
        return Err(command("cloudflared")
            .args(["tunnel", "run"])
            .env("TUNNEL_TOKEN", token)
            .exec())
        .context("starting cloudflared");
    }
    if backup.is_some() && !json {
        println!("Restart each connector using this local config to load the routes.");
    }
    if creating && !dry && !json {
        println!("Start a connector on this host, or repeat setup with --run.");
    }
    Ok(())
}

fn find_tunnel(api: &Api, selector: &str, local: bool) -> Result<Option<String>> {
    let path = format!("accounts/{}/cfd_tunnel", api.account);
    let meta = if tunnel_id(selector) {
        let id = selector.to_ascii_lowercase();
        let data = api.get(&format!("{path}/{id}"))?;
        ensure!(data["id"] == id, "unexpected tunnel ID");
        data
    } else {
        ensure!(
            !selector.trim().is_empty() && selector.len() <= 255,
            "invalid tunnel name"
        );
        let name = form_urlencoded::byte_serialize(selector.as_bytes()).collect::<String>();
        let mut matches = api
            .list(&format!("{path}?name={name}&is_deleted=false"))?
            .into_iter()
            .filter(|t| t["name"] == selector && t["deleted_at"].is_null());
        let Some(meta) = matches.next() else {
            return Ok(None);
        };
        ensure!(
            matches.next().is_none(),
            "ambiguous tunnel name, use the UUID"
        );
        meta
    };
    ensure!(
        meta["deleted_at"].is_null()
            && meta["config_src"] == if local { "local" } else { "cloudflare" },
        "tunnel management mismatch, use --local-config only for locally managed tunnels"
    );
    let id = meta["id"]
        .as_str()
        .filter(|s| tunnel_id(s))
        .context("invalid Cloudflare tunnel ID")?;
    Ok(Some(id.into()))
}

fn empty_config() -> Value {
    json!({"ingress":[{"service":"http_status:404"}]})
}

fn snapshot(api: &Api, path: &str) -> Result<Value> {
    let mut state = api.get(path)?;
    ensure!(state["version"].is_u64(), "missing tunnel config version");
    // A private-only tunnel can have an explicit null config. A missing field
    // is still an error. Preserve the version for the pre-write check.
    if state.get("config") == Some(&Value::Null) {
        state["config"] = json!({});
    }
    let config = state["config"]
        .as_object_mut()
        .context("missing remote config")?;
    // Private network routes are managed separately by Cloudflare. Do not
    // echo read-only fields back to the configuration endpoint.
    config.remove("warp-routing");
    // A reset leaves only warp-routing. Check before normalizing origin settings
    // so an originRequest without an ingress list still fails validation.
    if config.is_empty() {
        state["config"] = empty_config();
        return Ok(state);
    }
    ensure!(
        config
            .keys()
            .all(|k| matches!(k.as_str(), "ingress" | "originRequest")),
        "unknown tunnel options, refusing to replace the configuration"
    );
    // Cloudflare can supply an empty originRequest object when omitted.
    if config.get("originRequest").is_some_and(|v| v == &json!({})) {
        config.remove("originRequest");
    }
    if let Some(rules) = config.get_mut("ingress").and_then(Value::as_array_mut) {
        for rule in rules {
            if rule["originRequest"] == json!({}) {
                rule.as_object_mut().unwrap().remove("originRequest");
            }
        }
    }
    Ok(state)
}

fn publish(api: &Api, path: &str, before: &Value, next: &Value) -> Result<()> {
    // The configuration API replaces all rules and offers no atomic
    // compare-and-swap. Minimize the race and never roll back over a peer.
    if before.get("version").is_some() {
        let latest = snapshot(api, path)?;
        ensure!(
            latest["version"] == before["version"] && latest["config"] == before["config"],
            "tunnel changed during setup, rerun with --dry-run"
        );
    }
    if before["config"] != *next {
        api.write("PUT", path, &json!({"config":next}))?;
        ensure!(
            snapshot(api, path)?["config"] == *next,
            "tunnel verification failed, check the routes before publishing DNS"
        );
    }
    Ok(())
}

fn publish_dns(api: &Api, dns: &[&str], id: &str) -> Result<()> {
    let path = format!("zones/{}/dns_records", api.zone);
    for host in dns {
        if missing_dns(api, host, id)? {
            let record = json!({"name":host,"type":"CNAME","content":format!("{id}.cfargotunnel.com"),
                "proxied":true,"ttl":1});
            api.write("POST", &path, &record)
                .with_context(|| format!("publishing DNS for {host}"))?;
            ensure!(
                !missing_dns(api, host, id)?,
                "could not verify DNS for {host}"
            );
        }
    }
    Ok(())
}
