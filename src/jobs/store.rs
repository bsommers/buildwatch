//! Local job index `~/.local/state/buildwatch/jobs.jsonl` (`0600`, append-only JSON lines; the
//! latest line per job id wins). Owned by WP8. Use `crate::fsutil` for file creation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::JobError;
use crate::fsutil;
use crate::model::{Job, JobId};

#[derive(Debug)]
pub struct JobStore {
    path: PathBuf,
}

fn store_err(what: &str, e: impl std::fmt::Display) -> JobError {
    JobError::Store(format!("{what}: {e}"))
}

impl JobStore {
    /// Open (creating the parent dir `0700` and the file `0600` if absent).
    pub fn open(path: &Path) -> Result<Self, JobError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fsutil::ensure_private_dir(parent).map_err(|e| store_err("create dir", e))?;
        }
        // Appending nothing creates the file `0600` (and re-applies the mode if it exists).
        fsutil::append_private(path, b"").map_err(|e| store_err("open", e))?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// A read-only view of the index at `path`; creates nothing (for `load` without the lock).
    pub fn at(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append the job's current state.
    pub fn append(&self, job: &Job) -> Result<(), JobError> {
        let mut line = serde_json::to_vec(job).map_err(|e| store_err("encode", e))?;
        line.push(b'\n');
        fsutil::append_private(&self.path, &line).map_err(|e| store_err("append", e))
    }

    /// Latest state of every job, in queue order. Corrupt lines are skipped with a warning.
    pub fn load(&self) -> Result<Vec<Job>, JobError> {
        let raw = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(store_err("read", e)),
        };
        let mut order: Vec<Job> = Vec::new();
        let mut index: HashMap<JobId, usize> = HashMap::new();
        let mut bad = 0usize;
        for line in raw.split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<Job>(line) {
                Ok(job) => match index.get(&job.id) {
                    Some(&i) => order[i] = job,
                    None => {
                        index.insert(job.id.clone(), order.len());
                        order.push(job);
                    }
                },
                Err(_) => bad += 1,
            }
        }
        if bad > 0 {
            tracing::warn!(path = %self.path.display(), lines = bad, "skipped corrupt job index lines");
        }
        Ok(order)
    }

    /// Rewrite the file keeping only the latest line per job, dropping `remove` ids.
    pub fn compact(&self, remove: &[JobId]) -> Result<(), JobError> {
        let jobs = self.load()?;
        let mut out = Vec::new();
        for job in jobs.iter().filter(|j| !remove.contains(&j.id)) {
            serde_json::to_writer(&mut out, job).map_err(|e| store_err("encode", e))?;
            out.push(b'\n');
        }
        fsutil::write_private_atomic(&self.path, &out).map_err(|e| store_err("rewrite", e))
    }
}
