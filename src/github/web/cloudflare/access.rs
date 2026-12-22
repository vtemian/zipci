//! Access resources are additive. Never edit or detach a shared policy.
use super::{api::Api, label, tunnel_id};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn id(resource: &Value) -> Result<&str> {
    resource["id"]
        .as_str()
        .filter(|s| tunnel_id(s))
        .context("invalid Access resource ID")
}

fn targets(app: &Value) -> Vec<&str> {
    let mut names = vec![];
    if let Some(domain) = app["domain"].as_str() {
        names.push(domain)
    }
    for item in app["self_hosted_domains"].as_array().into_iter().flatten() {
        if let Some(domain) = item.as_str() {
            names.push(domain)
        }
    }
    for item in app["destinations"].as_array().into_iter().flatten() {
        if let Some(uri) = item["uri"].as_str() {
            names.push(uri)
        }
    }
    names
        .into_iter()
        .map(|name| {
            let value = name.split_once("://").map_or(name, |(_, rest)| rest);
            value.strip_suffix('/').unwrap_or(value)
        })
        .collect()
}

// Access allows one wildcard per label, including partial labels. Paths
// count too because the viewer needs the whole host, including OAuth.
fn covers(uri: &str, host: &str) -> bool {
    let pattern = uri
        .split(['/', ':'])
        .next()
        .unwrap()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    pattern.split('.').count() == host.split('.').count()
        && pattern
            .split('.')
            .zip(host.split('.'))
            .all(|(label, value)| match label.split_once('*') {
                None => label == value,
                Some((start, end)) => value.strip_prefix(start).is_some_and(|s| s.ends_with(end)),
            })
}

fn matches_policy(policy: &Value, grants: &[Value]) -> bool {
    let includes = policy["include"].as_array();
    policy["decision"] == "allow"
        && policy["reusable"] != false
        && includes.is_some_and(|values| {
            values.len() == grants.len() && grants.iter().all(|v| values.contains(v))
        })
        && ["require", "exclude"]
            .iter()
            .all(|k| policy[k].is_null() || policy[k] == json!([]))
}

fn verify_app(api: &Api, base: &str, app: &Value, host: &str, policy: &str) -> Result<String> {
    ensure!(
        app["type"] == "self_hosted"
            && targets(app).contains(&host)
            && app["destinations"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|d| d["overrides"].is_null() || d["overrides"] == json!([])),
        "unexpected Access application"
    );
    let linked = api.list(&format!("{base}/apps/{}/policies", id(app)?))?;
    ensure!(
        linked.len() == 1 && linked[0]["id"] == policy,
        "Access application policy mismatch"
    );
    let aud = app["aud"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("missing Access application audience")?;
    Ok(aud.into())
}

pub(super) fn configure(
    api: &Api,
    host: &str,
    emails: BTreeSet<String>,
    rule: &mut Value,
    dry: bool,
) -> Result<bool> {
    let base = format!("accounts/{}/access", api.account);
    let name = format!("ZipCI {host}");
    let grants: Vec<_> = emails
        .iter()
        .map(|email| json!({"email":{"email":email}}))
        .collect();
    let org = api.get(&format!("{base}/organizations"))?;
    let team = org["auth_domain"]
        .as_str()
        .and_then(|s| s.strip_suffix(".cloudflareaccess.com"))
        .filter(|s| label(s))
        .context("set up a Cloudflare Zero Trust organization first")?;
    let mut existing = None;
    for app in api.list(&format!("{base}/apps"))? {
        let targets = targets(&app);
        if app["name"] == name || targets.iter().any(|d| covers(d, host)) {
            ensure!(
                existing.is_none()
                    && app["name"] == name
                    && targets.contains(&host)
                    && targets.iter().all(|s| *s == host)
                    && app["type"] == "self_hosted",
                "existing Access application overlaps {host}, supply its team and AUD instead"
            );
            existing = Some(app);
        }
    }
    let path = format!("{base}/policies");
    let mut matches = api.list(&path)?.into_iter().filter(|p| p["name"] == name);
    let policy = matches.next();
    ensure!(matches.next().is_none(), "ambiguous Access policy name");
    if let Some(p) = &policy {
        ensure!(
            matches_policy(p, &grants),
            "existing Access policy differs, leaving it untouched"
        );
        id(p)?;
    }
    let prior = &rule["originRequest"]["access"];
    let creating = existing.is_none();
    let aud = if let Some(app) = existing {
        let policy = policy.context("missing reusable Access policy for the existing viewer")?;
        verify_app(api, &base, &app, host, id(&policy)?)?
    } else {
        ensure!(prior.is_null(), "existing ingress already requires Access");
        if dry {
            return Ok(true);
        }
        let policy = match policy {
            Some(p) => p,
            None => api.write(
                "POST",
                &path,
                &json!({"name":name,"decision":"allow","include":grants}),
            )?,
        };
        ensure!(
            matches_policy(&policy, &grants),
            "unexpected Access policy response"
        );
        let p = id(&policy)?;
        let app = api.write(
            "POST",
            &format!("{base}/apps"),
            &json!({
                "name":name,"domain":host,"type":"self_hosted","session_duration":"8h",
                "destinations":[{"type":"public","uri":host}],
                "policies":[{"id":p,"precedence":1}]
            }),
        )?;
        verify_app(api, &base, &app, host, p)?
    };
    let access = json!({"required":true,"teamName":team,"audTag":[aud]});
    ensure!(
        prior.is_null() || *prior == access,
        "ingress uses a different Access application"
    );
    rule["originRequest"]["access"] = access;
    Ok(creating)
}
