//! Deterministic `TestBackend` snapshots of the demo workspace: every view at 120×36, 80×24
//! and 60×20, in Unicode and `--no-nerd-fonts` ASCII mode, plus the in-app Reader. Light and
//! `NO_COLOR` renders must keep the exact same layout; `NO_COLOR` must emit no colour at all.
//!
//! Dates and weekday names (the demo is seeded relative to today) are normalized to `<today+1>`
//! and `Ddd` so the snapshots are stable on any day.

use std::collections::BTreeSet;

use bitefoundry_theme::{builtin_theme, editorial_dark, no_color};
use bitefoundry_tui_chrome::IconSet;
use chrono::Duration;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Terminal;
use unicode_width::UnicodeWidthStr;
use workstack_cli::config::AppConfig;
use workstack_cli::models::PulledInboxItem;
use workstack_cli::plugins::{builtin_manifests, PluginRegistry};
use workstack_cli::storage::{seed_demo_workspace, WorkStore};
use workstack_cli::ui::state::{fmt_day, today, ModalState};
use workstack_cli::ui::{draw, handle_key, ActiveView, AppState, Theme};

const SIZES: [(u16, u16); 3] = [(120, 36), (80, 24), (60, 20)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    Dark,
    Light,
    NoColor,
    Ascii,
}

fn theme(look: Look) -> Theme {
    match look {
        Look::Dark | Look::Ascii => Theme::from_tokens(&editorial_dark(), "editorial-dark"),
        Look::Light => Theme::from_tokens(
            &builtin_theme("editorial-light").expect("built-in editorial-light"),
            "editorial-light",
        ),
        Look::NoColor => Theme::from_tokens(&no_color(), "no-color"),
    }
}

/// Demo workspace with only the built-in manifests, none installed: snapshots never depend on
/// the machine's `PATH`, plugins directory or saved config.
fn demo_state(look: Look) -> AppState {
    let store = WorkStore::open_in_memory().expect("in-memory store");
    seed_demo_workspace(&store, today()).expect("seed demo");
    let icons = if look == Look::Ascii {
        IconSet::ascii()
    } else {
        IconSet::unicode()
    };
    let mut state = AppState::new(
        store,
        AppConfig::default(),
        "demo",
        true,
        theme(look),
        icons,
    );
    state.plugins = PluginRegistry::from_manifests(builtin_manifests(), &AppConfig::default());
    for status in state.plugins.list_mut() {
        status.installed = false;
        status.bin_path = None;
    }
    state.reload_all();
    state.toasts.clear();
    state
}

fn frame(state: &mut AppState, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|f| draw(f, state)).expect("draw");
    terminal.backend().buffer().clone()
}

fn text(buf: &Buffer) -> String {
    text_in(buf, buf.area)
}

/// Normalized text of `area` only.
fn text_in(buf: &Buffer, area: Rect) -> String {
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut row = String::new();
        let mut x = area.left();
        while x < area.right() {
            let symbol = buf[(x, y)].symbol();
            row.push_str(symbol);
            // A wide glyph owns the next cell too.
            x += u16::try_from(symbol.width().max(1)).unwrap_or(1);
        }
        out.push_str(row.trim_end());
        out.push('\n');
    }
    normalize_weekdays(&normalize_years(&normalize_dates(&out)))
}

fn marker(offset: i64) -> String {
    match offset {
        0 => "<today>".to_string(),
        n if n > 0 => format!("<today+{n}>"),
        n => format!("<today{n}>"),
    }
}

/// Replaces `YYYY-MM-DD` and `MM-DD` dates within half a year of today with `<today±N>`.
fn normalize_dates(screen: &str) -> String {
    let mut out = screen.to_string();
    let now = today();
    let window = -180_i64..=180;
    for offset in window.clone() {
        out = out.replace(&fmt_day(now + Duration::days(offset)), &marker(offset));
    }
    for offset in window {
        let short = (now + Duration::days(offset)).format("%m-%d").to_string();
        out = out.replace(&short, &marker(offset));
    }
    out
}

/// Replaces what is left of calendar text after `normalize_dates`: quarters (`2026-Q4`) and
/// dates cut short by truncation (`2026-12-0`).
fn normalize_years(screen: &str) -> String {
    let chars: Vec<char> = screen.chars().collect();
    let mut out = String::with_capacity(screen.len());
    let mut i = 0;
    while i < chars.len() {
        let year = i + 5 < chars.len()
            && (i == 0 || !chars[i - 1].is_ascii_digit())
            && chars[i..i + 4].iter().all(char::is_ascii_digit)
            && chars[i + 4] == '-';
        if year && chars[i + 5] == 'Q' {
            out.push_str("<quarter>");
            i += 7.min(chars.len() - i);
        } else if year && chars[i + 5].is_ascii_digit() {
            out.push_str("<date>");
            i += 5;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '-') {
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Replaces whole-word weekday names (`Fri`, `Fr`) with `Ddd` / `Dd`.
fn normalize_weekdays(screen: &str) -> String {
    const NAMES: [&str; 14] = [
        "Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun", "Mo", "Tu", "We", "Th", "Fr", "Sa", "Su",
    ];
    let chars: Vec<char> = screen.chars().collect();
    let mut out = String::with_capacity(screen.len());
    let mut i = 0;
    while i < chars.len() {
        let starts_word =
            chars[i].is_ascii_alphabetic() && (i == 0 || !chars[i - 1].is_alphanumeric());
        if !starts_word {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let end = (i..chars.len())
            .find(|&j| !chars[j].is_ascii_alphabetic())
            .unwrap_or(chars.len());
        let word: String = chars[i..end].iter().collect();
        let boundary = chars.get(end).is_none_or(|c| !c.is_alphanumeric());
        if boundary && NAMES.contains(&word.as_str()) {
            out.push_str(if word.len() == 3 { "Ddd" } else { "Dd" });
        } else {
            out.push_str(&word);
        }
        i = end;
    }
    out
}

/// Fails with the first differing line instead of two whole screens.
fn assert_same_layout(actual: &str, expected: &str, what: &str) {
    if actual == expected {
        return;
    }
    let first = actual
        .lines()
        .zip(expected.lines())
        .enumerate()
        .find(|(_, (a, e))| a != e);
    match first {
        Some((n, (a, e))) => panic!("{what}: line {n} differs\n  got: {a}\n want: {e}"),
        None => panic!("{what}: line counts differ"),
    }
}

struct Views {
    text: String,
    /// `text` with the Inspector blanked out (its Markdown differs by design under `NO_COLOR`).
    masked: String,
    /// Each view's buffer and Inspector rect (Markdown is rendered there).
    frames: Vec<(Buffer, Rect)>,
    /// Every non-ASCII character of the workspace's own data.
    user_chars: BTreeSet<char>,
}

fn views(look: Look, width: u16, height: u16) -> Views {
    let mut state = demo_state(look);
    let mut all = String::new();
    let mut masked = String::new();
    let mut frames = Vec::new();
    for view in ActiveView::ALL {
        state.set_view(view);
        let buf = frame(&mut state, width, height);
        let inspector = state.pane_rects.inspector;
        all.push_str(&format!("── {view:?} ──\n{}", text(&buf)));
        let mut blank = buf.clone();
        for pos in inspector.positions() {
            blank[pos].set_symbol(" ");
        }
        masked.push_str(&text(&blank));
        frames.push((buf, inspector));
    }
    Views {
        text: all,
        masked,
        frames,
        user_chars: user_chars(&state),
    }
}

/// Non-ASCII characters stored in the workspace (titles, details, logs, inbox items).
fn user_chars(state: &AppState) -> BTreeSet<char> {
    let store = &state.store;
    let tasks = store.list_tasks(None).expect("tasks");
    let mut json = serde_json::to_string(&tasks).expect("json");
    for task in &tasks {
        let steps = store.list_subtasks(&task.id).expect("steps");
        json.push_str(&serde_json::to_string(&steps).expect("json"));
    }
    let objectives = store.list_objectives().expect("objectives");
    json.push_str(&serde_json::to_string(&objectives).expect("json"));
    let logs = store
        .list_worklogs_range("0001-01-01", "9999-12-31")
        .expect("worklogs");
    json.push_str(&serde_json::to_string(&logs).expect("json"));
    let inbox = store.list_inbox(None, true).expect("inbox");
    json.push_str(&serde_json::to_string(&inbox).expect("json"));
    json.chars().filter(|c| !c.is_ascii()).collect()
}

/// Glyphs `bitefoundry-html`'s Markdown renderer draws (it has no ASCII mode yet); allowed only
/// inside the Inspector where task details are rendered.
const MARKDOWN_GLYPHS: &[&str] = &["▎", "▸", "┌", "─", "│", "└", "↗", "•", "◦", "☐", "☑"];

fn press(state: &mut AppState, code: KeyCode) {
    handle_key(state, KeyEvent::new(code, KeyModifiers::NONE));
}

/// Opens the Reader on a fresh Outlook inbox item (with or without a web URL).
fn reader_state(with_url: bool) -> AppState {
    let mut state = demo_state(Look::Dark);
    let item = PulledInboxItem {
        plugin_id: "outlook".into(),
        source_ref: "snapshot-ref".into(),
        source_url: with_url.then(|| "https://example.com/mail/1".to_string()),
        title: "Quarterly planning notes".into(),
        summary: "## Agenda\n- Review OKRs\n- Plan the **v0.2** release\n\nSee the [doc](https://example.com/doc).".into(),
        activity: None,
    };
    state
        .store
        .upsert_plugin_inbox_items(&[item])
        .expect("insert inbox item");
    state.reload_all();
    state.set_view(ActiveView::Inbox);
    state.inbox_selected = state
        .inbox
        .iter()
        .position(|i| i.source_ref == "snapshot-ref")
        .expect("inserted item");
    state.sync_inspector();
    press(&mut state, KeyCode::Enter);
    assert!(
        matches!(state.modal, Some(ModalState::Reader(_))),
        "Enter opens the in-app Reader"
    );
    state.toasts.clear();
    state
}

#[test]
fn views_dark_unicode() {
    for (w, h) in SIZES {
        insta::assert_snapshot!(format!("dark_{w}x{h}"), views(Look::Dark, w, h).text);
    }
}

#[test]
fn views_ascii_chrome_is_pure_ascii() {
    for (w, h) in SIZES {
        let views = views(Look::Ascii, w, h);
        for (buf, inspector) in &views.frames {
            let mut bad = BTreeSet::new();
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    let symbol = buf[(x, y)].symbol();
                    let user = symbol
                        .chars()
                        .all(|c| c.is_ascii() || views.user_chars.contains(&c));
                    let markdown =
                        inspector.contains((x, y).into()) && MARKDOWN_GLYPHS.contains(&symbol);
                    if !user && !markdown {
                        bad.insert(symbol.to_string());
                    }
                }
            }
            assert!(
                bad.is_empty(),
                "non-ASCII chrome at {w}x{h}: {bad:?}\n{}",
                text(buf)
            );
        }
        assert!(
            !views.text.contains('…'),
            "ASCII truncation must use ... at {w}x{h}"
        );
        insta::assert_snapshot!(format!("ascii_{w}x{h}"), views.text);
    }
}

#[test]
fn light_and_no_color_keep_the_dark_layout() {
    for (w, h) in SIZES {
        let dark = views(Look::Dark, w, h);
        let light = views(Look::Light, w, h);
        let plain = views(Look::NoColor, w, h);
        assert_same_layout(
            &light.text,
            &dark.text,
            &format!("editorial-light at {w}x{h}"),
        );
        // Without colour the Markdown renderer spells inline code and task boxes differently
        // (`code`, [ ]), so the Inspector body is compared only for the coloured themes.
        assert_same_layout(&plain.masked, &dark.masked, &format!("NO_COLOR at {w}x{h}"));
        let light_bufs: Vec<&Buffer> = light.frames.iter().map(|(buf, _)| buf).collect();
        for (buf, _) in &plain.frames {
            for cell in buf.content() {
                assert!(
                    cell.fg == Color::Reset && cell.bg == Color::Reset,
                    "NO_COLOR emitted a colour at {w}x{h}: {cell:?}"
                );
            }
        }
        for buf in &light_bufs {
            for cell in buf.content() {
                let visible = !cell.symbol().trim().is_empty();
                assert!(
                    !(visible && cell.fg != Color::Reset && cell.fg == cell.bg),
                    "invisible text (fg == bg) on editorial-light at {w}x{h}: {cell:?}"
                );
            }
        }
    }
}

#[test]
fn reader_keeps_esc_close_at_every_size() {
    for with_url in [true, false] {
        let mut state = reader_state(with_url);
        let name = if with_url {
            "reader_url"
        } else {
            "reader_no_url"
        };
        for (w, h) in SIZES {
            // Only the Reader itself: the list behind it orders same-second items arbitrarily.
            let buf = frame(&mut state, w, h);
            let screen = text_in(&buf, state.pane_rects.modal);
            assert!(
                screen.contains("[Esc Close]"),
                "[Esc Close] missing at {w}x{h}:\n{screen}"
            );
            assert_eq!(
                screen.contains("[O Browser]") && w >= 80,
                with_url && w >= 80,
                "[O Browser] only appears for items with a URL at {w}x{h}:\n{screen}"
            );
            insta::assert_snapshot!(format!("{name}_{w}x{h}"), screen);
        }
    }
}
