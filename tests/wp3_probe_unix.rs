//! WP3 acceptance: every Unix section parses on the recorded Linux and macOS fixtures, and
//! truncated input gives a section error, never a panic (docs/PLAN.md section 13).

use std::path::{Path, PathBuf};

use buildwatch::config::HostCfg;
use buildwatch::model::{BuildKind, HostId, Os, Timestamp};
use buildwatch::probe::types::{ParseError, section};
use buildwatch::probe::{self, parse_unix};
use buildwatch::transport::FakeTransport;
use buildwatch::transport::fake::FakeReply;

const ORDER: [&str; 7] = [
    section::METRICS,
    section::PROCS,
    section::LOCKS,
    section::TMUX_SESSIONS,
    section::TMUX_PANES,
    section::CLAUDE_FILES,
    section::CLAUDE_PROCS,
];

fn fixtures(os: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(os)
}

fn read(os: &str, sec: &str, tag: &str) -> String {
    let p = fixtures(os).join(sec).join(format!("{tag}.txt"));
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The whole probe output of one capture, sections in script order.
fn full_output(os: &str, tag: &str) -> String {
    ORDER.iter().map(|s| read(os, s, tag)).collect()
}

/// Body of a fixture file (header line removed).
fn body(text: &str) -> &str {
    text.split_once('\n').map(|(_, b)| b).unwrap_or("")
}

/// The parsers WP3 owns, by section name; tmux belongs to WP5.
type Parser = fn(&str) -> Result<(), ParseError>;

fn own_parser(os: &str, sec: &str) -> Option<Parser> {
    Some(match (os, sec) {
        ("linux", section::METRICS) => |b| parse_unix::parse_metrics_linux(b).map(drop),
        ("macos", section::METRICS) => |b| parse_unix::parse_metrics_macos(b).map(drop),
        (_, section::PROCS) => |b| parse_unix::parse_procs(b).map(drop),
        (_, section::LOCKS) => |b| parse_unix::parse_locks(b).map(drop),
        (_, section::CLAUDE_FILES) => |b| parse_unix::parse_claude_files(b).map(drop),
        (_, section::CLAUDE_PROCS) => |b| parse_unix::parse_claude_procs(b).map(drop),
        _ => return None,
    })
}

#[test]
fn every_fixture_file_parses() {
    let mut n = 0;
    for os in ["linux", "macos"] {
        for dir in std::fs::read_dir(fixtures(os)).unwrap() {
            let dir = dir.unwrap().path();
            let sec = dir.file_name().unwrap().to_str().unwrap().to_string();
            for f in std::fs::read_dir(&dir).unwrap() {
                let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
                let raw = probe::split_sections(&text);
                assert_eq!(raw.len(), 1, "{os}/{sec}");
                assert_eq!(raw[0].name, sec);
                if let Some(p) = own_parser(os, &sec) {
                    p(&raw[0].body).unwrap_or_else(|e| panic!("{os}/{sec}: {e}"));
                    n += 1;
                }
            }
        }
    }
    assert!(n >= 10, "only {n} fixtures parsed");
}

#[test]
fn linux_buildbox_values() {
    let m = parse_unix::parse_metrics_linux(body(&read("linux", "metrics", "buildbox"))).unwrap();
    assert_eq!(m.cpus, 24);
    assert_eq!(m.mem_total, 65_173_384 * 1024);
    assert_eq!(m.mem_avail, 56_516_196 * 1024);
    assert!((m.load[0] - 5.36).abs() < 1e-3);
    let mounts: Vec<&str> = m.disks.iter().map(|d| d.mount.as_str()).collect();
    assert_eq!(mounts, ["/", "/boot"]);

    let procs = parse_unix::parse_procs(body(&read("linux", "procs", "buildbox"))).unwrap();
    assert_eq!(procs.len(), 743);
    // Rows for processes that exited between the two `ps` calls (the probe's own pipeline)
    // have no start time.
    assert!(
        procs.iter().all(|p| p.start.is_some()),
        "every row has a start"
    );
    let flock = procs.iter().find(|p| p.pid == 975128).unwrap();
    assert_eq!(flock.ppid, 973243);
    assert_eq!(flock.args, "flock /home/user/verify.lock scripts/verify.sh");
    assert!(flock.cwd.is_some());
    assert_eq!(flock.start.as_deref(), Some("Fri Dec  4 21:38:19 2026"));

    let locks = parse_unix::parse_locks(body(&read("linux", "locks", "buildbox"))).unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(
        (locks[0].pid, locks[0].path.as_str()),
        (975128, "~/verify.lock")
    );

    let builds = probe::classify_builds(&procs, &locks);
    let got: Vec<(u32, BuildKind)> = builds.iter().map(|b| (b.pid, b.kind)).collect();
    assert_eq!(
        got,
        vec![
            (975128, BuildKind::Flock),
            (1171683, BuildKind::Verify),
            (1172030, BuildKind::Cargo),
        ]
    );
    assert_eq!(builds[0].lock.as_deref(), Some("~/verify.lock"));
    assert!(builds.iter().all(|b| b.summary.chars().count() <= 200));
}

#[test]
fn linux_claude_sections() {
    let files =
        parse_unix::parse_claude_files(body(&read("linux", "claude_files", "desktop"))).unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .all(|f| f.json.contains(&format!("\"pid\":{}", f.pid)))
    );
    let procs =
        parse_unix::parse_claude_procs(body(&read("linux", "claude_procs", "desktop"))).unwrap();
    assert_eq!(procs.len(), 19);
    assert!(
        procs
            .iter()
            .any(|p| p.cwd.is_none() || p.last_activity.is_none())
    );
    assert!(procs.iter().any(|p| p.last_activity.is_some()));
}

#[test]
fn ticks_lines_fill_start_ticks() {
    let body = "  42     1    42     10 Thu Dec  4 10:00:00 2026 claude\n\
                  43     1    43     10 Thu Dec  4 10:00:00 2026 bash\n\
                  44     1    44     10 Thu Dec  4 10:00:00 2026 cargo build\n\
                @ticks 42 21126128\n@ticks 43 12x\n@ticks 99 5\n@cwd 42 /w\n@end\n";
    let procs = parse_unix::parse_procs(body).unwrap();
    let by = |pid: u32| procs.iter().find(|p| p.pid == pid).unwrap();
    assert_eq!(by(42).start_ticks.as_deref(), Some("21126128"));
    assert_eq!(by(42).cwd.as_deref(), Some("/w"));
    assert_eq!(by(43).start_ticks, None, "non-digits ignored");
    assert_eq!(by(44).start_ticks, None);
    assert_eq!(procs.len(), 3, "@ticks for an unlisted pid adds no row");
}

#[test]
fn macos_session_files_match_local_lstart() {
    // Recorded mac: procStart is lstart in UTC, ps lstart is local (UTC-5 at capture time).
    let procs = parse_unix::parse_procs(body(&read("macos", "procs", "mac"))).unwrap();
    let files =
        parse_unix::parse_claude_files(body(&read("macos", "claude_files", "mac"))).unwrap();
    let s = buildwatch::sessions::claude::sessions_from_probe(&files, &[], &procs, &[]);
    assert_eq!(s.len(), files.len(), "every live session file is kept");
    let row = procs.iter().find(|p| p.pid == s[0].pid).unwrap();
    assert_eq!(
        s[0].proc_start, row.start,
        "kill re-checks the local lstart"
    );
}

#[test]
fn macos_values() {
    let m = parse_unix::parse_metrics_macos(body(&read("macos", "metrics", "mac"))).unwrap();
    assert_eq!(m.cpus, 12);
    assert_eq!(m.mem_total, 51_539_607_552);
    assert!(m.mem_avail > 0 && m.mem_avail < m.mem_total);
    let mounts: Vec<&str> = m.disks.iter().map(|d| d.mount.as_str()).collect();
    assert_eq!(mounts, ["/", "/Volumes/ext1", "/Volumes/ext2"]);

    let procs = parse_unix::parse_procs(body(&read("macos", "procs", "mac"))).unwrap();
    assert_eq!(procs.len(), 944);
    // `etime` (`dd-hh:mm:ss`) is converted to seconds.
    assert!(procs.iter().any(|p| p.elapsed_s > 86_400));
    assert!(
        procs.iter().all(|p| p.start.is_some()),
        "every row has a start"
    );
    // lstart is kept verbatim, including the double space before a one-digit day.
    assert!(
        procs
            .iter()
            .any(|p| p.start.as_deref().unwrap().contains("  "))
    );
    assert!(procs.iter().filter(|p| p.cwd.is_some()).count() >= 5);

    let files =
        parse_unix::parse_claude_files(body(&read("macos", "claude_files", "mac"))).unwrap();
    assert_eq!(files.len(), 9);
    let cp = parse_unix::parse_claude_procs(body(&read("macos", "claude_procs", "mac"))).unwrap();
    assert_eq!(cp.len(), 12);
}

#[test]
fn parse_parts_on_full_outputs() {
    for (os, dir, tag) in [
        (Os::Linux, "linux", "buildbox"),
        (Os::Macos, "macos", "mac"),
    ] {
        let p = probe::parse_parts(os, &full_output(dir, tag));
        p.metrics.as_ref().unwrap();
        assert!(!p.procs.as_ref().unwrap().is_empty());
        p.locks.as_ref().unwrap();
        p.claude_files.as_ref().unwrap();
        p.claude_procs.as_ref().unwrap();
        // tmux_* go through WP5's parsers; they must not take the probe down either way.
        let r = probe::assemble(p, Timestamp::from_secs(1));
        assert!(r.metrics.value.is_some(), "{dir}");
        assert!(r.builds.value.is_some(), "{dir}");
        assert!(!r.procs.is_empty());
        for s in ["metrics", "procs", "locks", "claude_files", "claude_procs"] {
            assert!(
                !r.errors.contains_key(s),
                "{dir}: {s}: {:?}",
                r.errors.get(s)
            );
        }
    }
}

#[test]
fn metrics_dispatch_follows_script_os_line() {
    // A host configured as Linux that is really a Mac still parses.
    let p = probe::parse_parts(Os::Linux, &read("macos", "metrics", "mac"));
    assert_eq!(p.metrics.unwrap().cpus, 12);
}

#[test]
fn missing_sections_are_errors_not_panics() {
    let p = probe::parse_parts(Os::Linux, "");
    assert!(p.metrics.is_err() && p.procs.is_err() && p.locks.is_err());
    assert!(p.claude_files.is_err() && p.claude_procs.is_err());
    let r = probe::assemble(p, Timestamp::from_secs(1));
    assert!(r.metrics.error.is_some() && r.builds.error.is_some() && r.claude.error.is_some());
    assert!(r.errors.contains_key("metrics"));
}

/// Cut points: a spread over the text plus every line boundary near each `@end`.
fn cut_points(text: &str) -> Vec<usize> {
    let mut v: Vec<usize> = (0..text.len()).step_by((text.len() / 300).max(1)).collect();
    for (i, _) in text.match_indices("@end") {
        v.extend(i.saturating_sub(3)..(i + 5).min(text.len()));
    }
    v.retain(|&i| text.is_char_boundary(i));
    v
}

#[test]
fn truncated_bodies_are_section_errors() {
    for (os, tag) in [
        ("linux", "buildbox"),
        ("macos", "mac"),
        ("linux", "desktop"),
    ] {
        for sec in ORDER {
            let Some(parse) = own_parser(os, sec) else {
                continue;
            };
            let Ok(text) =
                std::fs::read_to_string(fixtures(os).join(sec).join(format!("{tag}.txt")))
            else {
                continue;
            };
            let b = body(&text);
            let end = b.rfind("@end").unwrap();
            for cut in cut_points(b) {
                let r = parse(&b[..cut]);
                if cut < end + 4 {
                    assert!(r.is_err(), "{os}/{sec} cut at {cut} parsed");
                }
            }
        }
    }
}

#[test]
fn truncated_output_fails_only_the_cut_section() {
    for (os, dir, tag) in [
        (Os::Linux, "linux", "buildbox"),
        (Os::Macos, "macos", "mac"),
    ] {
        let full = full_output(dir, tag);
        // Byte range of each section's text, header through `@end`.
        let mut ranges = Vec::new();
        let mut at = 0;
        for s in ORDER {
            let t = read(dir, s, tag);
            let end_at = at + t.rfind("@end").unwrap() + 4;
            ranges.push((s, at, end_at));
            at += t.len();
        }
        for cut in cut_points(&full) {
            let p = probe::parse_parts(os, &full[..cut]);
            let results = [
                (section::METRICS, p.metrics.is_ok()),
                (section::PROCS, p.procs.is_ok()),
                (section::LOCKS, p.locks.is_ok()),
                (section::CLAUDE_FILES, p.claude_files.is_ok()),
                (section::CLAUDE_PROCS, p.claude_procs.is_ok()),
            ];
            for (name, ok) in results {
                let &(_, _, end) = ranges.iter().find(|r| r.0 == name).unwrap();
                assert_eq!(ok, cut >= end, "{dir} {name} cut at {cut}");
            }
            // Assembly never panics either.
            let _ = probe::assemble(p, Timestamp::from_secs(1));
        }
    }
}

#[test]
fn garbage_does_not_panic() {
    let junk = [
        "@@bw section=procs v=1\n\u{0}\u{1}\u{7f} 1 2\n@end\n",
        "@@bw section=procs v=1\n99999999999 1 1 1 x\n@end\n",
        "@@bw section=metrics v=1\nos: Darwin\nloadavg: { nan inf -1 }\nncpu: 0\n@end\n",
        "@@bw section=metrics v=1\nloadavg:\nncpu:\nMemTotal: x kB\nFilesystem\n%\n 1 2 3 4%\n@end\n",
        "@@bw section=claude_files v=1\n1\t\n\t{}\n-5\t{}\n@end\n",
        "@@bw section=claude_procs v=1\n\t\t\n1\n2\t\t\n@end\n",
        "@@bw section=locks v=1\n\t\nx\ty\n@end\n",
    ];
    for j in junk {
        for os in [Os::Linux, Os::Macos] {
            let p = probe::parse_parts(os, j);
            let _ = probe::assemble(p, Timestamp::from_secs(1));
        }
    }
}

#[test]
fn script_is_static_and_read_only() {
    let s = probe::UNIX_SCRIPT;
    for marker in ORDER {
        assert!(
            s.contains(&format!("echo '@@bw section={marker} v=1'")),
            "{marker}"
        );
    }
    // tmux formats match WP5's constants (tabs are carried as `|BWT|`, see the script).
    for f in [
        buildwatch::sessions::tmux::LIST_SESSIONS_FORMAT,
        buildwatch::sessions::tmux::LIST_PANES_FORMAT,
    ] {
        assert!(s.contains(&f.replace('\t', "|BWT|")), "{f}");
    }
    for bad in [
        " rm ", "kill ", "mkdir", "touch ", "> /", ">>", "tee ", "chmod", "curl", "wget",
    ] {
        assert!(!s.contains(bad), "script contains {bad:?}");
    }
    assert!(
        !s.lines()
            .any(|l| !l.trim_start().starts_with('#') && l.contains(".key")),
        "never names key files"
    );
}

#[cfg(unix)]
#[test]
fn script_runs_locally_and_parses() {
    let tmp = tempfile::tempdir().unwrap();
    let lock = tmp.path().join("verify.lock");
    std::fs::write(&lock, b"").unwrap();
    let mut child = std::process::Command::new("sh")
        .args(["-s", "--", lock.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(probe::UNIX_SCRIPT.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let os = if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    };
    let p = probe::parse_parts(os, &text);
    let m = p.metrics.unwrap();
    assert!(m.cpus > 0 && m.mem_total > 0);
    let procs = p.procs.unwrap();
    assert!(!procs.is_empty());
    if os == Os::Linux {
        // Every `@ticks` line must be digits and land on a listed row.
        let n = text.lines().filter(|l| l.starts_with("@ticks ")).count();
        let got = procs.iter().filter(|r| r.start_ticks.is_some()).count();
        assert!(got <= n);
        assert!(
            procs
                .iter()
                .filter_map(|r| r.start_ticks.as_deref())
                .all(|t| t.bytes().all(|b| b.is_ascii_digit()))
        );
    } else {
        assert!(procs.iter().all(|r| r.start_ticks.is_none()));
    }
    p.locks.unwrap();
    p.claude_files.unwrap();
    p.claude_procs.unwrap();
}

#[tokio::test]
async fn run_and_record_through_fake_transport() {
    let id = HostId::new("buildbox").unwrap();
    let host = HostCfg::new(id.clone(), Os::Linux);
    let t = FakeTransport::new();
    let out = full_output("linux", "buildbox");
    t.on(&id, &probe::probe_cmd(&host), FakeReply::ok(out.clone()));
    let r = probe::run(
        &t,
        &host,
        std::time::Duration::from_secs(5),
        Timestamp::from_secs(9),
    )
    .await
    .unwrap();
    assert_eq!(r.metrics.observed_at, Some(Timestamp::from_secs(9)));
    assert!(!r.errors.contains_key("probe"));
    let calls = t.calls();
    assert_eq!(
        calls[0].stdin.as_deref(),
        Some(probe::UNIX_SCRIPT.as_bytes())
    );
    assert_eq!(calls[0].cmd.argv[..3], ["sh", "-s", "--"]);

    let dir = tempfile::tempdir().unwrap();
    let files = probe::record(&t, &host, dir.path(), std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(files.len(), 7);
    let rec = std::fs::read_to_string(dir.path().join("procs/1.txt")).unwrap();
    assert!(rec.starts_with("@@bw section=procs v=1\n"));
    assert!(!rec.contains("buildbox"));

    // A failing script is reported, not fatal.
    let t2 = FakeTransport::new();
    t2.set_default(FakeReply::exit(127, "sh: not found"));
    let r = probe::run(
        &t2,
        &host,
        std::time::Duration::from_secs(5),
        Timestamp::from_secs(1),
    )
    .await
    .unwrap();
    assert!(r.errors["probe"].contains("127"));
    assert!(r.metrics.error.is_some());
}
