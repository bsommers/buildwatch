//! WP4 acceptance: Windows metrics, procs and Claude sections parse; truncated input is a
//! section error; `probe/windows.ps1` runs under `pwsh -NoProfile` when pwsh is installed
//! (docs/PLAN.md section 13).

use std::path::{Path, PathBuf};

use buildwatch::model::{BuildKind, Os, Timestamp};
use buildwatch::probe::types::section;
use buildwatch::probe::{self, parse_windows};

const ORDER: [&str; 3] = [section::METRICS, section::PROCS, section::CLAUDE_FILES];

fn fixture(sec: &str, tag: &str) -> String {
    let p: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/windows")
        .join(sec)
        .join(format!("{tag}.txt"));
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn body(text: &str) -> &str {
    text.split_once('\n').map(|(_, b)| b).unwrap_or("")
}

fn full_output() -> String {
    ORDER.iter().map(|s| fixture(s, "winarm")).collect()
}

#[test]
fn metrics_fixture() {
    let m = parse_windows::parse_metrics(body(&fixture("metrics", "winarm"))).unwrap();
    assert_eq!(m.cpus, 8);
    assert!((m.load[0] - 2.96).abs() < 1e-3, "{:?}", m.load);
    assert_eq!(m.mem_total, 16_496_348 * 1024);
    assert_eq!(m.mem_avail, 7_342_210 * 1024);
    let mounts: Vec<&str> = m.disks.iter().map(|d| d.mount.as_str()).collect();
    assert_eq!(mounts, ["C:", "D:"]);
}

#[test]
fn script_reported_error_is_a_section_error() {
    let e = parse_windows::parse_metrics(body(&fixture("metrics", "pwsh-no-cim"))).unwrap_err();
    assert_eq!(e.section, "metrics");
    assert!(e.message.contains("Get-CimInstance"));
}

#[test]
fn procs_fixture_and_builds() {
    let procs = parse_windows::parse_procs(body(&fixture("procs", "winarm"))).unwrap();
    assert_eq!(procs.len(), 13);
    assert!(procs.iter().all(|p| p.pgid == p.pid && p.cwd.is_none()));
    let claude = procs.iter().find(|p| p.pid == 7010).unwrap();
    assert_eq!(claude.start.as_deref(), Some("2026-12-04T08:00:00.000Z"));
    assert_eq!(procs.iter().find(|p| p.pid == 0).unwrap().start, None);

    let b = probe::classify_builds(&procs, &[]);
    let got: Vec<(u32, BuildKind)> = b.iter().map(|b| (b.pid, b.kind)).collect();
    assert_eq!(
        got,
        vec![(6188, BuildKind::Verify), (6240, BuildKind::Cargo)]
    );
}

#[test]
fn claude_files_fixture() {
    let f = parse_windows::parse_claude_files(body(&fixture("claude_files", "winarm"))).unwrap();
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].pid, 7010);
    assert!(f[0].json.starts_with('{') && f[0].json.ends_with('}'));
}

#[test]
fn parse_parts_windows_sections() {
    let p = probe::parse_parts(Os::Windows, &full_output());
    assert_eq!(p.metrics.as_ref().unwrap().cpus, 8);
    assert_eq!(p.procs.as_ref().unwrap().len(), 13);
    assert_eq!(p.claude_files.as_ref().unwrap().len(), 1);
    // Sections Windows never emits are empty, not errors.
    assert!(p.locks.as_ref().unwrap().is_empty());
    assert!(p.tmux_sessions.as_ref().unwrap().is_empty());
    assert!(p.tmux_panes.as_ref().unwrap().is_empty());
    assert!(p.claude_procs.as_ref().unwrap().is_empty());
    let r = probe::assemble(p, Timestamp::from_secs(1));
    assert!(r.metrics.value.is_some() && r.builds.value.is_some());
    for s in ORDER {
        assert!(!r.errors.contains_key(s), "{s}");
    }
}

#[test]
fn crlf_and_console_escapes_are_tolerated() {
    let noisy: String = full_output()
        .lines()
        .map(|l| format!("\x1b[?1h\x1b[?1l{l}\r\n"))
        .collect();
    let p = probe::parse_parts(Os::Windows, &noisy);
    p.metrics.unwrap();
    p.procs.unwrap();
    p.claude_files.unwrap();
}

#[test]
fn truncated_output_is_a_section_error() {
    let full = full_output();
    let mut ends = Vec::new();
    let mut at = 0;
    for s in ORDER {
        let t = fixture(s, "winarm");
        ends.push(at + t.rfind("@end").unwrap() + 4);
        at += t.len();
    }
    for cut in (0..=full.len()).filter(|i| full.is_char_boundary(*i)) {
        let p = probe::parse_parts(Os::Windows, &full[..cut]);
        assert_eq!(p.metrics.is_ok(), cut >= ends[0], "metrics cut {cut}");
        assert_eq!(p.procs.is_ok(), cut >= ends[1], "procs cut {cut}");
        assert_eq!(p.claude_files.is_ok(), cut >= ends[2], "claude cut {cut}");
        let _ = probe::assemble(p, Timestamp::from_secs(1));
    }
    // The parsers themselves, without parse_parts' panic guard.
    for (sec, f) in [
        (
            "metrics",
            (|b| parse_windows::parse_metrics(b).map(drop)) as fn(&str) -> _,
        ),
        ("procs", |b| parse_windows::parse_procs(b).map(drop)),
        ("claude_files", |b| {
            parse_windows::parse_claude_files(b).map(drop)
        }),
    ] {
        let t = fixture(sec, "winarm");
        let b = body(&t);
        let end = b.rfind("@end").unwrap();
        for cut in (0..end).filter(|i| b.is_char_boundary(*i)) {
            assert!(f(&b[..cut]).is_err(), "{sec} cut {cut}");
        }
    }
}

#[test]
fn script_shape() {
    let s = probe::WINDOWS_SCRIPT;
    for sec in ORDER {
        assert!(s.contains(&format!("'@@bw section={sec} v=1'")), "{sec}");
    }
    assert_eq!(s.matches("'@end'").count(), ORDER.len());
    for bad in [
        "Remove-Item",
        "Set-Content",
        "Out-File",
        "Stop-Process",
        "Invoke-WebRequest",
    ] {
        assert!(!s.contains(bad), "{bad}");
    }
    assert!(
        !s.lines()
            .any(|l| !l.trim_start().starts_with('#') && l.contains(".key"))
    );
}

/// Runs the real script under `pwsh -NoProfile -Command -` when pwsh is on PATH (on non-Windows
/// hosts the CIM sections report `@error`, which must still parse as section errors).
#[test]
fn script_runs_under_pwsh_if_available() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("pwsh")
        .args(["-NoProfile", "-Command", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("pwsh not found; skipping");
        return;
    };
    child
        .stdin
        .take()
        .unwrap()
        .write_all(probe::WINDOWS_SCRIPT.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "pwsh exit {:?}", out.status);
    let text = String::from_utf8_lossy(&out.stdout);
    let names: Vec<String> = probe::split_sections(&text)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ORDER);
    let p = probe::parse_parts(Os::Windows, &text);
    // claude_files works everywhere; CIM-backed sections only on Windows.
    p.claude_files.unwrap();
    if cfg!(windows) {
        p.metrics.unwrap();
        p.procs.unwrap();
    } else {
        assert!(p.metrics.unwrap_err().message.contains("CimInstance"));
    }
}
