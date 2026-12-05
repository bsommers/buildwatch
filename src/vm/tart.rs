//! Tart adapter (mac): `tart list --format json`; start is `tart run --no-graphics` detached
//! (nohup, plus setsid where the host has it), stop is `tart stop`, status is
//! `tart get <name> --format json`. Never `delete`. Owned by WP6.
//!
//! `tart` lives in Homebrew; the host's `path_prepend` (applied by the transport) finds it.
//!
//! Only local VMs are listed; `Source: "OCI"` entries are cached images, not VMs.

use async_trait::async_trait;
use serde_json::Value;

use super::{
    VM_QUERY_TIMEOUT, VmAdapter, VmError, VmOp, check_name, clean_detail, full_caps, state_word,
    tool_error,
};
use crate::config::HostCfg;
use crate::model::{AdapterId, Os, Vm, VmState};
use crate::transport::{RemoteCmd, Transport};

/// Start script: the VM name arrives as `$1`, never spliced into the script text. `tart run`
/// blocks while the VM runs, so it is detached and the job finishes once it is launched.
pub const TART_START_SCRIPT: &str = "if command -v setsid >/dev/null 2>&1; then \
nohup setsid tart run --no-graphics \"$1\" </dev/null >/dev/null 2>&1 & \
else nohup tart run --no-graphics \"$1\" </dev/null >/dev/null 2>&1 & fi";

#[derive(Debug, Clone, Copy, Default)]
pub struct Tart;

fn field<'a>(o: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Value> {
    o.get(key).or_else(|| {
        o.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
}

/// Parse `tart list --format json`: an array of `{Name, Source, State | Running, ...}`.
pub fn parse_list(text: &str) -> Result<Vec<Vm>, VmError> {
    let perr = |message: String| VmError::Parse {
        adapter: AdapterId::Tart,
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
        let o = e
            .as_object()
            .ok_or_else(|| perr("expected JSON objects".into()))?;
        let name = field(o, "Name")
            .and_then(Value::as_str)
            .ok_or_else(|| perr("entry without Name".into()))?;
        let source = field(o, "Source")
            .and_then(Value::as_str)
            .unwrap_or("local");
        if !source.eq_ignore_ascii_case("local") {
            continue;
        }
        let (state, word) = match field(o, "State") {
            Some(Value::String(s)) => (state_word(s), s.clone()),
            _ => match field(o, "Running").and_then(Value::as_bool) {
                Some(true) => (VmState::Running, "running".into()),
                Some(false) => (VmState::Stopped, "stopped".into()),
                None => (VmState::Unknown, "unknown".into()),
            },
        };
        vms.push(Vm {
            adapter: AdapterId::Tart,
            name: name.to_string(),
            state,
            caps: full_caps(name),
            detail: (state == VmState::Unknown).then(|| clean_detail(&word)),
        });
    }
    Ok(vms)
}

impl Tart {
    fn check(&self, host: &HostCfg) -> Result<(), VmError> {
        if self.supports(host) {
            Ok(())
        } else {
            Err(VmError::Unsupported(self.id()))
        }
    }
}

#[async_trait]
impl VmAdapter for Tart {
    fn id(&self) -> AdapterId {
        AdapterId::Tart
    }

    fn supports(&self, host: &HostCfg) -> bool {
        host.os == Os::Macos && host.vm_adapters.contains(&self.id())
    }

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError> {
        self.check(host)?;
        let cmd = RemoteCmd::new(["tart", "list", "--format", "json"]);
        let out = t.exec(host, &cmd, VM_QUERY_TIMEOUT).await?;
        if !out.success() {
            return Err(tool_error(self.id(), &out));
        }
        parse_list(&out.stdout_lossy())
    }

    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError> {
        self.check(host)?;
        check_name(vm)?;
        Ok(match op {
            VmOp::Start => RemoteCmd::new(["sh", "-c", TART_START_SCRIPT, "sh", vm]),
            VmOp::Stop => RemoteCmd::new(["tart", "stop", vm]),
            VmOp::Status => RemoteCmd::new(["tart", "get", vm, "--format", "json"]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_bool_and_oci_skip() {
        let vms = parse_list(
            r#"[{"Name":"a","Source":"local","Running":true},
                {"Name":"ghcr.io/x/y:latest","Source":"OCI","Running":false}]"#,
        )
        .unwrap();
        assert_eq!(vms.len(), 1);
        assert_eq!(vms[0].state, VmState::Running);
        assert!(parse_list("{}").is_err());
        assert!(parse_list("[1]").is_err());
    }
}
