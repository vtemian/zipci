//! Loopback API. Repository aliases are operator-defined, never filesystem paths.
pub(crate) mod cloudflare;
mod deploy;
mod dispatch;
mod oauth;
mod results;
mod session;
mod setup;
use super::{Config, archive, logs, private_meta, subjects};
use crate::hook;
use anyhow::{Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode as Code,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    #[serde(default)]
    admin: bool,
    file: PathBuf,
    #[serde(default)]
    read: BTreeSet<String>,
    #[serde(default)]
    write: BTreeSet<String>,
    #[serde(default)]
    deploy: BTreeSet<String>,
    #[serde(default)]
    approve: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    onboarding_profile: Option<PathBuf>,
    onboarding: Option<PathBuf>,
    dispatch: Option<bool>,
    public_url: Option<String>,
    listen: String,
    repos: BTreeMap<String, PathBuf>,
    #[serde(default)]
    tokens: Vec<Grant>,
    github: Option<oauth::Settings>,
    #[serde(default)]
    environments: Vec<deploy::Environment>,
}

impl Settings {
    fn read(path: &std::path::Path) -> Result<Self> {
        ensure!(
            private_meta(path)?.is_file(),
            "expected a private server config"
        );
        toml::from_str(&fs::read_to_string(path)?)
            .map_err(|_| anyhow::anyhow!("invalid server config"))
    }

    fn check_viewer(&self) -> Result<()> {
        ensure!(
            self.dispatch == Some(false)
                && self.onboarding.is_none()
                && self.environments.is_empty()
                && self.tokens.is_empty()
                && self.github.as_ref().is_some_and(oauth::Settings::read_only),
            "--viewer-only requires dispatch=false, read-only GitHub grants, no tokens, onboarding or deployments"
        );
        Ok(())
    }
}

struct Server {
    viewer_only: bool,
    record_sources: BTreeMap<String, subjects::Source>,
    onboarding_profile: PathBuf,
    onboarding: Option<PathBuf>,
    oauth: Option<Arc<oauth::OAuth>>,
    registry: Mutex<Registry>,
    deployments: BTreeMap<String, Arc<deploy::Project>>,
    sessions: session::Sessions,
    public_url: Option<String>,

    tokens: BTreeMap<Vec<u8>, Grant>,
}

struct Registry {
    repos: BTreeMap<String, Arc<Config>>,
    secrets: BTreeMap<String, Vec<u8>>,
    workers: Vec<std::thread::JoinHandle<Result<()>>>,
}

type App = Arc<Server>;
type Http<T> = Result<T, Code>;

impl Server {
    fn repo(&self, user: &Grant, alias: &str) -> Http<Arc<Config>> {
        self.registry
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
            .repos
            .get(alias)
            .filter(|_| user.admin || user.read.contains(alias) || user.write.contains(alias))
            .cloned()
            .ok_or(Code::NOT_FOUND)
    }
    fn writable_repo(&self, user: &Grant, alias: &str) -> Http<Arc<Config>> {
        let repo = self.repo(user, alias)?;
        if repo.record_only || (!user.admin && !user.write.contains(alias)) {
            return Err(Code::FORBIDDEN);
        }
        Ok(repo)
    }
    fn load(
        mut cfg: Settings,
        viewer_only: bool,
        record_sources: BTreeMap<String, subjects::Source>,
    ) -> Result<Self> {
        if viewer_only {
            cfg.check_viewer()?;
        }
        if let Some(path) = &cfg.onboarding {
            ensure!(
                cfg.dispatch != Some(false) && path.is_absolute() && private_meta(path)?.is_dir(),
                "onboarding requires dispatch and a private directory"
            );
            setup::discover(path, &mut cfg.repos)?;
        }
        let mut repos = BTreeMap::new();
        let mut states = BTreeSet::new();
        let mut secrets = BTreeMap::new();
        for (alias, path) in cfg.repos {
            ensure!(
                crate::name_ok(&alias) && path.is_absolute(),
                "invalid repository alias or path"
            );
            let mut repo = Config::load(&path)?;
            repo.details_base = cfg
                .public_url
                .as_ref()
                .map(|base| format!("{base}/runs/{alias}"));
            if cfg.dispatch.unwrap_or(true) {
                let secret = repo.webhook_key()?;
                ensure!(
                    !secrets.values().any(|key| key == &secret),
                    "use separate repository webhook secrets"
                );
                secrets.insert(alias.clone(), secret);
            }
            ensure!(
                states.insert(repo.state.canonicalize()?),
                "duplicate repository state"
            );
            repos.insert(alias, Arc::new(repo));
        }
        for alias in record_sources.keys() {
            ensure!(
                repos.get(alias).is_some_and(|repo| repo.record_only),
                "--record-source requires a configured record_only repository"
            );
        }
        let mut tokens = BTreeMap::new();
        for grant in cfg.tokens {
            ensure!(
                grant
                    .read
                    .iter()
                    .chain(&grant.write)
                    .chain(&grant.deploy)
                    .chain(&grant.approve)
                    .all(|a| repos.contains_key(a)),
                "unknown repository in token permissions"
            );
            ensure!(
                grant.file.is_absolute() && private_meta(&grant.file)?.is_file(),
                "invalid token path"
            );
            let token = hook::read_secret(&grant.file)?;
            ensure!(
                token.len() >= 32 && token.iter().all(u8::is_ascii_graphic),
                "invalid API token"
            );
            ensure!(
                tokens
                    .insert(Sha256::digest(token).to_vec(), grant)
                    .is_none(),
                "duplicate API token"
            );
        }
        ensure!(
            (!tokens.is_empty() || cfg.github.is_some())
                && (!repos.is_empty() || cfg.onboarding.is_some()),
            "configure repositories and access"
        );
        if let Some(url) = &cfg.public_url {
            let uri = url.parse::<axum::http::Uri>()?;
            ensure!(
                uri.scheme_str() == Some("https")
                    && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                    && uri.path() == "/"
                    && uri.query().is_none()
                    && !url.ends_with('/')
                    && !url.contains(['#', '\\']),
                "public_url must be an HTTPS origin without a trailing slash"
            );
        }
        let oauth = cfg
            .github
            .map(|settings| {
                oauth::configure(
                    settings,
                    cfg.public_url.as_deref(),
                    &repos.keys().collect::<Vec<_>>(),
                )
            })
            .transpose()?
            .map(Arc::new);
        Ok(Self {
            viewer_only,
            record_sources,
            onboarding_profile: cfg
                .onboarding_profile
                .unwrap_or_else(|| crate::onboard::DEFAULT_PROFILE.into()),
            onboarding: cfg.onboarding,
            oauth,
            deployments: deploy::load(cfg.environments, &repos)?,
            registry: Mutex::new(Registry {
                repos,
                secrets,
                workers: vec![],
            }),
            tokens,
            public_url: cfg.public_url,
            sessions: session::Sessions::default(),
        })
    }
}

async fn require(State(app): State<App>, mut req: Request, next: Next) -> Http<Response> {
    let user = app.authenticate(req.headers())?;
    req.extensions_mut().insert(user);
    Ok(next.run(req).await)
}

// Require a non-simple request header on all mutations. No cross-origin
// preflights are served, even on the unauthenticated sign-in endpoint.
async fn browser(req: Request, next: Next) -> Http<Response> {
    if req.method() == "POST"
        && (req
            .headers()
            .get("x-zipci-request")
            .is_none_or(|v| v != "1")
            || req
                .headers()
                .get("sec-fetch-site")
                .is_some_and(|v| v != "same-origin" && v != "none"))
    {
        return Err(Code::FORBIDDEN);
    }
    let mut res = next.run(req).await;
    res.headers_mut()
        .insert("cache-control", "private, no-store".parse().unwrap());
    let headers = res.headers_mut();
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers.entry("content-security-policy").or_insert(
        "default-src 'self'; frame-ancestors 'none'; script-src 'self'; style-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'".parse().unwrap());
    Ok(res)
}

async fn projects(State(app): State<App>, Extension(g): Extension<Grant>) -> Http<Json<Value>> {
    let registry = app
        .registry
        .lock()
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
    let repos: Vec<_> = registry
        .repos
        .iter()
        .filter_map(|(a, c)| {
            let write = g.admin || g.write.contains(a);
            (write || g.read.contains(a))
                .then(|| json!({"alias":a,"repo":c.repo,"branch":c.branch,"write":write && !c.record_only}))
        })
        .collect();
    let mut reply = json!({"repos":repos});
    if g.admin && app.onboarding.is_some() {
        reply["onboarding"] = true.into();
    }
    Ok(Json(reply))
}

async fn query<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Http<Json<T>> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .map_err(|_| Code::NOT_FOUND)
}

#[derive(Deserialize)]
struct History {
    before: Option<u64>,
    sha: Option<String>,
}

async fn history(
    State(app): State<App>,
    Extension(g): Extension<Grant>,
    Path(alias): Path<String>,
    Query(q): Query<History>,
) -> Http<Json<Value>> {
    let repo = app.repo(&g, &alias)?;
    if q.sha.as_deref().is_some_and(|s| !super::valid_sha(s)) {
        return Err(Code::BAD_REQUEST);
    }
    query(move || {
        let mut runs = archive::page(&repo.state, q.before, q.sha.as_deref())?;
        if let Some(source) = app.record_sources.get(&alias) {
            source.fill(&mut runs);
        }
        Ok(json!({"runs": runs}))
    })
    .await
}

async fn detail(
    State(app): State<App>,
    Extension(g): Extension<Grant>,
    Path((alias, id)): Path<(String, u64)>,
) -> Http<Json<Value>> {
    let repo = app.repo(&g, &alias)?;
    query(move || {
        let mut run = archive::detail(&repo.state, id)?;
        if let Some(source) = app.record_sources.get(&alias) {
            source.fill(std::slice::from_mut(&mut run));
        }
        Ok(run)
    })
    .await
}

#[derive(Deserialize)]
struct Log {
    job: String,
    #[serde(default)]
    offset: u64,
}

async fn output(
    State(app): State<App>,
    Extension(g): Extension<Grant>,
    Path((alias, id)): Path<(String, u64)>,
    Query(log): Query<Log>,
) -> Http<Json<logs::Page>> {
    let repo = app.repo(&g, &alias)?;
    query(move || logs::page(&repo.state, id, &log.job, log.offset)).await
}

async fn events(
    State(app): State<App>,
    Extension(g): Extension<Grant>,
    Path((alias, id)): Path<(String, u64)>,
    Query(log): Query<Log>,
    headers: axum::http::HeaderMap,
) -> Http<impl axum::response::IntoResponse> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::stream;
    use std::{convert::Infallible, time::Duration};
    let repo = app.repo(&g, &alias)?;
    let offset = match headers.get("last-event-id") {
        Some(id) => id
            .to_str()
            .ok()
            .and_then(|v| v.parse().ok())
            .ok_or(Code::BAD_REQUEST)?,
        None => log.offset,
    };
    let load = move |cursor| {
        let state = repo.state.clone();
        let name = log.job.clone();
        query(move || logs::page(&state, id, &name, cursor))
    };
    let first = load(offset).await?.0;
    let stream = stream::unfold(
        (Some(first), offset, false),
        move |(first, mut cursor, ended)| {
            let load = load.clone();
            let app = app.clone();
            let headers = headers.clone();
            async move {
                if ended {
                    return None;
                }
                let mut first = first;
                loop {
                    app.authenticate(&headers).ok()?;
                    let page = match first.take() {
                        Some(page) => page,
                        None => load(cursor).await.ok()?.0,
                    };
                    if page.done || page.offset != cursor {
                        cursor = page.offset;
                        let event = Event::default()
                            .id(cursor.to_string())
                            .json_data(&page)
                            .ok()?;
                        return Some((Ok::<_, Infallible>(event), (None, cursor, page.done)));
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        },
    );
    Ok((
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    #[serde(default)]
    failed: bool,
    target: Option<String>,
}

async fn control(
    State(app): State<App>,
    Extension(g): Extension<Grant>,
    Path((alias, id, action)): Path<(String, u64, String)>,
    Json(body): Json<Control>,
) -> Http<Json<Value>> {
    let repo = app.writable_repo(&g, &alias)?;
    let rerun = match action.as_str() {
        "rerun" => true,
        "cancel" => false,
        _ => return Err(Code::NOT_FOUND),
    };
    if !rerun && (body.failed || body.target.is_some())
        || body
            .target
            .as_ref()
            .is_some_and(|job| body.failed || !crate::name_ok(job))
    {
        return Err(Code::BAD_REQUEST);
    }
    tokio::task::spawn_blocking(move || repo.control_target(id, rerun, body.failed, body.target))
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map(|r| Json(r.summary()))
        .map_err(|_| Code::CONFLICT)
}

async fn index() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("../../web/index.html"))
}

async fn landing() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("../../web/landing.html"))
}

async fn home(State(app): State<App>, req: Request) -> axum::response::Html<&'static str> {
    // Keep console entry points (sign-in, setup, repository and deployment links) intact.
    if req.uri().query().is_none()
        && matches!(app.authenticate(req.headers()), Err(Code::UNAUTHORIZED))
    {
        landing().await
    } else {
        index().await
    }
}

fn asset(mime: &'static str, body: &'static str) -> axum::routing::MethodRouter<App> {
    get(move || async move { ([("content-type", mime)], body) })
}

// Only top-level HTML navigations may create OAuth state. In particular,
// a speculative fetch must not replace the browser's pending login cookie.
fn browser_navigation(req: &Request) -> bool {
    use axum::http::{Method, header};
    let headers = req.headers();
    if req.method() != Method::GET
        || headers.contains_key(header::AUTHORIZATION)
        || ["purpose", "sec-purpose", "x-purpose", "x-moz"]
            .iter()
            .any(|name| headers.contains_key(*name))
        || headers
            .get("sec-fetch-mode")
            .is_some_and(|v| v != "navigate")
        || headers
            .get("sec-fetch-dest")
            .is_some_and(|v| v != "document")
    {
        return false;
    }
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            parts
                .next()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("text/html"))
                && parts.filter_map(|p| p.split_once('=')).all(|(key, value)| {
                    !key.trim().eq_ignore_ascii_case("q")
                        || value
                            .trim()
                            .parse::<f32>()
                            .is_ok_and(|q| q > 0.0 && q <= 1.0)
                })
        })
}

async fn run_page(
    State(app): State<App>,
    Path((alias, id)): Path<(String, String)>,
    req: Request,
) -> Http<Response> {
    if app.oauth.is_some()
        && app.tokens.is_empty()
        && crate::name_ok(&alias)
        && id.parse::<u64>().is_ok_and(|id| id > 0)
        && browser_navigation(&req)
        && matches!(app.authenticate(req.headers()), Err(Code::UNAUTHORIZED))
    {
        let next = req
            .uri()
            .path_and_query()
            .map(|path| path.as_str().to_owned());
        return oauth::begin(&app, next);
    }
    Ok(index().await.into_response())
}

fn viewer_origin(app: &Server, headers: &axum::http::HeaderMap) -> bool {
    let mut origins = headers.get_all("origin").iter();
    let Some(origin) = origins.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // public_url is already validated as an HTTPS origin without a path.
    // Browsers lowercase the host and omit the default port.
    origins.next().is_none()
        && app.public_url.as_deref().is_some_and(|url| {
            origin.eq_ignore_ascii_case(url)
                || origin.eq_ignore_ascii_case(url.strip_suffix(":443").unwrap_or(url))
        })
}

// Enforce the public viewer boundary at the origin, even without an edge proxy.
// Access headers never confer a ZipCI session or repository grant.
async fn viewer(State(app): State<App>, req: Request, next: Next) -> Response {
    // The connector talks HTTP over loopback. Check the visitor's scheme before
    // beginning OAuth, but keep direct loopback health checks available.
    let headers = req.headers();
    let mut schemes = headers.get_all("x-forwarded-proto").iter();
    let scheme = schemes.next();
    let https = scheme.is_some_and(|s| s == "https") && schemes.next().is_none();
    let forwarded = scheme.is_some() || headers.contains_key("cf-ray");
    let path = req.uri().path();
    let allowed = match req.method().as_str() {
        "GET" | "HEAD" => !path.starts_with("/api/setup") && !path.starts_with("/github/"),
        "POST" => path == "/auth/logout",
        _ => false,
    };
    let mut response = if forwarded && !https {
        Code::FORBIDDEN.into_response()
    } else if !allowed {
        Code::NOT_FOUND.into_response()
    } else if headers.contains_key("authorization") {
        Code::UNAUTHORIZED.into_response()
    } else if https && req.method() == "POST" && !viewer_origin(&app, headers) {
        Code::FORBIDDEN.into_response()
    } else {
        next.run(req).await
    };
    let headers = response.headers_mut();
    headers.insert(
        "cache-control",
        "private, no-store, no-transform".parse().unwrap(),
    );
    if https {
        headers.insert(
            "strict-transport-security",
            "max-age=31536000".parse().unwrap(),
        );
    }
    response
}

fn routes(app: App) -> Router {
    let js = "text/javascript; charset=utf-8";
    let css = "text/css; charset=utf-8";
    let router = Router::new()
        .route("/api/repos", get(projects))
        .route("/api/setup", get(setup::status).post(setup::connect))
        .route("/api/setup/repos", get(setup::list))
        .route("/api/setup/preview", post(setup::preview))
        .route("/api/setup/approve", post(setup::approve))
        .route(
            "/api/repos/{alias}/deployments",
            get(deploy::history).post(deploy::request),
        )
        .route(
            "/api/repos/{alias}/deployments/{id}/{action}",
            post(deploy::action),
        )
        .route(
            "/api/repos/{alias}/runs",
            get(history).post(dispatch::start),
        )
        .route("/api/repos/{alias}/runs/{id}", get(detail))
        .route("/api/repos/{alias}/runs/{id}/{action}", post(control))
        .route("/api/repos/{alias}/runs/{id}/logs", get(output))
        .route("/api/repos/{alias}/runs/{id}/events", get(events))
        .route("/api/repos/{alias}/runs/{id}/results", get(results::report))
        .route(
            "/api/repos/{alias}/runs/{id}/artifacts",
            get(results::download),
        )
        .route_layer(middleware::from_fn_with_state(app.clone(), require))
        .route("/", get(home))
        .route("/about", get(landing))
        .route("/runs/{alias}/{id}", get(run_page))
        .route("/app.js", asset(js, include_str!("../../web/app.js")))
        .route("/app.css", asset(css, include_str!("../../web/app.css")))
        .route(
            "/landing.js",
            asset(js, include_str!("../../web/landing.js")),
        )
        .route(
            "/landing.css",
            asset(css, include_str!("../../web/landing.css")),
        )
        .route(
            "/stack.svg",
            asset("image/svg+xml", include_str!("../../web/stack.svg")),
        )
        .route(
            "/build.mjs",
            asset(js, include_str!("../../examples/build-demo/build.mjs")),
        )
        .route(
            "/pipeline.mjs",
            asset(js, include_str!("../../examples/build-demo/pipeline.mjs")),
        )
        .route(
            "/checks.mjs",
            asset(js, include_str!("../../examples/translations/checks.mjs")),
        )
        .route("/auth/github", get(oauth::start))
        .route("/auth/github/callback", get(oauth::callback))
        .route("/auth/providers", get(session::providers))
        .route("/auth/token", post(session::token))
        .route("/auth/logout", post(session::logout))
        .layer(axum::extract::DefaultBodyLimit::max(16384))
        .layer(middleware::from_fn(browser))
        .route(
            "/github/{alias}",
            post(dispatch::receive).layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .with_state(app.clone());
    if app.viewer_only {
        router.layer(middleware::from_fn_with_state(app, viewer))
    } else {
        router
    }
}

pub(crate) fn start(mut args: impl Iterator<Item = String>) -> Result<()> {
    let usage = "zipci server start [--config FILE] [--viewer-only] [--record-source ALIAS=DIR]";
    let mut path = None;
    let mut viewer_only = false;
    let mut record_sources = BTreeMap::new();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--config" if path.is_none() => {
                path = Some(args.next().ok_or_else(|| anyhow::anyhow!(usage))?)
            }
            "--viewer-only" if !viewer_only => viewer_only = true,
            "--record-source" => {
                let arg = args.next().ok_or_else(|| anyhow::anyhow!(usage))?;
                let (alias, dir) = arg.split_once('=').ok_or_else(|| anyhow::anyhow!(usage))?;
                let source = subjects::Source::new(dir.into())?;
                ensure!(
                    record_sources.insert(alias.to_owned(), source).is_none(),
                    "duplicate --record-source"
                );
            }
            _ => anyhow::bail!(usage),
        }
    }
    let path = match path {
        Some(path) => path,
        None if !std::path::Path::new("/etc/zipci/server.toml").try_exists()? => {
            "/srv/zipci/dashboard/server.toml".into()
        }
        None => "/etc/zipci/server.toml".into(),
    };
    let cfg = Settings::read(path.as_ref())?;
    let addr = hook::loopback(&cfg.listen)?;
    let app = Arc::new(Server::load(cfg, viewer_only, record_sources)?);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind(addr).await?;
            dispatch::serve(listener, app).await
        })
}
