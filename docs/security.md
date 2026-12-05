# Security model

buildwatch can run commands on your machines, so its boundaries matter. This page lists what it
trusts, what it does not, and how each boundary is enforced in the code.

## Trust boundaries

```
 you (local user) ---- config files (0600) ----+
                                               v
 browser (loopback) --[guard: Host, Origin,   buildwatch process --[ssh argv, quoted]--> hosts
                       CSRF, CSP]------------>   |                                         |
                                                 +-- state dir (0700/0600)                 |
                                                 <-- probe output, logs (untrusted) -------+
```

| Party | Trusted for | Not trusted for |
|---|---|---|
| Local user and config files | Which hosts, recipes and repos exist | n/a (same user) |
| ssh / `~/.ssh/config` | Authentication, host keys, ProxyJump | buildwatch never stores keys or passwords |
| Remote hosts | Running recipes you configured | Their output: sizes are capped and text is sanitized before display |
| Browser | Requests from the page buildwatch served | Other sites (DNS rebinding, CSRF) |
| `gh` CLI | Fetching the catalog | The token is never stored or logged |

## Command execution

- **No free text becomes a command.** The CLI, TUI and web can only name recipes, repos,
  adapters, VMs and sessions that exist in config or in the current snapshot. Recipes are argv
  lists from `config.toml`; `{repo}` is the only template and resolves to a configured path.
- **Local processes** (`ssh`, `gh`, exporters) are spawned with argv, never through a shell.
- **Remote commands** go through `transport::quote` only: POSIX single-quote escaping for `sh`,
  `-EncodedCommand` (UTF-16LE base64) for PowerShell. Proptests round-trip arbitrary argv through
  a real `sh -c`.
- **Identifiers** that reach a remote command (session names, VM names, job ids, recipe names)
  must match `^[A-Za-z0-9._:@-]{1,64}$` before quoting.
- **The probe** is a static script embedded in the binary and sent on stdin; it contains no
  interpolated values and writes nothing on the host.
- **Destructive operations are absent**: no VM destroy/delete/reset/rebuild code path.
- **Kill and cancel** act only on pids and process groups the latest probe attributed to that
  session or job, re-checked on the host (pid start time must match) right before each signal.
  Interactive kills ask for confirmation unless `--yes`.

## Web server

- Binds loopback only in v0.1; any other address is refused at config load and at `serve`.
- Every request: the `Host` header must name the bind address (blocks DNS rebinding).
- `/api` requests: a present `Origin` must be ours; `Sec-Fetch-Site` must not be cross-site or
  same-site.
- Every POST: `Origin` is required and must match, and `X-CSRF-Token` must equal a per-process
  random token embedded in the served page (constant-time comparison).
- Responses carry a strict CSP (`default-src 'none'; script-src 'self'; ...`,
  `frame-ancestors 'none'`), `nosniff`, no referrer, no caching. Request bodies are size-limited.
- The page sets untrusted text only through `textContent` and text nodes, never as HTML.
- Bearer-token auth for non-loopback binds (`token new`, `0600`, at least 32 random bytes,
  constant-time compare) is implemented for the token file but non-loopback binds stay disabled.

## Secrets and privacy

- Host names, users and paths live only in the untracked `hosts.toml`; `.gitignore` blocks
  `*.local.toml` and `release.local.env` in the repo.
- Config files and the token file must not be group- or world-readable.
- The `gh` token exists only in the `gh` child's `GH_TOKEN`; `Secret` values never appear in
  `Debug`/`Display`.
- Command lines shown in the UI are truncated to 200 characters and redacted (`--token`,
  `--password`, `*_TOKEN=`, `*_KEY=`, URL userinfo).
- Claude session files are read for listed metadata fields only; `*.key` files and the
  messaging socket are never read; transcripts are only `stat`ed for their mtime.
- `/api/recipes` and `/api/config/hosts` return names only, never paths or users.
- `probe --record` replaces host names, user names and home paths before writing fixtures.

## Local state

The state directory is `0700`; files are written `0600` with atomic renames. The job-owner
socket `jobs.sock` is `0600` and checks the peer uid. ControlMaster sockets live in
`<state>/cm/` (`0700`); `doctor` warns if that directory is accessible by others.

## Untrusted remote output

Probe output is capped at 1 MiB and log chunks at 256 KiB. Control characters and escape
sequences are stripped before display in the TUI and escaped in the web page, so a hostile
build log cannot drive your terminal.

## Reporting

Please report security issues privately through the repository's GitHub security advisories
rather than a public issue.
