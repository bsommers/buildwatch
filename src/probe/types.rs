//! Probe intermediate types shared by WP3 (Unix), WP4 (Windows), WP5 (sessions) and WP7
//! (collector). Owned by WP0.
//!
//! Probe output is a sequence of sections, each introduced by a header line
//! `@@bw section=<name> v=<n>` (docs/PLAN.md section 4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::{BuildProc, ClaudeSession, Metrics, Section, Timestamp, TmuxSession};

/// Section names emitted by `probe/unix.sh` and `probe/windows.ps1`.
pub mod section {
    /// load, cpus, memory, disks.
    pub const METRICS: &str = "metrics";
    /// `pid ppid pgid etimes lstart|args` rows, then `@cwd` and (Linux) `@ticks` lines.
    pub const PROCS: &str = "procs";
    /// Holders of configured lock files.
    pub const LOCKS: &str = "locks";
    /// `tmux list-sessions -F`.
    pub const TMUX_SESSIONS: &str = "tmux_sessions";
    /// `tmux list-panes -a -F`.
    pub const TMUX_PANES: &str = "tmux_panes";
    /// `~/.claude/sessions/<pid>.json` files.
    pub const CLAUDE_FILES: &str = "claude_files";
    /// Fallback process scan: claude pids with cwd and last transcript mtime.
    pub const CLAUDE_PROCS: &str = "claude_procs";
}

/// Header line prefix.
pub const SECTION_MARKER: &str = "@@bw ";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{section}: {message}")]
pub struct ParseError {
    pub section: String,
    pub message: String,
}

impl ParseError {
    pub fn new(section: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            section: section.into(),
            message: message.into(),
        }
    }
}

/// One section as split from probe output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSection {
    pub name: String,
    pub version: u32,
    pub body: String,
}

/// One process row (Unix `ps`, Windows `Get-CimInstance Win32_Process`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    /// Process group; on Windows equal to `pid`.
    pub pgid: u32,
    pub elapsed_s: u64,
    /// Start time as printed by the host; compared verbatim for pid re-checks.
    pub start: Option<String>,
    /// Linux only: start time in clock ticks since boot (`/proc/<pid>/stat` field 22), the
    /// form Claude Code writes as `procStart` in its session files there. The Unix probe
    /// reports it for build-like and Claude processes; `None` elsewhere.
    #[serde(default)]
    pub start_ticks: Option<String>,
    /// Raw argv string (unredacted; redact before display).
    pub args: String,
    /// Working directory when the probe could read it.
    pub cwd: Option<String>,
}

/// One tmux pane (`#{session_name} #{window_index} #{pane_index} #{pane_pid}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxPane {
    pub session: String,
    pub window: u32,
    pub pane: u32,
    pub pane_pid: u32,
    /// Panes in the same session (decides `kill-pane` vs `kill-session`).
    pub panes_in_session: u32,
}

impl TmuxPane {
    /// `session:window.pane`.
    pub fn target(&self) -> String {
        format!("{}:{}.{}", self.session, self.window, self.pane)
    }
}

/// One `~/.claude/sessions/<pid>.json` file, capped at `limits::CLAUDE_FILE_MAX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeFile {
    /// From the file name.
    pub pid: u32,
    pub json: String,
}

/// One claude process from the fallback scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProc {
    pub pid: u32,
    pub cwd: Option<String>,
    /// Newest `~/.claude/projects/<slug>/*.jsonl` mtime.
    pub last_activity: Option<Timestamp>,
}

/// Holder of a configured lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockHolder {
    pub path: String,
    pub pid: u32,
}

/// Parsed sections before assembly. Each field is `Err` if that section was missing or failed
/// to parse; the others are unaffected.
#[derive(Debug, Clone)]
pub struct ProbeParts {
    pub metrics: Result<Metrics, ParseError>,
    pub procs: Result<Vec<ProcRow>, ParseError>,
    pub locks: Result<Vec<LockHolder>, ParseError>,
    pub tmux_sessions: Result<Vec<TmuxSession>, ParseError>,
    pub tmux_panes: Result<Vec<TmuxPane>, ParseError>,
    pub claude_files: Result<Vec<ClaudeFile>, ParseError>,
    pub claude_procs: Result<Vec<ClaudeProc>, ParseError>,
}

/// What one probe run yields for the collector (everything in `HostView` except reach and VMs).
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeReport {
    pub metrics: Section<Metrics>,
    pub builds: Section<Vec<BuildProc>>,
    pub tmux: Section<Vec<TmuxSession>>,
    pub claude: Section<Vec<ClaudeSession>>,
    /// Kept for kill re-checks and pane mapping.
    pub procs: Vec<ProcRow>,
    pub panes: Vec<TmuxPane>,
    /// Section name -> error, for `doctor`.
    pub errors: BTreeMap<String, String>,
}
