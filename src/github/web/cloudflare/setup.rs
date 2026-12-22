use super::{api::Api, routes, tunnel_id};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

const HELP: &str = "zipci server cloudflare setup --config VIEWER.toml --account ID --zone ID
  --api-token-file FILE --tunnel NAME_OR_UUID [--dry-run] [--public-app HOST=IP:PORT ...]
  [--access-team SLUG --access-aud AUD] [--json]";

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
    while let Some(k) = args.next() {
        match k.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--dry-run" if !dry => dry = true,
            "--json" if !json => json = true,
            "--public-app" => apps.push(args.next().context(HELP)?),
            "--config" | "--account" | "--zone" | "--api-token-file" | "--tunnel"
            | "--access-team" | "--access-aud" => {
                ensure!(flags.insert(k, args.next().context(HELP)?).is_none(), HELP);
            }
            _ => anyhow::bail!(HELP),
        }
    }
    let routes = routes(
        Path::new(&flags.remove("--config").context(HELP)?),
        apps,
        flags.remove("--access-team"),
        flags.remove("--access-aud"),
    )?;
    let selector = flags.remove("--tunnel").context(HELP)?;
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

    let id = find_tunnel(&api, &selector)?.context("no live tunnel with that name")?;
    let path = format!("accounts/{}/cfd_tunnel/{id}/configurations", api.account);
    let before = snapshot(&api, &path)?;
    let config = &before["config"];
    let next = routes.merge(config)?;
    let mut dns = vec![];
    for host in routes.hosts() {
        if missing_dns(&api, host, &id)? {
            dns.push(host)
        }
    }
    if !dry {
        publish(&api, &path, &before, &next)?;
        publish_dns(&api, &dns, &id)?;
    }
    if json {
        println!(
            "{}",
            json!({"ok":true,"dry_run":dry,"tunnel_id":id,
            "update_ingress":next!=*config,"create_dns":dns,"viewer":routes.base})
        );
    } else {
        println!(
            "{} for {id}\nUpdate ingress: {}\nCreate DNS: {}\nViewer: {}",
            if dry {
                "Dry run"
            } else {
                "Verified configuration"
            },
            next != *config,
            dns.join(", "),
            routes.base
        );
    }
    Ok(())
}

fn find_tunnel(api: &Api, selector: &str) -> Result<Option<String>> {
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
        meta["deleted_at"].is_null() && meta["config_src"] == "cloudflare",
        "expected a live remotely managed tunnel"
    );
    let id = meta["id"]
        .as_str()
        .filter(|s| tunnel_id(s))
        .context("invalid Cloudflare tunnel ID")?;
    Ok(Some(id.into()))
}

fn snapshot(api: &Api, path: &str) -> Result<Value> {
    let mut state = api.get(path)?;
    ensure!(state["version"].is_u64(), "missing tunnel config version");
    let config = state["config"]
        .as_object_mut()
        .context("missing remote config")?;
    // Private network routes are managed separately by Cloudflare. Do not
    // echo read-only fields back to the configuration endpoint.
    config.remove("warp-routing");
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
    let latest = snapshot(api, path)?;
    ensure!(
        latest["version"] == before["version"] && latest["config"] == before["config"],
        "tunnel changed during setup, rerun with --dry-run"
    );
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
