//! VM adapters (docs/PLAN.md section 9). This file (trait, registry and the helpers the
//! adapters share) is owned by WP0; the adapters are owned by WP6. Adapters call the existing
//! tools; they do not reimplement them.
//!
//! Remote `PATH`: adapters do not set it. The host's `path_prepend` (Homebrew on macOS) is put
//! in front of the remote `PATH` by the transport for every command
//! (`transport::quote::host_remote_argv`).
//!
//! `status` runs inline through `VmAdapter::act`. `start`/`stop` can take minutes, so `Core`
//! runs `op_cmd` as a buildwatch job of class `other` (survives SSH drops).

pub mod cvm;
pub mod gha_runners;
pub mod lin_devvm;
pub mod tart;
pub mod win_devvm;

use std::time::Duration;

use async_trait::async_trait;

use crate::config::HostCfg;
pub use crate::model::VmOp;
use crate::model::{ActionReport, AdapterId, Vm, VmCaps, VmState, validate_ident};
use crate::transport::{Output, RemoteCmd, Transport, TransportError};

/// Timeout for `list` and inline `status`.
pub const VM_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum VmError {
    #[error("adapter {0} is not configured for this host")]
    Unsupported(AdapterId),
    #[error("operation {op} is not allowed for {vm}: {why}")]
    NotAllowed {
        vm: String,
        op: &'static str,
        why: String,
    },
    /// A valid name that this adapter does not manage on this host.
    #[error("unknown VM {0}")]
    UnknownVm(String),
    /// A name that cannot be used in argv or env (`validate_ident` failed).
    #[error("invalid VM name {0:?}")]
    InvalidName(String),
    #[error("cannot parse {adapter} output: {message}")]
    Parse { adapter: AdapterId, message: String },
    #[error("{adapter} failed (exit {code:?}): {stderr}")]
    Tool {
        adapter: AdapterId,
        code: Option<i32>,
        stderr: String,
    },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

#[async_trait]
pub trait VmAdapter: Send + Sync + std::fmt::Debug {
    fn id(&self) -> AdapterId;

    /// Host OS fits and the adapter is listed in `host.vm_adapters` with its dir configured.
    fn supports(&self, host: &HostCfg) -> bool;

    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>, VmError>;

    /// The exact command for `op` on `vm`. `vm` is validated with `validate_ident`. Returns
    /// `NotAllowed` for operations the VM's caps forbid (e.g. win-devvm start while monitor-only).
    fn op_cmd(&self, host: &HostCfg, vm: &str, op: VmOp) -> Result<RemoteCmd, VmError>;

    /// Run `op_cmd` inline and report. Used for `status`; `start`/`stop` go through the job
    /// queue instead.
    async fn act(
        &self,
        t: &dyn Transport,
        host: &HostCfg,
        vm: &str,
        op: VmOp,
    ) -> Result<ActionReport, VmError> {
        let cmd = self.op_cmd(host, vm, op)?;
        let out = t.exec(host, &cmd, VM_QUERY_TIMEOUT).await?;
        let text = crate::redact::strip_control(&if out.success() {
            out.stdout_lossy()
        } else {
            out.stderr_lossy()
        });
        Ok(ActionReport {
            ok: out.success(),
            message: crate::redact::truncate_chars(text.trim(), 2000),
            job: None,
        })
    }
}

/// Every adapter, in `AdapterId::ALL` order.
pub fn registry() -> Vec<Box<dyn VmAdapter>> {
    vec![
        Box::new(lin_devvm::LinDevvm),
        Box::new(win_devvm::WinDevvm),
        Box::new(tart::Tart),
        Box::new(cvm::Cvm),
        Box::new(gha_runners::GhaVmRunners),
    ]
}

/// Find the adapter for `id` in `adapters`.
pub fn find(adapters: &[Box<dyn VmAdapter>], id: AdapterId) -> Option<&dyn VmAdapter> {
    adapters.iter().find(|a| a.id() == id).map(|a| a.as_ref())
}

// ---------------------------------------------------------------------------------------------
// Helpers shared by the adapters.
// ---------------------------------------------------------------------------------------------

/// Longest `Vm::detail` an adapter produces.
pub(crate) const DETAIL_MAX: usize = 200;

/// Map a libvirt, Parallels or Tart state word to `VmState`.
pub(crate) fn state_word(word: &str) -> VmState {
    match word.trim().to_ascii_lowercase().as_str() {
        "running" | "idle" | "blocked" => VmState::Running,
        "shut off" | "shutoff" | "stopped" => VmState::Stopped,
        "paused" | "pmsuspended" | "suspended" | "suspending" => VmState::Paused,
        "in shutdown" | "stopping" => VmState::Stopping,
        "starting" | "resuming" | "restoring" => VmState::Starting,
        _ => VmState::Unknown,
    }
}

/// `<dir>/<file>`, keeping a leading `~/` for the transport to expand.
pub(crate) fn script_path(dir: &str, file: &str) -> String {
    format!("{}/{file}", dir.trim_end_matches('/'))
}

/// Validate a VM name before it goes into argv or env (`VmError::InvalidName` if unusable).
pub(crate) fn check_name(vm: &str) -> Result<(), VmError> {
    validate_ident(vm).map_err(|_| {
        VmError::InvalidName(crate::redact::strip_control(
            &vm.chars().take(80).collect::<String>(),
        ))
    })
}

/// Control characters stripped, trimmed, capped at `DETAIL_MAX`.
pub(crate) fn clean_detail(s: &str) -> String {
    crate::redact::truncate_chars(crate::redact::strip_control(s).trim(), DETAIL_MAX)
}

/// `VmError::Tool` from a failed command (stderr, or stdout when stderr is empty).
pub(crate) fn tool_error(adapter: AdapterId, out: &Output) -> VmError {
    let err = out.stderr_lossy();
    let msg = if err.trim().is_empty() {
        out.stdout_lossy()
    } else {
        err
    };
    VmError::Tool {
        adapter,
        code: out.status,
        stderr: crate::redact::truncate_chars(crate::redact::strip_control(&msg).trim(), 500),
    }
}

/// Start, stop and status, unless the name is unusable in argv (then nothing).
pub(crate) fn full_caps(name: &str) -> VmCaps {
    if validate_ident(name).is_ok() {
        VmCaps {
            start: true,
            stop: true,
            status: true,
        }
    } else {
        VmCaps::default()
    }
}

/// Status only, unless the name is unusable in argv (then nothing).
pub(crate) fn status_caps(name: &str) -> VmCaps {
    VmCaps {
        status: validate_ident(name).is_ok(),
        ..VmCaps::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_helpers() {
        assert_eq!(state_word("shut off"), VmState::Stopped);
        assert_eq!(state_word("Running\n"), VmState::Running);
        assert_eq!(state_word("crashed"), VmState::Unknown);
        assert_eq!(script_path("~/src/x/", "vm.sh"), "~/src/x/vm.sh");
        assert!(matches!(check_name("-rf"), Err(VmError::InvalidName(_))));
        assert!(matches!(check_name(""), Err(VmError::InvalidName(_))));
        assert!(check_name("lin-a").is_ok());
        assert_eq!(status_caps("a b"), VmCaps::default());
        assert!(full_caps("ok").start);
        assert_eq!(clean_detail(" a\u{7}b "), "ab");
    }

    #[test]
    fn tool_error_prefers_stderr() {
        let out = Output {
            status: Some(2),
            stdout: b"out".to_vec(),
            stderr: b"bad\n".to_vec(),
            ..Output::default()
        };
        match tool_error(AdapterId::Cvm, &out) {
            VmError::Tool { code, stderr, .. } => {
                assert_eq!(code, Some(2));
                assert_eq!(stderr, "bad");
            }
            e => panic!("{e:?}"),
        }
        let out = Output {
            status: Some(1),
            stdout: b"only stdout".to_vec(),
            ..Output::default()
        };
        assert!(
            matches!(tool_error(AdapterId::Cvm, &out), VmError::Tool { stderr, .. } if stderr == "only stdout")
        );
    }
}
