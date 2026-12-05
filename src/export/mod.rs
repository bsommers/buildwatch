//! Optional job-state exporters (docs/PLAN.md section 10), opt-in (owner decision 8). This file
//! is owned by WP0; `build_tracker.rs` and `gantt.rs` by WP9.
//!
//! Exporter failures are logged once and never block the queue.

pub mod build_tracker;
pub mod gantt;

use async_trait::async_trait;

use crate::config::ExportCfg;
use crate::model::Job;

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("{exporter}: {message}")]
    Failed {
        exporter: &'static str,
        message: String,
    },
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
}

#[async_trait]
pub trait Exporter: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    /// Called on every job state change.
    async fn job_changed(&self, job: &Job) -> Result<(), ExportError>;
}

/// The enabled exporters for `cfg` (none by default).
pub fn from_config(cfg: &ExportCfg) -> Vec<Box<dyn Exporter>> {
    let mut v: Vec<Box<dyn Exporter>> = Vec::new();
    if cfg.build_tracker.enabled {
        v.push(Box::new(build_tracker::BuildTracker::new(
            cfg.build_tracker.clone(),
        )));
    }
    if cfg.gantt.enabled {
        v.push(Box::new(gantt::Gantt::new(cfg.gantt.clone())));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_by_default() {
        assert!(from_config(&ExportCfg::default()).is_empty());
    }
}
