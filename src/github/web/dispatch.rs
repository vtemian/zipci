//! Start the same trusted GitHub queue worker behind each alias. The webhook
//! is authenticated by the unmodified request body, independently of sessions.
use super::{App, Code, Http, Path, State};
use crate::{
    github::{self, STOP},
    hook,
};
use anyhow::{Result, ensure};
use axum::{body::Bytes, http::HeaderMap};
use std::{sync::atomic::Ordering, thread, time::Duration};

pub(super) async fn receive(
    State(app): State<App>,
    Path(alias): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Http<Code> {
    let (repo, secret) = {
        let reg = app
            .registry
            .lock()
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        let repo = reg.repos.get(&alias).ok_or(Code::NOT_FOUND)?.clone();
        let secret = reg.secrets.get(&alias).ok_or(Code::NOT_FOUND)?.clone();
        (repo, secret)
    };
    let header = |name: &str| {
        let mut entries = headers.get_all(name).iter();
        let value = entries.next()?.to_str().ok()?;
        entries.next().is_none().then_some(value)
    };
    let tag = header("x-hub-signature-256")
        .and_then(|h| hook::authenticate(&secret, h, &body))
        .ok_or(Code::UNAUTHORIZED)?;
    let event = header("x-github-event")
        .ok_or(Code::BAD_REQUEST)?
        .to_owned();
    if !matches!(
        event.as_str(),
        "ping" | "push" | "pull_request" | "pull_request_review" | "check_run"
    ) {
        return Ok(Code::NO_CONTENT);
    }
    if !header("content-type").is_some_and(|s| {
        s.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
    }) {
        return Err(Code::UNSUPPORTED_MEDIA_TYPE);
    }
    let id = header("x-github-delivery")
        .filter(|s| {
            (1..=128).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or(Code::BAD_REQUEST)?
        .to_owned();
    let status = tokio::task::spawn_blocking(move || repo.enqueue(&event, &id, tag, &body))
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
    Code::from_u16(status).map_err(|_| Code::INTERNAL_SERVER_ERROR)
}

pub(super) async fn serve(listener: tokio::net::TcpListener, app: App) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    // Acquire every lock before accepting events or starting a single job.
    {
        let mut registry = app
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("registry unavailable"))?;
        let mut owners = vec![];
        for alias in registry.secrets.keys() {
            let repo = registry.repos[alias].clone();
            let lock = github::lock(&repo.state.join("serve.lock"), true)?;
            owners.push((repo, lock));
        }
        for (repo, lock) in owners {
            registry.start(repo, lock)?;
        }
    }
    eprintln!("ZipCI listening on {}", listener.local_addr()?);
    let stopped = async {
        while app
            .registry
            .lock()
            .is_ok_and(|reg| !reg.workers.iter().any(thread::JoinHandle::is_finished))
        {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let result = tokio::select! {
        result=axum::serve(listener,super::routes(app.clone()))=>result.map_err(anyhow::Error::from),
        _=term.recv()=>Ok(()),
        _=interrupt.recv()=>Ok(()),
        _=stopped=>Err(anyhow::anyhow!("repository worker exited")),
    };
    STOP.store(true, Ordering::Relaxed);
    let mut ok = true;
    let threads = std::mem::take(
        &mut app
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .workers,
    );
    for worker in threads {
        worker.thread().unpark();
        ok &= matches!(worker.join(), Ok(Ok(())));
    }
    ensure!(ok, "repository worker failed");
    result
}

impl super::Registry {
    pub(super) fn start(
        &mut self,
        repo: std::sync::Arc<github::Config>,
        lock: std::fs::File,
    ) -> Result<()> {
        ensure!(!STOP.load(Ordering::Relaxed), "server shutting down");
        self.workers.push(thread::Builder::new().spawn(move || {
            let _guard = lock;
            repo.worker()
        })?);
        Ok(())
    }
}
