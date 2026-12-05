//! What the TUI draws: one `Snapshot` plus per-host freshness, and the row lists every screen
//! selects from. Pure data, built from `Core` once per refresh; rendering and key handling never
//! call `Core` themselves, so both are testable without a terminal or a runtime.

use std::collections::BTreeMap;

use crate::core::Core;
use crate::error::Result;
use crate::model::{
    ClaudeSession, Freshness, HostId, HostView, Job, Snapshot, Timestamp, TmuxSession, Vm,
};
use crate::sessions::tmux::is_job_session;
use crate::state::HostFreshness;

/// Everything one frame needs.
#[derive(Debug, Clone, Default)]
pub struct ViewData {
    pub snapshot: Snapshot,
    /// Per-section freshness (`Core::freshness_all`); a host missing here shows as unknown.
    pub freshness: BTreeMap<HostId, HostFreshness>,
    /// Recipe names for the new-job picker.
    pub recipes: Vec<String>,
    /// Repo names per host for the new-job picker.
    pub repos: BTreeMap<HostId, Vec<String>>,
    /// Background polling is paused (no client attached for a while).
    pub polling_paused: bool,
}

/// All sections unknown (a host with no freshness entry).
pub const UNKNOWN_FRESHNESS: HostFreshness = HostFreshness {
    metrics: Freshness::Unknown,
    builds: Freshness::Unknown,
    tmux: Freshness::Unknown,
    claude: Freshness::Unknown,
    vms: Freshness::Unknown,
};

/// One row of the VMs screen.
#[derive(Debug, Clone, Copy)]
pub struct VmRow<'a> {
    pub host: &'a HostView,
    pub vm: &'a Vm,
    pub fresh: Freshness,
}

/// A tmux or Claude session.
#[derive(Debug, Clone, Copy)]
pub enum SessionItem<'a> {
    Tmux(&'a TmuxSession),
    Claude(&'a ClaudeSession),
}

/// One row of the Sessions screen.
#[derive(Debug, Clone, Copy)]
pub struct SessionRow<'a> {
    pub host: &'a HostView,
    pub item: SessionItem<'a>,
    pub fresh: Freshness,
}

impl ViewData {
    /// Read everything the TUI shows from `core`.
    pub async fn from_core(core: &Core) -> Result<Self> {
        let snapshot = core.snapshot().await?;
        let repos = snapshot
            .hosts
            .keys()
            .map(|h| (h.clone(), core.repos_for(h)))
            .collect();
        Ok(Self {
            freshness: core.freshness_all(),
            recipes: core.recipes(),
            repos,
            polling_paused: core.polling_paused(),
            snapshot,
        })
    }

    /// Time of the snapshot; ages on screen are relative to it.
    pub fn now(&self) -> Timestamp {
        self.snapshot.generated_at
    }

    /// Hosts in display order (sorted by id).
    pub fn hosts(&self) -> Vec<&HostView> {
        self.snapshot.hosts.values().collect()
    }

    pub fn host_at(&self, i: usize) -> Option<&HostView> {
        self.snapshot.hosts.values().nth(i)
    }

    pub fn fresh(&self, host: &HostId) -> HostFreshness {
        self.freshness
            .get(host)
            .copied()
            .unwrap_or(UNKNOWN_FRESHNESS)
    }

    /// Jobs grouped by host; within a host, active jobs first, then newest first.
    pub fn jobs(&self) -> Vec<&Job> {
        let mut v: Vec<&Job> = self.snapshot.jobs.iter().collect();
        v.sort_by(|a, b| {
            a.host
                .cmp(&b.host)
                .then(a.state.is_terminal().cmp(&b.state.is_terminal()))
                .then(b.queued_at.cmp(&a.queued_at))
                .then(a.id.cmp(&b.id))
        });
        v
    }

    /// Jobs that have not ended, on `host`.
    pub fn active_jobs(&self, host: &HostId) -> usize {
        self.snapshot
            .jobs
            .iter()
            .filter(|j| &j.host == host && !j.state.is_terminal())
            .count()
    }

    /// VMs across hosts.
    pub fn vms(&self) -> Vec<VmRow<'_>> {
        self.hosts()
            .into_iter()
            .flat_map(|h| {
                let fresh = self.fresh(&h.id).vms;
                h.vms
                    .value
                    .iter()
                    .flatten()
                    .map(move |vm| VmRow { host: h, vm, fresh })
            })
            .collect()
    }

    /// tmux sessions, then Claude sessions, per host. buildwatch's own `bw-<job id>` tmux
    /// sessions are left out unless `include_job_sessions`.
    pub fn sessions(&self, include_job_sessions: bool) -> Vec<SessionRow<'_>> {
        let mut out = Vec::new();
        for h in self.hosts() {
            let f = self.fresh(&h.id);
            for s in h.tmux.value.iter().flatten() {
                if include_job_sessions || !is_job_session(&s.name) {
                    out.push(SessionRow {
                        host: h,
                        item: SessionItem::Tmux(s),
                        fresh: f.tmux,
                    });
                }
            }
            for s in h.claude.value.iter().flatten() {
                out.push(SessionRow {
                    host: h,
                    item: SessionItem::Claude(s),
                    fresh: f.claude,
                });
            }
        }
        out
    }

    /// Number of `bw-*` job sessions currently hidden.
    pub fn hidden_job_sessions(&self) -> usize {
        self.hosts()
            .iter()
            .flat_map(|h| h.tmux.value.iter().flatten())
            .filter(|s| is_job_session(&s.name))
            .count()
    }
}
