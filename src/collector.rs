//! Per-host polling (docs/PLAN.md sections 3 and 4). Owned by WP7.
//!
//! One tokio task per enabled host; one probe in flight per host. Connect failures and timeouts
//! back off 15, 30, 60, 120 s, capped at 300 s, with +/-20 % jitter; one success resets it.
//!
//! Single flight: every probe (the polling loop and `refresh_host`) holds the host's async
//! mutex for the whole probe + VM listing, so a refresh issued while the loop is probing waits
//! for that probe instead of starting a second one. There is no retry inside a tick: a failed
//! probe is followed by the backoff delay, measured from when the probe ended.
//!
//! Timestamps come from the injected `Clock`; delays use `tokio::time` (paused in tests).
//!
//! Client presence (docs/PLAN.md section 4): with a `Presence` attached, the polling loop pauses
//! once no front-end client (TUI, web page) has been attached for `CLIENT_IDLE`, and resumes as
//! soon as one attaches. `refresh_host` (CLI one-shots) is never paused and does not count as a
//! client. Without a `Presence` (the default) the loop always polls.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::clock::Clock;
use crate::config::{Config, HostCfg};
use crate::model::{HostCheck, HostId, HostView, Os, Reach, Section, Timestamp, Vm};
use crate::state::{StateStore, builds_running, probe_interval};
use crate::transport::{RemoteCmd, Transport, TransportError};
use crate::vm::{self, VmAdapter};

/// Probe timeout per run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Timeout of the trivial command used by `check_host`.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Jitter band of the backoff delay (+/-20 %).
pub const JITTER_BAND: f64 = 0.2;

/// Polling pauses this long after the last front-end client detached.
pub const CLIENT_IDLE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy)]
struct PresenceState {
    clients: usize,
    /// When the client count last dropped to zero (or when the `Presence` was created).
    idle_since: Instant,
}

/// Count of attached front-end clients. Polling is wanted while any client is attached and for
/// `CLIENT_IDLE` after the last one detached (or after creation, so `serve` polls at startup).
#[derive(Debug)]
pub struct Presence {
    state: watch::Sender<PresenceState>,
}

impl Presence {
    pub fn new() -> Arc<Self> {
        let (state, _) = watch::channel(PresenceState {
            clients: 0,
            idle_since: Instant::now(),
        });
        Arc::new(Self { state })
    }

    /// Register a client; it counts until the guard is dropped.
    pub fn attach(self: &Arc<Self>) -> ClientGuard {
        self.state.send_modify(|s| s.clients += 1);
        ClientGuard {
            presence: self.clone(),
        }
    }

    pub fn clients(&self) -> usize {
        self.state.borrow().clients
    }

    /// True while a client is attached or the last one left less than `CLIENT_IDLE` ago.
    pub fn polling_wanted(&self) -> bool {
        let s = *self.state.borrow();
        s.clients > 0 || s.idle_since.elapsed() < CLIENT_IDLE
    }

    /// Resolves once at least one client is attached.
    async fn attached(&self) {
        let mut rx = self.state.subscribe();
        let _ = rx.wait_for(|s| s.clients > 0).await;
    }

    fn detach(&self) {
        self.state.send_modify(|s| {
            s.clients = s.clients.saturating_sub(1);
            if s.clients == 0 {
                s.idle_since = Instant::now();
            }
        });
    }
}

/// A front-end client's presence (`Core::client_attached`); dropping it detaches the client.
#[derive(Debug)]
#[must_use = "the client counts as attached only while the guard is alive"]
pub struct ClientGuard {
    presence: Arc<Presence>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.presence.detach();
    }
}

/// Backoff schedule for an unreachable host.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub const BASE: Duration = Duration::from_secs(15);
    pub const CAP: Duration = Duration::from_secs(300);
    /// Delay after the 1st, 2nd, ... failure; the last entry repeats.
    pub const SCHEDULE_S: [u64; 5] = [15, 30, 60, 120, 300];

    pub fn new() -> Self {
        Self::default()
    }

    /// Record a failure and return the delay before the next try. `jitter` is in `[-1.0, 1.0]`
    /// and scales the +/-20 % band (tests pass 0.0). The result never exceeds `CAP`, so at the
    /// cap jitter only shortens the delay.
    pub fn on_failure(&mut self, jitter: f64) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let idx = (self.failures as usize - 1).min(Self::SCHEDULE_S.len() - 1);
        let base = Duration::from_secs(Self::SCHEDULE_S[idx]);
        let j = if jitter.is_finite() {
            jitter.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        base.mul_f64(1.0 + j * JITTER_BAND).min(Self::CAP)
    }

    pub fn on_success(&mut self) {
        self.failures = 0;
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }
}

/// Where backoff jitter comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Jitter {
    /// Uniform in `[-1, 1]` from a per-host generator (production default).
    Random,
    /// Always this value (tests).
    Fixed(f64),
}

/// Mutable per-host polling state; its mutex is the single-flight guard.
#[derive(Debug)]
struct HostRt {
    backoff: Backoff,
    /// First failure of the current outage.
    down_since: Option<Timestamp>,
    /// When VMs are due again (tokio time); `None` = at the next successful probe.
    next_vms: Option<Instant>,
    rng: u64,
}

/// Result of one probe attempt: the new view (or error) and the delay until the next one.
struct Outcome {
    result: Result<HostView, TransportError>,
    next: Duration,
}

#[derive(Debug)]
pub struct Collector {
    cfg: Arc<Config>,
    transport: Arc<dyn Transport>,
    state: Arc<StateStore>,
    clock: Arc<dyn Clock>,
    adapters: Arc<Vec<Box<dyn VmAdapter>>>,
    jitter: Jitter,
    presence: Option<Arc<Presence>>,
    hosts: BTreeMap<HostId, Mutex<HostRt>>,
}

impl Collector {
    pub fn new(
        cfg: Arc<Config>,
        transport: Arc<dyn Transport>,
        state: Arc<StateStore>,
        clock: Arc<dyn Clock>,
        adapters: Arc<Vec<Box<dyn VmAdapter>>>,
    ) -> Self {
        let hosts = cfg
            .hosts
            .keys()
            .map(|id| {
                let rt = HostRt {
                    backoff: Backoff::new(),
                    down_since: None,
                    next_vms: None,
                    rng: seed(id),
                };
                (id.clone(), Mutex::new(rt))
            })
            .collect();
        Self {
            cfg,
            transport,
            state,
            clock,
            adapters,
            jitter: Jitter::Random,
            presence: None,
            hosts,
        }
    }

    /// Pause the polling loop while no front-end client is attached (see `Presence`).
    pub fn with_presence(mut self, presence: Arc<Presence>) -> Self {
        self.presence = Some(presence);
        self
    }

    /// Replace the jitter source (tests use `Jitter::Fixed(0.0)` for exact schedules).
    pub fn with_jitter(mut self, jitter: Jitter) -> Self {
        self.jitter = jitter;
        self
    }

    /// Spawn one task per enabled host and run until `shutdown` turns true (or its sender is
    /// dropped). A probe in progress at shutdown is abandoned.
    pub async fn run(self: Arc<Self>, shutdown: watch::Receiver<bool>) {
        let mut set = tokio::task::JoinSet::new();
        for h in self.cfg.hosts.values().filter(|h| h.enabled) {
            let me = self.clone();
            let id = h.id.clone();
            let rx = shutdown.clone();
            set.spawn(async move { me.host_loop(&id, rx).await });
        }
        while let Some(r) = set.join_next().await {
            if let Err(e) = r {
                tracing::warn!(error = %e, "host poll task ended abnormally");
            }
        }
    }

    /// One immediate probe (+ VM list) of `id`, applied to the state store. Used by
    /// `buildwatch status` and on-demand refresh. Waits for a probe already in flight.
    pub async fn refresh_host(&self, id: &HostId) -> Result<HostView, TransportError> {
        let h = self
            .cfg
            .hosts
            .get(id)
            .ok_or_else(|| TransportError::Unavailable(format!("unknown host {id}")))?;
        if !h.enabled {
            return Err(TransportError::Unavailable(format!(
                "host {id} is disabled"
            )));
        }
        self.poll_host(h, true).await.result
    }

    /// Reachability with timing (`buildwatch hosts check`): a trivial command, not the probe.
    pub async fn check_host(&self, id: &HostId) -> HostCheck {
        let Some(h) = self.cfg.hosts.get(id) else {
            return HostCheck {
                host: id.clone(),
                reachable: false,
                rtt_ms: None,
                error: Some("unknown host".into()),
            };
        };
        let start = Instant::now();
        match self
            .transport
            .exec(h, &check_cmd(h.os), CHECK_TIMEOUT)
            .await
        {
            Ok(out) => HostCheck {
                host: id.clone(),
                reachable: true,
                rtt_ms: Some(millis_u32(start.elapsed())),
                error: (!out.success()).then(|| match out.status {
                    Some(c) => format!("exit status {c}"),
                    None => "killed by signal".to_string(),
                }),
            },
            Err(e) => HostCheck {
                host: id.clone(),
                reachable: false,
                rtt_ms: None,
                error: Some(e.to_string()),
            },
        }
    }

    async fn host_loop(&self, id: &HostId, mut shutdown: watch::Receiver<bool>) {
        let Some(h) = self.cfg.hosts.get(id) else {
            return;
        };
        loop {
            if *shutdown.borrow() {
                return;
            }
            if let Some(p) = self.presence.as_ref().filter(|p| !p.polling_wanted()) {
                tracing::debug!(host = %id, "no clients attached; polling paused");
                tokio::select! {
                    _ = p.attached() => {}
                    _ = stopped(&mut shutdown) => return,
                }
            }
            let out = tokio::select! {
                o = self.poll_host(h, false) => o,
                _ = stopped(&mut shutdown) => return,
            };
            if let Err(e) = &out.result {
                tracing::debug!(host = %id, error = %e, next = ?out.next, "probe failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(out.next) => {}
                _ = stopped(&mut shutdown) => return,
            }
        }
    }

    /// Probe `h` once under its single-flight lock and apply the result.
    async fn poll_host(&self, h: &HostCfg, force_vms: bool) -> Outcome {
        let Some(lock) = self.hosts.get(&h.id) else {
            return Outcome {
                result: Err(TransportError::Unavailable(format!(
                    "unknown host {}",
                    h.id
                ))),
                next: Backoff::CAP,
            };
        };
        let mut rt = lock.lock().await;
        let start = Instant::now();
        let probe =
            crate::probe::run(self.transport.as_ref(), h, PROBE_TIMEOUT, self.clock.now()).await;
        match probe {
            Ok(report) => {
                let rtt = millis_u32(start.elapsed());
                rt.backoff.on_success();
                rt.down_since = None;
                self.state.apply_success(&h.id, report, rtt);
                let now = Instant::now();
                if force_vms || rt.next_vms.is_none_or(|t| now >= t) {
                    self.collect_vms(h).await;
                    rt.next_vms = Some(now + h.poll.vms);
                }
                let view = self
                    .state
                    .host(&h.id)
                    .unwrap_or_else(|| HostView::unknown(h.id.clone(), h.os));
                let next = probe_interval(&h.poll, builds_running(&view));
                Outcome {
                    result: Ok(view),
                    next,
                }
            }
            Err(e) => {
                let j = next_jitter(self.jitter, &mut rt.rng);
                let delay = rt.backoff.on_failure(j);
                let now = self.clock.now();
                let since = *rt.down_since.get_or_insert(now);
                self.state.set_reach(
                    &h.id,
                    Reach::Down {
                        since,
                        error: e.to_string(),
                        next_try: now.saturating_add(delay),
                    },
                );
                Outcome {
                    result: Err(e),
                    next: delay,
                }
            }
        }
    }

    /// List VMs with every adapter configured and supported on `h`. An adapter that fails
    /// keeps its previous VMs and adds its error; if all fail the section keeps its old value.
    async fn collect_vms(&self, h: &HostCfg) {
        let adapters: Vec<&dyn VmAdapter> = h
            .vm_adapters
            .iter()
            .filter_map(|id| vm::find(&self.adapters, *id))
            .filter(|a| a.supports(h))
            .collect();
        if adapters.is_empty() {
            return;
        }
        let prev: Vec<Vm> = self
            .state
            .host(&h.id)
            .and_then(|v| v.vms.value)
            .unwrap_or_default();
        let mut vms = Vec::new();
        let mut errs = Vec::new();
        for a in &adapters {
            match a.list(self.transport.as_ref(), h).await {
                Ok(v) => vms.extend(v),
                Err(e) => {
                    errs.push(format!("{}: {e}", a.id()));
                    vms.extend(prev.iter().filter(|v| v.adapter == a.id()).cloned());
                }
            }
        }
        let now = self.clock.now();
        let section = if errs.len() == adapters.len() {
            Section::failed(errs.join("; "), now)
        } else {
            Section {
                value: Some(vms),
                observed_at: Some(now),
                error: (!errs.is_empty()).then(|| errs.join("; ")),
            }
        };
        self.state.set_vms(&h.id, section);
    }
}

/// Resolves once shutdown is requested or the sender is gone.
async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

/// The trivial remote command `check_host` runs.
fn check_cmd(os: Os) -> RemoteCmd {
    match os {
        Os::Linux | Os::Macos => RemoteCmd::new(["true"]),
        Os::Windows => RemoteCmd::new(["powershell", "-NoProfile", "-Command", "exit", "0"]),
    }
}

fn millis_u32(d: Duration) -> u32 {
    d.as_millis().min(u32::MAX as u128) as u32
}

fn seed(id: &HostId) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut h);
    h.finish() | 1
}

/// Uniform-ish value in `[-1, 1]` (xorshift64; not for anything but jitter).
fn next_jitter(j: Jitter, rng: &mut u64) -> f64 {
    match j {
        Jitter::Fixed(v) => v,
        Jitter::Random => {
            let mut x = *rng;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *rng = x;
            (x >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_jitter_in_range() {
        let mut rng = 0x1234_5678_9abc_def1;
        for _ in 0..10_000 {
            let j = next_jitter(Jitter::Random, &mut rng);
            assert!((-1.0..=1.0).contains(&j), "{j}");
        }
        assert_eq!(next_jitter(Jitter::Fixed(0.5), &mut rng), 0.5);
    }
}
