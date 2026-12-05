//! WP10 acceptance (docs/PLAN.md sections 10, 11, 13): every command through `Core` with
//! `FakeTransport`, `--json` output, exit codes 0/1/2/3, confirmations for kill and VM stop,
//! interactive attach, and `job run --follow` through the job owner's socket.

use std::sync::Arc;
use std::time::Duration;

use buildwatch::Core;
use buildwatch::cli::{BufConsole, Cli, exec, exec_local};
use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg, Recipe};
use buildwatch::jobs::remote::{LAUNCH_SH, LOG_SH, POLL_SH};
use buildwatch::model::{
    AdapterId, HostCheck, HostId, Job, JobClass, JobState, LogChunk, Os, Snapshot, Timestamp,
    TmuxSession,
};
use buildwatch::paths::Paths;
use buildwatch::transport::FakeTransport;
use buildwatch::transport::fake::FakeReply;
use clap::Parser;

const T0: i64 = 1_796_200_000_000;

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn bb() -> HostId {
    hid("buildbox")
}

fn config() -> Config {
    let mut cfg = Config::default();
    let mut h = HostCfg::new(bb(), Os::Linux);
    h.poll.jobs = Duration::from_millis(20);
    h.vm_adapters = vec![AdapterId::LinDevvm];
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

/// Linux buildbox probe output with two tmux sessions (one of them a buildwatch job session).
fn probe_output() -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/linux");
    let mut out = String::new();
    for sec in ["metrics", "procs", "locks", "claude_files", "claude_procs"] {
        out.push_str(&std::fs::read_to_string(format!("{dir}/{sec}/buildbox.txt")).unwrap());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("@@bw section=tmux_sessions v=1\n");
    out.push_str("main\t2\t1\t1796161434\n");
    out.push_str("bw-20261204-153000-a1b2\t1\t0\t1796161434\n");
    out.push_str("@end\n@@bw section=tmux_panes v=1\n@end\n");
    out
}

struct Env {
    dir: tempfile::TempDir,
    fake: Arc<FakeTransport>,
}

impl Env {
    fn new() -> Self {
        let fake = Arc::new(FakeTransport::new());
        fake.on_prefix(&bb(), &["sh", "-s"], FakeReply::ok(probe_output()));
        fake.on_prefix(
            &hid("mac"),
            &["sh", "-s"],
            FakeReply::ConnectFail("no route".into()),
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

    fn calls_with(&self, argv0: &[&str]) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.cmd.argv.len() >= argv0.len() && c.cmd.argv[..argv0.len()] == *argv0)
            .count()
    }
}

fn cmd(args: &[&str]) -> buildwatch::cli::args::Command {
    let argv = std::iter::once("buildwatch").chain(args.iter().copied());
    Cli::try_parse_from(argv).unwrap().command
}

async fn run(core: &Core, args: &[&str], con: &mut BufConsole) -> u8 {
    match exec(core, cmd(args), con).await {
        Ok(c) => c,
        Err(e) => {
            con.err
                .extend_from_slice(format!("buildwatch: {e}\n").as_bytes());
            e.exit_code()
        }
    }
}

// ----- status / hosts -------------------------------------------------------------------------

#[tokio::test]
async fn status_table_and_unreachable_exit_code() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(run(&core, &["status"], &mut con).await, 3, "mac is down");
    let out = con.out_str();
    println!("{out}");
    let first = out.lines().next().unwrap();
    assert!(first.starts_with("HOST"), "{out}");
    let bbline = out.lines().find(|l| l.starts_with("buildbox")).unwrap();
    assert!(bbline.contains("up "), "{bbline}");
    assert!(bbline.contains("5.36/24"), "{bbline}");
    let tmux_col = out.lines().next().unwrap().find("TMUX").unwrap();
    assert_eq!(
        &bbline[tmux_col..tmux_col + 1],
        "1",
        "job session not counted: {out}"
    );
    // The lin-devvm listing is not scripted, so the VM section has no data yet.
    assert!(bbline.ends_with("no data: vms"), "{bbline}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("mac") && l.contains("down")),
        "{out}"
    );
    assert!(out.contains("mac: "), "down note: {out}");

    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["status", "--host", "buildbox", "--json"], &mut con).await,
        0
    );
    let snap: Snapshot = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(snap.hosts.keys().collect::<Vec<_>>(), vec![&bb()]);
    assert_eq!(snap.hosts[&bb()].tmux.value.as_ref().unwrap().len(), 2);
}

#[tokio::test]
async fn unknown_host_is_a_usage_error() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(run(&core, &["status", "--host", "nope"], &mut con).await, 2);
    assert_eq!(
        run(&core, &["tmux", "list", "--host", "nope"], &mut con).await,
        2
    );
}

#[tokio::test]
async fn hosts_list_and_check() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(run(&core, &["hosts", "list", "--json"], &mut con).await, 0);
    let v: serde_json::Value = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(v[0]["id"], "buildbox");
    assert_eq!(v[0]["vm_adapters"][0], "lin-devvm");
    assert!(v[0].get("user").is_none() && v[0].get("host").is_none());

    let mut con = BufConsole::default();
    let code = run(&core, &["hosts", "check", "mac", "--json"], &mut con).await;
    let checks: Vec<HostCheck> = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(checks.len(), 1);
    assert!(!checks[0].reachable);
    assert_eq!(code, 3);
}

// ----- tmux / claude --------------------------------------------------------------------------

#[tokio::test]
async fn tmux_list_hides_job_sessions_unless_all() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(
        run(
            &core,
            &["tmux", "list", "--host", "buildbox", "--json"],
            &mut con
        )
        .await,
        0
    );
    let m: std::collections::BTreeMap<HostId, Vec<TmuxSession>> =
        serde_json::from_slice(&con.out).unwrap();
    let names: Vec<&str> = m[&bb()].iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["main"]);

    let mut con = BufConsole::default();
    run(
        &core,
        &["tmux", "list", "--host", "buildbox", "--all"],
        &mut con,
    )
    .await;
    let out = con.out_str();
    assert!(out.contains("bw-20261204-153000-a1b2"), "{out}");
    assert!(out.starts_with("HOST"), "{out}");

    // All hosts: mac is down, so exit 3 with a warning, buildbox still listed.
    let mut con = BufConsole::default();
    assert_eq!(run(&core, &["tmux", "list"], &mut con).await, 3);
    assert!(
        con.err_str().contains("mac unreachable"),
        "{}",
        con.err_str()
    );
    assert!(con.out_str().contains("main"));
}

#[tokio::test]
async fn tmux_kill_confirms() {
    let env = Env::new();
    env.fake
        .on_prefix(&bb(), &["tmux", "kill-session"], FakeReply::ok(""));
    let core = env.core();

    // No terminal and no --yes: refused as a usage error, nothing killed.
    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["tmux", "kill", "buildbox", "main"], &mut con).await,
        2
    );
    assert_eq!(con.prompts.len(), 1);
    assert!(con.prompts[0].contains("main"), "{:?}", con.prompts);
    assert_eq!(env.calls_with(&["tmux", "kill-session"]), 0);

    // Declined.
    let mut con = BufConsole {
        answer: Some(false),
        ..Default::default()
    };
    assert_eq!(
        run(&core, &["tmux", "kill", "buildbox", "main"], &mut con).await,
        1
    );
    assert_eq!(env.calls_with(&["tmux", "kill-session"]), 0);

    // Unknown session: usage error before any prompt.
    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["tmux", "kill", "buildbox", "other"], &mut con).await,
        2
    );
    assert!(con.prompts.is_empty());

    // --yes: killed without a prompt.
    let mut con = BufConsole::default();
    let code = run(
        &core,
        &["tmux", "kill", "buildbox", "main", "--yes", "--json"],
        &mut con,
    )
    .await;
    assert_eq!(code, 0, "{}", con.err_str());
    assert!(con.prompts.is_empty());
    let r: serde_json::Value = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(r["ok"], true);
    assert_eq!(env.calls_with(&["tmux", "kill-session"]), 1);
}

#[tokio::test]
async fn tmux_attach_is_interactive() {
    let env = Env::new();
    env.fake
        .on_prefix(&bb(), &["tmux", "attach-session"], FakeReply::ok(""));
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["tmux", "attach", "buildbox", "main"], &mut con).await,
        0,
        "{}",
        con.err_str()
    );
    let calls = env.fake.calls();
    let a = calls
        .iter()
        .find(|c| c.cmd.argv.first().map(String::as_str) == Some("tmux"))
        .unwrap();
    assert!(a.interactive);
    assert_eq!(a.cmd.argv, ["tmux", "attach-session", "-t", "=main"]);

    // Unreachable host: exit 3.
    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["tmux", "attach", "mac", "main"], &mut con).await,
        3
    );
}

#[tokio::test]
async fn claude_list_and_unknown_kill() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(
        run(
            &core,
            &["claude", "list", "--host", "buildbox", "--json"],
            &mut con
        )
        .await,
        0
    );
    let v: serde_json::Value = serde_json::from_slice(&con.out).unwrap();
    assert!(v["buildbox"].is_array());
    let mut con = BufConsole::default();
    assert_eq!(
        run(
            &core,
            &["claude", "kill", "buildbox", "999999", "--yes"],
            &mut con
        )
        .await,
        2
    );
}

// ----- VMs ------------------------------------------------------------------------------------

#[tokio::test]
async fn vm_stop_confirms_and_bad_adapter_is_usage() {
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole {
        answer: Some(false),
        ..Default::default()
    };
    assert_eq!(
        run(
            &core,
            &["vm", "stop", "buildbox", "lin-devvm", "dev1"],
            &mut con
        )
        .await,
        1
    );
    assert_eq!(con.prompts.len(), 1);
    assert!(Cli::try_parse_from(["buildwatch", "vm", "stop", "buildbox", "nope", "x"]).is_err());
    let mut con = BufConsole::default();
    assert_eq!(
        run(
            &core,
            &["vm", "status", "buildbox", "lin-devvm", "bad name"],
            &mut con
        )
        .await,
        2
    );
}

// ----- jobs -----------------------------------------------------------------------------------

#[tokio::test]
async fn job_run_as_one_shot_owner_launches_the_job() {
    let env = Env::new();
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ok("started 42\n"),
    );
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", POLL_SH],
        FakeReply::ok("running 42 0\n"),
    );
    let core = env.core();
    let mut con = BufConsole::default();
    assert_eq!(
        run(
            &core,
            &["job", "run", "buildbox", "build", "--json"],
            &mut con
        )
        .await,
        0,
        "{}",
        con.err_str()
    );
    assert!(core.is_job_owner());
    let job: Job = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(job.state, JobState::Running, "launched by the one-shot");
    assert!(!con.err_str().contains("nothing runs"), "{}", con.err_str());
    assert_eq!(env.calls_with(&["sh", "-c", LAUNCH_SH]), 1);

    let mut con = BufConsole::default();
    assert_eq!(run(&core, &["job", "list", "--json"], &mut con).await, 0);
    let jobs: Vec<Job> = serde_json::from_slice(&con.out).unwrap();
    assert_eq!(jobs, vec![job.clone()]);

    let mut con = BufConsole::default();
    assert_eq!(
        run(&core, &["job", "run", "buildbox", "nope"], &mut con).await,
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_run_follow_as_one_shot_owner_runs_to_the_end() {
    let env = Env::new();
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ok("started 42\n"),
    );
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", POLL_SH],
        FakeReply::ok("running 42 0\n"),
    );
    env.fake
        .on_prefix(&bb(), &["sh", "-c", POLL_SH], FakeReply::ok("exit 0\n"));
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LOG_SH],
        FakeReply::ok(b"hello \x1b[1mworld\x1b[0m\n".to_vec()),
    );
    env.fake
        .on_prefix(&bb(), &["sh", "-c", LOG_SH], FakeReply::ok(""));
    let core = env.core();
    let mut con = BufConsole::default();
    let code = tokio::time::timeout(
        Duration::from_secs(20),
        run(
            &core,
            &["job", "run", "buildbox", "build", "--follow"],
            &mut con,
        ),
    )
    .await
    .expect("follow finishes");
    assert_eq!(code, 0, "{}", con.err_str());
    assert!(core.is_job_owner());
    assert!(con.out_str().contains("hello world\n"), "{}", con.out_str());
    assert!(con.err_str().contains("succeeded"), "{}", con.err_str());
    assert_eq!(core.jobs().await.unwrap()[0].state, JobState::Succeeded);
}

#[tokio::test]
async fn non_job_commands_never_take_the_job_lock() {
    use buildwatch::jobs::OwnerLock;
    let env = Env::new();
    let core = env.core();
    let mut con = BufConsole::default();
    run(&core, &["status"], &mut con).await;
    run(&core, &["tmux", "list"], &mut con).await;
    run(&core, &["hosts", "check"], &mut con).await;
    assert!(
        !con.err_str().contains("jobs unavailable"),
        "{}",
        con.err_str()
    );
    // A `serve` / TUI starting now gets the lock and starts its background tasks.
    let index = env.paths().jobs_index();
    let lock = OwnerLock::try_acquire(&index).unwrap();
    assert!(lock.is_some(), "status left the job lock free");
    drop(lock);
    let owner = env.core();
    let handles = owner.start_background().unwrap();
    // The one-shot, still alive, now reads jobs through the owner.
    let mut con = BufConsole::default();
    run(&core, &["status", "--json"], &mut con).await;
    let snap: Snapshot = serde_json::from_slice(&con.out).unwrap();
    assert!(snap.jobs.is_empty());
    owner.shutdown();
    for h in handles {
        h.await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_run_follow_through_the_owner() {
    let env = Env::new();
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LAUNCH_SH],
        FakeReply::ok("started 42\n"),
    );
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", POLL_SH],
        FakeReply::ok("running 42 0\n"),
    );
    env.fake
        .on_prefix(&bb(), &["sh", "-c", POLL_SH], FakeReply::ok("exit 0\n"));
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LOG_SH],
        FakeReply::ok(b"hello \x1b[1mworld\x1b[0m\n".to_vec()),
    );
    env.fake
        .on_prefix(&bb(), &["sh", "-c", LOG_SH], FakeReply::ok(""));
    let owner = env.core();
    let handles = owner.start_background().unwrap();

    let cli = env.core();
    assert!(!cli.is_job_owner());
    let mut con = BufConsole::default();
    let code = tokio::time::timeout(
        Duration::from_secs(20),
        run(
            &cli,
            &["job", "run", "buildbox", "build", "--follow"],
            &mut con,
        ),
    )
    .await
    .expect("follow finishes");
    assert_eq!(code, 0, "{}", con.err_str());
    let out = con.out_str();
    assert!(out.starts_with("queued job "), "{out}");
    assert!(out.contains("hello world\n"), "{out}");
    assert!(con.err_str().contains("succeeded"), "{}", con.err_str());

    // job log --json: LogChunk lines, following next_offset.
    let id = cli.jobs().await.unwrap()[0].id.to_string();
    let mut con = BufConsole::default();
    assert_eq!(run(&cli, &["job", "log", &id, "--json"], &mut con).await, 0);
    let first: LogChunk = serde_json::from_str(con.out_str().lines().next().unwrap()).unwrap();
    assert_eq!(first.offset, 0);

    owner.shutdown();
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn second_one_shot_gets_a_retry_message() {
    let env = Env::new();
    let first = env.core();
    assert!(first.is_job_owner(), "first job call takes the lock");
    let second = env.core();
    let mut con = BufConsole::default();
    assert_eq!(run(&second, &["job", "list"], &mut con).await, 1);
    assert!(con.err_str().contains("retry"), "{}", con.err_str());
    // status still works: jobs come from the index file without the lock.
    let mut con = BufConsole::default();
    run(&second, &["status", "--host", "buildbox"], &mut con).await;
    assert!(
        !con.err_str().contains("jobs unavailable"),
        "{}",
        con.err_str()
    );
    assert!(con.out_str().contains("buildbox"));
}

// ----- local commands -------------------------------------------------------------------------

#[test]
fn config_check_and_token_new_need_no_core() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("cfg"), dir.path().join("state"));
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.hosts_file(), "[hosts.x\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(paths.hosts_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let mut con = BufConsole::default();
    let code = exec_local(&paths, &cmd(&["config", "check", "--json"]), &mut con)
        .unwrap()
        .unwrap();
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_slice(&con.out).unwrap();
    assert!(v.as_array().unwrap().iter().any(|f| f["level"] == "error"));

    let mut con = BufConsole::default();
    let code = exec_local(&paths, &cmd(&["token", "new"]), &mut con)
        .unwrap()
        .unwrap();
    assert_eq!(code, 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(paths.token_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let mut con = BufConsole::default();
    let e = exec_local(&paths, &cmd(&["token", "new"]), &mut con)
        .unwrap()
        .unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");

    let mut con = BufConsole::default();
    let e = exec_local(&paths, &cmd(&["catalog", "show"]), &mut con)
        .unwrap()
        .unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("catalog sync"));

    assert!(exec_local(&paths, &cmd(&["status"]), &mut con).is_none());
}
