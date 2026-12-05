//! WP1: `quote::remote_argv` round-trips arbitrary argv through a real local shell
//! (docs/PLAN.md section 12), and through `pwsh` when it is installed.
#![cfg(unix)]

use std::process::Command;

use buildwatch::model::Os;
use buildwatch::transport::RemoteCmd;
use buildwatch::transport::quote::remote_argv;
use proptest::prelude::*;

fn no_nul() -> impl Strategy<Value = String> {
    any::<String>().prop_map(|s| s.replace('\0', ""))
}

/// Any string, biased towards shell metacharacters.
fn nasty() -> impl Strategy<Value = String> {
    prop_oneof![
        no_nul(),
        "[ '\"$`\\\\;&|<>(){}*?!#~=%\n\t-]{0,12}",
        Just("~/".to_string()),
        Just("~".to_string()),
        Just("-n".to_string()),
    ]
}

fn split_nul(out: &[u8]) -> Vec<String> {
    let mut parts: Vec<String> = out
        .split(|b| *b == 0)
        .map(|p| String::from_utf8(p.to_vec()).unwrap())
        .collect();
    assert_eq!(parts.pop().as_deref(), Some(""), "output ends with NUL");
    parts
}

fn expected(arg: &str) -> String {
    match arg.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap()),
        None => arg.to_string(),
    }
}

fn run_sh(script: &str) -> std::process::Output {
    Command::new("sh").arg("-c").arg(script).output().unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn sh_round_trip(args in proptest::collection::vec(nasty(), 1..6)) {
        let mut argv = vec!["printf".to_string(), "%s\\0".to_string()];
        argv.extend(args.iter().cloned());
        let s = remote_argv(Os::Linux, &RemoteCmd::new(argv)).unwrap();
        let out = run_sh(&s);
        prop_assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let want: Vec<String> = args.iter().map(|a| expected(a)).collect();
        prop_assert_eq!(split_nul(&out.stdout), want);
    }

    #[test]
    fn sh_env_round_trip(key in "[A-Za-z_][A-Za-z0-9_]{0,10}", val in no_nul()) {
        // Avoid clobbering variables the shell itself relies on.
        prop_assume!(!matches!(key.as_str(), "PATH" | "IFS" | "HOME" | "ENV" | "PS4"));
        let cmd = RemoteCmd::new(["printenv", key.as_str()]).with_env(key.clone(), val.clone());
        let out = run_sh(&remote_argv(Os::Linux, &cmd).unwrap());
        prop_assert!(out.status.success());
        prop_assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{val}\n"));
    }
}

#[test]
fn sh_cwd_with_metacharacters() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("a b'c$(x)");
    std::fs::create_dir(&d).unwrap();
    let cmd = RemoteCmd::new(["pwd"]).with_cwd(d.to_str().unwrap());
    let out = run_sh(&remote_argv(Os::Linux, &cmd).unwrap());
    assert!(out.status.success());
    assert_eq!(
        std::fs::canonicalize(String::from_utf8(out.stdout).unwrap().trim_end()).unwrap(),
        std::fs::canonicalize(&d).unwrap()
    );
    // A missing cwd fails the command instead of running it elsewhere.
    let cmd = RemoteCmd::new(["true"]).with_cwd(t.path().join("nope").to_str().unwrap());
    assert!(
        !run_sh(&remote_argv(Os::Linux, &cmd).unwrap())
            .status
            .success()
    );
}

#[test]
fn injection_attempts_stay_literal() {
    for evil in [
        "$(touch pwned)",
        "`touch pwned`",
        "x; touch pwned",
        "x' ; touch pwned; '",
    ] {
        let t = tempfile::tempdir().unwrap();
        let cmd = RemoteCmd::new(["echo", evil]).with_cwd(t.path().to_str().unwrap());
        let out = run_sh(&remote_argv(Os::Linux, &cmd).unwrap());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{evil}\n"));
        assert!(!t.path().join("pwned").exists(), "{evil}");
    }
}

fn pwsh_available() -> bool {
    Command::new("pwsh")
        .args(["-NoProfile", "-Command", "exit 0"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Runs the encoded script with local `pwsh` (the remote side uses Windows PowerShell; the
/// quoting rules are the same).
#[test]
fn pwsh_round_trip_when_present() {
    if !pwsh_available() {
        eprintln!("pwsh not installed; skipping");
        return;
    }
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(16));
    let strat = proptest::collection::vec("[^\0\"]{0,16}", 1..4);
    runner
        .run(&strat, |args| {
            let mut argv = vec!["printf".to_string(), "%s\\0".to_string()];
            argv.extend(args.iter().cloned());
            let s = remote_argv(Os::Windows, &RemoteCmd::new(argv)).unwrap();
            let b64 = s.rsplit(' ').next().unwrap();
            let out = Command::new("pwsh")
                .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", b64])
                .output()
                .unwrap();
            prop_assert!(out.status.success());
            let want: Vec<String> = args.iter().map(|a| expected(a)).collect();
            if args.iter().all(|a| !a.starts_with("~/")) {
                prop_assert_eq!(split_nul(&out.stdout), want);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn windows_exit_code_passes_through_when_pwsh_present() {
    if !pwsh_available() {
        return;
    }
    let s = remote_argv(Os::Windows, &RemoteCmd::new(["sh", "-c", "exit 7"])).unwrap();
    let b64 = s.rsplit(' ').next().unwrap();
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", b64])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
}

#[test]
fn path_prepend_runs_first_and_keeps_remote_path() {
    use buildwatch::config::HostCfg;
    use buildwatch::model::HostId;
    use buildwatch::transport::quote::host_remote_argv;
    let mut h = HostCfg::new(HostId::new("box").unwrap(), Os::Linux);
    h.path_prepend = vec!["/opt/it's here".into(), "~/bin".into()];
    let cmd = RemoteCmd::new(["sh", "-c", "printf %s \"$PATH\""]).with_cwd("/");
    let out = run_sh(&host_remote_argv(&h, &cmd).unwrap());
    assert!(out.status.success());
    let path = String::from_utf8(out.stdout).unwrap();
    let home = std::env::var("HOME").unwrap();
    let want = format!("/opt/it's here:{home}/bin:");
    assert!(path.starts_with(&want), "{path}");
    assert!(path.len() > want.len(), "remote PATH kept after the prefix");
}
