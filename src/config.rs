//! Configuration (docs/PLAN.md section 6). Owned by WP2.
//!
//! WP0 froze the public types, their serde shape and defaults below: other work packages build
//! against them. WP2 implements the functions (load, check, token files) and may add private
//! helpers and fields with `#[serde(default)]`, but must not rename or remove public fields.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::{AdapterId, HostId, JobClass, Os};
use crate::paths::Paths;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid config: {0}")]
    Invalid(String),
    #[error("unknown host {0}")]
    UnknownHost(String),
    #[error("unknown recipe {0}")]
    UnknownRecipe(String),
    #[error("unknown repo {0}")]
    UnknownRepo(String),
    #[error("{path} is readable by group or others; chmod 600 it")]
    Permissions { path: PathBuf },
    #[error("token: {0}")]
    Token(String),
}

/// Merged `config.toml` + `hosts.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// From `hosts.toml`.
    #[serde(default)]
    pub hosts: BTreeMap<HostId, HostCfg>,
    #[serde(default)]
    pub recipes: BTreeMap<String, Recipe>,
    /// repo name -> host -> path on that host (may start with `~/`).
    #[serde(default)]
    pub repos: BTreeMap<String, BTreeMap<HostId, String>>,
    #[serde(default)]
    pub web: WebCfg,
    #[serde(default)]
    pub catalog: Option<CatalogCfg>,
    #[serde(default)]
    pub export: ExportCfg,
}

/// One host (`[hosts.<id>]` in `hosts.toml`). Real names, users and paths live only there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCfg {
    /// Filled from the table key when loading; not written in the file (`"unset"` until then).
    #[serde(skip, default = "unset_host_id")]
    pub id: HostId,
    /// A `Host` entry in `~/.ssh/config`. If unset, `host` (and optional `user`/`port`) is used.
    #[serde(default)]
    pub ssh_alias: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub proxy_jump: Option<String>,
    /// Extra `ssh` options, passed as separate argv elements (e.g. `["-o", "IdentitiesOnly=yes"]`).
    #[serde(default)]
    pub ssh_args: Vec<String>,
    pub os: Os,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// No dispatch, VM or session actions; monitoring only.
    #[serde(default)]
    pub monitor_only: bool,
    #[serde(default)]
    pub poll: PollCfg,
    /// Host-side lock shared with manual verifies (`flock $HOME/verify.lock ...`).
    #[serde(default = "default_verify_lock")]
    pub verify_lock: String,
    #[serde(default = "default_build_slots")]
    pub build_slots: u16,
    /// Extra lock files whose holders the probe reports.
    #[serde(default)]
    pub lock_files: Vec<String>,
    #[serde(default)]
    pub vm_adapters: Vec<AdapterId>,
    #[serde(default)]
    pub lin_devvm_dir: Option<String>,
    #[serde(default)]
    pub win_devvm_dir: Option<String>,
    #[serde(default)]
    pub gha_runners_dir: Option<String>,
    /// Path to the `cvm` script on the host (default: `cvm` on PATH).
    #[serde(default)]
    pub cvm_bin: Option<String>,
    /// win-devvm VMs are monitor-only until a headless start is confirmed (owner decision 6).
    #[serde(default = "default_true")]
    pub win_devvm_monitor_only: bool,
    /// Where job dirs live on the host.
    #[serde(default = "default_jobs_dir")]
    pub jobs_dir: String,
    /// Directories put in front of the remote `PATH` for every command on this host (Unix hosts
    /// only; rendered by `transport::quote::host_remote_argv`). Absolute paths or `~/...`, no
    /// `:`. Non-interactive ssh on macOS gets only the system `PATH`, so macOS hosts usually
    /// want `DEFAULT_MACOS_PATH_PREPEND` (Homebrew); `HostCfg::new` sets it for them, a
    /// `hosts.toml` table must say so.
    #[serde(default)]
    pub path_prepend: Vec<String>,
    /// The VM a win-devvm checkout manages (its `config.env` `VM_NAME`).
    #[serde(default = "default_win_devvm_name")]
    pub win_devvm_name: String,
    /// The VM `gha-vm-runners.sh` manages (its `VM=` setting).
    #[serde(default = "default_gha_runners_vm_name")]
    pub gha_runners_vm_name: String,
}

/// Homebrew locations (Apple silicon, then Intel) for macOS hosts' `path_prepend`.
pub const DEFAULT_MACOS_PATH_PREPEND: [&str; 3] =
    ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"];
/// Default `win_devvm_name`.
pub const DEFAULT_WIN_DEVVM_NAME: &str = "win-devvm";
/// Default `gha_runners_vm_name`.
pub const DEFAULT_GHA_RUNNERS_VM_NAME: &str = "gha-runners";
/// Most `path_prepend` entries per host.
pub const PATH_PREPEND_MAX: usize = 16;

impl HostCfg {
    /// A host with every default; for tests and `catalog` suggestions.
    pub fn new(id: HostId, os: Os) -> Self {
        Self {
            id,
            ssh_alias: None,
            host: None,
            user: None,
            port: None,
            proxy_jump: None,
            ssh_args: Vec::new(),
            os,
            enabled: true,
            monitor_only: false,
            poll: PollCfg::default(),
            verify_lock: default_verify_lock(),
            build_slots: default_build_slots(),
            lock_files: Vec::new(),
            vm_adapters: Vec::new(),
            lin_devvm_dir: None,
            win_devvm_dir: None,
            gha_runners_dir: None,
            cvm_bin: None,
            win_devvm_monitor_only: true,
            jobs_dir: default_jobs_dir(),
            path_prepend: if os == Os::Macos {
                DEFAULT_MACOS_PATH_PREPEND.map(String::from).to_vec()
            } else {
                Vec::new()
            },
            win_devvm_name: default_win_devvm_name(),
            gha_runners_vm_name: default_gha_runners_vm_name(),
        }
    }

    /// The ssh destination: `ssh_alias`, else `host`, else the id.
    pub fn destination(&self) -> &str {
        self.ssh_alias
            .as_deref()
            .or(self.host.as_deref())
            .unwrap_or(self.id.as_str())
    }
}

fn unset_host_id() -> HostId {
    HostId::new("unset").expect("valid ident")
}
fn default_true() -> bool {
    true
}
fn default_verify_lock() -> String {
    "~/verify.lock".into()
}
fn default_build_slots() -> u16 {
    2
}
fn default_jobs_dir() -> String {
    "~/.cache/buildwatch/jobs".into()
}
fn default_win_devvm_name() -> String {
    DEFAULT_WIN_DEVVM_NAME.into()
}
fn default_gha_runners_vm_name() -> String {
    DEFAULT_GHA_RUNNERS_VM_NAME.into()
}

/// Poll intervals (docs/PLAN.md section 4), written as `"15s"` etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PollCfg {
    #[serde(with = "humantime_serde")]
    pub metrics: Duration,
    /// While any build is running.
    #[serde(with = "humantime_serde")]
    pub builds: Duration,
    /// When no build is running.
    #[serde(with = "humantime_serde")]
    pub builds_idle: Duration,
    /// tmux and Claude sessions.
    #[serde(with = "humantime_serde")]
    pub sessions: Duration,
    #[serde(with = "humantime_serde")]
    pub vms: Duration,
    /// buildwatch jobs while running.
    #[serde(with = "humantime_serde")]
    pub jobs: Duration,
}

impl Default for PollCfg {
    fn default() -> Self {
        Self {
            metrics: Duration::from_secs(15),
            builds: Duration::from_secs(10),
            builds_idle: Duration::from_secs(30),
            sessions: Duration::from_secs(30),
            vms: Duration::from_secs(60),
            jobs: Duration::from_secs(5),
        }
    }
}

/// `[recipes.<name>]`. The only commands buildwatch dispatches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub class: JobClass,
    /// Template; `{repo}` is replaced by the configured repo path for the host, nothing else.
    #[serde(default)]
    pub cwd: Option<String>,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebCfg {
    /// Loopback only in v1 (owner decision 10).
    pub bind: SocketAddr,
    /// Required for a non-loopback bind (later). May start with `~/`.
    pub token_file: Option<String>,
}

impl Default for WebCfg {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8792)),
            token_file: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogCfg {
    /// `<owner>/<repo>`, read-only.
    pub repo: String,
    /// `gh auth token --user <gh_user>`; the token is never stored or logged.
    #[serde(default)]
    pub gh_user: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExportCfg {
    pub build_tracker: BuildTrackerCfg,
    pub gantt: GanttCfg,
}

/// Off by default (owner decision 8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildTrackerCfg {
    pub enabled: bool,
    pub track_py: Option<String>,
    pub dir: Option<String>,
}

/// Off by default (owner decision 8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GanttCfg {
    pub enabled: bool,
    /// Directory holding `events/<agentId>.jsonl`.
    pub dir: Option<String>,
    pub agent_id: Option<String>,
}

/// A secret read from disk. `Debug` and `Display` never show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(s)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// One finding of `buildwatch config check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFinding {
    pub level: CheckLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckLevel {
    Ok,
    Warn,
    Error,
}

/// Load and validate `paths.config_file()` and `paths.hosts_file()`. A missing `config.toml` is
/// an empty config; a missing `hosts.toml` means no hosts. Validates identifiers (host ids,
/// recipe and repo names), env keys, `{repo}` as the only template, and that every repo host
/// exists.
pub fn load(paths: &Paths) -> Result<Config, ConfigError> {
    load_inner(paths, true)
}

/// Same as `load`, from strings (tests).
pub fn load_from_str(config_toml: &str, hosts_toml: &str) -> Result<Config, ConfigError> {
    parse(
        config_toml,
        Path::new("config.toml"),
        hosts_toml,
        Path::new("hosts.toml"),
    )
}

/// `buildwatch config check`: parse errors, group/world-readable files, unknown references.
pub fn check(paths: &Paths) -> Vec<CheckFinding> {
    let mut out = Vec::new();
    let mut push = |level, message: String| out.push(CheckFinding { level, message });
    for path in [paths.config_file(), paths.hosts_file()] {
        let shown = path.display();
        match std::fs::metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                push(CheckLevel::Warn, format!("{shown}: not found"));
            }
            Err(e) => push(CheckLevel::Error, format!("{shown}: {e}")),
            Ok(_) => match crate::fsutil::is_group_or_world_accessible(&path) {
                Ok(true) => push(
                    CheckLevel::Error,
                    ConfigError::Permissions { path: path.clone() }.to_string(),
                ),
                Ok(false) => push(CheckLevel::Ok, format!("{shown}: private")),
                Err(e) => push(CheckLevel::Error, format!("{shown}: {e}")),
            },
        }
    }
    // Permissions were reported above; parse and validate regardless.
    let cfg = match load_inner(paths, false) {
        Ok(cfg) => cfg,
        Err(e) => {
            push(CheckLevel::Error, e.to_string());
            return out;
        }
    };
    push(
        CheckLevel::Ok,
        format!(
            "{} hosts, {} recipes, {} repos",
            cfg.hosts.len(),
            cfg.recipes.len(),
            cfg.repos.len()
        ),
    );
    if cfg.hosts.is_empty() {
        push(
            CheckLevel::Warn,
            "no hosts configured (hosts.toml; `buildwatch catalog sync` can suggest some)".into(),
        );
    }
    for h in cfg.hosts.values().filter(|h| !h.enabled) {
        push(CheckLevel::Warn, format!("host {} is disabled", h.id));
    }
    if let Some(tf) = &cfg.web.token_file {
        match crate::paths::expand_local_tilde(tf) {
            Ok(p) if !p.exists() => push(
                CheckLevel::Warn,
                format!(
                    "web token file {} does not exist (only needed for a non-loopback bind)",
                    p.display()
                ),
            ),
            Ok(p) => match read_token_file(&p) {
                Ok(_) => push(
                    CheckLevel::Ok,
                    format!("web token file {}: ok", p.display()),
                ),
                Err(e) => push(CheckLevel::Error, e.to_string()),
            },
            Err(e) => push(CheckLevel::Error, format!("web token file: {e}")),
        }
    }
    out
}

impl Config {
    pub fn host(&self, id: &HostId) -> Result<&HostCfg, ConfigError> {
        self.hosts
            .get(id)
            .ok_or_else(|| ConfigError::UnknownHost(id.to_string()))
    }

    pub fn recipe(&self, name: &str) -> Result<&Recipe, ConfigError> {
        self.recipes
            .get(name)
            .ok_or_else(|| ConfigError::UnknownRecipe(name.to_string()))
    }

    /// Path of `repo` on `host`.
    pub fn repo_path(&self, repo: &str, host: &HostId) -> Result<&str, ConfigError> {
        self.repos
            .get(repo)
            .and_then(|m| m.get(host))
            .map(String::as_str)
            .ok_or_else(|| ConfigError::UnknownRepo(format!("{repo} on {host}")))
    }
}

/// Read a web token file: must be `0600` (Unix) and hold at least 32 random bytes (64 hex chars).
pub fn read_token_file(path: &Path) -> Result<Secret, ConfigError> {
    let read_err = |source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    };
    let meta = std::fs::metadata(path).map_err(read_err)?;
    if crate::fsutil::is_group_or_world_accessible(path).map_err(read_err)? {
        return Err(ConfigError::Permissions {
            path: path.to_path_buf(),
        });
    }
    if meta.len() > TOKEN_FILE_MAX {
        return Err(ConfigError::Token(format!(
            "{} is too large to be a token file",
            path.display()
        )));
    }
    let raw = std::fs::read_to_string(path).map_err(read_err)?;
    let tok = raw.trim();
    if tok.len() < TOKEN_HEX_MIN || !tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ConfigError::Token(format!(
            "{} must hold at least 32 random bytes as {TOKEN_HEX_MIN} hex characters \
             (`buildwatch token new`)",
            path.display()
        )));
    }
    Ok(Secret::new(tok.to_string()))
}

/// `buildwatch token new`: write 32 random bytes, hex encoded, to `path` with mode `0600`.
/// Refuses to overwrite an existing file unless `force`.
pub fn new_token_file(path: &Path, force: bool) -> Result<(), ConfigError> {
    let io = |source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    };
    if std::fs::symlink_metadata(path).is_ok() && !force {
        return Err(ConfigError::Token(format!(
            "{} already exists (use --force to replace it)",
            path.display()
        )));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        // Only a directory we create is forced to 0700; an existing one (maybe $HOME) is left.
        if !parent.exists() {
            crate::fsutil::ensure_private_dir(parent).map_err(io)?;
        }
    }
    let bytes: [u8; 32] = rand::random();
    let mut hex = String::with_capacity(TOKEN_HEX_MIN + 1);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex.push('\n');
    crate::fsutil::write_private_atomic(path, hex.as_bytes()).map_err(io)
}

const TOKEN_HEX_MIN: usize = 64;
const TOKEN_FILE_MAX: u64 = 4096;

/// `hosts.toml` holds only `[hosts.*]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostsFile {
    #[serde(default)]
    hosts: BTreeMap<HostId, HostCfg>,
}

fn load_inner(paths: &Paths, enforce_perms: bool) -> Result<Config, ConfigError> {
    let cpath = paths.config_file();
    let hpath = paths.hosts_file();
    let c = read_optional(&cpath, enforce_perms)?.unwrap_or_default();
    let h = read_optional(&hpath, enforce_perms)?.unwrap_or_default();
    parse(&c, &cpath, &h, &hpath)
}

/// `None` if the file does not exist. With `enforce_perms`, a group/world-accessible file is an
/// error (it may name real hosts and users).
fn read_optional(path: &Path, enforce_perms: bool) -> Result<Option<String>, ConfigError> {
    let read_err = |source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    };
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(read_err(e)),
        Ok(_) => {}
    }
    if enforce_perms && crate::fsutil::is_group_or_world_accessible(path).map_err(read_err)? {
        return Err(ConfigError::Permissions {
            path: path.to_path_buf(),
        });
    }
    std::fs::read_to_string(path).map(Some).map_err(read_err)
}

fn parse(
    config_toml: &str,
    cpath: &Path,
    hosts_toml: &str,
    hpath: &Path,
) -> Result<Config, ConfigError> {
    let mut cfg: Config = toml::from_str(config_toml).map_err(|e| ConfigError::Parse {
        path: cpath.to_path_buf(),
        message: e.to_string(),
    })?;
    if !cfg.hosts.is_empty() {
        return Err(ConfigError::Invalid(
            "[hosts.*] tables belong in hosts.toml, not config.toml".into(),
        ));
    }
    let hosts: HostsFile = toml::from_str(hosts_toml).map_err(|e| ConfigError::Parse {
        path: hpath.to_path_buf(),
        message: e.to_string(),
    })?;
    cfg.hosts = hosts
        .hosts
        .into_iter()
        .map(|(id, mut h)| {
            h.id = id.clone();
            (id, h)
        })
        .collect();
    validate(&cfg)?;
    Ok(cfg)
}

fn invalid(msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(msg.into())
}

fn ident(what: &str, s: &str) -> Result<(), ConfigError> {
    crate::model::validate_ident(s).map_err(|e| invalid(format!("{what}: {e}")))
}

/// A value that becomes its own ssh argv element (alias, host, user, jump host).
fn ssh_word(host: &HostId, what: &str, v: &Option<String>) -> Result<(), ConfigError> {
    match v {
        Some(v)
            if v.is_empty()
                || v.starts_with('-')
                || v.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            Err(invalid(format!(
                "host {host}: {what} must be non-empty, not start with '-', and have no spaces"
            )))
        }
        _ => Ok(()),
    }
}

/// A remote path or command word: non-empty, no control characters.
fn remote_text(what: &str, v: &str) -> Result<(), ConfigError> {
    if v.is_empty() || v.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{what} must be non-empty without control characters"
        )));
    }
    Ok(())
}

fn validate(cfg: &Config) -> Result<(), ConfigError> {
    for (id, h) in &cfg.hosts {
        ssh_word(id, "ssh_alias", &h.ssh_alias)?;
        ssh_word(id, "host", &h.host)?;
        ssh_word(id, "user", &h.user)?;
        ssh_word(id, "proxy_jump", &h.proxy_jump)?;
        if h.ssh_args.iter().any(|a| a.contains('\0')) {
            return Err(invalid(format!("host {id}: NUL byte in ssh_args")));
        }
        if h.build_slots == 0 {
            return Err(invalid(format!(
                "host {id}: build_slots must be at least 1"
            )));
        }
        let p = &h.poll;
        if [
            p.metrics,
            p.builds,
            p.builds_idle,
            p.sessions,
            p.vms,
            p.jobs,
        ]
        .iter()
        .any(|d| *d < Duration::from_secs(1))
        {
            return Err(invalid(format!(
                "host {id}: poll intervals must be at least 1s"
            )));
        }
        remote_text(&format!("host {id}: verify_lock"), &h.verify_lock)?;
        remote_text(&format!("host {id}: jobs_dir"), &h.jobs_dir)?;
        for f in &h.lock_files {
            remote_text(&format!("host {id}: lock_files"), f)?;
        }
        for (what, v) in [
            ("lin_devvm_dir", &h.lin_devvm_dir),
            ("win_devvm_dir", &h.win_devvm_dir),
            ("gha_runners_dir", &h.gha_runners_dir),
            ("cvm_bin", &h.cvm_bin),
        ] {
            if let Some(v) = v {
                remote_text(&format!("host {id}: {what}"), v)?;
            }
        }
        path_prepend_ok(id, h)?;
        ident(&format!("host {id}: win_devvm_name"), &h.win_devvm_name)?;
        ident(
            &format!("host {id}: gha_runners_vm_name"),
            &h.gha_runners_vm_name,
        )?;
    }
    for (name, r) in &cfg.recipes {
        ident("recipe name", name)?;
        let ctx = format!("recipe {name}");
        if r.argv.is_empty() || r.argv[0].is_empty() {
            return Err(invalid(format!("{ctx}: argv must name a program")));
        }
        if r.argv.iter().any(|a| a.contains('\0')) {
            return Err(invalid(format!("{ctx}: NUL byte in argv")));
        }
        for (k, v) in &r.env {
            if !crate::transport::quote::valid_env_key(k) {
                return Err(invalid(format!(
                    "{ctx}: env key {k:?} must match [A-Za-z_][A-Za-z0-9_]*"
                )));
            }
            if v.contains('\0') {
                return Err(invalid(format!("{ctx}: NUL byte in env {k}")));
            }
            templates_ok(&ctx, v)?;
        }
        if let Some(c) = &r.cwd {
            remote_text(&format!("{ctx}: cwd"), c)?;
            templates_ok(&ctx, c)?;
        }
        for a in &r.argv {
            templates_ok(&ctx, a)?;
        }
    }
    for (name, per_host) in &cfg.repos {
        ident("repo name", name)?;
        for (host, path) in per_host {
            if !cfg.hosts.contains_key(host) {
                return Err(invalid(format!(
                    "repo {name}: host {host} is not in hosts.toml"
                )));
            }
            remote_text(&format!("repo {name} on {host}: path"), path)?;
        }
    }
    if !cfg.web.bind.ip().is_loopback() {
        return Err(invalid(format!(
            "web.bind {} is not loopback; only loopback binds are supported in v1",
            cfg.web.bind
        )));
    }
    if let Some(c) = &cfg.catalog {
        let ok_part = |p: &str| {
            !p.is_empty()
                && !p.starts_with(['-', '.'])
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        match c.repo.split_once('/') {
            Some((o, r)) if ok_part(o) && ok_part(r) => {}
            _ => return Err(invalid("catalog.repo must be <owner>/<repo>")),
        }
        if let Some(u) = &c.gh_user
            && !ok_part(u)
        {
            return Err(invalid("catalog.gh_user is not a valid GitHub user name"));
        }
    }
    Ok(())
}

/// `path_prepend`: Unix hosts only; each entry absolute or `~/...`, no `:` (the `PATH`
/// separator), no control characters, at most `PATH_PREPEND_MAX` entries of 512 bytes.
fn path_prepend_ok(id: &HostId, h: &HostCfg) -> Result<(), ConfigError> {
    if h.path_prepend.is_empty() {
        return Ok(());
    }
    if !h.os.is_unix() {
        return Err(invalid(format!(
            "host {id}: path_prepend is only supported on Linux and macOS hosts"
        )));
    }
    if h.path_prepend.len() > PATH_PREPEND_MAX {
        return Err(invalid(format!(
            "host {id}: path_prepend has more than {PATH_PREPEND_MAX} entries"
        )));
    }
    for p in &h.path_prepend {
        let rooted = p.starts_with('/') || (p.starts_with("~/") && p.len() > 2);
        if !rooted || p.len() > 512 || p.contains(':') || p.chars().any(char::is_control) {
            return Err(invalid(format!(
                "host {id}: path_prepend entry {:?} must be an absolute path or ~/..., \
                 without ':' or control characters",
                p.chars().take(80).collect::<String>()
            )));
        }
    }
    Ok(())
}

/// `{repo}` is the only template; any other `{word}` is a mistake.
fn templates_ok(ctx: &str, s: &str) -> Result<(), ConfigError> {
    static TEMPLATE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\{([A-Za-z0-9_]*)\}").unwrap());
    for c in TEMPLATE.captures_iter(s) {
        if &c[1] != "repo" {
            return Err(invalid(format!(
                "{ctx}: unknown template {{{}}} (only {{repo}} is supported)",
                &c[1]
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_plan_and_owner_decisions() {
        let h = HostCfg::new(HostId::new("buildbox").unwrap(), Os::Linux);
        assert_eq!(h.verify_lock, "~/verify.lock");
        assert_eq!(h.build_slots, 2);
        assert!(h.win_devvm_monitor_only);
        assert_eq!(h.destination(), "buildbox");
        assert_eq!(PollCfg::default().metrics, Duration::from_secs(15));
        assert!(WebCfg::default().bind.ip().is_loopback());
        assert!(!ExportCfg::default().build_tracker.enabled);
        assert_eq!(format!("{:?}", Secret::new("s3cr3t".into())), "Secret(***)");
    }

    #[test]
    fn host_table_parses_with_defaults() {
        let h: HostCfg = toml::from_str(
            r#"
            ssh_alias = "buildbox"
            os = "linux"
            poll = { metrics = "20s" }
            vm_adapters = ["lin-devvm", "cvm"]
            "#,
        )
        .unwrap();
        assert_eq!(h.poll.metrics, Duration::from_secs(20));
        assert_eq!(h.poll.vms, Duration::from_secs(60));
        assert_eq!(h.vm_adapters, vec![AdapterId::LinDevvm, AdapterId::Cvm]);
        assert!(h.enabled);
        assert!(h.path_prepend.is_empty());
        assert_eq!(h.win_devvm_name, "win-devvm");
        assert_eq!(h.gha_runners_vm_name, "gha-runners");
    }

    #[test]
    fn host_new_defaults_per_os() {
        let mac = HostCfg::new(HostId::new("mac").unwrap(), Os::Macos);
        assert_eq!(
            mac.path_prepend,
            DEFAULT_MACOS_PATH_PREPEND.map(String::from)
        );
        let lin = HostCfg::new(HostId::new("lin").unwrap(), Os::Linux);
        assert!(lin.path_prepend.is_empty());
        assert_eq!(lin.win_devvm_name, DEFAULT_WIN_DEVVM_NAME);
        assert_eq!(lin.gha_runners_vm_name, DEFAULT_GHA_RUNNERS_VM_NAME);
    }

    fn hosts_err(table: &str) -> String {
        load_from_str("", &format!("[hosts.h]\n{table}"))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn path_prepend_and_vm_names_are_validated() {
        let ok = load_from_str(
            "",
            "[hosts.h]\nos = \"macos\"\npath_prepend = [\"/opt/homebrew/bin\", \"~/bin\"]\n\
             win_devvm_name = \"win-arm\"\ngha_runners_vm_name = \"ci\"\n",
        )
        .unwrap();
        let h = &ok.hosts[&HostId::new("h").unwrap()];
        assert_eq!(h.path_prepend, ["/opt/homebrew/bin", "~/bin"]);
        assert_eq!(h.win_devvm_name, "win-arm");
        assert_eq!(h.gha_runners_vm_name, "ci");
        for bad in [
            "\"relative/bin\"",
            "\"/a:/b\"",
            "\"\"",
            "\"~/\"",
            "\"/x\\n\"",
        ] {
            let e = hosts_err(&format!("os = \"linux\"\npath_prepend = [{bad}]\n"));
            assert!(e.contains("path_prepend"), "{bad}: {e}");
        }
        let e = hosts_err("os = \"windows\"\npath_prepend = [\"/x\"]\n");
        assert!(e.contains("only supported"), "{e}");
        let many = vec!["\"/x\""; PATH_PREPEND_MAX + 1].join(", ");
        let e = hosts_err(&format!("os = \"linux\"\npath_prepend = [{many}]\n"));
        assert!(e.contains("entries"), "{e}");
        let e = hosts_err("os = \"linux\"\nwin_devvm_name = \"a b\"\n");
        assert!(e.contains("win_devvm_name"), "{e}");
        let e = hosts_err("os = \"linux\"\ngha_runners_vm_name = \"-x\"\n");
        assert!(e.contains("gha_runners_vm_name"), "{e}");
    }
}
