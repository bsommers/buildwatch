# Architecture

buildwatch is one crate (`src/lib.rs`) with a thin binary (`src/main.rs` calls
`buildwatch::cli::main()`). The design rationale and as-built notes are in [PLAN.md](PLAN.md);
this page describes the code as it is.

## Component map

```
                 +---------------------------- buildwatch process -----------------------------+
 CLI  (cli/) --->|                                                                              |
 TUI  (tui/) --->|  Core (core.rs) -- the only API the front ends use                           |
 Web  (web/) --->|    |                                                                         |
                 |    +-- Collector (collector.rs): one tokio task per host, backoff, presence  |
                 |    |      +-- probe/ (unix.sh, windows.ps1 + parsers)  --> StateStore        |
                 |    |      +-- sessions/ (tmux, claude)                     (state.rs)        |
                 |    |      +-- vm/ adapters (lin-devvm, win-devvm, tart, cvm, gha-vm-runners) |
                 |    +-- JobQueue (jobs/queue.rs) + JobStore (jobs/store.rs, jobs.jsonl)       |
                 |    |      +-- jobs/remote.rs: launch in tmux, poll state/exit, read logs     |
                 |    |      +-- jobs/owner.rs: jobs.lock + jobs.sock (single index owner)      |
                 |    |      +-- export/ (build-tracker, gantt), opt-in                         |
                 |    +-- broadcast Event channel --> TUI redraw, web SSE                       |
                 |    +-- Transport trait (transport/): SshTransport | FakeTransport (tests)    |
                 +-------------------------------|----------------------------------------------+
                                                 | ssh -o BatchMode=yes -o ControlMaster=auto
                                                 v
                                   hosts: probe on stdin, jobs in tmux, VM tools
```

| Module | Responsibility |
|---|---|
| `cli/` | clap definitions (`args.rs`), dispatch (`exec.rs`), tables and JSON (`render.rs`) |
| `tui/` | ratatui app state and keys (`app.rs`), drawing (`view.rs`), data refresh (`data.rs`) |
| `web/` | axum router (`mod.rs`), handlers (`api.rs`), SSE and leases (`live.rs`), request guard (`guard.rs`), embedded `web/*` assets (`assets.rs`) |
| `core.rs` | Facade over every component; front ends never touch `Transport` |
| `config.rs`, `paths.rs` | TOML loading and validation, `config check`, token files, config and state locations |
| `catalog.rs` | `catalog sync/show` via the `gh` CLI |
| `transport/` | `Transport` trait, `ssh.rs` (system ssh, ControlMaster), `quote.rs` (POSIX and PowerShell quoting), `fake.rs` |
| `probe/` | Embedded probe scripts, section splitter, Unix and Windows parsers, build classification, fixture recorder |
| `collector.rs`, `state.rs` | Polling loops, backoff, client presence; snapshot store and freshness |
| `sessions/` | tmux listing, pane mapping, Claude session detection and kill plan |
| `vm/` | `VmAdapter` trait and the five adapters |
| `jobs/` | Queue, remote launch, local index, index owner |
| `export/` | Optional job-state exporters |
| `model.rs` | Serde types shared by every front end (`Snapshot`, `HostView`, `Job`, ...) |
| `redact.rs`, `fsutil.rs`, `error.rs`, `clock.rs` | Redaction, `0700`/`0600` atomic files, exit codes, injectable clock |

## Transport

`SshTransport` spawns the system `ssh` with an argv (never a shell string locally):

```
ssh -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=10 -o ServerAliveCountMax=2 \
    -o ControlMaster=auto -o ControlPath=<state>/cm/%C -o ControlPersist=120 \
    [-p port] [-l user] [-J proxy_jump] [ssh_args...] <ssh_alias|host|id> -- <quoted remote command>
```

ssh joins the remote command into one string for the remote shell, so `transport::quote` is the
only code that builds it (on a Windows client the ControlMaster options are omitted): POSIX single-quote escaping for `sh` hosts, `-EncodedCommand`
(UTF-16LE base64) for PowerShell hosts. A host's `path_prepend` is rendered in front of every
Unix command (`PATH=<a>:<b>:"$PATH"; export PATH; ...`).

## Polling and the probe

```mermaid
sequenceDiagram
    participant C as Collector (per host)
    participant T as SshTransport
    participant H as Host
    participant S as StateStore
    C->>T: exec_stdin(sh -s -- <lock files>, probe/unix.sh)
    T->>H: ssh ... (ControlMaster channel)
    H-->>T: @@bw section=metrics ... @end, procs, locks, tmux_*, claude_*
    T-->>C: Output (capped at 1 MiB)
    C->>C: parse each section independently
    C->>S: update HostView (sections, observed_at, errors)
    S-->>S: broadcast Event::HostUpdated
```

- One probe in flight per host. The probe prints sections framed by `@@bw section=<name> v=1`
  and `@end`; a truncated or unparsable section becomes that section's `error` and the others
  still update.
- Intervals per host (`poll`): metrics 15 s, builds 10 s while running / 30 s idle, sessions
  30 s, VMs 60 s, jobs 5 s. VM listing runs adapter commands separately from the batch.
- Failure backoff: 15, 30, 60, 120, capped at 300 s, with +/-20 % jitter; one success resets it.
- Freshness: a reading is `stale` after 3 intervals and `unknown` once the host is down.
- Presence: background polling pauses 5 minutes after the last front-end client detached (the
  TUI holds one client guard; the web server one per open page). `status` and `refresh` always
  probe.

## Jobs

```mermaid
stateDiagram-v2
    [*] --> Queued: submit (recipe or VM op)
    Queued --> Starting: slot free (verify: 1, build: build_slots, other: unbounded)
    Queued --> Cancelled: cancel
    Starting --> Running: tmux session bw-<id> started, pid written
    Running --> Succeeded: exit 0
    Running --> Failed: exit != 0
    Running --> Cancelling: cancel
    Cancelling --> Cancelled: SIGTERM, 10 s, SIGKILL
    Running --> Lost: no exit file and pid gone
    Succeeded --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Lost --> [*]
```

- A job is `(host, recipe, repo)`; the recipe fixes argv, cwd, env and class. VM start/stop run
  as jobs of class `other`, so they survive ssh drops.
- Launch creates `<jobs_dir>/<id>/` on the host (`0700`), writes `meta.json`, and starts a
  detached tmux session `bw-<id>` (fallback `setsid nohup`) writing `log`, `pid` and finally
  `exit`. Verify jobs run under `flock <verify_lock>`; a verify waiting on someone else's lock
  shows as running and waiting for the lock.
- Logs stay on the host and are read by byte offset in chunks of at most 256 KiB, with control
  characters and escape sequences removed.
- The local index is `~/.local/state/buildwatch/jobs.jsonl`. Exactly one process owns it: the one
  holding `jobs.lock`. `serve` and the TUI take it and listen on `jobs.sock` (`0600`, peer uid
  checked); a one-shot CLI command that finds the lock taken relays its job calls over that
  socket. `status` never takes the lock. The socket is not available on Windows clients.

## Sessions

tmux sessions come from `tmux list-sessions` / `list-panes`. Claude Code sessions come from
`~/.claude/sessions/<pid>.json` (listed metadata fields only), cross-checked against the process
table and start time so files left by dead processes are dropped; a fallback process scan covers
versions without session files. Each Claude pid is walked up its parents to a tmux pane for
attach. Kill order for Claude: graceful `/exit` to its pane, then `SIGTERM`, then
`tmux kill-pane`, each preceded by a pid start-time re-check.

## VM adapters

| Adapter id | Host OS | List | Actions |
|---|---|---|---|
| `lin-devvm` | Linux | `<lin_devvm_dir>/vm.sh list` | `vm.sh start/stop/status` with `VM_NAME` |
| `win-devvm` | macOS (Parallels) or Linux (libvirt) | `<win_devvm_dir>/vm.sh status` | status only while `win_devvm_monitor_only = true` (default) |
| `tart` | macOS | `tart list --format json` (local VMs only) | `tart run --no-graphics` detached, `tart stop`, `tart get` |
| `cvm` | any | `cvm list --json` | `cvm start/stop/status <name>`; status only for sandbox backends |
| `gha-vm-runners` | Linux | `<gha_runners_dir>/gha-vm-runners.sh status` | `start`, `stop`, `status` |

No adapter calls a destroy, delete, reset or rebuild operation.

## Testing

- `FakeTransport` scripts replies per `(host, argv)`, with latency, timeouts and connect
  failures; no test needs ssh or a VM.
- Parsers are tested against recorded, scrubbed fixtures in `tests/fixtures/<os>/<section>/`
  (`buildwatch probe --record <H> <dir>` captures new ones) plus truncated and garbage variants.
- Quoting has proptests that round-trip through a real `sh -c` (and `pwsh` when present).
- TUI screens are `insta` snapshots in `tests/snapshots/`; web routes are tested with
  `tower::ServiceExt::oneshot`.
- `scripts/verify.sh` runs `cargo fmt --check`, `clippy -D warnings` and `cargo test` and prints
  one PASS/FAIL line.

More diagrams: [diagrams/](diagrams/README.md).
