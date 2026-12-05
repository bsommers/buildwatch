//! JSON handlers: one route per `Core` read and action (docs/PLAN.md section 11).
//!
//! Every name in a path or body is validated (`HostId`, `JobId`, `AdapterId`, identifiers) and
//! then checked by `Core` against config and the current snapshot. Errors are
//! `{"error": "<message>"}` with a status derived from the error kind.

use std::str::FromStr;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::AppState;
use crate::config::ConfigError;
use crate::error::Error;
use crate::jobs::JobError;
use crate::model::{AdapterId, HostId, JobClass, JobId, JobRequest, Os, SessionRef, VmOp, limits};
use crate::sessions::SessionError;
use crate::vm::VmError;

pub(crate) struct ApiError(Error);

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self(e)
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

fn usage(msg: impl Into<String>) -> ApiError {
    ApiError(Error::Usage(msg.into()))
}

/// HTTP status for a `Core` error.
pub(crate) fn status_of(e: &Error) -> StatusCode {
    match e {
        Error::NotFound { .. }
        | Error::Config(
            ConfigError::UnknownHost(_)
            | ConfigError::UnknownRecipe(_)
            | ConfigError::UnknownRepo(_),
        )
        | Error::Job(JobError::UnknownJob(_))
        | Error::Session(SessionError::NotFound(_))
        | Error::Vm(VmError::UnknownVm(_)) => StatusCode::NOT_FOUND,
        Error::Usage(_)
        | Error::Ident(_)
        | Error::Config(_)
        | Error::Vm(VmError::InvalidName(_)) => StatusCode::BAD_REQUEST,
        Error::Refused(_)
        | Error::Job(JobError::MonitorOnly(_) | JobError::BadState { .. })
        | Error::Session(
            SessionError::MonitorOnly
            | SessionError::Unsupported(_)
            | SessionError::NotAttachable
            | SessionError::PidMismatch(_),
        )
        | Error::Vm(VmError::Unsupported(_) | VmError::NotAllowed { .. }) => StatusCode::CONFLICT,
        Error::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
        Error::Transport(t) if t.is_unreachable() => StatusCode::SERVICE_UNAVAILABLE,
        Error::Job(JobError::Owner(_)) => StatusCode::SERVICE_UNAVAILABLE,
        Error::Transport(_) | Error::Session(_) | Error::Vm(_) | Error::Job(_) => {
            StatusCode::BAD_GATEWAY
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = status_of(&self.0);
        if status.is_server_error() {
            tracing::info!(error = %self.0, "web request failed");
        }
        (status, Json(json!({ "error": self.0.to_string() }))).into_response()
    }
}

pub(crate) async fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "no such API route" })),
    )
        .into_response()
}

fn host_id(s: &str) -> Result<HostId, ApiError> {
    HostId::new(s).map_err(|e| ApiError(e.into()))
}

fn job_id(s: &str) -> Result<JobId, ApiError> {
    JobId::new(s).map_err(|e| ApiError(e.into()))
}

fn pid(s: &str) -> Result<u32, ApiError> {
    s.parse::<u32>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| usage(format!("invalid pid {:?}", truncate(s))))
}

fn truncate(s: &str) -> String {
    s.chars().take(40).collect()
}

fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    q.map(|Query(v)| v)
        .map_err(|e| usage(format!("bad query: {}", e.body_text())))
}

fn opt_host(h: Option<String>) -> Result<Option<HostId>, ApiError> {
    h.filter(|s| !s.is_empty()).map(|s| host_id(&s)).transpose()
}

#[derive(Deserialize)]
pub(crate) struct HostQuery {
    host: Option<String>,
}

// ----- reads ---------------------------------------------------------------------------------

pub(crate) async fn status(State(s): State<AppState>) -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "now": s.core.now(),
        "job_owner": s.core.is_job_owner(),
        "clients": s.core.clients(),
        "polling_paused": s.core.polling_paused(),
        "log_chunk_max": limits::LOG_CHUNK_MAX,
    }))
}

pub(crate) async fn snapshot(State(s): State<AppState>) -> ApiResult<crate::model::Snapshot> {
    Ok(Json(s.core.snapshot().await?))
}

pub(crate) async fn hosts(State(s): State<AppState>) -> ApiResult<Vec<crate::model::HostView>> {
    Ok(Json(s.core.hosts(None)?))
}

pub(crate) async fn host(
    State(s): State<AppState>,
    Path(h): Path<String>,
) -> ApiResult<crate::model::HostView> {
    Ok(Json(s.core.host(&host_id(&h)?)?))
}

pub(crate) async fn host_freshness(
    State(s): State<AppState>,
    Path(h): Path<String>,
) -> ApiResult<crate::state::HostFreshness> {
    Ok(Json(s.core.freshness(&host_id(&h)?)?))
}

pub(crate) async fn host_repos(
    State(s): State<AppState>,
    Path(h): Path<String>,
) -> ApiResult<Vec<String>> {
    let id = host_id(&h)?;
    s.core.config().host(&id).map_err(|e| ApiError(e.into()))?;
    Ok(Json(s.core.repos_for(&id)))
}

pub(crate) async fn freshness_all(State(s): State<AppState>) -> Json<Value> {
    Json(json!(s.core.freshness_all()))
}

#[derive(Deserialize)]
pub(crate) struct TmuxQuery {
    host: Option<String>,
    all: Option<String>,
}

/// `GET /api/tmux[?host=H][&all=1]`: buildwatch's own `bw-<job id>` sessions only with `all`.
pub(crate) async fn tmux(
    State(s): State<AppState>,
    q: Result<Query<TmuxQuery>, QueryRejection>,
) -> ApiResult<Value> {
    let q = query(q)?;
    let all = matches!(q.all.as_deref(), Some("1" | "true" | "yes"));
    let host = opt_host(q.host)?;
    Ok(Json(json!(s.core.tmux_sessions(host.as_ref(), all)?)))
}

#[derive(Serialize)]
pub(crate) struct RecipeInfo {
    name: String,
    class: JobClass,
}

/// Recipe names and classes; never argv, cwd or env.
pub(crate) async fn recipes(State(s): State<AppState>) -> Json<Vec<RecipeInfo>> {
    let cfg = s.core.config();
    Json(
        s.core
            .recipes()
            .into_iter()
            .filter_map(|name| {
                let class = cfg.recipe(&name).ok()?.class;
                Some(RecipeInfo { name, class })
            })
            .collect(),
    )
}

#[derive(Serialize)]
pub(crate) struct HostInfo {
    id: HostId,
    os: Os,
    enabled: bool,
    monitor_only: bool,
    vm_adapters: Vec<AdapterId>,
    repos: Vec<String>,
}

/// Configured hosts: names and flags only (no addresses, users, ports or paths).
pub(crate) async fn config_hosts(State(s): State<AppState>) -> Json<Vec<HostInfo>> {
    Json(
        s.core
            .config()
            .hosts
            .values()
            .map(|h| HostInfo {
                id: h.id.clone(),
                os: h.os,
                enabled: h.enabled,
                monitor_only: h.monitor_only,
                vm_adapters: h.vm_adapters.clone(),
                repos: s.core.repos_for(&h.id),
            })
            .collect(),
    )
}

pub(crate) async fn jobs(State(s): State<AppState>) -> ApiResult<Vec<crate::model::Job>> {
    Ok(Json(s.core.jobs().await?))
}

pub(crate) async fn job(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<crate::model::Job> {
    Ok(Json(s.core.job(&job_id(&id)?).await?))
}

#[derive(Deserialize)]
pub(crate) struct LogQuery {
    offset: Option<u64>,
}

/// `GET /api/jobs/{id}/log?offset=N`: at most `LOG_CHUNK_MAX` bytes; follow `next_offset`.
pub(crate) async fn job_log(
    State(s): State<AppState>,
    Path(id): Path<String>,
    q: Result<Query<LogQuery>, QueryRejection>,
) -> ApiResult<crate::model::LogChunk> {
    let offset = query(q)?.offset.unwrap_or(0);
    let mut chunk = s.core.job_log(&job_id(&id)?, offset).await?;
    if chunk.data.len() > limits::LOG_CHUNK_MAX {
        // Defensive: the job layer already caps the bytes it reads.
        let mut end = limits::LOG_CHUNK_MAX;
        while !chunk.data.is_char_boundary(end) {
            end -= 1;
        }
        chunk.data.truncate(end);
    }
    Ok(Json(chunk))
}

fn attach_line(s: &AppState, h: &str, target: SessionRef) -> ApiResult<Value> {
    let cmd = s.core.attach_command_line(&host_id(h)?, &target)?;
    Ok(Json(json!({ "command": cmd })))
}

/// The `ssh -t ...` command to copy (owner decision 9: no browser terminal).
pub(crate) async fn attach_tmux(
    State(s): State<AppState>,
    Path((h, name)): Path<(String, String)>,
) -> ApiResult<Value> {
    attach_line(&s, &h, SessionRef::Tmux { name })
}

pub(crate) async fn attach_claude(
    State(s): State<AppState>,
    Path((h, p)): Path<(String, String)>,
) -> ApiResult<Value> {
    let pid = pid(&p)?;
    attach_line(&s, &h, SessionRef::Claude { pid })
}

// ----- actions -------------------------------------------------------------------------------

/// `POST /api/jobs` with `{host, recipe, repo}`.
pub(crate) async fn submit_job(
    State(s): State<AppState>,
    body: Bytes,
) -> ApiResult<crate::model::Job> {
    let req: JobRequest =
        serde_json::from_slice(&body).map_err(|e| usage(format!("bad job request: {e}")))?;
    Ok(Json(s.core.submit_job(req).await?))
}

pub(crate) async fn cancel_job(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<crate::model::Job> {
    Ok(Json(s.core.cancel_job(&job_id(&id)?).await?))
}

pub(crate) async fn prune_jobs(
    State(s): State<AppState>,
) -> ApiResult<crate::jobs::queue::PruneReport> {
    Ok(Json(s.core.prune_jobs().await?))
}

pub(crate) async fn vm_action(
    State(s): State<AppState>,
    Path((h, adapter, vm, op)): Path<(String, String, String, String)>,
) -> ApiResult<crate::model::VmActionResult> {
    let host = host_id(&h)?;
    let adapter = AdapterId::from_str(&adapter)
        .map_err(|_| usage(format!("unknown adapter {:?}", truncate(&adapter))))?;
    let op = match op.as_str() {
        "start" => VmOp::Start,
        "stop" => VmOp::Stop,
        "status" => VmOp::Status,
        other => return Err(usage(format!("unknown VM op {:?}", truncate(other)))),
    };
    Ok(Json(s.core.vm_action(&host, adapter, &vm, op).await?))
}

pub(crate) async fn kill_tmux(
    State(s): State<AppState>,
    Path((h, name)): Path<(String, String)>,
) -> ApiResult<crate::model::ActionReport> {
    let host = host_id(&h)?;
    Ok(Json(
        s.core
            .kill_session(&host, &SessionRef::Tmux { name })
            .await?,
    ))
}

pub(crate) async fn kill_claude(
    State(s): State<AppState>,
    Path((h, p)): Path<(String, String)>,
) -> ApiResult<crate::model::ActionReport> {
    let host = host_id(&h)?;
    let pid = pid(&p)?;
    Ok(Json(
        s.core
            .kill_session(&host, &SessionRef::Claude { pid })
            .await?,
    ))
}

/// `POST /api/refresh[?host=H]`: probe now.
pub(crate) async fn refresh(
    State(s): State<AppState>,
    q: Result<Query<HostQuery>, QueryRejection>,
) -> ApiResult<Value> {
    let host = opt_host(query(q)?.host)?;
    s.core.refresh(host.as_ref()).await?;
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/hosts/check[?host=H]`: reachability with timing.
pub(crate) async fn check_hosts(
    State(s): State<AppState>,
    q: Result<Query<HostQuery>, QueryRejection>,
) -> ApiResult<Vec<crate::model::HostCheck>> {
    let host = opt_host(query(q)?.host)?;
    Ok(Json(s.core.check_hosts(host.as_ref()).await?))
}

pub(crate) async fn doctor(State(s): State<AppState>) -> Json<Vec<crate::config::CheckFinding>> {
    Json(s.core.doctor().await)
}
