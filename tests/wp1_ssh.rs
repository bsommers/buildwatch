//! WP1: `SshTransport` against a stub `ssh` script that records its argv and runs the remote
//! string with a local `sh -c`, so the whole spawn path is exercised without a network.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use buildwatch::config::HostCfg;
use buildwatch::model::{HostId, Os};
use buildwatch::transport::quote::remote_argv;
use buildwatch::transport::{RemoteCmd, SshTransport, Transport, TransportError};

struct Stub {
    _dir: tempfile::TempDir,
    root: PathBuf,
    program: PathBuf,
    args_file: PathBuf,
}

/// `body` runs after the argv is recorded; `$last` holds the remote command string.
fn stub(body: &str) -> Stub {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let args_file = root.join("args");
    let program = root.join("fake-ssh");
    let script = format!(
        "#!/bin/sh\n: > '{args}'\nfor a in \"$@\"; do printf '%s\\0' \"$a\" >> '{args}'; done\n\
         for last in \"$@\"; do :; done\n{body}\n",
        args = args_file.display()
    );
    // The executable is created by a child `cp`, never opened for writing in this process.
    // Writing it here races with other test threads forking: a child forked while our write fd
    // is open keeps it until its own exec, and executing the script then fails with ETXTBSY.
    let source = root.join("fake-ssh.src");
    std::fs::write(&source, script).unwrap();
    let st = std::process::Command::new("cp")
        .arg(&source)
        .arg(&program)
        .status()
        .unwrap();
    assert!(st.success(), "cp fake ssh script");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    Stub {
        _dir: dir,
        root,
        program,
        args_file,
    }
}

const RUN_REMOTE: &str = "exec sh -c \"$last\"";

fn transport(s: &Stub) -> SshTransport {
    SshTransport::new(s.root.join("state/cm"))
        .unwrap()
        .with_program(s.program.clone())
}

fn host() -> HostCfg {
    let mut h = HostCfg::new(HostId::new("buildbox").unwrap(), Os::Linux);
    h.ssh_alias = Some("buildbox".into());
    h
}

fn recorded_args(p: &Path) -> Vec<String> {
    let raw = std::fs::read(p).unwrap();
    let mut v: Vec<String> = raw
        .split(|b| *b == 0)
        .map(|s| String::from_utf8(s.to_vec()).unwrap())
        .collect();
    v.pop();
    v
}

const T: Duration = Duration::from_secs(20);

#[tokio::test]
async fn argv_only_spawn_and_round_trip() {
    let s = stub(RUN_REMOTE);
    let t = transport(&s);
    let h = host();
    let cmd = RemoteCmd::new(["printf", "%s|", "a b", "it's", "$(nope)", ";x"]);
    let out = t.exec(&h, &cmd, T).await.unwrap();
    assert!(out.success(), "{}", out.stderr_lossy());
    assert_eq!(out.stdout_lossy(), "a b|it's|$(nope)|;x|");
    assert!(!out.truncated);

    let args = recorded_args(&s.args_file);
    let cp = format!("ControlPath={}/%C", s.root.join("state/cm").display());
    let want: Vec<String> = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "ControlMaster=auto",
        "-o",
        &cp,
        "-o",
        "ControlPersist=120",
        "buildbox",
        "--",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([remote_argv(Os::Linux, &cmd).unwrap()])
    .collect();
    assert_eq!(args, want);
    assert_eq!(args, t.ssh_argv(&h, &cmd, false).unwrap());
}

#[test]
fn control_dir_is_private() {
    let d = tempfile::tempdir().unwrap();
    let cm = d.path().join("state/cm");
    SshTransport::new(cm.clone()).unwrap();
    let mode = std::fs::metadata(&cm).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    // An existing, too-open directory is tightened.
    std::fs::set_permissions(&cm, std::fs::Permissions::from_mode(0o755)).unwrap();
    SshTransport::new(cm.clone()).unwrap();
    let mode = std::fs::metadata(&cm).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[tokio::test]
async fn exit_codes_and_stdin() {
    let s = stub(RUN_REMOTE);
    let t = transport(&s);
    let h = host();
    let out = t
        .exec(&h, &RemoteCmd::new(["sh", "-c", "echo err >&2; exit 3"]), T)
        .await
        .unwrap();
    assert_eq!(out.status, Some(3));
    assert_eq!(out.stderr_lossy(), "err\n");

    // A large stdin payload while stdout is also large must not deadlock.
    let payload: Vec<u8> = (0..600_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let out = t
        .exec_stdin(&h, &RemoteCmd::new(["cat"]), &payload, T)
        .await
        .unwrap();
    assert!(out.success());
    assert_eq!(out.stdout, payload);

    // A remote command exiting 255 is an exit code, not a connect failure.
    let out = t
        .exec(&h, &RemoteCmd::new(["sh", "-c", "exit 255"]), T)
        .await
        .unwrap();
    assert_eq!(out.status, Some(255));
}

#[tokio::test]
async fn stdout_is_capped() {
    let s = stub(RUN_REMOTE);
    let t = transport(&s).with_max_output(10);
    let out = t
        .exec(
            &host(),
            &RemoteCmd::new(["sh", "-c", "head -c 200000 /dev/zero"]),
            T,
        )
        .await
        .unwrap();
    assert!(out.success());
    assert!(out.truncated);
    assert_eq!(out.stdout.len(), 10);
}

#[tokio::test]
async fn timeout_kills() {
    let s = stub(RUN_REMOTE);
    let t = transport(&s);
    let start = std::time::Instant::now();
    let e = t
        .exec(
            &host(),
            &RemoteCmd::new(["sleep", "30"]),
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
    assert_eq!(e, TransportError::Timeout(Duration::from_millis(300)));
    assert!(e.is_unreachable());
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn connect_failure_is_classified() {
    let s = stub("echo 'ssh: connect to host buildbox port 22: Connection refused' >&2\nexit 255");
    let e = transport(&s)
        .exec(&host(), &RemoteCmd::new(["true"]), T)
        .await
        .unwrap_err();
    assert_eq!(
        e,
        TransportError::Connect("ssh: connect to host buildbox port 22: Connection refused".into())
    );
    assert!(e.is_unreachable());
}

#[tokio::test]
async fn refusals_spawn_nothing() {
    let s = stub(RUN_REMOTE);
    let t = transport(&s);

    let mut h = host();
    h.enabled = false;
    let e = t.exec(&h, &RemoteCmd::new(["true"]), T).await.unwrap_err();
    assert!(matches!(e, TransportError::Unavailable(_)));

    let mut h = host();
    h.ssh_alias = Some("-oProxyCommand=touch pwned".into());
    let e = t.exec(&h, &RemoteCmd::new(["true"]), T).await.unwrap_err();
    assert!(matches!(e, TransportError::Quote(_)));

    let e = t
        .exec(&host(), &RemoteCmd::new(["a\0b"]), T)
        .await
        .unwrap_err();
    assert!(matches!(e, TransportError::Quote(_)));

    assert!(!s.args_file.exists(), "stub ssh must not have run");
}

#[tokio::test]
async fn missing_program_is_spawn_error() {
    let d = tempfile::tempdir().unwrap();
    let t = SshTransport::new(d.path().join("cm"))
        .unwrap()
        .with_program(d.path().join("no-such-ssh"));
    let e = t
        .exec(&host(), &RemoteCmd::new(["true"]), T)
        .await
        .unwrap_err();
    assert!(matches!(e, TransportError::Spawn(_)));
}

#[test]
fn per_host_options_and_attach_line() {
    let d = tempfile::tempdir().unwrap();
    let t = SshTransport::new(d.path().join("cm")).unwrap();
    let mut h = HostCfg::new(HostId::new("winarm").unwrap(), Os::Linux);
    h.host = Some("winarm.example".into());
    h.user = Some("builder".into());
    h.port = Some(2222);
    h.proxy_jump = Some("mac".into());
    let cmd = RemoteCmd::new(["tmux", "attach", "-t", "main"]);
    let a = t.ssh_argv(&h, &cmd, true).unwrap();
    let i = a.iter().position(|x| x == "-t").unwrap();
    assert_eq!(
        &a[i..],
        &[
            "-t",
            "-p",
            "2222",
            "-l",
            "builder",
            "-J",
            "mac",
            "winarm.example",
            "--",
            "'tmux' 'attach' '-t' 'main'"
        ]
    );
    assert_eq!(
        t.attach_command_line(&h, &cmd).unwrap(),
        r#"ssh -t -p 2222 -l builder -J mac winarm.example -- ''\''tmux'\'' '\''attach'\'' '\''-t'\'' '\''main'\'''"#
    );
}
