//! Scripted transport for tests (docs/PLAN.md section 12). Owned by WP1.
//!
//! Implemented already in WP0 (deviation from the plan) so the Phase 1 work packages that test
//! against it (sessions, VM adapters, jobs) do not wait for WP1. WP1 may extend it but must keep
//! this API.
//!
//! Not `#[cfg(test)]`: every other module's unit tests and `tests/` integration tests use it.

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use super::{Output, RemoteCmd, Transport, TransportError};
use crate::config::HostCfg;
use crate::model::HostId;

/// A scripted reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeReply {
    Output {
        status: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// Sleeps the caller's timeout (tokio time, so paused-time tests see it), then fails with
    /// `TransportError::Timeout`.
    Timeout,
    ConnectFail(String),
    /// Sleep (tokio time) then give the inner reply.
    Delay(Duration, Box<FakeReply>),
}

impl FakeReply {
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        FakeReply::Output {
            status: 0,
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    pub fn exit(status: i32, stderr: impl Into<Vec<u8>>) -> Self {
        FakeReply::Output {
            status,
            stdout: Vec::new(),
            stderr: stderr.into(),
        }
    }
}

/// One recorded invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCall {
    pub host: HostId,
    pub cmd: RemoteCmd,
    pub stdin: Option<Vec<u8>>,
    pub interactive: bool,
}

#[derive(Debug, Clone)]
enum Matcher {
    Exact(String),
    Prefix(Vec<String>),
}

#[derive(Debug)]
struct Rule {
    host: HostId,
    matcher: Matcher,
    /// Consumed front to back; the last one repeats.
    replies: Vec<FakeReply>,
}

/// Replies are keyed by `(host, RemoteCmd::fingerprint())`; repeated `on` calls for the same key
/// queue replies (consumed in order, the last one repeats). `on_prefix` rules match argv
/// prefixes when no exact rule matches. Anything else gets the default reply, or
/// `ConnectFail("no fake reply")` if none is set.
#[derive(Debug, Default)]
pub struct FakeTransport {
    inner: Mutex<FakeState>,
}

#[derive(Debug, Default)]
struct FakeState {
    rules: Vec<Rule>,
    default: Option<FakeReply>,
    calls: Vec<FakeCall>,
}

impl FakeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `reply` for exactly `cmd` on `host`.
    pub fn on(&self, host: &HostId, cmd: &RemoteCmd, reply: FakeReply) -> &Self {
        self.push(host, Matcher::Exact(cmd.fingerprint()), reply);
        self
    }

    /// Queue `reply` for any command on `host` whose argv starts with `prefix`.
    pub fn on_prefix(&self, host: &HostId, prefix: &[&str], reply: FakeReply) -> &Self {
        let p = prefix.iter().map(|s| s.to_string()).collect();
        self.push(host, Matcher::Prefix(p), reply);
        self
    }

    pub fn set_default(&self, reply: FakeReply) -> &Self {
        self.inner.lock().unwrap().default = Some(reply);
        self
    }

    /// All calls so far, in order.
    pub fn calls(&self) -> Vec<FakeCall> {
        self.inner.lock().unwrap().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.inner.lock().unwrap().calls.clear();
    }

    fn push(&self, host: &HostId, matcher: Matcher, reply: FakeReply) {
        let mut st = self.inner.lock().unwrap();
        let same = |r: &Rule| {
            r.host == *host
                && match (&r.matcher, &matcher) {
                    (Matcher::Exact(a), Matcher::Exact(b)) => a == b,
                    (Matcher::Prefix(a), Matcher::Prefix(b)) => a == b,
                    _ => false,
                }
        };
        if let Some(rule) = st.rules.iter_mut().find(|r| same(r)) {
            rule.replies.push(reply);
        } else {
            st.rules.push(Rule {
                host: host.clone(),
                matcher,
                replies: vec![reply],
            });
        }
    }

    /// Record the call and pick the reply.
    fn take(&self, host: &HostCfg, cmd: &RemoteCmd, stdin: Option<&[u8]>, tty: bool) -> FakeReply {
        let mut st = self.inner.lock().unwrap();
        st.calls.push(FakeCall {
            host: host.id.clone(),
            cmd: cmd.clone(),
            stdin: stdin.map(<[u8]>::to_vec),
            interactive: tty,
        });
        let fp = cmd.fingerprint();
        let exact = st
            .rules
            .iter()
            .position(|r| r.host == host.id && matches!(&r.matcher, Matcher::Exact(f) if *f == fp));
        let idx = exact.or_else(|| {
            st.rules.iter().position(|r| {
                r.host == host.id
                    && matches!(&r.matcher, Matcher::Prefix(p)
                        if cmd.argv.len() >= p.len() && cmd.argv[..p.len()] == p[..])
            })
        });
        match idx {
            Some(i) => {
                let replies = &mut st.rules[i].replies;
                if replies.len() > 1 {
                    replies.remove(0)
                } else {
                    replies[0].clone()
                }
            }
            None => st
                .default
                .clone()
                .unwrap_or_else(|| FakeReply::ConnectFail("no fake reply".into())),
        }
    }

    async fn resolve(reply: FakeReply, timeout: Duration) -> Result<Output, TransportError> {
        let mut reply = reply;
        let mut waited = Duration::ZERO;
        loop {
            match reply {
                FakeReply::Delay(d, inner) => {
                    if waited + d > timeout {
                        tokio::time::sleep(timeout.saturating_sub(waited)).await;
                        return Err(TransportError::Timeout(timeout));
                    }
                    tokio::time::sleep(d).await;
                    waited += d;
                    reply = *inner;
                }
                FakeReply::Timeout => {
                    tokio::time::sleep(timeout.saturating_sub(waited)).await;
                    return Err(TransportError::Timeout(timeout));
                }
                FakeReply::ConnectFail(e) => return Err(TransportError::Connect(e)),
                FakeReply::Output {
                    status,
                    stdout,
                    stderr,
                } => {
                    return Ok(Output {
                        status: Some(status),
                        stdout,
                        stderr,
                        elapsed: waited,
                        truncated: false,
                    });
                }
            }
        }
    }
}

#[async_trait]
impl Transport for FakeTransport {
    async fn exec(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        let reply = self.take(host, cmd, None, false);
        Self::resolve(reply, timeout).await
    }

    async fn exec_stdin(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        let reply = self.take(host, cmd, Some(stdin), false);
        Self::resolve(reply, timeout).await
    }

    fn interactive(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<std::process::ExitStatus, TransportError> {
        match self.take(host, cmd, None, true) {
            FakeReply::ConnectFail(e) => Err(TransportError::Connect(e)),
            FakeReply::Timeout => Err(TransportError::Timeout(Duration::ZERO)),
            _ => Ok(success_status()),
        }
    }

    fn attach_command_line(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<String, TransportError> {
        Ok(format!("ssh -t {} -- {}", host.id, cmd.argv.join(" ")))
    }
}

fn success_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostCfg {
        HostCfg::new(HostId::new("buildbox").unwrap(), crate::model::Os::Linux)
    }

    #[tokio::test(start_paused = true)]
    async fn scripted_replies() {
        let f = FakeTransport::new();
        let h = host();
        let ls = RemoteCmd::new(["tmux", "ls"]);
        f.on(&h.id, &ls, FakeReply::ok("a"))
            .on(&h.id, &ls, FakeReply::exit(1, "no server"));
        f.on_prefix(&h.id, &["vm.sh"], FakeReply::ConnectFail("down".into()));
        let t = Duration::from_secs(8);

        let o = f.exec(&h, &ls, t).await.unwrap();
        assert_eq!(o.stdout, b"a");
        let o = f.exec(&h, &ls, t).await.unwrap();
        assert_eq!(o.status, Some(1));
        let o = f.exec(&h, &ls, t).await.unwrap();
        assert_eq!(o.status, Some(1), "last reply repeats");

        let e = f
            .exec(&h, &RemoteCmd::new(["vm.sh", "list"]), t)
            .await
            .unwrap_err();
        assert!(e.is_unreachable());
        let e = f.exec(&h, &RemoteCmd::new(["other"]), t).await.unwrap_err();
        assert_eq!(e, TransportError::Connect("no fake reply".into()));

        f.set_default(FakeReply::Delay(
            Duration::from_secs(20),
            Box::new(FakeReply::ok("")),
        ));
        let e = f
            .exec_stdin(&h, &RemoteCmd::new(["sh", "-s"]), b"script", t)
            .await
            .unwrap_err();
        assert_eq!(e, TransportError::Timeout(t));

        let calls = f.calls();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[5].stdin.as_deref(), Some(&b"script"[..]));
    }
}
