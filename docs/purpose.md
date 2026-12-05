# Purpose

## The problem

A developer with a few build machines (a Linux build host, a Mac, a Windows box or VM) ends up
juggling many terminals: `ssh` in to see whether a build is still running, check whether someone
(or some agent) already holds the verify lock, start a VM, find which tmux pane a Claude Code
session lives in. Each check is easy; doing all of them across machines, all day, is not.

buildwatch puts that state in one place and makes the common actions one command (or one key).

## What it does

1. **Monitor** each host: reachability and round-trip time, load, memory, disks; build-like
   processes (`cargo`, `rustc`, `scripts/verify.sh`, `flock` holders of configured lock files);
   tmux sessions; Claude Code sessions (from `~/.claude/sessions/<pid>.json`, mapped to their
   tmux pane); VMs from the configured adapters.
2. **Drive VMs** through the tools already installed on the host: lin-devvm and gha-vm-runners
   (libvirt on Linux), win-devvm (Parallels on macOS or libvirt on Linux), Tart (macOS) and cvm.
   Only start, stop and status.
3. **Dispatch jobs**: run a config-defined recipe (`argv`, `cwd`, `env`) on a host, with at most
   one `verify` per host at a time and `build_slots` builds. The verify limit is enforced on the
   host by `flock` on the same lock file that manual verifies use, so buildwatch, people and other
   agents share one queue. Jobs run detached in tmux on the host and survive ssh drops.
4. **Control sessions**: attach to a remote tmux session or a Claude Code session's pane
   (`ssh -t`), or kill one after confirmation.

Three front ends share one core: a CLI for scripts (`--json` everywhere), a ratatui TUI, and a
loopback-only web page with a small JSON API.

## Design principles

- **Agentless**: the system `ssh` client with ControlMaster; nothing to install on hosts.
- **Read-only probing**: one batched probe script per tick, sent on stdin, writes nothing.
- **No free-text commands**: only recipes from config and fixed adapter operations ever run.
- **Degrade, don't fail**: one unreachable host or one unparsable section never breaks the rest;
  stale data is marked stale.
- **Secrets stay out**: host names and users live only in an untracked `hosts.toml`; tokens are
  never logged.

## Non-goals (v0.1)

- Destructive VM operations (destroy, reset, rollback, delete).
- Remote file browsing, a browser terminal, multi-user access, anything that needs root.
- Non-loopback web binds (token auth is designed but not enabled).
- Running arbitrary commands on hosts.

## Platform status

Early (v0.1.0); tested on Linux and macOS; Windows support is partial.

| Role | Linux | macOS | Windows |
|---|---|---|---|
| Client (where buildwatch runs) | Supported | Builds and runs; not the primary client | Partial: no ControlMaster (one connection per probe), no job-owner socket |
| Monitored host | Full | Full (Homebrew tools via `path_prepend`) | Metrics, processes, Claude sessions; no tmux, no dispatch; usually `monitor_only` |

See [security.md](security.md) for the trust model and [architecture.md](architecture.md) for how it
is built.
