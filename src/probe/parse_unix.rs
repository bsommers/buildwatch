//! Section parsers for Linux and macOS probe output. Owned by WP3.
//! tmux sections are parsed by `crate::sessions::tmux` (WP5).
//!
//! Every parser takes the section body as the script prints it (ending in `@end`, see
//! `super::body_lines`) and treats it as untrusted: malformed rows are skipped, a body without
//! its trailer is an error, nothing panics.

use std::collections::{BTreeMap, BTreeSet};

use super::body_lines;
use super::types::{ClaudeFile, ClaudeProc, LockHolder, ParseError, ProcRow, section};
use crate::model::limits::CLAUDE_FILE_MAX;
use crate::model::{Disk, Metrics, Timestamp};

/// Elapsed times above this (100 years) are garbage from a racing `ps` and read as 0.
const ELAPSED_MAX: u64 = 100 * 365 * 24 * 3600;

fn err(sec: &str, msg: impl Into<String>) -> ParseError {
    ParseError::new(sec, msg)
}

/// `loadavg: 0.52 0.48 0.40 2/1234 5678` (Linux) or `loadavg: { 1.23 1.45 1.67 }` (macOS).
fn parse_load(v: &str) -> Option<[f32; 3]> {
    let mut it = v
        .split_whitespace()
        .filter(|t| *t != "{" && *t != "}")
        .map(|t| t.parse::<f32>().ok().filter(|x| x.is_finite() && *x >= 0.0));
    Some([it.next()??, it.next()??, it.next()??])
}

fn parse_cpus(v: &str) -> Option<u16> {
    v.trim().parse::<u16>().ok().filter(|n| *n > 0)
}

/// `df -P -k` rows: `<fs> <1024-blocks> <used> <avail> <capacity%> <mount>`. File system and
/// mount names may contain spaces, so the row is anchored on the four numeric columns.
fn parse_df_row(line: &str) -> Option<(String, Disk)> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let cap = toks.iter().position(|t| {
        t.strip_suffix('%')
            .is_some_and(|n| n == "-" || n.parse::<u32>().is_ok())
    })?;
    if cap < 4 {
        return None;
    }
    let total: u64 = toks[cap - 3].parse().ok()?;
    let avail: u64 = toks[cap - 1].parse().ok()?;
    toks[cap - 2].parse::<u64>().ok()?;
    let fs = toks[..cap - 3].join(" ");
    // Mount is everything after the capacity column, verbatim.
    let cap_tok = toks[cap];
    let after = line
        .find(&format!(" {cap_tok}"))
        .map(|i| i + 1 + cap_tok.len())?;
    let mount = line[after..].trim().to_string();
    if mount.is_empty() {
        return None;
    }
    Some((
        fs,
        Disk {
            mount,
            total: total.saturating_mul(1024),
            avail: avail.saturating_mul(1024),
        },
    ))
}

const PSEUDO_FS: &[&str] = &[
    "tmpfs", "devtmpfs", "devfs", "dev", "run", "udev", "none", "overlay", "efivarfs", "shm",
    "squashfs", "ramfs", "map",
];
const SKIP_MOUNTS: &[&str] = &[
    "/dev",
    "/run",
    "/sys",
    "/proc",
    "/snap",
    "/var/snap",
    "/var/lib/docker",
    "/System/Volumes",
    "/private/var/vm",
];

/// Real, user-relevant file systems only; one entry per device (btrfs subvolumes and bind
/// mounts) and, on macOS, per APFS container (volumes share total and free space).
fn collect_disks(rows: Vec<(String, Disk)>, apfs: bool) -> Vec<Disk> {
    let mut seen_fs = BTreeSet::new();
    let mut seen_space = BTreeSet::new();
    let mut out = Vec::new();
    for (fs, d) in rows {
        let first = fs.split_whitespace().next().unwrap_or("");
        let skip_mount = SKIP_MOUNTS
            .iter()
            .any(|m| d.mount == *m || d.mount.starts_with(&format!("{m}/")));
        if PSEUDO_FS.contains(&first)
            || fs.contains(".AppImage")
            || fs.starts_with("/dev/loop")
            || skip_mount
            || d.total == 0
        {
            continue;
        }
        if !seen_fs.insert(fs) {
            continue;
        }
        if apfs && !seen_space.insert((d.total, d.avail)) {
            continue;
        }
        out.push(d);
    }
    out
}

/// Linux: `/proc/loadavg`, `nproc`, `/proc/meminfo`, `df -P` blocks.
pub fn parse_metrics_linux(body: &str) -> Result<Metrics, ParseError> {
    let s = section::METRICS;
    let lines = body_lines(s, body)?;
    let mut load = None;
    let mut cpus = None;
    let mut mem: BTreeMap<&str, u64> = BTreeMap::new();
    let mut disks = Vec::new();
    let mut in_df = false;
    for line in lines {
        if line.starts_with("Filesystem") {
            in_df = true;
            continue;
        }
        if in_df {
            if let Some(r) = parse_df_row(line) {
                disks.push(r);
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k {
            "loadavg" => load = parse_load(v),
            "ncpu" => cpus = parse_cpus(v),
            "MemTotal" | "MemAvailable" | "MemFree" | "Buffers" | "Cached" => {
                let kb = v
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u64>().ok());
                if let Some(kb) = kb {
                    mem.insert(k, kb.saturating_mul(1024));
                }
            }
            _ => {}
        }
    }
    let load = load.ok_or_else(|| err(s, "no load average"))?;
    let cpus = cpus.ok_or_else(|| err(s, "no cpu count"))?;
    let mem_total = *mem.get("MemTotal").ok_or_else(|| err(s, "no MemTotal"))?;
    // Kernels before 3.14 have no MemAvailable.
    let mem_avail = match mem.get("MemAvailable") {
        Some(v) => *v,
        None => ["MemFree", "Buffers", "Cached"]
            .iter()
            .filter_map(|k| mem.get(k))
            .sum(),
    }
    .min(mem_total);
    Ok(Metrics {
        load,
        cpus,
        mem_total,
        mem_avail,
        disks: collect_disks(disks, false),
    })
}

/// macOS: `sysctl` (load, ncpu, memsize), `vm_stat`, `df -P`.
///
/// Available memory is free + inactive + speculative + purgeable pages.
pub fn parse_metrics_macos(body: &str) -> Result<Metrics, ParseError> {
    let s = section::METRICS;
    let lines = body_lines(s, body)?;
    let mut load = None;
    let mut cpus = None;
    let mut memsize = None;
    let mut page_size = None;
    let mut pages: BTreeMap<String, u64> = BTreeMap::new();
    let mut disks = Vec::new();
    let mut in_df = false;
    for line in lines {
        if line.starts_with("Filesystem") {
            in_df = true;
            continue;
        }
        if in_df {
            if let Some(r) = parse_df_row(line) {
                disks.push(r);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("Mach Virtual Memory Statistics:") {
            // `(page size of 16384 bytes)`
            page_size = rest
                .split_whitespace()
                .find_map(|t| t.parse::<u64>().ok())
                .filter(|n| *n > 0);
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k {
            "loadavg" => load = parse_load(v),
            "ncpu" => cpus = parse_cpus(v),
            "memsize" => memsize = v.trim().parse::<u64>().ok().filter(|n| *n > 0),
            k if k.starts_with("Pages ") => {
                if let Ok(n) = v.trim().trim_end_matches('.').parse::<u64>() {
                    pages.insert(k.to_string(), n);
                }
            }
            _ => {}
        }
    }
    let load = load.ok_or_else(|| err(s, "no load average"))?;
    let cpus = cpus.ok_or_else(|| err(s, "no cpu count"))?;
    let mem_total = memsize.ok_or_else(|| err(s, "no memsize"))?;
    let page_size = page_size.ok_or_else(|| err(s, "no vm_stat page size"))?;
    if !pages.contains_key("Pages free") {
        return Err(err(s, "no vm_stat page counts"));
    }
    let avail_pages: u64 = [
        "Pages free",
        "Pages inactive",
        "Pages speculative",
        "Pages purgeable",
    ]
    .iter()
    .filter_map(|k| pages.get(*k))
    .sum();
    Ok(Metrics {
        load,
        cpus,
        mem_total,
        mem_avail: avail_pages.saturating_mul(page_size).min(mem_total),
        disks: collect_disks(disks, true),
    })
}

/// Seconds from `ps -o etimes` (`123`) or `ps -o etime` (`[[dd-]hh:]mm:ss`).
fn parse_elapsed(t: &str) -> Option<u64> {
    if let Ok(n) = t.parse::<u64>() {
        return Some(if n > ELAPSED_MAX { 0 } else { n });
    }
    let (days, hms) = match t.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, t),
    };
    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(days * 86400 + h * 3600 + m * 60 + s)
}

/// Split `n` leading whitespace-separated tokens off `line`; returns them and the rest
/// (leading whitespace trimmed, inner spacing kept).
fn take_tokens(line: &str, n: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = line.trim_start();
    let mut toks = Vec::with_capacity(n);
    for _ in 0..n {
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        toks.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    Some((toks, rest))
}

/// Split a leading `ps -o lstart` value (`Thu Dec  4 10:00:00 2026`, five words) off `rest`,
/// keeping its spacing verbatim. Without one, everything is args.
fn split_lstart(rest: &str) -> (Option<String>, &str) {
    let Some((t, args)) = take_tokens(rest, 5).or_else(|| {
        // A row with a start time but no args.
        let n = rest.split_whitespace().count();
        (n == 5).then(|| (rest.split_whitespace().collect(), ""))
    }) else {
        return (None, rest);
    };
    let alpha = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let time = |s: &str| s.contains(':') && s.bytes().all(|b| b.is_ascii_digit() || b == b':');
    if !(alpha(t[0]) && alpha(t[1]) && digits(t[2]) && time(t[3]) && digits(t[4])) {
        return (None, rest);
    }
    let start_len = rest.len() - args.len();
    (Some(rest[..start_len].trim_end().to_string()), args)
}

/// `<pid> <non-empty value>`.
fn pid_and_rest(s: &str) -> Option<(u32, &str)> {
    let (t, v) = take_tokens(s, 1)?;
    let pid = t[0].parse::<u32>().ok()?;
    (!v.trim().is_empty()).then_some((pid, v))
}

/// `ps -eo pid,ppid,pgid,etimes,lstart,args` rows, then `@cwd <pid> <path>` lines and (Linux)
/// `@ticks <pid> <start ticks>` lines (digits only; anything else is ignored). A separate
/// `@start <pid> <lstart>` line, if present, overrides the row's start.
pub fn parse_procs(body: &str) -> Result<Vec<ProcRow>, ParseError> {
    let s = section::PROCS;
    let lines = body_lines(s, body)?;
    let mut rows: Vec<ProcRow> = Vec::new();
    let mut starts: BTreeMap<u32, String> = BTreeMap::new();
    let mut cwds: BTreeMap<u32, String> = BTreeMap::new();
    let mut ticks: BTreeMap<u32, String> = BTreeMap::new();
    for line in lines {
        if let Some(rest) = line.strip_prefix("@ticks ") {
            if let Some((pid, v)) = pid_and_rest(rest) {
                let v = v.trim();
                if v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()) {
                    ticks.insert(pid, v.to_string());
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("@start ") {
            if let Some((pid, v)) = pid_and_rest(rest) {
                starts.insert(pid, v.trim().to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("@cwd ") {
            if let Some((pid, v)) = pid_and_rest(rest) {
                cwds.insert(pid, v.to_string());
            }
            continue;
        }
        let Some((t, args)) = take_tokens(line, 4).or_else(|| {
            // A row with no args at all (`pid ppid pgid elapsed`).
            let toks: Vec<&str> = line.split_whitespace().collect();
            (toks.len() == 4).then_some((toks, ""))
        }) else {
            continue;
        };
        let (Ok(pid), Ok(ppid), Ok(pgid), Some(elapsed_s)) = (
            t[0].parse::<u32>(),
            t[1].parse::<u32>(),
            t[2].parse::<u32>(),
            parse_elapsed(t[3]),
        ) else {
            continue;
        };
        let (start, args) = split_lstart(args);
        rows.push(ProcRow {
            pid,
            ppid,
            pgid,
            elapsed_s,
            start,
            start_ticks: None,
            args: args.trim_end().to_string(),
            cwd: None,
        });
    }
    if rows.is_empty() {
        return Err(err(s, "no process rows"));
    }
    for r in &mut rows {
        if let Some(st) = starts.remove(&r.pid) {
            r.start = Some(st);
        }
        r.cwd = cwds.remove(&r.pid);
        r.start_ticks = ticks.remove(&r.pid);
    }
    Ok(rows)
}

/// `<a>\t<b>` with a numeric pid first.
fn pid_tab(line: &str) -> Option<(u32, &str)> {
    let (p, rest) = line.split_once('\t')?;
    Some((p.trim().parse().ok()?, rest))
}

/// Lock holders from `/proc/locks` or `lsof`: `<pid>\t<path>` rows.
pub fn parse_locks(body: &str) -> Result<Vec<LockHolder>, ParseError> {
    let lines = body_lines(section::LOCKS, body)?;
    let mut out: Vec<LockHolder> = Vec::new();
    for line in lines {
        let Some((pid, path)) = pid_tab(line) else {
            continue;
        };
        if !path.is_empty() && !out.iter().any(|l| l.pid == pid && l.path == path) {
            out.push(LockHolder {
                path: path.to_string(),
                pid,
            });
        }
    }
    Ok(out)
}

/// `~/.claude/sessions/<pid>.json` files as printed by the script: `<pid>\t<json>` rows.
/// Shared with the Windows probe, which prints the same format.
pub fn parse_claude_files(body: &str) -> Result<Vec<ClaudeFile>, ParseError> {
    parse_claude_files_in(section::CLAUDE_FILES, body)
}

pub(super) fn parse_claude_files_in(sec: &str, body: &str) -> Result<Vec<ClaudeFile>, ParseError> {
    let lines = body_lines(sec, body)?;
    let mut out = Vec::new();
    for line in lines {
        let Some((pid, json)) = pid_tab(line) else {
            continue;
        };
        if pid == 0 || !json.trim_start().starts_with('{') {
            continue;
        }
        let json = if json.len() > CLAUDE_FILE_MAX {
            let mut end = CLAUDE_FILE_MAX;
            while !json.is_char_boundary(end) {
                end -= 1;
            }
            &json[..end]
        } else {
            json
        };
        out.push(ClaudeFile {
            pid,
            json: json.to_string(),
        });
    }
    Ok(out)
}

/// Fallback claude process scan rows: `<pid>\t<cwd or ->\t<mtime epoch s or ->`.
pub fn parse_claude_procs(body: &str) -> Result<Vec<ClaudeProc>, ParseError> {
    let lines = body_lines(section::CLAUDE_PROCS, body)?;
    let mut out = Vec::new();
    for line in lines {
        let Some((pid, rest)) = pid_tab(line) else {
            continue;
        };
        // The cwd may itself hold a tab; the mtime is the last field.
        let (cwd, mtime) = rest.rsplit_once('\t').unwrap_or((rest, "-"));
        let cwd = (cwd != "-" && !cwd.is_empty()).then(|| cwd.to_string());
        let last_activity = mtime
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|s| *s > 0)
            .map(Timestamp::from_secs);
        out.push(ClaudeProc {
            pid,
            cwd,
            last_activity,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_formats() {
        assert_eq!(parse_elapsed("42"), Some(42));
        assert_eq!(parse_elapsed("01:02"), Some(62));
        assert_eq!(parse_elapsed("01:00:00"), Some(3600));
        assert_eq!(
            parse_elapsed("04-02:30:48"),
            Some(4 * 86400 + 2 * 3600 + 30 * 60 + 48)
        );
        assert_eq!(parse_elapsed("4123168608"), Some(0));
        assert_eq!(parse_elapsed("x"), None);
        assert_eq!(parse_elapsed("1:2:3:4"), None);
    }

    #[test]
    fn df_rows_with_spaces() {
        let (fs, d) = parse_df_row(
            "/dev/disk3s7     971350180   2454068   96725236     3%    /Volumes/Nix Store",
        )
        .unwrap();
        assert_eq!(fs, "/dev/disk3s7");
        assert_eq!(d.mount, "/Volumes/Nix Store");
        assert_eq!(d.total, 971350180 * 1024);
        assert!(
            parse_df_row("Filesystem 1024-blocks Used Available Capacity Mounted on").is_none()
        );
        assert!(parse_df_row("garbage").is_none());
    }

    #[test]
    fn procs_rows_and_annotations() {
        let body = "  10     1    10   99 Thu Dec  4 10:00:00 2026 /usr/bin/cargo build  --release\n\
                    11 10 10 01:05 rustc\n\
                    12 1 12 5\n\
                    13 1 13 5 Mon Nov 30 18:59:32 2026\n\
                    junk line\n\
                    @start 11 Wed Dec  3 10:00:00 2026\n\
                    @cwd 10 /home/user/my proj\n\
                    @end\n";
        let r = parse_procs(body).unwrap();
        assert_eq!(r.len(), 4);
        assert_eq!(r[0].args, "/usr/bin/cargo build  --release");
        assert_eq!(r[0].start.as_deref(), Some("Thu Dec  4 10:00:00 2026"));
        assert_eq!(r[0].cwd.as_deref(), Some("/home/user/my proj"));
        assert_eq!(r[1].elapsed_s, 65);
        assert_eq!(r[1].args, "rustc");
        assert_eq!(r[1].start.as_deref(), Some("Wed Dec  3 10:00:00 2026"));
        assert_eq!((r[2].args.as_str(), r[2].start.as_deref()), ("", None));
        assert_eq!(r[3].start.as_deref(), Some("Mon Nov 30 18:59:32 2026"));
        assert_eq!(r[3].args, "");
        assert!(parse_procs("@end\n").is_err());
    }

    #[test]
    fn claude_procs_dashes() {
        let r = parse_claude_procs("1\t-\t-\n2\t/a b\t1700000000\nx\t/y\t1\n@end\n").unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].cwd, None);
        assert_eq!(
            r[1].last_activity,
            Some(Timestamp::from_secs(1_700_000_000))
        );
    }
}
