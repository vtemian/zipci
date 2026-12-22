use super::{api::Api, routes, tunnel_id};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

const HELP: &str = "zipci server cloudflare setup --config VIEWER.toml --account ID --zone ID
  --api-token-file FILE --tunnel UUID --dry-run [--public-app HOST=IP:PORT ...]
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
    ensure!(dry, HELP);
    let routes = routes(
        Path::new(&flags.remove("--config").context(HELP)?),
        apps,
        flags.remove("--access-team"),
        flags.remove("--access-aud"),
    )?;
    let id = flags.remove("--tunnel").context(HELP)?.to_ascii_lowercase();
    ensure!(tunnel_id(&id), "expected a Tunnel UUID");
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

    let tunnel = format!("accounts/{}/cfd_tunnel/{id}", api.account);
    let meta = api.get(&tunnel)?;
    ensure!(
        meta["id"] == id && meta["deleted_at"].is_null() && meta["config_src"] == "cloudflare",
        "expected a live remotely managed tunnel"
    );
    let path = format!("{tunnel}/configurations");
    let before = api.get(&path)?;
    let config = &before["config"];
    let next = routes.merge(config)?;
    let mut dns = vec![];
    for host in routes.hosts() {
        if missing_dns(&api, host, &id)? {
            dns.push(host)
        }
    }
    if json {
        println!(
            "{}",
            json!({"ok":true,"dry_run":dry,"tunnel_id":id,
            "update_ingress":next!=*config,"create_dns":dns,"viewer":routes.base})
        );
    } else {
        println!(
            "Dry run for {id}\nUpdate ingress: {}\nCreate DNS: {}",
            next != *config,
            dns.join(", ")
        );
    }
    Ok(())
}
