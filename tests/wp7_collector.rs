//! WP7 acceptance, collector (docs/PLAN.md sections 3, 4, 12, 13): per-host task, at most one
//! probe in flight per host, backoff 15/30/60/120/300 s with jitter, events, shutdown. Paused
//! tokio time plus a clock that follows it; FakeTransport only.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio::time::Instant;

use buildwatch::clock::Clock;
use buildwatch::collector::{Backoff, CLIENT_IDLE, Collector, Jitter, PROBE_TIMEOUT, Presence};
use buildwatch::config::{Config, HostCfg, PollCfg};
use buildwatch::model::{AdapterId, Event, HostId, Os, Reach, Timestamp};
use buildwatch::state::StateStore;
use buildwatch::transport::fake::{FakeReply, FakeTransport};
use buildwatch::transport::{Output, RemoteCmd, Transport, TransportError};

const T0: Timestamp = Timestamp(1_800_000_000_000);

/// Wall clock that follows (paused) tokio time.
#[derive(Debug)]
struct TokioClock {
    start: Instant,
}

impl Clock for TokioClock {
    fn now(&self) -> Timestamp {
        T0.saturating_add(self.start.elapsed())
    }
}

/// Fake transport that records how many probes (stdin execs) overlap.
#[derive(Debug, Default)]
struct Counting {
    inner: FakeTransport,
    inflight: AtomicUsize,
    max: AtomicUsize,
    probes: AtomicUsize,
}

#[async_trait]
impl Transport for Counting {
    async fn exec(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        self.inner.exec(host, cmd, timeout).await
    }

    async fn exec_stdin(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let n = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(n, Ordering::SeqCst);
        let r = self.inner.exec_stdin(host, cmd, stdin, timeout).await;
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        r
    }

    fn interactive(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<std::process::ExitStatus, TransportError> {
        self.inner.interactive(host, cmd)
    }

    fn attach_command_line(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
    ) -> Result<String, TransportError> {
        self.inner.attach_command_line(host, cmd)
    }
}

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn bb() -> HostId {
    hid("buildbox")
}

/// One Linux host polled every 20 s (all intervals equal, so the tick does not depend on the
/// fixture's build processes).
fn host_cfg(id: HostId) -> HostCfg {
    let mut h = HostCfg::new(id, Os::Linux);
    let s20 = Duration::from_secs(20);
    h.poll = PollCfg {
        metrics: s20,
        builds: s20,
        builds_idle: s20,
        sessions: s20,
        vms: Duration::from_secs(60),
        jobs: Duration::from_secs(5),
    };
    h
}

fn config(hosts: Vec<HostCfg>) -> Config {
    let mut cfg = Config::default();
    for h in hosts {
        cfg.hosts.insert(h.id.clone(), h);
    }
    cfg
}

fn linux_output() -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/linux");
    let mut out = String::new();
    for sec in [
        "metrics",
        "procs",
        "locks",
        "tmux_sessions",
        "tmux_panes",
        "claude_files",
        "claude_procs",
    ] {
        out.push_str(&std::fs::read_to_string(format!("{dir}/{sec}/buildbox.txt")).unwrap());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn ok_probe() -> FakeReply {
    FakeReply::ok(linux_output())
}

fn down() -> FakeReply {
    FakeReply::ConnectFail("no route to host".into())
}

struct Rig {
    t: Arc<Counting>,
    state: Arc<StateStore>,
    collector: Arc<Collector>,
    clock: Arc<TokioClock>,
}

impl Rig {
    fn new(cfg: Config, jitter: Jitter) -> Self {
        Self::with_presence(cfg, jitter, None)
    }

    fn with_presence(cfg: Config, jitter: Jitter, presence: Option<Arc<Presence>>) -> Self {
        let cfg = Arc::new(cfg);
        let clock = Arc::new(TokioClock {
            start: Instant::now(),
        });
        let t = Arc::new(Counting::default());
        let state = Arc::new(StateStore::new(&cfg, clock.clone()));
        let collector = Arc::new(
            Collector::new(
                cfg,
                t.clone(),
                state.clone(),
                clock.clone(),
                Arc::new(buildwatch::vm::registry()),
            )
            .with_jitter(jitter),
        );
        let collector = match presence {
            Some(p) => Arc::new(Arc::into_inner(collector).unwrap().with_presence(p)),
            None => collector,
        };
        Self {
            t,
            state,
            collector,
            clock,
        }
    }

    /// Script probe replies for `id` (consumed in order, the last repeats).
    fn probes(&self, id: &HostId, replies: Vec<FakeReply>) {
        for r in replies {
            self.t.inner.on_prefix(id, &["sh", "-s"], r);
        }
    }

    fn start(&self) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(false);
        let c = self.collector.clone();
        (tx, tokio::spawn(async move { c.run(rx).await }))
    }

    fn probe_count(&self) -> usize {
        self.t.probes.load(Ordering::SeqCst)
    }

    fn secs(&self) -> f64 {
        self.clock.start.elapsed().as_secs_f64()
    }
}

/// Sleep until `s` seconds after the rig started (paused time auto-advances).
async fn at(rig: &Rig, s: f64) {
    tokio::time::sleep_until(rig.clock.start + Duration::from_secs_f64(s)).await;
}

fn secs(d: Duration) -> u64 {
    d.as_secs_f64().round() as u64
}

// ----- Backoff unit ---------------------------------------------------------------------------

#[test]
fn backoff_schedule_without_jitter() {
    let mut b = Backoff::new();
    let got: Vec<u64> = (0..7).map(|_| secs(b.on_failure(0.0))).collect();
    assert_eq!(got, [15, 30, 60, 120, 300, 300, 300]);
    assert_eq!(b.failures(), 7);
    b.on_success();
    assert_eq!(b.failures(), 0);
    assert_eq!(b.on_failure(0.0), Backoff::BASE);
}

#[test]
fn backoff_jitter_band_and_cap() {
    let mut hi = Backoff::new();
    let got: Vec<u64> = (0..6).map(|_| secs(hi.on_failure(1.0))).collect();
    assert_eq!(got, [18, 36, 72, 144, 300, 300], "capped at 300 s");
    let mut lo = Backoff::new();
    let got: Vec<u64> = (0..6).map(|_| secs(lo.on_failure(-1.0))).collect();
    assert_eq!(got, [12, 24, 48, 96, 240, 240]);
    // Out-of-range jitter is clamped; NaN means none.
    let mut b = Backoff::new();
    assert_eq!(secs(b.on_failure(7.0)), 18);
    let mut b = Backoff::new();
    assert_eq!(secs(b.on_failure(f64::NAN)), 15);
}

// ----- Polling loop ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn loop_backs_off_15_30_60_120_300() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![down()]);
    let (_tx, _task) = rig.start();

    // Probe times: 0, 15, 45, 105, 225, 525, 825.
    let expect: [(f64, usize); 6] = [
        (0.0, 1),
        (14.9, 1),
        (15.1, 2),
        (44.9, 2),
        (45.1, 3),
        (104.9, 3),
    ];
    for (s, n) in expect {
        at(&rig, s.max(0.001)).await;
        assert_eq!(rig.probe_count(), n, "at {s}s");
    }
    for (s, n) in [(105.1, 4), (224.9, 4), (225.1, 5), (524.9, 5), (525.1, 6)] {
        at(&rig, s).await;
        assert_eq!(rig.probe_count(), n, "at {s}s");
    }
    for (s, n) in [(824.9, 6), (825.1, 7)] {
        at(&rig, s).await;
        assert_eq!(rig.probe_count(), n, "at {s}s");
    }

    // Reach records the outage start and the next try.
    match rig.state.host(&bb()).unwrap().reach {
        Reach::Down {
            since,
            error,
            next_try,
        } => {
            assert_eq!(since, T0);
            assert!(error.contains("no route to host"), "{error}");
            assert_eq!(next_try, T0.saturating_add(Duration::from_secs(825 + 300)));
        }
        r => panic!("expected down, got {r:?}"),
    }
    assert!(rig.secs() < 826.0);
}

#[tokio::test(start_paused = true)]
async fn success_resets_backoff_and_polls_at_interval() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    // 0 fail (+15), 15 fail (+30), 45 ok (+20), 65 fail (+15, reset), 80 ok (+20), 100 ok.
    rig.probes(&bb(), vec![down(), down(), ok_probe(), down(), ok_probe()]);
    let (_tx, _task) = rig.start();
    for (s, n) in [
        (0.001, 1),
        (15.1, 2),
        (45.1, 3),
        (64.9, 3),
        (65.1, 4),
        (79.9, 4),
        (80.1, 5),
        (99.9, 5),
        (100.1, 6),
    ] {
        at(&rig, s).await;
        assert_eq!(rig.probe_count(), n, "at {s}s");
        if s > 45.0 && s < 64.0 {
            assert!(matches!(
                rig.state.host(&bb()).unwrap().reach,
                Reach::Up { .. }
            ));
        }
    }
    assert!(matches!(
        rig.state.host(&bb()).unwrap().reach,
        Reach::Up { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn new_outage_gets_new_since() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![down(), ok_probe(), down()]);
    let (_tx, _task) = rig.start();
    at(&rig, 35.1).await; // 0 fail, 15 ok, 35 fail
    assert_eq!(rig.probe_count(), 3);
    match rig.state.host(&bb()).unwrap().reach {
        Reach::Down {
            since, next_try, ..
        } => {
            assert_eq!(since, T0.saturating_add(Duration::from_secs(35)));
            assert_eq!(next_try, since.saturating_add(Duration::from_secs(15)));
        }
        r => panic!("expected down, got {r:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn random_jitter_stays_within_20_percent() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Random);
    rig.probes(&bb(), vec![down()]);
    let mut rx = rig.state.subscribe();
    let (_tx, _task) = rig.start();
    at(&rig, 3000.0).await;
    // Each probe runs at the previous `next_try`, so consecutive `next_try` values differ by
    // exactly the delay chosen for that failure.
    let mut prev = T0;
    let mut delays = Vec::new();
    while let Ok(Event::HostUpdated(v)) = rx.try_recv() {
        if let Reach::Down { next_try, .. } = v.reach {
            delays.push(next_try.since(prev).as_secs_f64());
            prev = next_try;
        }
    }
    assert!(delays.len() >= 8, "{delays:?}");
    let mut distinct = std::collections::BTreeSet::new();
    for (i, d) in delays.iter().enumerate() {
        let base = Backoff::SCHEDULE_S[i.min(4)] as f64;
        assert!(*d >= base * 0.8 - 0.002, "failure {i}: {d}");
        assert!(*d <= (base * 1.2).min(300.0) + 0.002, "failure {i}: {d}");
        distinct.insert((*d * 1000.0) as u64);
    }
    assert!(distinct.len() > 1, "jitter varies: {delays:?}");
}

#[tokio::test(start_paused = true)]
async fn timeout_holds_the_slot_then_backs_off_without_retry() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![FakeReply::Timeout, ok_probe()]);
    let (_tx, _task) = rig.start();
    let p = PROBE_TIMEOUT.as_secs_f64();
    at(&rig, p - 0.1).await;
    assert_eq!(rig.probe_count(), 1);
    assert!(matches!(
        rig.state.host(&bb()).unwrap().reach,
        Reach::Unknown
    ));
    at(&rig, p + 0.1).await;
    assert!(matches!(
        rig.state.host(&bb()).unwrap().reach,
        Reach::Down { .. }
    ));
    // Backoff is measured from the end of the timed-out probe.
    at(&rig, p + 14.9).await;
    assert_eq!(rig.probe_count(), 1, "no retry inside the tick");
    at(&rig, p + 15.1).await;
    assert_eq!(rig.probe_count(), 2);
    assert!(matches!(
        rig.state.host(&bb()).unwrap().reach,
        Reach::Up { .. }
    ));
    assert_eq!(rig.t.max.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn one_probe_in_flight_with_concurrent_refreshes() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    let slow = FakeReply::Delay(Duration::from_secs(5), Box::new(ok_probe()));
    rig.probes(&bb(), vec![slow]);
    let (_tx, _task) = rig.start();
    at(&rig, 1.0).await;
    let c = rig.collector.clone();
    let refreshes = (0..4).map(|_| {
        let c = c.clone();
        tokio::spawn(async move { c.refresh_host(&bb()).await })
    });
    for r in futures::future::join_all(refreshes).await {
        let view = r.unwrap().unwrap();
        assert!(matches!(view.reach, Reach::Up { rtt_ms: 5000 }));
    }
    // Loop probe 0..5, then four refreshes back to back: 5..10, ..., 20..25 (the loop's next
    // tick, due at 25 s, may already have started).
    assert!(rig.probe_count() >= 5);
    assert!((rig.secs() - 25.0).abs() < 0.01, "{}", rig.secs());
    at(&rig, 60.0).await;
    assert_eq!(
        rig.t.max.load(Ordering::SeqCst),
        1,
        "never two probes at once"
    );
}

#[tokio::test(start_paused = true)]
async fn hosts_poll_independently_and_disabled_hosts_are_skipped() {
    let mut off = host_cfg(hid("mac"));
    off.enabled = false;
    let rig = Rig::new(
        config(vec![host_cfg(bb()), host_cfg(hid("winarm")), off]),
        Jitter::Fixed(0.0),
    );
    rig.probes(&bb(), vec![ok_probe()]);
    rig.probes(&hid("winarm"), vec![down()]);
    let (_tx, _task) = rig.start();
    at(&rig, 50.0).await;
    let calls = rig.t.inner.calls();
    let count = |h: &str| calls.iter().filter(|c| c.host.as_str() == h).count();
    assert_eq!(count("buildbox"), 3, "0, 20, 40");
    assert_eq!(count("winarm"), 3, "0, 15, 45");
    assert_eq!(count("mac"), 0);
    assert!(matches!(
        rig.state.host(&hid("mac")).unwrap().reach,
        Reach::Unknown
    ));
    // The probe is the stdin script with no interpolated values.
    let c = calls
        .iter()
        .find(|c| c.host.as_str() == "buildbox")
        .unwrap();
    assert_eq!(c.cmd.argv[..2], ["sh".to_string(), "-s".to_string()]);
    assert_eq!(
        c.stdin.as_deref(),
        Some(buildwatch::probe::UNIX_SCRIPT.as_bytes())
    );
    // Refresh of a disabled or unknown host is refused without a probe.
    assert!(rig.collector.refresh_host(&hid("mac")).await.is_err());
    assert!(rig.collector.refresh_host(&hid("nohost")).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn events_are_broadcast_for_each_change() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![down(), ok_probe()]);
    let mut rx = rig.state.subscribe();
    let (_tx, _task) = rig.start();
    at(&rig, 16.0).await;
    let mut seen = Vec::new();
    while let Ok(e) = rx.try_recv() {
        seen.push(e);
    }
    assert_eq!(seen.len(), 2, "{seen:?}");
    match &seen[0] {
        Event::HostUpdated(v) => assert!(matches!(v.reach, Reach::Down { .. })),
        e => panic!("{e:?}"),
    }
    match &seen[1] {
        Event::HostUpdated(v) => {
            assert!(matches!(v.reach, Reach::Up { .. }));
            assert!(v.metrics.value.is_some());
            assert_eq!(
                v.metrics.observed_at,
                Some(T0.saturating_add(Duration::from_secs(15)))
            );
        }
        e => panic!("{e:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_all_host_tasks() {
    let rig = Rig::new(
        config(vec![host_cfg(bb()), host_cfg(hid("winarm"))]),
        Jitter::Fixed(0.0),
    );
    let slow = FakeReply::Delay(Duration::from_secs(10), Box::new(ok_probe()));
    rig.probes(&bb(), vec![ok_probe()]);
    rig.probes(&hid("winarm"), vec![slow]);
    let (tx, task) = rig.start();
    at(&rig, 5.0).await; // winarm mid-probe, buildbox sleeping
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("run returns promptly")
        .unwrap();
    let n = rig.probe_count();
    at(&rig, 200.0).await;
    assert_eq!(rig.probe_count(), n);
}

#[tokio::test(start_paused = true)]
async fn refresh_lists_vms_and_failed_adapter_keeps_old_list() {
    let mut h = host_cfg(bb());
    h.vm_adapters = vec![AdapterId::Cvm];
    let rig = Rig::new(config(vec![h]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![ok_probe()]);
    let list = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/vm/cvm/list.json"
    ))
    .unwrap();
    rig.t.inner.set_default(FakeReply::ok(list));
    let view = rig.collector.refresh_host(&bb()).await.unwrap();
    let vms = view.vms.value.clone().expect("vms listed");
    assert!(!vms.is_empty());
    assert!(vms.iter().all(|v| v.adapter == AdapterId::Cvm));
    assert!(view.vms.error.is_none());

    rig.t.inner.set_default(FakeReply::exit(1, "cvm: broken"));
    tokio::time::advance(Duration::from_secs(1)).await;
    let view = rig.collector.refresh_host(&bb()).await.unwrap();
    assert_eq!(view.vms.value.as_ref(), Some(&vms), "old list kept");
    assert!(view.vms.error.is_some());
    assert_eq!(view.vms.observed_at, Some(T0));
}

#[tokio::test(start_paused = true)]
async fn loop_lists_vms_at_vm_interval_only() {
    let mut h = host_cfg(bb());
    h.vm_adapters = vec![AdapterId::Cvm];
    let rig = Rig::new(config(vec![h]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![ok_probe()]);
    rig.t.inner.set_default(FakeReply::ok("[]"));
    let (_tx, _task) = rig.start();
    at(&rig, 125.0).await; // probes at 0, 20, ..., 120 (7); VMs at 0, 60, 120
    assert_eq!(rig.probe_count(), 7);
    let vm_calls = rig
        .t
        .inner
        .calls()
        .iter()
        .filter(|c| c.stdin.is_none())
        .count();
    assert_eq!(vm_calls, 3);
}

#[tokio::test(start_paused = true)]
async fn refresh_failure_reports_error_and_marks_down() {
    let rig = Rig::new(config(vec![host_cfg(bb())]), Jitter::Fixed(0.0));
    rig.probes(&bb(), vec![down()]);
    let e = rig.collector.refresh_host(&bb()).await.unwrap_err();
    assert!(e.is_unreachable());
    assert!(matches!(
        rig.state.host(&bb()).unwrap().reach,
        Reach::Down { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn check_host_uses_a_trivial_command() {
    let rig = Rig::new(
        config(vec![host_cfg(bb()), host_cfg(hid("winarm"))]),
        Jitter::Fixed(0.0),
    );
    rig.t.inner.on(
        &bb(),
        &RemoteCmd::new(["true"]),
        FakeReply::Delay(Duration::from_millis(42), Box::new(FakeReply::ok(""))),
    );
    let c = rig.collector.check_host(&bb()).await;
    assert!(c.reachable);
    assert_eq!(c.rtt_ms, Some(42));
    assert!(c.error.is_none());
    assert_eq!(rig.probe_count(), 0, "not the probe");

    let c = rig.collector.check_host(&hid("winarm")).await;
    assert!(!c.reachable);
    assert!(c.error.unwrap().contains("no fake reply"));

    let c = rig.collector.check_host(&hid("ghost")).await;
    assert!(!c.reachable);
}

// ----- Client presence ----------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn polling_pauses_without_clients_and_resumes_on_attach() {
    let presence = Presence::new();
    let rig = Rig::with_presence(
        config(vec![host_cfg(bb())]),
        Jitter::Fixed(0.0),
        Some(presence.clone()),
    );
    rig.probes(&bb(), vec![ok_probe()]);
    let (_tx, _task) = rig.start();
    assert_eq!(CLIENT_IDLE, Duration::from_secs(300));

    // No client yet: polls every 20 s for CLIENT_IDLE after startup (0, 20, ..., 280), then
    // pauses.
    at(&rig, 290.0).await;
    assert_eq!(rig.probe_count(), 15);
    at(&rig, 900.0).await;
    assert_eq!(rig.probe_count(), 15, "paused");

    // An on-demand refresh (CLI one-shot) still probes and does not count as a client.
    rig.collector.refresh_host(&bb()).await.unwrap();
    assert_eq!(rig.probe_count(), 16);
    assert_eq!(presence.clients(), 0);
    at(&rig, 990.0).await;
    assert_eq!(rig.probe_count(), 16, "still paused");

    // A client attaches: polling resumes at once and continues while it stays.
    let guard = presence.attach();
    at(&rig, 1000.5).await;
    assert_eq!(rig.probe_count(), 17);
    at(&rig, 1600.5).await;
    let while_attached = rig.probe_count();
    assert!(while_attached >= 17 + 30, "{while_attached}");

    // Last client leaves at 1600.5: polling goes on for CLIENT_IDLE, then pauses again.
    drop(guard);
    at(&rig, 1850.0).await;
    assert!(rig.probe_count() > while_attached);
    at(&rig, 1915.0).await;
    let after = rig.probe_count();
    at(&rig, 3000.0).await;
    assert_eq!(rig.probe_count(), after, "paused after the idle period");
    assert!(after <= while_attached + 16, "{after}");
}
