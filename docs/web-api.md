# Web API (`buildwatch serve`)

`buildwatch serve` serves the page at `/` (plus `/app.js`, `/style.css`) and a JSON API under
`/api`. It binds loopback only (default `127.0.0.1:8792`). Bodies and responses use the types in
`src/model.rs`. Errors are `{"error": "..."}` with a status code (400 bad input, 404 unknown
host/job/VM/route, 409 not allowed or unsupported, 503 host unreachable or job owner busy,
502 remote command failed).

## Reads (GET)

| Path | Returns |
|---|---|
| `/api/status` | `{version, now, job_owner, clients, polling_paused, log_chunk_max}` |
| `/api/snapshot` | Full `Snapshot` (all hosts and jobs) |
| `/api/events` | Server-Sent Events stream of `Event` (`HostUpdated`, `JobUpdated`) |
| `/api/hosts` | All `HostView`s |
| `/api/hosts/{h}` | One `HostView` |
| `/api/hosts/{h}/freshness` | `fresh` / `stale` / `unknown` per section |
| `/api/freshness` | The same for every host |
| `/api/hosts/{h}/repos` | Repo names configured for that host |
| `/api/tmux[?host=H][&all=1]` | tmux sessions; `all=1` includes `bw-<job id>` sessions |
| `/api/recipes` | Recipe names |
| `/api/config/hosts` | Host ids and flags; no paths or users |
| `/api/jobs`, `/api/jobs/{id}` | Jobs |
| `/api/jobs/{id}/log?offset=N` | `{offset, data, eof, next_offset}`; at most 256 KiB; continue from `next_offset` |
| `/api/sessions/{h}/tmux/{name}/attach` | The `ssh -t ...` command line to copy |
| `/api/sessions/{h}/claude/{pid}/attach` | The same for a Claude session in tmux |

## Actions (POST)

| Path | Body / query | Does |
|---|---|---|
| `/api/jobs` | `{"host": "...", "recipe": "...", "repo": "..."}` | Queue a job, returns `Job` |
| `/api/jobs/{id}/cancel` | | Cancel |
| `/api/jobs/prune` | | Prune old job dirs |
| `/api/vms/{h}/{adapter}/{vm}/{op}` | `op` = `start` \| `stop` \| `status` | VM action |
| `/api/sessions/{h}/tmux/{name}/kill` | | Kill a tmux session |
| `/api/sessions/{h}/claude/{pid}/kill` | | Stop a Claude session |
| `/api/refresh[?host=H]` | | Probe now |
| `/api/hosts/check[?host=H]` | | Reachability with timing |
| `/api/doctor` | | `doctor` findings |

## Request rules

Every request must carry a `Host` header naming the bind address. Every POST must carry an
`Origin` matching the server and an `X-CSRF-Token` header equal to the token in the served page's
`<meta name="csrf-token">`. The token changes on each `serve` start. See
[security.md](security.md).

From a shell, GETs work directly:

```sh
curl -s http://127.0.0.1:8792/api/snapshot | jq '.hosts | keys'
```

For POSTs, read the token from the page first:

```sh
base=http://127.0.0.1:8792
tok=$(curl -s $base/ | sed -n 's/.*name="csrf-token" content="\([^"]*\)".*/\1/p')
curl -s -X POST -H "Origin: $base" -H "X-CSRF-Token: $tok" $base/api/refresh
```

For scripting without `serve`, prefer the CLI with `--json`.
