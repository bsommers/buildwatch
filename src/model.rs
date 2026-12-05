//! Shared data model (docs/PLAN.md section 5). Owned by WP0.
//!
//! Every front end (CLI `--json`, TUI, web API) and every collector speaks these types. Field
//! names and serde representations are a public contract: add fields with `#[serde(default)]`,
//! never rename or remove them.
//!
//! Timestamps are milliseconds since the Unix epoch (UTC), serialized as JSON integers.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Size caps for untrusted remote output (docs/PLAN.md section 7).
pub mod limits {
    /// Max bytes read from one probe run.
    pub const PROBE_OUTPUT_MAX: usize = 1024 * 1024;
    /// Max bytes per log tail chunk (`job log`, `/api/jobs/{id}/log`).
    pub const LOG_CHUNK_MAX: usize = 256 * 1024;
    /// Max bytes read from one `~/.claude/sessions/<pid>.json` file.
    pub const CLAUDE_FILE_MAX: usize = 16 * 1024;
    /// Max chars of a redacted argv summary.
    pub const SUMMARY_MAX: usize = 200;
    /// Max length of an identifier that reaches a remote command.
    pub const IDENT_MAX: usize = 64;
}

// ---------------------------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------------------------

/// Milliseconds since the Unix epoch, UTC.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub const fn from_millis(ms: i64) -> Self {
        Self(ms)
    }

    pub const fn from_secs(s: i64) -> Self {
        Self(s.saturating_mul(1000))
    }

    pub const fn millis(self) -> i64 {
        self.0
    }

    /// Wall-clock now. Code that needs a testable clock takes `&dyn crate::clock::Clock` instead.
    pub fn now_system() -> Self {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self(ms)
    }

    pub fn saturating_add(self, d: Duration) -> Self {
        Self(self.0.saturating_add(d.as_millis() as i64))
    }

    /// Time elapsed from `earlier` to `self`; zero if `earlier` is later.
    pub fn since(self, earlier: Timestamp) -> Duration {
        Duration::from_millis(self.0.saturating_sub(earlier.0).max(0) as u64)
    }
}

// ---------------------------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------------------------

/// An identifier failed the allowlist `^[A-Za-z0-9._:@-]{1,64}$` (and must not start with `-`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid identifier {0:?}: must match [A-Za-z0-9._:@-]{{1,64}} and not start with '-'")]
pub struct IdentError(pub String);

/// Validate an identifier that may reach a remote command (session, VM, job, recipe, host names).
///
/// Allowlist from docs/PLAN.md section 3, plus: a leading `-` is rejected so an identifier can
/// never be read as an option by a remote tool.
pub fn validate_ident(s: &str) -> Result<(), IdentError> {
    let ok = !s.is_empty()
        && s.len() <= limits::IDENT_MAX
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(IdentError(s.chars().take(80).collect()))
    }
}

macro_rules! ident_newtype {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Result<Self, IdentError> {
                let s = s.into();
                validate_ident(&s)?;
                Ok(Self(s))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdentError;
            fn try_from(s: String) -> Result<Self, IdentError> {
                Self::new(s)
            }
        }

        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.0
            }
        }

        impl FromStr for $name {
            type Err = IdentError;
            fn from_str(s: &str) -> Result<Self, IdentError> {
                Self::new(s)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

ident_newtype!(
    /// Host alias as used in config (`buildbox`, `mac`, ...). Never a real host name in the repo.
    HostId
);
ident_newtype!(
    /// buildwatch job id, e.g. `20261204-153000-a1b2`.
    JobId
);

/// Operating system family of a host. Decides the probe script and the remote quoting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub fn is_unix(self) -> bool {
        !matches!(self, Os::Windows)
    }
}

/// VM adapter identity (docs/PLAN.md section 9). Serialized as the tool name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AdapterId {
    #[serde(rename = "lin-devvm")]
    LinDevvm,
    #[serde(rename = "win-devvm")]
    WinDevvm,
    #[serde(rename = "tart")]
    Tart,
    #[serde(rename = "cvm")]
    Cvm,
    #[serde(rename = "gha-vm-runners")]
    GhaVmRunners,
}

impl AdapterId {
    pub const ALL: [AdapterId; 5] = [
        AdapterId::LinDevvm,
        AdapterId::WinDevvm,
        AdapterId::Tart,
        AdapterId::Cvm,
        AdapterId::GhaVmRunners,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AdapterId::LinDevvm => "lin-devvm",
            AdapterId::WinDevvm => "win-devvm",
            AdapterId::Tart => "tart",
            AdapterId::Cvm => "cvm",
            AdapterId::GhaVmRunners => "gha-vm-runners",
        }
    }
}

impl fmt::Display for AdapterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AdapterId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        AdapterId::ALL
            .into_iter()
            .find(|a| a.as_str() == s)
            .ok_or_else(|| {
                let names: Vec<&str> = AdapterId::ALL.iter().map(|a| a.as_str()).collect();
                format!("unknown adapter (expected one of: {})", names.join(", "))
            })
    }
}

// ---------------------------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------------------------

/// Everything buildwatch currently knows. `/api/snapshot`, `status --json`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub hosts: BTreeMap<HostId, HostView>,
    pub jobs: Vec<Job>,
    pub generated_at: Timestamp,
}

/// One host's latest readings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostView {
    pub id: HostId,
    pub os: Os,
    pub reach: Reach,
    pub metrics: Section<Metrics>,
    pub builds: Section<Vec<BuildProc>>,
    pub tmux: Section<Vec<TmuxSession>>,
    pub claude: Section<Vec<ClaudeSession>>,
    pub vms: Section<Vec<Vm>>,
    /// Host is configured `monitor_only` (no dispatch, no VM or session actions).
    #[serde(default)]
    pub monitor_only: bool,
}

impl HostView {
    /// A host nothing has been observed for yet.
    pub fn unknown(id: HostId, os: Os) -> Self {
        Self {
            id,
            os,
            reach: Reach::Unknown,
            metrics: Section::default(),
            builds: Section::default(),
            tmux: Section::default(),
            claude: Section::default(),
            vms: Section::default(),
            monitor_only: false,
        }
    }
}

/// Reachability over SSH.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Reach {
    Up {
        rtt_ms: u32,
    },
    Down {
        since: Timestamp,
        error: String,
        next_try: Timestamp,
    },
    #[default]
    Unknown,
}

/// One reading with its freshness. A section that fails to parse carries `error` and keeps the
/// previous `value` (front ends show it as stale).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section<T> {
    pub value: Option<T>,
    pub observed_at: Option<Timestamp>,
    pub error: Option<String>,
}

impl<T> Default for Section<T> {
    fn default() -> Self {
        Self {
            value: None,
            observed_at: None,
            error: None,
        }
    }
}

/// How a front end should present a section (docs/PLAN.md section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    /// Older than 3 poll intervals.
    Stale,
    /// Never observed, or the host is down.
    Unknown,
}

impl<T> Section<T> {
    pub fn ok(value: T, at: Timestamp) -> Self {
        Self {
            value: Some(value),
            observed_at: Some(at),
            error: None,
        }
    }

    pub fn failed(error: impl Into<String>, at: Timestamp) -> Self {
        Self {
            value: None,
            observed_at: Some(at),
            error: Some(error.into()),
        }
    }

    /// Fresh if observed within 3 x `interval` of `now`; Unknown if never observed.
    pub fn freshness(&self, now: Timestamp, interval: Duration) -> Freshness {
        match self.observed_at {
            None => Freshness::Unknown,
            Some(at) if now.since(at) > interval.saturating_mul(3) => Freshness::Stale,
            Some(_) => Freshness::Fresh,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Metrics {
    pub load: [f32; 3],
    pub cpus: u16,
    /// Bytes.
    pub mem_total: u64,
    /// Bytes.
    pub mem_avail: u64,
    pub disks: Vec<Disk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Disk {
    pub mount: String,
    /// Bytes.
    pub total: u64,
    /// Bytes.
    pub avail: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildKind {
    Cargo,
    Verify,
    Flock,
    Script,
}

/// A build-like process seen on a host (not necessarily started by buildwatch).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildProc {
    pub kind: BuildKind,
    pub pid: u32,
    pub pgid: u32,
    pub cwd: Option<String>,
    pub elapsed_s: u64,
    /// Redacted, truncated argv (`crate::redact::summarize_argv`).
    pub summary: String,
    /// For `Flock`: the lock file path, when known.
    #[serde(default)]
    pub lock: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxSession {
    pub name: String,
    pub windows: u16,
    pub attached: bool,
    pub created: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeSession {
    pub pid: u32,
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: String,
    pub status: Option<String>,
    pub started: Timestamp,
    pub updated: Option<Timestamp>,
    pub version: Option<String>,
    /// `session:window.pane` when the process runs inside tmux; attach is offered only then.
    pub tmux: Option<String>,
    /// Process start time as reported by the host (`ps -o lstart` / `Get-Process`), used to
    /// re-check the pid right before a kill.
    #[serde(default)]
    pub proc_start: Option<String>,
    /// How the session was found.
    #[serde(default)]
    pub source: ClaudeSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeSource {
    /// `~/.claude/sessions/<pid>.json` (Claude Code 2.x+).
    #[default]
    SessionFile,
    /// Process scan fallback.
    ProcessScan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vm {
    pub adapter: AdapterId,
    pub name: String,
    pub state: VmState,
    pub caps: VmCaps,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Running,
    Stopped,
    Starting,
    Stopping,
    Paused,
    Unknown,
}

/// Which actions buildwatch offers for a VM. A monitor-only VM has only `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VmCaps {
    pub start: bool,
    pub stop: bool,
    pub status: bool,
}

/// VM operations. No destroy, reset or rollback in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmOp {
    Start,
    Stop,
    Status,
}

impl VmOp {
    pub fn as_str(self) -> &'static str {
        match self {
            VmOp::Start => "start",
            VmOp::Stop => "stop",
            VmOp::Status => "status",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobClass {
    /// Concurrency 1 per host, enforced host-side with `flock <verify_lock>`.
    Verify,
    /// Up to `build_slots` per host.
    Build,
    /// Unbounded (VM start/stop and the like).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Starting,
    Running,
    Succeeded,
    Failed,
    Cancelling,
    Cancelled,
    Lost,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled | JobState::Lost
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub host: HostId,
    /// Recipe name, or `vm:<adapter>:<op>:<vm>` for VM operations.
    pub recipe: String,
    #[serde(default)]
    pub repo: Option<String>,
    pub class: JobClass,
    pub state: JobState,
    pub queued_at: Timestamp,
    pub started_at: Option<Timestamp>,
    pub ended_at: Option<Timestamp>,
    pub exit_code: Option<i32>,
    /// Job directory on the host (`~/.cache/buildwatch/jobs/<id>`).
    pub remote_dir: String,
    /// Running, but its `flock` has no child yet (someone else holds the lock).
    #[serde(default)]
    pub waiting_for_lock: bool,
    /// Last error or note, for display.
    #[serde(default)]
    pub note: Option<String>,
    /// The resolved command, stored for jobs whose command does not come from a recipe (VM
    /// start/stop), so a queued job still has it after a restart. `None` for recipe jobs, which
    /// are resolved from config when they start. Built only from config and adapter operations,
    /// never from free text, and it holds no secrets. Boxed to keep `Job` (and `Event`) small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Box<JobCmd>>,
}

/// A job's command as stored in the job index (`argv`, optional `cwd`, extra `env`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobCmd {
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// What a front end submits (`job run`, `POST /api/jobs`). Only names that exist in config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRequest {
    pub host: HostId,
    pub recipe: String,
    #[serde(default)]
    pub repo: Option<String>,
}

/// A chunk of a job log, read by byte offset (`/api/jobs/{id}/log?offset=N`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LogChunk {
    /// Offset of the first byte of `data`.
    pub offset: u64,
    /// Lossy UTF-8 with control characters and terminal escape sequences removed (`\n` and
    /// `\t` kept), so `data.len()` is not the number of bytes consumed: use `next_offset`.
    pub data: String,
    /// True when the job has ended and no more bytes follow.
    pub eof: bool,
    /// Offset to request next. Bytes of an incomplete UTF-8 character or escape sequence at the
    /// end of a chunk are not consumed; they are read again with the next chunk.
    #[serde(default)]
    pub next_offset: u64,
}

// ---------------------------------------------------------------------------------------------
// Actions and events
// ---------------------------------------------------------------------------------------------

/// Which session a kill or attach names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRef {
    Tmux { name: String },
    Claude { pid: u32 },
}

/// Result of a synchronous action (kill, VM status).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActionReport {
    pub ok: bool,
    pub message: String,
    /// Set when the action was queued as a job.
    #[serde(default)]
    pub job: Option<JobId>,
}

/// Result of a VM action: `status` runs inline, `start`/`stop` become jobs (docs/PLAN.md s. 9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VmActionResult {
    Report(ActionReport),
    Job(Job),
}

/// Result of `hosts check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCheck {
    pub host: HostId,
    pub reachable: bool,
    pub rtt_ms: Option<u32>,
    pub error: Option<String>,
}

/// Change notifications on the broadcast channel; the web page receives them over SSE.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    /// Boxed: a `HostView` is much larger than a `Job`.
    HostUpdated(Box<HostView>),
    JobUpdated(Job),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;

    fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + fmt::Debug>(v: &T) {
        let json = serde_json::to_string(v).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, v, "json: {json}");
    }

    fn h(s: &str) -> HostId {
        HostId::new(s).unwrap()
    }

    fn job(state: JobState) -> Job {
        Job {
            id: JobId::new("20261204-153000-a1b2").unwrap(),
            host: h("buildbox"),
            recipe: "verify".into(),
            repo: Some("myproject".into()),
            class: JobClass::Verify,
            state,
            queued_at: Timestamp(1_000),
            started_at: Some(Timestamp(2_000)),
            ended_at: None,
            exit_code: Some(0),
            remote_dir: "~/.cache/buildwatch/jobs/20261204-153000-a1b2".into(),
            waiting_for_lock: true,
            note: None,
            cmd: None,
        }
    }

    fn full_host() -> HostView {
        let at = Timestamp(1_733_000_000_000);
        HostView {
            id: h("buildbox"),
            os: Os::Linux,
            reach: Reach::Up { rtt_ms: 23 },
            metrics: Section::ok(
                Metrics {
                    load: [1.5, 0.25, 0.125],
                    cpus: 24,
                    mem_total: 64 << 30,
                    mem_avail: 40 << 30,
                    disks: vec![Disk {
                        mount: "/".into(),
                        total: 1 << 40,
                        avail: 1 << 39,
                    }],
                },
                at,
            ),
            builds: Section::ok(
                vec![BuildProc {
                    kind: BuildKind::Flock,
                    pid: 10,
                    pgid: 10,
                    cwd: Some("/w".into()),
                    elapsed_s: 5,
                    summary: "flock verify.lock scripts/verify.sh".into(),
                    lock: Some("~/verify.lock".into()),
                }],
                at,
            ),
            tmux: Section::ok(
                vec![TmuxSession {
                    name: "main".into(),
                    windows: 3,
                    attached: false,
                    created: Timestamp(5),
                }],
                at,
            ),
            claude: Section::failed("parse error", at),
            vms: Section::ok(
                vec![Vm {
                    adapter: AdapterId::GhaVmRunners,
                    name: "runner-1".into(),
                    state: VmState::Paused,
                    caps: VmCaps {
                        start: true,
                        stop: true,
                        status: true,
                    },
                    detail: None,
                }],
                at,
            ),
            monitor_only: true,
        }
    }

    #[test]
    fn snapshot_roundtrip() {
        let mut hosts = BTreeMap::new();
        hosts.insert(h("buildbox"), full_host());
        hosts.insert(h("mac"), HostView::unknown(h("mac"), Os::Macos));
        let snap = Snapshot {
            hosts,
            jobs: vec![job(JobState::Running)],
            generated_at: Timestamp(7),
        };
        roundtrip(&snap);
    }

    #[test]
    fn reach_variants_roundtrip_and_tag() {
        for r in [
            Reach::Up { rtt_ms: 1 },
            Reach::Down {
                since: Timestamp(1),
                error: "timeout".into(),
                next_try: Timestamp(2),
            },
            Reach::Unknown,
        ] {
            roundtrip(&r);
        }
        let j = serde_json::to_string(&Reach::Up { rtt_ms: 9 }).unwrap();
        assert_eq!(j, r#"{"state":"up","rtt_ms":9}"#);
    }

    #[test]
    fn job_states_roundtrip() {
        for s in [
            JobState::Queued,
            JobState::Starting,
            JobState::Running,
            JobState::Succeeded,
            JobState::Failed,
            JobState::Cancelling,
            JobState::Cancelled,
            JobState::Lost,
        ] {
            roundtrip(&job(s));
        }
        assert!(JobState::Lost.is_terminal());
        assert!(!JobState::Cancelling.is_terminal());
    }

    #[test]
    fn claude_session_roundtrip_and_defaults() {
        let s = ClaudeSession {
            pid: 4242,
            session_id: "abc-123".into(),
            name: Some("refactor".into()),
            cwd: "/home/u/src/x".into(),
            status: Some("busy".into()),
            started: Timestamp(1),
            updated: Some(Timestamp(2)),
            version: Some("2.1.0".into()),
            tmux: Some("main:1.0".into()),
            proc_start: Some("Thu Dec  4 10:00:00 2026".into()),
            source: ClaudeSource::ProcessScan,
        };
        roundtrip(&s);
        // Fields added after section 5 of the plan default when absent.
        let minimal = r#"{"pid":1,"session_id":"s","name":null,"cwd":"/","status":null,
            "started":0,"updated":null,"version":null,"tmux":null}"#;
        let back: ClaudeSession = serde_json::from_str(minimal).unwrap();
        assert_eq!(back.source, ClaudeSource::SessionFile);
        assert_eq!(back.proc_start, None);
    }

    #[test]
    fn events_and_actions_roundtrip() {
        roundtrip(&Event::HostUpdated(Box::new(full_host())));
        roundtrip(&Event::JobUpdated(job(JobState::Failed)));
        roundtrip(&SessionRef::Tmux {
            name: "bw-1".into(),
        });
        roundtrip(&SessionRef::Claude { pid: 3 });
        roundtrip(&VmActionResult::Job(job(JobState::Queued)));
        roundtrip(&VmActionResult::Report(ActionReport {
            ok: true,
            message: "running".into(),
            job: None,
        }));
        roundtrip(&JobRequest {
            host: h("buildbox"),
            recipe: "verify".into(),
            repo: None,
        });
        roundtrip(&LogChunk {
            offset: 262_144,
            data: "line\n".into(),
            eof: true,
            next_offset: 262_149,
        });
        let mut vm_job = job(JobState::Queued);
        vm_job.cmd = Some(Box::new(JobCmd {
            argv: vec!["cvm".into(), "start".into(), "a".into()],
            cwd: Some("~/x".into()),
            env: [("K".to_string(), "v".to_string())].into(),
        }));
        roundtrip(&vm_job);
        // Older index lines have no `cmd`; recipe jobs do not write one.
        let plain = serde_json::to_value(job(JobState::Queued)).unwrap();
        assert!(plain.get("cmd").is_none());
        let back: Job = serde_json::from_value(plain).unwrap();
        assert_eq!(back.cmd, None);
        roundtrip(&HostCheck {
            host: h("mac"),
            reachable: false,
            rtt_ms: None,
            error: Some("connect".into()),
        });
        for op in [VmOp::Start, VmOp::Stop, VmOp::Status] {
            roundtrip(&op);
        }
        let ev = serde_json::to_value(Event::JobUpdated(job(JobState::Queued))).unwrap();
        assert_eq!(ev["type"], "JobUpdated");
    }

    #[test]
    fn adapter_ids_serialize_as_tool_names() {
        for a in AdapterId::ALL {
            roundtrip(&a);
            assert_eq!(
                serde_json::to_string(&a).unwrap(),
                format!("\"{}\"", a.as_str())
            );
            assert_eq!(a.as_str().parse::<AdapterId>().unwrap(), a);
        }
        assert!("destroy".parse::<AdapterId>().is_err());
    }

    #[test]
    fn idents_are_allowlisted() {
        for ok in [
            "buildbox",
            "a",
            "bw-20261204.1",
            "sess:1.0",
            "user@host",
            &"x".repeat(64),
        ] {
            assert!(validate_ident(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-rf",
            "a b",
            "a;b",
            "$(x)",
            "a/b",
            "é",
            &"x".repeat(65),
            "a\nb",
        ] {
            assert!(validate_ident(bad).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<HostId>("\"bad host\"").is_err());
        roundtrip(&h("mac"));
    }

    #[test]
    fn freshness() {
        let s = Section::ok(1u8, Timestamp(0));
        let i = Duration::from_secs(10);
        assert_eq!(s.freshness(Timestamp(30_000), i), Freshness::Fresh);
        assert_eq!(s.freshness(Timestamp(30_001), i), Freshness::Stale);
        assert_eq!(
            Section::<u8>::default().freshness(Timestamp(0), i),
            Freshness::Unknown
        );
    }
}
