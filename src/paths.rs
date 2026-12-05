//! Local config and state locations (docs/PLAN.md section 6). Owned by WP0.
//!
//! - config: `$BUILDWATCH_CONFIG_DIR`, else `$XDG_CONFIG_HOME/buildwatch`, else
//!   `~/.config/buildwatch` (`%APPDATA%\buildwatch` on Windows).
//! - state: `$BUILDWATCH_STATE_DIR`, else `$XDG_STATE_HOME/buildwatch`, else
//!   `~/.local/state/buildwatch` (`%LOCALAPPDATA%\buildwatch\state` on Windows).
//!
//! Only small state files live here (the client may have a small or slow disk): ControlMaster
//! sockets, the job index and the catalog cache. Never build output or copied logs.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl Paths {
    pub fn new(config_dir: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            state_dir: state_dir.into(),
        }
    }

    /// Resolve from the environment. Errors only when no home directory can be found.
    pub fn from_env() -> std::io::Result<Self> {
        let config_dir = match std::env::var_os("BUILDWATCH_CONFIG_DIR") {
            Some(p) => PathBuf::from(p),
            None => default_config_dir()?,
        };
        let state_dir = match std::env::var_os("BUILDWATCH_STATE_DIR") {
            Some(p) => PathBuf::from(p),
            None => default_state_dir()?,
        };
        Ok(Self {
            config_dir,
            state_dir,
        })
    }

    /// Behaviour, recipes, integrations (tracked example: `config.example.toml`).
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Real host names, aliases, users. Never tracked.
    pub fn hosts_file(&self) -> PathBuf {
        self.config_dir.join("hosts.toml")
    }

    /// Default web bearer token file (`buildwatch token new`).
    pub fn token_file(&self) -> PathBuf {
        self.config_dir.join("token")
    }

    /// ssh ControlPath directory (`0700`). Sockets are `<control_dir>/%C`.
    pub fn control_dir(&self) -> PathBuf {
        self.state_dir.join("cm")
    }

    /// Local job index (JSON lines, `0600`).
    pub fn jobs_index(&self) -> PathBuf {
        self.state_dir.join("jobs.jsonl")
    }

    /// Cached raw catalog files (`catalog sync`).
    pub fn catalog_cache(&self) -> PathBuf {
        self.state_dir.join("catalog")
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("buildwatch.log")
    }
}

fn home() -> std::io::Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| std::io::Error::other("no home directory"))
}

fn xdg(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn default_config_dir() -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        return dirs::config_dir()
            .map(|p| p.join("buildwatch"))
            .ok_or_else(|| std::io::Error::other("no config directory"));
    }
    Ok(xdg("XDG_CONFIG_HOME")
        .unwrap_or(home()?.join(".config"))
        .join("buildwatch"))
}

fn default_state_dir() -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        return dirs::data_local_dir()
            .map(|p| p.join("buildwatch").join("state"))
            .ok_or_else(|| std::io::Error::other("no local data directory"));
    }
    Ok(xdg("XDG_STATE_HOME")
        .unwrap_or(home()?.join(".local").join("state"))
        .join("buildwatch"))
}

/// Expand a leading `~/` against the *local* home directory. Remote `~/` paths are never expanded
/// here; `transport::quote` turns them into `"$HOME"/...` on the host.
pub fn expand_local_tilde(p: &str) -> std::io::Result<PathBuf> {
    match p.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None if p == "~" => home(),
        None => Ok(Path::new(p).to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let p = Paths::new("/c", "/s");
        assert_eq!(p.config_file(), PathBuf::from("/c/config.toml"));
        assert_eq!(p.hosts_file(), PathBuf::from("/c/hosts.toml"));
        assert_eq!(p.control_dir(), PathBuf::from("/s/cm"));
        assert_eq!(p.jobs_index(), PathBuf::from("/s/jobs.jsonl"));
    }

    #[test]
    fn tilde() {
        assert_eq!(expand_local_tilde("/abs").unwrap(), PathBuf::from("/abs"));
        let e = expand_local_tilde("~/x").unwrap();
        assert!(e.ends_with("x") && e.is_absolute());
    }
}
