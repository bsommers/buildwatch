# Running buildwatch

## Prerequisites

| Where | Needs |
|---|---|
| Client (where buildwatch runs) | Linux (supported), macOS (works), Windows (partial); OpenSSH client; Rust 1.89+ to build; `gh` only for `catalog sync` |
| Linux / macOS hosts | `sshd` accepting your key non-interactively (`BatchMode=yes`); `sh`; `tmux` and util-linux or BSD `flock` for dispatch; `cargo` for Rust recipes; the VM tools you configure |
| Windows hosts | OpenSSH server with PowerShell 5.1 or 7 as the command shell; monitoring only |

Every host must already work with plain `ssh <alias> true` without a password prompt. buildwatch
never stores keys or passwords; it uses your `~/.ssh/config`, agent and `known_hosts`.

## Install from source

```sh
cargo install --path . --locked --root ~/.local     # binary: ~/.local/bin/buildwatch
buildwatch --version
```

Or `cargo build --release --locked` and copy `target/release/buildwatch` onto your `PATH`.

## Release binaries

`scripts/release.sh` builds release binaries on remote build hosts over ssh (rsync of the
working tree, then `cargo build --release --locked` there) and fetches them into `dist/`:

| Target | Built on | Notes |
|---|---|---|
| `x86_64-unknown-linux-gnu` | `$BW_LINUX_HOST` | prints `--version` on the host |
| `x86_64-pc-windows-gnu` | `$BW_LINUX_HOST` (cross) | only when `x86_64-w64-mingw32-gcc` exists there; skipped otherwise |
| `aarch64-apple-darwin`, `x86_64-apple-darwin` | `$BW_MAC_HOST` | x86_64 checked under Rosetta |

```sh
cp examples/release.local.env.example release.local.env   # untracked; edit the hosts
scripts/release.sh                # all groups; or: scripts/release.sh linux macos
ls dist/                          # buildwatch-<version>-<target>[.exe], SHA256SUMS
install -m 755 dist/buildwatch-0.1.0-x86_64-unknown-linux-gnu ~/.local/bin/buildwatch
```

Settings (environment or `release.local.env`): `BW_LINUX_HOST`, `BW_MAC_HOST` (empty skips that
group), `BW_SSH_OPTS`, `BW_LINUX_DIR` / `BW_MAC_DIR` (remote checkout, default
`worktrees/buildwatch` under the remote home), `BW_LINUX_TARGET_DIR` / `BW_MAC_TARGET_DIR`.

## First run

```sh
mkdir -p ~/.config/buildwatch && chmod 700 ~/.config/buildwatch
cp config.example.toml ~/.config/buildwatch/config.toml
cp examples/hosts.example.toml ~/.config/buildwatch/hosts.toml
$EDITOR ~/.config/buildwatch/hosts.toml
chmod 600 ~/.config/buildwatch/*.toml
buildwatch config check     # parse, permissions, references
buildwatch doctor           # ssh reachability, ControlPath dir, tmux/flock/cargo per Unix host
buildwatch status
```

See [configuration.md](configuration.md) for every key.

## CLI reference

Global: `-v` (info) / `-vv` (debug) raises stderr log verbosity from the default `warn` (`RUST_LOG` overrides it);
`--version`, `--help` on every subcommand. Every command marked `--json` prints the `model.rs`
types instead of a table.

| Command | Arguments and flags | Notes |
|---|---|---|
| `status` | `[--host H] [--json]` | Probes now and prints one snapshot |
| `hosts list` | `[--json]` | Configured hosts |
| `hosts check` | `[H] [--json]` | Reachability with round-trip time |
| `catalog sync` | `[--write] [--json]` | Fetch the catalog repo via `gh`, print suggested `hosts.toml` additions and a diff; `--write` writes them |
| `catalog show` | `[--json]` | The cached catalog |
| `vm list` | `[--host H] [--json]` | All VMs from the configured adapters |
| `vm start` / `vm status` | `<H> <adapter> <vm> [--json]` | `start` runs as a job |
| `vm stop` | `<H> <adapter> <vm> [--yes] [--json]` | Asks for confirmation unless `--yes` |
| `job run` | `<H> <recipe> [--repo R] [--follow] [--json]` | Queue a recipe; `--follow` tails the log until the job ends |
| `job list` | `[--json]` | Queued, running and finished jobs |
| `job cancel` | `<id> [--json]` | Queued: dropped; running: SIGTERM, 10 s, SIGKILL |
| `job log` | `<id> [-f/--follow] [--json]` | `--json` prints one `LogChunk` per line |
| `job prune` | `[--json]` | Remove job dirs older than 14 days on the hosts |
| `tmux list` | `[--host H] [--all] [--json]` | `--all` includes buildwatch's own `bw-<job id>` sessions |
| `tmux attach` | `<H> <session>` | `ssh -t ... tmux attach` in this terminal |
| `tmux kill` | `<H> <session> [--yes] [--json]` | Confirmation unless `--yes` |
| `claude list` | `[--host H] [--json]` | Claude Code sessions with cwd, status, tmux pane |
| `claude attach` | `<H> <pid>` | Only for sessions inside tmux |
| `claude kill` | `<H> <pid> [--yes] [--json]` | Graceful exit, then SIGTERM, then kill-pane |
| `tui` | | Terminal UI |
| `serve` | `[--bind ADDR] [--token-file F]` | Web UI; loopback binds only in v0.1; stops on Ctrl-C or SIGTERM |
| `token new` | `[--file F] [--force] [--json]` | Create a `0600` token file with 32 random bytes |
| `config check` | `[--json]` | Validate both config files |
| `doctor` | `[--json]` | Environment checks |
| `probe --record` | `<H> <DIR> [--json]` | Capture scrubbed probe fixtures (developer aid) |

## Exit codes

| Code | Meaning |
|---|---|
| 0 | OK |
| 1 | Action failed (remote command failed, refused, not allowed) |
| 2 | Usage or configuration error (bad arguments, invalid name, config does not load) |
| 3 | Host unreachable (ssh connect failure or timeout) |

## Environment variables

| Variable | Effect |
|---|---|
| `BUILDWATCH_CONFIG_DIR` | Config directory (default `$XDG_CONFIG_HOME/buildwatch`, else `~/.config/buildwatch`; `%APPDATA%\buildwatch` on Windows) |
| `BUILDWATCH_STATE_DIR` | State directory (default `$XDG_STATE_HOME/buildwatch`, else `~/.local/state/buildwatch`; `%LOCALAPPDATA%\buildwatch\state` on Windows) |
| `RUST_LOG` | `tracing` filter for stderr logs, e.g. `RUST_LOG=buildwatch=debug` |

## Files

| Path | Contents |
|---|---|
| `<config>/config.toml` | Recipes, repos, web, catalog, exporters (`0600`) |
| `<config>/hosts.toml` | Hosts (`0600`, never commit) |
| `<config>/token` | Optional web token (`buildwatch token new`) |
| `<state>/cm/` | ssh ControlMaster sockets (`0700`) |
| `<state>/jobs.jsonl`, `jobs.lock`, `jobs.sock` | Job index, owner lock, owner socket |
| `<state>/catalog/` | Cached catalog files |
| `<jobs_dir>/<id>/` on each host | `meta.json`, `log`, `pid`, `exit` for a dispatched job |

## Development

```sh
scripts/verify.sh      # fmt --check, clippy -D warnings, test; prints "verify: PASS" or the failing stage
cargo test --locked
```
