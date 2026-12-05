# buildwatch: design and implementation plan

Status: built (v0.1.0); as-built notes below each section. Working name; rename freely (the crate name and binary name are the
only places it appears in code).

## 1. Goal and scope

One Rust binary that watches and drives a few build machines from a Linux workstation:

1. **Monitor**: host up or down, load, memory, disk; VMs; running builds and verifies (`cargo`,
   `scripts/verify.sh`, `flock` queues); tmux sessions; Claude Code sessions, local and remote.
2. **VM lifecycle** through the existing tools: lin-devvm, win-devvm, Tart, cvm, gha-vm-runners.
3. **Build dispatch**: start or cancel builds and verifies on a chosen host, one verify at a time
   per host, tail logs.
4. **Session control**: list, attach to and kill remote tmux and Claude Code sessions.

Interfaces: clap CLI, ratatui TUI, axum web server with an embedded static page (no Node build).
Cross-builds for Linux, macOS and Windows.

Machines (names used in docs and examples; real names live only in the untracked hosts file):

| Alias | What | Notes |
|---|---|---|
| `desktop` | Linux workstation, where buildwatch runs | buildwatch writes only small state files here, never build output or copied logs |
| `buildbox` | Linux build host over SSH | May be intermittently reachable |
| `mac` | Apple Silicon Mac | Windows ARM64 guest (win-devvm), Tart VMs |
| `winx64` | Windows x64 | OpenSSH server, PowerShell |
| `winarm` | Windows guest VM on `mac` | Reached through `mac` (ProxyJump) |

Out of scope for v1: destructive VM operations (destroy, reset, rollback), remote file browsing,
a browser terminal for attach, multi-user access, and anything that needs root.

## 2. Architecture

**Recommendation: agentless over SSH, using the system `ssh` client with ControlMaster.** Defer
the optional agent; design so it can be added without changing the collectors.

Reasons:
- Nothing to install, upgrade or secure on each machine, some of them guest VMs. SSH already
  works everywhere and already carries the user's keys, `~/.ssh/config` and `known_hosts`.
- Reachability may be intermittent. A resident agent does not fix that: the desktop still has to reach
  it. Short-lived probes over a reused connection degrade cleanly; a stale agent channel does not.
- With ControlMaster, a probe costs one multiplexed channel (about 10 to 30 ms), so batching all
  readings into one remote script per tick is cheap enough for 10 to 60 second polling.
- The system `ssh` honours ProxyJump, IdentityFile, agent forwarding policy and host-key checks
  exactly as the user's shell does. An embedded SSH library (russh) would duplicate all of that
  and still lack ControlMaster.

Costs accepted: one `ssh` process per probe; parsing text output; on a Windows *client* OpenSSH has
no ControlMaster, so buildwatch running on Windows opens a connection per probe (acceptable, and
the desktop is the normal client).

Later agent (not v1): the same binary run remotely as `buildwatch probe --json`, pushed by
`buildwatch agent install <host>`. It would replace the shell probe script with typed JSON output
over the same SSH transport; no new port, no new auth. Worth it only if parsing the probe output
turns out to be fragile on some host.

```
            +----------------------------- buildwatch (desktop) -----------------------------+
 CLI ------>|  commands --+                                                                  |
 TUI ------>|             +--> Core: Collector (per-host task) --> Snapshot store --+--> events|
 Web/JSON ->|  axum ------+          JobQueue (per host, per class)   VmAdapters    |  (bcast) |
            |                         \           |                       /           |          |
            |                          +---- Transport trait (SshTransport | Fake) ---+          |
            +------------------------------------|-------------------------------------------+
                                                 | ssh -o BatchMode=yes -o ControlMaster=auto
                                   buildbox / mac / winx64 / winarm (via mac)
```

All three front ends call the same `Core` API (`core.hosts()`, `core.submit_job(...)`,
`core.vm_action(...)`, `core.kill_session(...)`). No front end talks to `Transport` directly.

## 3. Transport

```rust
#[async_trait]
pub trait Transport: Send + Sync {
    /// Run argv on host. argv is quoted for the remote shell by quote::remote_argv; never joined raw.
    async fn exec(&self, host: &HostCfg, cmd: &RemoteCmd, timeout: Duration) -> Result<Output, TransportError>;
    /// Run with a stdin payload (the probe script is sent this way: `sh -s` / `powershell -Command -`).
    async fn exec_stdin(&self, host: &HostCfg, cmd: &RemoteCmd, stdin: &[u8], timeout: Duration) -> Result<Output, TransportError>;
    /// Interactive attach: replaces or waits on a `ssh -t` child; TUI suspends around it.
    fn interactive(&self, host: &HostCfg, cmd: &RemoteCmd) -> Result<std::process::ExitStatus, TransportError>;
}
```

`SshTransport` spawns `ssh` via `tokio::process::Command` with argv only:
`-o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=10 -o ServerAliveCountMax=2
-o ControlMaster=auto -o ControlPath=<state>/cm/%C -o ControlPersist=120 <ssh_alias> -- <quoted argv>`.
The control socket directory is created `0700`. Per-host options (`ssh_alias`, `proxy_jump`,
`ssh_args`) come from config; buildwatch never stores keys.

SSH joins remote argv into one string for the remote shell, so remote quoting is a real boundary.
`quote::remote_argv` is the only function that builds that string: POSIX single-quote escaping for
`sh` hosts, and a separate PowerShell encoder (`-EncodedCommand`, UTF-16LE base64) for Windows hosts.
Identifiers that reach a remote command (session names, VM names, job ids, recipe names) must also
match `^[A-Za-z0-9._:@-]{1,64}$` before quoting. Free text from the web UI or CLI never becomes a
command; only config-defined recipes and adapter operations do.

Failure policy: a host has one in-flight probe at a time. On a connect failure or timeout, back off
15 s, 30 s, 60 s, 120 s, capped at 300 s, with +/-20 % jitter; one success resets it. No retry loop
inside a tick. `ssh -O check` is not used for liveness (it lies after a network change); the probe
itself is the liveness test.

## 4. Collector model and polling

One tokio task per host. Each tick runs one batched probe script that prints sections:

```
@@bw section=metrics v=1
...
@@bw section=procs v=1
...
```

The script is a static asset embedded with `include_str!` (`probe/unix.sh`, `probe/windows.ps1`)
and sent on stdin; it contains no interpolated values. Each section has a parser with recorded
fixtures. A section that fails to parse is marked `error` without failing the others.

| Reading | Default interval | Source (Unix / Windows) |
|---|---|---|
| Reachability + metrics (load, cpus, mem, disks) | 15 s | `/proc/loadavg`, `/proc/meminfo`, `df -P`; macOS `sysctl`, `vm_stat`; Windows `Get-CimInstance` |
| Builds / verifies / flock holders | 10 s while any are running, else 30 s | `ps -eo pid,ppid,pgid,etimes,args` filtered for `cargo`, `rustc`, `verify.sh`, `flock`; configured lock files via `/proc/locks` or `lsof` |
| tmux sessions | 30 s | `tmux list-sessions -F` and `list-panes -a -F '#{session_name} #{pane_pid} ...'` |
| Claude Code sessions | 30 s | section 8 |
| VMs | 60 s | adapters (section 9), run as separate commands, not in the batch |
| Jobs started by buildwatch | 5 s while running | `<jobdir>/{state,exit}` on the host (section 10) |
| Host catalog | on demand (`catalog sync`) | a GitHub catalog repo (section 6) |

Intervals are per host in config. Each reading carries `observed_at`; front ends show it as stale
after 3 intervals and as unknown after the host goes down (`Core::freshness`). Polling pauses for
hosts marked `enabled = false`, and background polling pauses when no front-end client has been
attached for 5 minutes (`collector::CLIENT_IDLE`): the TUI holds a `Core::client_attached()` guard
for its lifetime and the web server one per open page (SSE stream), so `serve` with no browser
open stops probing 5 minutes after the last page closed (and 5 minutes after startup if none
opened) and resumes as soon as one attaches. CLI one-shots do not attach; `refresh` always probes.

## 5. Data model (`src/model.rs`, serde, all front ends share it)

```rust
struct Snapshot { hosts: BTreeMap<HostId, HostView>, jobs: Vec<Job>, generated_at: Timestamp }
struct HostView { id: HostId, os: Os, reach: Reach, metrics: Section<Metrics>,
                  builds: Section<Vec<BuildProc>>, tmux: Section<Vec<TmuxSession>>,
                  claude: Section<Vec<ClaudeSession>>, vms: Section<Vec<Vm>> }
enum Reach { Up { rtt_ms: u32 }, Down { since: Timestamp, error: String, next_try: Timestamp }, Unknown }
struct Section<T> { value: Option<T>, observed_at: Option<Timestamp>, error: Option<String> }
struct Metrics { load: [f32; 3], cpus: u16, mem_total: u64, mem_avail: u64, disks: Vec<Disk> }
struct BuildProc { kind: BuildKind /* Cargo|Verify|Flock|Script */, pid: u32, pgid: u32,
                   cwd: Option<String>, elapsed_s: u64, summary: String /* redacted argv */ }
struct TmuxSession { name: String, windows: u16, attached: bool, created: Timestamp }
struct ClaudeSession { pid: u32, session_id: String, name: Option<String>, cwd: String,
                       status: Option<String>, started: Timestamp, updated: Option<Timestamp>,
                       version: Option<String>, tmux: Option<String> /* "sess:win.pane" */ }
struct Vm { adapter: AdapterId, name: String, state: VmState, caps: VmCaps, detail: Option<String> }
struct Job { id: JobId, host: HostId, recipe: String, class: JobClass /* Verify|Build|Other */,
             state: JobState, queued_at, started_at, ended_at: Option<Timestamp>,
             exit_code: Option<i32>, remote_dir: String }
enum JobState { Queued, Starting, Running, Succeeded, Failed, Cancelling, Cancelled, Lost }
```

Changes are published as `Event::{HostUpdated(HostView), JobUpdated(Job)}` on a
`tokio::sync::broadcast` channel; the TUI redraws on it and the web page receives it over SSE.
Argv shown in `summary` is truncated to 200 chars and passed through a redactor that masks
`--token`, `--password`, `*_TOKEN=`, `*_KEY=` and URL userinfo.

## 6. Configuration (TOML)

Two files, both under `~/.config/buildwatch/` (`%APPDATA%\buildwatch\` on Windows):

- `config.toml`: behaviour, recipes, integrations. A tracked `config.example.toml` documents it.
- `hosts.toml`: real host names, SSH aliases, users, paths. Never tracked; `.gitignore` also blocks
  `*.local.toml` in the repo for anyone who keeps one there. `buildwatch config check` warns if
  either file is group- or world-readable.

```toml
# hosts.toml (example with placeholder names)
[hosts.buildbox]
ssh_alias = "buildbox"            # a Host entry in ~/.ssh/config; or host/user/port below
os = "linux"
poll = { metrics = "15s", builds = "10s", sessions = "30s", vms = "60s" }
verify_lock = "~/verify.lock"     # default; shared with manual `flock $HOME/verify.lock` verifies
build_slots = 2
vm_adapters = ["lin-devvm", "cvm", "gha-vm-runners"]
lin_devvm_dir = "~/src/lin-devvm"

[hosts.mac]
ssh_alias = "mac"
os = "macos"
vm_adapters = ["win-devvm", "tart", "cvm"]
win_devvm_dir = "~/src/win-devvm"

[hosts.winarm]
ssh_alias = "winarm"
proxy_jump = "mac"
os = "windows"
monitor_only = true
```

```toml
# config.toml
[recipes.verify]
class = "verify"                     # serialized per host
cwd = "{repo}"                       # {repo} must be a configured repo path, not free text
argv = ["scripts/verify.sh"]
env = { CARGO_BUILD_JOBS = "4" }

[recipes.release-build]
class = "build"
argv = ["cargo", "build", "--release"]

[repos]
myproject = { buildbox = "~/src/myproject", mac = "~/src/myproject" }

[web]
bind = "127.0.0.1:8792"
token_file = "~/.config/buildwatch/token"   # required for any non-loopback bind

[catalog]
repo = "<owner>/<catalog-repo>"       # read-only
gh_user = "<github user>"             # token via `gh auth token --user`, never stored or logged

[export.build_tracker]                # optional, off by default
enabled = false
track_py = "~/src/build-tracker/track.py"
dir = "~/.local/state/buildwatch/tracker"
```

Host catalog reuse: `buildwatch catalog sync` runs `gh api repos/<repo>/contents/INDEX.md` and
`.../hosts/<name>.txt` (argv, token passed only in the child's `GH_TOKEN` env), parses the Hosts
table, and prints suggested `hosts.toml` entries plus a diff against the current file. It never
writes `hosts.toml` without `--write`, and caches the raw files under the state dir for the host
detail screen's "last survey" panel.

## 7. Security

- Web server binds `127.0.0.1` by default. A non-loopback bind refuses to start unless a token file
  exists with mode `0600` and at least 32 random bytes; `buildwatch token new` creates it.
- Auth: `Authorization: Bearer <token>` compared in constant time, on every `/api` route when the
  bind is non-loopback. On loopback, GET is open, and every POST also requires the per-process
  CSRF token embedded in the served page. All requests check `Host` against the bind address to
  block DNS rebinding, and POSTs check `Origin`.
- No shell injection: every local process is spawned with argv; remote commands go through
  `quote::remote_argv` (section 3); identifiers are allowlisted; the web and CLI can only name
  recipes, repos, adapters, VMs and sessions that exist in config or in the current snapshot.
- Secrets are never logged: the `gh` token lives only in a child env; the web token is never echoed;
  argv summaries are redacted; `tracing` fields for commands log recipe and host, not env.
- Claude session files are read for listed metadata fields only. `*.key` files and the contents of
  `messagingSocketPath` are never read; transcripts are `stat`ed for mtime, never opened.
- State files under `~/.local/state/buildwatch` (`0700` dirs, `0600` files, atomic rename writes).
- Kill and cancel act only on pids and process groups that the latest probe attributed to the named
  session or job, re-checked on the host (pid start time must match) right before the signal.
- Remote output is untrusted: sizes are capped (probe output 1 MiB, log tail chunk 256 KiB), and
  control characters are stripped before display in the TUI and escaped in the web page.

## 8. Claude Code session detection

Primary (Claude Code 2.x and later): each live session writes `~/.claude/sessions/<pid>.json`
with `pid`, `sessionId`, `cwd`, `startedAt`, `version`, `kind`, `entrypoint`, `name`, `status`,
`updatedAt`. The probe lists the directory, prints each JSON file (capped at 16 KiB, listed fields
only via a small `jq`-free extractor in the script, or raw for the Rust side to filter), and pairs
it with `ps -o pid,lstart` so files left by dead processes are dropped (pid absent, or start time
mismatch with `procStart`).

Fallback (older versions, or missing directory): process scan for executables named `claude` or
`node .../claude-code/cli.js`; cwd from `/proc/<pid>/cwd` (Linux) or `lsof -a -d cwd -p` (macOS);
last activity from the newest `~/.claude/projects/<cwd-slug>/*.jsonl` mtime.

tmux mapping: walk each Claude pid's ancestors (from the same `ps` output) to a tmux `pane_pid`,
giving `session:window.pane` for attach. Sessions outside tmux are listed but attach is disabled.

Kill: Claude in tmux is stopped by `tmux kill-pane` (or `kill-session` if it is the only pane);
outside tmux, `SIGTERM` to the pid, then `SIGKILL` after 10 s if still alive. Confirm in TUI/web.

Windows hosts: the same session directory under `%USERPROFILE%\.claude\sessions`, pid check via
`Get-Process`. No tmux there, so attach is not offered.

## 9. VM adapters

```rust
#[async_trait]
pub trait VmAdapter: Send + Sync {
    fn id(&self) -> AdapterId;                       // "lin-devvm", "win-devvm", "tart", "cvm", "gha-vm-runners"
    fn supports(&self, host: &HostCfg) -> bool;      // os + configured dir present
    async fn list(&self, t: &dyn Transport, host: &HostCfg) -> Result<Vec<Vm>>;
    async fn act(&self, t: &dyn Transport, host: &HostCfg, vm: &str, op: VmOp) -> Result<ActionReport>;
}
enum VmOp { Start, Stop, Status }                    // no Destroy/Reset in v1
```

Adapters call the existing tools; they do not reimplement them.

| Adapter | Host | List | Start / Stop / Status |
|---|---|---|---|
| lin-devvm | Linux | `<dir>/vm.sh list` | `vm.sh start`, `vm.sh stop`, `vm.sh status` |
| win-devvm | mac (Parallels), or Linux (libvirt) | `vm.sh status` (one VM per checkout) | monitor-only in v1 (decision 6): status only; later `vm.sh start/stop`, long starts detached, finished with `vm.sh wait` |
| tart | mac | `tart list --format json` | `tart run --no-graphics` detached (nohup + setsid), `tart stop` |
| cvm | any with cvm | `cvm list --json` (decision 4) | `cvm start/stop/status <name>`; never `delete` |
| gha-vm-runners | Linux | `gha-vm-runners.sh status` | `start`, `stop`, `status` (never `destroy`/`rebuild` in v1) |

Long operations (VM start can take minutes) run as buildwatch jobs of class `other` (section 10),
so they survive SSH drops and show progress like builds.

## 10. Dispatch queue semantics

- A job is `(host, recipe, repo)`. The recipe fixes argv, cwd template, env and class.
- Per host, `verify` has concurrency 1; `build` has `build_slots` (default 2); `other` is unbounded.
- The limit is enforced **on the host**, not only in buildwatch: jobs run under
  `flock <verify_lock> <argv...>`, so verifies started by hand or by other agents that use the same
  lock also serialize. buildwatch's own queue keeps FIFO order and shows `Queued` jobs; a job
  waiting on someone else's lock shows `Running (waiting for lock)`, detected by the `flock`
  process having no child yet.
- Launch: buildwatch creates `~/.cache/buildwatch/jobs/<id>/` on the host (`0700`), writes
  `meta.json`, and starts the job in a detached tmux session `bw-<id>` (fallback: `setsid nohup`)
  with stdout and stderr to `log`, writing `pid`, then `exit` on completion. Jobs therefore outlive
  SSH drops and buildwatch restarts.
- Reconcile on startup and after reconnect: read each known job dir; `exit` present means
  finished; pid alive means running; otherwise `Lost`.
- Cancel: queued jobs are dropped locally. Running jobs: `SIGTERM` to the job's process group,
  10 s grace, `SIGKILL`, then `Cancelled`. Cancel of a job waiting on a lock kills only its `flock`.
- Logs: `job log <id> [-f]` reads by byte offset (`tail -c +<off> | head -c 262144`) every 2 s
  while following, continuing from each chunk's `next_offset` (control characters and escape
  sequences are removed, so `data.len()` is not the byte count; an incomplete UTF-8 character or
  escape sequence at a chunk end is re-read with the next chunk). Logs stay on the host; nothing
  is copied to the desktop disk.
- Retention: job dirs older than 14 days are pruned by `buildwatch job prune` (manual, never
  automatic in v1). Local index in `~/.local/state/buildwatch/jobs.jsonl`. Jobs whose command
  is not a recipe (VM start/stop) store it in `Job.cmd` (argv, cwd, env), so a queued VM job
  survives a restart; recipe jobs are resolved from config when they start. Reconcile only polls
  active jobs and never launches; queued jobs start through the normal scheduler.
- **Job index owner** (decided in the integration pass): exactly one process reads and writes
  `jobs.jsonl`, the one holding an exclusive lock on `jobs.lock` next to it (pid inside, released
  by the OS on exit). The lock is taken lazily, by the first job operation, when free; read-only
  views (`status`, the snapshot) never take it: they ask the owner's socket, else read the index
  file. So a running `status` never blocks `serve` or the TUI from starting. `serve` and the TUI (`start_background`,
  refused without the lock) also listen on `jobs.sock` in the same `0700` state dir (socket
  `0600`, peer uid checked; one JSON request line, one JSON response line; only job operations:
  list, get, submit, submit_cmd, cancel, log, prune). A one-shot CLI command that finds the lock
  taken sends its job calls there; if the holder is another one-shot (no socket) it fails with a
  "retry" message. A one-shot that owns the queue runs it itself through
  `Core::drive_jobs(id, until, interval)` (reconcile, then `tick` until the job has launched,
  at most 60 s, or until it is terminal for `job run --follow`); jobs launched on a host keep
  running after it exits. Non-job commands never need the lock. Chosen over the localhost web API
  because it works without `serve`, needs no token file, and file permissions plus the peer uid
  check are the access control. Not on Windows clients (no socket there; v1 runs on Linux only).
- Optional export: each job state change calls `track.py set <id> <state> <note>` with argv, and/or
  appends gantt-swarm-tracker events (`events/<agentId>.jsonl` per its PROTOCOL.md). Failures are
  logged once and never block the queue.

## 11. Front ends

### CLI (clap)

```
buildwatch status [--host H] [--json]            # one-shot snapshot, then exit
buildwatch hosts list | check [H]                 # reachability with timing
buildwatch catalog sync [--write] | show
buildwatch vm list [--host H] | start|stop|status <H> <adapter> <vm>
buildwatch job run <H> <recipe> [--repo R] [--follow]
buildwatch job list | cancel <id> | log <id> [-f] | prune
buildwatch tmux list [--host H] | attach <H> <session> | kill <H> <session>
buildwatch claude list [--host H] | attach <H> <pid> | kill <H> <pid>
buildwatch tui
buildwatch serve [--bind ADDR] [--token-file F]
buildwatch token new
buildwatch config check
buildwatch doctor                                # ssh, ControlPath dir, tools per host
buildwatch probe --record <H> <dir>              # capture scrubbed fixtures (dev aid)
```

Every list command has `--json` emitting the `model.rs` types. Exit codes: 0 ok, 1 action failed,
2 usage or config error, 3 host unreachable.

### TUI (ratatui)

Screens, switched with `1`-`5`, `?` for help, `q` to quit:
1. **Overview**: one row per host: reach, rtt, load, mem, disk, VMs running, jobs, Claude
   sessions, staleness marker.
2. **Host**: metrics, build processes, VMs, tmux and Claude sessions for the selected host.
3. **Jobs**: queue and running jobs by host; `n` new job (pick recipe and repo), `c` cancel,
   `Enter` opens a following log pane.
4. **VMs**: all VMs across hosts; `s` start, `x` stop (with confirm).
5. **Sessions**: tmux and Claude across hosts (buildwatch's own `bw-<job id>` tmux sessions are
   hidden unless toggled on; CLI `tmux list --all`, web `?all=1`); `a` attach (TUI suspends, runs `ssh -t`, resumes),
   `k` kill (confirm).

### Web (axum, static page embedded with `include_str!`, plain JS, no build step)

Pages (hash routes in one `index.html`): Overview, Host, Jobs (with log tail), VMs, Sessions.
Attach in the web UI shows the CLI command to copy; a browser terminal is not in v1.

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/snapshot` | full `Snapshot` |
| GET | `/api/events` | SSE stream of `Event` |
| GET | `/api/hosts/{h}` | one `HostView` |
| GET | `/api/jobs`, `/api/jobs/{id}` | jobs |
| GET | `/api/jobs/{id}/log?offset=N` | `{offset, data, eof, next_offset}` chunk, 256 KiB max |
| POST | `/api/jobs` | `{host, recipe, repo}` -> `Job` |
| POST | `/api/jobs/{id}/cancel` | cancel |
| POST | `/api/vms/{h}/{adapter}/{vm}/{start\|stop}` | VM action -> `Job` |
| POST | `/api/sessions/{h}/tmux/{name}/kill`, `/api/sessions/{h}/claude/{pid}/kill` | kill |
| GET | `/api/recipes`, `/api/config/hosts` | names only, no paths or users |

## 12. Testing strategy

- **FakeTransport** (`transport/fake.rs`): scripted replies keyed by `(host, argv fingerprint)`,
  with injectable latency, timeout and connect failure. Every collector, adapter, queue and front
  end test uses it; no unit or integration test needs SSH or a VM.
- **Recorded fixtures**: `tests/fixtures/<os>/<section>/*.txt`, captured with
  `buildwatch probe --record` on each real OS and scrubbed (host names, users, home paths replaced)
  by the recorder itself. Parsers are tested against every fixture; malformed and truncated
  variants are generated in tests.
- **Quoting**: property tests (proptest) that `remote_argv` round-trips arbitrary argv through a
  real local `sh -c` and `pwsh` (when present); allowlist tests for identifiers.
- **Queue**: state machine tests with a fake clock: verify serialization, build slots, cancel in
  each state, reconcile after simulated restart, `Lost` detection.
- **Backoff**: fake clock asserts the 15/30/60/120/300 s schedule and no overlapping probes.
- **Web**: `tower::ServiceExt::oneshot` tests for every route; refuse non-loopback bind without
  token; CSRF, Host and Origin checks; log chunk size cap.
- **TUI**: ratatui `TestBackend` + `insta` snapshots per screen from fixture snapshots.
- **Live tests** (`#[ignore]`, run by hand): `doctor` and a `true` job against `buildbox`.
- Gate: a local `scripts/verify.sh` (fmt, clippy `-D warnings`, test) with one-line PASS/FAIL,
  run on `buildbox`, not the desktop. No hosted CI.

## 13. Build plan: work packages

Rule: each WP owns the files listed and touches no others. WP0 creates every module file as a stub
(`todo!()` bodies behind the final signatures) and adds all dependencies to `Cargo.toml`, so later
WPs never edit `Cargo.toml`, `main.rs` or `lib.rs`. Sizes are new Rust lines excluding fixtures.

### Phase 0 (serial)

| WP | Owns | Delivers | Size | Acceptance |
|---|---|---|---|---|
| WP0 Contracts | `Cargo.toml`, `src/main.rs`, `src/lib.rs`, `src/model.rs`, `src/transport/mod.rs`, `src/vm/mod.rs` (trait), `src/core.rs` (API signatures), all stub files, `scripts/verify.sh` | Types, traits, module tree, clap skeleton with every subcommand returning "not implemented" | M, ~600 | `cargo build` and `scripts/verify.sh` pass; `model.rs` types serde round-trip tests |

WP0 as built (refines the table above; `src/lib.rs` lists owners per module):
- Extra WP0-owned shared files, fully implemented: `src/error.rs` (crate `Error`, exit codes),
  `src/clock.rs` (`Clock`, `SystemClock`, `ManualClock`), `src/paths.rs`, `src/fsutil.rs`
  (`0700`/`0600`, atomic writes), `src/redact.rs`, `src/probe/types.rs` (section names, `ProcRow`,
  `TmuxPane`, `ProbeParts`, `ProbeReport`), and the `mod.rs` of `sessions`, `jobs`, `export`
  (their error types, `KillStep`, `LaunchSpec`, `Exporter`). `src/core.rs` is implemented as
  delegation to the component APIs; changes to it go through the coordinator.
- `src/config.rs`: public types, serde shape and defaults are frozen by WP0; WP2 fills the
  `todo!()` functions.
- `src/transport/fake.rs` is already implemented (WP1 may extend it, keeping its API), so WP5,
  WP6 and WP8 can test against it without waiting for WP1.
- `src/cli/args.rs` + `src/cli/mod.rs` hold the clap skeleton (WP10 owns them); `main.rs` only
  calls `buildwatch::cli::main()`.
- Placeholders `probe/unix.sh` (WP3) and `probe/windows.ps1` (WP4) exist so `include_str!` builds.
- Stub files start with `#![allow(unused_variables, dead_code)]`; the owner removes it.

Contract changes after Phase 1 (as built, coordinator-approved; these touch WP0 files):
- `HostCfg.path_prepend: Vec<String>` (absolute or `~/` paths, no `:`, at most 16; Unix hosts
  only). `transport::quote::host_remote_argv` renders every ssh command for the host as
  `PATH=<a>:<b>:"$PATH"; export PATH; <command>`, so probes, jobs, session and VM commands all
  see it. `HostCfg::new` and catalog suggestions give macOS hosts
  `/opt/homebrew/bin`, `/opt/homebrew/sbin`, `/usr/local/bin`; a `hosts.toml` table must list
  them (see `config.example.toml`). This replaced WP6's hard-coded macOS `PATH` env in
  `vm/tart.rs`: adapters no longer set `PATH`.
- `HostCfg.win_devvm_name` (default `win-devvm`) and `HostCfg.gha_runners_vm_name` (default
  `gha-runners`), validated as identifiers; the adapters use them instead of constants
  (`win_devvm::parse_status` takes the name).
- The adapters' shared helpers (`state_word`, `script_path`, `check_name`, `clean_detail`,
  `tool_error`, `full_caps`, `status_caps`) moved from `vm/lin_devvm.rs` into `vm/mod.rs`.
- `VmError::InvalidName` (name fails `validate_ident`; exit code 2) is distinct from
  `UnknownVm` (valid name the adapter does not manage). `SessionError::Unsupported` replaces
  `Remote` for operations not offered (killing Claude sessions on Windows hosts).
- `ProcRow.start_ticks: Option<String>` (`#[serde(default)]`): on Linux the probe adds
  `@ticks <pid> <n>` lines (`/proc/<pid>/stat` field 22) for build-like and Claude processes.
  `sessions::claude` compares Claude's Linux `procStart` with it exactly. On macOS `procStart`
  is `lstart` in UTC while `ProcRow.start` is local `lstart` and the probe does not report the
  host's offset, so the two match when they are a whole number of quarter hours apart (at
  most 14 h) and the process looks like Claude Code. Without ticks or comparable formats the
  check falls back to pid presence plus a Claude-like command line.

### Phase 1 (parallel, after WP0)

| WP | Owns | Size | Acceptance |
|---|---|---|---|
| WP1 SSH transport | `src/transport/{ssh,quote,fake}.rs` | M, ~500 | argv-only spawn; ControlPath dir `0700`; quote proptests; fake supports timeout/failure |
| WP2 Config + catalog | `src/config.rs`, `src/catalog.rs`, `config.example.toml` | M, ~500 | parse example; reject bad identifiers and world-readable files; INDEX.md fixture -> suggested hosts; token never in `Debug` |
| WP3 Unix probe | `src/probe/{mod,parse_unix}.rs`, `probe/unix.sh`, `tests/fixtures/{linux,macos}/` | L, ~800 | all sections parse on Linux and macOS fixtures; truncated input gives section error, not panic |
| WP4 Windows probe | `src/probe/parse_windows.rs`, `probe/windows.ps1`, `tests/fixtures/windows/` | M, ~400 | metrics, procs, Claude sections parse; script runs under `pwsh -NoProfile` locally |
| WP5 Sessions | `src/sessions/{tmux,claude}.rs` | M, ~500 | stale session files dropped; pid-to-pane mapping; kill picks pane vs signal correctly |
| WP6 VM adapters | `src/vm/{lin_devvm,win_devvm,tart,cvm,gha_runners}.rs`, `tests/fixtures/vm/` | L, ~700 | each adapter's list parses fixtures; actions emit exact expected argv via FakeTransport; no destroy path |

### Phase 2 (parallel, after Phase 1)

| WP | Owns | Size | Acceptance |
|---|---|---|---|
| WP7 Collector | `src/collector.rs`, `src/state.rs` | M, ~600 | per-host task, one probe in flight, backoff schedule, staleness, broadcast events (fake clock) |
| WP8 Jobs + queue | `src/jobs/{queue,remote,store}.rs` | L, ~800 | verify serialization incl. host-side flock argv; cancel in each state; reconcile; log offsets; 0600 store |
| WP9 Exporters | `src/export/{build_tracker,gantt}.rs` | S, ~250 | emits `track.py set` argv and gantt JSONL matching PROTOCOL.md; failure never blocks queue |

Integration pass (as built, before Phase 3; contract for WP10-WP12):
- Front ends use only these `Core` functions: `load`/`new`, `config`, `paths`, `now`,
  `start_background` (TUI, `serve`; returns `Result`), `shutdown`, `is_job_owner`,
  `client_attached` (-> `ClientGuard`), `clients`, `polling_paused`, `snapshot` (async),
  `hosts`, `host`, `freshness`, `freshness_all`, `tmux_sessions(host, include_job_sessions)`,
  `subscribe`, `recipes`, `repos_for`, `refresh`, `check_hosts`, `submit_job`, `cancel_job`,
  `jobs` (async), `job` (async), `job_log` (follow `next_offset`), `prune_jobs`, `vm_action`,
  `kill_session`, `attach_cmd`, `attach`, `attach_command_line`, `probe_record`, `doctor`.
- `state::HostFreshness` is serde (`fresh` / `stale` / `unknown` per section).
- `LogChunk.next_offset`; `sanitize_log` removes control characters and escape sequences.
- `Job.cmd: Option<JobCmd>` (serde default, omitted when `None`).
- `jobs::owner` (lock, socket, `JobsHandle`); `JobError::{Owner, Relayed}`.
- `sessions::tmux::{job_session_id, is_job_session, visible_sessions}`.
- `collector::{Presence, ClientGuard, CLIENT_IDLE}`; `Collector::with_presence`.
- `rust-version` raised to 1.89 for `std::fs::File::try_lock`.

### Phase 3 (parallel, after Phase 2)

| WP | Owns | Size | Acceptance |
|---|---|---|---|
| WP10 CLI | `src/cli/*.rs` | M, ~600 | every command in section 11 with `--json`; exit codes; attach uses `interactive` |
| WP11 TUI | `src/tui/*.rs` | L, ~900 | five screens, insta snapshots, suspend/resume around attach, confirm dialogs |
| WP12 Web | `src/web/*.rs`, `web/index.html`, `web/app.js`, `web/style.css` | L, ~800 + ~500 JS | all routes tested; security tests in section 12; page works with SSE and with JS polling fallback |
| WP13 Release | `scripts/build-release.sh`, `docs/INSTALL.md` | S, ~150 | Linux x86_64 on buildbox, macOS arm64+x86_64 on mac, Windows x64/ARM64 via win-devvm; binaries start and print `--version` on each |

WP13 as built: `scripts/release.sh` (hosts from the environment or an untracked
`release.local.env`) builds `x86_64-unknown-linux-gnu` on the build box, `aarch64-apple-darwin`
and `x86_64-apple-darwin` on the Mac (each prints `--version` on its build host; x86_64 under
Rosetta), and `x86_64-pc-windows-gnu` as a cross build on the build box only when
`x86_64-w64-mingw32-gcc` exists there (install `mingw-w64-gcc` to enable it). Output goes to
`dist/` with `SHA256SUMS`. Install instructions are in the README instead of `docs/INSTALL.md`.
Windows ARM64 and a Windows `--version` run are not done (v1's supported client is Linux).

Dependency graph: WP0 -> {WP1..WP6} -> {WP7 (needs 1,3,4,5), WP8 (needs 1,2), WP9 (needs model only)}
-> {WP10, WP11, WP12 (need 7,8,6)} -> WP13. WP9 can start right after WP0.
Critical path: WP0, WP1, WP3, WP7, WP11. Total about 8,000 lines; three to four agents in parallel.

Milestones: **M1** (WP0-3, 7, 10 partial): `buildwatch status` shows real hosts. **M2** (+5, 8):
dispatch and sessions from the CLI. **M3** (+6, 11, 12): TUI, web, VMs. **M4** (+9, 13): exports
and release binaries.

## 14. Owner decisions (were open questions)

All ten are **decided** (2026-12-04).

1. **Name** (decided): keep `buildwatch`.
2. **`winx64`** (decided): monitor only in v1; no dispatch to it.
3. **Where buildwatch runs** (decided): only on a Linux client in v1, so the client always has
   ControlMaster. macOS and Windows binaries are still built (WP13) but not a supported client.
4. **cvm listing** (decided): cvm has `cvm list --json` (`cmd_list` in the cvm script). It prints a
   JSON array of registry entries (`name`, `backend`, `created`, `disk`/`workspace` paths) with a
   live `status` field added per VM (the same output the cvm daemon consumes). The adapter uses it;
   no Docker label scraping. Start/stop/status are `cvm start|stop|status <name>`; `delete` is
   never called.
5. **Verify lock** (decided): default `verify_lock` on the build box is `~/verify.lock`, shared
   with manual verifies, which run as `flock $HOME/verify.lock ...`. Dispatched verifies use the
   same path, so manual and dispatched verifies share one queue.
6. **win-devvm** (decided): the win-devvm VM is monitor-only (caps: status only) until a headless
   start over SSH is confirmed on the Parallels edition in use. `win_devvm_monitor_only = true` by
   default in `hosts.toml`.
7. **Kill a Claude session** (decided): graceful exit first (ask the session to exit, e.g.
   `/exit` sent to its tmux pane), then `SIGTERM`, then `tmux kill-pane`. Each signal is preceded
   by the pid start-time re-check (section 7).
8. **build-tracker and gantt export** (decided): opt-in, off by default.
9. **Web attach** (decided): a copyable `ssh -t` command in v1; no browser terminal.
10. **Web bind** (decided): localhost only in v1; a non-loopback bind is refused. Token auth
    ships later, together with non-loopback binds.

Environment note: the Unix probe and doctor expect Linux hosts with systemd (`systemctl`,
`/proc`), GNU coreutils and util-linux `flock`; macOS hosts with the BSD userland plus Homebrew
tools on `path_prepend`.
