//! Plain-text tables and value formatting for the CLI. Every string that came from a host is
//! passed through `clean` before it reaches the terminal (no escape-sequence injection).

use std::time::Duration;

use crate::model::{
    ClaudeSession, Freshness, HostView, Job, JobState, Metrics, Reach, Timestamp, TmuxSession, Vm,
    VmState,
};
use crate::state::HostFreshness;

/// Replace control characters (including ESC) with `?` and cap the length at `max` chars.
pub fn clean(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .take(max)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if s.chars().count() > max {
        out.pop();
        out.push('~');
    }
    out
}

/// Left-aligned columns separated by two spaces; no trailing whitespace.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let n = headers.len();
    let mut w: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                s.push_str(c);
            } else {
                let pad = w[i] - c.chars().count();
                s.push_str(c);
                s.push_str(&" ".repeat(pad + 2));
            }
        }
        s.trim_end().to_string() + "\n"
    };
    let mut out = line(headers.to_vec());
    for r in rows {
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    out
}

/// `42s`, `5m`, `3h`, `2d`.
pub fn dur(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// `"5m ago"`; `"-"` for an unknown time (`Timestamp(0)`, e.g. a Claude session found by the
/// process scan, which has no `startedAt`).
pub fn ago(now: Timestamp, t: Timestamp) -> String {
    if t.0 <= 0 {
        return "-".into();
    }
    format!("{} ago", dur(now.since(t)))
}

/// Bytes as GiB with one decimal.
pub fn gib(b: u64) -> String {
    format!("{:.1}G", b as f64 / (1u64 << 30) as f64)
}

pub fn reach(r: &Reach, now: Timestamp) -> String {
    match r {
        Reach::Up { rtt_ms } => format!("up {rtt_ms}ms"),
        Reach::Down { since, .. } => format!("down {}", dur(now.since(*since))),
        Reach::Unknown => "unknown".into(),
    }
}

fn load(m: &Metrics) -> String {
    format!("{:.2}/{}", m.load[0], m.cpus)
}

fn mem(m: &Metrics) -> String {
    let used = m.mem_total.saturating_sub(m.mem_avail);
    format!("{}/{}", gib(used), gib(m.mem_total))
}

/// Root filesystem use (or the first disk if `/` is not reported).
fn disk(m: &Metrics) -> String {
    let d = m.disks.iter().find(|d| d.mount == "/").or(m.disks.first());
    match d {
        Some(d) if d.total > 0 => {
            let pct = (d.total.saturating_sub(d.avail)) * 100 / d.total;
            format!("{pct}% {}", clean(&d.mount, 24))
        }
        _ => "-".into(),
    }
}

/// `fresh`, `unknown`, or e.g. `stale: metrics; no data: vms`.
pub fn freshness(f: &HostFreshness) -> String {
    let all = [
        ("metrics", f.metrics),
        ("builds", f.builds),
        ("tmux", f.tmux),
        ("claude", f.claude),
        ("vms", f.vms),
    ];
    if all.iter().all(|(_, x)| *x == Freshness::Fresh) {
        return "fresh".into();
    }
    if all.iter().all(|(_, x)| *x == Freshness::Unknown) {
        return "unknown".into();
    }
    let pick = |want: Freshness| -> Vec<&str> {
        all.iter()
            .filter(|(_, x)| *x == want)
            .map(|(n, _)| *n)
            .collect()
    };
    let mut parts = Vec::new();
    let stale = pick(Freshness::Stale);
    if !stale.is_empty() {
        parts.push(format!("stale: {}", stale.join(",")));
    }
    let unknown = pick(Freshness::Unknown);
    if !unknown.is_empty() {
        parts.push(format!("no data: {}", unknown.join(",")));
    }
    parts.join("; ")
}

fn count<T>(v: &Option<Vec<T>>) -> String {
    v.as_ref().map_or("-".into(), |v| v.len().to_string())
}

/// `status` host table.
pub fn hosts_table(hosts: &[(HostView, Option<HostFreshness>)], now: Timestamp) -> String {
    let rows: Vec<Vec<String>> = hosts
        .iter()
        .map(|(v, f)| {
            let m = v.metrics.value.as_ref();
            let vms = v.vms.value.as_ref().map_or("-".into(), |vms| {
                let up = vms.iter().filter(|x| x.state == VmState::Running).count();
                format!("{up}/{}", vms.len())
            });
            let mut name = v.id.to_string();
            if v.monitor_only {
                name.push_str(" (mon)");
            }
            vec![
                name,
                format!("{:?}", v.os).to_lowercase(),
                reach(&v.reach, now),
                m.map_or("-".into(), load),
                m.map_or("-".into(), mem),
                m.map_or("-".into(), disk),
                count(&v.builds.value),
                vms,
                count(&v.tmux.value),
                count(&v.claude.value),
                f.as_ref().map_or("-".into(), freshness),
            ]
        })
        .collect();
    table(
        &[
            "HOST", "OS", "REACH", "LOAD", "MEM", "DISK", "BUILDS", "VMS", "TMUX", "CLAUDE", "DATA",
        ],
        &rows,
    )
}

/// Down hosts' last error, one line each.
pub fn down_notes(hosts: &[(HostView, Option<HostFreshness>)], now: Timestamp) -> String {
    let mut out = String::new();
    for (v, _) in hosts {
        if let Reach::Down {
            error, next_try, ..
        } = &v.reach
        {
            let next = if *next_try > now {
                format!(" (next try in {})", dur(next_try.since(now)))
            } else {
                String::new()
            };
            out.push_str(&format!("{}: {}{next}\n", v.id, clean(error, 160)));
        }
    }
    out
}

pub fn state_label(j: &Job) -> String {
    let s = format!("{:?}", j.state).to_lowercase();
    if j.state == JobState::Running && j.waiting_for_lock {
        format!("{s} (waiting for lock)")
    } else {
        match j.exit_code {
            Some(c) if j.state.is_terminal() => format!("{s} ({c})"),
            _ => s,
        }
    }
}

pub fn jobs_table(jobs: &[Job], now: Timestamp) -> String {
    let rows: Vec<Vec<String>> = jobs
        .iter()
        .map(|j| {
            let took = match (j.started_at, j.ended_at) {
                (Some(s), Some(e)) => dur(e.since(s)),
                (Some(s), None) => dur(now.since(s)),
                _ => "-".into(),
            };
            vec![
                j.id.to_string(),
                j.host.to_string(),
                clean(&j.recipe, 60),
                j.repo.as_deref().map_or("-".into(), |r| clean(r, 40)),
                state_label(j),
                ago(now, j.queued_at),
                took,
                j.note.as_deref().map_or(String::new(), |n| clean(n, 80)),
            ]
        })
        .collect();
    table(
        &[
            "ID", "HOST", "RECIPE", "REPO", "STATE", "QUEUED", "TOOK", "NOTE",
        ],
        &rows,
    )
}

pub fn tmux_table(rows: &[(String, TmuxSession)], now: Timestamp) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|(h, s)| {
            vec![
                h.clone(),
                clean(&s.name, 64),
                s.windows.to_string(),
                if s.attached { "yes" } else { "no" }.into(),
                ago(now, s.created),
            ]
        })
        .collect();
    table(
        &["HOST", "SESSION", "WINDOWS", "ATTACHED", "CREATED"],
        &rows,
    )
}

pub fn claude_table(rows: &[(String, ClaudeSession)], now: Timestamp) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|(h, s)| {
            vec![
                h.clone(),
                s.pid.to_string(),
                s.name.as_deref().map_or("-".into(), |n| clean(n, 40)),
                s.status.as_deref().map_or("-".into(), |n| clean(n, 20)),
                s.tmux.as_deref().map_or("-".into(), |n| clean(n, 40)),
                ago(now, s.started),
                clean(&s.cwd, 80),
            ]
        })
        .collect();
    table(
        &["HOST", "PID", "NAME", "STATUS", "TMUX", "STARTED", "CWD"],
        &rows,
    )
}

pub fn vm_table(rows: &[(String, Vm)]) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|(h, v)| {
            let mut caps = Vec::new();
            if v.caps.start {
                caps.push("start");
            }
            if v.caps.stop {
                caps.push("stop");
            }
            if v.caps.status {
                caps.push("status");
            }
            vec![
                h.clone(),
                v.adapter.to_string(),
                clean(&v.name, 64),
                format!("{:?}", v.state).to_lowercase(),
                caps.join(","),
                v.detail.as_deref().map_or(String::new(), |d| clean(d, 80)),
            ]
        })
        .collect();
    table(
        &["HOST", "ADAPTER", "VM", "STATE", "ACTIONS", "DETAIL"],
        &rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_escapes_and_caps() {
        assert_eq!(clean("a\x1b[31mb\n", 80), "a?[31mb?");
        assert_eq!(clean("abcdef", 4), "abc~");
        assert_eq!(clean("abcd", 4), "abcd");
    }

    #[test]
    fn table_aligns_without_trailing_space() {
        let t = table(&["A", "BB"], &[vec!["xyz".into(), "1".into()]]);
        assert_eq!(t, "A    BB\nxyz  1\n");
    }

    #[test]
    fn durations() {
        assert_eq!(dur(Duration::from_secs(59)), "59s");
        assert_eq!(dur(Duration::from_secs(61)), "1m");
        assert_eq!(dur(Duration::from_secs(7200)), "2h");
        assert_eq!(dur(Duration::from_secs(200_000)), "2d");
    }

    #[test]
    fn unknown_time_is_a_dash() {
        let now = Timestamp(1_796_200_000_000);
        assert_eq!(ago(now, Timestamp(0)), "-");
        assert_eq!(ago(now, Timestamp(1_796_199_940_000)), "1m ago");
    }
}
