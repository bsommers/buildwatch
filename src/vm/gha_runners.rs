//! gha-vm-runners adapter (Linux): `<gha_runners_dir>/gha-vm-runners.sh status|start|stop`;
//! never `destroy`/`rebuild` in v1. Owned by WP6.
//!
//! `status` prints `VM <name>: <virsh domstate>` (or `VM <name>: not defined`), then one line
//! per registered runner, `<owner/repo>: <runner> <online|offline> [labels]`, from the GitHub
//! API. A failing API call makes the script exit non-zero after the VM line; the VM is still
//! listed, with the failure noted in `detail`. The script manages one VM,
//! `host.gha_runners_vm_name` (default `gha-runners`).

use async_trait::async_trait;

use super::{
    VM_QUERY_TIMEOUT, VmAdapter, VmError, VmOp, check_name, clean_detail, full_caps, script_path,
    state_word, status_caps, tool_error,
};
use crate::config::HostCfg;
use crate::model::{AdapterId, Os, Vm, VmState};
use crate::transport::{RemoteCmd, Transport};

/// The default VM gha-vm-runners.sh manages (its `VM=` setting); a host overrides it with
/// `gha_runners_vm_name`.
pub const GHA_VM_NAME: &str = crate::config::DEFAULT_GHA_RUNNERS_VM_NAME;

const SCRIPT: &str = "gha-vm-runners.sh";

#[derive(Debug, Clone, Copy, Default)]
pub struct GhaVmRunners;

/// Parse `gha-vm-runners.sh status` output. `exit_ok` is false when the script exited non-zero
/// (usually a failed GitHub API call). `None` if there is no `VM <name>: <state>` line.
pub fn parse_status(text: &str, exit_ok: bool) -> Option<Vm> {
    let mut vm: Option<(String, String)> = None;
    let (mut online, mut total) = (0usize, 0usize);
    for line in text.lines().map(str::trim) {
        if vm.is_none() {
            if let Some(rest) = line.strip_prefix("VM ")
                && let Some((name, state)) = rest.split_once(':')
            {
                vm = Some((name.trim().to_string(), state.trim().to_string()));
            }
            continue;
        }
        // `<owner/repo>: <runner> <status> [labels]`
        let Some((repo, rest)) = line.split_once(": ") else {
            continue;
        };
        if !repo.contains('/') || repo.contains(' ') {
            continue;
        }
        let mut cols = rest.split_whitespace();
        let (Some(_runner), Some(status)) = (cols.next(), cols.next()) else {
            continue;
        };
        total += 1;
        if status == "online" {
            online += 1;
        }
    }
    let (name, word) = vm?;
    let defined = word != "not defined";
    let state = if defined {
        state_word(&word)
    } else {
        VmState::Unknown
    };
    let mut detail = Vec::new();
    if state == VmState::Unknown {
        detail.push(word.clone());
    }
    if total > 0 {
        detail.push(format!("{online}/{total} runners online"));
    }
    if !exit_ok {
        detail.push("runner query failed".to_string());
    }
    Some(Vm {
        adapter: AdapterId::GhaVmRunners,
        caps: if defined {
            full_caps(&name)
        } else {
            status_caps(&name)
        },
        name,
        state,
        detail: (!detail.is_empty()).then(|| clean_detail(&detail.join("; "))),
    })
}

impl GhaVmRunners {
    fn dir<'a>(&self, host: &'a HostCfg) -> Result<&'a str, VmError> {
        match host.gha_runners_dir.as_deref() {
            Some(d) if self.supports(host) => Ok(d),
            _ => Err(VmError::Unsupported(self.id())),
        }
    }
}

#[async_trait]
impl VmAdapter for GhaVmRunners {
    fn id(&self) -> AdapterId {
        AdapterId::GhaVmRunners
    }

    fn supports(&self, host: &HostCfg) -> bool {
        host.os == Os::Linux
            && host.vm_adapters.contains(&self.id())
            && host
                .gha_runners_dir
                .as_deref()
                .is_some_and(|d| !d.is_empty())
    }

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError> {
        let dir = self.dir(host)?;
        let cmd = RemoteCmd::new([script_path(dir, SCRIPT), "status".to_string()]);
        let out = t.exec(host, &cmd, VM_QUERY_TIMEOUT).await?;
        match parse_status(&out.stdout_lossy(), out.success()) {
            Some(vm) => Ok(vec![vm]),
            None if !out.success() => Err(tool_error(self.id(), &out)),
            None => Err(VmError::Parse {
                adapter: self.id(),
                message: "status printed no `VM <name>: <state>` line".into(),
            }),
        }
    }

    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError> {
        let dir = self.dir(host)?;
        check_name(vm)?;
        if vm != host.gha_runners_vm_name {
            return Err(VmError::UnknownVm(vm.to_string()));
        }
        Ok(RemoteCmd::new([
            script_path(dir, SCRIPT),
            op.as_str().to_string(),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_defined_is_status_only() {
        let vm = parse_status("VM gha-runners: not defined\n", true).unwrap();
        assert_eq!(vm.state, VmState::Unknown);
        assert!(vm.caps.status && !vm.caps.start);
        assert!(parse_status("garbage\n", false).is_none());
    }

    #[test]
    fn configured_name_is_the_only_vm() {
        let mut h = HostCfg::new(crate::model::HostId::new("b").unwrap(), Os::Linux);
        h.vm_adapters = vec![AdapterId::GhaVmRunners];
        h.gha_runners_dir = Some("~/g".into());
        h.gha_runners_vm_name = "ci-vm".into();
        assert!(GhaVmRunners.op_cmd(&h, "ci-vm", VmOp::Stop).is_ok());
        assert!(matches!(
            GhaVmRunners.op_cmd(&h, GHA_VM_NAME, VmOp::Stop),
            Err(VmError::UnknownVm(_))
        ));
        assert!(matches!(
            GhaVmRunners.op_cmd(&h, "a b", VmOp::Stop),
            Err(VmError::InvalidName(_))
        ));
    }
}
