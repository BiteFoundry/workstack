//! Captures real `ratatui::TestBackend` frames (120x34) from `workstack_cli::ui::draw`
//! using 100% English fictional Acme Engineering demo data, ready for `render_frames_media.mjs`.
//!
//! Run with:
//!   DEMO_THEME_MODE=dark DEMO_FRAMES_OUT=frames-dark.json cargo run --example demo_capture
//!   DEMO_THEME_MODE=light DEMO_FRAMES_OUT=frames-light.json cargo run --example demo_capture

use std::path::PathBuf;

use anyhow::Result;
use bitefoundry_theme::{
    builtin_theme, discover_themes, editorial_dark, editorial_light, ThemePickerLayout,
    ThemePickerState,
};
use bitefoundry_tui_chrome::IconSet;
use chrono::{Datelike, Duration, NaiveDate};
use ratatui::{
    backend::TestBackend,
    buffer::Buffer,
    style::{Color, Modifier},
    Terminal,
};
use serde_json::{json, Value};
use workstack_cli::{
    config::AppConfig,
    models::{CheckpointMeta, NewTask, Priority, PulledInboxItem, TaskStatus},
    plugins::{builtin_manifests, PluginRegistry},
    storage::WorkStore,
    ui::{
        self,
        state::{today, ModalState},
        ActiveView, AppState, PaneFocus, Theme,
    },
};

const DEFAULT_WIDTH: u16 = 120;
const DEFAULT_HEIGHT: u16 = 34;

fn demo_cols() -> u16 {
    std::env::var("DEMO_COLS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_WIDTH)
}

fn demo_rows() -> u16 {
    std::env::var("DEMO_ROWS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_HEIGHT)
}

const PULL_ENGINE_DETAIL: &str = "## Goal
Pull `--json` payloads from installed apps **in parallel** into the SQLite inbox.

## Checklist
- [x] Spawn workers with `JoinSet`
- [x] Mute auth / timeout failures
- [ ] Show friendly 401 re-auth hint

```rust
let out = pull_all(&mut reg, &db).await;
info!(\"synced {} apps\", out.len());
```

Ref: [ENG-214](https://linear.app/acme/issue/ENG-214)
";

const ROADMAP_REPLY_DETAIL: &str = "## Context
Elena Park asked to finalize the Q4 engineering roadmap review slot before Friday freeze.

- [ ] Confirm Thursday 15:00 UTC availability
- [ ] Share updated architecture slide deck link
- [ ] Attach OKR progress snapshot from WorkStack

> Thread: [Outlook on the web](https://outlook.office.com/mail/inbox/id/AAMk-q4-roadmap)
";

const FLICKER_DETAIL: &str = "## Bug
Dragging Kanban cards across columns triggers rapid full redraws on Windows Terminal.

### Repro
1. Open `bitefoundry-workstack` -> `2 Board`
2. Drag a card into the `Started` column
3. Move pointer rapidly across column dividers

```rust
if drag.active && last_draw.elapsed() < Duration::from_millis(16) {
    return Ok(());
}
```

Linear: [ENG-198](https://linear.app/acme/issue/ENG-198)
";

const RELEASE_DETAIL: &str = "## Release checklist
- [ ] Wait for parallel pull engine (`T-0001`) merge
- [ ] `cargo nextest run --all-targets`
- [ ] Verify `git-cliff` release notes
- [ ] Publish 6 platform binaries on npm & GitHub

```sh
node scripts/sync-version.mjs --check
git tag v0.4.2 && git push origin v0.4.2
```
";

const BETA_NOTICE_DETAIL: &str = "## Announcement draft
**WorkStack v0.4.2 beta cohort is open!**

- Focus, Board, Unified Inbox, OKRs & Daily Review
- Native plugins for Outlook, Teams, Linear, Obsidian, Jira & SharePoint
- Feedback channel: `#platform-release`

Sign-up: [Beta intake form](https://forms.acme.dev/workstack-beta)
";

const GUIDE_DETAIL: &str = "## Outline
- Install (`npm i -g @bitefoundry/workstack`, `cargo binstall`)
- Quick-add syntax: `!P1 @tomorrow ~30m #docs ^O-001`
- Drop-in TOML plugin manifests (`~/.config/bitefoundry-workstack/plugins/*.toml`)

- [x] Quick Start section
- [ ] Custom plugin manifest example
- [ ] MCP + loopback HTTP API examples
";

const ONE_ON_ONE_DETAIL: &str = "## Agenda
1. Q4 platform milestones & execution highlights
2. Staff Engineer scope & cross-team technical strategy
3. Draft Q1 OKRs for review next week

- [ ] Prepare 1-page impact summary
";

const REVIEW_TEMPLATE_DETAIL: &str = "## Weekly Review Template
- **Wins**: highest-leverage outcomes shipped this week
- **Deep work**: protected focus hours vs target
- **Next week**: top 3 non-negotiable priorities

Vault note: `Reviews/Weekly-Template.md`
";

const THEME_DETAIL: &str = "## Summary
- Unified 16 built-in themes via `bitefoundry-theme`
- Added Emerald brand overlay & live-preview Theme Picker (`T`)

See [bitefoundry-kit](https://github.com/BiteFoundry/bitefoundry-kit)
";

const CI_DETAIL: &str = "## CI matrix
| OS | Target |
|---|---|
| Windows | `x86_64-pc-windows-msvc` |
| macOS | `aarch64-apple-darwin` |
| Linux | `x86_64-unknown-linux-gnu` |

- [x] `cargo clippy --all-targets -- -D warnings`
- [x] `cargo nextest run --all-targets`
";

const SEARCH_DETAIL: &str = "## Benchmark
- 3+ chars: SQLite FTS5 `trigram` index (< 4ms p99)
- 1-2 chars: indexed `LIKE` fallback (< 8ms p99)

```sql
SELECT entity_id FROM search_fts WHERE title MATCH 'plugin';
```
";

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn is_light_mode() -> bool {
    std::env::var("DEMO_THEME_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("light"))
        .unwrap_or(false)
}

fn indexed_to_rgb(idx: u8) -> (u8, u8, u8) {
    match idx {
        0 => (24, 26, 33),
        1 => (247, 118, 142),
        2 => (158, 206, 106),
        3 => (224, 175, 104),
        4 => (122, 162, 247),
        5 => (187, 154, 247),
        6 => (125, 207, 255),
        7 => (169, 177, 214),
        8 => (86, 95, 137),
        9 => (255, 140, 160),
        10 => (175, 224, 128),
        11 => (240, 200, 130),
        12 => (148, 184, 255),
        13 => (205, 176, 255),
        14 => (155, 222, 255),
        15 => (240, 244, 252),
        16..=231 => {
            let n = idx - 16;
            let b = n % 6;
            let g = (n / 6) % 6;
            let r = n / 36;
            let map = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (map(r), map(g), map(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            (v, v, v)
        }
    }
}

fn theme_rgb(c: Color, fallback: [u8; 3]) -> [u8; 3] {
    match c {
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Indexed(idx) => {
            let (r, g, b) = indexed_to_rgb(idx);
            [r, g, b]
        }
        _ => fallback,
    }
}

fn color_to_json(c: Color) -> Value {
    match c {
        Color::Reset => Value::Null,
        Color::Rgb(r, g, b) => json!([r, g, b]),
        Color::Black => json!("Black"),
        Color::Red => json!("Red"),
        Color::Green => json!("Green"),
        Color::Yellow => json!("Yellow"),
        Color::Blue => json!("Blue"),
        Color::Magenta => json!("Magenta"),
        Color::Cyan => json!("Cyan"),
        Color::Gray => json!("Gray"),
        Color::DarkGray => json!("DarkGray"),
        Color::LightRed => json!("LightRed"),
        Color::LightGreen => json!("LightGreen"),
        Color::LightYellow => json!("LightYellow"),
        Color::LightBlue => json!("LightBlue"),
        Color::LightMagenta => json!("LightMagenta"),
        Color::LightCyan => json!("LightCyan"),
        Color::White => json!("White"),
        Color::Indexed(idx) => {
            let (r, g, b) = indexed_to_rgb(idx);
            json!([r, g, b])
        }
    }
}

fn modifier_to_flags(m: Modifier) -> u8 {
    let mut f = 0u8;
    if m.contains(Modifier::BOLD) {
        f |= 1;
    }
    if m.contains(Modifier::ITALIC) {
        f |= 2;
    }
    if m.contains(Modifier::DIM) {
        f |= 4;
    }
    if m.contains(Modifier::UNDERLINED) {
        f |= 8;
    }
    if m.contains(Modifier::REVERSED) {
        f |= 16;
    }
    f
}

fn normalize_cell_char(symbol: &str) -> char {
    let ch = symbol
        .chars()
        .find(|c| !matches!(*c, '\u{FE0E}' | '\u{FE0F}' | '\u{200D}'))
        .unwrap_or(' ');
    match ch {
        // Normalize wide symbol-fallback glyphs to exact 1-cell JetBrains Mono glyphs
        '⚠' => '!',
        '☑' => '✓',
        '☐' => '○',
        _ => ch,
    }
}

fn capture_buffer(buf: &Buffer, duration_ms: u32, bg: [u8; 3], fg: [u8; 3]) -> Value {
    let area = buf.area;
    let mut rows = Vec::with_capacity(area.height as usize);
    for y in area.y..area.bottom() {
        let mut runs: Vec<Value> = Vec::new();
        let mut cur_text = String::new();
        let mut cur_fg: Option<Color> = None;
        let mut cur_bg: Option<Color> = None;
        let mut cur_flags: u8 = 0;

        for x in area.x..area.right() {
            let cell = &buf[(x, y)];
            let ch = if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                ' '
            } else {
                normalize_cell_char(cell.symbol())
            };
            let cell_fg = cell.fg;
            let cell_bg = cell.bg;
            let mut flags = modifier_to_flags(cell.modifier);
            if ch == '✓' {
                flags &= !1;
            }

            if cur_fg == Some(cell_fg) && cur_bg == Some(cell_bg) && cur_flags == flags {
                cur_text.push(ch);
            } else {
                if !cur_text.is_empty() {
                    runs.push(json!([
                        cur_text,
                        color_to_json(cur_fg.unwrap_or(Color::Reset)),
                        color_to_json(cur_bg.unwrap_or(Color::Reset)),
                        cur_flags
                    ]));
                    cur_text.clear();
                }
                cur_text.push(ch);
                cur_fg = Some(cell_fg);
                cur_bg = Some(cell_bg);
                cur_flags = flags;
            }
        }
        if !cur_text.is_empty() {
            runs.push(json!([
                cur_text,
                color_to_json(cur_fg.unwrap_or(Color::Reset)),
                color_to_json(cur_bg.unwrap_or(Color::Reset)),
                cur_flags
            ]));
        }
        rows.push(Value::Array(runs));
    }

    json!({
        "duration_ms": duration_ms,
        "bg": bg,
        "fg": fg,
        "rows": rows,
    })
}

fn frame_palette(theme: &Theme) -> ([u8; 3], [u8; 3]) {
    let t = theme.tokens();
    let default_bg = if t.is_light {
        [255, 255, 255]
    } else {
        [16, 18, 22]
    };
    let default_fg = if t.is_light {
        [20, 24, 31]
    } else {
        [240, 244, 250]
    };
    (
        theme_rgb(t.bg_canvas, default_bg),
        theme_rgb(t.fg_primary, default_fg),
    )
}

fn render_and_capture(state: &mut AppState, duration_ms: u32) -> Value {
    let backend = TestBackend::new(demo_cols(), demo_rows());
    let mut terminal = Terminal::new(backend).expect("terminal init");
    terminal
        .draw(|f| ui::draw(f, state))
        .expect("ratatui draw failed");
    let (bg, fg) = frame_palette(&state.theme);
    capture_buffer(terminal.backend().buffer(), duration_ms, bg, fg)
}

fn build_theme_picker_at(active_id: &str, preview_id: &str) -> ThemePickerState {
    let catalog = discover_themes(&[]);
    let mut picker = ThemePickerState::new(catalog, active_id);
    if let Some(pos) = picker
        .filtered
        .iter()
        .position(|&idx| picker.entries[idx].id == preview_id)
    {
        picker.selected = pos;
    }
    picker
}

fn seed_objective(
    store: &WorkStore,
    quarter: &str,
    title: &str,
    key_results: &[(&str, &str, u8)],
) -> Result<String> {
    let objective = store.create_objective(quarter, title)?;
    for (kr_title, target, progress) in key_results {
        let kr = store.add_key_result(&objective.id, kr_title, target)?;
        store.set_kr_progress(&kr.id, *progress)?;
    }
    Ok(objective.id)
}

fn seed_subtasks(store: &WorkStore, task_id: &str, items: &[(&str, bool)]) -> Result<()> {
    for (title, done) in items {
        let subtask = store.add_subtask(task_id, title)?;
        if *done {
            store.set_subtask_done(subtask.id, true)?;
        }
    }
    Ok(())
}

fn tags(items: &[&str]) -> Vec<String> {
    items.iter().map(|t| (*t).to_string()).collect()
}

fn inbox_item(
    plugin_id: &str,
    source_ref: &str,
    source_url: Option<&str>,
    title: &str,
    summary: &str,
) -> PulledInboxItem {
    PulledInboxItem {
        plugin_id: plugin_id.into(),
        source_ref: source_ref.into(),
        source_url: source_url.map(str::to_string),
        title: title.into(),
        summary: summary.into(),
        activity: None,
    }
}

fn seed_english_demo(store: &WorkStore, day0: NaiveDate) -> Result<()> {
    let day = |offset: i64| {
        (day0 + Duration::days(offset))
            .format("%Y-%m-%d")
            .to_string()
    };
    let quarter = format!("{}-Q{}", day0.year(), day0.month0() / 3 + 1);

    // Quarterly Objectives & Key Results
    let ship = seed_objective(
        store,
        &quarter,
        "Ship WorkStack v0.4",
        &[
            ("Focus, Board, Inbox & OKRs", "5 views", 90),
            ("Parallel plugin inbox pull", "9/9 apps", 75),
            ("Sub-20ms FTS5 workspace search", "<20ms p99", 65),
        ],
    )?;
    let ux = seed_objective(
        store,
        &quarter,
        "Unify Terminal UX",
        &[
            ("Shared keymap & mouse hit-maps", "9 apps", 70),
            ("16 themes + live picker parity", "100%", 85),
        ],
    )?;
    let rhythm = seed_objective(
        store,
        &quarter,
        "Weekly Deep Work Rhythm",
        &[
            ("12h+ deep-work blocks weekly", "12h/wk", 80),
            ("Daily check-in & review streak", "5/5 days", 95),
            ("Inbox zero before Friday", "4 weeks", 55),
        ],
    )?;

    // Tasks across Open, Started, Done, Dropped
    let pull_engine = store.create_task(NewTask {
        title: "Parallel plugin inbox pull".into(),
        detail: PULL_ENGINE_DETAIL.into(),
        status: Some(TaskStatus::Started),
        priority: Some(Priority::P0),
        due: Some(day(0)),
        estimate_minutes: Some(120),
        tags: tags(&["rust", "plugins"]),
        objective_ids: vec![ship.clone()],
        source_plugin: Some("linear".into()),
        source_ref: Some("ENG-214".into()),
        source_url: Some("https://linear.app/acme/issue/ENG-214".into()),
        ..Default::default()
    })?;
    let _roadmap_reply = store.create_task(NewTask {
        title: "Reply: Q4 roadmap sign-off".into(),
        detail: ROADMAP_REPLY_DETAIL.into(),
        priority: Some(Priority::P1),
        due: Some(day(-1)),
        estimate_minutes: Some(20),
        tags: tags(&["email", "roadmap"]),
        source_plugin: Some("outlook".into()),
        source_ref: Some("AAMk-q4-roadmap".into()),
        source_url: Some("https://outlook.office.com/mail/inbox/id/AAMk-q4-roadmap".into()),
        ..Default::default()
    })?;
    let flicker = store.create_task(NewTask {
        title: "ENG-198 Throttle board redraws".into(),
        detail: FLICKER_DETAIL.into(),
        status: Some(TaskStatus::Started),
        priority: Some(Priority::P1),
        due: Some(day(1)),
        scheduled: Some(day(0)),
        estimate_minutes: Some(90),
        tags: tags(&["tui", "perf"]),
        objective_ids: vec![ux.clone()],
        source_plugin: Some("linear".into()),
        source_ref: Some("ENG-198".into()),
        source_url: Some("https://linear.app/acme/issue/ENG-198".into()),
        ..Default::default()
    })?;
    let release = store.create_task(NewTask {
        title: "Cut v0.4.2 & publish binaries".into(),
        detail: RELEASE_DETAIL.into(),
        priority: Some(Priority::P0),
        due: Some(day(3)),
        estimate_minutes: Some(45),
        tags: tags(&["release"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let _beta_notice = store.create_task(NewTask {
        title: "Teams: announce v0.4 cohort".into(),
        detail: BETA_NOTICE_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(2)),
        estimate_minutes: Some(30),
        tags: tags(&["comms", "release"]),
        objective_ids: vec![ship.clone()],
        source_plugin: Some("teams".into()),
        source_ref: Some("chat:19:release-train".into()),
        source_url: Some("https://teams.microsoft.com/l/chat/19:release-train/0".into()),
        ..Default::default()
    })?;
    let _one_on_one = store.create_task(NewTask {
        title: "Prep 1:1 agenda with Elena".into(),
        detail: ONE_ON_ONE_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(1)),
        scheduled: Some(day(0)),
        estimate_minutes: Some(30),
        tags: tags(&["people", "1on1"]),
        objective_ids: vec![rhythm.clone()],
        ..Default::default()
    })?;
    let guide = store.create_task(NewTask {
        title: "Publish plugin manifest guide".into(),
        detail: GUIDE_DETAIL.into(),
        priority: Some(Priority::P2),
        due: Some(day(4)),
        estimate_minutes: Some(60),
        tags: tags(&["docs"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let _review_template = store.create_task(NewTask {
        title: "Refine Obsidian review template".into(),
        detail: REVIEW_TEMPLATE_DETAIL.into(),
        priority: Some(Priority::P3),
        due: Some(day(6)),
        estimate_minutes: Some(25),
        tags: tags(&["review", "obsidian"]),
        objective_ids: vec![rhythm.clone()],
        source_plugin: Some("obsidian".into()),
        source_ref: Some("Reviews/Weekly-Template.md".into()),
        ..Default::default()
    })?;
    let theme_task = store.create_task(NewTask {
        title: "Unify 16 theme tokens".into(),
        detail: THEME_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P1),
        estimate_minutes: Some(120),
        tags: tags(&["theme", "tui"]),
        objective_ids: vec![ux.clone()],
        ..Default::default()
    })?;
    let ci_task = store.create_task(NewTask {
        title: "Verify 3-OS release CI matrix".into(),
        detail: CI_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P1),
        estimate_minutes: Some(60),
        tags: tags(&["ci"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let search_task = store.create_task(NewTask {
        title: "Benchmark FTS5 trigram search".into(),
        detail: SEARCH_DETAIL.into(),
        status: Some(TaskStatus::Done),
        priority: Some(Priority::P2),
        estimate_minutes: Some(90),
        tags: tags(&["search", "sqlite"]),
        objective_ids: vec![ship.clone()],
        ..Default::default()
    })?;
    let _dropped = store.create_task(NewTask {
        title: "Legacy flat-JSON export".into(),
        detail: "Replaced by structured Markdown weekly reports (`review --weekly --md`).".into(),
        status: Some(TaskStatus::Dropped),
        priority: Some(Priority::P3),
        tags: tags(&["export"]),
        ..Default::default()
    })?;

    // Release is cleanly blocked on the parallel pull engine
    store.add_dependency(&release.id, &pull_engine.id)?;

    seed_subtasks(
        store,
        &pull_engine.id,
        &[
            ("Parallel JoinSet pull runner", true),
            ("Mute timeout & offline plugin errors", true),
            ("Friendly HTTP 401 re-auth prompt", false),
        ],
    )?;
    seed_subtasks(
        store,
        &flicker.id,
        &[
            ("Reproduce drag flicker on Windows Terminal", true),
            ("Gate redraws with 16ms frame pacer", false),
            ("Verify smooth resize on macOS", false),
        ],
    )?;
    seed_subtasks(
        store,
        &guide.id,
        &[
            ("Quick Start & install docs", true),
            ("Custom TOML plugin manifest example", false),
        ],
    )?;
    seed_subtasks(
        store,
        &release.id,
        &[
            ("Verify git-cliff changelog", false),
            ("Run npm publish dry-run", false),
        ],
    )?;

    // 5 days of check-ins, deep worklogs & a structured checkpoint
    for (offset, time) in [
        (-4, "09:05"),
        (-3, "08:55"),
        (-2, "09:10"),
        (-1, "09:00"),
        (0, "09:15"),
    ] {
        store.add_checkin(&day(offset), time)?;
    }

    let logs: [(i64, Option<&str>, i64, &str); 8] = [
        (
            -4,
            Some(search_task.id.as_str()),
            90,
            "Benchmarked FTS5 trigram vs unicode61 index latency",
        ),
        (
            -3,
            Some(ci_task.id.as_str()),
            60,
            "Wired GitHub Actions release matrix across 3 OS targets",
        ),
        (-3, None, 30, "Weekly planning & inbox zero triage"),
        (
            -2,
            Some(search_task.id.as_str()),
            45,
            "Added short-query indexed LIKE fallback tests",
        ),
        (
            -2,
            Some(flicker.id.as_str()),
            50,
            "Captured Kanban drag redraw trace on Windows Terminal",
        ),
        (
            -1,
            Some(theme_task.id.as_str()),
            120,
            "Verified 16 built-in themes + Emerald accent parity",
        ),
        (
            -1,
            Some(pull_engine.id.as_str()),
            45,
            "Sketched JoinSet worker fan-out & timeout budget",
        ),
        (
            0,
            Some(pull_engine.id.as_str()),
            75,
            "Implemented JoinSet timeout guard & kill_on_drop",
        ),
    ];
    for (offset, task_id, minutes, text) in logs {
        store.add_worklog(&day(offset), task_id, Some(minutes), text)?;
    }

    store.add_checkpoint(
        &day(0),
        &pull_engine.id,
        "Pull engine 80% done — parallel workers & timeout guards live",
        CheckpointMeta {
            done: vec![
                "Parallel JoinSet pull runner".into(),
                "Muted timeout & offline status".into(),
            ],
            next: vec![
                "Friendly HTTP 401 re-auth banner".into(),
                "Wire live unread counts in rail".into(),
            ],
            blockers: vec!["Confirm expired-token exit code in Teams CLI".into()],
        },
    )?;

    // Unified Plugin Inbox across Outlook, Teams, Linear, Obsidian, Atlassian, SharePoint
    let daily_note = format!("Daily/{}.md", day(-1));
    store.upsert_plugin_inbox_items(&[
        inbox_item(
            "outlook",
            "AAMk-q4-okr-sync",
            Some("https://outlook.office.com/mail/inbox/id/AAMk-q4-okr-sync"),
            "Re: Q4 Engineering Budget & OKR Review",
            "From Elena Park · Can we lock Thursday 3pm UTC? Attached updated headcount rollup.",
        ),
        inbox_item(
            "teams",
            "chat:19:platform-release@thread.v2",
            Some("https://teams.microsoft.com/l/chat/19:platform-release@thread.v2/0"),
            "#platform-release",
            "Marcus Chen: v0.4.2 code freeze is Friday 17:00 UTC · 3 unread replies",
        ),
        inbox_item(
            "linear",
            "ENG-221",
            Some("https://linear.app/acme/issue/ENG-221"),
            "ENG-221 Live theme preview border contrast in light mode",
            "Assigned to you · Priya Patel · Affects Daylight Light & Editorial Light modals",
        ),
        inbox_item(
            "obsidian",
            &format!("{daily_note}::Weekly Review: protect three 2h deep-work blocks"),
            None,
            "Weekly Review: protect three 2h deep-work blocks",
            &format!("Daily Note · {daily_note}:14 · #rhythm"),
        ),
        inbox_item(
            "atlassian",
            "OPS-104",
            Some("https://acme.atlassian.net/browse/OPS-104"),
            "OPS-104 Rotate staging OAuth client secrets",
            "Jira Task · In Progress · Priority High · Assigned to you",
        ),
        inbox_item(
            "sharepoint",
            "drive:eng-hub/Q4-Architecture-Review.xlsx",
            Some("https://acme.sharepoint.com/sites/eng/Q4-Architecture-Review.xlsx"),
            "Q4-Architecture-Review.xlsx updated",
            "Engineering Hub · Modified by David Kim · 2 new comments",
        ),
        inbox_item(
            "outlook",
            "AAMk-ci-runners",
            Some("https://outlook.office.com/mail/inbox/id/AAMk-ci-runners"),
            "Invoice approval: macOS ARM CI runners (Dec)",
            "From Finance Ops · Please approve 4 additional build runners by Friday.",
        ),
    ])?;

    Ok(())
}

fn main() -> Result<()> {
    let light_mode = is_light_mode();
    let base_theme_id = if light_mode {
        "editorial-light"
    } else {
        "editorial-dark"
    };
    let base_tokens = if light_mode {
        editorial_light()
    } else {
        editorial_dark()
    };
    let base_theme = Theme::from_tokens(&base_tokens, base_theme_id);

    let store = WorkStore::open_in_memory()?;
    seed_english_demo(&store, today())?;

    let config = AppConfig::default();
    let mut state = AppState::new(
        store,
        config.clone(),
        "acme-eng",
        false,
        base_theme.clone(),
        IconSet::unicode(),
    );

    // Deterministic built-in plugin registry (no host PATH or local user plugin leaks)
    state.plugins = PluginRegistry::from_manifests(builtin_manifests(), &config);
    let active_apps = [
        "outlook",
        "teams",
        "linear",
        "obsidian",
        "atlassian",
        "sharepoint",
    ];
    for p in state.plugins.list_mut() {
        p.installed = active_apps.contains(&p.id());
    }
    let cols = demo_cols();
    state.sidebar_width = if cols >= 140 { 20 } else { 19 };
    state.inspector_width = if cols >= 140 { 46 } else { 36 };
    state.reload_all();

    let mut frames = Vec::new();

    // Frame 1: Focus view with Inspector open on the P0 Started task (Markdown + checklist + Linear chip)
    state.set_view(ActiveView::Focus);
    state.pane_focus = PaneFocus::Main;
    state.inspector_open = Some(true);
    state.select_task("T-0001");
    frames.push(render_and_capture(&mut state, 2300));

    // Frame 2: Board view (4-column Kanban with auto-collapsed Inspector)
    state.inspector_open = None;
    state.set_view(ActiveView::Board);
    state.board_col = 1; // Started column
    state.board_row[1] = 0;
    state.sync_inspector();
    frames.push(render_and_capture(&mut state, 2100));

    // Frame 3: Unified Plugin Inbox view (Outlook, Teams, Linear, Obsidian, Atlassian, SharePoint)
    state.set_view(ActiveView::Inbox);
    state.inbox_filter = None;
    state.inbox_selected = 0;
    state.sync_inspector();
    frames.push(render_and_capture(&mut state, 2100));

    // Frame 4: Objectives & Key Results view
    state.set_view(ActiveView::Objectives);
    state.obj_selected = 1; // First Key Result under O-001
    state.sync_inspector();
    frames.push(render_and_capture(&mut state, 2100));

    // Frame 5: Daily & Weekly Review view (check-in, worklogs, structured checkpoint)
    state.set_view(ActiveView::Review);
    state.review_scroll = 0;
    frames.push(render_and_capture(&mut state, 2100));

    // Frames 6-8: Live-Preview Theme Picker (`T`) cycling 3 distinct built-in themes
    state.set_view(ActiveView::Focus);
    state.select_task("T-0001");
    let theme_steps: &[&str] = if light_mode {
        &["daylight-light", "catppuccin-latte", "gruvbox-light"]
    } else {
        &["catppuccin-mocha", "tokyo-night", "gruvbox-dark"]
    };

    for theme_id in theme_steps {
        let tokens = builtin_theme(theme_id).expect("builtin theme");
        state.theme = Theme::from_tokens(&tokens, *theme_id);
        let picker = build_theme_picker_at(base_theme_id, theme_id);
        state.modal = Some(ModalState::ThemePicker {
            state: Box::new(picker),
            layout: ThemePickerLayout::default(),
            original: Box::new(base_theme.clone()),
        });
        frames.push(render_and_capture(&mut state, 950));
        state.modal = None;
    }

    let (spec_bg, spec_fg) = frame_palette(&base_theme);
    let spec = json!({
        "title": "workstack — Acme Engineering",
        "badge": format!("@bitefoundry/workstack v{}", env!("CARGO_PKG_VERSION")),
        "mode": if light_mode { "light" } else { "dark" },
        "width": demo_cols(),
        "height": demo_rows(),
        "bg": spec_bg,
        "fg": spec_fg,
        "frames": frames,
    });

    let out_json = env_path("DEMO_FRAMES_OUT").unwrap_or_else(|| {
        PathBuf::from("target").join("demo-frames").join(format!(
            "workstack-{}.json",
            if light_mode { "light" } else { "dark" }
        ))
    });
    if let Some(parent) = out_json.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_json, serde_json::to_string(&spec)?)?;
    println!(
        "Wrote {} frames ({}) to {}",
        frames.len(),
        if light_mode { "light" } else { "dark" },
        out_json.display()
    );
    Ok(())
}
