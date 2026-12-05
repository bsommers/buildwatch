//! cvm adapter (any host with cvm): `cvm list --json` (a JSON array of registry entries with
//! `name`, `backend`, `created`, `status`); `cvm start|stop|status <name>`. Never `delete`. Owned by WP6.
//!
//! `status` is `running` or `stopped` for backends with a lifecycle, and `ready` for sandbox
//! backends that start a fresh sandbox per task (cvm itself refuses start/stop for those, so
//! buildwatch offers status only). Registry paths (`disk`, `workspace`) are never copied into
//! `Vm::detail`.

use async_trait::async_trait;
use serde_json::Value;

use super::{
    VM_QUERY_TIMEOUT, VmAdapter, VmError, VmOp, check_name, clean_detail, full_caps, status_caps,
    tool_error,
};
use crate::config::HostCfg;
use crate::model::{AdapterId, Vm, VmState};
use crate::transport::{RemoteCmd, Transport};

#[derive(Debug, Clone, Copy, Default)]
pub struct Cvm;

/// Parse `cvm list --json`.
pub fn parse_list(text: &str) -> Result<Vec<Vm>, VmError> {
    let perr = |message: String| VmError::Parse {
        adapter: AdapterId::Cvm,
        message,
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let v: Value = serde_json::from_str(trimmed).map_err(|e| perr(e.to_string()))?;
    let arr = v
        .as_array()
        .ok_or_else(|| perr("expected a JSON array".into()))?;
    let mut vms = Vec::new();
    for e in arr {
        let name = e
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| perr("entry without name".into()))?;
        let backend = e.get("backend").and_then(Value::as_str).unwrap_or("?");
        let status = e.get("status").and_then(Value::as_str).unwrap_or("unknown");
        let (state, caps) = match status {
            "running" => (VmState::Running, full_caps(name)),
            "stopped" => (VmState::Stopped, full_caps(name)),
            // Sandbox backend: no lifecycle, nothing to start or stop.
            _ => (VmState::Unknown, status_caps(name)),
        };
        let detail = if state == VmState::Unknown {
            format!("{status}, backend {backend}")
        } else {
            format!("backend {backend}")
        };
        vms.push(Vm {
            adapter: AdapterId::Cvm,
            name: name.to_string(),
            state,
            caps,
            detail: Some(clean_detail(&detail)),
        });
    }
    Ok(vms)
}

impl Cvm {
    fn bin<'a>(&self, host: &'a HostCfg) -> Result<&'a str, VmError> {
        if !self.supports(host) {
            return Err(VmError::Unsupported(self.id()));
        }
        Ok(host
            .cvm_bin
            .as_deref()
            .filter(|b| !b.is_empty())
            .unwrap_or("cvm"))
    }
}

#[async_trait]
impl VmAdapter for Cvm {
    fn id(&self) -> AdapterId {
        AdapterId::Cvm
    }

    fn supports(&self, host: &HostCfg) -> bool {
        host.os.is_unix() && host.vm_adapters.contains(&self.id())
    }

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError> {
        let bin = self.bin(host)?;
        let cmd = RemoteCmd::new([bin, "list", "--json"]);
        let out = t.exec(host, &cmd, VM_QUERY_TIMEOUT).await?;
        if !out.success() {
            return Err(tool_error(self.id(), &out));
        }
        parse_list(&out.stdout_lossy())
    }

    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError> {
        let bin = self.bin(host)?;
        check_name(vm)?;
        Ok(RemoteCmd::new([bin, op.as_str(), vm]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_is_status_only() {
        let vms = parse_list(r#"[{"name":"sb","backend":"docker","status":"ready"}]"#).unwrap();
        assert_eq!(vms[0].state, VmState::Unknown);
        assert!(!vms[0].caps.start && vms[0].caps.status);
        assert!(parse_list("[{}]").is_err());
        assert!(parse_list("not json").is_err());
    }
}
