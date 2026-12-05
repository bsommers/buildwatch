//! Redaction and display sanitizing for untrusted remote text (docs/PLAN.md sections 5 and 7).
//! Owned by WP0; used by the probe parsers (WP3, WP4), sessions (WP5) and front ends.

use std::sync::LazyLock;

use regex::Regex;

use crate::model::limits::SUMMARY_MAX;

const MASK: &str = "***";

static FLAG_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    // --token X, --token=X, --password X, --password=X (also -p style is left alone).
    Regex::new(r"(?i)(--(?:token|password|passwd|secret|api-key)(?:=|\s+))(\S+)").unwrap()
});
static ENV_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    // FOO_TOKEN=x, FOO_KEY=x, TOKEN=x, also _SECRET and _PASSWORD.
    Regex::new(r"(?i)\b([A-Z0-9_]*(?:TOKEN|KEY|SECRET|PASSWORD))=(\S+)").unwrap()
});
static URL_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)[^/\s@]+@").unwrap());

/// Mask secrets in a command line (`--token`, `--password`, `*_TOKEN=`, `*_KEY=`, URL userinfo).
pub fn redact(s: &str) -> String {
    let s = FLAG_VALUE.replace_all(s, format!("${{1}}{MASK}"));
    let s = ENV_ASSIGN.replace_all(&s, format!("${{1}}={MASK}"));
    let s = URL_USERINFO.replace_all(&s, format!("${{1}}{MASK}@"));
    s.into_owned()
}

/// Display summary of an argv string: control characters stripped, secrets masked, truncated to
/// `SUMMARY_MAX` chars (with a trailing `...` when cut).
pub fn summarize_argv(args: &str) -> String {
    let clean = strip_control(args);
    let red = redact(&clean);
    truncate_chars(&red, SUMMARY_MAX)
}

/// Remove control characters (C0, DEL, C1), keeping `\n` and `\t`. Use before showing any remote
/// text in the TUI; the web page additionally HTML-escapes.
pub fn strip_control(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

/// Truncate to at most `max` chars; the result ends in `...` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secrets() {
        let r = redact("gh --token abc123 --password=hunter2 cmd");
        assert!(!r.contains("abc123") && !r.contains("hunter2"), "{r}");
        let r = redact("GH_TOKEN=ghp_x AWS_SECRET_ACCESS_KEY=y cargo build");
        assert!(!r.contains("ghp_x") && !r.contains("=y "), "{r}");
        assert!(r.ends_with("cargo build"));
        let r = redact("git clone https://user:pw@example.com/r.git");
        assert_eq!(r, "git clone https://***@example.com/r.git");
        assert_eq!(redact("cargo build --release"), "cargo build --release");
    }

    #[test]
    fn strips_and_truncates() {
        assert_eq!(strip_control("a\x1b[31mb\x07\tc\n"), "a[31mb\tc\n");
        let long = "x".repeat(500);
        let s = summarize_argv(&long);
        assert_eq!(s.chars().count(), SUMMARY_MAX);
        assert!(s.ends_with("..."));
        assert_eq!(truncate_chars("héllo", 10), "héllo");
    }
}
