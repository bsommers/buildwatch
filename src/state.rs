//! Snapshot store and event fan-out (docs/PLAN.md sections 4 and 5). Owned by WP7.
//!
//! The store keeps one `HostDetail` per configured host and publishes `Event::HostUpdated` on a
//! broadcast channel after every change. Merging rules:
//! - A section that failed keeps its previous `value` and `observed_at` and carries the new
//!   `error`, so it ages into `Stale` instead of flipping to empty.
//! - Raw `procs` and `panes` keep their previous rows when their probe section failed.
//! - Reach is only changed by `set_reach` / `apply_success`; staleness is computed on read
//!   (`freshness`), using the host's poll intervals.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::broadcast;

use crate::clock::Clock;
use crate::config::{Config, PollCfg};
use crate::model::{Event, Freshness, HostId, HostView, Reach, Section, Snapshot, Timestamp, Vm};
use crate::probe::types::{ProbeReport, ProcRow, TmuxPane, section};

/// Broadcast channel capacity; slow subscribers see `Lagged` and should re-fetch the snapshot.
pub const EVENT_CAPACITY: usize = 256;

/// A host's view plus the raw probe rows needed for kill re-checks and pane mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct HostDetail {
    pub view: HostView,
    pub procs: Vec<ProcRow>,
    pub panes: Vec<TmuxPane>,
}

/// Per-section presentation state of one host (docs/PLAN.md section 4): `Stale` after 3 poll
/// intervals, `Unknown` if never observed or while the host is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostFreshness {
    pub metrics: Freshness,
    pub builds: Freshness,
    pub tmux: Freshness,
    pub claude: Freshness,
    pub vms: Freshness,
}

#[derive(Debug)]
pub struct StateStore {
    hosts: RwLock<BTreeMap<HostId, HostDetail>>,
    polls: BTreeMap<HostId, PollCfg>,
    events: broadcast::Sender<Event>,
    clock: Arc<dyn Clock>,
}

impl StateStore {
    /// One `HostView::unknown` per configured host (with `monitor_only` copied from config).
    pub fn new(cfg: &Config, clock: Arc<dyn Clock>) -> Self {
        let mut hosts = BTreeMap::new();
        let mut polls = BTreeMap::new();
        for (id, h) in &cfg.hosts {
            let mut view = HostView::unknown(id.clone(), h.os);
            view.monitor_only = h.monitor_only;
            hosts.insert(
                id.clone(),
                HostDetail {
                    view,
                    procs: Vec::new(),
                    panes: Vec::new(),
                },
            );
            polls.insert(id.clone(), h.poll);
        }
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            hosts: RwLock::new(hosts),
            polls,
            events,
            clock,
        }
    }

    /// Current state; `jobs` is empty (`Core::snapshot` fills it from the queue).
    pub fn snapshot(&self) -> Snapshot {
        let hosts = self
            .read()
            .iter()
            .map(|(k, d)| (k.clone(), d.view.clone()))
            .collect();
        Snapshot {
            hosts,
            jobs: Vec::new(),
            generated_at: self.clock.now(),
        }
    }

    pub fn host(&self, id: &HostId) -> Option<HostView> {
        self.read().get(id).map(|d| d.view.clone())
    }

    pub fn host_detail(&self, id: &HostId) -> Option<HostDetail> {
        self.read().get(id).cloned()
    }

    /// Merge a probe report (a section error keeps the previous value) and publish
    /// `Event::HostUpdated`. Reach is left as is.
    pub fn apply_probe(&self, id: &HostId, report: ProbeReport) {
        self.update(id, |d| merge_report(d, report));
    }

    /// A successful probe: reach `Up` plus the merged report, published as one event.
    pub fn apply_success(&self, id: &HostId, report: ProbeReport, rtt_ms: u32) {
        self.update(id, |d| {
            d.view.reach = Reach::Up { rtt_ms };
            merge_report(d, report);
        });
    }

    pub fn set_reach(&self, id: &HostId, reach: Reach) {
        self.update(id, |d| d.view.reach = reach);
    }

    /// Replace the VM section; an error keeps the previous value (as for probe sections).
    pub fn set_vms(&self, id: &HostId, vms: Section<Vec<Vm>>) {
        self.update(id, |d| merge_section(&mut d.view.vms, vms));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// For the job queue, which publishes `Event::JobUpdated` on the same channel.
    pub fn sender(&self) -> broadcast::Sender<Event> {
        self.events.clone()
    }

    /// The host's poll intervals (defaults for an unknown host).
    pub fn poll(&self, id: &HostId) -> PollCfg {
        self.polls.get(id).copied().unwrap_or_default()
    }

    /// Freshness of each section at the clock's `now`; `None` for an unknown host.
    pub fn freshness(&self, id: &HostId) -> Option<HostFreshness> {
        let view = self.host(id)?;
        Some(host_freshness(&view, &self.poll(id), self.clock.now()))
    }

    /// Freshness of every configured host at the clock's `now`.
    pub fn freshness_all(&self) -> BTreeMap<HostId, HostFreshness> {
        let now = self.clock.now();
        self.read()
            .iter()
            .map(|(id, d)| (id.clone(), host_freshness(&d.view, &self.poll(id), now)))
            .collect()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<HostId, HostDetail>> {
        self.hosts.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Mutate one host and publish its new view. Unknown hosts are ignored.
    fn update(&self, id: &HostId, f: impl FnOnce(&mut HostDetail)) {
        let view = {
            let mut hosts = self.hosts.write().unwrap_or_else(|e| e.into_inner());
            let Some(d) = hosts.get_mut(id) else {
                tracing::debug!(host = %id, "state update for unknown host ignored");
                return;
            };
            f(d);
            d.view.clone()
        };
        // No subscribers is fine.
        let _ = self.events.send(Event::HostUpdated(Box::new(view)));
    }
}

/// Freshness rules (docs/PLAN.md section 4) for `view` at `now`.
pub fn host_freshness(view: &HostView, poll: &PollCfg, now: Timestamp) -> HostFreshness {
    let down = matches!(view.reach, Reach::Down { .. });
    let f = |fr: Freshness| if down { Freshness::Unknown } else { fr };
    let running = builds_running(view);
    let builds_iv = if running {
        poll.builds
    } else {
        poll.builds_idle
    };
    // The batched probe runs at the shortest interval, so a section's effective period is the
    // larger of its own interval and the probe tick.
    let tick = probe_interval(poll, running);
    let iv = |d: Duration| d.max(tick);
    HostFreshness {
        metrics: f(view.metrics.freshness(now, iv(poll.metrics))),
        builds: f(view.builds.freshness(now, iv(builds_iv))),
        tmux: f(view.tmux.freshness(now, iv(poll.sessions))),
        claude: f(view.claude.freshness(now, iv(poll.sessions))),
        vms: f(view.vms.freshness(now, poll.vms)),
    }
}

/// Any build-like process in the host's latest builds reading.
pub fn builds_running(view: &HostView) -> bool {
    view.builds.value.as_ref().is_some_and(|b| !b.is_empty())
}

/// The batched probe's period: the shortest of the metrics, builds and sessions intervals
/// (builds uses its running interval while builds run). Never below one second.
pub fn probe_interval(poll: &PollCfg, builds_running: bool) -> Duration {
    let builds = if builds_running {
        poll.builds
    } else {
        poll.builds_idle
    };
    poll.metrics
        .min(builds)
        .min(poll.sessions)
        .max(Duration::from_secs(1))
}

fn merge_section<T>(cur: &mut Section<T>, new: Section<T>) {
    match (new.value, new.error) {
        (None, Some(e)) => cur.error = Some(e),
        (value, error) => {
            cur.value = value;
            cur.observed_at = new.observed_at;
            cur.error = error;
        }
    }
}

fn merge_report(d: &mut HostDetail, r: ProbeReport) {
    let procs_ok = r.builds.error.is_none();
    let panes_ok = !r.errors.contains_key(section::TMUX_PANES);
    merge_section(&mut d.view.metrics, r.metrics);
    merge_section(&mut d.view.builds, r.builds);
    merge_section(&mut d.view.tmux, r.tmux);
    merge_section(&mut d.view.claude, r.claude);
    if procs_ok {
        d.procs = r.procs;
    }
    if panes_ok {
        d.panes = r.panes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_keeps_value_on_error() {
        let mut s = Section::ok(1u32, Timestamp(10));
        merge_section(&mut s, Section::failed("bad", Timestamp(20)));
        assert_eq!(s.value, Some(1));
        assert_eq!(s.observed_at, Some(Timestamp(10)));
        assert_eq!(s.error.as_deref(), Some("bad"));
        merge_section(&mut s, Section::ok(2, Timestamp(30)));
        assert_eq!(s, Section::ok(2, Timestamp(30)));
    }

    #[test]
    fn probe_interval_is_shortest() {
        let p = PollCfg::default();
        assert_eq!(probe_interval(&p, false), Duration::from_secs(15));
        assert_eq!(probe_interval(&p, true), Duration::from_secs(10));
    }
}
