//! Per-host FIFO queue with class limits: `verify` 1, `build` `host.build_slots`, `other`
//! unbounded (docs/PLAN.md section 10). Owned by WP8.
//!
//! State lives in memory (a `Vec<Job>` in queue order) and every change is appended to the
//! `JobStore`, published as `Event::JobUpdated` and handed to the exporters. Scheduling steps
//! (`tick`, `submit`'s immediate start, `cancel`, `reconcile`) are serialized by one async lock.
//! The verify limit is also enforced on the host by `flock <verify_lock>` (see `remote`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{broadcast, watch};

use super::{JobError, JobStore, LaunchSpec, RemoteJobState, remote};
use crate::clock::Clock;
use crate::config::{Config, ConfigError, HostCfg};
use crate::export::Exporter;
use crate::model::{Event, HostId, Job, JobClass, JobId, JobRequest, JobState, LogChunk, limits};
use crate::transport::{RemoteCmd, Transport, TransportError};

/// Retention for `job prune` (docs/PLAN.md section 10).
pub const PRUNE_AFTER: Duration = Duration::from_secs(14 * 24 * 3600);
/// Grace between `SIGTERM` and `SIGKILL` on cancel.
pub const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// Scheduler interval when no host configures one.
const DEFAULT_TICK: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct JobQueue {
    cfg: Arc<Config>,
    transport: Arc<dyn Transport>,
    store: JobStore,
    clock: Arc<dyn Clock>,
    events: broadcast::Sender<Event>,
    exporters: Vec<Box<dyn Exporter>>,
    /// All known jobs in queue order.
    jobs: Mutex<Vec<Job>>,
    /// Serializes scheduling steps.
    sched: tokio::sync::Mutex<()>,
}

/// Result of `job prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PruneReport {
    pub removed_remote: u32,
    pub removed_local: u32,
    pub errors: Vec<String>,
}

fn is_active(s: JobState) -> bool {
    matches!(
        s,
        JobState::Starting | JobState::Running | JobState::Cancelling
    )
}

fn dispatchable(h: &HostCfg) -> Result<(), JobError> {
    if h.monitor_only {
        return Err(JobError::MonitorOnly(h.id.clone()));
    }
    if !h.os.is_unix() {
        return Err(JobError::Remote(format!(
            "host {} is not a Unix host; job dispatch needs sh",
            h.id
        )));
    }
    Ok(())
}

fn is_connect(e: &JobError) -> bool {
    matches!(e, JobError::Transport(TransportError::Connect(_)))
}

fn is_unreachable(e: &JobError) -> bool {
    matches!(e, JobError::Transport(t) if t.is_unreachable())
}

impl JobQueue {
    /// Loads the store; does not contact hosts (call `reconcile`).
    pub fn new(
        cfg: Arc<Config>,
        transport: Arc<dyn Transport>,
        store: JobStore,
        clock: Arc<dyn Clock>,
        events: broadcast::Sender<Event>,
        exporters: Vec<Box<dyn Exporter>>,
    ) -> Result<Self, JobError> {
        let jobs = store.load()?;
        Ok(Self {
            cfg,
            transport,
            store,
            clock,
            events,
            exporters,
            jobs: Mutex::new(jobs),
            sched: tokio::sync::Mutex::new(()),
        })
    }

    /// Resolve a recipe job (`{repo}` substitution, env, class) and enqueue it.
    pub async fn submit(&self, req: JobRequest) -> Result<Job, JobError> {
        let h = self.cfg.host(&req.host)?;
        dispatchable(h)?;
        let recipe = self.cfg.recipe(&req.recipe)?;
        let job = self.new_job(&h.id, recipe.class, req.recipe.clone(), req.repo.clone());
        // Resolve now so a bad request fails at submit, not later in the scheduler.
        self.launch_spec(&job)?;
        self.enqueue(job).await
    }

    /// Enqueue an already-resolved command (VM start/stop as class `Other`). The command is
    /// stored in the job (`Job::cmd`) and the job index, so a queued job survives a restart.
    pub async fn submit_cmd(
        &self,
        host: &HostId,
        class: JobClass,
        label: String,
        cmd: RemoteCmd,
    ) -> Result<Job, JobError> {
        let h = self.cfg.host(host)?;
        dispatchable(h)?;
        if cmd.argv.is_empty() {
            return Err(JobError::Remote("empty command".into()));
        }
        let mut job = self.new_job(&h.id, class, label, None);
        job.cmd = Some(Box::new(super::job_cmd(&cmd)));
        self.enqueue(job).await
    }

    /// Queued: dropped locally. Running: `remote::cancel`, then `Cancelled`.
    pub async fn cancel(&self, id: &JobId) -> Result<Job, JobError> {
        let _g = self.sched.lock().await;
        let job = self
            .get(id)
            .ok_or_else(|| JobError::UnknownJob(id.to_string()))?;
        if job.state.is_terminal() {
            return Err(JobError::BadState {
                id: id.clone(),
                state: format!("{:?}", job.state).to_lowercase(),
                action: "cancel",
            });
        }
        let now = self.clock.now();
        if job.state == JobState::Queued {
            let j = self.set(id, |j| {
                j.state = JobState::Cancelled;
                j.ended_at = Some(now);
            });
            return self.publish_get(id, j).await;
        }
        let h = self.cfg.host(&job.host)?;
        let j = self.set(id, |j| j.state = JobState::Cancelling);
        self.publish(j).await;
        match remote::cancel(self.transport.as_ref(), h, &job, CANCEL_GRACE).await {
            Ok(()) => {
                let now = self.clock.now();
                let j = self.set(id, |j| {
                    j.state = JobState::Cancelled;
                    j.ended_at = Some(now);
                    j.waiting_for_lock = false;
                    j.note = None;
                });
                self.publish_get(id, j).await
            }
            Err(e) => {
                let note = e.to_string();
                let j = self.set(id, |j| j.note = Some(note));
                self.publish(j).await;
                Err(e)
            }
        }
    }

    pub fn list(&self) -> Vec<Job> {
        self.jobs.lock().unwrap().clone()
    }

    pub fn get(&self, id: &JobId) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| &j.id == id)
            .cloned()
    }

    pub async fn log(&self, id: &JobId, offset: u64) -> Result<LogChunk, JobError> {
        let job = self
            .get(id)
            .ok_or_else(|| JobError::UnknownJob(id.to_string()))?;
        let never_launched =
            job.started_at.is_none() && !matches!(job.state, JobState::Starting | JobState::Lost);
        if never_launched {
            return Ok(LogChunk {
                offset,
                data: String::new(),
                eof: job.state.is_terminal(),
                next_offset: offset,
            });
        }
        let h = self.cfg.host(&job.host)?;
        remote::read_log(
            self.transport.as_ref(),
            h,
            &job,
            offset,
            limits::LOG_CHUNK_MAX,
        )
        .await
    }

    /// Startup and after reconnect: read each non-terminal job's dir on its host; `exit` means
    /// finished, live pid means running, otherwise `Lost`.
    pub async fn reconcile(&self, host: Option<&HostId>) -> Result<(), JobError> {
        let _g = self.sched.lock().await;
        let todo: Vec<Job> = self
            .list()
            .into_iter()
            .filter(|j| is_active(j.state) && host.is_none_or(|h| &j.host == h))
            .collect();
        for job in todo {
            let Ok(h) = self.cfg.host(&job.host) else {
                let j = self.finish(
                    &job.id,
                    JobState::Lost,
                    None,
                    Some("host no longer configured".into()),
                );
                self.publish(j).await;
                continue;
            };
            match remote::poll(self.transport.as_ref(), h, &job).await {
                Ok(st) => self.apply_poll(&job, h, st, false).await,
                Err(e) => {
                    tracing::debug!(job = %job.id, host = %job.host, error = %e, "reconcile poll failed")
                }
            }
        }
        Ok(())
    }

    /// One scheduling step: poll running jobs, start queued jobs within class limits, publish
    /// `Event::JobUpdated` and call exporters on each state change.
    pub async fn tick(&self) -> Result<(), JobError> {
        let _g = self.sched.lock().await;
        let mut hosts: Vec<HostId> = Vec::new();
        for j in self.list() {
            if !j.state.is_terminal() && !hosts.contains(&j.host) {
                hosts.push(j.host);
            }
        }
        for h in hosts {
            self.step_host(&h).await;
        }
        Ok(())
    }

    /// Run `tick` every `poll.jobs` until `shutdown` turns true.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let every = self
            .cfg
            .hosts
            .values()
            .map(|h| h.poll.jobs)
            .filter(|d| !d.is_zero())
            .min()
            .unwrap_or(DEFAULT_TICK);
        loop {
            if *shutdown.borrow() {
                break;
            }
            if let Err(e) = self.tick().await {
                tracing::warn!(error = %e, "job tick failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                r = shutdown.changed() => {
                    if r.is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// Remove remote job dirs and local index entries older than `older_than`.
    pub async fn prune(&self, older_than: Duration) -> Result<PruneReport, JobError> {
        let mut report = PruneReport::default();
        for h in self.cfg.hosts.values() {
            if !h.enabled || dispatchable(h).is_err() {
                continue;
            }
            match remote::prune(self.transport.as_ref(), h, older_than).await {
                Ok(n) => report.removed_remote += n,
                Err(e) => report.errors.push(format!("{}: {e}", h.id)),
            }
        }
        let now = self.clock.now();
        let removed: Vec<JobId> = {
            let mut jobs = self.jobs.lock().unwrap();
            let old = |j: &Job| {
                j.state.is_terminal() && now.since(j.ended_at.unwrap_or(j.queued_at)) > older_than
            };
            let ids: Vec<JobId> = jobs
                .iter()
                .filter(|j| old(j))
                .map(|j| j.id.clone())
                .collect();
            jobs.retain(|j| !old(j));
            ids
        };
        self.store.compact(&removed)?;
        report.removed_local = removed.len() as u32;
        Ok(report)
    }

    /// Build the `LaunchSpec` for a queued job (exposed for tests).
    pub fn launch_spec(&self, job: &Job) -> Result<LaunchSpec, JobError> {
        let h = self.cfg.host(&job.host)?;
        let cmd = match &job.cmd {
            Some(c) => super::remote_cmd(c),
            None => self.recipe_cmd(job, h)?,
        };
        Ok(LaunchSpec {
            id: job.id.clone(),
            host: job.host.clone(),
            class: job.class,
            label: job.recipe.clone(),
            repo: job.repo.clone(),
            cmd,
            lock: (job.class == JobClass::Verify).then(|| h.verify_lock.clone()),
        })
    }

    // ----- internals ---------------------------------------------------------------------

    fn recipe_cmd(&self, job: &Job, h: &HostCfg) -> Result<RemoteCmd, JobError> {
        if job.recipe.starts_with("vm:") {
            // Index lines written before `Job::cmd` existed.
            return Err(JobError::Remote(format!(
                "command for job {} is not in the job index (written by an older buildwatch)",
                job.id
            )));
        }
        let recipe = self.cfg.recipe(&job.recipe)?;
        let repo_path = match &job.repo {
            Some(r) => Some(self.cfg.repo_path(r, &h.id)?),
            None => None,
        };
        let cwd = match &recipe.cwd {
            Some(t) if t.contains("{repo}") => {
                let p = repo_path.ok_or_else(|| {
                    ConfigError::UnknownRepo(format!("recipe {} needs a repo", job.recipe))
                })?;
                Some(t.replace("{repo}", p))
            }
            Some(t) => Some(t.clone()),
            None => None,
        };
        Ok(RemoteCmd {
            argv: recipe.argv.clone(),
            cwd,
            env: recipe.env.clone(),
        })
    }

    fn new_job(&self, host: &HostId, class: JobClass, label: String, repo: Option<String>) -> Job {
        let id = self.new_id();
        let h = self.cfg.host(host).ok();
        Job {
            remote_dir: h.map(|h| remote::job_dir(h, &id)).unwrap_or_default(),
            id,
            host: host.clone(),
            recipe: label,
            repo,
            class,
            state: JobState::Queued,
            queued_at: self.clock.now(),
            started_at: None,
            ended_at: None,
            exit_code: None,
            waiting_for_lock: false,
            note: None,
            cmd: None,
        }
    }

    /// `YYYYMMDD-HHMMSS-xxxx` (UTC, from the clock) with a random suffix, unique in the queue.
    fn new_id(&self) -> JobId {
        use time::macros::format_description;
        let fmt = format_description!("[year][month][day]-[hour][minute][second]");
        let ns = i128::from(self.clock.now().millis()) * 1_000_000;
        let stamp = time::OffsetDateTime::from_unix_timestamp_nanos(ns)
            .ok()
            .and_then(|t| t.format(&fmt).ok())
            .unwrap_or_else(|| "19700101-000000".into());
        loop {
            let r: u16 = rand::random();
            let id = JobId::new(format!("{stamp}-{r:04x}")).expect("job id is a valid ident");
            if self.get(&id).is_none() {
                return id;
            }
        }
    }

    async fn enqueue(&self, job: Job) -> Result<Job, JobError> {
        let id = job.id.clone();
        let host = job.host.clone();
        self.jobs.lock().unwrap().push(job.clone());
        self.store.append(&job)?;
        self.notify(&job).await;
        {
            let _g = self.sched.lock().await;
            self.step_host(&host).await;
        }
        Ok(self.get(&id).unwrap_or(job))
    }

    /// Apply `f` to job `id`; returns the new state if anything changed.
    fn set(&self, id: &JobId, f: impl FnOnce(&mut Job)) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap();
        let j = jobs.iter_mut().find(|j| &j.id == id)?;
        let before = j.clone();
        f(j);
        (*j != before).then(|| j.clone())
    }

    fn finish(
        &self,
        id: &JobId,
        state: JobState,
        code: Option<i32>,
        note: Option<String>,
    ) -> Option<Job> {
        let now = self.clock.now();
        self.set(id, |j| {
            j.state = state;
            j.ended_at = Some(now);
            j.waiting_for_lock = false;
            if code.is_some() {
                j.exit_code = code;
            }
            if note.is_some() {
                j.note = note;
            }
        })
    }

    async fn publish(&self, job: Option<Job>) {
        if let Some(j) = job {
            if let Err(e) = self.store.append(&j) {
                tracing::warn!(job = %j.id, error = %e, "job index append failed");
            }
            self.notify(&j).await;
        }
    }

    async fn publish_get(&self, id: &JobId, job: Option<Job>) -> Result<Job, JobError> {
        self.publish(job).await;
        self.get(id)
            .ok_or_else(|| JobError::UnknownJob(id.to_string()))
    }

    async fn notify(&self, job: &Job) {
        let _ = self.events.send(Event::JobUpdated(job.clone()));
        for e in &self.exporters {
            // Exporters log their own failures once; they never block the queue.
            let _ = e.job_changed(job).await;
        }
    }

    /// Apply a poll result. `retry_cancel`: re-send the cancel for a job still `Cancelling`.
    async fn apply_poll(&self, job: &Job, h: &HostCfg, st: RemoteJobState, retry_cancel: bool) {
        let cancelling = job.state == JobState::Cancelling;
        let j = match st {
            RemoteJobState::Exited { code } => {
                let state = if cancelling {
                    JobState::Cancelled
                } else if code == 0 {
                    JobState::Succeeded
                } else {
                    JobState::Failed
                };
                self.finish(&job.id, state, Some(code), None)
            }
            RemoteJobState::Lost => {
                let state = if cancelling {
                    JobState::Cancelled
                } else {
                    JobState::Lost
                };
                self.finish(&job.id, state, None, None)
            }
            RemoteJobState::Running {
                waiting_for_lock, ..
            } => {
                if cancelling
                    && retry_cancel
                    && let Err(e) =
                        remote::cancel(self.transport.as_ref(), h, job, CANCEL_GRACE).await
                {
                    tracing::debug!(job = %job.id, error = %e, "cancel retry failed");
                }
                let now = self.clock.now();
                self.set(&job.id, |j| {
                    if j.state == JobState::Starting {
                        j.state = JobState::Running;
                    }
                    if j.started_at.is_none() {
                        j.started_at = Some(now);
                    }
                    j.waiting_for_lock = waiting_for_lock;
                })
            }
        };
        self.publish(j).await;
    }

    /// Poll the host's active jobs, then start queued ones within class limits.
    async fn step_host(&self, host: &HostId) {
        let Ok(h) = self.cfg.host(host) else {
            return;
        };
        let jobs: Vec<Job> = self
            .list()
            .into_iter()
            .filter(|j| &j.host == host)
            .collect();
        let mut reachable = true;
        for job in jobs.iter().filter(|j| is_active(j.state)) {
            match remote::poll(self.transport.as_ref(), h, job).await {
                Ok(st) => self.apply_poll(job, h, st, true).await,
                Err(e) => {
                    tracing::debug!(job = %job.id, host = %host, error = %e, "job poll failed");
                    if is_unreachable(&e) {
                        reachable = false;
                        break;
                    }
                }
            }
        }
        if !reachable {
            return;
        }
        let (mut verify, mut build) = (0usize, 0usize);
        for j in self
            .list()
            .iter()
            .filter(|j| &j.host == host && is_active(j.state))
        {
            match j.class {
                JobClass::Verify => verify += 1,
                JobClass::Build => build += 1,
                JobClass::Other => {}
            }
        }
        let queued: Vec<Job> = self
            .list()
            .into_iter()
            .filter(|j| &j.host == host && j.state == JobState::Queued)
            .collect();
        for job in queued {
            let free = match job.class {
                JobClass::Verify => verify < 1,
                JobClass::Build => build < usize::from(h.build_slots.max(1)),
                JobClass::Other => true,
            };
            if !free {
                continue;
            }
            match self.start(&job, h).await {
                Ok(()) => match job.class {
                    JobClass::Verify => verify += 1,
                    JobClass::Build => build += 1,
                    JobClass::Other => {}
                },
                Err(e) if is_unreachable(&e) => break,
                Err(_) => {}
            }
        }
    }

    /// Launch one queued job. Connect failure puts it back in the queue; a timeout leaves it
    /// `Starting` (it may have started; the next poll decides); anything else fails it.
    async fn start(&self, job: &Job, h: &HostCfg) -> Result<(), JobError> {
        let spec = match self.launch_spec(job) {
            Ok(s) => s,
            Err(e) => {
                let j = self.finish(&job.id, JobState::Failed, None, Some(e.to_string()));
                self.publish(j).await;
                return Err(e);
            }
        };
        let j = self.set(&job.id, |j| {
            j.state = JobState::Starting;
            j.note = None;
        });
        self.publish(j).await;
        match remote::launch(self.transport.as_ref(), h, &spec).await {
            Ok(()) => {
                let now = self.clock.now();
                let j = self.set(&job.id, |j| {
                    j.state = JobState::Running;
                    j.started_at = Some(now);
                });
                self.publish(j).await;
                Ok(())
            }
            Err(e) if is_connect(&e) => {
                let note = e.to_string();
                let j = self.set(&job.id, |j| {
                    j.state = JobState::Queued;
                    j.note = Some(note);
                });
                self.publish(j).await;
                Err(e)
            }
            Err(e) if is_unreachable(&e) => {
                let note = e.to_string();
                let j = self.set(&job.id, |j| j.note = Some(note));
                self.publish(j).await;
                Err(e)
            }
            Err(e) => {
                let j = self.finish(&job.id, JobState::Failed, None, Some(e.to_string()));
                self.publish(j).await;
                Err(e)
            }
        }
    }
}
