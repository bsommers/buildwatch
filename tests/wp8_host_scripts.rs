//! WP8: the host-side job scripts run for real under a local `sh` (Unix only).
//!
//! Each test gets its own temp `HOME` (so `~/verify.lock` and `~/.cache/...` live in the temp dir,
//! never the real ones) and its own `TMUX_TMPDIR` (a private tmux server, if tmux exists).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use buildwatch::config::HostCfg;
use buildwatch::jobs::{LaunchSpec, RemoteJobState, remote};
use buildwatch::model::{HostId, Job, JobClass, JobId, JobState, Os, Timestamp};
use buildwatch::transport::{Output, RemoteCmd, Transport, TransportError, quote};

#[derive(Debug)]
struct LocalSh {
    home: PathBuf,
}

#[async_trait]
impl Transport for LocalSh {
    async fn exec(
        &self,
        host: &HostCfg,
        cmd: &RemoteCmd,
        timeout: Duration,
    ) -> Result<Output, TransportError> {
        let line = quote::host_remote_argv(host, cmd)?;
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(line)
            .env("HOME", &self.home)
            .env("TMUX_TMPDIR", self.home.join("tmux"))
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| TransportError::Spawn(e.to_string()))?;
        let out = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| TransportError::Timeout(timeout))?
            .map_err(|e| TransportError::Io(e.to_string()))?;
        Ok(Output {
            status: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
            elapsed: Duration::ZERO,
            truncated: false,
        })
    }

    async fn exec_stdin(
        &self,
        _: &HostCfg,
        _: &RemoteCmd,
        _: &[u8],
        _: Duration,
    ) -> Result<Output, TransportError> {
        unimplemented!()
    }

    fn interactive(
        &self,
        _: &HostCfg,
        _: &RemoteCmd,
    ) -> Result<std::process::ExitStatus, TransportError> {
        unimplemented!()
    }

    fn attach_command_line(&self, _: &HostCfg, _: &RemoteCmd) -> Result<String, TransportError> {
        unimplemented!()
    }
}

fn have(tool: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .stdout(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    t: LocalSh,
    host: HostCfg,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("tmux")).unwrap();
    std::fs::create_dir_all(home.join("work dir")).unwrap();
    let host = HostCfg::new(HostId::new("local").unwrap(), Os::Linux);
    Env {
        t: LocalSh { home: home.clone() },
        _dir: dir,
        home,
        host,
    }
}

static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn job_for(e: &Env, class: JobClass) -> (Job, LaunchSpec, RemoteCmd) {
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let id = JobId::new(format!(
        "20261204-120000-{:04x}{}",
        std::process::id() & 0xffff,
        n
    ))
    .unwrap();
    let job = Job {
        remote_dir: remote::job_dir(&e.host, &id),
        id: id.clone(),
        host: e.host.id.clone(),
        recipe: "test".into(),
        repo: None,
        class,
        state: JobState::Running,
        queued_at: Timestamp(0),
        started_at: Some(Timestamp(0)),
        ended_at: None,
        exit_code: None,
        waiting_for_lock: false,
        note: None,
        cmd: None,
    };
    let spec = LaunchSpec {
        id,
        host: e.host.id.clone(),
        class,
        label: "test".into(),
        repo: None,
        cmd: RemoteCmd::default(),
        lock: (class == JobClass::Verify).then(|| e.host.verify_lock.clone()),
    };
    (job, spec, RemoteCmd::default())
}

fn local_dir(e: &Env, job: &Job) -> PathBuf {
    let rest = job.remote_dir.strip_prefix("~/").unwrap();
    e.home.join(rest)
}

async fn wait_for(e: &Env, job: &Job, pred: impl Fn(&RemoteJobState) -> bool) -> RemoteJobState {
    let start = Instant::now();
    loop {
        let st = remote::poll(&e.t, &e.host, job).await.unwrap();
        if pred(&st) {
            return st;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out; last {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn launch_runs_detached_with_exact_argv_env_and_cwd() {
    let e = env();
    let (mut job, mut spec, _) = job_for(&e, JobClass::Build);
    let tricky = "a b'c\"$HOME`x`\nline2\n";
    spec.cmd = RemoteCmd::new([
        "sh",
        "-c",
        r#"printf '[%s]' "$X" "$1" "$(pwd)"; echo; echo err >&2; exit 3"#,
        "argv0",
        tricky,
    ])
    .with_cwd("~/work dir")
    .with_env("X", "y z;$(id)");
    remote::launch(&e.t, &e.host, &spec).await.unwrap();

    let dir = local_dir(&e, &job);
    assert_eq!(mode(&dir), 0o700);
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["id"], job.id.as_str());

    let st = wait_for(&e, &job, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    assert_eq!(st, RemoteJobState::Exited { code: 3 });

    job.state = JobState::Failed;
    let c = remote::read_log(&e.t, &e.host, &job, 0, 1 << 20)
        .await
        .unwrap();
    let want = format!(
        "[y z;$(id)][{tricky}][{}]\nerr\n",
        e.home.join("work dir").display()
    );
    assert_eq!(c.data, want);
    assert!(c.eof);
    assert_eq!(c.next_offset, want.len() as u64);

    // Byte offsets: reading from the middle continues exactly.
    let c2 = remote::read_log(&e.t, &e.host, &job, 5, 4).await.unwrap();
    assert_eq!(c2.offset, 5);
    assert_eq!(c2.data, &want[5..9]);
    assert_eq!(c2.next_offset, 9);
    assert!(!c2.eof, "a full chunk is not eof");
    let c3 = remote::read_log(&e.t, &e.host, &job, want.len() as u64, 100)
        .await
        .unwrap();
    assert!(c3.data.is_empty() && c3.eof);
    assert_eq!(c3.next_offset, want.len() as u64);

    // The same job dir is never launched twice.
    assert!(remote::launch(&e.t, &e.host, &spec).await.is_err());
}

#[tokio::test]
async fn bad_cwd_exits_126() {
    let e = env();
    let (job, mut spec, _) = job_for(&e, JobClass::Other);
    spec.cmd = RemoteCmd::new(["true"]).with_cwd("~/does-not-exist");
    remote::launch(&e.t, &e.host, &spec).await.unwrap();
    let st = wait_for(&e, &job, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    assert_eq!(st, RemoteJobState::Exited { code: 126 });
}

#[tokio::test]
async fn verify_waits_on_shared_lock_and_cancel_kills_only_flock() {
    if !have("flock") {
        eprintln!("skip: no flock");
        return;
    }
    let e = env();
    let lock = e.home.join("verify.lock");
    // A "manual verify" holding the same lock: `flock $HOME/verify.lock ...`.
    // Own process group, so killing it also kills the `sleep` that inherits the lock fd.
    let mut holder = {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("flock")
            .arg(&lock)
            .args(["sleep", "60"])
            .process_group(0)
            .spawn()
            .unwrap()
    };
    let start = Instant::now();
    while !lock.exists() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));

    let (job, mut spec, _) = job_for(&e, JobClass::Verify);
    spec.cmd = RemoteCmd::new(["sh", "-c", "echo ran; sleep 60"]);
    remote::launch(&e.t, &e.host, &spec).await.unwrap();
    let argv0 = std::fs::read_to_string(local_dir(&e, &job).join("argv.0")).unwrap();
    assert_eq!(argv0, "flock");
    let st = wait_for(&e, &job, |s| {
        matches!(
            s,
            RemoteJobState::Running {
                waiting_for_lock: true,
                ..
            }
        )
    })
    .await;
    let RemoteJobState::Running { pid, .. } = st else {
        unreachable!()
    };
    assert!(pid > 1);

    remote::cancel(&e.t, &e.host, &job, Duration::from_secs(5))
        .await
        .unwrap();
    let st = wait_for(&e, &job, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    let RemoteJobState::Exited { code } = st else {
        unreachable!()
    };
    assert_ne!(code, 0);
    assert!(
        holder.try_wait().unwrap().is_none(),
        "the other lock holder is untouched"
    );
    let log = std::fs::read_to_string(local_dir(&e, &job).join("log")).unwrap();
    assert!(!log.contains("ran"), "command never ran: {log:?}");
    let ok = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", holder.id())])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    holder.wait().unwrap();

    // Lock free now: the next verify runs and is not waiting.
    let (job2, mut spec2, _) = job_for(&e, JobClass::Verify);
    spec2.cmd = RemoteCmd::new(["sh", "-c", "echo ran"]);
    remote::launch(&e.t, &e.host, &spec2).await.unwrap();
    let st = wait_for(&e, &job2, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    assert_eq!(st, RemoteJobState::Exited { code: 0 });
}

#[tokio::test]
async fn cancel_running_job_kills_process_group() {
    let e = env();
    let (job, mut spec, _) = job_for(&e, JobClass::Build);
    // A child that ignores TERM forces the SIGKILL path; the grandchild must die with the group.
    spec.cmd = RemoteCmd::new([
        "sh",
        "-c",
        "trap '' TERM; sleep 120 & echo $! > grandchild; wait",
    ])
    .with_cwd(&*job.remote_dir.clone());
    remote::launch(&e.t, &e.host, &spec).await.unwrap();
    wait_for(&e, &job, |s| matches!(s, RemoteJobState::Running { .. })).await;
    let gc = local_dir(&e, &job).join("grandchild");
    let start = Instant::now();
    while !gc.exists() && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let gpid = std::fs::read_to_string(&gc).unwrap().trim().to_string();

    remote::cancel(&e.t, &e.host, &job, Duration::from_secs(1))
        .await
        .unwrap();
    let st = wait_for(&e, &job, |s| !matches!(s, RemoteJobState::Running { .. })).await;
    assert_eq!(
        st,
        RemoteJobState::Lost,
        "runner killed with its group: no exit file"
    );
    let alive = std::process::Command::new("kill")
        .args(["-0", &gpid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!alive, "grandchild {gpid} survived");

    // Cancel after the fact is a no-op.
    remote::cancel(&e.t, &e.host, &job, Duration::from_secs(1))
        .await
        .unwrap();
}

#[tokio::test]
async fn poll_unknown_dir_is_lost_and_prune_keeps_running_jobs() {
    let e = env();
    let (job, _, _) = job_for(&e, JobClass::Other);
    assert_eq!(
        remote::poll(&e.t, &e.host, &job).await.unwrap(),
        RemoteJobState::Lost
    );

    // Nothing to prune yet: the root does not exist.
    assert_eq!(
        remote::prune(&e.t, &e.host, Duration::from_secs(60))
            .await
            .unwrap(),
        0
    );

    let (done, mut s1, _) = job_for(&e, JobClass::Other);
    s1.cmd = RemoteCmd::new(["true"]);
    remote::launch(&e.t, &e.host, &s1).await.unwrap();
    wait_for(&e, &done, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    let (busy, mut s2, _) = job_for(&e, JobClass::Other);
    s2.cmd = RemoteCmd::new(["sleep", "30"]);
    remote::launch(&e.t, &e.host, &s2).await.unwrap();
    let root = local_dir(&e, &done).parent().unwrap().to_path_buf();
    let stray = root.join("not-a-job");
    std::fs::create_dir_all(&stray).unwrap();
    for d in [local_dir(&e, &done), local_dir(&e, &busy), stray.clone()] {
        let ok = std::process::Command::new("touch")
            .args(["-d", "2020-01-01"])
            .arg(&d)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    let n = remote::prune(&e.t, &e.host, Duration::from_secs(14 * 24 * 3600))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(!local_dir(&e, &done).exists());
    assert!(local_dir(&e, &busy).exists(), "running job kept");
    assert!(stray.exists(), "non-job dirs kept");
    remote::cancel(&e.t, &e.host, &busy, Duration::from_secs(1))
        .await
        .unwrap();
}

/// A tmux that "succeeds" without running anything (like a stale server that ignores `-c`):
/// launch notices no pid within 3 s and falls back to `setsid` / `nohup`.
#[tokio::test]
async fn launch_falls_back_when_tmux_does_not_start_the_job() {
    let mut e = env();
    let bin = e.home.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let src = e.home.join("tmux.src");
    std::fs::write(&src, "#!/bin/sh\nexit 0\n").unwrap();
    // Created by a child `cp`, never opened for writing here (avoids ETXTBSY under fork races).
    let fake = bin.join("tmux");
    assert!(
        std::process::Command::new("cp")
            .arg(&src)
            .arg(&fake)
            .status()
            .unwrap()
            .success()
    );
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    e.host.path_prepend = vec![bin.display().to_string()];
    let (job, mut spec, _) = job_for(&e, JobClass::Other);
    spec.cmd = RemoteCmd::new(["sh", "-c", "echo ran"]);
    let t0 = Instant::now();
    remote::launch(&e.t, &e.host, &spec).await.unwrap();
    assert!(
        t0.elapsed() >= Duration::from_secs(2),
        "waited for tmux first"
    );
    let st = wait_for(&e, &job, |s| matches!(s, RemoteJobState::Exited { .. })).await;
    assert_eq!(st, RemoteJobState::Exited { code: 0 });
    let log = std::fs::read_to_string(local_dir(&e, &job).join("log")).unwrap();
    assert_eq!(log, "ran\n");
}
