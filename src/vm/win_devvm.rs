//! win-devvm adapter (mac/Parallels, or Linux/libvirt): `<win_devvm_dir>/vm.sh status` lists the one VM
//! per checkout. Monitor-only (caps: status only) while `host.win_devvm_monitor_only` is true
//! (owner decision 6): `op_cmd` refuses start/stop with `VmError::NotAllowed`. Owned by WP6.
//!
//! `vm.sh status` prints the hypervisor state word (Parallels `prlctl` state, or `virsh
//! domstate`), then the guest tool state (`tools: DONE`, `ssh: not reachable yet`, ...). The VM
//! is `host.win_devvm_name` (the checkout's `VM_NAME`, default `win-devvm`). Never `kill`,
//! `destroy` or `rollback`.

use async_trait::async_trait;

use super::{
    VM_QUERY_TIMEOUT, VmAdapter, VmError, VmOp, check_name, clean_detail, script_path, state_word,
    tool_error,
};
use crate::config::HostCfg;
use crate::model::{AdapterId, Os, Vm, VmCaps, VmState};
use crate::transport::{RemoteCmd, Transport};

/// The default VM a win-devvm checkout manages (`VM_NAME` default in its `config.env`); a host
/// overrides it with `win_devvm_name`.
pub const WIN_DEVVM_NAME: &str = crate::config::DEFAULT_WIN_DEVVM_NAME;

#[derive(Debug, Clone, Copy, Default)]
pub struct WinDevvm;

/// Parse `vm.sh status` for the VM `name`. `None` if there is no state line.
pub fn parse_status(text: &str, name: &str, monitor_only: bool) -> Option<Vm> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let word = lines.next()?;
    let state = state_word(word);
    let rest: Vec<&str> = lines.collect();
    let mut detail = Vec::new();
    if state == VmState::Unknown {
        detail.push(word);
    }
    detail.extend(rest);
    Some(Vm {
        adapter: AdapterId::WinDevvm,
        name: name.to_string(),
        state,
        caps: VmCaps {
            start: !monitor_only,
            stop: !monitor_only,
            status: true,
        },
        detail: (!detail.is_empty()).then(|| clean_detail(&detail.join("; "))),
    })
}

impl WinDevvm {
    fn dir<'a>(&self, host: &'a HostCfg) -> Result<&'a str, VmError> {
        match host.win_devvm_dir.as_deref() {
            Some(d) if self.supports(host) => Ok(d),
            _ => Err(VmError::Unsupported(self.id())),
        }
    }

    fn cmd(&self, dir: &str, op: VmOp) -> RemoteCmd {
        RemoteCmd::new([script_path(dir, "vm.sh"), op.as_str().to_string()])
    }
}

#[async_trait]
impl VmAdapter for WinDevvm {
    fn id(&self) -> AdapterId {
        AdapterId::WinDevvm
    }

    fn supports(&self, host: &HostCfg) -> bool {
        matches!(host.os, Os::Macos | Os::Linux)
            && host.vm_adapters.contains(&self.id())
            && host.win_devvm_dir.as_deref().is_some_and(|d| !d.is_empty())
    }

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError> {
        let dir = self.dir(host)?;
        let out = t
            .exec(host, &self.cmd(dir, VmOp::Status), VM_QUERY_TIMEOUT)
            .await?;
        if !out.success() {
            return Err(tool_error(self.id(), &out));
        }
        match parse_status(
            &out.stdout_lossy(),
            &host.win_devvm_name,
            host.win_devvm_monitor_only,
        ) {
            Some(vm) => Ok(vec![vm]),
            None => Err(VmError::Parse {
                adapter: self.id(),
                message: "vm.sh status printed no state".into(),
            }),
        }
    }

    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError> {
        let dir = self.dir(host)?;
        check_name(vm)?;
        if vm != host.win_devvm_name {
            return Err(VmError::UnknownVm(vm.to_string()));
        }
        if op != VmOp::Status && host.win_devvm_monitor_only {
            return Err(VmError::NotAllowed {
                vm: vm.to_string(),
                op: op.as_str(),
                why: "win-devvm is monitor-only until a headless start is confirmed \
                      (win_devvm_monitor_only)"
                    .into(),
            });
        }
        Ok(self.cmd(dir, op))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_status_is_none() {
        assert!(parse_status("\n\n", WIN_DEVVM_NAME, true).is_none());
        let vm = parse_status("crashed\n", "win-other", false).unwrap();
        assert_eq!(vm.name, "win-other");
        assert_eq!(vm.state, VmState::Unknown);
        assert_eq!(vm.detail.as_deref(), Some("crashed"));
        assert!(vm.caps.start);
    }

    #[test]
    fn configured_name_is_the_only_vm() {
        let mut h = HostCfg::new(crate::model::HostId::new("m").unwrap(), Os::Macos);
        h.vm_adapters = vec![AdapterId::WinDevvm];
        h.win_devvm_dir = Some("~/w".into());
        h.win_devvm_name = "win-arm".into();
        assert!(WinDevvm.op_cmd(&h, "win-arm", VmOp::Status).is_ok());
        assert!(matches!(
            WinDevvm.op_cmd(&h, WIN_DEVVM_NAME, VmOp::Status),
            Err(VmError::UnknownVm(_))
        ));
        assert!(matches!(
            WinDevvm.op_cmd(&h, "$(id)", VmOp::Status),
            Err(VmError::InvalidName(_))
        ));
    }
}
