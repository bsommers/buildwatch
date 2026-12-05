//! tmux sessions: parsing, pid-to-pane mapping, attach and kill. Owned by WP5.
//!
//! Targets handed to tmux are always exact-match (`=name`, `=name:w.p`), so a session that ended
//! between the probe and the action can never resolve to another session by prefix match.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use super::SessionError;
use crate::config::HostCfg;
use crate::model::{ActionReport, Timestamp, TmuxSession, validate_ident};
use crate::probe::types::{ParseError, ProcRow, TmuxPane, section};
use crate::redact::{strip_control, truncate_chars};
use crate::transport::{RemoteCmd, Transport};

/// Format string the probe passes to `tmux list-sessions -F`.
pub const LIST_SESSIONS_FORMAT: &str =
    "#{session_name}\t#{session_windows}\t#{session_attached}\t#{session_created}";
/// Format string the probe passes to `tmux list-panes -a -F`.
pub const LIST_PANES_FORMAT: &str = "#{session_name}\t#{window_index}\t#{pane_index}\t#{pane_pid}";

/// Timeout for one tmux or signal command on a host.
pub(crate) const CMD_TIMEOUT: Duration = Duration::from_secs(10);
/// Max ancestors walked from a pid to a pane (guards against cycles in a corrupt `ps` table).
const MAX_DEPTH: usize = 128;
/// Max chars of remote stderr kept in an error.
const ERR_MAX: usize = 300;

/// Messages tmux prints when there is no server or no session; they mean "no sessions".
fn is_no_server(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.starts_with("no server running")
        || l.starts_with("no sessions")
        || l.starts_with("error connecting to")
        || l.contains("no such file or directory")
}

/// Split a tab-separated line into `(name, a, b, c)`, splitting from the right so a name that
/// contains a tab still parses.
fn split4(line: &str) -> Option<(&str, &str, &str, &str)> {
    let mut f = line.rsplitn(4, '\t');
    let (c, b, a, name) = (f.next()?, f.next()?, f.next()?, f.next()?);
    Some((name, a, b, c))
}

/// Prefix of the detached tmux sessions buildwatch starts for jobs (`bw-<job id>`).
pub const JOB_SESSION_PREFIX: &str = "bw-";

/// The job id of a buildwatch job session (`bw-YYYYMMDD-HHMMSS-xxxx`), or `None` for any other
/// session name. Session listings hide these by default.
pub fn job_session_id(name: &str) -> Option<crate::model::JobId> {
    let id = name.strip_prefix(JOB_SESSION_PREFIX)?;
    let b = id.as_bytes();
    let shape = b.len() == 20
        && b[8] == b'-'
        && b[15] == b'-'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit)
        && b[16..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c));
    if shape {
        crate::model::JobId::new(id).ok()
    } else {
        None
    }
}

/// True for buildwatch's own job sessions (see `job_session_id`).
pub fn is_job_session(name: &str) -> bool {
    job_session_id(name).is_some()
}

/// `sessions` without buildwatch's job sessions, unless `include_jobs`.
pub fn visible_sessions(sessions: &[TmuxSession], include_jobs: bool) -> Vec<TmuxSession> {
    sessions
        .iter()
        .filter(|s| include_jobs || !is_job_session(&s.name))
        .cloned()
        .collect()
}

/// Parse the `tmux_sessions` section. "no server running" is an empty list, not an error.
pub fn parse_sessions(body: &str) -> Result<Vec<TmuxSession>, ParseError> {
    let err = |n: usize, m: &str| ParseError::new(section::TMUX_SESSIONS, format!("line {n}: {m}"));
    let mut out = Vec::new();
    for (i, line) in body.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || is_no_server(line) {
            continue;
        }
        let (name, windows, attached, created) =
            split4(line).ok_or_else(|| err(i + 1, "expected 4 tab-separated fields"))?;
        let windows: u16 = windows
            .trim()
            .parse()
            .map_err(|_| err(i + 1, "bad window count"))?;
        let attached: u32 = attached
            .trim()
            .parse()
            .map_err(|_| err(i + 1, "bad attached count"))?;
        let created: i64 = created
            .trim()
            .parse()
            .map_err(|_| err(i + 1, "bad created time"))?;
        out.push(TmuxSession {
            name: strip_control(name),
            windows,
            attached: attached > 0,
            created: Timestamp::from_secs(created),
        });
    }
    Ok(out)
}

/// Parse the `tmux_panes` section; fills `panes_in_session`.
pub fn parse_panes(body: &str) -> Result<Vec<TmuxPane>, ParseError> {
    let err = |n: usize, m: &str| ParseError::new(section::TMUX_PANES, format!("line {n}: {m}"));
    let mut out = Vec::new();
    for (i, line) in body.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || is_no_server(line) {
            continue;
        }
        let (name, window, pane, pid) =
            split4(line).ok_or_else(|| err(i + 1, "expected 4 tab-separated fields"))?;
        let num = |s: &str, what: &str| -> Result<u32, ParseError> {
            s.trim().parse().map_err(|_| err(i + 1, what))
        };
        out.push(TmuxPane {
            session: strip_control(name),
            window: num(window, "bad window index")?,
            pane: num(pane, "bad pane index")?,
            pane_pid: num(pid, "bad pane pid")?,
            panes_in_session: 0,
        });
    }
    let mut counts: HashMap<String, u32> = HashMap::new();
    for p in &out {
        *counts.entry(p.session.clone()).or_default() += 1;
    }
    for p in &mut out {
        p.panes_in_session = counts[&p.session];
    }
    Ok(out)
}

/// Walk `pid`'s ancestors in `procs` to a pane's `pane_pid`.
pub fn pane_for_pid<'a>(
    pid: u32,
    procs: &[ProcRow],
    panes: &'a [TmuxPane],
) -> Option<&'a TmuxPane> {
    if panes.is_empty() {
        return None;
    }
    let parent: BTreeMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut seen = HashSet::new();
    let mut cur = pid;
    for _ in 0..MAX_DEPTH {
        if cur == 0 || !seen.insert(cur) {
            return None;
        }
        if let Some(p) = panes.iter().find(|p| p.pane_pid == cur) {
            return Some(p);
        }
        cur = *parent.get(&cur)?;
    }
    None
}

/// A tmux session name that is safe to hand to tmux: an identifier without `:` or `.` (tmux
/// itself never creates names containing them; they would be read as window/pane separators).
pub(crate) fn check_session_name(name: &str) -> Result<(), SessionError> {
    if validate_ident(name).is_err() || name.contains([':', '.']) {
        return Err(SessionError::NotFound(format!(
            "tmux session {:?} (not a valid session name)",
            truncate_chars(&strip_control(name), 80)
        )));
    }
    Ok(())
}

/// Exact-match pane target `=session:window.pane`.
pub(crate) fn exact_pane_target(pane: &TmuxPane) -> Result<String, SessionError> {
    check_session_name(&pane.session)?;
    Ok(format!("={}", pane.target()))
}

/// `tmux attach -t <session>` (session name validated with `validate_ident`).
pub fn attach_cmd(session: &str) -> Result<RemoteCmd, SessionError> {
    check_session_name(session)?;
    Ok(RemoteCmd::new([
        "tmux".to_string(),
        "attach-session".into(),
        "-t".into(),
        format!("={session}"),
    ]))
}

/// The `tmux kill-session` command for `session`.
pub(crate) fn kill_session_cmd(session: &str) -> Result<RemoteCmd, SessionError> {
    check_session_name(session)?;
    Ok(RemoteCmd::new([
        "tmux".to_string(),
        "kill-session".into(),
        "-t".into(),
        format!("={session}"),
    ]))
}

/// Run a tmux command; a non-zero exit becomes `SessionError::Remote` with trimmed stderr.
pub(crate) async fn run_tmux(
    t: &dyn Transport,
    host: &HostCfg,
    cmd: &RemoteCmd,
) -> Result<(), SessionError> {
    let out = t.exec(host, cmd, CMD_TIMEOUT).await?;
    if out.success() {
        Ok(())
    } else {
        Err(SessionError::Remote(remote_err(&out.stderr_lossy())))
    }
}

pub(crate) fn remote_err(stderr: &str) -> String {
    let s = strip_control(stderr.trim());
    if s.is_empty() {
        "command failed".into()
    } else {
        truncate_chars(&s, ERR_MAX)
    }
}

/// Kill a whole tmux session that the latest snapshot lists on `host`.
pub async fn kill_session(
    t: &dyn Transport,
    host: &HostCfg,
    session: &str,
) -> Result<ActionReport, SessionError> {
    if host.monitor_only {
        return Err(SessionError::MonitorOnly);
    }
    let cmd = kill_session_cmd(session)?;
    run_tmux(t, host, &cmd).await?;
    Ok(ActionReport {
        ok: true,
        message: format!("killed tmux session {session}"),
        job: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            pgid: pid,
            elapsed_s: 1,
            start: None,
            start_ticks: None,
            args: "x".into(),
            cwd: None,
        }
    }

    #[test]
    fn sessions_parse_and_no_server_is_empty() {
        let s = parse_sessions("main\t3\t1\t1764000000\nbw-1\t1\t0\t1764000100\n").unwrap();
        assert_eq!(s.len(), 2);
        assert!(s[0].attached && !s[1].attached);
        assert_eq!(s[0].created, Timestamp::from_secs(1_764_000_000));
        assert!(
            parse_sessions("no server running on /tmp/tmux-1000/default\n")
                .unwrap()
                .is_empty()
        );
        assert!(parse_sessions("").unwrap().is_empty());
        assert!(parse_sessions("main\t3\t1").is_err());
        assert!(parse_sessions("main\tx\t1\t5").is_err());
    }

    #[test]
    fn panes_count_per_session() {
        let p = parse_panes("a\t0\t0\t10\na\t1\t0\t11\nb\t0\t0\t12\n").unwrap();
        assert_eq!(p[0].panes_in_session, 2);
        assert_eq!(p[2].panes_in_session, 1);
        assert_eq!(p[1].target(), "a:1.0");
        assert!(parse_panes("a\t0\t0").is_err());
    }

    #[test]
    fn ancestor_walk_and_cycles() {
        let panes = parse_panes("s\t0\t0\t10\n").unwrap();
        let procs = vec![
            row(10, 1),
            row(20, 10),
            row(30, 20),
            row(40, 41),
            row(41, 40),
        ];
        assert_eq!(pane_for_pid(30, &procs, &panes).unwrap().pane_pid, 10);
        assert_eq!(pane_for_pid(10, &procs, &panes).unwrap().pane_pid, 10);
        assert!(pane_for_pid(40, &procs, &panes).is_none(), "cycle ends");
        assert!(pane_for_pid(99, &procs, &panes).is_none(), "unknown pid");
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(attach_cmd("main").unwrap().argv[3], "=main");
        for bad in ["", "-x", "a b", "a:b", "a.b", "$(x)"] {
            assert!(attach_cmd(bad).is_err(), "{bad:?}");
        }
    }
}
