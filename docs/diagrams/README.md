# Diagrams

| File | Kind | Shows |
|---|---|---|
| [ascii_architecture.txt](ascii_architecture.txt) | ASCII | Components, trust boundaries, files on the client and the hosts |
| [architecture.mmd](architecture.mmd) | Mermaid flowchart | Front ends, Core and components, transport to hosts |
| [probe-sequence.mmd](probe-sequence.mmd) | Mermaid sequence | One polling tick for one host |
| [dispatch-sequence.mmd](dispatch-sequence.mmd) | Mermaid sequence | `job run --follow` from submit to exit, including the job-owner relay |
| [job-lifecycle.mmd](job-lifecycle.mmd) | Mermaid state | Job states |
| [architecture.drawio](architecture.drawio) | draw.io | Editable component diagram (open in diagrams.net) |

Render Mermaid files with any Mermaid viewer (GitHub renders `.mmd` content pasted into a
```` ```mermaid ```` block) or `mmdc -i architecture.mmd -o architecture.svg`.
