# buildwatch documentation

| Doc | Read it when |
|---|---|
| [purpose.md](purpose.md) | You want to know what buildwatch is for and what it deliberately does not do |
| [running.md](running.md) | Installing, building release binaries, the full CLI reference, env vars, exit codes |
| [how-to.md](how-to.md) | Doing a specific task in the CLI, TUI or web UI; troubleshooting |
| [configuration.md](configuration.md) | Writing `config.toml` and `hosts.toml` |
| [architecture.md](architecture.md) | Changing the code: components, data flow, probe format, job queue |
| [security.md](security.md) | Reviewing the trust boundaries: ssh, remote quoting, web guard, secrets |
| [web-api.md](web-api.md) | Scripting against `buildwatch serve` |
| [diagrams/](diagrams/README.md) | ASCII, Mermaid and draw.io diagrams |
| [PLAN.md](PLAN.md) | The original design, work-package plan, as-built notes and design decisions |

Source comments refer to "docs/PLAN.md section N" and "owner decision N"; those are the numbered
sections and the decisions list (section 14) in [PLAN.md](PLAN.md).

Example files: [`../config.example.toml`](../config.example.toml),
[`../examples/hosts.example.toml`](../examples/hosts.example.toml),
[`../examples/release.local.env.example`](../examples/release.local.env.example).
