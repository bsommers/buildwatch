//! WP7 acceptance, state store (docs/PLAN.md sections 4, 5, 13): merge rules, staleness with a
//! fake clock, and broadcast events.

use std::sync::Arc;
use std::time::Duration;

use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg};
use buildwatch::model::{Event, Freshness, HostId, Os, Reach, Section, Timestamp};
use buildwatch::probe::types::ProbeReport;
use buildwatch::probe::{assemble, parse_parts};
use buildwatch::state::{EVENT_CAPACITY, StateStore};

const T0: Timestamp = Timestamp(1_800_000_000_000);

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn cfg() -> Config {
    let mut cfg = Config::default();
    let a = HostCfg::new(hid("buildbox"), Os::Linux);
    let mut b = HostCfg::new(hid("winx64"), Os::Windows);
    b.monitor_only = true;
    cfg.hosts.insert(a.id.clone(), a);
    cfg.hosts.insert(b.id.clone(), b);
    cfg
}

/// Full Linux probe output assembled from the WP3 buildbox fixtures.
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

fn report(output: &str, at: Timestamp) -> ProbeReport {
    assemble(parse_parts(Os::Linux, output), at)
}

/// `output` with section `name`'s `@end` removed, so that section reads as truncated.
fn break_section(output: &str, name: &str) -> String {
    let header = format!("@@bw section={name} ");
    let mut out = String::new();
    let mut inside = false;
    for line in output.lines() {
        if line.starts_with("@@bw ") {
            inside = line.starts_with(&header);
        }
        if inside && line.trim() == "@end" {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn store() -> (StateStore, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(T0));
    (StateStore::new(&cfg(), clock.clone()), clock)
}

#[test]
fn new_store_has_unknown_hosts() {
    let (s, _) = store();
    let snap = s.snapshot();
    assert_eq!(snap.hosts.len(), 2);
    assert!(snap.jobs.is_empty());
    assert_eq!(snap.generated_at, T0);
    let w = &snap.hosts[&hid("winx64")];
    assert_eq!(w.reach, Reach::Unknown);
    assert!(w.monitor_only);
    assert_eq!(w.os, Os::Windows);
    assert!(!snap.hosts[&hid("buildbox")].monitor_only);
    assert!(s.host(&hid("nope")).is_none());
    let f = s.freshness(&hid("buildbox")).unwrap();
    assert_eq!(f.metrics, Freshness::Unknown);
    assert_eq!(f.vms, Freshness::Unknown);
}

#[test]
fn apply_success_sets_reach_and_sections() {
    let (s, _) = store();
    let id = hid("buildbox");
    let mut rx = s.subscribe();
    let r = report(&linux_output(), T0);
    let (procs, panes) = (r.procs.clone(), r.panes.clone());
    s.apply_success(&id, r, 12);
    let d = s.host_detail(&id).unwrap();
    assert_eq!(d.view.reach, Reach::Up { rtt_ms: 12 });
    assert!(d.view.metrics.value.is_some(), "{:?}", d.view.metrics);
    assert_eq!(d.view.metrics.observed_at, Some(T0));
    assert!(d.view.builds.value.is_some());
    assert!(d.view.tmux.value.is_some());
    assert!(!d.procs.is_empty());
    assert_eq!(d.procs, procs);
    assert_eq!(d.panes, panes);
    match rx.try_recv().unwrap() {
        Event::HostUpdated(v) => assert_eq!(*v, d.view),
        e => panic!("unexpected {e:?}"),
    }
    assert!(rx.try_recv().is_err(), "exactly one event");
}

#[test]
fn section_error_keeps_previous_value_and_rows() {
    let (s, clock) = store();
    let id = hid("buildbox");
    let good = linux_output();
    s.apply_success(&id, report(&good, T0), 5);
    let before = s.host_detail(&id).unwrap();

    clock.advance(Duration::from_secs(15));
    let t1 = T0.saturating_add(Duration::from_secs(15));
    let bad = break_section(&break_section(&good, "procs"), "tmux_panes");
    let r = report(&bad, t1);
    assert!(r.builds.error.is_some());
    s.apply_probe(&id, r);
    let after = s.host_detail(&id).unwrap();

    // Failed sections: old value and observed_at, new error.
    assert_eq!(after.view.builds.value, before.view.builds.value);
    assert_eq!(after.view.builds.observed_at, Some(T0));
    assert!(after.view.builds.error.is_some());
    assert_eq!(after.procs, before.procs);
    assert_eq!(after.panes, before.panes);
    // Good sections moved on.
    assert_eq!(after.view.metrics.observed_at, Some(t1));
    assert!(after.view.metrics.error.is_none());
    // apply_probe leaves reach alone.
    assert_eq!(after.view.reach, Reach::Up { rtt_ms: 5 });

    // A later good probe clears the error.
    s.apply_probe(&id, report(&good, t1));
    let fixed = s.host(&id).unwrap();
    assert!(fixed.builds.error.is_none());
    assert_eq!(fixed.builds.observed_at, Some(t1));
}

#[test]
fn staleness_after_three_intervals_and_unknown_when_down() {
    let (s, clock) = store();
    let id = hid("buildbox");
    s.apply_success(&id, report(&linux_output(), T0), 5);
    let view = s.host(&id).unwrap();
    let running = buildwatch::state::builds_running(&view);
    let tick = buildwatch::state::probe_interval(&s.poll(&id), running);
    assert_eq!(s.freshness(&id).unwrap().metrics, Freshness::Fresh);

    // Metrics interval 15 s (default) vs the probe tick: stale after 3 x max(15 s, tick).
    let limit = Duration::from_secs(15).max(tick) * 3;
    clock.advance(limit);
    assert_eq!(s.freshness(&id).unwrap().metrics, Freshness::Fresh);
    clock.advance(Duration::from_millis(1));
    let f = s.freshness(&id).unwrap();
    assert_eq!(f.metrics, Freshness::Stale);
    assert_eq!(f.vms, Freshness::Unknown, "never observed");

    s.set_reach(
        &id,
        Reach::Down {
            since: clock_now(&clock),
            error: "connect failed".into(),
            next_try: clock_now(&clock),
        },
    );
    let f = s.freshness(&id).unwrap();
    assert_eq!(f.metrics, Freshness::Unknown);
    assert_eq!(f.tmux, Freshness::Unknown);
    // Values are kept for display.
    assert!(s.host(&id).unwrap().metrics.value.is_some());
}

fn clock_now(c: &ManualClock) -> Timestamp {
    use buildwatch::clock::Clock;
    c.now()
}

#[test]
fn set_vms_merges_and_publishes() {
    let (s, _) = store();
    let id = hid("buildbox");
    let mut rx = s.subscribe();
    s.set_vms(&id, Section::ok(Vec::new(), T0));
    s.set_vms(
        &id,
        Section::failed("cvm: boom", T0.saturating_add(Duration::from_secs(60))),
    );
    let v = s.host(&id).unwrap().vms;
    assert_eq!(v.value, Some(Vec::new()));
    assert_eq!(v.observed_at, Some(T0));
    assert_eq!(v.error.as_deref(), Some("cvm: boom"));
    assert!(matches!(rx.try_recv(), Ok(Event::HostUpdated(_))));
    assert!(matches!(rx.try_recv(), Ok(Event::HostUpdated(_))));
}

#[test]
fn unknown_host_updates_are_ignored() {
    let (s, _) = store();
    let mut rx = s.subscribe();
    s.set_reach(&hid("ghost"), Reach::Up { rtt_ms: 1 });
    assert!(rx.try_recv().is_err());
    assert_eq!(s.snapshot().hosts.len(), 2);
}

#[test]
fn sender_shares_the_channel_and_lags_slow_readers() {
    let (s, _) = store();
    let id = hid("buildbox");
    let mut rx = s.subscribe();
    let tx = s.sender();
    assert_eq!(tx.receiver_count(), 1);
    for i in 0..(EVENT_CAPACITY as u32 + 10) {
        s.set_reach(&id, Reach::Up { rtt_ms: i });
    }
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
    ));
}
