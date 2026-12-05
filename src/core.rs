//! The one API all front ends use (docs/PLAN.md section 2). Owned by WP0.
//!
//! CLI (WP10), TUI (WP11) and web (WP12) call only `Core`; none of them touches a `Transport`,
//! the queue or the state store directly. `Core` is thin: it validates names against config and
//! the current snapshot, enforces `monitor_only`, and delegates to the components below.
//! Changes to this file after WP0 go through the coordinator, not a parallel work package.
//!
//! Front-end contract (integration pass):
//! - Long-running front ends (TUI, `serve`) call `start_background` once; it fails unless this
//!   process owns the job index (see `jobs::owner`). One-shot CLI commands never call it; their
//!   job calls go to the owning process when there is one.
//! - Each attached client (the TUI for its lifetime, each open web page / SSE stream) holds a
//!   `client_attached()` guard; host polling pauses `CLIENT_IDLE` after the last one is dropped.
//! - Staleness comes from `freshness` / `freshness_all`; tmux listings from `tmux_sessions`
//!   (hides `bw-<job id>` sessions unless asked); job logs are followed with
//!   `LogChunk::next_offset`.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::clock::{Clock, SystemClock};
use crate::collector::{ClientGuard, Collector, Presence};
use crate::config::{CheckFinding, CheckLevel, Config, HostCfg};
use crate::error::{Error, Result};
use crate::jobs::JobsHandle;

/// How long `drive_jobs(.., DriveUntil::Started, ..)` waits for a queued job to launch.
pub const DRIVE_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Target of [`Core::drive_jobs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveUntil {
    /// Launched on its host (no longer `Queued` / `Starting`), or terminal.
    Started,
    /// `Succeeded`, `Failed`, `Cancelled` or `Lost`.
    Terminal,
}
use crate::jobs::queue::PruneReport;
use crate::model::{
    ActionReport, AdapterId, ClaudeSession, Event, HostCheck, HostId, HostView, Job, JobClass,
    JobId, JobRequest, JobState, LogChunk, SessionRef, Snapshot, TmuxSession, VmActionResult, VmOp,
    validate_ident,
};
use crate::paths::Paths;
use crate::sessions;
use crate::state::{HostDetail, HostFreshness, StateStore};
use crate::transport::{RemoteCmd, SshTransport, Transport};
use crate::vm::{self, VmAdapter};

#[derive(Debug)]
pub struct Core {
    cfg: Arc<Config>,
    paths: Paths,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    state: Arc<StateStore>,
    collector: Arc<Collector>,
    jobs: JobsHandle,
    presence: Arc<Presence>,
    adapters: Arc<Vec<Box<dyn VmAdapter>>>,
    shutdown: watch::Sender<bool>,
}

impl Core {
    /// Wire the components. Does not contact any host; call `start_background` (TUI, serve) or
    /// `refresh` (one-shot CLI commands). Does not take the job index lock: the first job call
    /// (or `is_job_owner` / `start_background`) takes it if it is free (this process then owns
    /// the job queue); otherwise job calls go to the owning process. `snapshot` never takes it.
    pub fn new(
        cfg: Config,
        paths: Paths,
        transport: Arc<dyn Transport>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        let cfg = Arc::new(cfg);
        let state = Arc::new(StateStore::new(&cfg, clock.clone()));
        let adapters: Arc<Vec<Box<dyn VmAdapter>>> = Arc::new(vm::registry());
        let presence = Presence::new();
        let collector = Arc::new(
            Collector::new(
                cfg.clone(),
                transport.clone(),
                state.clone(),
                clock.clone(),
                adapters.clone(),
            )
            .with_presence(presence.clone()),
        );
        let jobs = JobsHandle::open(
            &paths.jobs_index(),
            cfg.clone(),
            transport.clone(),
            clock.clone(),
            state.sender(),
            crate::export::from_config(&cfg.export),
        )?;
        let (shutdown, _) = watch::channel(false);
        Ok(Self {
            cfg,
            paths,
            transport,
            clock,
            state,
            collector,
            jobs,
            presence,
            adapters,
            shutdown,
        })
    }

    /// Production wiring: paths from the environment, config from disk, system `ssh`, wall clock.
    pub fn load() -> Result<Self> {
        let paths = Paths::from_env()?;
        let cfg = crate::config::load(&paths)?;
        let transport = Arc::new(SshTransport::new(paths.control_dir())?);
        Self::new(cfg, paths, transport, Arc::new(SystemClock))
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn now(&self) -> crate::model::Timestamp {
        self.clock.now()
    }

    /// Start polling, the job scheduler (reconciling jobs first) and, on Unix, the job request
    /// socket for one-shot commands. Stop with `shutdown`. For the TUI and `serve` only: refused
    /// unless this process owns the job index. Must be called inside a tokio runtime.
    pub fn start_background(&self) -> Result<Vec<JoinHandle<()>>> {
        let (Some(queue), Some(lock)) = (self.jobs.queue(), self.jobs.lock()) else {
            let index = self.paths.jobs_index();
            let pid = crate::jobs::owner::owner_pid(&index)
                .map_or_else(String::new, |p| format!(" (pid {p})"));
            return Err(Error::Refused(format!(
                "another buildwatch process{pid} owns the job index; stop it first"
            )));
        };
        #[cfg(unix)]
        let server = crate::jobs::owner::OwnerServer::bind(&self.paths.jobs_index(), lock)?;
        #[cfg(not(unix))]
        let _ = lock;
        let collector = self.collector.clone();
        let rx = self.shutdown.subscribe();
        let c = tokio::spawn(async move { collector.run(rx).await });
        let q = queue.clone();
        let rx = self.shutdown.subscribe();
        let qh = tokio::spawn(async move {
            if let Err(e) = q.reconcile(None).await {
                tracing::warn!(error = %e, "job reconcile failed");
            }
            q.run(rx).await
        });
        #[allow(unused_mut)]
        let mut handles = vec![c, qh];
        #[cfg(unix)]
        {
            let q = queue.clone();
            let rx = self.shutdown.subscribe();
            handles.push(tokio::spawn(async move { server.serve(q, rx).await }));
        }
        Ok(handles)
    }

    /// True when this process owns the job index (and runs the job queue in-process). Takes
    /// the lock if nobody holds it yet, like any job call.
    pub fn is_job_owner(&self) -> bool {
        self.jobs.is_owner()
    }

    /// Run the job queue in this one-shot process until job `id` reaches `until`: reconcile
    /// active jobs once, then `tick` every `interval`. When another process owns the queue it
    /// runs the job; this only waits for `until` there (`Started` returns at once). With
    /// `Started`, gives up after `DRIVE_START_LIMIT` and returns the job still `Queued` (its
    /// class slot is busy or the host is unreachable; it starts on the next job command, or
    /// in `serve` / the TUI). Jobs launched on a host keep running after this process exits.
    pub async fn drive_jobs(
        &self,
        id: &JobId,
        until: DriveUntil,
        interval: std::time::Duration,
    ) -> Result<Job> {
        let Some(queue) = self.jobs.queue() else {
            if until == DriveUntil::Started {
                return self.job(id).await;
            }
            loop {
                let j = self.job(id).await?;
                if j.state.is_terminal() {
                    return Ok(j);
                }
                tokio::time::sleep(interval).await;
            }
        };
        queue.reconcile(None).await?;
        let started = tokio::time::Instant::now();
        loop {
            queue.tick().await?;
            let j = self.job(id).await?;
            let done = match until {
                DriveUntil::Terminal => j.state.is_terminal(),
                DriveUntil::Started => {
                    !matches!(j.state, JobState::Queued | JobState::Starting)
                        || started.elapsed() >= DRIVE_START_LIMIT
                }
            };
            if done {
                return Ok(j);
            }
            tokio::time::sleep(interval).await;
        }
    }

    // ----- client presence ---------------------------------------------------------------

    /// Register an attached front-end client (the TUI for its lifetime, each open web page or
    /// SSE stream). Dropping the guard detaches it; host polling pauses
    /// `collector::CLIENT_IDLE` (5 minutes) after the last client detached. CLI one-shots do
    /// not attach.
    pub fn client_attached(&self) -> ClientGuard {
        self.presence.attach()
    }

    /// Clients attached now.
    pub fn clients(&self) -> usize {
        self.presence.clients()
    }

    /// True while background polling is paused for lack of clients.
    pub fn polling_paused(&self) -> bool {
        !self.presence.polling_wanted()
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    // ----- reading -----------------------------------------------------------------------

    /// Hosts from the state store plus jobs (from the owning process if that is not us, or the
    /// index file as last written; never takes the job index lock).
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let mut s = self.state.snapshot();
        s.jobs = self.jobs.list_passive().await?;
        s.generated_at = self.clock.now();
        Ok(s)
    }

    /// All hosts, or just `filter`.
    pub fn hosts(&self, filter: Option<&HostId>) -> Result<Vec<HostView>> {
        match filter {
            Some(id) => Ok(vec![self.host(id)?]),
            None => Ok(self.state.snapshot().hosts.into_values().collect()),
        }
    }

    pub fn host(&self, id: &HostId) -> Result<HostView> {
        self.state.host(id).ok_or_else(|| not_found("host", id))
    }

    /// Per-section freshness (`fresh` / `stale` after 3 intervals / `unknown` if never observed
    /// or while the host is down) of one host, at the current time.
    pub fn freshness(&self, id: &HostId) -> Result<HostFreshness> {
        self.state
            .freshness(id)
            .ok_or_else(|| not_found("host", id))
    }

    /// `freshness` for every configured host.
    pub fn freshness_all(&self) -> BTreeMap<HostId, HostFreshness> {
        self.state.freshness_all()
    }

    /// tmux sessions per host from the latest snapshot (all hosts, or just `host`). Hides
    /// buildwatch's own job sessions (`bw-<job id>`) unless `include_job_sessions`.
    pub fn tmux_sessions(
        &self,
        host: Option<&HostId>,
        include_job_sessions: bool,
    ) -> Result<BTreeMap<HostId, Vec<TmuxSession>>> {
        let views = self.hosts(host)?;
        Ok(views
            .into_iter()
            .map(|v| {
                let list = v.tmux.value.as_deref().unwrap_or_default();
                let shown = sessions::tmux::visible_sessions(list, include_job_sessions);
                (v.id, shown)
            })
            .collect())
    }

    /// Events (`HostUpdated`, `JobUpdated`). Job events come only in the owning process.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.state.subscribe()
    }

    /// Recipe names (for pickers and `/api/recipes`).
    pub fn recipes(&self) -> Vec<String> {
        self.cfg.recipes.keys().cloned().collect()
    }

    /// Repo names configured for `host`.
    pub fn repos_for(&self, host: &HostId) -> Vec<String> {
        self.cfg
            .repos
            .iter()
            .filter(|(_, m)| m.contains_key(host))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Probe now (one host, or every enabled host concurrently). With one host, its transport
    /// error is returned; with all hosts, failures are recorded in the state only.
    pub async fn refresh(&self, host: Option<&HostId>) -> Result<()> {
        match host {
            Some(id) => {
                self.host_cfg(id)?;
                self.collector.refresh_host(id).await?;
                Ok(())
            }
            None => {
                let ids: Vec<HostId> = self
                    .cfg
                    .hosts
                    .values()
                    .filter(|h| h.enabled)
                    .map(|h| h.id.clone())
                    .collect();
                let futs = ids.iter().map(|id| self.collector.refresh_host(id));
                for (id, r) in ids.iter().zip(futures::future::join_all(futs).await) {
                    if let Err(e) = r {
                        tracing::info!(host = %id, error = %e, "refresh failed");
                    }
                }
                Ok(())
            }
        }
    }

    /// `hosts check [H]`.
    pub async fn check_hosts(&self, host: Option<&HostId>) -> Result<Vec<HostCheck>> {
        let ids: Vec<HostId> = match host {
            Some(id) => vec![self.host_cfg(id)?.id.clone()],
            None => self.cfg.hosts.keys().cloned().collect(),
        };
        let futs = ids.iter().map(|id| self.collector.check_host(id));
        Ok(futures::future::join_all(futs).await)
    }

    // ----- jobs --------------------------------------------------------------------------

    pub async fn submit_job(&self, req: JobRequest) -> Result<Job> {
        let h = self.actionable_host(&req.host)?;
        self.cfg.recipe(&req.recipe)?;
        if let Some(repo) = &req.repo {
            self.cfg.repo_path(repo, &h.id)?;
        }
        Ok(self.jobs.submit(req).await?)
    }

    pub async fn cancel_job(&self, id: &JobId) -> Result<Job> {
        Ok(self.jobs.cancel(id).await?)
    }

    pub async fn jobs(&self) -> Result<Vec<Job>> {
        Ok(self.jobs.list().await?)
    }

    pub async fn job(&self, id: &JobId) -> Result<Job> {
        self.jobs.get(id).await.map_err(|e| match e {
            crate::jobs::JobError::UnknownJob(_) => not_found("job", id),
            e => e.into(),
        })
    }

    /// One log chunk from byte `offset`. Follow with `chunk.next_offset`, never
    /// `offset + data.len()` (escape sequences and control characters are removed).
    pub async fn job_log(&self, id: &JobId, offset: u64) -> Result<LogChunk> {
        Ok(self.jobs.log(id, offset).await?)
    }

    /// `job prune`: job dirs older than 14 days.
    pub async fn prune_jobs(&self) -> Result<PruneReport> {
        Ok(self.jobs.prune().await?)
    }

    // ----- VMs ---------------------------------------------------------------------------

    /// `status` runs inline; `start`/`stop` are queued as class `other` jobs.
    pub async fn vm_action(
        &self,
        host: &HostId,
        adapter: AdapterId,
        vm_name: &str,
        op: VmOp,
    ) -> Result<VmActionResult> {
        validate_ident(vm_name)?;
        let h = if op == VmOp::Status {
            self.host_cfg(host)?
        } else {
            self.actionable_host(host)?
        };
        let a = vm::find(&self.adapters, adapter).ok_or_else(|| not_found("adapter", adapter))?;
        if !h.vm_adapters.contains(&adapter) || !a.supports(h) {
            return Err(vm::VmError::Unsupported(adapter).into());
        }
        match op {
            VmOp::Status => Ok(VmActionResult::Report(
                a.act(self.transport.as_ref(), h, vm_name, op).await?,
            )),
            VmOp::Start | VmOp::Stop => {
                let cmd = a.op_cmd(h, vm_name, op)?;
                let label = format!("vm:{adapter}:{}:{vm_name}", op.as_str());
                let job = self
                    .jobs
                    .submit_cmd(&h.id, JobClass::Other, label, cmd)
                    .await?;
                Ok(VmActionResult::Job(job))
            }
        }
    }

    // ----- sessions ----------------------------------------------------------------------

    /// Kill a tmux or Claude session that the latest snapshot lists on `host`.
    pub async fn kill_session(&self, host: &HostId, target: &SessionRef) -> Result<ActionReport> {
        let h = self.actionable_host(host)?;
        let detail = self.detail(host)?;
        let t = self.transport.as_ref();
        match target {
            SessionRef::Tmux { name } => {
                listed_tmux(&detail, name)?;
                Ok(sessions::tmux::kill_session(t, h, name).await?)
            }
            SessionRef::Claude { pid } => {
                let s = listed_claude(&detail, *pid)?;
                Ok(sessions::claude::kill(t, h, &s, &detail.panes).await?)
            }
        }
    }

    /// The remote command an attach runs (validated against the snapshot).
    pub fn attach_cmd(&self, host: &HostId, target: &SessionRef) -> Result<RemoteCmd> {
        self.actionable_host(host)?;
        let detail = self.detail(host)?;
        match target {
            SessionRef::Tmux { name } => {
                listed_tmux(&detail, name)?;
                Ok(sessions::tmux::attach_cmd(name)?)
            }
            SessionRef::Claude { pid } => {
                let s = listed_claude(&detail, *pid)?;
                Ok(sessions::claude::attach_cmd(&s)?)
            }
        }
    }

    /// Interactive attach in this terminal (`ssh -t`). The TUI suspends around this call.
    pub fn attach(&self, host: &HostId, target: &SessionRef) -> Result<std::process::ExitStatus> {
        let cmd = self.attach_cmd(host, target)?;
        Ok(self.transport.interactive(self.host_cfg(host)?, &cmd)?)
    }

    /// Copyable `ssh -t ...` command for the web UI (owner decision 9).
    pub fn attach_command_line(&self, host: &HostId, target: &SessionRef) -> Result<String> {
        let cmd = self.attach_cmd(host, target)?;
        Ok(self
            .transport
            .attach_command_line(self.host_cfg(host)?, &cmd)?)
    }

    // ----- dev aids ----------------------------------------------------------------------

    /// `probe --record <H> <dir>`: capture scrubbed fixtures. Returns the files written.
    pub async fn probe_record(&self, host: &HostId, dir: &std::path::Path) -> Result<Vec<String>> {
        let h = self.host_cfg(host)?;
        Ok(crate::probe::record(
            self.transport.as_ref(),
            h,
            dir,
            crate::collector::PROBE_TIMEOUT,
        )
        .await?)
    }

    /// `doctor`: local ControlPath dir, then reachability and tool presence per enabled host.
    pub async fn doctor(&self) -> Vec<CheckFinding> {
        let mut out = Vec::new();
        let cm = self.paths.control_dir();
        match crate::fsutil::is_group_or_world_accessible(&cm) {
            Ok(false) => out.push(finding(
                CheckLevel::Ok,
                format!("{} is private", cm.display()),
            )),
            Ok(true) => out.push(finding(
                CheckLevel::Error,
                format!("{} is accessible by others; chmod 700 it", cm.display()),
            )),
            Err(e) => out.push(finding(CheckLevel::Warn, format!("{}: {e}", cm.display()))),
        }
        for check in self.check_hosts(None).await.unwrap_or_default() {
            let level = if check.reachable {
                CheckLevel::Ok
            } else {
                CheckLevel::Error
            };
            let msg = match (&check.rtt_ms, &check.error) {
                (Some(ms), _) => format!("{}: reachable in {ms} ms", check.host),
                (None, Some(e)) => format!("{}: unreachable: {e}", check.host),
                (None, None) => format!("{}: unreachable", check.host),
            };
            out.push(finding(level, msg));
            if !check.reachable {
                continue;
            }
            let Ok(h) = self.host_cfg(&check.host) else {
                continue;
            };
            if !h.os.is_unix() {
                continue;
            }
            for tool in ["tmux", "flock", "cargo"] {
                let cmd = RemoteCmd::new(["sh", "-c", "command -v \"$1\"", "sh", tool]);
                let ok = self
                    .transport
                    .exec(h, &cmd, std::time::Duration::from_secs(15))
                    .await
                    .map(|o| o.success())
                    .unwrap_or(false);
                let level = if ok { CheckLevel::Ok } else { CheckLevel::Warn };
                let verb = if ok { "found" } else { "missing" };
                out.push(finding(level, format!("{}: {tool} {verb}", h.id)));
            }
        }
        out
    }

    // ----- helpers -----------------------------------------------------------------------

    fn host_cfg(&self, id: &HostId) -> Result<&HostCfg> {
        Ok(self.cfg.host(id)?)
    }

    /// A host that accepts actions (enabled, not `monitor_only`).
    fn actionable_host(&self, id: &HostId) -> Result<&HostCfg> {
        let h = self.host_cfg(id)?;
        if !h.enabled {
            return Err(Error::Refused(format!("host {id} is disabled")));
        }
        if h.monitor_only {
            return Err(Error::Refused(format!("host {id} is monitor-only")));
        }
        Ok(h)
    }

    fn detail(&self, id: &HostId) -> Result<HostDetail> {
        self.state
            .host_detail(id)
            .ok_or_else(|| not_found("host", id))
    }
}

fn not_found(kind: &'static str, name: impl std::fmt::Display) -> Error {
    Error::NotFound {
        kind,
        name: name.to_string(),
    }
}

fn finding(level: CheckLevel, message: String) -> CheckFinding {
    CheckFinding { level, message }
}

fn listed_tmux(detail: &HostDetail, name: &str) -> Result<()> {
    validate_ident(name)?;
    let listed = detail
        .view
        .tmux
        .value
        .as_ref()
        .is_some_and(|v| v.iter().any(|s| s.name == name));
    if listed {
        Ok(())
    } else {
        Err(not_found("tmux session", name))
    }
}

fn listed_claude(detail: &HostDetail, pid: u32) -> Result<ClaudeSession> {
    detail
        .view
        .claude
        .value
        .as_ref()
        .and_then(|v| v.iter().find(|s| s.pid == pid).cloned())
        .ok_or_else(|| not_found("claude session", pid))
}
