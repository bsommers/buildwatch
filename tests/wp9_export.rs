//! WP9 acceptance (docs/PLAN.md section 13): `track.py set` argv, gantt JSONL matching the
//! gantt-swarm-tracker PROTOCOL.md, and export failures that return promptly (never block).

use std::time::{Duration, Instant};

use buildwatch::config::{BuildTrackerCfg, ExportCfg, GanttCfg};
use buildwatch::export::build_tracker::BuildTracker;
use buildwatch::export::gantt::{Gantt, file_stem};
use buildwatch::export::{Exporter, from_config};
use buildwatch::model::{HostId, Job, JobClass, JobId, JobState, Timestamp};

fn job(state: JobState) -> Job {
    Job {
        id: JobId::new("20261204-153000-a1b2").unwrap(),
        host: HostId::new("buildbox").unwrap(),
        recipe: "verify".into(),
        repo: Some("myproject".into()),
        class: JobClass::Verify,
        state,
        queued_at: Timestamp::from_millis(1_767_225_600_000), // 2026-01-01T00:00:00Z
        started_at: Some(Timestamp::from_millis(1_767_225_605_000)),
        ended_at: None,
        exit_code: None,
        remote_dir: "~/.cache/buildwatch/jobs/20261204-153000-a1b2".into(),
        waiting_for_lock: false,
        note: None,
        cmd: None,
    }
}

fn bt(track_py: &str, dir: Option<&str>) -> BuildTracker {
    BuildTracker::new(BuildTrackerCfg {
        enabled: true,
        track_py: Some(track_py.into()),
        dir: dir.map(String::from),
    })
}

fn have_python() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ----- build-tracker -----------------------------------------------------------------------

#[test]
fn track_py_set_argv() {
    let b = bt("/opt/bt/track.py", Some("/w/tracker"));
    let mut j = job(JobState::Running);
    assert_eq!(
        b.argv(&j).unwrap(),
        [
            "python3",
            "/opt/bt/track.py",
            "--dir",
            "/w/tracker",
            "set",
            "20261204-153000-a1b2",
            "running",
            "verify on buildbox (myproject): running"
        ]
    );
    j.state = JobState::Failed;
    j.exit_code = Some(2);
    j.note = Some("tests\nfailed".into());
    let a = b.argv(&j).unwrap();
    assert_eq!(a[6], "failed");
    assert_eq!(
        a[7],
        "verify on buildbox (myproject): failed, exit 2: tests failed"
    );

    let states = [
        (JobState::Queued, "pending"),
        (JobState::Starting, "running"),
        (JobState::Running, "running"),
        (JobState::Cancelling, "running"),
        (JobState::Succeeded, "done"),
        (JobState::Failed, "failed"),
        (JobState::Cancelled, "failed"),
        (JobState::Lost, "failed"),
    ];
    let b = bt("/opt/bt/track.py", None);
    for (s, want) in states {
        let a = b.argv(&job(s)).unwrap();
        assert_eq!(a.len(), 6, "no --dir");
        assert_eq!(a[2], "set");
        assert_eq!(a[4], want, "{s:?}");
    }
    assert_eq!(
        b.add_argv(&job(JobState::Queued)).unwrap()[2..],
        [
            "add",
            "20261204-153000-a1b2",
            "verify on buildbox (myproject)"
        ]
    );
}

#[test]
fn note_never_looks_like_an_option() {
    let b = bt("/t.py", None);
    let mut j = job(JobState::Running);
    j.recipe = "-rf".into();
    assert!(!b.argv(&j).unwrap()[5].starts_with('-'));
}

#[tokio::test]
async fn missing_track_py_is_an_error_not_a_panic() {
    let b = BuildTracker::new(BuildTrackerCfg {
        enabled: true,
        track_py: None,
        dir: None,
    });
    assert!(b.job_changed(&job(JobState::Running)).await.is_err());
}

/// A stand-in track.py that logs its argv and, like the real one, refuses `set` for an unknown
/// task id until `add` has run.
const FAKE_TRACK: &str = r#"
import json, os, sys
d = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(d, "calls.jsonl"), "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
args = sys.argv[1:]
if "--dir" in args:
    i = args.index("--dir"); args = args[:i] + args[i + 2:]
known = os.path.join(d, "known")
if args[0] == "add":
    open(known, "w").close(); sys.exit(0)
if args[0] == "set" and not os.path.exists(known):
    print("unknown task id: " + args[1], file=sys.stderr); sys.exit(1)
if args[0] == "sleep":
    import time; time.sleep(30)
sys.exit(0)
"#;

#[tokio::test]
async fn unknown_task_is_added_then_set() {
    if !have_python() {
        eprintln!("skipped: python3 not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let py = tmp.path().join("track.py");
    std::fs::write(&py, FAKE_TRACK).unwrap();
    let b = bt(py.to_str().unwrap(), Some("/w/t"));
    b.job_changed(&job(JobState::Queued)).await.unwrap();
    b.job_changed(&job(JobState::Succeeded)).await.unwrap();
    let calls: Vec<Vec<String>> = std::fs::read_to_string(tmp.path().join("calls.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let verbs: Vec<(&str, &str)> = calls
        .iter()
        .map(|c| (c[2].as_str(), c.get(4).map_or("", String::as_str)))
        .collect();
    assert_eq!(
        verbs,
        [
            ("set", "pending"),
            ("add", "verify on buildbox (myproject)"),
            ("set", "pending"),
            ("set", "done")
        ]
    );
}

#[tokio::test]
async fn failing_or_hung_tracker_returns_promptly() {
    if !have_python() {
        eprintln!("skipped: python3 not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // Non-existent script: python exits 2.
    let b = bt(tmp.path().join("nope.py").to_str().unwrap(), None);
    assert!(b.job_changed(&job(JobState::Running)).await.is_err());

    // A script that hangs is killed at the timeout.
    let py = tmp.path().join("hang.py");
    std::fs::write(&py, "import time\ntime.sleep(30)\n").unwrap();
    let b = bt(py.to_str().unwrap(), None).with_timeout(Duration::from_millis(300));
    let t0 = Instant::now();
    let e = b.job_changed(&job(JobState::Running)).await.unwrap_err();
    assert!(e.to_string().contains("timed out"), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(10));
    // Repeated failures keep returning errors (logged once, never panicking).
    assert!(b.job_changed(&job(JobState::Failed)).await.is_err());
}

// ----- gantt ---------------------------------------------------------------------------------

fn gantt(dir: &str, agent: Option<&str>) -> Gantt {
    Gantt::new(GanttCfg {
        enabled: true,
        dir: Some(dir.into()),
        agent_id: agent.map(String::from),
    })
}

const STATES: [&str; 6] = ["start", "progress", "done", "blocked", "failed", "note"];

#[test]
fn gantt_lines_match_protocol() {
    let g = gantt("/w/.tracker", None);
    let mut j = job(JobState::Starting);
    let line = g.event_line(&j).unwrap();
    assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["agent", "msg", "pct", "state", "t"]);
    assert_eq!(v["t"], "2026-01-01T00:00:05.000Z");
    assert_eq!(v["agent"], "20261204-153000-a1b2");
    assert_eq!(v["state"], "start");
    assert_eq!(v["pct"], 0);

    let cases = [
        (JobState::Queued, false, "note", None),
        (JobState::Running, false, "progress", None),
        (JobState::Running, true, "blocked", None),
        (JobState::Cancelling, false, "note", None),
        (JobState::Succeeded, false, "done", Some(100)),
        (JobState::Failed, false, "failed", None),
        (JobState::Cancelled, false, "failed", None),
        (JobState::Lost, false, "failed", None),
    ];
    for (s, lock, want, pct) in cases {
        j.state = s;
        j.waiting_for_lock = lock;
        j.ended_at = s
            .is_terminal()
            .then(|| Timestamp::from_millis(1_767_225_630_000));
        let v: serde_json::Value = serde_json::from_str(&g.event_line(&j).unwrap()).unwrap();
        assert_eq!(v["state"], want, "{s:?}");
        assert!(STATES.contains(&v["state"].as_str().unwrap()));
        assert_eq!(v["pct"].as_u64(), pct, "{s:?}");
        let t = v["t"].as_str().unwrap();
        match s {
            JobState::Queued => assert_eq!(t, "2026-01-01T00:00:00.000Z"),
            _ if s.is_terminal() => assert_eq!(t, "2026-01-01T00:00:30.000Z"),
            _ => assert_eq!(t, "2026-01-01T00:00:05.000Z"),
        }
        assert!(v["msg"].as_str().unwrap().starts_with("verify on buildbox"));
    }
}

#[tokio::test]
async fn gantt_appends_to_events_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".tracker");
    let g = gantt(dir.to_str().unwrap(), Some("buildwatch"));
    g.job_changed(&job(JobState::Starting)).await.unwrap();
    g.job_changed(&job(JobState::Succeeded)).await.unwrap();
    let body = std::fs::read_to_string(dir.join("events/buildwatch.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = body
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["agent"], "buildwatch");
    assert_eq!(lines[1]["state"], "done");
}

#[test]
fn agent_file_names_are_sanitized_like_the_tracker() {
    assert_eq!(file_stem("job:1@x"), "job_1_x");
    assert_eq!(file_stem("a/../b"), "a_.._b");
    assert_eq!(file_stem(".."), "_..");
    assert_eq!(file_stem(""), "_");
    let g = gantt("/w/.tracker", Some("../escape"));
    let p = g.events_file(&job(JobState::Running)).unwrap();
    assert_eq!(
        p,
        std::path::Path::new("/w/.tracker/events/_.._escape.jsonl")
    );
}

#[tokio::test]
async fn gantt_failure_is_an_error_not_a_panic() {
    let tmp = tempfile::tempdir().unwrap();
    // `dir` is a regular file, so `events/` cannot be created.
    let f = tmp.path().join("file");
    std::fs::write(&f, "x").unwrap();
    let g = gantt(f.to_str().unwrap(), None);
    assert!(g.job_changed(&job(JobState::Running)).await.is_err());
    assert!(g.job_changed(&job(JobState::Running)).await.is_err());
    let none = Gantt::new(GanttCfg {
        enabled: true,
        dir: None,
        agent_id: None,
    });
    assert!(none.job_changed(&job(JobState::Running)).await.is_err());
}

#[test]
fn exporters_are_opt_in() {
    assert!(from_config(&ExportCfg::default()).is_empty());
    let mut cfg = ExportCfg::default();
    cfg.gantt.enabled = true;
    let v = from_config(&cfg);
    assert_eq!(v.iter().map(|e| e.name()).collect::<Vec<_>>(), ["gantt"]);
}
