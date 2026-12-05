# Configuration reference

buildwatch reads two TOML files from the config directory (`$BUILDWATCH_CONFIG_DIR`, else
`$XDG_CONFIG_HOME/buildwatch`, else `~/.config/buildwatch`; `%APPDATA%\buildwatch` on Windows):

| File | Contains | Tracked in git? |
|---|---|---|
| `config.toml` | recipes, repos, web, catalog, exporters | Example: [`config.example.toml`](../config.example.toml) |
| `hosts.toml` | `[hosts.<id>]` tables only: ssh names, users, paths | Never. Example: [`examples/hosts.example.toml`](../examples/hosts.example.toml) |

Rules applied on load:

- A missing `config.toml` is an empty config; a missing `hosts.toml` means no hosts.
- Unknown keys are errors (`deny_unknown_fields`). `[hosts.*]` in `config.toml` is an error.
- On Unix, a file readable by group or others is refused; use `chmod 600`.
- Identifiers (host ids, recipe and repo names, VM names) must match `^[A-Za-z0-9._:@-]{1,64}$`.
- `buildwatch config check` reports parse errors, permissions and unknown references without
  starting anything.

Durations are humantime strings: `"15s"`, `"2m"`. Paths that run on a host may start with `~/`
(the remote home).

## hosts.toml

```toml
[hosts.build1]
ssh_alias = "build1"
os = "linux"
```

| Key | Type | Default | Meaning |
|---|---|---|---|
| `ssh_alias` | string | unset | A `Host` entry in `~/.ssh/config`. Preferred. |
| `host` | string | unset | Hostname or address, used when `ssh_alias` is unset |
| `user` | string | unset | `ssh -l` |
| `port` | integer | unset | `ssh -p` |
| `proxy_jump` | string | unset | `ssh -J`, e.g. a Windows guest reached through its macOS host |
| `ssh_args` | list of strings | `[]` | Extra ssh options, one argv element each: `["-o", "IdentitiesOnly=yes"]` |
| `os` | `"linux"` \| `"macos"` \| `"windows"` | required | Selects the probe script and quoting |
| `enabled` | bool | `true` | `false`: listed, never polled, no actions |
| `monitor_only` | bool | `false` | No dispatch, VM or session actions |
| `poll.metrics` | duration | `15s` | Metrics interval |
| `poll.builds` | duration | `10s` | Build-process interval while a build runs |
| `poll.builds_idle` | duration | `30s` | Build-process interval otherwise |
| `poll.sessions` | duration | `30s` | tmux and Claude sessions |
| `poll.vms` | duration | `60s` | VM adapters |
| `poll.jobs` | duration | `5s` | Running buildwatch jobs |
| `verify_lock` | path | `~/verify.lock` | Lock that serializes `verify` jobs on the host (shared with manual `flock`) |
| `build_slots` | integer >= 1 | `2` | Concurrent `build` jobs |
| `lock_files` | list of paths | `[]` | Extra lock files whose holders the probe reports |
| `jobs_dir` | path | `~/.cache/buildwatch/jobs` | Where job directories live on the host |
| `path_prepend` | list of paths | `[]` | Prepended to the remote `PATH` for every command (Linux/macOS only; absolute or `~/`, no `:`, at most 16). macOS hosts usually need `["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"]` |
| `vm_adapters` | list | `[]` | Any of `"lin-devvm"`, `"win-devvm"`, `"tart"`, `"cvm"`, `"gha-vm-runners"` |
| `lin_devvm_dir` | path | unset | lin-devvm checkout (contains `vm.sh`) |
| `win_devvm_dir` | path | unset | win-devvm checkout (contains `vm.sh`) |
| `win_devvm_name` | identifier | `win-devvm` | The checkout's `VM_NAME` |
| `win_devvm_monitor_only` | bool | `true` | win-devvm offers status only |
| `gha_runners_dir` | path | unset | gha-vm-runners checkout (contains `gha-vm-runners.sh`) |
| `gha_runners_vm_name` | identifier | `gha-runners` | The VM that script manages |
| `cvm_bin` | path | `cvm` on `PATH` | Path to the `cvm` script |

`ssh_alias`, `host`, `user` and `proxy_jump` must be non-empty, must not start with `-`, and must
not contain whitespace. The ssh destination is `ssh_alias`, else `host`, else the table key.

## config.toml

### `[recipes.<name>]`

The only commands buildwatch dispatches.

| Key | Type | Meaning |
|---|---|---|
| `class` | `"verify"` \| `"build"` \| `"other"` | Concurrency class: verify 1 per host (plus host-side `flock`), build `build_slots`, other unbounded |
| `argv` | list of strings | Program and arguments; must name a program; no shell |
| `cwd` | string | Optional working directory; `{repo}` is the only template |
| `env` | table | Optional variables; keys match `[A-Za-z_][A-Za-z0-9_]*` |

### `[repos]`

`<repo name> = { <host id> = "<path on that host>", ... }`. Hosts must exist in `hosts.toml`.
`job run <H> <recipe> --repo <name>` substitutes that host's path for `{repo}`.

### `[web]`

| Key | Default | Meaning |
|---|---|---|
| `bind` | `127.0.0.1:8792` | Must be a loopback address in v0.1 |
| `token_file` | unset | Bearer token file for future non-loopback binds (`buildwatch token new`) |

### `[catalog]` (optional)

| Key | Meaning |
|---|---|
| `repo` | `<owner>/<repo>` of a GitHub repo with `INDEX.md` (a Markdown "Hosts" table) and `hosts/<name>.txt` |
| `gh_user` | Account for `gh auth token --user`; omit to use gh's default |

`catalog sync` only adds tables for hosts missing from `hosts.toml`, and writes only with
`--write`.

### `[export.build_tracker]` and `[export.gantt]` (optional, off by default)

| Key | Meaning |
|---|---|
| `build_tracker.enabled`, `track_py`, `dir` | Run `python3 <track_py> set <id> <state> <note>` on each job state change |
| `gantt.enabled`, `dir`, `agent_id` | Append `{"t","agent","state","pct","msg"}` lines to `<dir>/events/<agent_id>.jsonl` (default agent: the job id) |

Exporter failures are logged once and never block the queue.
