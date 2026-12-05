//! gantt-swarm-tracker exporter: appends events to `<dir>/events/<agentId>.jsonl` per its
//! PROTOCOL.md. Owned by WP9.
//!
//! One line per state change: `{"t","agent","state","pct","msg"}`, the same shape the tracker's
//! own `gantt-track` writes. `dir` is the tracker directory (the repo's `.tracker/`). The agent is
//! `agent_id` when configured, otherwise the job id (one Gantt bar per job). The file name is the
//! agent id with characters outside `[A-Za-z0-9_.-]` replaced by `_`, as the tracker does.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::json;
use time::OffsetDateTime;
use time::macros::format_description;

use super::{ExportError, Exporter};
use crate::config::GanttCfg;
use crate::model::{Job, JobState, Timestamp};
use crate::paths::expand_local_tilde;
use crate::redact::{strip_control, truncate_chars};

const NAME: &str = "gantt";
/// The tracker truncates messages at 2000 chars.
const MSG_MAX: usize = 2000;

#[derive(Debug)]
pub struct Gantt {
    cfg: GanttCfg,
    warned: AtomicBool,
}

/// Gantt event state and percentage for a job.
pub fn gantt_state(job: &Job) -> (&'static str, Option<u8>) {
    match job.state {
        JobState::Queued | JobState::Cancelling => ("note", None),
        JobState::Starting => ("start", Some(0)),
        JobState::Running if job.waiting_for_lock => ("blocked", None),
        JobState::Running => ("progress", None),
        JobState::Succeeded => ("done", Some(100)),
        JobState::Failed | JobState::Cancelled | JobState::Lost => ("failed", None),
    }
}

/// When the change happened, from the job's own timestamps.
fn event_time(job: &Job) -> Timestamp {
    match job.state {
        JobState::Queued => job.queued_at,
        JobState::Starting | JobState::Running | JobState::Cancelling => {
            job.started_at.unwrap_or(job.queued_at)
        }
        _ => job.ended_at.or(job.started_at).unwrap_or(job.queued_at),
    }
}

/// `2026-01-01T00:00:05.000Z`.
pub fn iso_ms(t: Timestamp) -> Result<String, ExportError> {
    let fmt =
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(t.millis()) * 1_000_000)
        .ok()
        .and_then(|d| d.format(&fmt).ok())
        .ok_or_else(|| Gantt::fail(format!("timestamp out of range: {}", t.millis())))
}

/// Tracker-compatible file stem: `[^\w.-]` -> `_`, and never a dot file.
pub fn file_stem(agent: &str) -> String {
    let s: String = agent
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s.starts_with('.') {
        format!("_{s}")
    } else {
        s
    }
}

fn message(job: &Job) -> String {
    let state = match job.state {
        JobState::Queued => "queued",
        JobState::Starting => "starting",
        JobState::Running if job.waiting_for_lock => "waiting for lock",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Cancelling => "cancelling",
        JobState::Cancelled => "cancelled",
        JobState::Lost => "lost",
    };
    let mut m = format!("{} on {}", job.recipe, job.host);
    if let Some(r) = &job.repo {
        m.push_str(&format!(" ({r})"));
    }
    m.push_str(&format!(" [{}]: {state}", job.id));
    if let Some(c) = job.exit_code {
        m.push_str(&format!(", exit {c}"));
    }
    if let Some(n) = &job.note {
        m.push_str(": ");
        m.push_str(n);
    }
    truncate_chars(&strip_control(&m), MSG_MAX)
}

impl Gantt {
    pub fn new(cfg: GanttCfg) -> Self {
        Self {
            cfg,
            warned: AtomicBool::new(false),
        }
    }

    fn fail(message: impl Into<String>) -> ExportError {
        ExportError::Failed {
            exporter: NAME,
            message: message.into(),
        }
    }

    /// The agent id for `job`.
    pub fn agent(&self, job: &Job) -> String {
        match self.cfg.agent_id.as_deref().filter(|s| !s.is_empty()) {
            Some(a) => strip_control(a),
            None => job.id.to_string(),
        }
    }

    /// `<dir>/events/<stem>.jsonl` for `job`.
    pub fn events_file(&self, job: &Job) -> Result<PathBuf, ExportError> {
        let dir = self
            .cfg
            .dir
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Self::fail("dir is not set"))?;
        Ok(expand_local_tilde(dir)?
            .join("events")
            .join(format!("{}.jsonl", file_stem(&self.agent(job)))))
    }

    /// The JSON line for one state change (exposed for tests).
    pub fn event_line(&self, job: &Job) -> Result<String, ExportError> {
        let (state, pct) = gantt_state(job);
        let v = json!({
            "t": iso_ms(event_time(job))?,
            "agent": self.agent(job),
            "state": state,
            "pct": pct,
            "msg": message(job),
        });
        let mut line = serde_json::to_string(&v).map_err(|e| Self::fail(e.to_string()))?;
        line.push('\n');
        Ok(line)
    }

    fn export(&self, job: &Job) -> Result<(), ExportError> {
        let line = self.event_line(job)?;
        let path = self.events_file(job)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // One write of a whole line to an O_APPEND file: concurrent writers do not interleave.
        crate::fsutil::append_private(&path, line.as_bytes())?;
        Ok(())
    }
}

#[async_trait]
impl Exporter for Gantt {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn job_changed(&self, job: &Job) -> Result<(), ExportError> {
        let r = self.export(job);
        if let Err(e) = &r {
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(exporter = NAME, error = %e, "export failed (further failures logged at debug)");
            } else {
                tracing::debug!(exporter = NAME, error = %e, "export failed");
            }
        }
        r
    }
}
