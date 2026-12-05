//! lin-devvm adapter (Linux): `<lin_devvm_dir>/vm.sh list|start|stop|status`. Owned by WP6.
//!
//! `vm.sh list` prints `virsh list --all` filtered to the header and `lin-*` rows. The other
//! commands select the VM with `VM_NAME=<name>` in the environment (lin-devvm's `config.env`
//! honours it). Never `kill`, `destroy`, `reset` or `rollback`.

use async_trait::async_trait;

use super::{
    VM_QUERY_TIMEOUT, VmAdapter, VmError, VmOp, check_name, clean_detail, full_caps, script_path,
    state_word, tool_error,
};
use crate::config::HostCfg;
use crate::model::{AdapterId, Os, Vm, VmState};
use crate::transport::{RemoteCmd, Transport};

#[derive(Debug, Clone, Copy, Default)]
pub struct LinDevvm;

fn is_separator(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.chars().all(|c| c == '-')
}

/// Parse `vm.sh list` output (`virsh list --all` rows: `Id Name State...`). Header, separator
/// and blank lines are skipped; the state may be several words (`shut off`).
pub fn parse_list(text: &str) -> Result<Vec<Vm>, VmError> {
    let mut vms = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.is_empty() || is_separator(line) {
            continue;
        }
        if cols.len() >= 2 && cols[0] == "Id" && cols[1] == "Name" {
            continue;
        }
        if cols.len() < 3 {
            return Err(VmError::Parse {
                adapter: AdapterId::LinDevvm,
                message: format!("short row: {}", clean_detail(line)),
            });
        }
        let name = cols[1].to_string();
        let word = cols[2..].join(" ");
        let state = state_word(&word);
        vms.push(Vm {
            adapter: AdapterId::LinDevvm,
            caps: full_caps(&name),
            name,
            state,
            detail: (state == VmState::Unknown).then(|| clean_detail(&word)),
        });
    }
    Ok(vms)
}

impl LinDevvm {
    fn dir<'a>(&self, host: &'a HostCfg) -> Result<&'a str, VmError> {
        match host.lin_devvm_dir.as_deref() {
            Some(d) if self.supports(host) => Ok(d),
            _ => Err(VmError::Unsupported(self.id())),
        }
    }
}

#[async_trait]
impl VmAdapter for LinDevvm {
    fn id(&self) -> AdapterId {
        AdapterId::LinDevvm
    }

    fn supports(&self, host: &HostCfg) -> bool {
        host.os == Os::Linux
            && host.vm_adapters.contains(&self.id())
            && host.lin_devvm_dir.as_deref().is_some_and(|d| !d.is_empty())
    }

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError> {
        let dir = self.dir(host)?;
        let cmd = RemoteCmd::new([script_path(dir, "vm.sh"), "list".to_string()]);
        let out = t.exec(host, &cmd, VM_QUERY_TIMEOUT).await?;
        if !out.success() {
            return Err(tool_error(self.id(), &out));
        }
        parse_list(&out.stdout_lossy())
    }

    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError> {
        let dir = self.dir(host)?;
        check_name(vm)?;
        Ok(
            RemoteCmd::new([script_path(dir, "vm.sh"), op.as_str().to_string()])
                .with_env("VM_NAME", vm),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_name_is_invalid_name() {
        let mut h = HostCfg::new(crate::model::HostId::new("b").unwrap(), Os::Linux);
        h.vm_adapters = vec![AdapterId::LinDevvm];
        h.lin_devvm_dir = Some("~/l".into());
        assert!(matches!(
            LinDevvm.op_cmd(&h, "a;b", VmOp::Start),
            Err(VmError::InvalidName(_))
        ));
    }

    #[test]
    fn short_row_is_parse_error() {
        assert!(matches!(
            parse_list(" 3    lin-a\n"),
            Err(VmError::Parse { .. })
        ));
        assert!(parse_list("").unwrap().is_empty());
    }
}
