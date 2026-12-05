# How-to

Host names below (`build1`, `mac1`, `win1`) and the repo `myproject` are placeholders.

## Set up

### Add a host

1. Make `ssh build1 true` work without a prompt (key in your agent, `Host build1` in
   `~/.ssh/config`, host key accepted).
2. Add it to `~/.config/buildwatch/hosts.toml`:

   ```toml
   [hosts.build1]
   ssh_alias = "build1"
   os = "linux"
   ```

3. `buildwatch config check && buildwatch hosts check build1 && buildwatch doctor`.

For a macOS host add `path_prepend = ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"]`
so Homebrew's `tmux`, `tart` and `python3` are found over non-interactive ssh. For a Windows guest
reached through its macOS host use `proxy_jump = "mac1"` and `monitor_only = true`.

### Suggest hosts from a catalog repo

```toml
# config.toml
[catalog]
repo = "<owner>/<catalog-repo>"
```

`buildwatch catalog sync` prints the `hosts.toml` tables it would add and a diff;
`buildwatch catalog sync --write` writes them. Existing tables are never changed.

### Define a recipe and a repo

```toml
[recipes.verify]
class = "verify"
cwd = "{repo}"
argv = ["scripts/verify.sh"]

[repos]
myproject = { build1 = "~/src/myproject", mac1 = "~/src/myproject" }
```

## CLI

```sh
buildwatch status                         # every host, one table
buildwatch status --host build1 --json | jq '.hosts.build1.metrics'
buildwatch hosts check                    # reachability with RTT

buildwatch job run build1 verify --repo myproject --follow     # queue and tail until done
buildwatch job list
buildwatch job log <id> -f
buildwatch job cancel <id>
buildwatch job prune                      # remove job dirs older than 14 days

buildwatch vm list
buildwatch vm start build1 lin-devvm lin-ubuntu-dev
buildwatch vm stop build1 lin-devvm lin-ubuntu-dev --yes

buildwatch tmux list --host build1        # add --all to include bw-<job id> sessions
buildwatch tmux attach build1 work        # ssh -t into the session; detach as usual
buildwatch claude list
buildwatch claude attach mac1 12345       # only when the session runs inside tmux
buildwatch claude kill mac1 12345         # asks first; graceful exit, SIGTERM, kill-pane
```

Scripts should use `--json` and the exit code: 0 ok, 1 action failed, 2 usage/config, 3 host
unreachable.

### Share a verify queue with manual runs

Dispatched verify jobs run as `flock <verify_lock> <argv...>` on the host. Run manual verifies the
same way and both share one queue:

```sh
ssh build1 'cd ~/src/myproject && flock "$HOME/verify.lock" scripts/verify.sh'
```

A dispatched verify that waits for someone else's lock shows as running, waiting for the lock.

## TUI

`buildwatch tui`. Screens: `1` Overview, `2` Host, `3` Jobs, `4` VMs, `5` Sessions (`Tab` /
`Shift-Tab` cycle).

| Key | Where | Action |
|---|---|---|
| `Up` / `Down`, `PgUp` / `PgDn` / `Home` / `End` | everywhere | select / jump |
| `r` | everywhere | refresh all hosts now |
| `Enter` | Overview | open the selected host |
| `Left` / `Right` | Host | previous / next host |
| `n` | Jobs | new job: pick host, recipe, repo |
| `c` | Jobs | cancel (confirm) |
| `Enter` | Jobs | follow the log; `PgUp` / `PgDn` scroll, `End` follow, `Esc` close |
| `s` / `x` / `v` | VMs | start / stop (confirm) / status |
| `a` | Sessions | attach (`ssh -t`; the TUI suspends and resumes afterwards) |
| `k` | Sessions | kill (confirm) |
| `t` | Sessions | show or hide buildwatch's `bw-*` job sessions |
| `?` | everywhere | help |
| `q`, `Ctrl-C` | everywhere | quit |

Markers: `[x]` up/ok, `[~]` in progress, `[!]` down/failed, `[?]` unknown, `[-]` stopped,
`[.]` queued. The Data column shows `fresh`, `stale` (older than 3 polls) or `unknown`.

## Web UI

```sh
buildwatch serve                     # http://127.0.0.1:8792/
buildwatch serve --bind 127.0.0.1:9000
```

Pages: Overview, Host, Jobs (with log tail), VMs, Sessions. Updates arrive over Server-Sent
Events; the page falls back to polling if the stream drops. Attach shows a copyable
`ssh -t ...` command (there is no browser terminal). To reach it from another machine, use an ssh
tunnel rather than a non-loopback bind:

```sh
ssh -L 8792:127.0.0.1:8792 workstation    # then open http://127.0.0.1:8792/ locally
```

Scripting the API: see [web-api.md](web-api.md).

## Developers

- Record new parser fixtures from a real host: `buildwatch probe --record build1 /path/to/dir`
  (host names, users and home paths are scrubbed), then review before committing.
- Run the gate: `scripts/verify.sh` (one PASS/FAIL line; logs in `$CARGO_TARGET_DIR/verify/`).
- Update TUI snapshots with `cargo insta review` after intended UI changes.

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `config check`: file is readable by others | Permissions | `chmod 600 ~/.config/buildwatch/*.toml` |
| `config check`: unknown field | Typo or key in the wrong file | Compare with [configuration.md](configuration.md); hosts go only in `hosts.toml` |
| Host `down`, exit code 3 | ssh cannot connect non-interactively | `ssh -o BatchMode=yes <alias> true`; fix keys, agent, `known_hosts` |
| Host recovers slowly after a network change | Failure backoff (up to 300 s) | `buildwatch status` or `r` in the TUI probes now |
| macOS: `tart` / `tmux` missing | Non-interactive ssh has only the system `PATH` | Set `path_prepend` |
| `doctor`: tmux or flock missing | Tool not installed on the host | Install it; dispatch needs both |
| `job run`: retry / owner error | Another one-shot CLI holds the job index lock | Retry, or keep `serve` / the TUI running (they relay job calls) |
| `job run` refused: monitor-only / not a Unix host | Host config | Dispatch needs a Linux or macOS host without `monitor_only` |
| VM start refused for win-devvm | `win_devvm_monitor_only = true` (default) | Set it to `false` once headless start works on that host |
| Web page or API: 403 Forbidden | `Host` or `Origin` mismatch (proxy, other hostname) | Open exactly `http://127.0.0.1:<port>/` or use an ssh tunnel |
| Data marked `stale` | Probes failing or polling paused with no client attached | Open the TUI or web page; check `-v` logs |
| Need more detail | | `buildwatch -vv ...` or `RUST_LOG=buildwatch=debug` |
