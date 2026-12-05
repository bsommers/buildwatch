//! WP6 acceptance (docs/PLAN.md section 13): every adapter's list parses its fixtures, actions
//! emit the exact expected argv through `FakeTransport`, and no destroy path exists.
//!
//! Fixtures in `tests/fixtures/vm/`: `lin-devvm/list-empty.txt`, `win-devvm/status-parallels-stopped.txt`,
//! `cvm/list.json` and `gha-vm-runners/status-api-404.txt` are real read-only captures (scrubbed);
//! the others follow the tools' documented output formats.

use buildwatch::config::HostCfg;
use buildwatch::model::{AdapterId, HostId, Os, Vm, VmCaps, VmState};
use buildwatch::transport::fake::FakeReply;
use buildwatch::transport::{FakeTransport, RemoteCmd, TransportError};
use buildwatch::vm::{self, VmAdapter, VmError, VmOp};

fn fixture(rel: &str) -> String {
    let p = format!("{}/tests/fixtures/vm/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn linux_host() -> HostCfg {
    let mut h = HostCfg::new(HostId::new("buildbox").unwrap(), Os::Linux);
    h.vm_adapters = AdapterId::ALL.to_vec();
    h.lin_devvm_dir = Some("~/src/lin-devvm".into());
    h.win_devvm_dir = Some("~/src/win-devvm/".into());
    h.gha_runners_dir = Some("~/src/gha-vm-runners".into());
    h
}

fn mac_host() -> HostCfg {
    let mut h = HostCfg::new(HostId::new("mac").unwrap(), Os::Macos);
    h.vm_adapters = AdapterId::ALL.to_vec();
    h.win_devvm_dir = Some("~/src/win-devvm".into());
    h
}

fn adapter(id: AdapterId) -> Box<dyn VmAdapter> {
    vm::registry().into_iter().find(|a| a.id() == id).unwrap()
}

fn argv(cmd: &RemoteCmd) -> Vec<&str> {
    cmd.argv.iter().map(String::as_str).collect()
}

/// Commands for macOS hosts are the same as elsewhere: adapters no longer set `PATH`; the
/// transport prepends the host's `path_prepend` (see `macos_commands_carry_no_path_env`).
fn mac(cmd: RemoteCmd) -> RemoteCmd {
    assert!(!cmd.env.contains_key("PATH"));
    cmd
}

const ALL_CAPS: VmCaps = VmCaps {
    start: true,
    stop: true,
    status: true,
};
const STATUS_ONLY: VmCaps = VmCaps {
    start: false,
    stop: false,
    status: true,
};

/// List through the fake with `reply` for exactly `cmd`, asserting that was the only call.
async fn list_with(
    id: AdapterId,
    h: &HostCfg,
    cmd: &RemoteCmd,
    reply: FakeReply,
) -> Result<Vec<Vm>, VmError> {
    let f = FakeTransport::new();
    f.on(&h.id, cmd, reply);
    let r = adapter(id).list(&f, h).await;
    let calls = f.calls();
    assert_eq!(calls.len(), 1, "{id}: one call");
    assert_eq!(&calls[0].cmd, cmd, "{id}: list command");
    r
}

fn summary(vms: &[Vm]) -> Vec<(&str, VmState)> {
    vms.iter().map(|v| (v.name.as_str(), v.state)).collect()
}

// ----- lin-devvm ---------------------------------------------------------------------------

#[tokio::test]
async fn lin_devvm_list_parses_fixtures() {
    let h = linux_host();
    let cmd = RemoteCmd::new(["~/src/lin-devvm/vm.sh", "list"]);
    let vms = list_with(
        AdapterId::LinDevvm,
        &h,
        &cmd,
        FakeReply::ok(fixture("lin-devvm/list.txt")),
    )
    .await
    .unwrap();
    assert_eq!(
        summary(&vms),
        [
            ("lin-ubuntu-dev", VmState::Running),
            ("lin-arch-ai", VmState::Stopped),
            ("lin-fedora-build", VmState::Paused),
            ("lin-debian-dev", VmState::Stopping),
        ]
    );
    assert!(
        vms.iter()
            .all(|v| v.adapter == AdapterId::LinDevvm && v.caps == ALL_CAPS)
    );

    let vms = list_with(
        AdapterId::LinDevvm,
        &h,
        &cmd,
        FakeReply::ok(fixture("lin-devvm/list-empty.txt")),
    )
    .await
    .unwrap();
    assert!(vms.is_empty());

    let e = list_with(
        AdapterId::LinDevvm,
        &h,
        &cmd,
        FakeReply::exit(1, "virsh: error"),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, VmError::Tool { code: Some(1), .. }), "{e:?}");
}

#[test]
fn lin_devvm_op_argv() {
    let h = linux_host();
    let a = adapter(AdapterId::LinDevvm);
    for op in [VmOp::Start, VmOp::Stop, VmOp::Status] {
        let c = a.op_cmd(&h, "lin-ubuntu-dev", op).unwrap();
        assert_eq!(
            c,
            RemoteCmd::new(["~/src/lin-devvm/vm.sh", op.as_str()])
                .with_env("VM_NAME", "lin-ubuntu-dev")
        );
    }
}

// ----- win-devvm ---------------------------------------------------------------------------

#[tokio::test]
async fn win_devvm_lists_one_vm_monitor_only() {
    let h = mac_host();
    let cmd = mac(RemoteCmd::new(["~/src/win-devvm/vm.sh", "status"]));
    let vms = list_with(
        AdapterId::WinDevvm,
        &h,
        &cmd,
        FakeReply::ok(fixture("win-devvm/status-parallels-stopped.txt")),
    )
    .await
    .unwrap();
    assert_eq!(summary(&vms), [("win-devvm", VmState::Stopped)]);
    assert_eq!(vms[0].caps, STATUS_ONLY);
    assert_eq!(vms[0].detail.as_deref(), Some("ssh: not reachable yet"));

    let mut lh = linux_host();
    lh.win_devvm_monitor_only = false;
    let cmd = RemoteCmd::new(["~/src/win-devvm/vm.sh", "status"]);
    let vms = list_with(
        AdapterId::WinDevvm,
        &lh,
        &cmd,
        FakeReply::ok(fixture("win-devvm/status-libvirt-running.txt")),
    )
    .await
    .unwrap();
    assert_eq!(summary(&vms), [("win-devvm", VmState::Running)]);
    assert_eq!(vms[0].caps, ALL_CAPS);
    assert_eq!(vms[0].detail.as_deref(), Some("tools: DONE"));
}

#[test]
fn win_devvm_op_argv_and_monitor_only() {
    let a = adapter(AdapterId::WinDevvm);
    let mut h = mac_host();
    assert_eq!(
        a.op_cmd(&h, "win-devvm", VmOp::Status).unwrap(),
        mac(RemoteCmd::new(["~/src/win-devvm/vm.sh", "status"]))
    );
    for op in [VmOp::Start, VmOp::Stop] {
        let e = a.op_cmd(&h, "win-devvm", op).unwrap_err();
        assert!(
            matches!(e, VmError::NotAllowed { op: o, .. } if o == op.as_str()),
            "{e:?}"
        );
    }
    assert!(matches!(
        a.op_cmd(&h, "other", VmOp::Status),
        Err(VmError::UnknownVm(_))
    ));

    h.win_devvm_monitor_only = false;
    assert_eq!(
        a.op_cmd(&h, "win-devvm", VmOp::Start).unwrap(),
        mac(RemoteCmd::new(["~/src/win-devvm/vm.sh", "start"]))
    );
}

// ----- tart --------------------------------------------------------------------------------

#[tokio::test]
async fn tart_list_parses_fixture_and_skips_oci_images() {
    let h = mac_host();
    let cmd = mac(RemoteCmd::new(["tart", "list", "--format", "json"]));
    let vms = list_with(
        AdapterId::Tart,
        &h,
        &cmd,
        FakeReply::ok(fixture("tart/list.json")),
    )
    .await
    .unwrap();
    assert_eq!(
        summary(&vms),
        [
            ("sequoia-base", VmState::Running),
            ("xcode-ci", VmState::Stopped)
        ]
    );
    assert!(vms.iter().all(|v| v.caps == ALL_CAPS));
}

#[test]
fn tart_op_argv() {
    let h = mac_host();
    let a = adapter(AdapterId::Tart);
    let start = a.op_cmd(&h, "xcode-ci", VmOp::Start).unwrap();
    assert_eq!(
        start,
        mac(RemoteCmd::new([
            "sh",
            "-c",
            vm::tart::TART_START_SCRIPT,
            "sh",
            "xcode-ci"
        ]))
    );
    // The name is passed as $1, never spliced into the script.
    assert!(!vm::tart::TART_START_SCRIPT.contains("xcode-ci"));
    assert!(vm::tart::TART_START_SCRIPT.contains("nohup"));
    assert!(vm::tart::TART_START_SCRIPT.contains("tart run --no-graphics \"$1\""));
    assert_eq!(
        a.op_cmd(&h, "xcode-ci", VmOp::Stop).unwrap(),
        mac(RemoteCmd::new(["tart", "stop", "xcode-ci"]))
    );
    assert_eq!(
        a.op_cmd(&h, "xcode-ci", VmOp::Status).unwrap(),
        mac(RemoteCmd::new([
            "tart", "get", "xcode-ci", "--format", "json"
        ]))
    );
    assert!(!a.supports(&linux_host()));
}

// ----- cvm ---------------------------------------------------------------------------------

#[tokio::test]
async fn cvm_list_parses_fixtures() {
    let mut h = linux_host();
    let cmd = RemoteCmd::new(["cvm", "list", "--json"]);
    let vms = list_with(
        AdapterId::Cvm,
        &h,
        &cmd,
        FakeReply::ok(fixture("cvm/list.json")),
    )
    .await
    .unwrap();
    assert_eq!(
        summary(&vms),
        [("kvmdev", VmState::Stopped), ("devbox", VmState::Running)]
    );
    assert!(vms.iter().all(|v| v.caps == ALL_CAPS));
    assert_eq!(vms[0].detail.as_deref(), Some("backend kvm"));
    assert!(
        vms.iter()
            .all(|v| !v.detail.as_deref().unwrap_or("").contains('/')),
        "no paths"
    );

    h.cvm_bin = Some("~/bin/cvm".into());
    let cmd = RemoteCmd::new(["~/bin/cvm", "list", "--json"]);
    let vms = list_with(
        AdapterId::Cvm,
        &h,
        &cmd,
        FakeReply::ok(fixture("cvm/list-sandbox.json")),
    )
    .await
    .unwrap();
    assert_eq!(summary(&vms), [("sandbox1", VmState::Unknown)]);
    assert_eq!(vms[0].caps, STATUS_ONLY);
    assert_eq!(vms[0].detail.as_deref(), Some("ready, backend docker"));
}

#[test]
fn cvm_op_argv() {
    let a = adapter(AdapterId::Cvm);
    let h = linux_host();
    for op in [VmOp::Start, VmOp::Stop, VmOp::Status] {
        assert_eq!(
            a.op_cmd(&h, "devbox", op).unwrap(),
            RemoteCmd::new(["cvm", op.as_str(), "devbox"])
        );
    }
    assert_eq!(
        a.op_cmd(&mac_host(), "devbox", VmOp::Stop).unwrap(),
        mac(RemoteCmd::new(["cvm", "stop", "devbox"]))
    );
}

// ----- gha-vm-runners ----------------------------------------------------------------------

#[tokio::test]
async fn gha_list_parses_fixtures() {
    let h = linux_host();
    let cmd = RemoteCmd::new(["~/src/gha-vm-runners/gha-vm-runners.sh", "status"]);
    let vms = list_with(
        AdapterId::GhaVmRunners,
        &h,
        &cmd,
        FakeReply::ok(fixture("gha-vm-runners/status-ok.txt")),
    )
    .await
    .unwrap();
    assert_eq!(summary(&vms), [("gha-runners", VmState::Running)]);
    assert_eq!(vms[0].caps, ALL_CAPS);
    assert_eq!(vms[0].detail.as_deref(), Some("2/3 runners online"));

    // The real script exits 1 after the VM line when the GitHub API call fails.
    let reply = FakeReply::Output {
        status: 1,
        stdout: fixture("gha-vm-runners/status-api-404.txt").into_bytes(),
        stderr: b"gh: Not Found (HTTP 404)\n".to_vec(),
    };
    let vms = list_with(AdapterId::GhaVmRunners, &h, &cmd, reply)
        .await
        .unwrap();
    assert_eq!(summary(&vms), [("gha-runners", VmState::Running)]);
    assert_eq!(vms[0].detail.as_deref(), Some("runner query failed"));

    let e = list_with(
        AdapterId::GhaVmRunners,
        &h,
        &cmd,
        FakeReply::exit(1, "libvirt down"),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, VmError::Tool { .. }), "{e:?}");
}

#[test]
fn gha_op_argv() {
    let a = adapter(AdapterId::GhaVmRunners);
    let h = linux_host();
    for op in [VmOp::Start, VmOp::Stop, VmOp::Status] {
        assert_eq!(
            a.op_cmd(&h, "gha-runners", op).unwrap(),
            RemoteCmd::new(["~/src/gha-vm-runners/gha-vm-runners.sh", op.as_str()])
        );
    }
    assert!(matches!(
        a.op_cmd(&h, "lin-x", VmOp::Status),
        Err(VmError::UnknownVm(_))
    ));
}

// ----- cross-adapter -----------------------------------------------------------------------

fn sample_vm(id: AdapterId) -> &'static str {
    match id {
        AdapterId::LinDevvm => "lin-ubuntu-dev",
        AdapterId::WinDevvm => "win-devvm",
        AdapterId::Tart => "xcode-ci",
        AdapterId::Cvm => "devbox",
        AdapterId::GhaVmRunners => "gha-runners",
    }
}

fn host_for(id: AdapterId) -> HostCfg {
    let mut h = if id == AdapterId::Tart {
        mac_host()
    } else {
        linux_host()
    };
    h.win_devvm_monitor_only = false;
    h
}

#[test]
fn no_destroy_path() {
    const FORBIDDEN: [&str; 9] = [
        "destroy",
        "delete",
        "rebuild",
        "reset",
        "rollback",
        "kill",
        "undefine",
        "rm",
        "unregister",
    ];
    for id in AdapterId::ALL {
        let a = adapter(id);
        let h = host_for(id);
        for op in [VmOp::Start, VmOp::Stop, VmOp::Status] {
            let c = a.op_cmd(&h, sample_vm(id), op).unwrap();
            for word in c
                .argv
                .iter()
                .flat_map(|s| s.split(|ch: char| !ch.is_ascii_alphanumeric()))
            {
                assert!(!FORBIDDEN.contains(&word), "{id} {op:?}: {:?}", argv(&c));
            }
        }
    }
}

#[test]
fn bad_names_and_unsupported_hosts_are_refused() {
    for id in AdapterId::ALL {
        let a = adapter(id);
        let h = host_for(id);
        for bad in ["-rf", "a b", "x;rm", "", "$(id)"] {
            assert!(
                matches!(
                    a.op_cmd(&h, bad, VmOp::Status),
                    Err(VmError::InvalidName(_))
                ),
                "{id} {bad:?}"
            );
        }
        let mut off = h.clone();
        off.vm_adapters.clear();
        assert!(!a.supports(&off));
        assert!(
            matches!(a.op_cmd(&off, sample_vm(id), VmOp::Status), Err(VmError::Unsupported(i)) if i == id)
        );
    }
    let mut win = HostCfg::new(HostId::new("winbox").unwrap(), Os::Windows);
    win.vm_adapters = AdapterId::ALL.to_vec();
    win.lin_devvm_dir = Some("C:/x".into());
    win.win_devvm_dir = Some("C:/x".into());
    win.gha_runners_dir = Some("C:/x".into());
    for a in vm::registry() {
        assert!(!a.supports(&win), "{}", a.id());
    }
}

#[tokio::test]
async fn unsupported_list_makes_no_call_and_transport_errors_propagate() {
    for id in AdapterId::ALL {
        let a = adapter(id);
        let f = FakeTransport::new();
        let mut off = host_for(id);
        off.vm_adapters.clear();
        assert!(matches!(
            a.list(&f, &off).await,
            Err(VmError::Unsupported(_))
        ));
        assert!(f.calls().is_empty(), "{id}");

        let h = host_for(id);
        f.set_default(FakeReply::ConnectFail("down".into()));
        let e = a.list(&f, &h).await.unwrap_err();
        assert!(
            matches!(e, VmError::Transport(ref t) if t.is_unreachable()),
            "{id}: {e:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn list_times_out() {
    let a = adapter(AdapterId::Cvm);
    let f = FakeTransport::new();
    f.set_default(FakeReply::Timeout);
    let e = a.list(&f, &linux_host()).await.unwrap_err();
    assert!(
        matches!(e, VmError::Transport(TransportError::Timeout(d)) if d == vm::VM_QUERY_TIMEOUT)
    );
}

#[tokio::test]
async fn status_act_runs_op_cmd_inline() {
    for id in AdapterId::ALL {
        let a = adapter(id);
        let h = host_for(id);
        let cmd = a.op_cmd(&h, sample_vm(id), VmOp::Status).unwrap();
        let f = FakeTransport::new();
        f.on(&h.id, &cmd, FakeReply::ok("running\n"));
        let r = a.act(&f, &h, sample_vm(id), VmOp::Status).await.unwrap();
        assert!(
            r.ok && r.message == "running" && r.job.is_none(),
            "{id}: {r:?}"
        );
        assert_eq!(f.calls().len(), 1);
        assert_eq!(f.calls()[0].cmd, cmd);
    }
}

#[test]
fn truncated_and_malformed_input_never_panics() {
    let inputs = [
        fixture("lin-devvm/list.txt"),
        fixture("win-devvm/status-libvirt-running.txt"),
        fixture("tart/list.json"),
        fixture("cvm/list.json"),
        fixture("gha-vm-runners/status-ok.txt"),
    ];
    for text in &inputs {
        for cut in 0..=text.len() {
            if !text.is_char_boundary(cut) {
                continue;
            }
            let t = &text[..cut];
            let _ = vm::lin_devvm::parse_list(t);
            let _ = vm::win_devvm::parse_status(t, "win-devvm", true);
            let _ = vm::tart::parse_list(t);
            let _ = vm::cvm::parse_list(t);
            let _ = vm::gha_runners::parse_status(t, true);
        }
    }
    assert!(vm::tart::parse_list("[{\"Name\": 3}]").is_err());
    assert!(vm::cvm::parse_list("{\"name\":\"x\"}").is_err());
    // Control characters never reach `detail`.
    let vm =
        vm::win_devvm::parse_status("running\n\u{1b}[31mtools: DONE\n", "win-devvm", true).unwrap();
    assert_eq!(vm.detail.as_deref(), Some("[31mtools: DONE"));
}

#[test]
fn macos_commands_carry_no_path_env() {
    // PATH is the transport's job (host.path_prepend), so adapters emit plain argv on macOS.
    let h = mac_host();
    for id in [AdapterId::WinDevvm, AdapterId::Tart, AdapterId::Cvm] {
        let mut h = h.clone();
        h.win_devvm_monitor_only = false;
        let c = adapter(id).op_cmd(&h, sample_vm(id), VmOp::Status).unwrap();
        assert!(c.env.is_empty(), "{id}: {:?}", c.env);
    }
}
