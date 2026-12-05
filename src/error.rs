//! Crate-wide error and exit codes (docs/PLAN.md section 11). Owned by WP0.
//!
//! Each module has its own error type; this enum wraps them so front ends can map any failure to
//! an exit code: 0 ok, 1 action failed, 2 usage or config error, 3 host unreachable.

use crate::catalog::CatalogError;
use crate::config::ConfigError;
use crate::export::ExportError;
use crate::jobs::JobError;
use crate::model::IdentError;
use crate::probe::types::ParseError;
use crate::sessions::SessionError;
use crate::transport::TransportError;
use crate::vm::VmError;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("usage: {0}")]
    Usage(String),
    #[error("not implemented yet: {0}")]
    NotImplemented(&'static str),
    #[error("unknown {kind}: {name}")]
    NotFound { kind: &'static str, name: String },
    #[error("refused: {0}")]
    Refused(String),
    #[error(transparent)]
    Ident(#[from] IdentError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Vm(#[from] VmError),
    #[error(transparent)]
    Job(#[from] JobError),
    #[error(transparent)]
    Export(#[from] ExportError),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

/// Process exit codes (docs/PLAN.md section 11).
pub mod exit {
    pub const OK: u8 = 0;
    pub const ACTION_FAILED: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const UNREACHABLE: u8 = 3;
}

impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Usage(_) | Error::Ident(_) | Error::Config(_) | Error::NotFound { .. } => {
                exit::USAGE
            }
            Error::Vm(VmError::InvalidName(_)) => exit::USAGE,
            Error::Transport(e) if e.is_unreachable() => exit::UNREACHABLE,
            _ => exit::ACTION_FAILED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn exit_codes() {
        assert_eq!(Error::Usage("x".into()).exit_code(), 2);
        assert_eq!(Error::NotImplemented("tui").exit_code(), 1);
        assert_eq!(Error::Vm(VmError::InvalidName("a b".into())).exit_code(), 2);
        assert_eq!(Error::Vm(VmError::UnknownVm("x".into())).exit_code(), 1);
        assert_eq!(
            Error::Session(SessionError::Unsupported("x".into())).exit_code(),
            1
        );
        assert_eq!(
            Error::Transport(TransportError::Timeout(Duration::from_secs(8))).exit_code(),
            3
        );
        assert_eq!(
            Error::Transport(TransportError::Connect("refused".into())).exit_code(),
            3
        );
        assert_eq!(
            Error::Transport(TransportError::Spawn("no ssh".into())).exit_code(),
            1
        );
    }
}
