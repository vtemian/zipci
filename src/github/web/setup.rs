//! Connect a private, administrator-controlled GitHub credential. Only the
//! service may choose where policy files and credentials live on disk.
use super::{App, Code, Extension, Grant, Http, Json, Query, State, oauth};
use crate::github::token;
use serde::Deserialize;
use serde_json::{Value, json};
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
        if get(&auth, "user")?["id"].as_u64().is_none() {
            return Err(Code::UNPROCESSABLE_ENTITY);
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
        )?;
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
