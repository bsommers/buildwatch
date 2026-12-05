//! Host-side job lifecycle: job dir, detached launch, poll, cancel, log tail, prune
//! (docs/PLAN.md section 10). Owned by WP8.
//!
//! Layout on the host: `<host.jobs_dir>/<id>/` (`0700`) with `meta.json`, `log`, `pid`, `exit`.
//! Launch is a detached tmux session `bw-<id>` (fallback `setsid nohup`), so jobs outlive SSH
//! drops and buildwatch restarts.
//!
//! Every host-side step is a static `sh` script (the constants below) run as
//! `sh -c <script> <name> <args...>`; values only ever arrive as positional parameters, quoted by
//! `quote::remote_argv`, never spliced into script text. The launcher stores the job's argv and
//! env one value per file (`argv.<n>`, `env.<n>`) and the runner (`run`) reads them back, so no
//! layer (tmux, setsid, nohup) re-parses them as shell words.
//!
//! Extra files: `pgid` (the runner's process group, the cancel target), `child` (pid of the
//! command, or of `flock` for verify jobs), `lock` (present for verify jobs), `cwd`, `path` (the
//! launcher's `PATH`, including the host's `path_prepend`, which a tmux server would not pass on).

use std::time::Duration;

use super::{JobError, LaunchSpec, RemoteJobState};
use crate::config::HostCfg;
use crate::model::{Job, JobId, LogChunk, limits};
use crate::transport::{Output, RemoteCmd, Transport};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_TIMEOUT: Duration = Duration::from_secs(20);
const LOG_TIMEOUT: Duration = Duration::from_secs(30);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(60);
/// Added to the cancel grace for the remote round trip.
const CANCEL_SLACK: Duration = Duration::from_secs(30);

/// Runner: started detached with the job dir as cwd. Writes `pid`, `pgid`, `child`, then `exit`.
pub const RUN_SH: &str = r#"d=$(pwd)
# fd 9 keeps the tmux pane's tty open: tmux hangs up a pane whose tty has no open slave fds.
exec 9>&1 >"$d/log" 2>&1
echo $$ >"$d/pid.tmp" && mv "$d/pid.tmp" "$d/pid"
ps -o pgid= -p $$ | tr -d ' ' >"$d/pgid"
rd() { v=$(cat "$1"; printf x); v=${v%x}; }
if [ -e "$d/path" ]; then rd "$d/path"; PATH=$v; export PATH; fi
i=0
while [ -e "$d/env.$i" ]; do rd "$d/env.$i"; export "$v"; i=$((i+1)); done
set --
i=0
while [ -e "$d/argv.$i" ]; do rd "$d/argv.$i"; set -- "$@" "$v"; i=$((i+1)); done
if [ -e "$d/cwd" ]; then
  rd "$d/cwd"
  if ! cd "$v"; then echo "buildwatch: cannot cd to job cwd"; echo 126 >"$d/exit.tmp"; mv "$d/exit.tmp" "$d/exit"; exit 126; fi
fi
"$@" </dev/null &
c=$!
echo $c >"$d/child"
wait $c
code=$?
echo $code >"$d/exit.tmp" && mv "$d/exit.tmp" "$d/exit"
"#;

/// Launcher. `$1` dir, `$2` id, `$3` meta.json, `$4` runner script, `$5` cwd (or empty),
/// `$6` lock flag (`1`/`0`), `$7` env count, then that many `K=V`, then the job argv.
/// Prints `started <pid>`.
pub const LAUNCH_SH: &str = r#"set -eu
d=$1; id=$2; meta=$3; run=$4; cwd=$5; lk=$6; ne=$7
shift 7
umask 077
mkdir -p "$d"
chmod 700 "$d"
if [ -e "$d/pid" ] || [ -e "$d/exit" ]; then echo "buildwatch: job dir already used" >&2; exit 3; fi
printf '%s\n' "$meta" >"$d/meta.json"
printf '%s\n' "$run" >"$d/run"
printf '%s' "$PATH" >"$d/path"
if [ -n "$cwd" ]; then printf '%s' "$cwd" >"$d/cwd"; fi
if [ "$lk" = 1 ]; then : >"$d/lock"; fi
i=0
while [ "$i" -lt "$ne" ]; do printf '%s' "$1" >"$d/env.$i"; shift; i=$((i+1)); done
i=0
for a do printf '%s' "$a" >"$d/argv.$i"; i=$((i+1)); done
cd "$d"
ok=0
q=$(printf '%s' "$d" | sed "s/'/'\\\\''/g")
if command -v tmux >/dev/null 2>&1 && tmux new-session -d -s "bw-$id" -c "$d" "cd '$q' && exec sh ./run" </dev/null >/dev/null 2>&1; then
  # An existing tmux server may not run it (seen: a server started with HOME unset and its
  # cwd deleted ignores -c); wait up to 3 s for the pid, then fall back to setsid.
  i=0
  while [ ! -s "$d/pid" ] && [ "$i" -lt 30 ]; do i=$((i+1)); sleep 0.1 2>/dev/null || sleep 1; done
  if [ -s "$d/pid" ]; then ok=1; else
    tmux kill-session -t "bw-$id" >/dev/null 2>&1 || true
    rm -f "$d/pid" "$d/pgid" "$d/child"
  fi
fi
if [ "$ok" = 0 ]; then
  if command -v setsid >/dev/null 2>&1; then
    setsid nohup sh ./run </dev/null >/dev/null 2>&1 &
  else
    nohup sh ./run </dev/null >/dev/null 2>&1 &
  fi
fi
i=0
while [ ! -s "$d/pid" ]; do
  i=$((i+1))
  if [ "$i" -gt 100 ]; then echo "buildwatch: job did not start" >&2; exit 4; fi
  sleep 0.1 2>/dev/null || sleep 1
done
printf 'started %s\n' "$(cat "$d/pid")"
"#;

/// Poll. `$1` dir. Prints `exit <code>`, `running <pid> <waiting 0|1>`, or `lost`.
pub const POLL_SH: &str = r#"d=$1
haskid() { ps -A -o ppid= | awk -v c="$1" '$1==c{f=1} END{exit !f}'; }
if [ -f "$d/exit" ]; then printf 'exit %s\n' "$(cat "$d/exit")"; exit 0; fi
if [ -s "$d/pid" ]; then
  p=$(cat "$d/pid")
  if kill -0 "$p" 2>/dev/null; then
    w=0
    if [ -f "$d/lock" ] && [ -s "$d/child" ]; then
      c=$(cat "$d/child")
      if kill -0 "$c" 2>/dev/null && ! haskid "$c"; then w=1; fi
    fi
    printf 'running %s %s\n' "$p" "$w"
    exit 0
  fi
fi
if [ -f "$d/exit" ]; then printf 'exit %s\n' "$(cat "$d/exit")"; exit 0; fi
echo lost
"#;

/// Cancel. `$1` dir, `$2` grace seconds. Prints `done`, `gone`, `lock`, `terminated` or `killed`.
/// Signals go only to the job's recorded process group, re-checked against the live runner.
pub const CANCEL_SH: &str = r#"d=$1; g=$2
haskid() { ps -A -o ppid= | awk -v c="$1" '$1==c{f=1} END{exit !f}'; }
if [ -f "$d/exit" ]; then echo done; exit 0; fi
if [ ! -s "$d/pid" ]; then echo gone; exit 0; fi
p=$(cat "$d/pid")
pg=$(cat "$d/pgid" 2>/dev/null || true)
if ! kill -0 "$p" 2>/dev/null; then echo gone; exit 0; fi
cur=$(ps -o pgid= -p "$p" | tr -d ' ')
case $pg in ''|*[!0-9]*|0|1) echo "buildwatch: bad pgid" >&2; exit 5;; esac
if [ "$cur" != "$pg" ]; then echo "buildwatch: pgid mismatch" >&2; exit 5; fi
if [ -f "$d/lock" ] && [ -s "$d/child" ]; then
  c=$(cat "$d/child")
  if kill -0 "$c" 2>/dev/null && ! haskid "$c"; then kill -s TERM "$c"; echo lock; exit 0; fi
fi
kill -s TERM -- "-$pg" 2>/dev/null || true
i=0
while [ "$i" -lt "$g" ] && kill -0 -- "-$pg" 2>/dev/null; do sleep 1; i=$((i+1)); done
if kill -0 -- "-$pg" 2>/dev/null; then kill -s KILL -- "-$pg" 2>/dev/null || true; echo killed; else echo terminated; fi
"#;

/// Log tail. `$1` dir, `$2` 1-based start byte, `$3` max bytes.
pub const LOG_SH: &str = r#"[ -f "$1/log" ] || exit 0
tail -c "+$2" "$1/log" | head -c "$3"
"#;

/// Prune. `$1` jobs root, `$2` age in minutes. Removes finished (or dead) job dirs, prints count.
pub const PRUNE_SH: &str = r#"r=$1; m=$2
[ -d "$r" ] || { echo 0; exit 0; }
find "$r" -mindepth 1 -maxdepth 1 -type d -mmin "+$m" | while IFS= read -r d; do
  case ${d##*/} in [0-9]*-[0-9]*-*) ;; *) continue;; esac
  if [ ! -f "$d/exit" ] && [ -s "$d/pid" ] && kill -0 "$(cat "$d/pid")" 2>/dev/null; then continue; fi
  rm -rf -- "$d" && echo removed
done | wc -l | tr -d ' '
"#;

fn sh(script: &str, name: &str, args: impl IntoIterator<Item = String>) -> RemoteCmd {
    let mut argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        script.to_string(),
        name.to_string(),
    ];
    argv.extend(args);
    RemoteCmd::new(argv)
}

fn remote_err(what: &str, out: &Output) -> JobError {
    let err = crate::redact::strip_control(out.stderr_lossy().trim());
    JobError::Remote(format!(
        "{what} exited {}: {}",
        out.status
            .map_or_else(|| "by signal".into(), |c| c.to_string()),
        crate::redact::truncate_chars(&err, 200)
    ))
}

fn require_unix(host: &HostCfg) -> Result<(), JobError> {
    if host.os.is_unix() {
        Ok(())
    } else {
        Err(JobError::Remote(format!(
            "host {} is not a Unix host; job dispatch needs sh",
            host.id
        )))
    }
}

/// Remote job dir for `id`: `<host.jobs_dir>/<id>`.
pub fn job_dir(host: &HostCfg, id: &JobId) -> String {
    format!("{}/{}", host.jobs_dir.trim_end_matches('/'), id.as_str())
}

/// The argv that runs on the host: `flock <lock> <argv...>` when `spec.lock` is set.
pub fn job_argv(spec: &LaunchSpec) -> Vec<String> {
    match &spec.lock {
        Some(lock) => {
            let mut v = vec!["flock".to_string(), lock.clone()];
            v.extend(spec.cmd.argv.iter().cloned());
            v
        }
        None => spec.cmd.argv.clone(),
    }
}

/// The command that creates the job dir, writes `meta.json` and starts the job detached. For
/// `Verify` the job's argv is wrapped as `flock <lock> <argv...>`.
pub fn launch_cmd(host: &HostCfg, spec: &LaunchSpec) -> Result<RemoteCmd, JobError> {
    require_unix(host)?;
    if spec.cmd.argv.is_empty() || spec.cmd.argv[0].is_empty() {
        return Err(JobError::Remote("empty job argv".into()));
    }
    for k in spec.cmd.env.keys() {
        if !crate::transport::quote::valid_env_key(k) {
            return Err(JobError::Remote(format!("bad env key {k:?}")));
        }
    }
    let meta = serde_json::json!({
        "id": spec.id,
        "host": spec.host,
        "class": spec.class,
        "label": spec.label,
        "repo": spec.repo,
        "lock": spec.lock,
    })
    .to_string();
    let mut args = vec![
        job_dir(host, &spec.id),
        spec.id.as_str().to_string(),
        meta,
        RUN_SH.to_string(),
        spec.cmd.cwd.clone().unwrap_or_default(),
        if spec.lock.is_some() { "1" } else { "0" }.to_string(),
        spec.cmd.env.len().to_string(),
    ];
    args.extend(spec.cmd.env.iter().map(|(k, v)| format!("{k}={v}")));
    args.extend(job_argv(spec));
    Ok(sh(LAUNCH_SH, "bw-launch", args))
}

/// Create the job dir and start the job detached; returns once the runner wrote its `pid`.
pub async fn launch(t: &dyn Transport, host: &HostCfg, spec: &LaunchSpec) -> Result<(), JobError> {
    let cmd = launch_cmd(host, spec)?;
    let out = t.exec(host, &cmd, LAUNCH_TIMEOUT).await?;
    if !out.success() {
        return Err(remote_err("launch", &out));
    }
    if !out.stdout_lossy().trim_start().starts_with("started ") {
        return Err(JobError::Remote("launch: no start confirmation".into()));
    }
    Ok(())
}

pub fn poll_cmd(job: &Job) -> RemoteCmd {
    sh(POLL_SH, "bw-poll", [job.remote_dir.clone()])
}

/// Parse the poll script's one-line answer.
pub fn parse_poll(stdout: &str) -> Result<RemoteJobState, JobError> {
    let line = stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut w = line.split_whitespace();
    let bad = || {
        JobError::Remote(format!(
            "poll: unexpected reply {:?}",
            line.chars().take(80).collect::<String>()
        ))
    };
    match w.next() {
        Some("exit") => {
            let code = w.next().and_then(|c| c.parse().ok()).ok_or_else(bad)?;
            Ok(RemoteJobState::Exited { code })
        }
        Some("running") => {
            let pid = w.next().and_then(|c| c.parse().ok()).ok_or_else(bad)?;
            let waiting_for_lock = w.next() == Some("1");
            Ok(RemoteJobState::Running {
                pid,
                waiting_for_lock,
            })
        }
        Some("lost") => Ok(RemoteJobState::Lost),
        _ => Err(bad()),
    }
}

/// Read `exit`/`pid` and check liveness (and whether `flock` has a child yet).
pub async fn poll(
    t: &dyn Transport,
    host: &HostCfg,
    job: &Job,
) -> Result<RemoteJobState, JobError> {
    require_unix(host)?;
    let out = t.exec(host, &poll_cmd(job), POLL_TIMEOUT).await?;
    if !out.success() {
        return Err(remote_err("poll", &out));
    }
    parse_poll(&out.stdout_lossy())
}

pub fn cancel_cmd(job: &Job, grace: Duration) -> RemoteCmd {
    sh(
        CANCEL_SH,
        "bw-cancel",
        [job.remote_dir.clone(), grace.as_secs().to_string()],
    )
}

/// `SIGTERM` the job's process group, wait `grace`, then `SIGKILL`. A job waiting on a lock has
/// only its `flock` killed.
pub async fn cancel(
    t: &dyn Transport,
    host: &HostCfg,
    job: &Job,
    grace: Duration,
) -> Result<(), JobError> {
    require_unix(host)?;
    let out = t
        .exec(host, &cancel_cmd(job, grace), grace + CANCEL_SLACK)
        .await?;
    if !out.success() {
        return Err(remote_err("cancel", &out));
    }
    tracing::debug!(job = %job.id, host = %host.id, result = %out.stdout_lossy().trim(), "job cancel");
    Ok(())
}

pub fn log_cmd(job: &Job, offset: u64, max: usize) -> RemoteCmd {
    sh(
        LOG_SH,
        "bw-log",
        [
            job.remote_dir.clone(),
            (offset + 1).to_string(),
            max.to_string(),
        ],
    )
}

/// Longest escape sequence held back across chunks; a longer unterminated one is malformed and
/// only its `ESC` is dropped.
const ESC_MAX: usize = 256;

/// Turn raw log bytes into display text. Returns the text and the number of bytes consumed
/// (the next read starts at `offset + consumed`).
///
/// Removed: control characters other than `\n` and `\t` (including `\r`, DEL and C1), and
/// terminal escape sequences (CSI `ESC [ ... final`, OSC `ESC ] ... BEL|ESC \`, nF such as
/// `ESC ( B`, two-byte `ESC x`). Invalid UTF-8 becomes U+FFFD. An incomplete UTF-8 character
/// or escape sequence at the end is not consumed unless `final_chunk`, so the next chunk reads
/// it whole.
pub fn sanitize_log(raw: &[u8], final_chunk: bool) -> (String, usize) {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0x1b {
            match escape_len(&raw[i..]) {
                Esc::Complete(n) => i += n,
                Esc::Incomplete if !final_chunk && raw.len() - i <= ESC_MAX => return (out, i),
                Esc::Incomplete | Esc::Malformed => i += 1,
            }
            continue;
        }
        let end = (i + 4).min(raw.len());
        match std::str::from_utf8(&raw[i..end]) {
            Ok(s) => i += push_first(&mut out, s),
            Err(e) if e.valid_up_to() > 0 => {
                let s = std::str::from_utf8(&raw[i..i + e.valid_up_to()]).unwrap_or_default();
                i += push_first(&mut out, s);
            }
            Err(e) => match e.error_len() {
                Some(n) => {
                    out.push('\u{fffd}');
                    i += n;
                }
                None if !final_chunk => return (out, i),
                None => {
                    out.push('\u{fffd}');
                    i = raw.len();
                }
            },
        }
    }
    (out, i)
}

/// Push the first char of `s` unless it is a control character; returns its byte length.
fn push_first(out: &mut String, s: &str) -> usize {
    let c = s.chars().next().unwrap_or('\0');
    if c == '\n' || c == '\t' || !c.is_control() {
        out.push(c);
    }
    c.len_utf8()
}

enum Esc {
    Complete(usize),
    Incomplete,
    Malformed,
}

/// Length of the escape sequence at the start of `b` (`b[0]` is `ESC`).
fn escape_len(b: &[u8]) -> Esc {
    let Some(&kind) = b.get(1) else {
        return Esc::Incomplete;
    };
    match kind {
        b'[' => {
            for (j, &c) in b.iter().enumerate().skip(2) {
                match c {
                    0x20..=0x3f => {}
                    0x40..=0x7e => return Esc::Complete(j + 1),
                    _ => return Esc::Malformed,
                }
            }
            Esc::Incomplete
        }
        b']' => {
            for (j, &c) in b.iter().enumerate().skip(2) {
                match c {
                    0x07 => return Esc::Complete(j + 1),
                    0x1b => {
                        return match b.get(j + 1) {
                            Some(b'\\') => Esc::Complete(j + 2),
                            Some(_) => Esc::Malformed,
                            None => Esc::Incomplete,
                        };
                    }
                    _ => {}
                }
            }
            Esc::Incomplete
        }
        // nF: intermediates 0x20..=0x2f, then a final byte (e.g. `ESC ( B`).
        0x20..=0x2f => {
            for (j, &c) in b.iter().enumerate().skip(2) {
                match c {
                    0x20..=0x2f => {}
                    0x30..=0x7e => return Esc::Complete(j + 1),
                    _ => return Esc::Malformed,
                }
            }
            Esc::Incomplete
        }
        0x30..=0x7e => Esc::Complete(2),
        _ => Esc::Malformed,
    }
}

/// `tail -c +<offset+1> log | head -c <max>`; `max` is capped at `limits::LOG_CHUNK_MAX`.
///
/// `next_offset` is `offset` plus the bytes consumed (see `sanitize_log`); clients must use it
/// rather than `data.len()`. `eof` is set when the job has ended and fewer than `max` bytes came
/// back.
pub async fn read_log(
    t: &dyn Transport,
    host: &HostCfg,
    job: &Job,
    offset: u64,
    max: usize,
) -> Result<LogChunk, JobError> {
    require_unix(host)?;
    let max = max.clamp(1, limits::LOG_CHUNK_MAX);
    let out = t
        .exec(host, &log_cmd(job, offset, max), LOG_TIMEOUT)
        .await?;
    if !out.success() {
        return Err(remote_err("log", &out));
    }
    let mut raw = out.stdout;
    raw.truncate(max);
    let ended = job.state.is_terminal();
    let eof = ended && raw.len() < max;
    let (data, consumed) = sanitize_log(&raw, eof);
    Ok(LogChunk {
        offset,
        data,
        eof,
        next_offset: offset + consumed as u64,
    })
}

pub fn prune_cmd(host: &HostCfg, older_than: Duration) -> RemoteCmd {
    let mins = older_than.as_secs().div_ceil(60).max(1);
    sh(
        PRUNE_SH,
        "bw-prune",
        [host.jobs_dir.clone(), mins.to_string()],
    )
}

/// Remove job dirs older than `older_than` on `host`; returns how many were removed.
pub async fn prune(
    t: &dyn Transport,
    host: &HostCfg,
    older_than: Duration,
) -> Result<u32, JobError> {
    require_unix(host)?;
    let out = t
        .exec(host, &prune_cmd(host, older_than), PRUNE_TIMEOUT)
        .await?;
    if !out.success() {
        return Err(remote_err("prune", &out));
    }
    out.stdout_lossy()
        .trim()
        .parse()
        .map_err(|_| JobError::Remote("prune: unexpected reply".into()))
}
