//! System `ssh` transport with ControlMaster (docs/PLAN.md section 3). Owned by WP1.
//!
//! Every local process is spawned with an argv (no local shell). The remote command is a single
//! string built only by `quote::host_remote_argv` (`quote::remote_argv` plus the host's
//! `path_prepend`). buildwatch never stores keys or passwords:
//! `BatchMode=yes` means a host that needs a prompt fails fast instead of hanging.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::quote::{host_remote_argv, sh_quote};
use super::{Output, RemoteCmd, Transport, TransportError};
use crate::config::HostCfg;
use crate::model::limits;

/// stderr is only used for error messages; keep a small cap.
const STDERR_MAX: usize = 64 * 1024;

/// Spawns `ssh` via `tokio::process::Command` with argv only:
/// `-o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=10 -o ServerAliveCountMax=2
///  -o ControlMaster=auto -o ControlPath=<control_dir>/%C -o ControlPersist=120 <dest> -- <quoted>`.
/// On a Windows client ControlMaster options are omitted.
#[derive(Debug, Clone)]
pub struct SshTransport {
    control_dir: PathBuf,
    ssh_program: PathBuf,
    max_output: usize,
}

impl SshTransport {
    /// Creates `control_dir` with mode `0700` (via `crate::fsutil::ensure_private_dir`).
    pub fn new(control_dir: PathBuf) -> Result<Self, TransportError> {
        crate::fsutil::ensure_private_dir(&control_dir).map_err(|e| {
            TransportError::Io(format!(
                "control dir {}: {e}",
                control_dir.to_string_lossy()
            ))
        })?;
        Ok(Self {
            control_dir,
            ssh_program: PathBuf::from("ssh"),
            max_output: limits::PROBE_OUTPUT_MAX,
        })
    }

    /// Override the ssh binary (tests point this at a stub script).
    pub fn with_program(self, ssh_program: PathBuf) -> Self {
        Self {
            ssh_program,
            ..self
        }
    }

    /// Override the stdout cap (default `limits::PROBE_OUTPUT_MAX`).
    pub fn with_max_output(self, max_output: usize) -> Self {
        Self { max_output, ..self }
    }

    /// Full local argv for one invocation (without the program name): common options, per-host
    /// `proxy_jump`/`port`/`user`/`ssh_args`, destination, `--`, then the quoted remote string.
    /// `tty` adds `-t` (attach).
    pub fn ssh_argv(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        tty: bool,
    ) -> Result<Vec<String>, TransportError> {
        let remote = host_remote_argv(host, cmd)?;
        let mut a: Vec<String> = [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ServerAliveInterval=10",
            "-o",
            "ServerAliveCountMax=2",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if !cfg!(windows) {
            a.push("-o".into());
            a.push("ControlMaster=auto".into());
            a.push("-o".into());
            a.push(format!("ControlPath={}", self.control_path_value()?));
            a.push("-o".into());
            a.push("ControlPersist=120".into());
        }
        if tty {
            a.push("-t".into());
        }
        a.extend(host_args(host)?);
        a.push(remote);
        Ok(a)
    }

    /// `<control_dir>/%C` as an ssh option value: `%` escaped, quoted if it has spaces.
    fn control_path_value(&self) -> Result<String, TransportError> {
        let dir = self.control_dir.to_string_lossy();
        if dir.contains('"') || dir.chars().any(char::is_control) {
            return Err(TransportError::Io(
                "control dir path contains a quote or control character".into(),
            ));
        }
        let p = format!("{}/%C", dir.replace('%', "%%"));
        Ok(if p.contains(char::is_whitespace) {
            format!("\"{p}\"")
        } else {
            p
        })
    }

    async fn run(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        if !host.enabled {
            return Err(TransportError::Unavailable(format!(
                "host {} is disabled",
                host.id
            )));
        }
        let args = self.ssh_argv(host, cmd, false)?;
        let start = Instant::now();
        let mut child = tokio::process::Command::new(&self.ssh_program)
            .args(&args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| TransportError::Spawn(e.to_string()))?;

        let child_in = child.stdin.take();
        let out = child.stdout.take();
        let err = child.stderr.take();
        let max = self.max_output;
        let work = async {
            let write = async {
                if let (Some(mut w), Some(data)) = (child_in, stdin) {
                    // The remote side may exit before reading everything; that is not an error
                    // of the transport.
                    let _ = w.write_all(data).await;
                    let _ = w.shutdown().await;
                }
            };
            let ((), o, e) =
                tokio::join!(write, read_capped(out, max), read_capped(err, STDERR_MAX));
            let status = child.wait().await;
            (status, o, e)
        };
        let (status, (stdout, truncated), (stderr, _)) =
            match tokio::time::timeout(timeout, work).await {
                Ok(r) => r,
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(TransportError::Timeout(timeout));
                }
            };
        let status = status.map_err(|e| TransportError::Io(e.to_string()))?;
        let code = status.code();
        if code == Some(255) && looks_like_ssh_failure(&stderr) {
            return Err(TransportError::Connect(ssh_error_line(&stderr)));
        }
        Ok(Output {
            status: code,
            stdout,
            stderr,
            elapsed: start.elapsed(),
            truncated,
        })
    }
}

/// Per-host options, destination and `--`.
fn host_args(host: &HostCfg) -> Result<Vec<String>, TransportError> {
    let mut a = Vec::new();
    if let Some(p) = host.port {
        a.push("-p".into());
        a.push(p.to_string());
    }
    if let Some(u) = &host.user {
        check_ssh_word("user", u)?;
        a.push("-l".into());
        a.push(u.clone());
    }
    if let Some(j) = &host.proxy_jump {
        check_ssh_word("proxy_jump", j)?;
        a.push("-J".into());
        a.push(j.clone());
    }
    a.extend(host.ssh_args.iter().cloned());
    let dest = host.destination();
    check_ssh_word("destination", dest)?;
    a.push(dest.to_string());
    a.push("--".into());
    Ok(a)
}

/// A value that becomes its own ssh argv element must not be readable as an option.
fn check_ssh_word(what: &str, v: &str) -> Result<(), TransportError> {
    if v.is_empty() || v.starts_with('-') || v.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(TransportError::Quote(format!("bad ssh {what}")));
    }
    Ok(())
}

/// Read to EOF, keeping at most `cap` bytes (the rest is drained so the child never blocks).
async fn read_capped<R: AsyncRead + Unpin>(r: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let Some(mut r) = r else {
        return (Vec::new(), false);
    };
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                if n > room {
                    truncated = true;
                }
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    (buf, truncated)
}

/// ssh itself exits 255 on its own failures; a remote command may also exit 255, so the
/// stderr text decides.
fn looks_like_ssh_failure(stderr: &[u8]) -> bool {
    const MARKERS: &[&str] = &[
        "ssh:",
        "connect to host",
        "Connection refused",
        "Connection timed out",
        "Connection closed",
        "Connection reset",
        "Could not resolve hostname",
        "No route to host",
        "Network is unreachable",
        "Permission denied",
        "Host key verification failed",
        "kex_exchange_identification",
        "Operation timed out",
        "mux_client",
        "ProxyJump",
        "Timeout, server",
        "UNPROTECTED PRIVATE KEY",
    ];
    let s = String::from_utf8_lossy(stderr);
    MARKERS.iter().any(|m| s.contains(m))
}

/// Last non-empty stderr line, sanitized and redacted, for the error message.
fn ssh_error_line(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    let line = s
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("ssh exited 255");
    let clean: String = line.chars().filter(|c| !c.is_control()).take(300).collect();
    crate::redact::redact(&clean)
}

/// Quote a word for a local POSIX shell only when it needs it (copyable command lines).
fn local_word(w: &str) -> String {
    let plain = !w.is_empty()
        && w.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'_' | b'-'
                )
        });
    if plain { w.to_string() } else { sh_quote(w) }
}

#[async_trait]
impl Transport for SshTransport {
    async fn exec(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        self.run(host, cmd, None, timeout).await
    }

    async fn exec_stdin(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        self.run(host, cmd, Some(stdin), timeout).await
    }

    fn interactive(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<std::process::ExitStatus, TransportError> {
        if !host.enabled {
            return Err(TransportError::Unavailable(format!(
                "host {} is disabled",
                host.id
            )));
        }
        let args = self.ssh_argv(host, cmd, true)?;
        std::process::Command::new(&self.ssh_program)
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| TransportError::Spawn(e.to_string()))
    }

    /// `ssh -t [host options] <dest> -- '<quoted remote>'`, quoted for a POSIX shell. Without
    /// the BatchMode/ControlMaster options: this is for a person at a terminal.
    fn attach_command_line(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<String, TransportError> {
        let remote = host_remote_argv(host, cmd)?;
        let mut words = vec!["ssh".to_string(), "-t".to_string()];
        words.extend(host_args(host)?);
        words.push(remote);
        Ok(words
            .iter()
            .map(|w| local_word(w))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HostId, Os};

    #[test]
    fn argv_shape() {
        let t = tempfile::tempdir().unwrap();
        let s = SshTransport::new(t.path().join("cm")).unwrap();
        let mut h = HostCfg::new(HostId::new("box").unwrap(), Os::Linux);
        h.ssh_alias = Some("box-alias".into());
        h.proxy_jump = Some("jump".into());
        h.ssh_args = vec!["-o".into(), "IdentitiesOnly=yes".into()];
        let a = s.ssh_argv(&h, &RemoteCmd::new(["uptime"]), false).unwrap();
        let tail: Vec<&str> = a[a.len() - 7..].iter().map(String::as_str).collect();
        assert_eq!(
            tail,
            [
                "-J",
                "jump",
                "-o",
                "IdentitiesOnly=yes",
                "box-alias",
                "--",
                "'uptime'"
            ]
        );
        assert!(a.contains(&"BatchMode=yes".to_string()));
        h.ssh_alias = Some("-oProxyCommand=x".into());
        assert!(s.ssh_argv(&h, &RemoteCmd::new(["uptime"]), false).is_err());
    }

    #[test]
    fn ssh_failure_detection() {
        assert!(looks_like_ssh_failure(
            b"ssh: connect to host x port 22: Connection refused\n"
        ));
        assert!(!looks_like_ssh_failure(b"tool: bad input\n"));
        assert_eq!(ssh_error_line(b"a\n\nlast line\n\n"), "last line");
    }

    #[test]
    fn local_words() {
        assert_eq!(local_word("box"), "box");
        assert_eq!(local_word("'x'"), r"''\''x'\'''");
        assert_eq!(local_word(""), "''");
    }
}
