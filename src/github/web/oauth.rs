//! GitHub sign-in with PKCE. Identity grants are keyed by immutable user ID.
use super::{App, Code, Grant, Http, Query, State, session};
use crate::github::{command, token};
use anyhow::{Context, Result, ensure};
use axum::{
    http::{HeaderMap, header},
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    client_id: String,
    secret_file: PathBuf,
    users: Vec<User>,
}
impl Settings {
    pub(super) fn read_only(&self) -> bool {
        !self.users.is_empty()
            && self.users.iter().all(|u| {
                !u.admin && u.write.is_empty() && u.deploy.is_empty() && u.approve.is_empty()
            })
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct User {
    #[serde(default)]
    admin: bool,
    id: u64,
    #[serde(default)]
    read: BTreeSet<String>,
    #[serde(default)]
    write: BTreeSet<String>,
    #[serde(default)]
    deploy: BTreeSet<String>,
    #[serde(default)]
    approve: BTreeSet<String>,
}
struct Pending {
    expires: Instant,
    verifier: String,
    next: String,
}
pub(super) struct OAuth {
    client: String,
    secret: PathBuf,
    callback: String,
    pending: Mutex<BTreeMap<String, Pending>>,
    users: BTreeMap<u64, Grant>,
}

pub(super) fn configure(cfg: Settings, base: Option<&str>, aliases: &[&String]) -> Result<OAuth> {
    let base = base.context("GitHub sign-in requires public_url")?;
    ensure!(
        cfg.secret_file.is_absolute()
            && !token(&cfg.secret_file)?.is_empty()
            && !cfg.client_id.is_empty()
            && !cfg.users.is_empty(),
        "invalid GitHub application"
    );
    let mut users = BTreeMap::new();
    for u in cfg.users {
        ensure!(
            u.id > 0
                && u.read
                    .iter()
                    .chain(&u.write)
                    .chain(&u.deploy)
                    .chain(&u.approve)
                    .all(|a| aliases.contains(&a)),
            "invalid GitHub user grant"
        );
        let grant = Grant {
            admin: u.admin,
            file: format!("github:{}", u.id).into(),
            read: u.read,
            write: u.write,
            deploy: u.deploy,
            approve: u.approve,
        };
        ensure!(users.insert(u.id, grant).is_none(), "duplicate GitHub user");
    }
    Ok(OAuth {
        client: cfg.client_id,
        secret: cfg.secret_file,
        users,
        pending: Mutex::default(),
        callback: format!("{base}/auth/github/callback"),
    })
}

#[derive(Deserialize)]
pub(super) struct Start {
    next: Option<String>,
}
const COOKIE: &str = "__Host-zipci-login";

pub(super) async fn start(State(app): State<App>, Query(q): Query<Start>) -> Http<Response> {
    begin(&app, q.next)
}

pub(super) fn begin(app: &App, next: Option<String>) -> Http<Response> {
    let oauth = app.oauth.as_ref().ok_or(Code::NOT_FOUND)?;
    let next = next
        .filter(|s| {
            s.starts_with('/')
                && !s.starts_with("//")
                && !s.contains('\\')
                && s.len() <= 2048
                && s.bytes().all(|b| b.is_ascii_graphic())
        })
        .unwrap_or_else(|| "/".into());
    let verifier = session::nonce()?;
    let state = session::nonce()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
    let params = form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", &oauth.client),
            ("redirect_uri", &oauth.callback),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", &"S256".to_string()),
        ])
        .finish();
    let mut p = oauth
        .pending
        .lock()
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
    let now = Instant::now();
    p.retain(|_, v| v.expires > now);
    if p.len() >= 1024 {
        return Err(Code::TOO_MANY_REQUESTS);
    }
    p.insert(
        state.clone(),
        Pending {
            expires: now + Duration::from_secs(600),
            verifier,
            next,
        },
    );
    let mut res = Redirect::to(&format!(
        "https://github.com/login/oauth/authorize?{params}"
    ))
    .into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        format!("{COOKIE}={state}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=600")
            .parse()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?,
    );
    Ok(res)
}

pub(super) fn github(url: &str, input: &str, flag: &str) -> Result<Value> {
    let mut child = command("curl")
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--max-time",
            "15",
            "--max-filesize",
            "1048576",
            "--header",
            "Accept: application/json",
            flag,
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let sent = child.stdin.take().unwrap().write_all(input.as_bytes());
    let response = child.wait_with_output()?;
    sent?;
    ensure!(response.status.success(), "GitHub declined request");
    Ok(serde_json::from_slice(&response.stdout)?)
}

fn identity(oauth: &OAuth, code: &str, verifier: &str) -> Result<u64> {
    let secret = token(&oauth.secret)?;
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", oauth.client.as_str()),
            ("client_secret", &secret),
            ("code", code),
            ("redirect_uri", &oauth.callback),
            ("code_verifier", verifier),
        ])
        .finish();
    let response = github(
        "https://github.com/login/oauth/access_token",
        &body,
        "--data-binary",
    )?;
    let access = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
        .context("missing user token")?;
    github(
        "https://api.github.com/user",
        &format!("Authorization: Bearer {access}\n"),
        "--header",
    )?["id"]
        .as_u64()
        .context("missing user ID")
}

#[derive(Deserialize)]
pub(super) struct Callback {
    state: String,
    code: String,
}
pub(super) async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Http<Response> {
    let oauth = app.oauth.clone().ok_or(Code::NOT_FOUND)?;
    if session::cookie(&headers, COOKIE) != Some(&q.state) {
        return Err(Code::FORBIDDEN);
    }
    let pending = oauth
        .pending
        .lock()
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .remove(&q.state)
        .filter(|p| p.expires > Instant::now())
        .ok_or(Code::FORBIDDEN)?;
    let grant = tokio::task::spawn_blocking(move || {
        let id = identity(&oauth, &q.code, &pending.verifier).map_err(|_| Code::UNAUTHORIZED)?;
        oauth.users.get(&id).cloned().ok_or(Code::FORBIDDEN)
    })
    .await
    .map_err(|_| Code::INTERNAL_SERVER_ERROR)??;
    app.login(grant, Redirect::to(&pending.next).into_response())
}
