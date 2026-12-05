//! Transport contract (docs/PLAN.md section 3). This file is owned by WP0; `ssh.rs`, `quote.rs`
//! and `fake.rs` are owned by WP1.
//!
//! No front end talks to a `Transport` directly; everything goes through `crate::core::Core`.

pub mod fake;
pub mod quote;
pub mod ssh;

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;

use crate::config::HostCfg;

pub use fake::FakeTransport;
pub use ssh::SshTransport;

/// A command to run on a host. Never a shell string: `quote::remote_argv` is the only function
/// that turns this into the single string ssh hands to the remote shell.
///
/// Remote `~/` handling: a leading `~/` in `cwd` or in any `argv` element is rendered as the
/// host's home directory (`"$HOME"/...` on sh hosts, `$env:USERPROFILE\...` on Windows); no other
/// expansion happens.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteCmd {
    pub argv: Vec<String>,
    /// Working directory; the command fails if it cannot `cd` there.
    pub cwd: Option<String>,
    /// Extra environment for the command. Keys must match `[A-Za-z_][A-Za-z0-9_]*`.
    pub env: BTreeMap<String, String>,
}

impl RemoteCmd {
    pub fn new<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    /// Stable key for fakes and logs: argv elements joined with U+001F, then cwd and env.
    pub fn fingerprint(&self) -> String {
        let mut s = self.argv.join("\u{1f}");
        if let Some(c) = &self.cwd {
            s.push_str("\u{1e}cwd=");
            s.push_str(c);
        }
        for (k, v) in &self.env {
            s.push('\u{1e}');
            s.push_str(k);
            s.push('=');
            s.push_str(v);
        }
        s
    }
}

/// Result of a remote command. A non-zero exit is an `Ok(Output)`, not an error.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    /// Remote exit code; `None` if killed by a signal.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Wall time including connection setup.
    pub elapsed: Duration,
    /// stdout was cut at the transport's cap (`limits::PROBE_OUTPUT_MAX` by default).
    pub truncated: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// ssh could not connect (exit 255 with a connection error, DNS, refused, no route).
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    /// The local `ssh` process could not be started.
    #[error("could not spawn ssh: {0}")]
    Spawn(String),
    /// The command could not be quoted safely (bad identifier, bad env key, NUL byte).
    #[error("refusing to quote command: {0}")]
    Quote(String),
    /// Host is disabled or unsupported for this operation.
    #[error("host unavailable: {0}")]
    Unavailable(String),
    #[error("i/o: {0}")]
    Io(String),
}

impl TransportError {
    /// Connect failures and timeouts mean "host unreachable" (exit code 3, backoff).
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            TransportError::Connect(_) | TransportError::Timeout(_)
        )
    }
}

#[async_trait]
pub trait Transport: Send + Sync + std::fmt::Debug {
    /// Run `cmd` on `host`. argv is quoted by `quote::remote_argv`; never joined raw.
    async fn exec(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        timeout: Duration,
    ) -> Result<Output, TransportError>;

    /// Run with a stdin payload (the probe script is sent this way: `sh -s` /
    /// `powershell -NoProfile -Command -`).
    async fn exec_stdin(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, TransportError>;

    /// Interactive attach: runs `ssh -t` in the foreground, inheriting the terminal, and waits.
    /// The TUI suspends around this call.
    fn interactive(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<std::process::ExitStatus, TransportError>;

    /// The equivalent `ssh -t ...` command line, for the user to copy (web attach in v1).
    fn attach_command_line(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<String, TransportError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable_and_distinguishes() {
        let a = RemoteCmd::new(["tmux", "ls"]);
        let b = RemoteCmd::new(["tmux ls"]);
        assert_ne!(a.fingerprint(), b.fingerprint());
        let c = RemoteCmd::new(["x"]).with_cwd("~/w").with_env("A", "1");
        assert_eq!(c.fingerprint(), "x\u{1e}cwd=~/w\u{1e}A=1");
        assert!(TransportError::Timeout(Duration::from_secs(1)).is_unreachable());
        assert!(!TransportError::Quote("x".into()).is_unreachable());
    }
}
