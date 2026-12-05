//! Integration contract for the front ends (WP10-WP12): job index owner and request socket,
//! `Core` freshness, client presence, tmux listing without buildwatch's job sessions.

use std::sync::Arc;

use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg, Recipe};
use buildwatch::jobs::owner::{self, OwnerLock, Request};
use buildwatch::jobs::remote::{LAUNCH_SH, LOG_SH, POLL_SH};
use buildwatch::model::{Freshness, HostId, JobClass, JobId, JobRequest, JobState, Os, Timestamp};
use buildwatch::paths::Paths;
use buildwatch::sessions::tmux;
use buildwatch::transport::FakeTransport;
use buildwatch::transport::fake::FakeReply;
use buildwatch::{Core, Error};

const T0: i64 = 1_764_860_400_000;

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn bb() -> HostId {
    hid("buildbox")
}

fn config() -> Config {
    let mut cfg = Config::default();
    let h = HostCfg::new(bb(), Os::Linux);
    cfg.hosts.insert(h.id.clone(), h);
    let mac = HostCfg::new(hid("mac"), Os::Macos);
    cfg.hosts.insert(mac.id.clone(), mac);
    cfg.recipes.insert(
        "build".into(),
        Recipe {
            class: JobClass::Build,
            cwd: None,
            argv: vec!["cargo".into(), "build".into()],
            env: Default::default(),
        },
    );
    cfg
}

struct Env {
    dir: tempfile::TempDir,
    fake: Arc<FakeTransport>,
}

impl Env {
    fn new() -> Self {
        let fake = Arc::new(FakeTransport::new());
        fake.on_prefix(
            &bb(),
            &["sh", "-c", LAUNCH_SH],
            FakeReply::ok("started 42\n"),
        );
        fake.on_prefix(
            &bb(),
            &["sh", "-c", POLL_SH],
            FakeReply::ok("running 42 0\n"),
        );
        fake.on_prefix(
            &bb(),
            &["sh", "-c", LOG_SH],
            FakeReply::ok(b"hi\x1b[0m\n".to_vec()),
        );
        Self {
            dir: tempfile::tempdir().unwrap(),
            fake,
        }
    }

    fn paths(&self) -> Paths {
        Paths::new(self.dir.path().join("cfg"), self.dir.path().join("state"))
    }

    fn core(&self) -> Core {
        Core::new(
            config(),
            self.paths(),
            self.fake.clone(),
            Arc::new(ManualClock::new(Timestamp(T0))),
        )
        .unwrap()
    }
}

fn build_req() -> JobRequest {
    JobRequest {
        host: bb(),
        recipe: "build".into(),
        repo: None,
    }
}

// ----- single owner of jobs.jsonl --------------------------------------------------------------

#[tokio::test]
async fn second_process_sends_job_requests_to_the_owner() {
    let env = Env::new();
    let a = env.core();
    assert!(a.is_job_owner());
    let handles = a.start_background().unwrap();

    let b = env.core();
    assert!(!b.is_job_owner(), "lock is held by the first core");
    match b.start_background() {
        Err(Error::Refused(m)) => assert!(m.contains("owns the job index"), "{m}"),
        other => panic!("expected refusal, got {:?}", other.map(|_| ())),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sock = owner::socket_path(&env.paths().jobs_index());
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Submit through the client: the owner runs it and records it.
        let job = b.submit_job(build_req()).await.unwrap();
        assert_eq!(job.state, JobState::Running);
        assert_eq!(a.job(&job.id).await.unwrap(), job);
        assert_eq!(b.jobs().await.unwrap(), vec![job.clone()]);
        assert_eq!(b.snapshot().await.unwrap().jobs, vec![job.clone()]);
        let c = b.job_log(&job.id, 0).await.unwrap();
        assert_eq!((c.data.as_str(), c.next_offset), ("hi\n", 7));
        let missing = JobId::new("20990101-000000-ffff").unwrap();
        assert!(matches!(
            b.job(&missing).await,
            Err(Error::NotFound { kind: "job", .. })
        ));
        // Owner-side errors are relayed.
        let err = b.cancel_job(&missing).await.unwrap_err();
        assert!(err.to_string().contains("unknown job"), "{err}");

        // Stop the owner: the socket goes away and the lock is released with the core.
        a.shutdown();
        for h in handles {
            h.await.unwrap();
        }
        assert!(!sock.exists());
        drop(a);
        let c = env.core();
        assert!(c.is_job_owner());
        assert_eq!(c.jobs().await.unwrap()[0].id, job.id);
    }
    #[cfg(not(unix))]
    {
        a.shutdown();
        for h in handles {
            h.await.unwrap();
        }
    }
}

#[tokio::test]
async fn owner_without_socket_reports_busy() {
    let env = Env::new();
    let one_shot = env.core();
    assert!(one_shot.is_job_owner());
    let other = env.core();
    let err = other.jobs().await.unwrap_err().to_string();
    assert!(err.contains("does not accept requests"), "{err}");
    assert!(
        err.contains(&format!("pid {}", std::process::id())),
        "{err}"
    );
    // Non-job calls work regardless of who owns the index.
    assert_eq!(other.freshness_all().len(), 2);
    drop(one_shot);
    assert!(
        OwnerLock::try_acquire(&env.paths().jobs_index())
            .unwrap()
            .is_some()
    );
}

#[test]
fn lock_is_exclusive_and_private() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("state/jobs.jsonl");
    let l1 = OwnerLock::try_acquire(&index).unwrap().expect("free");
    assert!(OwnerLock::try_acquire(&index).unwrap().is_none());
    assert_eq!(owner::owner_pid(&index), Some(std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(owner::lock_path(&index))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    drop(l1);
    assert!(OwnerLock::try_acquire(&index).unwrap().is_some());
}

#[test]
fn request_wire_format() {
    let r = Request::Log {
        id: JobId::new("20261204-153000-a1b2").unwrap(),
        offset: 9,
    };
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["op"], "log");
    assert_eq!(serde_json::from_value::<Request>(v).unwrap(), r);
    let bad = serde_json::from_str::<Request>(r#"{"op":"exec","argv":["sh"]}"#);
    assert!(bad.is_err(), "only job operations exist");
}

// ----- Core: freshness, presence, tmux listing ---------------------------------------------------

#[tokio::test]
async fn freshness_is_exposed_per_host() {
    let env = Env::new();
    let core = env.core();
    let all = core.freshness_all();
    assert_eq!(all.keys().cloned().collect::<Vec<_>>(), [bb(), hid("mac")]);
    let f = core.freshness(&bb()).unwrap();
    assert_eq!(f.metrics, Freshness::Unknown, "never observed");
    assert_eq!(all[&bb()], f);
    assert!(matches!(
        core.freshness(&hid("nope")),
        Err(Error::NotFound { kind: "host", .. })
    ));
    let json = serde_json::to_value(f).unwrap();
    assert_eq!(json["metrics"], "unknown");
}

#[tokio::test]
async fn client_guards_count_attached_front_ends() {
    let env = Env::new();
    let core = env.core();
    assert_eq!(core.clients(), 0);
    assert!(
        !core.polling_paused(),
        "polls for CLIENT_IDLE after startup"
    );
    let g1 = core.client_attached();
    let g2 = core.client_attached();
    assert_eq!(core.clients(), 2);
    drop(g1);
    assert_eq!(core.clients(), 1);
    drop(g2);
    assert_eq!(core.clients(), 0);
    assert!(!core.polling_paused(), "idle timer just started");
}

fn probe_output(tmux_body: &str) -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/linux");
    let mut out = String::new();
    for sec in [
        "metrics",
        "procs",
        "locks",
        "tmux_panes",
        "claude_files",
        "claude_procs",
    ] {
        out.push_str(&std::fs::read_to_string(format!("{dir}/{sec}/buildbox.txt")).unwrap());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("@@bw section=tmux_sessions v=1\n");
    out.push_str(tmux_body);
    out.push_str("@end\n");
    out
}

#[tokio::test]
async fn tmux_listing_hides_job_sessions_by_default() {
    let env = Env::new();
    env.fake.on_prefix(
        &bb(),
        &["sh", "-s"],
        FakeReply::ok(probe_output(
            "work\t2\t1\t1764860000\n\
             bw-20261204-153000-a1b2\t1\t0\t1764860000\n\
             bw-notajob\t1\t0\t1764860000\n",
        )),
    );
    let core = env.core();
    core.refresh(Some(&bb())).await.unwrap();
    let names = |include: bool| -> Vec<String> {
        core.tmux_sessions(Some(&bb()), include).unwrap()[&bb()]
            .iter()
            .map(|s| s.name.clone())
            .collect()
    };
    assert_eq!(names(false), ["work", "bw-notajob"]);
    assert_eq!(
        names(true),
        ["work", "bw-20261204-153000-a1b2", "bw-notajob"]
    );
    // All hosts: the never-probed host lists nothing.
    let all = core.tmux_sessions(None, false).unwrap();
    assert!(all[&hid("mac")].is_empty());
    assert_eq!(core.freshness(&bb()).unwrap().tmux, Freshness::Fresh);
}

#[test]
fn job_session_names() {
    assert_eq!(
        tmux::job_session_id("bw-20261204-153000-a1b2").map(|j| j.to_string()),
        Some("20261204-153000-a1b2".into())
    );
    for name in [
        "bw-",
        "bw-notajob",
        "bw-20261204-153000-A1B2",
        "bw-20261204-153000-a1b2x",
        "xbw-20261204-153000-a1b2",
        "20261204-153000-a1b2",
        "bw-2026120a-153000-a1b2",
    ] {
        assert!(!tmux::is_job_session(name), "{name}");
    }
}
