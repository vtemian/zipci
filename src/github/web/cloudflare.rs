//! Plan a Tunnel configuration without reading the referenced credential files.
use super::{Settings, hook};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeSet, net::SocketAddr, path::Path, process::Command};

const HELP: &str = "zipci server cloudflare plan --config VIEWER.toml [--tunnel UUID]
  [--access-team SLUG --access-aud AUD] [--public-app HOST=IP:PORT ...] [--validate] [--json]

Print cloudflared YAML or a JSON plan for a remotely managed tunnel.
Access validation applies only to the viewer. Each --public-app adds a public loopback origin.
--validate checks ingress with cloudflared. No DNS, tunnel or Access policy changes are made.";

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn route(host: &str, addr: &str, names: &mut BTreeSet<String>) -> Result<(Value, SocketAddr)> {
    ensure!(
        host.len() <= 253
            && host.contains('.')
            && host.split('.').all(label)
            && host
                .rsplit('.')
                .next()
                .unwrap()
                .bytes()
                .any(|c| c.is_ascii_lowercase())
            && names.insert(host.to_owned()),
        "expected a unique lowercase DNS hostname"
    );
    let addr = hook::loopback(addr)
        .map_err(|_| anyhow::anyhow!("origin for {host} must be a loopback IP:port"))?;
    ensure!(
        addr.port() != 0 && !matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0),
        "use a fixed loopback port without a zone ID"
    );
    Ok((
        json!({"hostname":host, "service":format!("http://{addr}")}),
        addr,
    ))
}

fn tunnel_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    match args.next().as_deref() {
        Some("-h" | "--help") | None => {
            println!("{HELP}");
            return Ok(());
        }
        Some("plan") => (),
        _ => anyhow::bail!(HELP),
    }
    let (mut file, mut tunnel, mut team, mut aud) = (None, None, None, None);
    let (mut apps, mut json, mut validate) = (vec![], false, false);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--config" if file.is_none() => file = Some(args.next().context(HELP)?),
            "--tunnel" if tunnel.is_none() => tunnel = Some(args.next().context(HELP)?),
            "--access-team" if team.is_none() => team = Some(args.next().context(HELP)?),
            "--access-aud" if aud.is_none() => aud = Some(args.next().context(HELP)?),
            "--public-app" => apps.push(args.next().context(HELP)?),
            "--validate" if !validate => validate = true,
            "--json" if !json => json = true,
            _ => anyhow::bail!(HELP),
        }
    }

    let viewer = Settings::read(Path::new(&file.context(HELP)?))?;
    viewer.check_viewer()?;
    let base = viewer.public_url.context("viewer requires public_url")?;
    let host = base
        .strip_prefix("https://")
        .context("use an HTTPS public_url")?;
    let mut names = BTreeSet::new();
    let (mut rule, listener) = route(host, &viewer.listen, &mut names)?;
    match (team, aud) {
        (Some(team), Some(aud)) => {
            ensure!(label(&team), "use the Access team slug without the domain");
            ensure!(
                aud.len() == 64 && aud.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected the 64-digit Access application AUD in hex"
            );
            rule["originRequest"] = json!({"access":{
                "required": true, "teamName": team, "audTag":[aud]
            }});
        }
        (None, None) => (),
        _ => anyhow::bail!("supply both --access-team and --access-aud"),
    }
    let mut ingress = vec![rule];
    for app in apps {
        let (host, addr) = app.split_once('=').context("expected HOST=IP:PORT")?;
        let (rule, origin) = route(host, addr, &mut names).context("invalid --public-app")?;
        ensure!(
            origin != listener,
            "cannot publish the viewer as a public app"
        );
        ingress.push(rule);
    }
    ingress.push(json!({"service":"http_status:404"}));
    let mut config = json!({"ingress":ingress});
    let mut dns = vec![];
    if let Some(id) = tunnel {
        ensure!(tunnel_id(&id), "expected a Tunnel UUID");
        let id = id.to_ascii_lowercase();
        if json {
            for name in names {
                dns.push(json!({"type":"CNAME","name":name,"proxied":true,
                    "content":format!("{id}.cfargotunnel.com")}));
            }
        } else {
            config["tunnel"] = json!(id);
            config["credentials-file"] = json!(format!("/etc/cloudflared/{id}.json"));
        }
    }
    if validate {
        let result = Command::new("cloudflared")
            .args(["tunnel", "ingress", "validate", "--json"])
            .arg(config.to_string())
            .output()
            .context("running cloudflared ingress validation")?;
        if !result.status.success() {
            let reason = if result.stderr.is_empty() {
                &result.stdout
            } else {
                &result.stderr
            };
            anyhow::bail!(
                "cloudflared rejected the ingress rules ({}): {}",
                result.status,
                String::from_utf8_lossy(reason).trim()
            );
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok":true, "config":config, "dns":dns, "oauth_callback": format!("{base}/auth/github/callback")
            }))?
        );
    } else {
        print!("{}", serde_yaml_ng::to_string(&config)?);
    }
    Ok(())
}
