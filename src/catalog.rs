//! Host catalog reuse from a GitHub catalog repo (docs/PLAN.md section 6). Owned by WP2.
//!
//! `catalog sync` runs `gh api repos/<repo>/contents/INDEX.md` and `.../hosts/<name>.txt` (argv,
//! token only in the child's `GH_TOKEN` env), parses the Hosts table and suggests `hosts.toml`
//! entries plus a diff. Never writes `hosts.toml` without `write = true`.
//!
//! The suggestion only *adds* tables for catalog hosts that `hosts.toml` does not have yet; it
//! never rewrites or removes what is already there.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::config::{CatalogCfg, Config, Secret};
use crate::model::{HostId, Os};
use crate::paths::Paths;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog not configured ([catalog] in config.toml)")]
    NotConfigured,
    #[error("gh failed: {0}")]
    Gh(String),
    #[error("cannot parse INDEX.md: {0}")]
    Parse(String),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
}

/// One row of the catalog's Hosts table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogHost {
    pub name: String,
    pub os: Option<Os>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub hosts: Vec<CatalogHost>,
    /// Suggested `[hosts.*]` tables.
    pub suggested_toml: String,
    /// Unified diff against the current `hosts.toml` (empty if identical).
    pub diff: String,
    pub written: bool,
}

/// Raw catalog files larger than this are refused.
const FILE_MAX: usize = 1024 * 1024;
const GH_TIMEOUT: Duration = Duration::from_secs(30);
const NOTES_MAX: usize = 300;

/// `buildwatch catalog sync [--write]`. Caches raw files under `paths.catalog_cache()`.
pub async fn sync(
    cfg: &CatalogCfg,
    current: &Config,
    paths: &Paths,
    write: bool,
) -> Result<SyncReport, CatalogError> {
    let gh = GhCli::login(cfg.gh_user.as_deref()).await?;
    sync_with(&gh, cfg, current, paths, write).await
}

/// `buildwatch catalog show`: the cached hosts from the last sync.
pub fn show(paths: &Paths) -> Result<Vec<CatalogHost>, CatalogError> {
    let raw = std::fs::read(paths.catalog_cache().join("INDEX.md"))?;
    parse_index(&String::from_utf8_lossy(&raw))
}

/// Parse the Hosts table out of INDEX.md: the first Markdown table after a heading that
/// mentions "host" (or, failing that, the first table with a host/name column).
pub fn parse_index(markdown: &str) -> Result<Vec<CatalogHost>, CatalogError> {
    let lines: Vec<&str> = markdown.lines().collect();
    let tables = find_tables(&lines);
    let chosen = tables
        .iter()
        .find(|t| t.heading.as_deref().is_some_and(|h| h.contains("host")))
        .or_else(|| tables.iter().find(|t| name_column(&t.header).is_some()))
        .ok_or_else(|| CatalogError::Parse("no Hosts table found".into()))?;

    let name_col = name_column(&chosen.header).unwrap_or(0);
    let os_col = chosen.header.iter().position(|h| is_os_header(h));
    let mut hosts = Vec::new();
    for row in &chosen.rows {
        let name = row.get(name_col).map(|c| clean_cell(c)).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let os = os_col.and_then(|i| row.get(i)).and_then(|c| parse_os(c));
        let notes: Vec<String> = row
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != name_col && Some(*i) != os_col)
            .filter_map(|(i, c)| {
                let c = clean_cell(c);
                if c.is_empty() {
                    return None;
                }
                Some(match chosen.header.get(i).map(|h| clean_cell(h)) {
                    Some(h) if !h.is_empty() => format!("{h}: {c}"),
                    _ => c,
                })
            })
            .collect();
        let os = if os.is_none() && os_col.is_none() {
            parse_os(&notes.join(" "))
        } else {
            os
        };
        hosts.push(CatalogHost {
            name,
            os,
            notes: truncate(&notes.join("; "), NOTES_MAX),
        });
    }
    if hosts.is_empty() {
        return Err(CatalogError::Parse("Hosts table has no rows".into()));
    }
    Ok(hosts)
}

/// Render suggested `hosts.toml` tables (placeholder-free; uses the catalog names).
pub fn suggest_hosts_toml(hosts: &[CatalogHost]) -> String {
    let mut s = String::new();
    for h in hosts {
        if !s.is_empty() {
            s.push('\n');
        }
        if HostId::new(h.name.as_str()).is_err() {
            s.push_str(&format!(
                "# skipped {:?}: not a valid host id ([A-Za-z0-9._:@-]{{1,64}})\n",
                comment_text(&h.name)
            ));
            continue;
        }
        s.push_str(&format!("[hosts.{}]\n", toml_key(&h.name)));
        if !h.notes.is_empty() {
            s.push_str(&format!("# {}\n", comment_text(&h.notes)));
        }
        s.push_str(&format!("ssh_alias = \"{}\"\n", h.name));
        match h.os {
            Some(os) => s.push_str(&format!("os = \"{}\"\n", os_str(os))),
            None => s.push_str("os = \"linux\"                      # not in the catalog; check\n"),
        }
        if h.os == Some(Os::Windows) {
            s.push_str("monitor_only = true\n");
        }
        if h.os == Some(Os::Macos) {
            let dirs: Vec<String> = crate::config::DEFAULT_MACOS_PATH_PREPEND
                .iter()
                .map(|d| format!("\"{d}\""))
                .collect();
            s.push_str(&format!("path_prepend = [{}]\n", dirs.join(", ")));
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// gh
// ---------------------------------------------------------------------------------------------

/// Fetches raw repository files. The real implementation shells out to `gh`; tests fake it.
#[async_trait]
trait Gh: Send + Sync {
    /// `gh api -H 'Accept: application/vnd.github.raw' <path>`.
    async fn api(&self, path: &str) -> Result<Vec<u8>, CatalogError>;
}

/// `gh` with an optional per-user token. `Secret`'s `Debug` keeps the token out of logs.
#[derive(Debug)]
struct GhCli {
    token: Option<Secret>,
}

impl GhCli {
    async fn login(gh_user: Option<&str>) -> Result<Self, CatalogError> {
        let token = match gh_user {
            None => None,
            Some(u) => {
                let out = run_gh(&["auth", "token", "--user", u], None).await?;
                let t = String::from_utf8_lossy(&out).trim().to_string();
                if t.is_empty() {
                    return Err(CatalogError::Gh(format!("no gh token for user {u}")));
                }
                Some(Secret::new(t))
            }
        };
        Ok(Self { token })
    }
}

#[async_trait]
impl Gh for GhCli {
    async fn api(&self, path: &str) -> Result<Vec<u8>, CatalogError> {
        run_gh(
            &["api", "-H", "Accept: application/vnd.github.raw", path],
            self.token.as_ref(),
        )
        .await
    }
}

/// Run `gh` with argv only; the token (if any) goes only into the child's `GH_TOKEN`.
async fn run_gh(args: &[&str], token: Option<&Secret>) -> Result<Vec<u8>, CatalogError> {
    let mut cmd = tokio::process::Command::new("gh");
    cmd.args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(t) = token {
        cmd.env("GH_TOKEN", t.expose());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| CatalogError::Gh(format!("cannot run gh: {e}")))?;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let work = async {
        let mut o = Vec::new();
        let mut e = Vec::new();
        let ro = async {
            if let Some(r) = out.as_mut() {
                let _ = r.take(FILE_MAX as u64 + 1).read_to_end(&mut o).await;
            }
        };
        let re = async {
            if let Some(r) = err.as_mut() {
                let _ = r.take(16 * 1024).read_to_end(&mut e).await;
            }
        };
        tokio::join!(ro, re);
        (child.wait().await, o, e)
    };
    let (status, o, e) = tokio::time::timeout(GH_TIMEOUT, work)
        .await
        .map_err(|_| CatalogError::Gh("gh timed out".into()))?;
    let status = status?;
    if !status.success() {
        let msg = String::from_utf8_lossy(&e);
        let line = msg
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        return Err(CatalogError::Gh(format!(
            "gh {} exited {}: {}",
            args.first().copied().unwrap_or(""),
            status.code().unwrap_or(-1),
            crate::redact::redact(&truncate(&crate::redact::strip_control(line), 300))
        )));
    }
    if o.len() > FILE_MAX {
        return Err(CatalogError::Gh("gh output exceeds 1 MiB".into()));
    }
    Ok(o)
}

// ---------------------------------------------------------------------------------------------
// sync
// ---------------------------------------------------------------------------------------------

async fn sync_with(
    gh: &dyn Gh,
    cfg: &CatalogCfg,
    current: &Config,
    paths: &Paths,
    write: bool,
) -> Result<SyncReport, CatalogError> {
    let repo = valid_repo(&cfg.repo)?;
    let index = gh.api(&format!("repos/{repo}/contents/INDEX.md")).await?;
    let hosts = parse_index(&String::from_utf8_lossy(&index))?;

    let cache = paths.catalog_cache();
    crate::fsutil::ensure_private_dir(&cache)?;
    crate::fsutil::write_private_atomic(&cache.join("INDEX.md"), &index)?;
    let host_dir = cache.join("hosts");
    crate::fsutil::ensure_private_dir(&host_dir)?;
    for h in &hosts {
        // Only identifiers reach a URL path or a file name.
        if HostId::new(h.name.as_str()).is_err() {
            continue;
        }
        match gh
            .api(&format!("repos/{repo}/contents/hosts/{}.txt", h.name))
            .await
        {
            Ok(raw) => crate::fsutil::write_private_atomic(
                &host_dir.join(format!("{}.txt", h.name)),
                &raw,
            )?,
            Err(e) => tracing::debug!(host = %h.name, error = %e, "no catalog survey file"),
        }
    }

    let suggested_toml = suggest_hosts_toml(&hosts);
    let hosts_file = paths.hosts_file();
    let current_text = match std::fs::read_to_string(&hosts_file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new_hosts: Vec<CatalogHost> = hosts
        .iter()
        .filter(|h| HostId::new(h.name.as_str()).is_ok_and(|id| !current.hosts.contains_key(&id)))
        .cloned()
        .collect();
    let proposed = if new_hosts.is_empty() {
        current_text.clone()
    } else {
        let mut p = current_text.clone();
        if !p.is_empty() {
            if !p.ends_with('\n') {
                p.push('\n');
            }
            p.push('\n');
        }
        p.push_str("# Added by `buildwatch catalog sync`; review before use.\n");
        p.push_str(&suggest_hosts_toml(&new_hosts));
        p
    };
    let diff = unified_diff(
        &current_text,
        &proposed,
        "hosts.toml",
        "hosts.toml (suggested)",
    );
    let mut written = false;
    if write && proposed != current_text {
        // Never write a file buildwatch itself would refuse to load.
        crate::config::load_from_str("", &proposed)
            .map_err(|e| CatalogError::Parse(format!("suggested hosts.toml is invalid: {e}")))?;
        if let Some(dir) = hosts_file.parent()
            && !dir.exists()
        {
            crate::fsutil::ensure_private_dir(dir)?;
        }
        crate::fsutil::write_private_atomic(&hosts_file, proposed.as_bytes())?;
        written = true;
    }
    Ok(SyncReport {
        hosts,
        suggested_toml,
        diff,
        written,
    })
}

fn valid_repo(repo: &str) -> Result<&str, CatalogError> {
    let ok = |p: &str| {
        !p.is_empty()
            && !p.starts_with(['-', '.'])
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    match repo.split_once('/') {
        Some((o, r)) if ok(o) && ok(r) => Ok(repo),
        _ => Err(CatalogError::Gh(
            "catalog.repo must be <owner>/<repo>".into(),
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Markdown table parsing
// ---------------------------------------------------------------------------------------------

struct Table {
    /// Lowercased text of the nearest heading above the table.
    heading: Option<String>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn find_tables(lines: &[&str]) -> Vec<Table> {
    let mut tables = Vec::new();
    let mut heading: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].trim();
        if l.starts_with('#') {
            heading = Some(l.trim_start_matches('#').trim().to_lowercase());
            i += 1;
            continue;
        }
        let is_sep = |s: &str| {
            let cells = split_row(s.trim());
            !cells.is_empty()
                && cells.iter().all(|c| {
                    let c = c.trim();
                    !c.is_empty() && c.contains('-') && c.chars().all(|ch| matches!(ch, '-' | ':'))
                })
        };
        if l.starts_with('|') && i + 1 < lines.len() && is_sep(lines[i + 1]) {
            let header = split_row(l);
            let mut rows = Vec::new();
            let mut j = i + 2;
            while j < lines.len() && lines[j].trim().starts_with('|') {
                rows.push(split_row(lines[j].trim()));
                j += 1;
            }
            tables.push(Table {
                heading: heading.clone(),
                header,
                rows,
            });
            i = j;
            continue;
        }
        i += 1;
    }
    tables
}

/// `| a | b \| c |` -> `["a", "b | c"]`.
fn split_row(line: &str) -> Vec<String> {
    let inner = line.strip_prefix('|').unwrap_or(line);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => cells.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn name_column(header: &[String]) -> Option<usize> {
    header.iter().position(|h| {
        let h = clean_cell(h).to_lowercase();
        matches!(
            h.as_str(),
            "host" | "hosts" | "hostname" | "name" | "alias" | "machine"
        ) || h.starts_with("host")
    })
}

fn is_os_header(h: &str) -> bool {
    let h = clean_cell(h).to_lowercase();
    h == "os" || h.starts_with("os ") || h.contains("platform") || h.contains("operating")
}

/// Strip Markdown decoration: links, code spans, emphasis, HTML tags; drop control characters.
fn clean_cell(c: &str) -> String {
    static LINK: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
    static TAG: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"<[^>]*>").unwrap());
    let s = LINK.replace_all(c, "$1");
    let s = TAG.replace_all(&s, "");
    let s: String = s
        .chars()
        .filter(|ch| !matches!(ch, '`' | '*'))
        .filter(|ch| !ch.is_control())
        .collect();
    s.trim().trim_matches('_').trim().to_string()
}

fn parse_os(s: &str) -> Option<Os> {
    let s = s.to_lowercase();
    let words: Vec<&str> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let any = |list: &[&str]| words.iter().any(|w| list.contains(w));
    if any(&["windows", "win", "win10", "win11", "win32", "win64"]) {
        Some(Os::Windows)
    } else if any(&["macos", "mac", "osx", "darwin", "macbook", "macmini"]) || s.contains("os x") {
        Some(Os::Macos)
    } else if any(&[
        "linux", "arch", "omarchy", "ubuntu", "debian", "fedora", "nixos", "centos", "rhel",
        "alpine", "manjaro", "opensuse",
    ]) {
        Some(Os::Linux)
    } else {
        None
    }
}

fn os_str(os: Os) -> &'static str {
    match os {
        Os::Linux => "linux",
        Os::Macos => "macos",
        Os::Windows => "windows",
    }
}

/// A TOML table key: bare if it can be, else a basic string (host ids have no quotes or `\`).
fn toml_key(name: &str) -> String {
    if name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        name.to_string()
    } else {
        format!("\"{name}\"")
    }
}

/// One comment line: no newlines or control characters.
fn comment_text(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push_str("...");
        t
    }
}

// ---------------------------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------------------------

/// Line-based unified diff with one hunk spanning both files (the files are small). Empty when
/// identical.
fn unified_diff(a: &str, b: &str, a_name: &str, b_name: &str) -> String {
    if a == b {
        return String::new();
    }
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    let mut out = format!("--- {a_name}\n+++ {b_name}\n");
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        usize::from(!a.is_empty()),
        a.len(),
        usize::from(!b.is_empty()),
        b.len()
    ));
    // Too big for an LCS table: show it as a replacement.
    if a.len().saturating_mul(b.len()) > 4_000_000 {
        a.iter().for_each(|l| out.push_str(&format!("-{l}\n")));
        b.iter().for_each(|l| out.push_str(&format!("+{l}\n")));
        return out;
    }
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push_str(&format!(" {}\n", a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push_str(&format!("-{}\n", a[i]));
            i += 1;
        } else {
            out.push_str(&format!("+{}\n", b[j]));
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Default)]
    struct FakeGh {
        files: BTreeMap<String, Vec<u8>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Gh for FakeGh {
        async fn api(&self, path: &str) -> Result<Vec<u8>, CatalogError> {
            self.calls.lock().unwrap().push(path.to_string());
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| CatalogError::Gh(format!("404 {path}")))
        }
    }

    const INDEX: &str = "# Catalog\n\n## Hosts\n\n| Host | OS | Role |\n|---|---|---|\n\
        | [buildbox](hosts/buildbox.txt) | Arch Linux | builds |\n\
        | mac | macOS 15 | VMs |\n| winarm | Windows 11 ARM64 | |\n";

    fn setup() -> (tempfile::TempDir, Paths, FakeGh, CatalogCfg) {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path().join("cfg"), t.path().join("state"));
        let mut gh = FakeGh::default();
        gh.files.insert(
            "repos/o/build-tooling/contents/INDEX.md".into(),
            INDEX.as_bytes().to_vec(),
        );
        gh.files.insert(
            "repos/o/build-tooling/contents/hosts/mac.txt".into(),
            b"survey".to_vec(),
        );
        let cfg = CatalogCfg {
            repo: "o/build-tooling".into(),
            gh_user: None,
        };
        (t, paths, gh, cfg)
    }

    #[tokio::test]
    async fn sync_suggests_caches_and_only_writes_when_asked() {
        let (_t, paths, gh, cfg) = setup();
        let r = sync_with(&gh, &cfg, &Config::default(), &paths, false)
            .await
            .unwrap();
        assert_eq!(r.hosts.len(), 3);
        assert!(!r.written);
        assert!(!paths.hosts_file().exists());
        assert!(r.diff.contains("+[hosts.buildbox]"));
        assert!(r.diff.contains("+os = \"windows\""));
        assert_eq!(
            std::fs::read_to_string(paths.catalog_cache().join("INDEX.md")).unwrap(),
            INDEX
        );
        assert_eq!(
            std::fs::read_to_string(paths.catalog_cache().join("hosts/mac.txt")).unwrap(),
            "survey"
        );
        assert_eq!(show(&paths).unwrap(), r.hosts);

        let r = sync_with(&gh, &cfg, &Config::default(), &paths, true)
            .await
            .unwrap();
        assert!(r.written);
        let written = std::fs::read_to_string(paths.hosts_file()).unwrap();
        let cfg_now = crate::config::load_from_str("", &written).unwrap();
        assert_eq!(cfg_now.hosts.len(), 3);
        assert!(!crate::fsutil::is_group_or_world_accessible(&paths.hosts_file()).unwrap());

        // Second sync: every host already present, nothing to add.
        let r = sync_with(&gh, &cfg, &cfg_now, &paths, true).await.unwrap();
        assert!(r.diff.is_empty());
        assert!(!r.written);
    }

    #[tokio::test]
    async fn existing_hosts_are_kept() {
        let (_t, paths, gh, cfg) = setup();
        crate::fsutil::ensure_private_dir(&paths.config_dir).unwrap();
        let existing = "[hosts.mac]\nssh_alias = \"my-mac\"\nos = \"macos\"\n";
        crate::fsutil::write_private_atomic(&paths.hosts_file(), existing.as_bytes()).unwrap();
        let current = crate::config::load_from_str("", existing).unwrap();
        let r = sync_with(&gh, &cfg, &current, &paths, true).await.unwrap();
        let written = std::fs::read_to_string(paths.hosts_file()).unwrap();
        assert!(written.starts_with(existing));
        assert!(
            !r.diff
                .lines()
                .any(|l| l.starts_with('-') && !l.starts_with("---")),
            "no removals:\n{}",
            r.diff
        );
        let now = crate::config::load_from_str("", &written).unwrap();
        assert_eq!(
            now.hosts[&HostId::new("mac").unwrap()].ssh_alias.as_deref(),
            Some("my-mac")
        );
    }

    #[test]
    fn token_is_not_in_debug() {
        let gh = GhCli {
            token: Some(Secret::new("gho_supersecret".into())),
        };
        let d = format!("{gh:?}");
        assert!(!d.contains("supersecret"), "{d}");
    }

    #[test]
    fn diff_shapes() {
        assert_eq!(unified_diff("a\n", "a\n", "x", "y"), "");
        assert_eq!(
            unified_diff("a\nb\n", "a\nc\n", "x", "y"),
            "--- x\n+++ y\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n"
        );
    }
}
