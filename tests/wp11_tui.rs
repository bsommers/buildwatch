//! WP11: TUI screens (insta snapshots on a `TestBackend`), key handling, confirm dialogs, log
//! following and the `Core` wiring.

use std::collections::BTreeMap;
use std::sync::Arc;

use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg, Recipe};
use buildwatch::model::{
    AdapterId, BuildKind, BuildProc, ClaudeSession, ClaudeSource, Disk, Freshness, HostId,
    HostView, Job, JobClass, JobId, JobRequest, JobState, LogChunk, Metrics, Os, Reach, Section,
    SessionRef, Snapshot, Timestamp, TmuxSession, Vm, VmCaps, VmOp, VmState,
};
use buildwatch::paths::Paths;
use buildwatch::state::HostFreshness;
use buildwatch::transport::FakeTransport;
use buildwatch::tui::app::{App, Dialog, Effect, LogPane, NO_REPO, Screen};
use buildwatch::tui::data::ViewData;
use buildwatch::tui::view::render_text;
use buildwatch::{Core, Error};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const T0: i64 = 1_764_860_400_000;
const W: u16 = 110;
const H: u16 = 26;

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn at(secs_ago: i64) -> Timestamp {
    Timestamp(T0 - secs_ago * 1000)
}

fn fresh_all(f: Freshness) -> HostFreshness {
    HostFreshness {
        metrics: f,
        builds: f,
        tmux: f,
        claude: f,
        vms: f,
    }
}

fn vm(adapter: AdapterId, name: &str, state: VmState, caps: VmCaps) -> Vm {
    Vm {
        adapter,
        name: name.into(),
        state,
        caps,
        detail: None,
    }
}

const FULL: VmCaps = VmCaps {
    start: true,
    stop: true,
    status: true,
};
const STATUS_ONLY: VmCaps = VmCaps {
    start: false,
    stop: false,
    status: true,
};

fn tmux(name: &str, windows: u16, attached: bool) -> TmuxSession {
    TmuxSession {
        name: name.into(),
        windows,
        attached,
        created: at(7200),
    }
}

fn claude(pid: u32, name: Option<&str>, pane: Option<&str>) -> ClaudeSession {
    ClaudeSession {
        pid,
        session_id: "0f1e2d3c-aaaa-bbbb".into(),
        name: name.map(Into::into),
        cwd: "/home/u/src/proj".into(),
        status: Some("busy".into()),
        started: at(3600),
        updated: Some(at(5)),
        version: Some("2.1.0".into()),
        tmux: pane.map(Into::into),
        proc_start: None,
        source: ClaudeSource::SessionFile,
    }
}

fn buildbox() -> HostView {
    let t = at(4);
    HostView {
        id: hid("buildbox"),
        os: Os::Linux,
        reach: Reach::Up { rtt_ms: 23 },
        metrics: Section::ok(
            Metrics {
                load: [6.5, 4.25, 3.0],
                cpus: 24,
                mem_total: 64 << 30,
                mem_avail: 40 << 30,
                disks: vec![
                    Disk {
                        mount: "/".into(),
                        total: 100 << 30,
                        avail: 60 << 30,
                    },
                    Disk {
                        mount: "/home".into(),
                        total: 1000 << 30,
                        avail: 130 << 30,
                    },
                ],
            },
            t,
        ),
        builds: Section::ok(
            vec![BuildProc {
                kind: BuildKind::Verify,
                pid: 4100,
                pgid: 4100,
                cwd: Some("/home/u/src/proj".into()),
                elapsed_s: 95,
                summary: "flock /home/u/verify.lock scripts/verify.sh".into(),
                lock: None,
            }],
            t,
        ),
        tmux: Section::ok(
            vec![
                tmux("main", 3, true),
                tmux("bw-20261204-153000-a1b2", 1, false),
            ],
            t,
        ),
        claude: Section::ok(vec![claude(5150, Some("refactor"), Some("main:1.0"))], t),
        vms: Section::ok(
            vec![vm(AdapterId::LinDevvm, "lin-devvm", VmState::Running, FULL)],
            at(30),
        ),
        monitor_only: false,
    }
}

fn mac() -> HostView {
    let t = at(400);
    HostView {
        id: hid("mac"),
        os: Os::Macos,
        reach: Reach::Up { rtt_ms: 4 },
        metrics: Section::ok(
            Metrics {
                load: [1.25, 1.0, 0.75],
                cpus: 12,
                mem_total: 32 << 30,
                mem_avail: 8 << 30,
                disks: vec![Disk {
                    mount: "/".into(),
                    total: 1000 << 30,
                    avail: 500 << 30,
                }],
            },
            t,
        ),
        builds: Section::ok(vec![], t),
        tmux: Section::ok(vec![], t),
        claude: Section::ok(vec![claude(777, None, None)], t),
        vms: Section::ok(
            vec![
                vm(AdapterId::Tart, "sonoma", VmState::Stopped, FULL),
                vm(
                    AdapterId::WinDevvm,
                    "win-devvm",
                    VmState::Running,
                    STATUS_ONLY,
                ),
            ],
            t,
        ),
        monitor_only: false,
    }
}

fn winx64() -> HostView {
    let mut h = HostView::unknown(hid("winx64"), Os::Windows);
    h.reach = Reach::Down {
        since: at(600),
        error: "connect timeout".into(),
        next_try: Timestamp(T0 + 45_000),
    };
    h.metrics = Section::failed("no route to host", at(600));
    h.monitor_only = true;
    h
}

fn job(id: &str, host: &str, recipe: &str, state: JobState, queued_ago: i64) -> Job {
    let started = (state != JobState::Queued).then(|| at(queued_ago - 5));
    let ended = state.is_terminal().then(|| at(queued_ago - 65));
    Job {
        id: JobId::new(id).unwrap(),
        host: hid(host),
        recipe: recipe.into(),
        repo: Some("proj".into()),
        class: JobClass::Verify,
        state,
        queued_at: at(queued_ago),
        started_at: started,
        ended_at: ended,
        exit_code: match state {
            JobState::Succeeded => Some(0),
            JobState::Failed => Some(101),
            _ => None,
        },
        remote_dir: format!("~/.cache/buildwatch/jobs/{id}"),
        waiting_for_lock: false,
        note: None,
        cmd: None,
    }
}

fn data() -> ViewData {
    let mut hosts = BTreeMap::new();
    for h in [buildbox(), mac(), winx64()] {
        hosts.insert(h.id.clone(), h);
    }
    let mut freshness = BTreeMap::new();
    freshness.insert(hid("buildbox"), fresh_all(Freshness::Fresh));
    freshness.insert(hid("mac"), fresh_all(Freshness::Stale));
    freshness.insert(hid("winx64"), fresh_all(Freshness::Unknown));
    let mut waiting = job(
        "20261204-150500-0003",
        "buildbox",
        "verify",
        JobState::Running,
        30,
    );
    waiting.waiting_for_lock = true;
    let snapshot = Snapshot {
        hosts,
        jobs: vec![
            job(
                "20261204-150000-0001",
                "buildbox",
                "verify",
                JobState::Running,
                300,
            ),
            waiting,
            job(
                "20261204-140000-0002",
                "buildbox",
                "build",
                JobState::Succeeded,
                3700,
            ),
            job(
                "20261204-130000-0004",
                "mac",
                "build",
                JobState::Failed,
                7300,
            ),
            job("20261204-151000-0005", "mac", "test", JobState::Queued, 20),
        ],
        generated_at: Timestamp(T0),
    };
    let mut repos = BTreeMap::new();
    repos.insert(
        hid("buildbox"),
        vec!["proj".to_string(), "tools".to_string()],
    );
    ViewData {
        snapshot,
        freshness,
        recipes: vec!["build".into(), "verify".into()],
        repos,
        polling_paused: false,
    }
}

fn key(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

fn ch(c: char) -> KeyEvent {
    key(KeyCode::Char(c))
}

fn press(app: &mut App, d: &ViewData, keys: &[KeyEvent]) -> Vec<Effect> {
    keys.iter().filter_map(|k| app.handle_key(*k, d)).collect()
}

fn screen(app: &App, d: &ViewData) -> String {
    let s = render_text(app, d, W, H);
    assert!(s.is_ascii(), "non-ASCII output:\n{s}");
    s
}

// ----- snapshots per screen ----------------------------------------------------------------

#[test]
fn overview_screen() {
    let d = data();
    insta::assert_snapshot!("overview", screen(&App::new(), &d));
}

#[test]
fn host_screen_up_and_down() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[key(KeyCode::Enter)]);
    assert_eq!(app.screen, Screen::Host);
    insta::assert_snapshot!("host_buildbox", screen(&app, &d));
    press(&mut app, &d, &[key(KeyCode::Right), key(KeyCode::Right)]);
    insta::assert_snapshot!("host_winx64_down", screen(&app, &d));
}

#[test]
fn jobs_screen_with_log_pane() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[ch('3')]);
    insta::assert_snapshot!("jobs", screen(&app, &d));
    press(&mut app, &d, &[key(KeyCode::Enter)]);
    let pane = app.log.as_mut().expect("log pane opens on Enter");
    assert_eq!(pane.job.as_str(), "20261204-150500-0003");
    pane.apply_chunk(&LogChunk {
        offset: 0,
        data: "   Compiling proj v0.1.0\n    Finished test profile\nrunning 12 te".into(),
        eof: false,
        next_offset: 80,
    });
    pane.apply_chunk(&LogChunk {
        offset: 80,
        data: "sts\ntest a ... ok\n".into(),
        eof: false,
        next_offset: 99,
    });
    insta::assert_snapshot!("jobs_log", screen(&app, &d));
    press(&mut app, &d, &[key(KeyCode::Esc)]);
    assert!(app.log.is_none());
}

#[test]
fn vms_screen() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[ch('4')]);
    insta::assert_snapshot!("vms", screen(&app, &d));
}

#[test]
fn sessions_screen_hides_job_sessions_until_toggled() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[ch('5')]);
    let hidden = screen(&app, &d);
    assert!(!hidden.contains("bw-20261204"), "{hidden}");
    insta::assert_snapshot!("sessions", hidden);
    press(&mut app, &d, &[ch('t')]);
    let shown = screen(&app, &d);
    assert!(shown.contains("bw-20261204-153000-a1b2"), "{shown}");
    press(&mut app, &d, &[ch('t')]);
    assert!(!screen(&app, &d).contains("bw-20261204"));
}

#[test]
fn help_overlay() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[ch('?')]);
    insta::assert_snapshot!("help", screen(&app, &d));
    // Any key closes help without acting.
    assert!(press(&mut app, &d, &[ch('q')]).is_empty());
    assert!(!app.help && !app.quit);
}

#[test]
fn every_screen_is_ascii_with_empty_data() {
    let d = ViewData::default();
    let mut app = App::new();
    for c in ['1', '2', '3', '4', '5'] {
        press(&mut app, &d, &[ch(c)]);
        screen(&app, &d);
        // Actions on empty lists do nothing.
        assert!(press(&mut app, &d, &[ch('k'), ch('a'), ch('x'), ch('c'), ch('s')]).is_empty());
        assert!(app.dialog.is_none());
    }
}

// ----- confirm dialogs -----------------------------------------------------------------------

#[test]
fn kill_needs_confirmation() {
    let d = data();
    let mut app = App::new();
    // Sessions: buildbox main (tmux), buildbox refactor (claude), mac pid 777 (claude).
    assert!(press(&mut app, &d, &[ch('5'), ch('k')]).is_empty());
    match &app.dialog {
        Some(Dialog::Confirm { prompt, .. }) => {
            assert_eq!(prompt, "Kill tmux session main on buildbox?")
        }
        other => panic!("expected confirm, got {other:?}"),
    }
    insta::assert_snapshot!("confirm_kill", screen(&app, &d));
    // Unrelated keys keep the dialog open; `n` drops it.
    assert!(press(&mut app, &d, &[ch('q'), ch('n')]).is_empty());
    assert!(app.dialog.is_none() && !app.quit);
    let fx = press(&mut app, &d, &[key(KeyCode::Down), ch('k'), ch('y')]);
    assert_eq!(
        fx,
        vec![Effect::Kill {
            host: hid("buildbox"),
            target: SessionRef::Claude { pid: 5150 },
        }]
    );
    assert!(press(&mut app, &d, &[ch('k'), key(KeyCode::Esc)]).is_empty());
}

#[test]
fn attach_only_when_in_tmux() {
    let d = data();
    let mut app = App::new();
    let fx = press(&mut app, &d, &[ch('5'), ch('a')]);
    assert_eq!(
        fx,
        vec![Effect::Attach {
            host: hid("buildbox"),
            target: SessionRef::Tmux {
                name: "main".into()
            },
        }]
    );
    let fx = press(&mut app, &d, &[key(KeyCode::End), ch('a')]);
    assert!(fx.is_empty());
    assert!(app.status.as_deref().unwrap().contains("not in tmux"));
}

#[test]
fn vm_stop_confirms_start_does_not() {
    let d = data();
    let mut app = App::new();
    // VMs: buildbox lin-devvm (running), mac sonoma (stopped), mac win-devvm (status only).
    let fx = press(&mut app, &d, &[ch('4'), ch('x')]);
    assert!(fx.is_empty());
    assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
    insta::assert_snapshot!("confirm_vm_stop", screen(&app, &d));
    let fx = press(&mut app, &d, &[ch('y')]);
    assert_eq!(
        fx,
        vec![Effect::Vm {
            host: hid("buildbox"),
            adapter: AdapterId::LinDevvm,
            name: "lin-devvm".into(),
            op: VmOp::Stop,
        }]
    );
    let fx = press(&mut app, &d, &[key(KeyCode::Down), ch('s')]);
    assert_eq!(
        fx,
        vec![Effect::Vm {
            host: hid("mac"),
            adapter: AdapterId::Tart,
            name: "sonoma".into(),
            op: VmOp::Start,
        }]
    );
    // Monitor-only VM: no start or stop, status works.
    let fx = press(&mut app, &d, &[key(KeyCode::Down), ch('x'), ch('s')]);
    assert!(fx.is_empty() && app.dialog.is_none());
    assert!(app.status.as_deref().unwrap().contains("not offered"));
    let fx = press(&mut app, &d, &[ch('v')]);
    assert!(matches!(
        &fx[..],
        [Effect::Vm {
            op: VmOp::Status,
            ..
        }]
    ));
}

#[test]
fn cancel_job_confirms_and_skips_ended_jobs() {
    let d = data();
    let mut app = App::new();
    // Jobs order: buildbox 0003 (running, newest), 0001 (running), 0002 (ok); mac 0005, 0004.
    press(
        &mut app,
        &d,
        &[ch('3'), key(KeyCode::Down), key(KeyCode::Down)],
    );
    assert!(press(&mut app, &d, &[ch('c')]).is_empty());
    assert!(app.dialog.is_none());
    assert!(app.status.as_deref().unwrap().contains("already ended"));
    press(&mut app, &d, &[key(KeyCode::Up), ch('c')]);
    let fx = press(&mut app, &d, &[ch('y')]);
    assert_eq!(
        fx,
        vec![Effect::CancelJob(
            JobId::new("20261204-150000-0001").unwrap()
        )]
    );
}

#[test]
fn new_job_picker_flow() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[ch('3'), ch('n')]);
    // Hosts offered: not monitor-only, so winx64 is left out.
    match &app.dialog {
        Some(Dialog::NewJob(nj)) => assert_eq!(nj.options, ["buildbox", "mac"]),
        other => panic!("expected picker, got {other:?}"),
    }
    insta::assert_snapshot!("new_job_host", screen(&app, &d));
    press(&mut app, &d, &[key(KeyCode::Enter), key(KeyCode::Down)]);
    press(&mut app, &d, &[key(KeyCode::Enter)]);
    match &app.dialog {
        Some(Dialog::NewJob(nj)) => assert_eq!(nj.options, [NO_REPO, "proj", "tools"]),
        other => panic!("expected repo picker, got {other:?}"),
    }
    let fx = press(&mut app, &d, &[key(KeyCode::Down), key(KeyCode::Enter)]);
    assert_eq!(
        fx,
        vec![Effect::Submit(JobRequest {
            host: hid("buildbox"),
            recipe: "verify".into(),
            repo: Some("proj".into()),
        })]
    );
    // Esc anywhere in the picker submits nothing.
    let fx = press(
        &mut app,
        &d,
        &[ch('n'), key(KeyCode::Enter), key(KeyCode::Esc)],
    );
    assert!(fx.is_empty() && app.dialog.is_none());
}

#[test]
fn quit_and_screen_keys() {
    let d = data();
    let mut app = App::new();
    press(&mut app, &d, &[key(KeyCode::Tab), key(KeyCode::Tab)]);
    assert_eq!(app.screen, Screen::Jobs);
    press(&mut app, &d, &[key(KeyCode::BackTab)]);
    assert_eq!(app.screen, Screen::Host);
    assert_eq!(press(&mut app, &d, &[ch('r')]), vec![Effect::Refresh]);
    press(&mut app, &d, &[ch('q')]);
    assert!(app.quit);
    let mut app = App::new();
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), &d);
    assert!(app.quit);
}

// ----- log following -----------------------------------------------------------------------

#[test]
fn log_pane_follows_next_offset_not_data_len() {
    let mut p = LogPane::new(JobId::new("20261204-150000-0001").unwrap());
    // 20 raw bytes, escape sequences stripped: data is shorter than the bytes consumed.
    assert!(p.apply_chunk(&LogChunk {
        offset: 0,
        data: "ok\nhalf".into(),
        eof: false,
        next_offset: 20,
    }));
    assert_eq!(p.next_offset, 20);
    // A late reply for an old offset is ignored.
    assert!(!p.apply_chunk(&LogChunk {
        offset: 0,
        data: "dup".into(),
        eof: false,
        next_offset: 3,
    }));
    assert!(p.apply_chunk(&LogChunk {
        offset: 20,
        data: " line\nend".into(),
        eof: true,
        next_offset: 29,
    }));
    assert_eq!(
        p.all_lines().collect::<Vec<_>>(),
        ["ok", "half line", "end"]
    );
    assert!(p.eof);
    assert_eq!(p.next_offset, 29);
}

#[test]
fn log_pane_caps_lines() {
    let mut p = LogPane::new(JobId::new("20261204-150000-0001").unwrap());
    let big = "x\n".repeat(buildwatch::tui::app::LOG_LINES_MAX + 10);
    p.apply_chunk(&LogChunk {
        offset: 0,
        data: big,
        eof: false,
        next_offset: 1,
    });
    assert_eq!(p.lines.len(), buildwatch::tui::app::LOG_LINES_MAX);
    assert_eq!(p.dropped, 10);
}

// ----- Core wiring ---------------------------------------------------------------------------

fn core(dir: &tempfile::TempDir) -> Core {
    let mut cfg = Config::default();
    for (id, os) in [("buildbox", Os::Linux), ("mac", Os::Macos)] {
        let h = HostCfg::new(hid(id), os);
        cfg.hosts.insert(h.id.clone(), h);
    }
    cfg.recipes.insert(
        "build".into(),
        Recipe {
            class: JobClass::Build,
            cwd: None,
            argv: vec!["cargo".into(), "build".into()],
            env: Default::default(),
        },
    );
    cfg.repos.insert(
        "proj".into(),
        [(hid("buildbox"), "~/src/proj".to_string())].into(),
    );
    Core::new(
        cfg,
        Paths::new(dir.path().join("cfg"), dir.path().join("state")),
        Arc::new(FakeTransport::new()),
        Arc::new(ManualClock::new(Timestamp(T0))),
    )
    .unwrap()
}

#[tokio::test]
async fn view_data_from_core_before_any_probe() {
    let dir = tempfile::tempdir().unwrap();
    let c = core(&dir);
    let d = ViewData::from_core(&c).await.unwrap();
    assert_eq!(d.snapshot.hosts.len(), 2);
    assert_eq!(d.recipes, ["build"]);
    assert_eq!(d.repos[&hid("buildbox")], ["proj"]);
    assert!(d.repos[&hid("mac")].is_empty());
    for f in d.freshness.values() {
        assert_eq!(f.metrics, Freshness::Unknown);
    }
    let text = render_text(&App::new(), &d, W, H);
    assert!(
        text.contains("[?] unknown") && text.contains("unknown"),
        "{text}"
    );
}

#[tokio::test]
async fn effects_report_core_errors_as_status() {
    let dir = tempfile::tempdir().unwrap();
    let c = core(&dir);
    let msg = buildwatch::tui::run_effect(
        &c,
        Effect::CancelJob(JobId::new("20261204-150000-9999").unwrap()),
    )
    .await;
    assert!(msg.starts_with("cancel failed"), "{msg}");
    let msg = buildwatch::tui::run_effect(
        &c,
        Effect::Kill {
            host: hid("buildbox"),
            target: SessionRef::Tmux {
                name: "nope".into(),
            },
        },
    )
    .await;
    assert!(msg.starts_with("kill failed"), "{msg}");
}

#[tokio::test]
async fn run_refuses_a_current_thread_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let c = Arc::new(core(&dir));
    match buildwatch::tui::run(c) {
        Err(Error::Other(m)) => assert!(m.contains("multi-thread"), "{m}"),
        other => panic!("expected refusal, got {:?}", other.map(|_| ())),
    }
}
