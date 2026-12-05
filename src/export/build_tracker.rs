//! build-tracker exporter: `python3 <track_py> set <id> <state> <note>` with argv (no shell).
//! Owned by WP9.
//!
//! `track.py set` refuses unknown task ids, so on that error the task is added once
//! (`track.py add <id> <title>`) and the `set` is retried. Every run is bounded by a timeout and
//! the child is killed on drop, so a hung tracker can never hold up the queue.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use super::{ExportError, Exporter};
use crate::config::BuildTrackerCfg;
use crate::model::{Job, JobState};
use crate::paths::expand_local_tilde;
use crate::redact::{strip_control, truncate_chars};

/// Default limit for one `track.py` run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Max chars of the note passed to `track.py`.
const NOTE_MAX: usize = 500;
const NAME: &str = "build-tracker";

#[derive(Debug)]
pub struct BuildTracker {
    cfg: BuildTrackerCfg,
    timeout: Duration,
    warned: AtomicBool,
}

/// track.py state for a job state (`pending|running|done|failed`).
pub fn track_state(s: JobState) -> &'static str {
    match s {
        JobState::Queued => "pending",
        JobState::Starting | JobState::Running | JobState::Cancelling => "running",
        JobState::Succeeded => "done",
        JobState::Failed | JobState::Cancelled | JobState::Lost => "failed",
    }
}

fn state_word(s: JobState) -> &'static str {
    match s {
        JobState::Queued => "queued",
        JobState::Starting => "starting",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Cancelling => "cancelling",
        JobState::Cancelled => "cancelled",
        JobState::Lost => "lost",
    }
}

/// Never let a free-text argument start with `-` (argparse would read it as an option).
fn no_dash(s: String) -> String {
    if s.starts_with('-') {
        format!("_{s}")
    } else {
        s
    }
}

/// `<recipe> on <host> (<repo>)`.
fn title(job: &Job) -> String {
    let mut t = format!("{} on {}", job.recipe, job.host);
    if let Some(r) = &job.repo {
        t.push_str(&format!(" ({r})"));
    }
    no_dash(truncate_chars(&strip_control(&t), NOTE_MAX))
}

/// `<title>: <state>[, exit N][, waiting for lock][: note]`.
pub fn note(job: &Job) -> String {
    let mut n = format!("{}: {}", title(job), state_word(job.state));
    if let Some(c) = job.exit_code {
        n.push_str(&format!(", exit {c}"));
    }
    if job.waiting_for_lock && job.state == JobState::Running {
        n.push_str(", waiting for lock");
    }
    if let Some(x) = &job.note {
        n.push_str(": ");
        n.push_str(x);
    }
    no_dash(truncate_chars(
        &strip_control(&n).replace('\n', " "),
        NOTE_MAX,
    ))
}

impl BuildTracker {
    pub fn new(cfg: BuildTrackerCfg) -> Self {
        Self {
            cfg,
            timeout: DEFAULT_TIMEOUT,
            warned: AtomicBool::new(false),
        }
    }

    /// Override the per-run timeout (tests).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn fail(message: impl Into<String>) -> ExportError {
        ExportError::Failed {
            exporter: NAME,
            message: message.into(),
        }
    }

    /// `python3 <track_py> [--dir <dir>]`.
    fn base(&self) -> Result<Vec<String>, ExportError> {
        let py = self
            .cfg
            .track_py
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Self::fail("track_py is not set"))?;
        let mut v = vec![
            "python3".to_string(),
            expand_local_tilde(py)?.to_string_lossy().into_owned(),
        ];
        if let Some(d) = self.cfg.dir.as_deref().filter(|s| !s.is_empty()) {
            v.push("--dir".into());
            v.push(expand_local_tilde(d)?.to_string_lossy().into_owned());
        }
        Ok(v)
    }

    /// The local argv for one state change (exposed for tests).
    pub fn argv(&self, job: &Job) -> Result<Vec<String>, ExportError> {
        let mut v = self.base()?;
        v.extend([
            "set".to_string(),
            job.id.to_string(),
            track_state(job.state).to_string(),
            note(job),
        ]);
        Ok(v)
    }

    /// The `track.py add <id> <title>` argv used when `set` reports an unknown task id.
    pub fn add_argv(&self, job: &Job) -> Result<Vec<String>, ExportError> {
        let mut v = self.base()?;
        v.extend(["add".to_string(), job.id.to_string(), title(job)]);
        Ok(v)
    }

    /// Run argv with the timeout. `Ok((success, stderr))`.
    async fn run(&self, argv: &[String]) -> Result<(bool, String), ExportError> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| Self::fail(format!("spawn {}: {e}", argv[0])))?;
        match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Err(_) => Err(Self::fail(format!("timed out after {:?}", self.timeout))),
            Ok(Err(e)) => Err(e.into()),
            Ok(Ok(out)) => {
                let err = String::from_utf8_lossy(&out.stderr);
                Ok((
                    out.status.success(),
                    truncate_chars(&strip_control(err.trim()), 300),
                ))
            }
        }
    }

    async fn export(&self, job: &Job) -> Result<(), ExportError> {
        let set = self.argv(job)?;
        let (ok, err) = self.run(&set).await?;
        if ok {
            return Ok(());
        }
        if err.contains("unknown task id") {
            let (ok, err) = self.run(&self.add_argv(job)?).await?;
            if !ok {
                return Err(Self::fail(format!("track.py add failed: {err}")));
            }
            let (ok, err) = self.run(&set).await?;
            if ok {
                return Ok(());
            }
            return Err(Self::fail(format!("track.py set failed: {err}")));
        }
        Err(Self::fail(format!("track.py set failed: {err}")))
    }
}

#[async_trait]
impl Exporter for BuildTracker {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn job_changed(&self, job: &Job) -> Result<(), ExportError> {
        let r = self.export(job).await;
        if let Err(e) = &r {
            // Logged once at warn; later failures only at debug.
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(exporter = NAME, error = %e, "export failed (further failures logged at debug)");
            } else {
                tracing::debug!(exporter = NAME, error = %e, "export failed");
            }
        }
        r
    }
}
