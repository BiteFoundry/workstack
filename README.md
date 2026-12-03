# BiteFoundry WorkStack (`@bitefoundry/workstack`)

> **The Work App Multiplexer** — a fast, zero-friction terminal execution hub uniting **Focus**, **Board**, **Unified Plugin Inbox**, **Review**, and **OKRs** with every BiteFoundry terminal app (`outlook`, `teams`, `linear`, `atlassian`, `obsidian`, `notion`, `gdocs`, `onenote`, `sharepoint`, plus custom TOML plugins).

## Install

```sh
npm install -g @bitefoundry/workstack
bitefoundry-workstack --demo
```

Optional short alias (`workstack` or `ws`):

```sh
bitefoundry-workstack alias install --name ws
```

## Core 5 Views & App Plugin Rack

| Key | View | Highlights |
|---|---|---|
| `1` | **Focus** | Auto-ranked action queue (Overdue → Due/Scheduled Today → Started → Priority → Active OKR), blocked tasks cleanly separated below |
| `2` | **Board** | 4 columns (`Open`, `Started`, `Done`, `Dropped`), `[` / `]` status move, mouse drag-and-drop |
| `3` | **Inbox** | Unified triage feed pulled from enabled plugins (`c` convert to task, `l` link, `Enter` open in app/browser, `x` dismiss, `R` pull) |
| `4` | **Review** | Day switcher (`[` / `]`), Check-in (`C`), Worklog (`w`), Checkpoint (`k`), 7-day weekly roll-up & Markdown export (`r`) |
| `5` | **Objectives** | Quarterly OKRs + Key Results (`+` / `-` ±5%) with aligned tasks expandable directly underneath |
| `6..9` | **Apps (Plugins)** | Auto-detected BiteFoundry terminal apps + custom `~/.config/bitefoundry-workstack/plugins/*.toml`, native terminal handoff + live unread badges |

## CLI, HTTP API & MCP Server

```sh
bitefoundry-workstack                       # Launch 3-pane TUI Multiplexer
bitefoundry-workstack --demo                # Launch with rich demo data
bitefoundry-workstack focus                 # Ranked Focus queue
bitefoundry-workstack tasks add "Ship v0.1 !P1 @내일 #release ~45m ^O-001"
bitefoundry-workstack inbox pull            # Pull items from installed plugins
bitefoundry-workstack context T-0001 --md   # Clean AI-ready task context
bitefoundry-workstack report weekly         # Markdown weekly summary
bitefoundry-workstack serve                 # Hardened loopback HTTP API (127.0.0.1:8795)
bitefoundry-workstack mcp [--read-only]     # Stdio JSON-RPC 2.0 MCP server
```

## License

MIT
