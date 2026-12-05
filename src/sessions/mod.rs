//! tmux and Claude Code sessions (docs/PLAN.md section 8). This file is owned by WP0; `tmux.rs`
//! and `claude.rs` by WP5.
//!
//! Kill policy for Claude sessions (owner decision 7): graceful exit first, then `SIGTERM`, then
//! `tmux kill-pane`. Every signal is preceded by a re-check on the host that the pid still has
//! the start time the probe recorded.

pub mod claude;
pub mod tmux;

use serde::{Deserialize, Serialize};

use crate::transport::TransportError;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("no such session: {0}")]
    NotFound(String),
    /// The pid's start time changed since the probe; the process is not the one listed.
    #[error("pid {0} no longer matches the listed session")]
    PidMismatch(u32),
    #[error("session is not in tmux; attach not offered")]
    NotAttachable,
    #[error("host is monitor-only")]
    MonitorOnly,
    /// The operation is not available for this host or session (e.g. killing a Claude session
    /// on a Windows host in v1).
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("remote command failed: {0}")]
    Remote(String),
}

/// One step of a kill plan, executed in order until the target is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum KillStep {
    /// Ask Claude Code to exit (in tmux: send `/exit` + Enter to the pane), then wait.
    Graceful { pane: Option<String>, wait_s: u32 },
    /// `kill -TERM <pid>` after a start-time re-check, then wait.
    Term { pid: u32, wait_s: u32 },
    /// `kill -KILL <pid>` (only outside tmux, after `Term`).
    Kill { pid: u32 },
    /// `tmux kill-pane -t <target>`.
    KillPane { target: String },
    /// `tmux kill-session -t <name>` (the pane was the session's only pane).
    KillSession { name: String },
}
