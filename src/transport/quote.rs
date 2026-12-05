//! Remote quoting: the only place a remote command string is built (docs/PLAN.md section 3).
//! Owned by WP1.
//!
//! ssh joins its remote arguments into one string for the remote shell, so this module is a
//! security boundary. Every word is quoted; nothing from `RemoteCmd` is ever spliced in raw.
//!
//! Unix hosts assume a POSIX-compatible login shell (sh, bash, zsh, dash). Windows hosts run
//! whatever OpenSSH's default shell is (cmd.exe or PowerShell); the rendered string only contains
//! characters that both treat literally (`powershell`, flags and base64).

use base64::Engine as _;

use super::{RemoteCmd, TransportError};
use crate::config::HostCfg;
use crate::model::Os;

/// Render `cmd` as the single string ssh passes to the remote shell.
///
/// - Unix hosts: `cd <cwd> && env K=V ... <argv>` with POSIX single-quote escaping; a leading
///   `~/` becomes `"$HOME"/'<rest>'`.
/// - Windows hosts: a PowerShell script encoded as `powershell -NoProfile -NonInteractive
///   -EncodedCommand <UTF-16LE base64>`. Exception: a bare PowerShell invocation (argv[0] is
///   `powershell`/`pwsh`, no cwd/env, every word made only of `[A-Za-z0-9._-]`) is passed as is,
///   so `powershell -NoProfile -Command -` can read the probe script from ssh's stdin.
///
/// Errors (`TransportError::Quote`) on an empty argv, NUL bytes, or bad env keys.
pub fn remote_argv(os: Os, cmd: &RemoteCmd) -> Result<String, TransportError> {
    validate(cmd)?;
    if os.is_unix() {
        Ok(render_sh(cmd))
    } else if let Some(direct) = direct_powershell(cmd) {
        Ok(direct)
    } else {
        Ok(format!(
            "powershell -NoProfile -NonInteractive -EncodedCommand {}",
            ps_encode(&render_ps(cmd))
        ))
    }
}

/// `remote_argv` for `host`, with `host.path_prepend` put in front of the remote `PATH` on Unix
/// hosts: `PATH='<a>':'<b>':"$PATH"; export PATH; <command>`. Each entry is quoted like any
/// other word (a leading `~/` is the remote home); the remote `PATH` itself is kept, after
/// them. Windows hosts ignore `path_prepend` (config validation rejects it there). Every ssh
/// command goes through this, so probes, jobs, session and VM commands all see the same PATH.
pub fn host_remote_argv(host: &HostCfg, cmd: &RemoteCmd) -> Result<String, TransportError> {
    let rendered = remote_argv(host.os, cmd)?;
    if !host.os.is_unix() || host.path_prepend.is_empty() {
        return Ok(rendered);
    }
    let mut s = String::from("PATH=");
    for p in &host.path_prepend {
        if p.is_empty() || p.contains(['\0', ':']) {
            return Err(quote_err("path_prepend entry is empty or holds ':' or NUL"));
        }
        s.push_str(&sh_word(p));
        s.push(':');
    }
    s.push_str("\"$PATH\"; export PATH; ");
    s.push_str(&rendered);
    Ok(s)
}

/// POSIX single-quote one word: `it's` -> `'it'\''s'`.
pub fn sh_quote(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('\'');
    for c in word.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// PowerShell single-quote one word (`'` doubled). PowerShell also treats the typographic
/// single quotes U+2018..U+201B as quote characters, so those are doubled too.
pub fn ps_quote(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('\'');
    for c in word.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// `-EncodedCommand` payload: UTF-16LE, base64.
pub fn ps_encode(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn quote_err(msg: impl Into<String>) -> TransportError {
    TransportError::Quote(msg.into())
}

fn validate(cmd: &RemoteCmd) -> Result<(), TransportError> {
    if cmd.argv.is_empty() {
        return Err(quote_err("empty argv"));
    }
    if cmd.argv[0].is_empty() {
        return Err(quote_err("empty program name"));
    }
    let nul = |s: &str| s.contains('\0');
    if cmd.argv.iter().any(|a| nul(a)) {
        return Err(quote_err("NUL byte in argv"));
    }
    if let Some(c) = &cmd.cwd
        && (c.is_empty() || nul(c))
    {
        return Err(quote_err("empty cwd or NUL byte in cwd"));
    }
    for (k, v) in &cmd.env {
        if !valid_env_key(k) {
            return Err(quote_err(format!(
                "bad env key {:?}",
                k.chars().take(64).collect::<String>()
            )));
        }
        if nul(v) {
            return Err(quote_err(format!("NUL byte in env value of {k}")));
        }
    }
    if !cmd.env.is_empty() && (cmd.argv[0].contains('=') || cmd.argv[0].starts_with('-')) {
        // `env` would read it as an assignment or an option.
        return Err(quote_err(
            "program name starts with '-' or contains '=' (with env)",
        ));
    }
    Ok(())
}

/// `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn valid_env_key(k: &str) -> bool {
    let mut b = k.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// One sh word; a leading `~/` is the remote home.
fn sh_word(w: &str) -> String {
    match w.strip_prefix("~/") {
        Some("") => "\"$HOME\"/".to_string(),
        Some(rest) => format!("\"$HOME\"/{}", sh_quote(rest)),
        None => sh_quote(w),
    }
}

fn render_sh(cmd: &RemoteCmd) -> String {
    let mut s = String::new();
    if let Some(cwd) = &cmd.cwd {
        s.push_str("cd ");
        s.push_str(&sh_word(cwd));
        s.push_str(" && ");
    }
    if !cmd.env.is_empty() {
        s.push_str("env");
        for (k, v) in &cmd.env {
            s.push(' ');
            s.push_str(k);
            s.push('=');
            s.push_str(&sh_quote(v));
        }
        s.push(' ');
    }
    let words: Vec<String> = cmd.argv.iter().map(|a| sh_word(a)).collect();
    s.push_str(&words.join(" "));
    s
}

/// One PowerShell expression; a leading `~/` is the remote home.
fn ps_word(w: &str) -> String {
    match w.strip_prefix("~/") {
        Some("") => "$env:USERPROFILE".to_string(),
        Some(rest) => format!(
            "(Join-Path $env:USERPROFILE {})",
            ps_quote(&rest.replace('/', "\\"))
        ),
        None => ps_quote(w),
    }
}

fn render_ps(cmd: &RemoteCmd) -> String {
    let mut s = String::from("$ErrorActionPreference = 'Stop'\n");
    if let Some(cwd) = &cmd.cwd {
        s.push_str(&format!("Set-Location -LiteralPath {}\n", ps_word(cwd)));
    }
    for (k, v) in &cmd.env {
        // Keys are validated, so `$env:K` needs no quoting.
        s.push_str(&format!("$env:{k} = {}\n", ps_quote(v)));
    }
    s.push_str("$global:LASTEXITCODE = 0\n& ");
    let words: Vec<String> = cmd.argv.iter().map(|a| ps_word(a)).collect();
    s.push_str(&words.join(" "));
    s.push_str("\nexit $LASTEXITCODE\n");
    s
}

fn direct_powershell(cmd: &RemoteCmd) -> Option<String> {
    let prog = cmd.argv[0].to_ascii_lowercase();
    let is_ps = matches!(
        prog.as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    );
    let safe = |w: &String| {
        w.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    };
    (is_ps && cmd.cwd.is_none() && cmd.env.is_empty() && cmd.argv.iter().all(safe))
        .then(|| cmd.argv.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_prepend_prefixes_unix_commands() {
        use crate::model::HostId;
        let cmd = RemoteCmd::new(["tart", "list"]);
        let mut h = HostCfg::new(HostId::new("m").unwrap(), Os::Macos);
        assert_eq!(
            host_remote_argv(&h, &cmd).unwrap(),
            "PATH='/opt/homebrew/bin':'/opt/homebrew/sbin':'/usr/local/bin':\"$PATH\"; \
             export PATH; 'tart' 'list'"
        );
        h.path_prepend = vec!["~/bin".into()];
        assert_eq!(
            host_remote_argv(&h, &cmd).unwrap(),
            "PATH=\"$HOME\"/'bin':\"$PATH\"; export PATH; 'tart' 'list'"
        );
        h.path_prepend = vec!["/a:/b".into()];
        assert!(host_remote_argv(&h, &cmd).is_err());
        h.path_prepend.clear();
        assert_eq!(host_remote_argv(&h, &cmd).unwrap(), "'tart' 'list'");
        let mut w = HostCfg::new(HostId::new("w").unwrap(), Os::Windows);
        w.path_prepend = vec!["/x".into()];
        assert_eq!(
            host_remote_argv(&w, &cmd).unwrap(),
            remote_argv(Os::Windows, &cmd).unwrap(),
            "Windows ignores path_prepend"
        );
    }

    #[test]
    fn sh_quoting() {
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
        let c = RemoteCmd::new(["ls", "-l", "a b", "~/x y"])
            .with_cwd("~/src/repo")
            .with_env("CARGO_BUILD_JOBS", "4");
        assert_eq!(
            remote_argv(Os::Linux, &c).unwrap(),
            r#"cd "$HOME"/'src/repo' && env CARGO_BUILD_JOBS='4' 'ls' '-l' 'a b' "$HOME"/'x y'"#
        );
    }

    #[test]
    fn rejects() {
        let e = |c: RemoteCmd| remote_argv(Os::Linux, &c).unwrap_err();
        assert!(matches!(e(RemoteCmd::default()), TransportError::Quote(_)));
        assert!(matches!(
            e(RemoteCmd::new(["a\0b"])),
            TransportError::Quote(_)
        ));
        assert!(matches!(
            e(RemoteCmd::new(["x"]).with_env("A B", "1")),
            TransportError::Quote(_)
        ));
        assert!(matches!(
            e(RemoteCmd::new(["X=1"]).with_env("A", "1")),
            TransportError::Quote(_)
        ));
        assert!(matches!(
            e(RemoteCmd::new(["x"]).with_cwd("")),
            TransportError::Quote(_)
        ));
    }

    #[test]
    fn powershell() {
        assert_eq!(ps_quote("it's \u{2019}x"), "'it''s \u{2019}\u{2019}x'");
        assert_eq!(ps_encode("a"), "YQA=");
        let probe = RemoteCmd::new(["powershell", "-NoProfile", "-Command", "-"]);
        assert_eq!(
            remote_argv(Os::Windows, &probe).unwrap(),
            "powershell -NoProfile -Command -"
        );
        let c = RemoteCmd::new(["tart", "list; rm"]).with_cwd("~/w");
        let s = remote_argv(Os::Windows, &c).unwrap();
        let b64 = s
            .strip_prefix("powershell -NoProfile -NonInteractive -EncodedCommand ")
            .unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let utf16: Vec<u16> = bytes
            .chunks(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        let script = String::from_utf16(&utf16).unwrap();
        assert!(script.contains("Set-Location -LiteralPath (Join-Path $env:USERPROFILE 'w')"));
        assert!(script.contains("& 'tart' 'list; rm'"));
    }
}
