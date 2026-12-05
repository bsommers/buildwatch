//! WP5 acceptance (docs/PLAN.md section 13): stale session files dropped; pid-to-pane mapping;
//! kill picks pane vs signal correctly (FakeTransport argv assertions).

use buildwatch::config::HostCfg;
use buildwatch::model::{ClaudeSession, ClaudeSource, HostId, Os};
use buildwatch::probe::types::{ClaudeFile, ClaudeProc, ProcRow, TmuxPane};
use buildwatch::sessions::claude::{self, recheck_cmd};
use buildwatch::sessions::{KillStep, SessionError, tmux};
use buildwatch::transport::fake::{FakeReply, FakeTransport};

const FIX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sessions");
const START_A: &str = "Thu Dec  4 10:00:00 2026";
const START_B: &str = "Thu Dec  4 10:01:40 2026";

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{FIX}/{name}")).unwrap()
}

fn file(pid: u32, name: &str) -> ClaudeFile {
    ClaudeFile {
        pid,
        json: fixture(name),
    }
}

fn row(pid: u32, ppid: u32, start: &str, args: &str) -> ProcRow {
    ProcRow {
        pid,
        ppid,
        pgid: pid,
        elapsed_s: 60,
        start: Some(start.into()),
        start_ticks: None,
        args: args.into(),
        cwd: None,
    }
}

fn procs() -> Vec<ProcRow> {
    vec![
        row(1, 0, "Mon Dec  1 08:00:00 2026", "/sbin/init"),
        row(3000, 1, "Mon Dec  1 08:00:00 2026", "sshd: user@pts/0"),
        row(4000, 1, START_A, "-bash"),
        row(4100, 1, START_A, "-bash"),
        row(4200, 1, START_A, "-bash"),
        // Session file procStart is in clock ticks; ps gives lstart: args decide.
        row(4242, 4000, START_A, "claude"),
        row(4250, 4242, START_A, "node mcp-server.js"),
        row(4343, 3000, START_B, "claude --resume x"),
        // pid reused: same (numeric) format, different start.
        row(6161, 1, "900", "claude"),
        row(
            7171,
            4200,
            START_A,
            "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
        ),
        row(8080, 4100, START_A, "claude"),
    ]
}

fn panes() -> Vec<TmuxPane> {
    tmux::parse_panes(&fixture("tmux_panes.txt")).unwrap()
}

fn sessions() -> Vec<ClaudeSession> {
    let files = vec![
        file(4242, "claude_live.json"),
        file(4343, "claude_outside_tmux.json"),
        file(5151, "claude_stale.json"),
        file(6161, "claude_pid_reused.json"),
        file(7171, "claude_minimal.json"),
        // File name pid disagrees with the JSON pid: not a session object for this pid.
        file(9090, "claude_live.json"),
    ];
    let fallback = vec![
        ClaudeProc {
            pid: 8080,
            cwd: Some("/home/user/src/old".into()),
            last_activity: None,
        },
        ClaudeProc {
            pid: 4250,
            cwd: None,
            last_activity: None,
        },
        ClaudeProc {
            pid: 4242,
            cwd: None,
            last_activity: None,
        },
        ClaudeProc {
            pid: 9999,
            cwd: None,
            last_activity: None,
        },
    ];
    claude::sessions_from_probe(&files, &fallback, &procs(), &panes())
}

fn session(pid: u32) -> ClaudeSession {
    sessions().into_iter().find(|s| s.pid == pid).unwrap()
}

fn host() -> HostCfg {
    HostCfg::new(HostId::new("buildbox").unwrap(), Os::Linux)
}

/// Fake whose `ps` re-check for `pid` answers `replies` in order (the last repeats); everything
/// else succeeds silently.
fn fake(pid: u32, replies: &[&str]) -> FakeTransport {
    let f = FakeTransport::new();
    let h = host();
    for r in replies {
        let reply = if r.is_empty() {
            FakeReply::exit(1, "")
        } else {
            FakeReply::ok(format!("{r}\n"))
        };
        f.on(&h.id, &recheck_cmd(pid), reply);
    }
    f.set_default(FakeReply::ok(""));
    f
}

/// argv of every non-`ps` call.
fn actions(f: &FakeTransport) -> Vec<Vec<String>> {
    f.calls()
        .into_iter()
        .map(|c| c.cmd.argv)
        .filter(|a| a[0] != "ps")
        .collect()
}

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

// ----- detection -------------------------------------------------------------------------

#[test]
fn stale_and_reused_session_files_are_dropped() {
    let pids: Vec<u32> = sessions().iter().map(|s| s.pid).collect();
    assert_eq!(pids, vec![4242, 4343, 7171, 8080]);
}

#[test]
fn session_file_fields_and_pane_mapping() {
    let s = session(4242);
    assert_eq!(s.session_id, "00000000-0000-4000-8000-000000000001");
    assert_eq!(s.name.as_deref(), Some("refactor-parser"));
    assert_eq!(s.cwd, "/home/user/src/project");
    assert_eq!(s.status.as_deref(), Some("busy"));
    assert_eq!(s.version.as_deref(), Some("2.1.0"));
    assert_eq!(s.started.millis(), 1_764_842_400_000);
    assert_eq!(s.updated.map(|t| t.millis()), Some(1_764_842_460_000));
    assert_eq!(s.tmux.as_deref(), Some("work:0.0"));
    assert_eq!(s.source, ClaudeSource::SessionFile);
    // The re-check value is the probe's, not the file's ticks.
    assert_eq!(s.proc_start.as_deref(), Some(START_A));

    assert_eq!(session(4343).tmux, None, "outside tmux");
    assert_eq!(session(7171).tmux.as_deref(), Some("solo:0.0"));
    assert_eq!(session(7171).name, None);

    let fb = session(8080);
    assert_eq!(fb.source, ClaudeSource::ProcessScan);
    assert_eq!(fb.cwd, "/home/user/src/old");
    assert_eq!(fb.tmux.as_deref(), Some("work:1.0"));
}

#[test]
fn malformed_and_oversized_files_are_ignored() {
    for json in [
        "",
        "[]",
        "{\"pid\":1}",
        "{\"pid\":1,\"sessionId\":\"\"}",
        "{\"pid\":2,\"sessionId\":\"x\"}",
        "{\"pid\":1,\"sessionId\":\"x\"",
    ] {
        let f = ClaudeFile {
            pid: 1,
            json: json.into(),
        };
        assert!(claude::parse_session_file(&f).is_none(), "{json}");
    }
    let big = ClaudeFile {
        pid: 1,
        json: format!(
            "{{\"pid\":1,\"sessionId\":\"x\",\"pad\":\"{}\"}}",
            "a".repeat(20_000)
        ),
    };
    assert!(claude::parse_session_file(&big).is_none());
    // Control characters are stripped from displayed fields.
    let f = ClaudeFile {
        pid: 1,
        json: r#"{"pid":1,"sessionId":"x","name":"a\u001b[31mb","cwd":"/w"}"#.into(),
    };
    assert_eq!(
        claude::parse_session_file(&f).unwrap().name.as_deref(),
        Some("a[31mb")
    );
}

#[test]
fn tmux_fixtures_parse() {
    let s = tmux::parse_sessions(&fixture("tmux_sessions.txt")).unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].name, "work");
    assert!(s[0].attached);
    assert!(
        tmux::parse_sessions(&fixture("tmux_no_server.txt"))
            .unwrap()
            .is_empty()
    );
    assert!(
        tmux::parse_panes(&fixture("tmux_no_server.txt"))
            .unwrap()
            .is_empty()
    );
    let p = panes();
    assert_eq!(
        p.iter().map(|p| p.panes_in_session).collect::<Vec<_>>(),
        [2, 2, 1]
    );
    // Truncated input is a section error, not a panic.
    let body = fixture("tmux_panes.txt");
    for cut in 0..body.len() {
        let _ = tmux::parse_panes(&body[..cut]);
        let _ = tmux::parse_sessions(&fixture("tmux_sessions.txt")[..cut.min(20)]);
    }
}

// ----- kill plans ------------------------------------------------------------------------

#[test]
fn kill_plan_in_tmux_multi_pane_ends_with_kill_pane() {
    let plan = claude::kill_plan(&session(4242), &panes());
    assert_eq!(
        plan,
        vec![
            KillStep::Graceful {
                pane: Some("=work:0.0".into()),
                wait_s: 10
            },
            KillStep::Term {
                pid: 4242,
                wait_s: 10
            },
            KillStep::KillPane {
                target: "=work:0.0".into()
            },
        ]
    );
}

#[test]
fn kill_plan_only_pane_ends_with_kill_session() {
    let plan = claude::kill_plan(&session(7171), &panes());
    assert_eq!(
        plan.last(),
        Some(&KillStep::KillSession {
            name: "solo".into()
        })
    );
    assert!(matches!(plan[0], KillStep::Graceful { .. }));
}

#[test]
fn kill_plan_outside_tmux_is_term_then_kill() {
    let plan = claude::kill_plan(&session(4343), &panes());
    assert_eq!(
        plan,
        vec![
            KillStep::Term {
                pid: 4343,
                wait_s: 10
            },
            KillStep::Kill { pid: 4343 }
        ]
    );
}

// ----- kill execution --------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn graceful_exit_stops_before_any_signal() {
    let f = fake(4242, &[START_A, ""]);
    let r = claude::kill(&f, &host(), &session(4242), &panes())
        .await
        .unwrap();
    assert!(r.ok, "{r:?}");
    assert!(r.message.contains("/exit"), "{}", r.message);
    assert_eq!(
        actions(&f),
        vec![v(&[
            "tmux",
            "send-keys",
            "-t",
            "=work:0.0",
            "-l",
            "/exit",
            ";",
            "send-keys",
            "-t",
            "=work:0.0",
            "Enter"
        ])]
    );
    let ps = f
        .calls()
        .into_iter()
        .find(|c| c.cmd.argv[0] == "ps")
        .unwrap();
    assert_eq!(ps.cmd.argv, v(&["ps", "-o", "lstart=", "-p", "4242"]));
    assert_eq!(ps.cmd.env.get("LC_ALL").map(String::as_str), Some("C"));
}

#[tokio::test(start_paused = true)]
async fn stubborn_tmux_session_escalates_to_term_then_kill_pane() {
    let f = fake(4242, &[START_A]);
    let r = claude::kill(&f, &host(), &session(4242), &panes())
        .await
        .unwrap();
    assert!(!r.ok, "still alive");
    let a = actions(&f);
    assert_eq!(a.len(), 3);
    assert_eq!(a[0][1], "send-keys");
    assert_eq!(a[1], v(&["kill", "-TERM", "4242"]));
    assert_eq!(a[2], v(&["tmux", "kill-pane", "-t", "=work:0.0"]));
}

#[tokio::test(start_paused = true)]
async fn only_pane_is_closed_with_kill_session() {
    let f = fake(7171, &[START_A]);
    claude::kill(&f, &host(), &session(7171), &panes())
        .await
        .unwrap();
    let a = actions(&f);
    assert_eq!(a[1], v(&["kill", "-TERM", "7171"]));
    assert_eq!(a[2], v(&["tmux", "kill-session", "-t", "=solo"]));
}

#[tokio::test(start_paused = true)]
async fn outside_tmux_uses_signals_only() {
    let f = fake(4343, &[START_B]);
    let r = claude::kill(&f, &host(), &session(4343), &panes())
        .await
        .unwrap();
    assert!(!r.ok);
    assert_eq!(
        actions(&f),
        vec![v(&["kill", "-TERM", "4343"]), v(&["kill", "-KILL", "4343"])]
    );

    let f = fake(4343, &[START_B, ""]);
    let r = claude::kill(&f, &host(), &session(4343), &panes())
        .await
        .unwrap();
    assert!(r.ok && r.message.contains("SIGTERM"), "{r:?}");
    assert_eq!(actions(&f), vec![v(&["kill", "-TERM", "4343"])]);
}

#[tokio::test(start_paused = true)]
async fn reused_pid_is_never_signalled() {
    let f = fake(4343, &["Fri Dec  5 09:00:00 2026"]);
    let e = claude::kill(&f, &host(), &session(4343), &panes())
        .await
        .unwrap_err();
    assert!(matches!(e, SessionError::PidMismatch(4343)), "{e:?}");
    assert!(actions(&f).is_empty());
}

#[tokio::test(start_paused = true)]
async fn pid_reused_mid_plan_counts_as_exited() {
    // Alive at the first check and through the graceful wait, then another process takes the
    // pid: no SIGTERM is sent to it.
    let mut replies = vec![START_A; 11];
    replies.push("Fri Dec  5 09:00:00 2026");
    let f = fake(4242, &replies);
    let r = claude::kill(&f, &host(), &session(4242), &panes())
        .await
        .unwrap();
    assert!(r.ok);
    assert_eq!(actions(&f).len(), 1, "only the /exit keys");
}

#[tokio::test(start_paused = true)]
async fn already_gone_monitor_only_windows_and_no_start_time() {
    let f = fake(4343, &[""]);
    let r = claude::kill(&f, &host(), &session(4343), &panes())
        .await
        .unwrap();
    assert!(r.ok && r.message.contains("already exited"));
    assert!(actions(&f).is_empty());

    let f = fake(4343, &[START_B]);
    let mut h = host();
    h.monitor_only = true;
    let e = claude::kill(&f, &h, &session(4343), &panes())
        .await
        .unwrap_err();
    assert!(matches!(e, SessionError::MonitorOnly));

    let w = HostCfg::new(HostId::new("winbox").unwrap(), Os::Windows);
    assert!(matches!(
        claude::kill(&f, &w, &session(4343), &panes()).await,
        Err(SessionError::Unsupported(_))
    ));

    let mut s = session(4343);
    s.proc_start = None;
    assert!(claude::kill(&f, &host(), &s, &panes()).await.is_err());
    assert!(f.calls().is_empty(), "nothing ran");
}

#[tokio::test(start_paused = true)]
async fn failed_tmux_command_is_a_remote_error() {
    let f = FakeTransport::new();
    let h = host();
    f.on(
        &h.id,
        &recheck_cmd(4242),
        FakeReply::ok(format!("{START_A}\n")),
    );
    f.on_prefix(&h.id, &["tmux"], FakeReply::exit(1, "can't find pane\n"));
    let e = claude::kill(&f, &h, &session(4242), &panes())
        .await
        .unwrap_err();
    assert!(matches!(e, SessionError::Remote(ref m) if m.contains("can't find pane")));
}

// ----- tmux sessions and attach ------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn tmux_kill_session_argv_and_errors() {
    let f = FakeTransport::new();
    f.set_default(FakeReply::ok(""));
    let r = tmux::kill_session(&f, &host(), "work").await.unwrap();
    assert!(r.ok);
    assert_eq!(
        f.calls()[0].cmd.argv,
        v(&["tmux", "kill-session", "-t", "=work"])
    );

    assert!(tmux::kill_session(&f, &host(), "a;rm").await.is_err());
    let mut h = host();
    h.monitor_only = true;
    assert!(matches!(
        tmux::kill_session(&f, &h, "work").await,
        Err(SessionError::MonitorOnly)
    ));
    assert_eq!(f.calls().len(), 1);

    let f = FakeTransport::new();
    f.set_default(FakeReply::exit(1, "can't find session: work"));
    assert!(matches!(
        tmux::kill_session(&f, &host(), "work").await,
        Err(SessionError::Remote(_))
    ));
}

#[test]
fn attach_commands() {
    assert_eq!(
        tmux::attach_cmd("work").unwrap().argv,
        v(&["tmux", "attach-session", "-t", "=work"])
    );
    assert_eq!(
        claude::attach_cmd(&session(4242)).unwrap().argv,
        v(&[
            "tmux",
            "select-window",
            "-t",
            "=work:0",
            ";",
            "select-pane",
            "-t",
            "=work:0.0",
            ";",
            "attach-session",
            "-t",
            "=work"
        ])
    );
    assert!(matches!(
        claude::attach_cmd(&session(4343)),
        Err(SessionError::NotAttachable)
    ));
}
