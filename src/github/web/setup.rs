//! Connect a private, administrator-controlled GitHub credential. Only the
//! service may choose where policy files and credentials live on disk.
use super::{App, Code, Extension, Grant, Http, Json, Query, State, oauth};
use crate::github::token;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io::Write, path::PathBuf};

fn directory(app: &App, grant: &Grant) -> Http<PathBuf> {
    if !grant.admin {
        return Err(Code::FORBIDDEN);
    }
    app.onboarding.clone().ok_or(Code::NOT_FOUND)
}

fn get(auth: &str, path: &str) -> Http<Value> {
    oauth::github(
        &format!("https://api.github.com/{path}"),
        &format!("Authorization: Bearer {auth}\n"),
        "--header",
    )
    .map_err(|_| Code::BAD_GATEWAY)
}

// Installation credentials (including Actions tokens) have no user account.
fn installation(auth: &str, page: u32) -> Http<Value> {
    let mut result = get(
        auth,
        &format!("installation/repositories?per_page=30&page={page}"),
    )?;
    if !result["repositories"].is_array() {
        return Err(Code::BAD_GATEWAY);
    }
    Ok(result["repositories"].take())
}

async fn blocking(f: impl FnOnce() -> Http<Value> + Send + 'static) -> Http<Json<Value>> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map(Json)
}

const TOKEN: &str = "github.token";

pub(super) async fn status(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
) -> Http<Json<Value>> {
    let path = directory(&app, &user)?.join(TOKEN);
    Ok(Json(
        json!({"connected":path.is_file(),"public_url":app.public_url}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Connect {
    token: String,
}

pub(super) async fn connect(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Json(data): Json<Connect>,
) -> Http<Json<Value>> {
    let dir = directory(&app, &user)?;
    blocking(move || {
        let path = dir.join(TOKEN);
        if path.exists() {
            return Err(Code::CONFLICT);
        }
        let mut tmp =
            tempfile::NamedTempFile::new_in(&dir).map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        tmp.write_all(data.token.as_bytes())
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        let auth = token(tmp.path()).map_err(|_| Code::UNPROCESSABLE_ENTITY)?;
        // A mistaken credential path must never forward service credentials to GitHub.
        if app.tokens.contains_key(Sha256::digest(&auth).as_slice())
            || app
                .registry
                .lock()
                .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
                .secrets
                .values()
                .any(|key| key == auth.as_bytes())
        {
            return Err(Code::BAD_REQUEST);
        }
        match get(&auth, "user") {
            Ok(user) if user["id"].is_u64() => (),
            Ok(_) => return Err(Code::UNPROCESSABLE_ENTITY),
            Err(_) => {
                installation(&auth, 1)?;
            }
        }
        tmp.as_file()
            .sync_all()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        tmp.persist_noclobber(path).map_err(|_| Code::CONFLICT)?;
        Ok(json!({"connected":true}))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct Page {
    page: u32,
}

pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Query(q): Query<Page>,
) -> Http<Json<Value>> {
    let path = directory(&app, &user)?.join(TOKEN);
    if q.page == 0 {
        return Err(Code::BAD_REQUEST);
    }
    blocking(move || {
        let auth = token(&path).map_err(|_| Code::CONFLICT)?;
        let page = get(
            &auth,
            &format!("user/repos?per_page=30&sort=full_name&page={}", q.page),
        )
        .or_else(|_| installation(&auth, q.page))?;
        let rows = page.as_array().ok_or(Code::BAD_GATEWAY)?;
        let repos: Vec<_> = rows
            .iter()
            .filter(|r| r["archived"] != true && r["disabled"] != true)
            .filter_map(|r| {
                Some(
                    json!({"repo":r["full_name"].as_str()?,"branch":r["default_branch"].as_str()?}),
                )
            })
            .collect();
        Ok(json!({"repos":repos,"more":rows.len()==30}))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    repo: String,
    branch: String,
}

struct Preview {
    source: String,
    pipeline: String,
    digest: String,
}

impl Target {
    fn preview(&self, auth: &str) -> Http<Preview> {
        use crate::{Pipeline, github::Config, workflow};
        use base64::{Engine, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};

        Config::validate_target(&self.repo, &self.branch).map_err(|_| Code::BAD_REQUEST)?;
        let base = format!("repos/{}", self.repo);
        let info = get(auth, &base)?;
        if info["full_name"] != self.repo
            || info["default_branch"] != self.branch
            || info["archived"] == true
            || info["disabled"] == true
        {
            return Err(Code::CONFLICT);
        }
        let contents =
            |path: &str| get(auth, &format!("{base}/contents{path}?ref={}", self.branch));
        let root = contents("")?;
        let root = root.as_array().ok_or(Code::BAD_GATEWAY)?;
        let native: Vec<_> = root
            .iter()
            .filter_map(|f| f["name"].as_str())
            .filter(|s| matches!(*s, "zipci.toml" | "zipci.yml" | "zipci.yaml"))
            .collect();
        let mut files = match native.as_slice() {
            [file] => vec![file.to_string()],
            [] if root
                .iter()
                .any(|f| f["name"] == ".github" && f["type"] == "dir") =>
            {
                let listing =
                    contents("/.github/workflows").map_err(|_| Code::UNPROCESSABLE_ENTITY)?;
                listing
                    .as_array()
                    .ok_or(Code::BAD_GATEWAY)?
                    .iter()
                    .filter(|f| f["type"] == "file")
                    .filter_map(|f| f["name"].as_str())
                    .filter(|s| {
                        (s.ends_with(".yml") || s.ends_with(".yaml"))
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                    .map(|s| format!(".github/workflows/{s}"))
                    .collect()
            }
            _ => return Err(Code::UNPROCESSABLE_ENTITY),
        };
        files.sort();
        // Keep the preview bounded. Never execute repository code during discovery.
        for source in files.into_iter().take(6) {
            let item = contents(&format!("/{source}"))?;
            if item["type"] != "file" || item["encoding"] != "base64" {
                continue;
            }
            let encoded = item["content"]
                .as_str()
                .ok_or(Code::BAD_GATEWAY)?
                .replace(['\r', '\n'], "");
            let raw = STANDARD.decode(encoded).map_err(|_| Code::BAD_GATEWAY)?;
            if raw.len() > 256 * 1024 {
                continue;
            }
            let Ok(body) = String::from_utf8(raw) else {
                continue;
            };
            let converted = if source == "zipci.toml" {
                Ok(body)
            } else if source.starts_with(".github/") {
                workflow::import(&body, false, false)
            } else {
                workflow::yaml(&body)
            };
            let Ok(pipeline) = converted else { continue };
            if Pipeline::parse(&pipeline).is_err() {
                continue;
            }
            let bytes = serde_json::to_vec(&(&self.repo, &self.branch, &source, &pipeline))
                .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
            return Ok(Preview {
                source,
                pipeline,
                digest: format!("{:x}", Sha256::digest(bytes)),
            });
        }
        Err(Code::UNPROCESSABLE_ENTITY)
    }
}

pub(super) async fn preview(
    State(app): State<App>,
    Extension(user): Extension<Grant>,
    Json(target): Json<Target>,
) -> Http<Json<Value>> {
    let path = directory(&app, &user)?.join(TOKEN);
    blocking(move || {
        let auth = token(&path).map_err(|_| Code::CONFLICT)?;
        let p = target.preview(&auth)?;
        Ok(json!({"source":p.source,"digest":p.digest,"pipeline":p.pipeline}))
    })
    .await
}

mod approve;
pub(super) use approve::{approve, discover};
