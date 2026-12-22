# BiteFoundry WorkStack (`@bitefoundry/workstack`)

> **The Work App Multiplexer** — a fast, zero-friction terminal execution hub uniting **Focus**, **Board**, **Unified Plugin Inbox**, **Review**, and **OKRs** with every BiteFoundry terminal app (`outlook`, `teams`, `linear`, `atlassian`, `obsidian`, `notion`, `gdocs`, `onenote`, `sharepoint`, plus custom TOML plugins).

[![BiteFoundry/workstack MCP server](https://glama.ai/mcp/servers/BiteFoundry/workstack/badges/score.svg)](https://glama.ai/mcp/servers/BiteFoundry/workstack)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://bitefoundry.dev/assets/demos/workstack-dark.avif?v=20261221-4" type="image/avif">
  <source media="(prefers-color-scheme: light)" srcset="https://bitefoundry.dev/assets/demos/workstack-light.avif?v=20261221-4" type="image/avif">
  <img alt="WorkStack TUI Demo" src="https://bitefoundry.dev/assets/demos/workstack.gif?v=20261221-4">
</picture>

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
| `2` | **Board** | 4 columns (`Open`, `Started`, `Done`, `Dropped`), `h` / `l` pick a column, `H` / `L` (or `<` / `>`) move the card, mouse drag-and-drop |
| `3` | **Inbox** | Unified triage feed pulled from enabled plugins: `Enter` reads the item in the in-app Reader, `o` opens it in the native app, `O` in the browser, `c` converts to a task, `l` links, `x` dismisses, `R` pulls |
| `4` | **Review** | Day switcher (`h` / `l`, `←` / `→` or `<` / `>`), Check-in (`C`), Worklog (`w`), Checkpoint (`K`), 7-day weekly roll-up & Markdown export (`r`) |
| `5` | **Objectives** | Quarterly OKRs + Key Results (`+` / `-` ±5%, `e` sets an exact %) with aligned tasks expandable directly underneath |
| `6..9` | **Apps (Plugins)** | Auto-detected BiteFoundry terminal apps + custom drop-in `plugins/*.toml` manifests, native terminal handoff + live unread badges |

`j` / `k` (or `↓` / `↑`) move everywhere; `Enter` on a task or inbox item opens the **in-app Reader**
(`o` native app · `O` browser · `y` copy · `Esc` close), so reading never leaves WorkStack.
`--no-nerd-fonts` switches every glyph to plain ASCII; `NO_COLOR` and `--theme <id>` (or `T` for the
live Theme Picker) are honoured.

<details>
<summary><b>Full keyboard reference</b> (generated from the action registry)</summary>

<!-- keys:begin -->
| Keys | Action | Group |
|---|---|---|
| `s` | Start task | Task |
| `d` | Complete task (works even when blocked) | Task |
| `Enter` | Read item / page inside WorkStack | Task |
| `O` | Open external web URL in browser | Task |
| `p` | Cycle priority P0→P3 | Task |
| `x` | Drop task | Task |
| `o` | Reopen task | Task |
| `e` | Edit details inline (Esc/Ctrl+S saves) | Task |
| `n` | Add step (subtask) | Task |
| `Space` | Toggle selected step | Task |
| `]` | Next inspector tab | Task |
| `[` | Previous inspector tab | Task |
| `K` | Checkpoint selected task | Task |
| `D` `Del` | Delete permanently (Shift+Y confirms) | Task |
| `o` | Open in native BiteFoundry app TUI | Inbox |
| `c` | Convert item to task | Inbox |
| `l` | Link item to an existing task | Inbox |
| `x` | Dismiss item | Inbox |
| `R` | Pull app inboxes now | Inbox |
| `f` | Cycle app filter | Inbox |
| `I` | Capture a manual inbox item | Inbox |
| `h` `←` | Previous column | Board |
| `l` `→` | Next column | Board |
| `H` `<` | Move card to previous column | Board |
| `L` `>` | Move card to next column | Board |
| `h` `←` `<` | Previous day | Review |
| `l` `→` `>` | Next day | Review |
| `C` | Check in (arrival time) | Review |
| `w` | Log work (~30m adds minutes) | Review |
| `K` | Structured checkpoint | Review |
| `r` | Copy daily review Markdown | Review |
| `+` | Key result +5% | Objectives |
| `-` | Key result −5% | Objectives |
| `e` | Set key result % exactly | Objectives |
| `Space` | Fold / unfold objective | Objectives |
| `n` | New key result | Objectives |
| `N` | New objective | Objectives |
| `Ctrl+K` | Command palette (fuzzy actions) | Global |
| `a` | Quick add (!P1 @내일 #tag ~30m ^O-001) | Global |
| `/` | Search everything | Global |
| `u` `Ctrl+Z` | Undo last change | Global |
| `Tab` | Next pane | Global |
| `Shift+Tab` | Previous pane | Global |
| `i` | Toggle inspector drawer | Global |
| `z` | Zoom focused pane | Global |
| `j` `↓` | Move down | Global |
| `k` `↑` | Move up | Global |
| `PgDn` | Page down | Global |
| `PgUp` | Page up | Global |
| `Esc` | Back / clear selection | Global |
| `W` | Switch workspace | Global |
| `T` | Theme picker (live preview) | Global |
| `?` | Help | Global |
| `q` `Ctrl+C` | Quit | Global |
| `1` | Focus view | Views |
| `2` | Board view | Views |
| `3` | Unified inbox | Views |
| `4` | Daily & weekly review | Views |
| `5` | Objectives & key results | Views |
| `6-9` | Open app TUI (returns here on exit) | Views |
| `g f` | Go to Focus | Go |
| `g b` | Go to Board | Go |
| `g i` | Go to Inbox | Go |
| `g r` | Go to Review | Go |
| `g o` | Go to Objectives | Go |
| `y i` | Yank task ID | Yank |
| `y t` | Yank task title | Yank |
| `y c` | Yank AI context Markdown | Yank |
| `y r` | Yank weekly report Markdown | Yank |
<!-- keys:end -->

</details>

`tests/docs_sync.rs` fails the build whenever this table and the in-app registry drift apart.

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
bitefoundry-workstack doctor                # Config/data paths, database and plugin health
bitefoundry-workstack -w <name> doctor --repair  # Back up and re-init a corrupt workspace DB
```

## Security & Privacy

- **Local-only.** Every workspace is one SQLite file on your machine. WorkStack has no account,
  no telemetry and no cloud sync.
- **Plugins are your own CLIs.** `inbox pull` and the Reader run the installed app CLIs
  (`outlook`, `teams`, …) directly — never through a shell — with `{source_ref}` passed as a
  single argument. Those apps use their own sign-in; WorkStack only stores the items they print.
- **Network.** The TUI and CLI open no connections of their own. `serve` binds loopback
  (`127.0.0.1:8795`) with a per-session Bearer token printed to stderr plus Host/Origin guards,
  and refuses non-loopback binds without an explicit token. `update` contacts GitHub Releases
  only when you run it.

| What | Windows | macOS | Linux |
|---|---|---|---|
| Config (`config.toml`, `plugins/*.toml`) | `%APPDATA%\bitefoundry-workstack\` | `~/Library/Application Support/bitefoundry-workstack/` | `~/.config/bitefoundry-workstack/` |
| Data (`workspaces/<name>.db`) | `%LOCALAPPDATA%\bitefoundry-workstack\` | `~/Library/Application Support/bitefoundry-workstack/` | `~/.local/share/bitefoundry-workstack/` |

`WORKSTACK_CONFIG_DIR` and `WORKSTACK_DATA_DIR` override those directories (for example to keep
data on an encrypted volume). `bitefoundry-workstack doctor` prints the exact paths in use.

**Deleting your data:** quit WorkStack, then delete a single `workspaces/<name>.db` file, or the
whole data directory to remove every workspace (and the config directory for settings and
plugins):

```powershell
Remove-Item -Recurse -Force "$env:LOCALAPPDATA\bitefoundry-workstack"   # Windows
```

```sh
rm -rf ~/.local/share/bitefoundry-workstack                             # Linux
```

### Verifying Release Binaries

Download the release asset and its matching `SHA256SUMS.txt` from the same GitHub Release. Current releases publish `SHA256SUMS.txt` and GitHub build-provenance attestations for release archives (`.tar.gz`/`.zip`), standalone Windows x64 `bitefoundry-workstack.exe`, and `SHA256SUMS.txt` itself (npm packages also publish with `--provenance`):

```sh
# Verify build provenance for a downloaded archive or bitefoundry-workstack.exe (and optionally SHA256SUMS.txt)
gh attestation verify bitefoundry-workstack.exe --repo BiteFoundry/workstack
gh attestation verify SHA256SUMS.txt --repo BiteFoundry/workstack

# Verify SHA-256 checksum (confirm your downloaded filename prints "OK")
sha256sum -c SHA256SUMS.txt --ignore-missing
```

Windows executables are not yet Authenticode-signed; verify downloaded binaries with `gh attestation verify` or `SHA256SUMS.txt` before running.

### Custom plugins (OneNote example)

Drop a TOML manifest into the config directory's `plugins/` folder. A file whose `id` matches a
built-in replaces it — for example OneNote (`onenote pages` requires a section key, so the
built-in manifest omits `[inbox]` until you configure your section), saved as
`%APPDATA%\bitefoundry-workstack\plugins\onenote.toml` (Linux:
`~/.config/bitefoundry-workstack/plugins/onenote.toml`):

```toml
id = "onenote"
name = "OneNote (work)"
icon = "📓"
ascii = "1"
accent = "#7719AA"
bin = "onenote"

[tui]
command = ["onenote"]

[inbox]
command = ["onenote", "pages", "<section-key>", "--json"]
parser = "onenote"
timeout_secs = 60
read_item = ["onenote", "read", "{source_ref}"]
```

## License

MIT
