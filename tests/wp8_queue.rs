//! WP8 acceptance: queue state machine against FakeTransport (docs/PLAN.md sections 10, 12).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg, Recipe};
use buildwatch::export::{ExportError, Exporter};
use buildwatch::jobs::remote::{self, CANCEL_SH, LAUNCH_SH, LOG_SH, POLL_SH, PRUNE_SH};
use buildwatch::jobs::{JobError, JobQueue, JobStore};
use buildwatch::model::{
    Event, HostId, Job, JobClass, JobRequest, JobState, Os, Timestamp, limits,
};
use buildwatch::transport::fake::{FakeCall, FakeReply};
use buildwatch::transport::{FakeTransport, RemoteCmd};
use tokio::sync::broadcast;

const T0: i64 = 1_764_860_400_000; // 2025-12-04T15:00:00Z

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn config() -> Config {
    let mut cfg = Config::default();
    let mut bb = HostCfg::new(hid("buildbox"), Os::Linux);
    bb.build_slots = 2;
    cfg.hosts.insert(bb.id.clone(), bb);
    let mut mon = HostCfg::new(hid("winarm"), Os::Windows);
    mon.monitor_only = true;
    cfg.hosts.insert(mon.id.clone(), mon);
    let win = HostCfg::new(hid("winx"), Os::Windows);
    cfg.hosts.insert(win.id.clone(), win);
    cfg.recipes.insert(
        "verify".into(),
        Recipe {
            class: JobClass::Verify,
            cwd: Some("{repo}".into()),
            argv: vec!["scripts/verify.sh".into()],
            env: [("CARGO_BUILD_JOBS".to_string(), "4".to_string())].into(),
        },
    );
    cfg.recipes.insert(
        "release-build".into(),
        Recipe {
            class: JobClass::Build,
            cwd: Some("{repo}/sub".into()),
            argv: vec!["cargo".into(), "build".into(), "--release".into()],
            env: Default::default(),
        },
    );
    cfg.repos.insert(
        "myproject".into(),
        [(hid("buildbox"), "~/src/myproject".to_string())].into(),
    );
    cfg
}

struct Rig {
    _dir: tempfile::TempDir,
    store_path: std::path::PathBuf,
    cfg: Arc<Config>,
    fake: Arc<FakeTransport>,
    clock: Arc<ManualClock>,
    events: broadcast::Sender<Event>,
    q: JobQueue,
}

fn rig_with(exporters: Vec<Box<dyn Exporter>>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("state/jobs.jsonl");
    let cfg = Arc::new(config());
    let fake = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(Timestamp(T0)));
    let (events, _) = broadcast::channel(256);
    let q = JobQueue::new(
        cfg.clone(),
        fake.clone(),
        JobStore::open(&store_path).unwrap(),
        clock.clone(),
        events.clone(),
        exporters,
    )
    .unwrap();
    Rig {
        _dir: dir,
        store_path,
        cfg,
        fake,
        clock,
        events,
        q,
    }
}

fn rig() -> Rig {
    rig_with(Vec::new())
}

impl Rig {
    /// A second queue over the same store and transport: a buildwatch restart.
    fn restart(&self) -> JobQueue {
        JobQueue::new(
            self.cfg.clone(),
            self.fake.clone(),
            JobStore::open(&self.store_path).unwrap(),
            self.clock.clone(),
            self.events.clone(),
            Vec::new(),
        )
        .unwrap()
    }

    fn bb(&self) -> HostId {
        hid("buildbox")
    }

    fn launches_ok(&self) {
        self.fake.on_prefix(
            &self.bb(),
            &["sh", "-c", LAUNCH_SH],
            FakeReply::ok("started 4242\n"),
        );
        // Jobs without an exact poll rule keep running.
        self.fake.on_prefix(
            &self.bb(),
            &["sh", "-c", POLL_SH],
            FakeReply::ok("running 1 0\n"),
        );
    }

    fn poll_reply(&self, job: &Job, reply: FakeReply) {
        self.fake.on(&self.bb(), &remote::poll_cmd(job), reply);
    }

    fn calls_with(&self, script: &str) -> Vec<FakeCall> {
        self.fake
            .calls()
            .into_iter()
            .filter(|c| c.cmd.argv.get(2).map(String::as_str) == Some(script))
            .collect()
    }
}

fn verify_req() -> JobRequest {
    JobRequest {
        host: hid("buildbox"),
        recipe: "verify".into(),
        repo: Some("myproject".into()),
    }
}

fn build_req() -> JobRequest {
    JobRequest {
        host: hid("buildbox"),
        recipe: "release-build".into(),
        repo: Some("myproject".into()),
    }
}

// ----- launch spec and argv ------------------------------------------------------------------

#[tokio::test]
async fn verify_launch_wraps_argv_in_host_side_flock() {
    let r = rig();
    r.launches_ok();
    let job = r.q.submit(verify_req()).await.unwrap();
    assert_eq!(job.state, JobState::Running);
    assert!(
        job.id.as_str().starts_with("20251204-150000-"),
        "{}",
        job.id
    );
    assert_eq!(
        job.remote_dir,
        format!("~/.cache/buildwatch/jobs/{}", job.id)
    );

    let spec = r.q.launch_spec(&job).unwrap();
    assert_eq!(spec.lock.as_deref(), Some("~/verify.lock"));
    assert_eq!(spec.cmd.cwd.as_deref(), Some("~/src/myproject"));
    assert_eq!(
        remote::job_argv(&spec),
        ["flock", "~/verify.lock", "scripts/verify.sh"]
    );

    let launches = r.calls_with(LAUNCH_SH);
    assert_eq!(launches.len(), 1);
    let argv = &launches[0].cmd.argv;
    assert_eq!(&argv[..2], ["sh", "-c"]);
    assert_eq!(argv[3], "bw-launch");
    assert_eq!(argv[4], job.remote_dir);
    assert_eq!(argv[5], job.id.as_str());
    let meta: serde_json::Value = serde_json::from_str(&argv[6]).unwrap();
    assert_eq!(meta["class"], "verify");
    assert_eq!(meta["lock"], "~/verify.lock");
    assert_eq!(argv[7], remote::RUN_SH);
    assert_eq!(argv[8], "~/src/myproject", "cwd");
    assert_eq!(argv[9], "1", "lock flag");
    assert_eq!(argv[10], "1", "env count");
    assert_eq!(argv[11], "CARGO_BUILD_JOBS=4");
    assert_eq!(&argv[12..], ["flock", "~/verify.lock", "scripts/verify.sh"]);
    // Nothing is passed through the transport's env or cwd: values only as positional args.
    assert!(launches[0].cmd.env.is_empty() && launches[0].cmd.cwd.is_none());
}

#[tokio::test]
async fn build_launch_has_no_flock_and_substitutes_repo() {
    let r = rig();
    r.launches_ok();
    let job = r.q.submit(build_req()).await.unwrap();
    let argv = &r.calls_with(LAUNCH_SH)[0].cmd.argv;
    assert_eq!(argv[8], "~/src/myproject/sub");
    assert_eq!(argv[9], "0");
    assert_eq!(argv[10], "0");
    assert_eq!(&argv[11..], ["cargo", "build", "--release"]);
    assert!(r.q.launch_spec(&job).unwrap().lock.is_none());
}

#[tokio::test]
async fn submit_refuses_bad_requests() {
    let r = rig();
    let mut req = verify_req();
    req.host = hid("winarm");
    assert!(matches!(
        r.q.submit(req).await,
        Err(JobError::MonitorOnly(_))
    ));
    let mut req = verify_req();
    req.host = hid("winx");
    assert!(matches!(r.q.submit(req).await, Err(JobError::Remote(_))));
    let mut req = verify_req();
    req.recipe = "nope".into();
    assert!(matches!(r.q.submit(req).await, Err(JobError::Config(_))));
    let mut req = verify_req();
    req.repo = None;
    assert!(matches!(r.q.submit(req).await, Err(JobError::Config(_))));
    let mut req = verify_req();
    req.repo = Some("unknown".into());
    assert!(matches!(r.q.submit(req).await, Err(JobError::Config(_))));
    assert!(r.q.list().is_empty());
    assert!(r.fake.calls().is_empty());
}

// ----- class limits ----------------------------------------------------------------------------

#[tokio::test]
async fn verify_jobs_serialize_per_host() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(verify_req()).await.unwrap();
    // FakeTransport replies queue up: one poll at the second submit, one per tick.
    r.poll_reply(&a, FakeReply::ok("running 4242 0\n"));
    r.poll_reply(&a, FakeReply::ok("running 4242 0\n"));
    r.poll_reply(&a, FakeReply::ok("exit 0\n"));
    let b = r.q.submit(verify_req()).await.unwrap();
    assert_eq!(a.state, JobState::Running);
    assert_eq!(b.state, JobState::Queued);
    assert_eq!(r.calls_with(LAUNCH_SH).len(), 1);

    r.q.tick().await.unwrap();
    assert_eq!(r.q.get(&b.id).unwrap().state, JobState::Queued);
    assert_eq!(r.calls_with(LAUNCH_SH).len(), 1);

    r.clock.advance(Duration::from_secs(60));
    r.q.tick().await.unwrap();
    let a2 = r.q.get(&a.id).unwrap();
    assert_eq!(a2.state, JobState::Succeeded);
    assert_eq!(a2.exit_code, Some(0));
    assert_eq!(a2.ended_at, Some(Timestamp(T0 + 60_000)));
    assert_eq!(r.q.get(&b.id).unwrap().state, JobState::Running);
    let launches = r.calls_with(LAUNCH_SH);
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].cmd.argv[5], b.id.as_str(), "FIFO");
}

#[tokio::test]
async fn build_slots_and_unbounded_other() {
    let r = rig();
    r.launches_ok();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", POLL_SH],
        FakeReply::ok("running 1 0\n"),
    );
    let b1 = r.q.submit(build_req()).await.unwrap();
    let b2 = r.q.submit(build_req()).await.unwrap();
    let b3 = r.q.submit(build_req()).await.unwrap();
    assert_eq!(b1.state, JobState::Running);
    assert_eq!(b2.state, JobState::Running);
    assert_eq!(b3.state, JobState::Queued);
    // A verify is a separate class: it starts even though builds are full.
    let v = r.q.submit(verify_req()).await.unwrap();
    assert_eq!(v.state, JobState::Running);
    for i in 0..5 {
        let j =
            r.q.submit_cmd(
                &r.bb(),
                JobClass::Other,
                format!("vm:cvm:start:vm{i}"),
                RemoteCmd::new(["cvm", "start", "vm"]),
            )
            .await
            .unwrap();
        assert_eq!(j.state, JobState::Running);
    }
    let launches = r.calls_with(LAUNCH_SH);
    assert_eq!(launches.len(), 8);
    assert_eq!(&launches[7].cmd.argv[11..], ["cvm", "start", "vm"]);
}

#[tokio::test]
async fn waiting_for_lock_is_reported() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(verify_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ok("running 4242 1\n"));
    r.poll_reply(&a, FakeReply::ok("running 4242 0\n"));
    r.q.tick().await.unwrap();
    let j = r.q.get(&a.id).unwrap();
    assert_eq!(j.state, JobState::Running);
    assert!(j.waiting_for_lock);
    r.q.tick().await.unwrap();
    assert!(!r.q.get(&a.id).unwrap().waiting_for_lock);
}

#[tokio::test]
async fn connect_failure_requeues_and_launch_error_fails() {
    let r = rig();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ConnectFail("no route".into()),
    );
    r.launches_ok(); // second launch reply
    let a = r.q.submit(build_req()).await.unwrap();
    assert_eq!(a.state, JobState::Queued);
    assert!(a.note.as_deref().unwrap().contains("no route"));

    r.q.tick().await.unwrap();
    let a = r.q.get(&a.id).unwrap();
    assert_eq!(a.state, JobState::Running);
    assert!(a.note.is_none());

    let r = rig();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::exit(3, "buildwatch: job dir already used"),
    );
    let b = r.q.submit(build_req()).await.unwrap();
    assert_eq!(b.state, JobState::Failed);
    assert!(b.note.unwrap().contains("already used"));
}

// ----- cancel in each state --------------------------------------------------------------------

#[tokio::test]
async fn cancel_queued_is_local() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(verify_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ok("running 1 0\n"));
    let b = r.q.submit(verify_req()).await.unwrap();
    r.fake.clear_calls();
    let c = r.q.cancel(&b.id).await.unwrap();
    assert_eq!(c.state, JobState::Cancelled);
    assert_eq!(c.ended_at, Some(Timestamp(T0)));
    assert!(r.fake.calls().is_empty(), "no remote call for a queued job");
    // Cancelled jobs are never started later.
    r.poll_reply(&a, FakeReply::ok("exit 0\n"));
    r.q.tick().await.unwrap();
    assert_eq!(r.q.get(&b.id).unwrap().state, JobState::Cancelled);
    assert_eq!(r.calls_with(LAUNCH_SH).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn cancel_running_and_waiting_job_sends_remote_cancel() {
    let r = rig();
    r.launches_ok();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", CANCEL_SH],
        FakeReply::ok("terminated\n"),
    );
    let a = r.q.submit(verify_req()).await.unwrap();
    let c = r.q.cancel(&a.id).await.unwrap();
    assert_eq!(c.state, JobState::Cancelled);
    let calls = r.calls_with(CANCEL_SH);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].cmd.argv[3..],
        ["bw-cancel".to_string(), a.remote_dir.clone(), "10".into()]
    );

    // Waiting on the lock: same remote call; the host script kills only the flock.
    let b = r.q.submit(verify_req()).await.unwrap();
    r.poll_reply(&b, FakeReply::ok("running 9 1\n"));
    r.q.tick().await.unwrap();
    assert!(r.q.get(&b.id).unwrap().waiting_for_lock);
    let c = r.q.cancel(&b.id).await.unwrap();
    assert_eq!(c.state, JobState::Cancelled);
    assert!(!c.waiting_for_lock);
}

#[tokio::test(start_paused = true)]
async fn cancel_starting_and_unreachable_then_retry() {
    let r = rig();
    // Launch times out: the job may have started, so it stays Starting.
    r.fake
        .on_prefix(&r.bb(), &["sh", "-c", LAUNCH_SH], FakeReply::Timeout);
    let a = r.q.submit(build_req()).await.unwrap();
    assert_eq!(a.state, JobState::Starting);

    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", CANCEL_SH],
        FakeReply::ConnectFail("down".into()),
    );
    r.fake
        .on_prefix(&r.bb(), &["sh", "-c", CANCEL_SH], FakeReply::ok("killed\n"));
    let e = r.q.cancel(&a.id).await.unwrap_err();
    assert!(matches!(e, JobError::Transport(_)));
    let j = r.q.get(&a.id).unwrap();
    assert_eq!(j.state, JobState::Cancelling);
    assert!(j.note.is_some());

    // Next tick: still running on the host -> cancel re-sent; then it is gone -> Cancelled.
    r.poll_reply(&a, FakeReply::ok("running 5 0\n"));
    r.poll_reply(&a, FakeReply::ok("exit 143\n"));
    r.q.tick().await.unwrap();
    assert_eq!(r.q.get(&a.id).unwrap().state, JobState::Cancelling);
    assert_eq!(r.calls_with(CANCEL_SH).len(), 2, "cancel re-sent");
    r.q.tick().await.unwrap();
    let j = r.q.get(&a.id).unwrap();
    assert_eq!(j.state, JobState::Cancelled);
    assert_eq!(j.exit_code, Some(143));

    // Cancelling again: terminal is a bad state.
    assert!(matches!(
        r.q.cancel(&a.id).await,
        Err(JobError::BadState {
            action: "cancel",
            ..
        })
    ));
    let unknown = buildwatch::model::JobId::new("20990101-000000-ffff").unwrap();
    assert!(matches!(
        r.q.cancel(&unknown).await,
        Err(JobError::UnknownJob(_))
    ));
}

// ----- reconcile after restart -----------------------------------------------------------------

#[tokio::test]
async fn reconcile_after_restart() {
    let r = rig();
    r.launches_ok();
    let done = r.q.submit(build_req()).await.unwrap();
    let failed = r.q.submit(build_req()).await.unwrap();
    let lost = r.q.submit(verify_req()).await.unwrap();
    let running =
        r.q.submit_cmd(
            &r.bb(),
            JobClass::Other,
            "vm:cvm:start:a".into(),
            RemoteCmd::new(["true"]),
        )
        .await
        .unwrap();
    for j in [&done, &failed, &lost, &running] {
        assert_eq!(j.state, JobState::Running);
    }
    let unreachable = r.q.submit(build_req()).await.unwrap();
    assert_eq!(unreachable.state, JobState::Queued, "build slots full");
    drop(r.q.list());

    // Restart: a new queue over the same store sees the same jobs.
    let q2 = r.restart();
    assert_eq!(q2.list().len(), 5);
    assert_eq!(q2.get(&done.id).unwrap().state, JobState::Running);

    r.poll_reply(&done, FakeReply::ok("exit 0\n"));
    r.poll_reply(&failed, FakeReply::ok("exit 2\n"));
    r.poll_reply(&lost, FakeReply::ok("lost\n"));
    r.poll_reply(&running, FakeReply::ok("running 77 0\n"));
    r.fake.clear_calls();
    q2.reconcile(None).await.unwrap();
    assert_eq!(q2.get(&done.id).unwrap().state, JobState::Succeeded);
    let f = q2.get(&failed.id).unwrap();
    assert_eq!((f.state, f.exit_code), (JobState::Failed, Some(2)));
    assert_eq!(q2.get(&lost.id).unwrap().state, JobState::Lost);
    assert_eq!(q2.get(&running.id).unwrap().state, JobState::Running);
    assert_eq!(q2.get(&unreachable.id).unwrap().state, JobState::Queued);
    // Reconcile polls only, never launches.
    assert_eq!(r.calls_with(POLL_SH).len(), 4);
    assert!(r.calls_with(LAUNCH_SH).is_empty());

    // A third start sees the reconciled states from the store.
    let q3 = r.restart();
    assert_eq!(q3.get(&lost.id).unwrap().state, JobState::Lost);
    assert_eq!(q3.get(&done.id).unwrap().exit_code, Some(0));
}

#[tokio::test]
async fn reconcile_skips_unreachable_hosts_and_queued_vm_jobs_survive_restart() {
    let r = rig();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ConnectFail("down".into()),
    );
    let cmd = RemoteCmd::new(["cvm", "stop", "a"])
        .with_cwd("~/vms")
        .with_env("CVM_QUIET", "1");
    let vm =
        r.q.submit_cmd(
            &r.bb(),
            JobClass::Other,
            "vm:cvm:stop:a".into(),
            cmd.clone(),
        )
        .await
        .unwrap();
    assert_eq!(vm.state, JobState::Queued);
    assert_eq!(vm.cmd, Some(Box::new(buildwatch::jobs::job_cmd(&cmd))));

    // Restart: the command comes back from the job index. Reconcile never launches it.
    let q2 = r.restart();
    assert_eq!(q2.get(&vm.id).unwrap().cmd, vm.cmd);
    assert_eq!(q2.launch_spec(&vm).unwrap().cmd, cmd);
    r.launches_ok();
    r.fake.clear_calls();
    q2.reconcile(None).await.unwrap();
    assert!(r.calls_with(LAUNCH_SH).is_empty());
    assert_eq!(q2.get(&vm.id).unwrap().state, JobState::Queued);
    // Scheduler ticks start it normally (the first still hits the queued connect failure),
    // with the stored argv.
    q2.tick().await.unwrap();
    assert_eq!(q2.get(&vm.id).unwrap().state, JobState::Queued);
    q2.tick().await.unwrap();
    let j = q2.get(&vm.id).unwrap();
    assert_eq!(j.state, JobState::Running);
    let launch = r.calls_with(LAUNCH_SH).pop().unwrap();
    assert!(
        launch
            .cmd
            .argv
            .ends_with(&["cvm".into(), "stop".into(), "a".into()])
    );
    assert!(launch.cmd.argv.contains(&"CVM_QUIET=1".to_string()));
    assert!(launch.cmd.argv.contains(&"~/vms".to_string()));

    // A VM job written by an older buildwatch (no `cmd` in the index) fails instead.
    let r = rig();
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ConnectFail("down".into()),
    );
    let old =
        r.q.submit_cmd(
            &r.bb(),
            JobClass::Other,
            "vm:cvm:stop:a".into(),
            RemoteCmd::new(["cvm", "stop", "a"]),
        )
        .await
        .unwrap();
    let mut legacy = old.clone();
    legacy.cmd = None;
    JobStore::open(&r.store_path)
        .unwrap()
        .append(&legacy)
        .unwrap();
    let q2 = r.restart();
    r.launches_ok();
    q2.tick().await.unwrap();
    let j = q2.get(&old.id).unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert!(j.note.unwrap().contains("older buildwatch"));

    // Unreachable during reconcile: state unchanged.
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ConnectFail("down".into()));
    r.q.reconcile(Some(&r.bb())).await.unwrap();
    assert_eq!(r.q.get(&a.id).unwrap().state, JobState::Running);
}

// ----- logs ------------------------------------------------------------------------------------

#[tokio::test]
async fn log_reads_by_byte_offset() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(build_req()).await.unwrap();
    let raw = b"Compiling\r\x1b[1mfoo\x1b[0m \xe2\x9c\x93\n\xff\xe2\x9c".to_vec();
    r.fake.on(
        &r.bb(),
        &remote::log_cmd(&a, 100, limits::LOG_CHUNK_MAX),
        FakeReply::ok(raw.clone()),
    );
    let c = r.q.log(&a.id, 100).await.unwrap();
    let call = r.calls_with(LOG_SH).pop().unwrap();
    assert_eq!(
        call.cmd.argv[3..],
        [
            "bw-log".to_string(),
            a.remote_dir.clone(),
            "101".into(),
            "262144".into()
        ]
    );
    assert_eq!(c.offset, 100);
    assert!(!c.eof, "job still running");
    // CR, escape sequences and other controls are removed; invalid UTF-8 is U+FFFD; the partial
    // char at the end is not consumed, so `next_offset` stops before it.
    assert_eq!(c.data, "Compilingfoo \u{2713}\n\u{fffd}");
    assert_eq!(c.next_offset, 100 + raw.len() as u64 - 2);

    // Finished job and a short read: eof, and the partial char is consumed as U+FFFD.
    r.poll_reply(&a, FakeReply::ok("exit 0\n"));
    r.q.tick().await.unwrap();
    let a = r.q.get(&a.id).unwrap();
    r.fake.on(
        &r.bb(),
        &remote::log_cmd(&a, 0, limits::LOG_CHUNK_MAX),
        FakeReply::ok(raw.clone()),
    );
    let c = r.q.log(&a.id, 0).await.unwrap();
    assert!(c.eof);
    assert_eq!(c.data, "Compilingfoo \u{2713}\n\u{fffd}\u{fffd}");
    assert_eq!(c.next_offset, raw.len() as u64);

    // A full-size chunk is never eof, even for a finished job.
    let big = vec![b'x'; limits::LOG_CHUNK_MAX + 10];
    r.fake.on(
        &r.bb(),
        &remote::log_cmd(&a, 5, limits::LOG_CHUNK_MAX),
        FakeReply::ok(big),
    );
    let c = r.q.log(&a.id, 5).await.unwrap();
    assert_eq!(c.data.len(), limits::LOG_CHUNK_MAX);
    assert_eq!(c.next_offset, 5 + limits::LOG_CHUNK_MAX as u64);
    assert!(!c.eof);

    // An escape sequence cut by the chunk end is read again whole with the next chunk.
    let mut cut = vec![b'y'; limits::LOG_CHUNK_MAX - 4];
    cut.extend_from_slice(b"\x1b[31");
    r.fake.on(
        &r.bb(),
        &remote::log_cmd(&a, 7, limits::LOG_CHUNK_MAX),
        FakeReply::ok(cut),
    );
    let c = r.q.log(&a.id, 7).await.unwrap();
    assert!(!c.eof);
    assert_eq!(c.data.len(), limits::LOG_CHUNK_MAX - 4);
    assert_eq!(c.next_offset, 7 + limits::LOG_CHUNK_MAX as u64 - 4);
}

#[test]
fn sanitize_log_strips_controls_and_escapes() {
    let (s, n) = remote::sanitize_log(b"a\x1b[1;31mred\x1b[0m\tb\r\n\x07\x7f", false);
    assert_eq!((s.as_str(), n), ("ared\tb\n", 21));
    // OSC title (BEL and ST terminated) and two-byte escapes.
    let (s, _) = remote::sanitize_log(b"\x1b]0;title\x07x\x1b]2;t\x1b\\y\x1b(Bz", false);
    assert_eq!(s, "xyz");
    // C1 controls (U+0080..U+009F) are removed too.
    let (s, _) = remote::sanitize_log("p\u{85}q\u{9b}r".as_bytes(), false);
    assert_eq!(s, "pqr");
    // Incomplete escape at the end: held back unless final.
    let (s, n) = remote::sanitize_log(b"ok\x1b]0;ti", false);
    assert_eq!((s.as_str(), n), ("ok", 2));
    let (s, n) = remote::sanitize_log(b"ok\x1b]0;ti", true);
    assert_eq!((s.as_str(), n), ("ok]0;ti", 8));
    // Malformed CSI: only ESC is dropped.
    let (s, n) = remote::sanitize_log(b"\x1b[1\x01z", false);
    assert_eq!((s.as_str(), n), ("[1z", 5));
    // An unterminated sequence longer than the hold-back cap is not held back forever.
    let mut long = b"\x1b[".to_vec();
    long.extend(std::iter::repeat_n(b'1', 400));
    let (s, n) = remote::sanitize_log(&long, false);
    assert_eq!((s.len(), n), (401, 402));
    // Text without controls passes through and is consumed whole.
    let (s, n) = remote::sanitize_log("plain \u{2713}\n".as_bytes(), false);
    assert_eq!((s.as_str(), n), ("plain \u{2713}\n", 10));
}

#[tokio::test]
async fn log_of_never_started_job_is_empty() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(verify_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ok("running 1 0\n"));
    let b = r.q.submit(verify_req()).await.unwrap();
    r.fake.clear_calls();
    let c = r.q.log(&b.id, 0).await.unwrap();
    assert!(c.data.is_empty() && !c.eof);
    r.q.cancel(&b.id).await.unwrap();
    let c = r.q.log(&b.id, 0).await.unwrap();
    assert!(c.data.is_empty() && c.eof);
    assert!(r.fake.calls().is_empty());
}

// ----- store, events, exporters, prune ---------------------------------------------------------

#[test]
fn store_is_private_latest_wins_and_compacts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep/state/jobs.jsonl");
    let store = JobStore::open(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
    let mk = |id: &str, state| Job {
        id: buildwatch::model::JobId::new(id).unwrap(),
        host: hid("buildbox"),
        recipe: "verify".into(),
        repo: None,
        class: JobClass::Verify,
        state,
        queued_at: Timestamp(1),
        started_at: None,
        ended_at: None,
        exit_code: None,
        remote_dir: format!("~/.cache/buildwatch/jobs/{id}"),
        waiting_for_lock: false,
        note: None,
        cmd: None,
    };
    store
        .append(&mk("20261204-000000-0001", JobState::Queued))
        .unwrap();
    store
        .append(&mk("20261204-000000-0002", JobState::Queued))
        .unwrap();
    buildwatch::fsutil::append_private(&path, b"{not json\n\n").unwrap();
    store
        .append(&mk("20261204-000000-0001", JobState::Running))
        .unwrap();
    let jobs = store.load().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        jobs[0].id.as_str(),
        "20261204-000000-0001",
        "queue order kept"
    );
    assert_eq!(jobs[0].state, JobState::Running, "latest line wins");

    store.compact(&[jobs[1].id.clone()]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert_eq!(store.load().unwrap()[0].state, JobState::Running);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[derive(Debug, Default)]
struct FailingExporter {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Exporter for FailingExporter {
    fn name(&self) -> &'static str {
        "failing"
    }
    async fn job_changed(&self, _job: &Job) -> Result<(), ExportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(ExportError::Failed {
            exporter: "failing",
            message: "boom".into(),
        })
    }
}

#[tokio::test]
async fn events_and_failing_exporters_never_block() {
    let calls = Arc::new(AtomicUsize::new(0));
    let r = rig_with(vec![Box::new(FailingExporter {
        calls: calls.clone(),
    })]);
    let mut rx = r.events.subscribe();
    r.launches_ok();
    let a = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ok("exit 1\n"));
    r.q.tick().await.unwrap();
    let mut states = Vec::new();
    while let Ok(Event::JobUpdated(j)) = rx.try_recv() {
        states.push(j.state);
    }
    assert_eq!(
        states,
        [
            JobState::Queued,
            JobState::Starting,
            JobState::Running,
            JobState::Failed
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    // Every change is in the store.
    let lines = std::fs::read_to_string(&r.store_path).unwrap();
    assert_eq!(lines.lines().count(), 4);
}

#[tokio::test]
async fn prune_removes_old_local_entries_and_remote_dirs() {
    let r = rig();
    r.launches_ok();
    let old = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&old, FakeReply::ok("exit 0\n"));
    r.q.tick().await.unwrap();
    r.clock.advance(Duration::from_secs(13 * 24 * 3600));
    let recent = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&recent, FakeReply::ok("exit 0\n"));
    r.q.tick().await.unwrap();
    let still = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&still, FakeReply::ok("running 3 0\n"));
    r.clock.advance(Duration::from_secs(2 * 24 * 3600));

    r.fake
        .on_prefix(&r.bb(), &["sh", "-c", PRUNE_SH], FakeReply::ok("3\n"));
    r.fake.on_prefix(
        &r.bb(),
        &["sh", "-c", PRUNE_SH],
        FakeReply::ConnectFail("down".into()),
    );
    let rep =
        r.q.prune(buildwatch::jobs::queue::PRUNE_AFTER)
            .await
            .unwrap();
    assert_eq!(rep.removed_remote, 3);
    assert_eq!(rep.removed_local, 1);
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert!(r.q.get(&old.id).is_none());
    assert!(r.q.get(&recent.id).is_some());
    assert!(r.q.get(&still.id).is_some());
    let call = r.calls_with(PRUNE_SH).pop().unwrap();
    assert_eq!(
        call.cmd.argv[3..],
        [
            "bw-prune".to_string(),
            "~/.cache/buildwatch/jobs".into(),
            "20160".into()
        ]
    );
    // Only the dispatchable host is pruned (monitor-only and Windows hosts are skipped).
    assert_eq!(r.calls_with(PRUNE_SH).len(), 1);
    assert_eq!(r.restart().list().len(), 2);

    let rep = r.q.prune(Duration::from_secs(1)).await.unwrap();
    assert_eq!(rep.errors.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn run_ticks_until_shutdown() {
    let r = rig();
    r.launches_ok();
    let a = r.q.submit(build_req()).await.unwrap();
    r.poll_reply(&a, FakeReply::ok("running 1 0\n"));
    r.poll_reply(&a, FakeReply::ok("exit 0\n"));
    let q = Arc::new(r.q);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let h = tokio::spawn(q.clone().run(rx));
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(q.get(&a.id).unwrap().state, JobState::Succeeded);
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}
