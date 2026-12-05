//! Web UI and JSON API (docs/PLAN.md sections 7 and 11). Owned by WP12, which may add submodules
//! here and the static assets under `web/` (embedded with `include_str!`).
//!
//! v1 binds loopback only (owner decision 10): a non-loopback bind is refused. GET is open on
//! loopback; every POST needs the per-process CSRF token embedded in the page; every request is
//! checked for `Host`, every POST for `Origin`.
//!
//! Layout: `api` (JSON handlers, error mapping), `guard` (Host / Origin / CSRF checks and
//! security headers), `live` (SSE stream and polling-client leases), `assets` (embedded page).
//!
//! Client presence: each open SSE stream holds a `Core::client_attached()` guard for its
//! lifetime. A page in polling mode sends `X-BW-Client: <id>` on its requests; each id holds a
//! guard until it has not been seen for `LEASE_TTL`.

mod api;
mod assets;
mod guard;
mod live;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use tokio::sync::watch;

use crate::core::Core;
use crate::error::{Error, Result};

pub use guard::{CSRF_HEADER, allowed_hosts};
pub use live::{CLIENT_HEADER, LEASE_TTL};

/// Largest accepted request body (job requests are a few dozen bytes).
pub const BODY_MAX: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct WebOpts {
    pub bind: SocketAddr,
    /// For the later non-loopback mode; ignored on loopback.
    pub token_file: Option<PathBuf>,
    /// Per-process CSRF token (random, 32 bytes hex).
    pub csrf_token: String,
}

impl WebOpts {
    /// Options for `bind` with a fresh random CSRF token.
    pub fn new(bind: SocketAddr) -> Self {
        Self {
            bind,
            token_file: None,
            csrf_token: new_csrf_token(),
        }
    }
}

/// 32 random bytes, hex encoded.
pub fn new_csrf_token() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Shared handler state.
#[derive(Clone)]
pub(crate) struct AppState {
    pub core: Arc<Core>,
    pub leases: Arc<live::Leases>,
    pub shutdown: watch::Receiver<bool>,
    pub page: Arc<str>,
    /// Keeps the shutdown sender of `router()` alive (never fired there).
    _keep: Option<Arc<watch::Sender<bool>>>,
}

/// All routes (`/`, `/api/...`) with security middleware; testable with `tower::ServiceExt`.
pub fn router(core: Arc<Core>, opts: WebOpts) -> axum::Router {
    let (tx, rx) = watch::channel(false);
    build(core, opts, rx, Some(Arc::new(tx))).0
}

fn build(
    core: Arc<Core>,
    opts: WebOpts,
    shutdown: watch::Receiver<bool>,
    keep: Option<Arc<watch::Sender<bool>>>,
) -> (Router, Arc<live::Leases>) {
    let guard = Arc::new(guard::Guard::new(opts.bind, &opts.csrf_token));
    let leases = Arc::new(live::Leases::new(core.clone()));
    let state = AppState {
        leases: leases.clone(),
        core,
        shutdown,
        page: assets::page(&opts.csrf_token).into(),
        _keep: keep,
    };
    let api = Router::new()
        // reads
        .route("/status", get(api::status))
        .route("/snapshot", get(api::snapshot))
        .route("/events", get(live::events))
        .route("/hosts", get(api::hosts))
        .route("/hosts/{h}", get(api::host))
        .route("/hosts/{h}/freshness", get(api::host_freshness))
        .route("/hosts/{h}/repos", get(api::host_repos))
        .route("/freshness", get(api::freshness_all))
        .route("/tmux", get(api::tmux))
        .route("/recipes", get(api::recipes))
        .route("/config/hosts", get(api::config_hosts))
        .route("/jobs", get(api::jobs).post(api::submit_job))
        .route("/jobs/{id}", get(api::job))
        .route("/jobs/{id}/log", get(api::job_log))
        .route("/sessions/{h}/tmux/{name}/attach", get(api::attach_tmux))
        .route("/sessions/{h}/claude/{pid}/attach", get(api::attach_claude))
        // actions (POST: Origin and CSRF checked by the guard)
        .route("/jobs/prune", post(api::prune_jobs))
        .route("/jobs/{id}/cancel", post(api::cancel_job))
        .route("/vms/{h}/{adapter}/{vm}/{op}", post(api::vm_action))
        .route("/sessions/{h}/tmux/{name}/kill", post(api::kill_tmux))
        .route("/sessions/{h}/claude/{pid}/kill", post(api::kill_claude))
        .route("/refresh", post(api::refresh))
        .route("/hosts/check", post(api::check_hosts))
        .route("/doctor", post(api::doctor))
        .fallback(api::api_not_found);
    let app = Router::new()
        .route("/", get(assets::index))
        .route("/app.js", get(assets::app_js))
        .route("/style.css", get(assets::style_css))
        .nest("/api", api)
        .fallback(assets::not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            live::touch_lease,
        ))
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .layer(axum::middleware::from_fn_with_state(guard, guard::check))
        .with_state(state);
    (app, leases)
}

/// Validate the bind, start background polling and serve until Ctrl-C or SIGTERM.
pub async fn serve(core: Arc<Core>, bind: SocketAddr, token_file: Option<PathBuf>) -> Result<()> {
    check_bind(bind)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let local = listener.local_addr()?;
    let handles = core.start_background()?;
    let opts = WebOpts {
        bind: local,
        token_file,
        csrf_token: new_csrf_token(),
    };
    let (tx, rx) = watch::channel(false);
    let (app, leases) = build(core.clone(), opts, rx.clone(), None);
    let reaper = tokio::spawn(live::reap_loop(leases, rx));
    tracing::info!(%local, "web server listening");
    eprintln!("buildwatch: serving on http://{local}/ (Ctrl-C to stop)");
    let shutdown = async move {
        stop_signal().await;
        let _ = tx.send(true);
    };
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    core.shutdown();
    let _ = reaper.await;
    for h in handles {
        let _ = h.await;
    }
    served.map_err(Error::Io)
}

/// Ctrl-C, or SIGTERM on Unix (so `kill` stops `serve` cleanly and removes `jobs.sock`).
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// v1: loopback only (owner decision 10). Token auth ships later with non-loopback binds.
pub fn check_bind(bind: SocketAddr) -> Result<()> {
    if bind.ip().is_loopback() {
        Ok(())
    } else {
        Err(Error::Refused(format!(
            "web bind {bind} is not loopback; only loopback binds are supported in v1"
        )))
    }
}
