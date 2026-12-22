//! Offline plans and account-aware onboarding for Cloudflare Tunnel.
mod access;
mod api;
mod local;
mod setup;
use super::{Settings, hook};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeSet, net::SocketAddr, path::Path, process::Command};

const HELP: &str = "zipci server cloudflare setup --help
zipci server cloudflare plan --config VIEWER.toml [--tunnel UUID]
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
        Some("setup") => return setup::run(args),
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

    let routes = routes(Path::new(&file.context(HELP)?), apps, team, aud)?;
    let base = &routes.base;
    let mut config = routes.merge(&json!({"ingress":[{"service":"http_status:404"}]}))?;
    let mut dns = vec![];
    if let Some(id) = tunnel {
        ensure!(tunnel_id(&id), "expected a Tunnel UUID");
        let id = id.to_ascii_lowercase();
        if json {
            for name in routes.hosts().collect::<BTreeSet<_>>() {
                dns.push(json!({"type":"CNAME","name":name,"proxied":true,
                    "content":format!("{id}.cfargotunnel.com")}));
            }
        } else {
            config["tunnel"] = json!(id);
            config["credentials-file"] = json!(format!("/etc/cloudflared/{id}.json"));
        }
    }
    if validate {
        validate_ingress(&config)?;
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

fn validate_ingress(config: &Value) -> Result<()> {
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
    Ok(())
}

struct Routes {
    base: String,
    ingress: Vec<Value>,
}

fn routes(
    file: &Path,
    apps: Vec<String>,
    team: Option<String>,
    aud: Option<String>,
) -> Result<Routes> {
    let viewer = Settings::read(file)?;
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
    Ok(Routes { base, ingress })
}

fn overlaps(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    pattern == host
        || pattern == "*"
        || pattern
            .strip_prefix("*.")
            .is_some_and(|suffix| host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.')))
}

impl Routes {
    fn hosts(&self) -> impl Iterator<Item = &str> {
        self.ingress.iter().map(|r| r["hostname"].as_str().unwrap())
    }

    // cloudflared uses the first match. Never move a rule, take over an
    // existing wildcard/path, or replace a customer's catch-all service.
    fn merge(&self, current: &Value) -> Result<Value> {
        let mut next = current.clone();
        let rules = next
            .get_mut("ingress")
            .and_then(Value::as_array_mut)
            .context("missing tunnel ingress")?;
        for (i, rule) in rules.iter().enumerate() {
            ensure!(
                rule["service"].as_str().is_some_and(|s| !s.is_empty()),
                "invalid ingress service"
            );
            for key in ["path", "hostname"] {
                ensure!(
                    rule[key].is_null() || rule[key].is_string(),
                    "invalid ingress matcher"
                );
            }
            let catchall = matches!(rule["hostname"].as_str(), None | Some("" | "*"))
                && matches!(rule["path"].as_str(), None | Some(""));
            ensure!(
                catchall == (i + 1 == rules.len()),
                "expected one final catch-all rule"
            );
        }
        let fallback = rules.pop().context("missing tunnel catch-all")?;
        for (host, desired) in self.hosts().zip(&self.ingress) {
            let mut found = false;
            for old in rules.iter_mut() {
                let pattern = old["hostname"].as_str().unwrap_or_default();
                if !pattern.is_empty() && !overlaps(pattern, host) {
                    continue;
                }
                ensure!(
                    !found
                        && pattern.eq_ignore_ascii_case(host)
                        && old["path"].as_str().unwrap_or_default().is_empty()
                        && old["service"] == desired["service"],
                    "existing ingress conflicts with {host}"
                );
                found = true;
                if let Some(access) = desired.pointer("/originRequest/access") {
                    let before = &old["originRequest"]["access"];
                    ensure!(
                        before.is_null() || before == access,
                        "conflicting Access settings for {host}"
                    );
                    ensure!(
                        old["originRequest"].is_null() || old["originRequest"].is_object(),
                        "invalid origin settings for {host}"
                    );
                    old["originRequest"]["access"] = access.clone();
                }
            }
            if !found {
                rules.push(desired.clone());
            }
        }
        rules.push(fallback);
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn viewer() -> Routes {
        Routes {
            base: "https://ci.example.org".into(),
            ingress: vec![json!({"hostname":"ci.example.org","service":"http://127.0.0.1:8080"})],
        }
    }

    #[test]
    fn keeps_shared_configuration_and_does_not_weaken_access() -> Result<()> {
        let mut viewer = viewer();
        let config = json!({"originRequest":{"connectTimeout":15},"warp-routing":{"enabled":true},
            "ingress":[{"hostname":"app.example.org","path":"^/v1","service":"http://app"},
            {"service":"http_status:403"}]});
        let mut first = viewer.merge(&config)?;
        assert_eq!(first["ingress"][0], config["ingress"][0]);
        assert_eq!(first["ingress"][2], config["ingress"][1]);
        assert_eq!(first["originRequest"], config["originRequest"]);
        assert_eq!(first["warp-routing"], config["warp-routing"]);
        first["ingress"][1]["originRequest"] = json!({"httpHostHeader":"custom"});
        viewer.ingress[0]["originRequest"] = json!({"access":{"required":true,"teamName":"x"}});
        let secured = viewer.merge(&first)?;
        assert_eq!(
            secured["ingress"][1]["originRequest"]["httpHostHeader"],
            "custom"
        );
        assert_eq!(viewer.merge(&secured)?, secured);
        assert_eq!(
            Routes {
                base: String::new(),
                ingress: vec![first["ingress"][1].clone()]
            }
            .merge(&secured)?,
            secured
        );
        viewer.ingress[0]["originRequest"]["access"]["teamName"] = json!("y");
        assert!(viewer.merge(&secured).is_err());
        Ok(())
    }

    #[test]
    fn shared_routes_fail_closed_on_overlap() {
        for conflict in [
            json!({"hostname":"CI.example.org","service":"http://other"}),
            json!({"hostname":"*.example.org","service":"http://shared"}),
            json!({"path":"^/secret","service":"http://private"}),
            json!({"hostname":"ci.example.org","path":"/","service":"http://127.0.0.1:8080"}),
            json!({"service":"http_status:404"}),
        ] {
            assert!(
                viewer()
                    .merge(&json!({"ingress":[conflict,{"service":"http_status:404"}]}))
                    .is_err()
            );
        }
        for bad in [
            json!({}),
            json!({"ingress":[]}),
            json!({"ingress":[{"hostname":"x","service":"http://x"}]}),
        ] {
            assert!(viewer().merge(&bad).is_err());
        }
    }
}
