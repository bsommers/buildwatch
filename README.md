# buildwatch

One Rust binary that watches and drives a handful of build machines over SSH, from a CLI, a
terminal UI or a local web page.

> **Status: early (v0.1.0); tested on Linux and macOS; Windows support is partial.**
> Linux is the supported client. Linux, macOS and Windows hosts can be monitored; a Windows
> *client* lacks ssh ControlMaster and the job-owner socket.

- **Monitor**: host up or down, load, memory, disk, VMs, running builds and verifies, `flock`
  holders, tmux sessions and Claude Code sessions.
- **VMs**: list, start, stop and check status through existing VM tools (lin-devvm, win-devvm,
  Tart, cvm, gha-vm-runners). No destructive operations.
- **Dispatch**: queue builds and verifies from config-defined recipes on a chosen host, one verify
  at a time per host (enforced on the host with `flock`), and tail their logs.
- **Sessions**: list, attach to and kill remote tmux and Claude Code sessions.

It is agentless: nothing is installed on the hosts. buildwatch runs the system `ssh` client
(honouring your `~/.ssh/config`, keys, ProxyJump and `known_hosts`) over a shared ControlMaster
connection, and sends a read-only probe script on stdin.

```
 buildwatch (your workstation)                 ssh (BatchMode, ControlMaster)
 CLI / TUI / web --> Core --> Transport  ------------------------------------->  build1, mac1, win1 ...
                      |                    probe script on stdin; jobs run in tmux on the host
                      +-- state and job index under ~/.local/state/buildwatch
```

## Quickstart

Requires Rust 1.89+ and an OpenSSH client; each host needs `sshd` that accepts your keys.

```sh
cargo install --path . --locked --root ~/.local      # puts buildwatch in ~/.local/bin

mkdir -p ~/.config/buildwatch && chmod 700 ~/.config/buildwatch
cp config.example.toml ~/.config/buildwatch/config.toml
cp examples/hosts.example.toml ~/.config/buildwatch/hosts.toml
$EDITOR ~/.config/buildwatch/hosts.toml              # your ssh aliases, OS, VM tools
chmod 600 ~/.config/buildwatch/*.toml

buildwatch config check && buildwatch doctor && buildwatch status
buildwatch tui                                        # or: buildwatch serve, then open http://127.0.0.1:8792/
```

Prebuilt binaries can be produced with `scripts/release.sh`; see [docs/running.md](docs/running.md).

## Commands

| Command | What it does |
|---|---|
| `buildwatch status [--host H] [--json]` | One-shot snapshot of every host |
| `buildwatch hosts list` / `hosts check [H]` | Configured hosts; reachability with timing |
| `buildwatch vm list [--host H]` / `vm start\|stop\|status <H> <adapter> <vm>` | VMs through their tools |
| `buildwatch job run <H> <recipe> [--repo R] [--follow]` | Queue a recipe on a host |
| `buildwatch job list` / `cancel <id>` / `log <id> [-f]` / `prune` | Manage dispatched jobs |
| `buildwatch tmux list [--host H] [--all]` / `attach <H> <s>` / `kill <H> <s>` | Remote tmux sessions |
| `buildwatch claude list [--host H]` / `attach <H> <pid>` / `kill <H> <pid>` | Claude Code sessions |
| `buildwatch tui` | Terminal UI |
| `buildwatch serve [--bind ADDR]` | Local web UI and JSON API (loopback only) |
| `buildwatch catalog sync [--write]` / `catalog show` | Suggest `hosts.toml` entries from a catalog repo |
| `buildwatch config check` / `doctor` / `token new` | Validation and setup |

Every list command takes `--json`. Exit codes: 0 ok, 1 action failed, 2 usage or config error,
3 host unreachable. Full reference: [docs/running.md](docs/running.md).

## Documentation

| Doc | Contents |
|---|---|
| [docs/purpose.md](docs/purpose.md) | Why it exists, scope, non-goals |
| [docs/architecture.md](docs/architecture.md) | Components, data flow, probe, job queue |
| [docs/running.md](docs/running.md) | Install, release builds, CLI reference, env vars, exit codes |
| [docs/how-to.md](docs/how-to.md) | Recipes for the CLI, TUI and web UI; troubleshooting |
| [docs/configuration.md](docs/configuration.md) | Every key in `config.toml` and `hosts.toml` |
| [docs/security.md](docs/security.md) | Security model and trust boundaries |
| [docs/web-api.md](docs/web-api.md) | HTTP routes of `buildwatch serve` |
| [docs/diagrams/](docs/diagrams/README.md) | ASCII, Mermaid and draw.io diagrams |
| [docs/PLAN.md](docs/PLAN.md) | Original design and as-built notes |

Host names, users and tokens belong only in your untracked `~/.config/buildwatch/hosts.toml`;
`.gitignore` also blocks `*.local.toml` and `release.local.env` in the repo.

## License

Apache-2.0; see [LICENSE](LICENSE).
