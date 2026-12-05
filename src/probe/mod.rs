//! Batched host probe (docs/PLAN.md section 4). `types.rs` is owned by WP0; this file and
//! `parse_unix.rs` by WP3; `parse_windows.rs` by WP4.
//!
//! The scripts are static assets sent on stdin with no interpolated values: `probe/unix.sh`
//! (WP3) and `probe/windows.ps1` (WP4). The Unix script takes the host's configured lock files
//! as positional arguments (`sh -s -- <path>...`), passed as quoted argv by the transport.
//!
//! Section framing: every section body ends with a line `@end`; a body without it was cut off
//! (output cap, dropped connection) and its parser reports an error instead of half a reading.
//! A line `@error <message>` inside a body reports a failure the script caught itself.

pub mod parse_unix;
pub mod parse_windows;
pub mod types;

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::config::HostCfg;
use crate::model::limits::PROBE_OUTPUT_MAX;
use crate::model::{BuildKind, BuildProc, Os, Section, Timestamp};
use crate::transport::{Output, RemoteCmd, Transport, TransportError};
use types::{LockHolder, ParseError, ProbeParts, ProbeReport, ProcRow, RawSection, section};

pub const UNIX_SCRIPT: &str = include_str!("../../probe/unix.sh");
pub const WINDOWS_SCRIPT: &str = include_str!("../../probe/windows.ps1");

/// Last line of every complete section body.
pub const END_MARKER: &str = "@end";
/// Prefix of a line reporting a failure caught by the script.
pub const ERROR_PREFIX: &str = "@error ";
/// Highest section format version this parser understands.
pub const SECTION_VERSION: u32 = 1;

/// Script for a host OS.
pub fn script_for(os: Os) -> &'static str {
    match os {
        Os::Linux | Os::Macos => UNIX_SCRIPT,
        Os::Windows => WINDOWS_SCRIPT,
    }
}

/// The command that reads the script from stdin: `sh -s -- <lock files>` /
/// `powershell -NoProfile -Command -`.
pub fn probe_cmd(host: &HostCfg) -> RemoteCmd {
    match host.os {
        Os::Linux | Os::Macos => {
            let mut argv = vec!["sh".to_string(), "-s".to_string(), "--".to_string()];
            let locks = std::iter::once(&host.verify_lock).chain(host.lock_files.iter());
            for l in locks {
                if !l.is_empty() && !argv[3..].contains(l) {
                    argv.push(l.clone());
                }
            }
            RemoteCmd::new(argv)
        }
        // Exactly this bare form: the transport sends it unencoded so it can read stdin.
        Os::Windows => RemoteCmd::new(["powershell", "-NoProfile", "-Command", "-"]),
    }
}

/// Parse a header line `@@bw section=<name> v=<n>`; `None` if malformed.
fn parse_header(line: &str) -> Option<(String, u32)> {
    let rest = line.strip_prefix(types::SECTION_MARKER)?;
    let mut name = None;
    let mut version = None;
    for tok in rest.split_whitespace() {
        if let Some(n) = tok.strip_prefix("section=") {
            let ok = !n.is_empty()
                && n.len() <= 64
                && n.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !ok {
                return None;
            }
            name = Some(n.to_string());
        } else {
            let v = tok.strip_prefix("v=")?;
            version = Some(v.parse::<u32>().ok()?);
        }
    }
    Some((name?, version?))
}

/// Split output into sections at `@@bw section=<name> v=<n>` lines. Text before the first header
/// is ignored; a malformed header ends the previous section and is skipped. `\r\n` line endings
/// (Windows) are accepted.
pub fn split_sections(output: &str) -> Vec<RawSection> {
    let mut out = Vec::new();
    let mut cur: Option<RawSection> = None;
    // `lines` drops the `\n` / `\r\n` terminators and a trailing empty line.
    for line in output.lines() {
        let cleaned;
        let line = if line.contains('\x1b') {
            cleaned = strip_csi(line);
            cleaned.as_str()
        } else {
            line
        };
        if line.starts_with(types::SECTION_MARKER) {
            if let Some(s) = cur.take() {
                out.push(s);
            }
            if let Some((name, version)) = parse_header(line) {
                cur = Some(RawSection {
                    name,
                    version,
                    body: String::new(),
                });
            }
            continue;
        }
        if let Some(s) = cur.as_mut() {
            s.body.push_str(line);
            s.body.push('\n');
        }
    }
    if let Some(s) = cur {
        out.push(s);
    }
    out
}

/// Remove ANSI CSI sequences (`ESC [ ... final`). PowerShell reading `-Command -` may emit
/// cursor-key mode toggles (`ESC[?1h`) around each statement.
fn strip_csi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' && it.peek() == Some(&'[') {
            it.next();
            for f in it.by_ref() {
                if ('@'..='~').contains(&f) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The lines of a section body before its `@end` trailer. Errors if the trailer is missing
/// (truncated output) or the script reported `@error`. Shared by the Unix and Windows parsers.
pub fn body_lines<'a>(section: &str, body: &'a str) -> Result<Vec<&'a str>, ParseError> {
    let mut lines = Vec::new();
    let mut ended = false;
    // Anything after the first `@end` (a cut-off next header, stray output) is ignored.
    for l in body.split('\n') {
        let l = l.strip_suffix('\r').unwrap_or(l);
        if l.trim() == END_MARKER {
            ended = true;
            break;
        }
        lines.push(l);
    }
    if !ended {
        return Err(ParseError::new(section, "truncated (no @end)"));
    }
    if let Some(e) = lines.iter().find_map(|l| l.strip_prefix(ERROR_PREFIX)) {
        let msg = crate::redact::truncate_chars(&crate::redact::strip_control(e.trim()), 200);
        return Err(ParseError::new(section, msg));
    }
    Ok(lines)
}

/// Run a section parser, turning a panic into a section error so one bad parser never takes
/// the whole probe down.
fn guard<T>(name: &str, f: impl FnOnce() -> Result<T, ParseError>) -> Result<T, ParseError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(ParseError::new(name, format!("parser panicked: {msg}")))
        }
    }
}

/// Sections indexed by name (the first of each name wins).
struct Sections(BTreeMap<String, RawSection>);

impl Sections {
    fn new(output: &str) -> Self {
        let mut m = BTreeMap::new();
        for s in split_sections(output) {
            m.entry(s.name.clone()).or_insert(s);
        }
        Self(m)
    }

    fn get(&self, name: &str) -> Result<&str, ParseError> {
        let s = self
            .0
            .get(name)
            .ok_or_else(|| ParseError::new(name, "section missing"))?;
        if s.version > SECTION_VERSION {
            return Err(ParseError::new(
                name,
                format!("unsupported section version {}", s.version),
            ));
        }
        Ok(&s.body)
    }

    /// Parse section `name` with `f`; a missing section is empty when `absent_ok`.
    fn parse<T: Default>(
        &self,
        name: &str,
        absent_ok: bool,
        f: impl FnOnce(&str) -> Result<T, ParseError>,
    ) -> Result<T, ParseError> {
        if absent_ok && !self.0.contains_key(name) {
            return Ok(T::default());
        }
        let body = self.get(name)?;
        guard(name, || f(body))
    }
}

/// A tmux body with the framing removed, for WP5's parsers.
fn tmux_body(name: &str, body: &str) -> Result<String, ParseError> {
    let mut s = body_lines(name, body)?.join("\n");
    if !s.is_empty() {
        s.push('\n');
    }
    Ok(s)
}

/// Parse every known section for `os` (dispatching to `parse_unix` or `parse_windows`, and to
/// `crate::sessions::tmux` for tmux sections). Never panics on truncated input.
///
/// Windows hosts emit no `locks`, `tmux_*` or `claude_procs` sections; there they are empty.
pub fn parse_parts(os: Os, output: &str) -> ProbeParts {
    let s = Sections::new(output);
    let win = os == Os::Windows;
    let tmux_sessions = s.parse(section::TMUX_SESSIONS, win, |b| {
        crate::sessions::tmux::parse_sessions(&tmux_body(section::TMUX_SESSIONS, b)?)
    });
    let tmux_panes = s.parse(section::TMUX_PANES, win, |b| {
        crate::sessions::tmux::parse_panes(&tmux_body(section::TMUX_PANES, b)?)
    });
    let locks = s.parse(section::LOCKS, win, parse_unix::parse_locks);
    let claude_procs = s.parse(section::CLAUDE_PROCS, win, parse_unix::parse_claude_procs);
    if win {
        return ProbeParts {
            metrics: s.parse(section::METRICS, false, parse_windows::parse_metrics),
            procs: s.parse(section::PROCS, false, parse_windows::parse_procs),
            locks,
            tmux_sessions,
            tmux_panes,
            claude_files: s.parse(
                section::CLAUDE_FILES,
                false,
                parse_windows::parse_claude_files,
            ),
            claude_procs,
        };
    }
    let metrics = s.get(section::METRICS).and_then(|body| {
        // The script prints `os: <uname -s>`; trust it over the configured OS.
        let darwin = match body.lines().find_map(|l| l.strip_prefix("os:")) {
            Some(v) => v.trim() == "Darwin",
            None => os == Os::Macos,
        };
        guard(section::METRICS, || {
            if darwin {
                parse_unix::parse_metrics_macos(body)
            } else {
                parse_unix::parse_metrics_linux(body)
            }
        })
    });
    ProbeParts {
        metrics,
        procs: s.parse(section::PROCS, false, parse_unix::parse_procs),
        locks,
        tmux_sessions,
        tmux_panes,
        claude_files: s.parse(section::CLAUDE_FILES, false, parse_unix::parse_claude_files),
        claude_procs,
    }
}

fn err_of<T>(r: &Result<T, ParseError>) -> Option<&ParseError> {
    r.as_ref().err()
}

/// Assemble a report: classify builds, map Claude sessions to panes (via
/// `crate::sessions::claude::sessions_from_probe`), stamp sections with `now`.
pub fn assemble(parts: ProbeParts, now: Timestamp) -> ProbeReport {
    let mut errors = BTreeMap::new();
    let all = [
        err_of(&parts.metrics),
        err_of(&parts.procs),
        err_of(&parts.locks),
        err_of(&parts.tmux_sessions),
        err_of(&parts.tmux_panes),
        err_of(&parts.claude_files),
        err_of(&parts.claude_procs),
    ];
    for e in all.into_iter().flatten() {
        errors.insert(e.section.clone(), e.message.clone());
    }

    let metrics = match parts.metrics {
        Ok(m) => Section::ok(m, now),
        Err(e) => Section::failed(e.to_string(), now),
    };
    let locks = parts.locks.unwrap_or_default();
    let panes = parts.tmux_panes.unwrap_or_default();
    let (builds, procs, procs_err) = match parts.procs {
        Ok(p) => (Section::ok(classify_builds(&p, &locks), now), p, None),
        Err(e) => (Section::failed(e.to_string(), now), Vec::new(), Some(e)),
    };
    let tmux = match parts.tmux_sessions {
        Ok(t) => Section::ok(t, now),
        Err(e) => Section::failed(e.to_string(), now),
    };
    // Sessions need the process list to drop stale files and find panes.
    let claude = match (procs_err, parts.claude_files, parts.claude_procs) {
        (Some(e), _, _) => Section::failed(e.to_string(), now),
        (None, Err(a), Err(b)) => Section::failed(format!("{a}; {b}"), now),
        (None, files, fallback) => {
            let files = files.unwrap_or_default();
            let fallback = fallback.unwrap_or_default();
            let r = catch_unwind(AssertUnwindSafe(|| {
                crate::sessions::claude::sessions_from_probe(&files, &fallback, &procs, &panes)
            }));
            match r {
                Ok(s) => Section::ok(s, now),
                Err(_) => {
                    errors.insert("claude".into(), "session assembly panicked".into());
                    Section::failed("claude: session assembly failed", now)
                }
            }
        }
    };
    ProbeReport {
        metrics,
        builds,
        tmux,
        claude,
        procs,
        panes,
        errors,
    }
}

/// Basename of a path that may use `/` or `\`, with surrounding quotes and `.exe` removed.
fn base_name(tok: &str) -> &str {
    let t = tok.trim_matches(['"', '\'']);
    let b = t.rsplit(['/', '\\']).next().unwrap_or(t);
    b.strip_suffix(".exe")
        .or_else(|| b.strip_suffix(".EXE"))
        .unwrap_or(b)
}

/// First argv element, honouring a leading double-quoted Windows path with spaces. Returns it
/// and the rest of the command line.
fn split_argv0(args: &str) -> (&str, &str) {
    let a = args.trim_start();
    if let Some(rest) = a.strip_prefix('"') {
        return match rest.split_once('"') {
            Some((first, tail)) => (first, tail),
            None => (rest, ""),
        };
    }
    match a.split_once(char::is_whitespace) {
        Some((first, tail)) => (first, tail),
        None => (a, ""),
    }
}

/// For an interpreter command line, the script it runs: the first non-option argument.
/// `None` for inline commands (`sh -c '...'`, `pwsh -Command ...`).
fn script_arg(rest: &str) -> Option<&str> {
    for t in rest.split_whitespace().take(6) {
        match t {
            "-c" | "-Command" | "-command" | "-EncodedCommand" => return None,
            t if t.starts_with('-') => {}
            t => return Some(t),
        }
    }
    None
}

static BUILD_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(build|release)[A-Za-z0-9._-]*\.(sh|ps1)$").unwrap());

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "pwsh", "powershell"];

/// Classify one process from its argv, before ancestor de-duplication.
fn kind_of(args: &str) -> Option<BuildKind> {
    let (a0, rest) = split_argv0(args);
    let a0 = base_name(a0);
    if a0 == "flock" {
        return Some(BuildKind::Flock);
    }
    if a0 == "cargo" || a0.starts_with("cargo-") || a0 == "rustc" {
        return Some(BuildKind::Cargo);
    }
    // `scripts/verify.sh`, `bash scripts/verify.sh`, `pwsh -File verify.ps1`.
    let script = if SHELLS.contains(&a0) {
        script_arg(rest).map(base_name)
    } else {
        Some(a0)
    };
    match script {
        Some("verify.sh" | "verify.ps1") => Some(BuildKind::Verify),
        Some(s) if BUILD_SCRIPT.is_match(s) => Some(BuildKind::Script),
        _ => None,
    }
}

/// The lock path in a `flock [options] <file> <command...>` argv, if it is a path.
fn flock_target(args: &str) -> Option<String> {
    let mut it = args.split_whitespace().skip(1);
    while let Some(t) = it.next() {
        match t {
            "-w" | "--wait" | "--timeout" | "-E" | "--conflict-exit-code" => {
                it.next();
            }
            "--" => return it.next().map(str::to_string),
            t if t.starts_with('-') => {}
            // `flock 9` locks an inherited descriptor, not a path.
            t if t.bytes().all(|b| b.is_ascii_digit()) => return None,
            t => return Some(t.to_string()),
        }
    }
    None
}

/// Pick build-like processes (`cargo`, `rustc` parents, `verify.sh`, `flock`) and redact argv
/// via `crate::redact::summarize_argv`. Shared by Unix and Windows.
///
/// A process is skipped when an ancestor has the same kind (a rustup proxy and the real cargo,
/// the subshells of `verify.sh`, rustc under cargo). Lock holders that are not otherwise
/// build-like are listed as `Flock` with their lock path.
pub fn classify_builds(procs: &[ProcRow], locks: &[LockHolder]) -> Vec<BuildProc> {
    let by_pid: BTreeMap<u32, &ProcRow> = procs.iter().map(|p| (p.pid, p)).collect();
    let kinds: BTreeMap<u32, BuildKind> = procs
        .iter()
        .filter_map(|p| kind_of(&p.args).map(|k| (p.pid, k)))
        .collect();
    let lock_of = |pid: u32| locks.iter().find(|l| l.pid == pid).map(|l| l.path.clone());
    let has_same_kind_ancestor = |p: &ProcRow, k: BuildKind| {
        let mut cur = p.ppid;
        // Bounded walk: ps output may contain cycles after pid reuse.
        for _ in 0..64 {
            if cur == 0 || cur == p.pid {
                return false;
            }
            if kinds.get(&cur) == Some(&k) {
                return true;
            }
            match by_pid.get(&cur) {
                Some(parent) if parent.pid != parent.ppid => cur = parent.ppid,
                _ => return false,
            }
        }
        false
    };
    let mut out = Vec::new();
    for p in procs {
        let lock = lock_of(p.pid);
        let kind = match kinds.get(&p.pid) {
            Some(&k) if !has_same_kind_ancestor(p, k) => k,
            Some(_) => continue,
            None if lock.is_some() => BuildKind::Flock,
            None => continue,
        };
        let lock = match kind {
            BuildKind::Flock => lock.or_else(|| flock_target(&p.args)),
            _ => lock,
        };
        out.push(BuildProc {
            kind,
            pid: p.pid,
            pgid: p.pgid,
            cwd: p.cwd.clone(),
            elapsed_s: p.elapsed_s,
            summary: crate::redact::summarize_argv(&p.args),
            lock,
        });
    }
    out
}

/// Cap probe stdout at `PROBE_OUTPUT_MAX` bytes and decode lossily.
fn capped_stdout(out: &Output) -> (String, bool) {
    let cut = out.stdout.len() > PROBE_OUTPUT_MAX;
    let bytes = &out.stdout[..out.stdout.len().min(PROBE_OUTPUT_MAX)];
    (
        String::from_utf8_lossy(bytes).into_owned(),
        cut || out.truncated,
    )
}

async fn exec_probe(
    t: &dyn Transport,
    host: &HostCfg,
    timeout: Duration,
) -> Result<Output, TransportError> {
    t.exec_stdin(
        host,
        &probe_cmd(host),
        script_for(host.os).as_bytes(),
        timeout,
    )
    .await
}

/// Run one probe on `host`: send the script on stdin, cap output, parse, assemble.
///
/// The host answered if this returns `Ok`, even when sections failed; a non-zero exit or a
/// truncated output is reported under `errors["probe"]`.
pub async fn run(
    t: &dyn Transport,
    host: &HostCfg,
    timeout: Duration,
    now: Timestamp,
) -> Result<ProbeReport, TransportError> {
    let out = exec_probe(t, host, timeout).await?;
    let (text, truncated) = capped_stdout(&out);
    let mut report = assemble(parse_parts(host.os, &text), now);
    let mut problems = Vec::new();
    if !out.success() {
        let err = crate::redact::strip_control(out.stderr_lossy().trim());
        let err = crate::redact::truncate_chars(&err, 200);
        match out.status {
            Some(code) => problems.push(format!("exit status {code}: {err}")),
            None => problems.push(format!("killed by signal: {err}")),
        }
    }
    if truncated {
        problems.push(format!("output truncated at {PROBE_OUTPUT_MAX} bytes"));
    }
    if !problems.is_empty() {
        report.errors.insert("probe".into(), problems.join("; "));
    }
    Ok(report)
}

/// `buildwatch probe --record <H> <dir>`: run the probe and write each section to
/// `<dir>/<section>/<n>.txt`, scrubbed by `scrub`.
///
/// Each file holds the whole section (header, body, `@end`), so fixtures can be fed to
/// `split_sections` / `parse_parts` unchanged. Returns the written paths.
pub async fn record(
    t: &dyn Transport,
    host: &HostCfg,
    dir: &Path,
    timeout: Duration,
) -> Result<Vec<String>, TransportError> {
    let out = exec_probe(t, host, timeout).await?;
    let (text, _) = capped_stdout(&out);
    let io = |e: std::io::Error| TransportError::Io(e.to_string());
    crate::fsutil::ensure_private_dir(dir).map_err(io)?;
    let mut written = Vec::new();
    for s in split_sections(&text) {
        let sec_dir = dir.join(&s.name);
        crate::fsutil::ensure_private_dir(&sec_dir).map_err(io)?;
        let path = next_free(&sec_dir);
        let raw = format!("@@bw section={} v={}\n{}", s.name, s.version, s.body);
        let clean = scrub(&raw, host, host.user.as_deref());
        crate::fsutil::write_private_atomic(&path, clean.as_bytes()).map_err(io)?;
        written.push(path.display().to_string());
    }
    Ok(written)
}

fn next_free(dir: &Path) -> PathBuf {
    let mut n = 1u32;
    loop {
        let p = dir.join(format!("{n}.txt"));
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").unwrap());
static HOME_UNIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(/home|/Users)/[A-Za-z0-9._-]+").unwrap());
static HOME_WIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)([A-Z]:\\{1,2}Users\\{1,2})[^\\\s"]+"#).unwrap());

/// Replace host names, user names and home paths with placeholders so fixtures can be committed.
///
/// Home directories become `/home/user`, `/Users/user`, `C:\Users\user`; IPv4 addresses
/// `192.0.2.1`; the host's id, alias and address `host`; the remote user `user`.
pub fn scrub(text: &str, host: &HostCfg, remote_user: Option<&str>) -> String {
    let mut s = HOME_UNIX.replace_all(text, "$1/user").into_owned();
    s = HOME_WIN.replace_all(&s, "${1}user").into_owned();
    s = IPV4.replace_all(&s, "192.0.2.1").into_owned();
    let mut names: Vec<&str> = [
        Some(host.id.as_str()),
        host.ssh_alias.as_deref(),
        host.host.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|n| n.len() >= 2)
    .collect();
    // Longest first, so `box.local` is replaced before `box`.
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    for n in names {
        s = replace_word(&s, n, "host");
    }
    for u in [remote_user, host.user.as_deref()].into_iter().flatten() {
        if u.len() >= 2 {
            s = replace_word(&s, u, "user");
        }
    }
    s
}

/// Replace whole-word occurrences of `needle` (not inside a longer identifier).
fn replace_word(s: &str, needle: &str, with: &str) -> String {
    let re = Regex::new(&format!(
        r"(^|[^A-Za-z0-9_-]){}($|[^A-Za-z0-9_-])",
        regex::escape(needle)
    ))
    .expect("escaped literal");
    // Adjacent matches share a boundary character, so repeat until stable.
    let mut cur = s.to_string();
    loop {
        let next = re
            .replace_all(&cur, format!("${{1}}{with}${{2}}"))
            .into_owned();
        if next == cur {
            return next;
        }
        cur = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HostId;

    fn row(pid: u32, ppid: u32, args: &str) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            pgid: pid,
            elapsed_s: 5,
            start: None,
            start_ticks: None,
            args: args.into(),
            cwd: None,
        }
    }

    #[test]
    fn split_handles_preamble_crlf_and_bad_headers() {
        let out = "noise\r\n@@bw section=a v=1\r\nx\r\n@end\r\n@@bw garbage\r\nlost\n\
                   @@bw section=b v=2\ny\n@end\n";
        let s = split_sections(out);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "a");
        assert_eq!(s[0].body, "x\n@end\n");
        assert_eq!((s[1].name.as_str(), s[1].version), ("b", 2));
        assert!(split_sections("").is_empty());
        let esc = split_sections("\x1b[?1h\x1b[?1l@@bw section=c v=1\n\x1b[?1h\x1b[?1l@end\n");
        assert_eq!(
            (esc[0].name.as_str(), esc[0].body.as_str()),
            ("c", "@end\n")
        );
        assert!(parse_header("@@bw section=A v=1").is_none());
        assert!(parse_header("@@bw section=a").is_none());
        assert!(parse_header("@@bw section=a v=x").is_none());
    }

    #[test]
    fn body_lines_requires_end_and_reports_error() {
        assert_eq!(body_lines("s", "a\nb\n@end\n").unwrap(), vec!["a", "b"]);
        assert!(body_lines("s", "a\nb\n").is_err());
        assert!(body_lines("s", "").is_err());
        let e = body_lines("s", "@error boom\n@end\n").unwrap_err();
        assert_eq!(e.message, "boom");
    }

    #[test]
    fn newer_section_version_is_an_error() {
        let p = parse_parts(Os::Linux, "@@bw section=locks v=9\n@end\n");
        assert!(p.locks.unwrap_err().message.contains("version"));
    }

    #[test]
    fn probe_cmd_passes_lock_files_as_argv() {
        let mut h = HostCfg::new(HostId::new("bb").unwrap(), Os::Linux);
        h.lock_files = vec![
            "/tmp/a.lock".into(),
            "~/verify.lock".into(),
            "/tmp/a.lock".into(),
        ];
        let c = probe_cmd(&h);
        assert_eq!(c.argv, ["sh", "-s", "--", "~/verify.lock", "/tmp/a.lock"]);
        let w = probe_cmd(&HostCfg::new(HostId::new("w").unwrap(), Os::Windows));
        assert_eq!(w.argv, ["powershell", "-NoProfile", "-Command", "-"]);
    }

    #[test]
    fn classify_dedupes_same_kind_ancestors() {
        let procs = vec![
            row(
                10,
                1,
                "bash -c cd x && flock /home/u/verify.lock scripts/verify.sh",
            ),
            row(11, 10, "flock /home/u/verify.lock scripts/verify.sh"),
            row(12, 11, "bash scripts/verify.sh"),
            row(13, 12, "bash scripts/verify.sh"),
            row(14, 13, "/home/u/.cargo/bin/cargo test"),
            row(15, 14, "/home/u/.rustup/toolchains/x/bin/cargo test"),
            row(
                16,
                15,
                "/home/u/.rustup/toolchains/x/bin/rustc --crate-name foo",
            ),
            row(20, 1, "rustc hello.rs"),
            row(30, 1, "sleep 100"),
            row(
                40,
                1,
                "\"C:\\Program Files\\Rust\\cargo.exe\" build --release",
            ),
            row(50, 1, "bash scripts/build-release.sh v1"),
            row(60, 1, "vim scripts/verify.sh"),
        ];
        let locks = vec![
            LockHolder {
                path: "~/verify.lock".into(),
                pid: 11,
            },
            LockHolder {
                path: "~/other.lock".into(),
                pid: 30,
            },
        ];
        let b = classify_builds(&procs, &locks);
        let got: Vec<(u32, BuildKind)> = b.iter().map(|b| (b.pid, b.kind)).collect();
        assert_eq!(
            got,
            vec![
                (11, BuildKind::Flock),
                (12, BuildKind::Verify),
                (14, BuildKind::Cargo),
                (20, BuildKind::Cargo),
                (30, BuildKind::Flock),
                (40, BuildKind::Cargo),
                (50, BuildKind::Script),
            ]
        );
        assert_eq!(b[0].lock.as_deref(), Some("~/verify.lock"));
        assert_eq!(b[4].lock.as_deref(), Some("~/other.lock"));
    }

    #[test]
    fn flock_target_skips_options() {
        assert_eq!(
            flock_target("flock -w 5 /x.lock cmd").as_deref(),
            Some("/x.lock")
        );
        assert_eq!(flock_target("flock -n -- /y cmd").as_deref(), Some("/y"));
        assert_eq!(flock_target("flock 9"), None);
        assert_eq!(flock_target("flock"), None);
    }

    #[test]
    fn classify_redacts_summary() {
        let b = classify_builds(&[row(1, 0, "cargo publish --token abc123")], &[]);
        assert!(!b[0].summary.contains("abc123"));
    }

    #[test]
    fn scrub_replaces_identifying_text() {
        let mut h = HostCfg::new(HostId::new("boxy").unwrap(), Os::Linux);
        h.host = Some("boxy.local".into());
        let t = "ssh someone@boxy.local /home/someone/x 10.1.2.3 C:\\Users\\someone\\y boxy-2";
        let s = scrub(t, &h, Some("someone"));
        assert_eq!(
            s,
            "ssh user@host /home/user/x 192.0.2.1 C:\\Users\\user\\y boxy-2"
        );
    }
}
