//! A browser receives an expiring opaque session. Token and OAuth credentials
//! never appear in page URLs, application storage or cookies.
use super::{App, Code, Grant, Http, Server, State};
use axum::{
    Json,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Sessions(Mutex<BTreeMap<String, (Instant, Grant)>>);
const TTL: u64 = 8 * 3600;

pub(super) fn nonce() -> Http<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|s| s.trim().split_once('='))
        .find_map(|(k, v)| (k == name).then_some(v))
}

impl Server {
    fn cookie_name(&self) -> &'static str {
        if self.public_url.is_some() {
            "__Host-zipci"
        } else {
            "zipci-local"
        }
    }
    fn set_cookie(&self, mut res: Response, value: &str, age: u64) -> Http<Response> {
        let secure = if self.public_url.is_some() {
            "; Secure"
        } else {
            ""
        };
        let name = self.cookie_name();
        let data = format!("{name}={value}; Path=/; Max-Age={age}; HttpOnly; SameSite=Lax{secure}");
        res.headers_mut().insert(
            header::SET_COOKIE,
            data.parse().map_err(|_| Code::INTERNAL_SERVER_ERROR)?,
        );
        Ok(res)
    }
    pub(super) fn login(&self, grant: Grant, res: Response) -> Http<Response> {
        let id = nonce()?;
        let mut sessions = self
            .sessions
            .0
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        let now = Instant::now();
        sessions.retain(|_, (expiry, _)| *expiry > now);
        if sessions.len() >= 1024 {
            return Err(Code::TOO_MANY_REQUESTS);
        }
        sessions.insert(id.clone(), (now + Duration::from_secs(TTL), grant));
        self.set_cookie(res, &id, TTL)
    }
    fn bearer(&self, token: &str) -> Http<Grant> {
        self.tokens
            .get(Sha256::digest(token).as_slice())
            .cloned()
            .ok_or(Code::UNAUTHORIZED)
    }

    pub(super) fn authenticate(&self, headers: &HeaderMap) -> Http<Grant> {
        if let Some(h) = headers.get(header::AUTHORIZATION) {
            return self.bearer(
                h.to_str()
                    .ok()
                    .and_then(|s| s.strip_prefix("Bearer "))
                    .ok_or(Code::UNAUTHORIZED)?,
            );
        }
        let id = cookie(headers, self.cookie_name()).ok_or(Code::UNAUTHORIZED)?;
        let sessions = self
            .sessions
            .0
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        sessions
            .get(id)
            .filter(|(expiry, _)| *expiry > Instant::now())
            .map(|(_, g)| g.clone())
            .ok_or(Code::UNAUTHORIZED)
    }
}

#[derive(Deserialize)]
pub(super) struct Login {
    token: String,
}

pub(super) async fn providers(State(app): State<App>) -> Json<Value> {
    Json(json!({"github":app.oauth.is_some(),"token":!app.tokens.is_empty()}))
}
pub(super) async fn token(State(app): State<App>, Json(data): Json<Login>) -> Http<Response> {
    app.login(
        app.bearer(&data.token)?,
        Json(json!({"ok":true})).into_response(),
    )
}
pub(super) async fn logout(State(app): State<App>, headers: HeaderMap) -> Http<Response> {
    if let Some(id) = cookie(&headers, app.cookie_name()) {
        app.sessions
            .0
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
            .remove(id);
    }
    app.set_cookie(Json(json!({"ok":true})).into_response(), "", 0)
}
