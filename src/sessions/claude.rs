//! Claude Code session detection and kill (docs/PLAN.md section 8). Owned by WP5.
//!
//! Session files are read for listed metadata fields only; `*.key` files and the
//! `messagingSocketPath` target are never read; transcripts are only `stat`ed.
//!
//! Start-time checks (`start_matches`): a session file's `procStart` must match the process the
//! probe sees under that pid, or the file is stale (pid reused):
//! - Linux: `procStart` is the `/proc/<pid>/stat` start ticks; the probe reports the same value
//!   as `ProcRow::start_ticks`, compared exactly.
//! - macOS: `procStart` is `ps -o lstart` text in UTC, while `ProcRow::start` is `lstart` in the
//!   host's local time zone, which the probe does not report. Both are parsed and match when
//!   they differ by a whole number of quarter hours, at most 14 h (every real UTC offset) and
//!   the process looks like Claude Code. A reused pid would have to start at the same second
//!   modulo 15 minutes to be mistaken for the listed process.
//! - Anything else (no ticks from the probe, formats that cannot be compared): the process must
//!   at least look like Claude Code (pid presence plus command line).
//!
//! The session's `proc_start` is then set to the probe's `lstart` value, which is what `kill`
//! re-checks with `LC_ALL=C ps -o lstart= -p <pid>` right before every step.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use serde_json::{Map, Value};

use super::tmux::{self, CMD_TIMEOUT, exact_pane_target, remote_err, run_tmux};
use super::{KillStep, SessionError};
use crate::config::HostCfg;
use crate::model::limits::CLAUDE_FILE_MAX;
use crate::model::{ActionReport, ClaudeSession, ClaudeSource, Timestamp};
use crate::probe::types::{ClaudeFile, ClaudeProc, ProcRow, TmuxPane};
use crate::redact::{strip_control, truncate_chars};
use crate::transport::{RemoteCmd, Transport};

/// Wait after sending `/exit` to the pane.
pub const GRACEFUL_WAIT_S: u32 = 10;
/// Wait after `SIGTERM` before the next step (docs/PLAN.md section 8: `SIGKILL` after 10 s).
pub const TERM_WAIT_S: u32 = 10;
/// Wait after `SIGKILL` or `kill-pane` before reporting the process still alive.
pub const FINAL_WAIT_S: u32 = 5;
/// Poll interval while waiting for the process to exit.
const POLL: Duration = Duration::from_secs(1);
/// Max ancestors walked when deduplicating fallback processes.
const MAX_DEPTH: usize = 128;

/// Build sessions from session files (primary) and the process-scan fallback. Files whose pid is
/// absent from `procs`, or whose `procStart` does not match the process start time, are dropped.
/// Each session is mapped to its tmux pane via `super::tmux::pane_for_pid`.
pub fn sessions_from_probe(
    files: &[ClaudeFile],
    fallback: &[ClaudeProc],
    procs: &[ProcRow],
    panes: &[TmuxPane],
) -> Vec<ClaudeSession> {
    let by_pid: BTreeMap<u32, &ProcRow> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut out: BTreeMap<u32, ClaudeSession> = BTreeMap::new();

    for f in files {
        let Some(mut s) = parse_session_file(f) else {
            continue;
        };
        let Some(row) = by_pid.get(&s.pid) else {
            continue; // stale: the process is gone
        };
        if !start_matches(s.proc_start.as_deref(), row) {
            continue; // stale: the pid was reused by another process
        }
        s.proc_start = row.start.clone();
        out.insert(s.pid, s);
    }

    let listed: BTreeSet<u32> = out.keys().copied().collect();
    for p in fallback {
        if out.contains_key(&p.pid) || descends_from(p.pid, &listed, procs) {
            continue;
        }
        let Some(row) = by_pid.get(&p.pid) else {
            continue;
        };
        let cwd = p.cwd.as_deref().or(row.cwd.as_deref()).unwrap_or("");
        out.insert(
            p.pid,
            ClaudeSession {
                pid: p.pid,
                session_id: String::new(),
                name: None,
                cwd: clean(cwd, 4096),
                status: None,
                // Unknown for a process-scan session.
                started: Timestamp::default(),
                updated: p.last_activity,
                version: None,
                tmux: None,
                proc_start: row.start.clone(),
                source: ClaudeSource::ProcessScan,
            },
        );
    }

    let mut v: Vec<ClaudeSession> = out.into_values().collect();
    for s in &mut v {
        s.tmux = tmux::pane_for_pid(s.pid, procs, panes).map(|p| p.target());
    }
    v
}

/// Parse one session file (listed fields only). `None` if it is not a session object.
pub fn parse_session_file(file: &ClaudeFile) -> Option<ClaudeSession> {
    if file.json.len() > CLAUDE_FILE_MAX {
        return None;
    }
    let v: Value = serde_json::from_str(&file.json).ok()?;
    let o = v.as_object()?;
    if o.get("pid")
        .is_some_and(|p| p.as_u64() != Some(u64::from(file.pid)))
    {
        return None;
    }
    let session_id = str_field(o, "sessionId", 128)?;
    if session_id.is_empty() {
        return None;
    }
    Some(ClaudeSession {
        pid: file.pid,
        session_id,
        name: str_field(o, "name", 200).filter(|s| !s.is_empty()),
        cwd: str_field(o, "cwd", 4096).unwrap_or_default(),
        status: str_field(o, "status", 64),
        started: ms_field(o, "startedAt").unwrap_or_default(),
        updated: ms_field(o, "updatedAt"),
        version: str_field(o, "version", 64),
        tmux: None,
        proc_start: match o.get("procStart") {
            Some(Value::String(s)) => Some(clean(s, 64)),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        },
        source: ClaudeSource::SessionFile,
    })
}

fn clean(s: &str, max: usize) -> String {
    truncate_chars(&strip_control(s), max)
}

fn str_field(o: &Map<String, Value>, k: &str, max: usize) -> Option<String> {
    o.get(k)?.as_str().map(|s| clean(s, max))
}

fn ms_field(o: &Map<String, Value>, k: &str) -> Option<Timestamp> {
    let v = o.get(k)?;
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
        .map(Timestamp::from_millis)
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parse a whitespace-normalised `ps -o lstart` value (`Thu Dec 4 10:00:00 2026`); the weekday
/// is ignored.
fn parse_lstart(s: &str) -> Option<time::PrimitiveDateTime> {
    use time::macros::format_description;
    let (_weekday, rest) = s.split_once(' ')?;
    time::PrimitiveDateTime::parse(
        rest,
        format_description!(
            "[month repr:short] [day padding:none] [hour]:[minute]:[second] [year]"
        ),
    )
    .ok()
}

/// True if two wall-clock times can be the same instant in two time zones: a whole number of
/// quarter hours apart, at most 14 h.
fn tz_apart(a: time::PrimitiveDateTime, b: time::PrimitiveDateTime) -> bool {
    let d = (a - b).whole_seconds().abs();
    d <= 14 * 3600 && d % 900 == 0
}

/// True if `row` is plausibly the process that wrote a file with `proc_start` (see the module
/// docs for the per-OS rules).
fn start_matches(file_start: Option<&str>, row: &ProcRow) -> bool {
    let looks_claude = row.args.to_ascii_lowercase().contains("claude");
    let Some(f) = file_start.map(norm) else {
        return looks_claude;
    };
    // Linux: clock ticks against the probe's `/proc/<pid>/stat` value.
    if is_numeric(&f)
        && let Some(t) = row
            .start_ticks
            .as_deref()
            .map(str::trim)
            .filter(|t| is_numeric(t))
    {
        return f == t;
    }
    let Some(r) = row.start.as_deref().map(norm) else {
        return looks_claude;
    };
    if f == r {
        return true;
    }
    if is_numeric(&f) != is_numeric(&r) {
        // Not comparable (ticks vs lstart without probe ticks): fall back to the command line.
        return looks_claude;
    }
    // Same kind, different text. macOS: UTC vs local `lstart`.
    match (parse_lstart(&f), parse_lstart(&r)) {
        (Some(a), Some(b)) => looks_claude && tz_apart(a, b),
        // Same format, different value: the pid now belongs to another process.
        _ => false,
    }
}

/// True if an ancestor of `pid` (not `pid` itself) is in `set`.
fn descends_from(pid: u32, set: &BTreeSet<u32>, procs: &[ProcRow]) -> bool {
    let parent: BTreeMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut seen = HashSet::new();
    let mut cur = pid;
    for _ in 0..MAX_DEPTH {
        let Some(&pp) = parent.get(&cur) else {
            return false;
        };
        if pp == 0 || !seen.insert(pp) {
            return false;
        }
        if set.contains(&pp) {
            return true;
        }
        cur = pp;
    }
    false
}

/// The kill plan for `session` (owner decision 7): `Graceful`, then `Term`, then `KillPane` (or
/// `KillSession` when the pane is the session's only pane) in tmux; outside tmux `Graceful` is
/// skipped if there is no channel, then `Term`, then `Kill`.
pub fn kill_plan(session: &ClaudeSession, panes: &[TmuxPane]) -> Vec<KillStep> {
    let pane = session
        .tmux
        .as_deref()
        .and_then(|t| panes.iter().find(|p| p.target() == t));
    let term = KillStep::Term {
        pid: session.pid,
        wait_s: TERM_WAIT_S,
    };
    match pane.and_then(|p| exact_pane_target(p).ok().map(|t| (p, t))) {
        Some((p, target)) => {
            let last = if p.panes_in_session <= 1 {
                KillStep::KillSession {
                    name: p.session.clone(),
                }
            } else {
                KillStep::KillPane {
                    target: target.clone(),
                }
            };
            vec![
                KillStep::Graceful {
                    pane: Some(target),
                    wait_s: GRACEFUL_WAIT_S,
                },
                term,
                last,
            ]
        }
        // No control channel outside tmux in v1 (the messaging socket is never touched).
        None => vec![term, KillStep::Kill { pid: session.pid }],
    }
}

/// Parse `session:window.pane`.
fn split_target(t: &str) -> Option<(&str, u32, u32)> {
    let (s, wp) = t.rsplit_once(':')?;
    let (w, p) = wp.split_once('.')?;
    Some((s, w.parse().ok()?, p.parse().ok()?))
}

/// `tmux attach -t <session>` then `select-pane` for the session's pane.
pub fn attach_cmd(session: &ClaudeSession) -> Result<RemoteCmd, SessionError> {
    let t = session.tmux.as_deref().ok_or(SessionError::NotAttachable)?;
    let (s, w, p) = split_target(t).ok_or(SessionError::NotAttachable)?;
    tmux::check_session_name(s)?;
    Ok(RemoteCmd::new([
        "tmux".to_string(),
        "select-window".into(),
        "-t".into(),
        format!("={s}:{w}"),
        ";".into(),
        "select-pane".into(),
        "-t".into(),
        format!("={s}:{w}.{p}"),
        ";".into(),
        "attach-session".into(),
        "-t".into(),
        format!("={s}"),
    ]))
}

/// The re-check command: prints the pid's start time in the same form as the probe's
/// `ProcRow::start` (`ps -o lstart`, C locale); empty output or non-zero exit means gone.
pub fn recheck_cmd(pid: u32) -> RemoteCmd {
    RemoteCmd::new(["ps", "-o", "lstart=", "-p", &pid.to_string()]).with_env("LC_ALL", "C")
}

/// `kill -<sig> <pid>`.
pub fn signal_cmd(sig: &str, pid: u32) -> RemoteCmd {
    RemoteCmd::new(["kill".to_string(), format!("-{sig}"), pid.to_string()])
}

/// Type `/exit` into the pane and press Enter.
pub fn graceful_cmd(target: &str) -> RemoteCmd {
    RemoteCmd::new([
        "tmux",
        "send-keys",
        "-t",
        target,
        "-l",
        "/exit",
        ";",
        "send-keys",
        "-t",
        target,
        "Enter",
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Live {
    /// Still the listed process.
    Same,
    /// No such pid.
    Gone,
    /// The pid now has another start time.
    Other,
}

async fn recheck(
    t: &dyn Transport,
    host: &HostCfg,
    pid: u32,
    expect: &str,
) -> Result<Live, SessionError> {
    let out = t.exec(host, &recheck_cmd(pid), CMD_TIMEOUT).await?;
    let got = norm(&out.stdout_lossy());
    Ok(if !out.success() || got.is_empty() {
        Live::Gone
    } else if got == norm(expect) {
        Live::Same
    } else {
        Live::Other
    })
}

/// Poll until the listed process is gone, up to `wait_s` seconds. True if it exited.
async fn wait_gone(
    t: &dyn Transport,
    host: &HostCfg,
    pid: u32,
    expect: &str,
    wait_s: u32,
) -> Result<bool, SessionError> {
    for _ in 0..wait_s.max(1) {
        tokio::time::sleep(POLL).await;
        if recheck(t, host, pid, expect).await? != Live::Same {
            return Ok(true);
        }
    }
    Ok(false)
}

fn step_label(step: &KillStep) -> &'static str {
    match step {
        KillStep::Graceful { .. } => "/exit",
        KillStep::Term { .. } => "SIGTERM",
        KillStep::Kill { .. } => "SIGKILL",
        KillStep::KillPane { .. } => "tmux kill-pane",
        KillStep::KillSession { .. } => "tmux kill-session",
    }
}

fn report(ok: bool, message: String) -> ActionReport {
    ActionReport {
        ok,
        message,
        job: None,
    }
}

/// Send a signal; "no such process" is not an error (the waiter will see it gone).
async fn send_signal(
    t: &dyn Transport,
    host: &HostCfg,
    sig: &str,
    pid: u32,
) -> Result<(), SessionError> {
    let out = t.exec(host, &signal_cmd(sig, pid), CMD_TIMEOUT).await?;
    let err = out.stderr_lossy();
    if out.success() || err.to_ascii_lowercase().contains("no such process") {
        Ok(())
    } else {
        Err(SessionError::Remote(remote_err(&err)))
    }
}

/// Execute `kill_plan` on `host`, re-checking the pid's start time before each signal.
pub async fn kill(
    t: &dyn Transport,
    host: &HostCfg,
    session: &ClaudeSession,
    panes: &[TmuxPane],
) -> Result<ActionReport, SessionError> {
    if host.monitor_only {
        return Err(SessionError::MonitorOnly);
    }
    if !host.os.is_unix() {
        return Err(SessionError::Unsupported(
            "killing Claude sessions on Windows hosts is not supported in v1".into(),
        ));
    }
    let pid = session.pid;
    let expect = session.proc_start.as_deref().ok_or_else(|| {
        SessionError::Remote(format!(
            "pid {pid}: no start time recorded; refusing to signal"
        ))
    })?;
    match recheck(t, host, pid, expect).await? {
        Live::Same => {}
        Live::Gone => return Ok(report(true, format!("claude pid {pid} already exited"))),
        Live::Other => return Err(SessionError::PidMismatch(pid)),
    }

    let plan = kill_plan(session, panes);
    let mut prev: Option<&KillStep> = None;
    for step in &plan {
        if let Some(p) = prev {
            // Re-check right before the next step; a changed start time means ours is gone.
            if recheck(t, host, pid, expect).await? != Live::Same {
                return Ok(report(
                    true,
                    format!("claude pid {pid} exited after {}", step_label(p)),
                ));
            }
        }
        let wait = match step {
            KillStep::Graceful { pane, wait_s } => match pane {
                Some(target) => {
                    run_tmux(t, host, &graceful_cmd(target)).await?;
                    *wait_s
                }
                None => continue,
            },
            KillStep::Term { pid, wait_s } => {
                send_signal(t, host, "TERM", *pid).await?;
                *wait_s
            }
            KillStep::Kill { pid } => {
                send_signal(t, host, "KILL", *pid).await?;
                FINAL_WAIT_S
            }
            KillStep::KillPane { target } => {
                run_tmux(
                    t,
                    host,
                    &RemoteCmd::new(["tmux", "kill-pane", "-t", target.as_str()]),
                )
                .await?;
                FINAL_WAIT_S
            }
            KillStep::KillSession { name } => {
                run_tmux(t, host, &tmux::kill_session_cmd(name)?).await?;
                FINAL_WAIT_S
            }
        };
        if wait_gone(t, host, pid, expect, wait).await? {
            return Ok(report(
                true,
                format!("claude pid {pid} exited after {}", step_label(step)),
            ));
        }
        prev = Some(step);
    }
    let last = prev.map(step_label).unwrap_or("kill");
    Ok(report(
        false,
        format!("claude pid {pid} still running after {last}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32, start: Option<&str>, args: &str) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            pgid: pid,
            elapsed_s: 5,
            start: start.map(String::from),
            start_ticks: None,
            args: args.into(),
            cwd: None,
        }
    }

    #[test]
    fn start_matching_rules() {
        let r = row(1, 0, Some("Thu Dec  4 10:00:00 2026"), "claude");
        assert!(start_matches(Some("Thu Dec 4 10:00:00 2026"), &r));
        assert!(!start_matches(Some("Thu Dec 4 11:00:30 2026"), &r));
        assert!(
            start_matches(Some("Thu Dec 4 15:00:00 2026"), &r),
            "UTC procStart vs local lstart, 5 h apart"
        );
        assert!(
            start_matches(Some("Thu Dec 4 15:30:00 2026"), &r),
            "half-hour zone"
        );
        assert!(
            !start_matches(Some("Thu Dec 4 15:00:07 2026"), &r),
            "seconds differ"
        );
        assert!(
            !start_matches(Some("Fri Dec 5 01:00:00 2026"), &r),
            "15 h apart"
        );
        assert!(
            start_matches(Some("21126128"), &r),
            "formats differ, args ok"
        );
        let other = row(1, 0, Some("Thu Dec  4 10:00:00 2026"), "bash");
        assert!(!start_matches(Some("21126128"), &other));
        let ticks = row(1, 0, Some("100"), "claude");
        assert!(!start_matches(Some("200"), &ticks));
        assert!(start_matches(None, &row(1, 0, None, "/usr/bin/claude")));
        let tz_other = row(1, 0, Some("Thu Dec  4 10:00:00 2026"), "bash");
        assert!(!start_matches(Some("Thu Dec 4 15:00:00 2026"), &tz_other));
    }

    #[test]
    fn linux_ticks_are_compared_exactly() {
        let mut r = row(1, 0, Some("Thu Dec  4 10:00:00 2026"), "claude");
        r.start_ticks = Some("21126128".into());
        assert!(start_matches(Some("21126128"), &r));
        assert!(!start_matches(Some("21126129"), &r), "pid reused");
        // Without probe ticks the old fallback (command line) applies.
        r.start_ticks = None;
        assert!(start_matches(Some("21126129"), &r));
        // Malformed ticks from the probe are ignored.
        r.start_ticks = Some("x".into());
        assert!(start_matches(Some("21126129"), &r));
    }

    #[test]
    fn target_split() {
        assert_eq!(split_target("main:1.2"), Some(("main", 1, 2)));
        assert_eq!(split_target("main"), None);
        assert_eq!(split_target("main:x.2"), None);
    }
}
