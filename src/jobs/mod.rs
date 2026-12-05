//! Dispatch queue (docs/PLAN.md section 10). This file is owned by WP0; `queue.rs`, `remote.rs`
//! and `store.rs` by WP8; `owner.rs` (single owner of the job index) by the integration pass.

pub mod owner;
pub mod queue;
pub mod remote;
pub mod store;

use crate::config::ConfigError;
use crate::model::{HostId, JobClass, JobCmd, JobId};
use crate::transport::{RemoteCmd, TransportError};

pub use owner::{JobsHandle, OwnerClient, OwnerLock};
pub use queue::JobQueue;
pub use store::JobStore;

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("unknown job {0}")]
    UnknownJob(String),
    #[error("host {0} is monitor-only")]
    MonitorOnly(HostId),
    #[error("job {id} is {state}; cannot {action}")]
    BadState {
        id: JobId,
        state: String,
        action: &'static str,
    },
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("remote: {0}")]
    Remote(String),
    #[error("job store: {0}")]
    Store(String),
    /// Talking to the process that owns the job index failed (or none accepts requests).
    #[error("job owner: {0}")]
    Owner(String),
    /// An error the owning process returned, relayed as text.
    #[error("{0}")]
    Relayed(String),
}

/// `RemoteCmd` -> the stored form in `Job::cmd`.
pub fn job_cmd(c: &RemoteCmd) -> JobCmd {
    JobCmd {
        argv: c.argv.clone(),
        cwd: c.cwd.clone(),
        env: c.env.clone(),
    }
}

/// The stored `Job::cmd` -> `RemoteCmd`.
pub fn remote_cmd(c: &JobCmd) -> RemoteCmd {
    RemoteCmd {
        argv: c.argv.clone(),
        cwd: c.cwd.clone(),
        env: c.env.clone(),
    }
}

/// What runs on the host for one job, fully resolved from a recipe (or a VM adapter operation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub id: JobId,
    pub host: HostId,
    pub class: JobClass,
    /// Recipe name, or `vm:<adapter>:<op>:<vm>`.
    pub label: String,
    pub repo: Option<String>,
    /// argv, cwd (with `{repo}` substituted) and env.
    pub cmd: RemoteCmd,
    /// `Some(host.verify_lock)` for `Verify` jobs: the command runs under `flock <lock>`.
    pub lock: Option<String>,
}

/// Job progress read back from the host's job dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteJobState {
    /// `pid` present and alive; `waiting_for_lock` if its `flock` has no child yet.
    Running { pid: u32, waiting_for_lock: bool },
    /// `exit` file present.
    Exited { code: i32 },
    /// Neither alive nor exited.
    Lost,
}
