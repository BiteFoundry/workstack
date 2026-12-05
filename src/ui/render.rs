//! Frame rendering for the 3-pane Emerald multiplexer.
//!
//! Everything is painted straight into the Ratatui [`Buffer`] with the shared BiteFoundry
//! chrome (`draw_rounded_frame`, section headers, pane dividers, responsive keycap hints,
//! confirm/help/which-key modals, theme picker) and mouse primitives (hit maps, scrollbars,
//! drag-and-drop ghost, drag-selection highlight). Every user or plugin string is passed
//! through `sanitize_terminal_inline` / `sanitize_terminal_text` before it reaches a cell.

use bitefoundry_html::{render_markdown, windowed_single_line_input};
use bitefoundry_runtime::{sanitize_terminal_inline, sanitize_terminal_text};
use bitefoundry_theme::draw_theme_picker_layout;
use bitefoundry_tui_chrome::{
    apply_backdrop_scrim, centered_modal_rect, clear_box_area, draw_elevated_card,
    draw_surface_pill, paint_vertical_divider, pill_display_width,
    render_confirm_modal_with_layout, render_help_modal, render_which_key_for_leader,
    selection_offset, truncate_width_ascii, wrap_plain_text, FrameStyles, HelpModalConfig, IconSet,
    ToastLevel,
};
use bitefoundry_tui_mouse::{
    render_drag_drop_overlay, render_scrollbar, render_selection_highlight, HitMap, LinkHitMap,
    ScrollbarGeom, ScrollbarStyle,
};
use std::hash::{DefaultHasher, Hash, Hasher};

use chrono::NaiveDate;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::domain::parse_quick_add;
use crate::domain::quick_add::format_minutes;
use crate::models::{FocusItem, Task, TaskDetail, TaskStatus, WorklogEntry, WorklogKind};
use crate::ui::actions::{hint_actions, leader_title, ActionId, REGISTRY};
use crate::ui::state::{
    current_quarter, fmt_day, today, ActiveView, AppState, FrameButton, HitTarget, InspectorTab,
    ModalState, ObjTreeRow, PaneFocus, PaneRects, PromptKind, ReaderLines, ReaderState,
    ReaderTarget, DIVIDER_INSPECTOR, DIVIDER_SIDEBAR, INSPECTOR_MIN_WIDTH, SIDEBAR_MIN_WIDTH,
    UNALIGNED_KEY,
};
use crate::ui::theme::{progress_bar, status_glyph, Theme};

/// The Sidebar rail is hidden on terminals narrower than this many columns.
pub const SIDEBAR_HIDE_BELOW: u16 = 66;
/// The Inspector pane is hidden on terminals narrower than this many columns.
pub const INSPECTOR_HIDE_BELOW: u16 = 96;
const MAIN_MIN_WIDTH: u16 = 30;
/// Columns reserved at the end of OKR rows for the inline `[-] [+]` KR buttons.
const KR_BUTTONS_W: usize = 9;

type HintItem<'a> = (&'a str, &'a str, Option<ActionId>);

const EDIT_HINTS: &[HintItem<'static>] = &[
    ("Esc", "save", None),
    ("Ctrl+S", "save", None),
    ("Enter", "newline", None),
];
const PALETTE_HINTS: &[HintItem<'static>] = &[
    ("↑↓", "move", None),
    ("Enter", "run", None),
    ("Esc", "close", None),
];
const QUICK_ADD_HINTS: &[HintItem<'static>] = &[("Enter", "add", None), ("Esc", "cancel", None)];
const PROMPT_HINTS: &[HintItem<'static>] = &[("Enter", "save", None), ("Esc", "cancel", None)];
const LIST_MODAL_HINTS: &[HintItem<'static>] = &[
    ("↑↓", "move", None),
    ("Enter", "pick", None),
    ("Esc", "close", None),
];
const WORKSPACE_HINTS: &[HintItem<'static>] = &[
    ("Enter", "switch", None),
    ("n", "new", None),
    ("Esc", "close", None),
];
const THEME_HINTS: &[HintItem<'static>] = &[
    ("↑↓", "preview", None),
    ("/", "filter", None),
    ("Enter", "apply", None),
    ("Esc", "revert", None),
];
const HELP_HINTS: &[HintItem<'static>] = &[("↑↓", "scroll", None), ("Esc", "close", None)];
const READER_HINTS: &[HintItem<'static>] = &[
    ("↑↓", "scroll", None),
    ("o", "open app", None),
    ("O", "browser", None),
    ("y", "copy", None),
    ("Esc", "close", None),
];
const CONFIRM_HINTS: &[HintItem<'static>] =
    &[("Shift+Y", "delete forever", None), ("n/Esc", "keep", None)];
const LEADER_HINTS: &[HintItem<'static>] = &[("Esc", "cancel chord", None)];

const INBOX_HINTS: &[(&str, &str, ActionId)] = &[
    ("Enter", "Read", ActionId::Open),
    ("c", "Task", ActionId::InboxConvert),
    ("l", "Link", ActionId::InboxLink),
    ("o", "App", ActionId::OpenInApp),
    ("x", "Dismiss", ActionId::InboxDismiss),
    ("R", "Pull", ActionId::PullApps),
    ("I", "Capture", ActionId::InboxCapture),
    ("f", "Filter", ActionId::InboxFilter),
];
const REVIEW_BUTTONS: &[(&str, &str, ActionId)] = &[
    ("C", "Check-in", ActionId::Checkin),
    ("w", "Log", ActionId::Worklog),
    ("K", "Checkpoint", ActionId::Checkpoint),
    ("r", "Copy MD", ActionId::CopyReport),
];

// ───────────────────────────── Render context ─────────────────────────────

struct Ctx<'a> {
    theme: &'a Theme,
    fs: FrameStyles,
    ascii: bool,
    icons: IconSet,
    hover: Option<Position>,
}

impl Ctx<'_> {
    fn hovered(&self, rect: Rect) -> bool {
        self.hover.is_some_and(|p| rect.contains(p))
    }

    fn text(&self) -> Style {
        self.theme.tokens().primary_style()
    }

    fn bold(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }

    fn secondary(&self) -> Style {
        self.theme.tokens().secondary_style()
    }

    fn muted(&self) -> Style {
        self.theme.tokens().muted_style()
    }

    fn subtle(&self) -> Style {
        self.theme.tokens().subtle_style()
    }

    fn brand(&self) -> Style {
        self.theme.brand_style()
    }

    fn warning(&self) -> Style {
        self.theme.tokens().warning_style()
    }

    fn success(&self) -> Style {
        self.theme.tokens().success_style()
    }

    /// Background for a list row: focused selection, unfocused selection, or hover.
    fn row_style(&self, selected: bool, focused: bool, hovered: bool) -> Option<Style> {
        if selected {
            Some(if focused {
                self.fs.selected
            } else {
                self.fs.hover
            })
        } else if hovered {
            Some(self.fs.hover)
        } else {
            None
        }
    }

    const fn sep(&self) -> &'static str {
        if self.ascii {
            " | "
        } else {
            " · "
        }
    }

    const fn marker(&self) -> &'static str {
        if self.ascii {
            "|"
        } else {
            "▎"
        }
    }

    fn app_dot(&self, plugin_id: &str) -> (String, Style) {
        if self.ascii {
            let badge = match plugin_id {
                "outlook" => "M",
                "teams" => "T",
                "linear" => "L",
                "atlassian" => "J",
                "obsidian" => "O",
                "notion" => "N",
                "gdocs" => "G",
                "onenote" => "1",
                "sharepoint" => "S",
                "manual" | "" => "*",
                other => other.get(..1).unwrap_or("?"),
            };
            (format!("[{badge}]"), self.muted())
        } else {
            (
                "●".to_string(),
                self.theme.fg(self.theme.app_dot_color(plugin_id)),
            )
        }
    }

    /// Background for a section/surface container when writing styled text over a toned pane.
    fn on_surface(&self, style: Style, bg: ratatui::style::Color) -> Style {
        if self.theme.supports_tonal_surfaces() && bg != ratatui::style::Color::Reset {
            style.bg(bg)
        } else {
            style
        }
    }

    /// Chrome text with its Unicode punctuation spelled in ASCII under `--no-nerd-fonts`
    /// (never applied to user content).
    fn chrome(&self, text: &str) -> String {
        if !self.ascii {
            return text.to_string();
        }
        text.replace('·', "|")
            .replace('…', "...")
            .replace('—', "-")
            .replace('→', "->")
            .replace('←', "<-")
            .replace('−', "-")
            .replace('‹', "<")
            .replace('›', ">")
    }

    /// Width-truncation with `...` instead of `…` in ASCII mode.
    fn truncate(&self, text: &str, width: usize) -> String {
        truncate_width_ascii(text, width, self.ascii)
    }

    const fn scrollbar_mode(&self) -> ScrollbarStyle {
        if self.ascii {
            ScrollbarStyle::BareAscii
        } else {
            ScrollbarStyle::BareHairline
        }
    }
}

/// Everything a frame produces for mouse routing and scroll bookkeeping.
struct Out {
    hits: HitMap<HitTarget>,
    links: LinkHitMap,
    rects: PaneRects,
    focus_offset: usize,
    board_offset: [usize; 4],
    inbox_offset: usize,
    obj_offset: usize,
    review_scroll: usize,
    inspector_scroll: usize,
    /// Inspector Markdown re-parsed this frame (`None` when the cached lines were reused).
    inspector_md: Option<ReaderLines>,
}

impl Out {
    /// Reuses last frame's hit maps (cleared) so their allocations survive across frames.
    fn from_state(state: &mut AppState) -> Self {
        let mut hits = std::mem::take(&mut state.hits);
        hits.clear();
        let mut links = std::mem::take(&mut state.links);
        links.clear();
        Self {
            hits,
            links,
            rects: PaneRects::default(),
            focus_offset: state.focus_offset,
            board_offset: state.board_offset,
            inbox_offset: state.inbox_offset,
            obj_offset: state.obj_offset,
            review_scroll: state.review_scroll,
            inspector_scroll: state.inspector_scroll,
            inspector_md: None,
        }
    }

    fn apply(self, state: &mut AppState) {
        state.hits = self.hits;
        state.links = self.links;
        state.pane_rects = self.rects;
        state.focus_offset = self.focus_offset;
        state.board_offset = self.board_offset;
        state.inbox_offset = self.inbox_offset;
        state.obj_offset = self.obj_offset;
        state.review_scroll = self.review_scroll;
        state.inspector_scroll = self.inspector_scroll;
        if let Some(md) = self.inspector_md {
            state.inspector_md = md;
        }
        // A resize can hide the rail; never leave keyboard focus on an invisible pane.
        if state.pane_rects.sidebar.width == 0 && state.pane_focus == PaneFocus::Sidebar {
            state.pane_focus = PaneFocus::Main;
        }
    }
}

/// Left-to-right writer clipped to a single row.
struct Pen<'b> {
    buf: &'b mut Buffer,
    x: u16,
    y: u16,
    right: u16,
    live: bool,
}

impl<'b> Pen<'b> {
    fn new(buf: &'b mut Buffer, row: Rect) -> Self {
        let row = row.intersection(buf.area);
        Self {
            live: row.width > 0 && row.height > 0,
            buf,
            x: row.x,
            y: row.y,
            right: row.right(),
        }
    }

    fn put(&mut self, text: &str, style: Style) -> Rect {
        let start = self.x;
        if self.live && self.x < self.right && !text.is_empty() {
            let max = usize::from(self.right - self.x);
            let (next_x, _) = self.buf.set_stringn(self.x, self.y, text, max, style);
            self.x = next_x.clamp(start, self.right);
        }
        Rect::new(start, self.y, self.x.saturating_sub(start), 1)
    }

    fn space(&mut self, n: u16) {
        self.x = self.x.saturating_add(n).min(self.right);
    }

    fn room(&self) -> usize {
        if self.live {
            usize::from(self.right.saturating_sub(self.x))
        } else {
            0
        }
    }
}

/// One painted list line; `item` is the selectable entry it belongs to.
struct Row {
    item: Option<usize>,
    line: Line<'static>,
}

impl Row {
    fn item(item: usize, spans: Vec<Span<'static>>) -> Self {
        Self {
            item: Some(item),
            line: Line::from(spans),
        }
    }

    fn plain(spans: Vec<Span<'static>>) -> Self {
        Self {
            item: None,
            line: Line::from(spans),
        }
    }

    fn text(text: impl Into<String>, style: Style) -> Self {
        Self::plain(vec![Span::styled(text.into(), style)])
    }

    fn blank() -> Self {
        Self::plain(Vec::new())
    }
}

#[derive(Debug, Clone, Copy)]
struct ListSpec {
    selected: Option<usize>,
    focused: bool,
    offset: usize,
}

// ───────────────────────────── Entry point ─────────────────────────────

/// Draws one full frame and records hit regions, pane geometry and the buffer snapshot
/// used for drag-select copy.
pub fn draw(frame: &mut Frame, state: &mut AppState) {
    let area = frame.area();
    let theme = state.theme.clone();
    let mut fs = FrameStyles::from_semantic(&theme);
    fs.ascii = state.ascii;
    let ctx = Ctx {
        theme: &theme,
        fs,
        ascii: state.ascii,
        icons: state.icons,
        hover: state.hover.pos,
    };

    let mut out = Out::from_state(state);
    out.rects.frame = area;
    {
        let buf = frame.buffer_mut();
        buf.set_style(area, theme.tokens().canvas_style());
        let view: &AppState = state;
        let body = draw_top_bar(buf, area, view, &ctx, &mut out);
        out.rects.body = body;
        if body.width >= 8 && body.height >= 3 {
            draw_body(buf, body, view, &ctx, &mut out);
        }
        draw_status_line(buf, area, view, &ctx, &mut out);
        draw_toast(buf, area, view, &ctx);
    }
    out.apply(state);

    if state.modal.is_none() {
        if let Some(leader) = state.leader.as_ref().map(|l| l.leader) {
            let _ = render_which_key_for_leader(
                frame.buffer_mut(),
                state.pane_rects.body,
                &REGISTRY,
                leader,
                state.scope(),
                leader_title(leader),
                &theme.styles,
            );
        }
    }
    draw_modal(frame, area, state, &ctx);

    let buf = frame.buffer_mut();
    if let Some((pane, anchor, cursor)) = state.selection.active_range() {
        // Reversed + underlined so a drag across the (same-background) selected row shows.
        let style = theme
            .tokens()
            .selection_style()
            .add_modifier(Modifier::REVERSED | Modifier::UNDERLINED);
        render_selection_highlight(buf, pane, anchor, cursor, style);
    }
    render_drag_drop_overlay(
        buf,
        &state.dnd,
        ctx.fs.accent,
        theme.brand_pill(true),
        theme.tokens().error_style(),
    );
    // Drag-select copy reads this snapshot; skip the full-buffer clone when nothing is selected.
    state.last_buffer = state.selection.pane().is_some().then(|| buf.clone());
}

// ───────────────────────────── Chrome ─────────────────────────────

/// Tab label density: counts when there is room, plain names, or (narrow) the active name
/// plus bare numbers for the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabDensity {
    Counts,
    Plain,
    Compact,
}

fn tab_label(state: &AppState, view: ActiveView, density: TabDensity) -> String {
    let n = view.index() + 1;
    match (density, view) {
        (TabDensity::Compact, view) if view != state.active_view => n.to_string(),
        (TabDensity::Counts, ActiveView::Focus) => {
            format!("{n} Focus({})", state.focus.queue.len())
        }
        (TabDensity::Counts, ActiveView::Inbox) => {
            format!("{n} Inbox({})", state.total_inbox_count())
        }
        (_, view) => format!("{n} {}", view.tab_label()),
    }
}

/// Densest tab labels that still leave room for the `[T Theme]` / `[? Help]` hints, mirroring
/// `draw_rounded_frame`: hints fit when `5 + title + Σ(tab + 3) + 22 < width`.
fn tab_labels(state: &AppState, width: u16, title: &str) -> Vec<String> {
    let badge = if state.demo { 7 } else { 0 };
    let title_w = UnicodeWidthStr::width(title).min(18) + badge;
    let mut labels = Vec::new();
    for density in [TabDensity::Counts, TabDensity::Plain, TabDensity::Compact] {
        labels = ActiveView::ALL
            .into_iter()
            .map(|view| tab_label(state, view, density))
            .collect();
        let tabs_w: usize = labels
            .iter()
            .map(|l| UnicodeWidthStr::width(l.as_str()).min(24) + 3)
            .sum();
        if 27 + title_w + tabs_w < usize::from(width) {
            break;
        }
    }
    labels
}

/// Borderless 1-row top header bar on `surface_bar`.
///
/// Single navigation rule: when the left sidebar is visible, the top bar stays calm (brand +
/// workspace chip + current view breadcrumb + right action pills). When the sidebar auto-hides
/// on narrow terminals (or when zoomed), compact clickable tabs appear here instead.
fn draw_top_bar(
    buf: &mut Buffer,
    area: Rect,
    state: &AppState,
    ctx: &Ctx<'_>,
    out: &mut Out,
) -> Rect {
    if area.width < 8 || area.height < 3 {
        return Rect::ZERO;
    }
    let bar = row_at(area, 0);
    let bar_bg = ctx.theme.bar_surface_bg();
    buf.set_style(bar, ctx.theme.surface_bar_style());

    // Measure right-aligned surface pills first so left content never collides.
    let palette_open = matches!(state.modal, Some(ModalState::CommandPalette { .. }));
    let picker_open = matches!(state.modal, Some(ModalState::ThemePicker { .. }));
    let help_open = matches!(state.modal, Some(ModalState::Help { .. }));
    let mut right_pills: Vec<(&str, &str, FrameButton, bool)> = Vec::new();
    if area.width >= 96 {
        right_pills.push(("Ctrl+K", "Commands", FrameButton::Palette, palette_open));
    }
    right_pills.push(("T", "Theme", FrameButton::Theme, picker_open));
    if area.width >= 76 {
        right_pills.push(("?", "Help", FrameButton::Help, help_open));
    }

    let pad_x: u16 = if area.width >= 60 { 2 } else { 1 };
    let mut right_cursor = bar.right().saturating_sub(pad_x);
    let min_left_x = bar.x.saturating_add(pad_x).saturating_add(16);
    let mut placed: Vec<(&str, &str, FrameButton, bool, u16, u16)> = Vec::new();
    for &(key, label, btn, active) in right_pills.iter().rev() {
        let w = pill_width(key, label);
        if right_cursor <= min_left_x.saturating_add(w + 1) {
            continue;
        }
        let start_x = right_cursor.saturating_sub(w);
        placed.push((key, label, btn, active, start_x, w));
        right_cursor = start_x.saturating_sub(1);
    }
    for (key, label, btn, active, px, pw) in placed {
        let mut pen = Pen::new(buf, Rect::new(px, bar.y, pw, 1));
        let rect = put_pill(&mut pen, key, label, active, ctx);
        out.hits.push(rect, HitTarget::FrameButton(btn));
    }

    let left_limit = right_cursor.saturating_sub(1);
    let mut pen = Pen::new(
        buf,
        Rect::new(
            bar.x.saturating_add(pad_x),
            bar.y,
            left_limit.saturating_sub(bar.x.saturating_add(pad_x)),
            1,
        ),
    );
    let brand_mark = if ctx.ascii { "*" } else { "◆" };
    pen.put(brand_mark, ctx.on_surface(ctx.brand(), bar_bg));
    pen.space(1);
    pen.put("WorkStack", ctx.on_surface(ctx.brand(), bar_bg));
    pen.space(2);

    let ws_name = sanitize_terminal_inline(&state.workspace);
    let ws_chip = format!(" {} ", ctx.truncate(&ws_name, 14));
    if pen.room() > UnicodeWidthStr::width(ws_chip.as_str()) {
        pen.put(&ws_chip, ctx.theme.surface_pill_style(false));
    }
    if state.demo && pen.room() >= 7 {
        pen.space(1);
        pen.put(" DEMO ", ctx.theme.brand_pill(false));
    }

    let sidebar_visible = area.width >= SIDEBAR_HIDE_BELOW && !state.zoomed;
    if sidebar_visible {
        // Calm breadcrumb — no duplicate navigation tabs while the rail is visible.
        let crumb = main_title(state, ctx);
        if pen.room() > 6 {
            pen.space(2);
            pen.put(ctx.sep().trim(), ctx.on_surface(ctx.subtle(), bar_bg));
            pen.space(1);
            let avail = pen.room();
            pen.put(
                &ctx.truncate(&crumb, avail),
                ctx.on_surface(ctx.secondary(), bar_bg),
            );
        }
    } else {
        // Narrow or zoomed: compact clickable tabs in the top bar.
        let avail_for_tabs = pen.room();
        let labels = tab_labels(state, u16::try_from(avail_for_tabs + 30).unwrap_or(60), "");
        pen.space(1);
        for (idx, (view, label)) in ActiveView::ALL.into_iter().zip(labels).enumerate() {
            let active = view == state.active_view;
            let text = if active { format!(" {label} ") } else { label };
            let w = UnicodeWidthStr::width(text.as_str());
            if pen.room() < w + 1 {
                break;
            }
            let probe = Rect::new(pen.x, pen.y, u16::try_from(w).unwrap_or(0), 1);
            let hovered = ctx.hovered(probe);
            let style = if active {
                ctx.theme.brand_pill(hovered)
            } else if hovered {
                ctx.fs.hover_pill
            } else {
                ctx.on_surface(ctx.muted(), bar_bg)
            };
            let rect = pen.put(&text, style);
            out.hits.push(rect, HitTarget::Tab(idx));
            pen.space(1);
        }
    }

    Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width,
        area.height.saturating_sub(2),
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct BodyLayout {
    sidebar: Rect,
    sidebar_div: Option<u16>,
    main: Rect,
    inspector_div: Option<u16>,
    inspector: Rect,
}

/// 3-pane split honouring zoom, divider widths, and responsive hiding.
fn layout_body(body: Rect, term_width: u16, state: &AppState) -> BodyLayout {
    let mut layout = BodyLayout::default();
    if state.zoomed {
        if state.pane_focus == PaneFocus::Inspector {
            layout.inspector = body;
        } else {
            layout.main = body;
        }
        return layout;
    }
    let mut x = body.x;
    let mut remaining = body.width;
    if term_width >= SIDEBAR_HIDE_BELOW {
        let max = (body.width / 3).max(SIDEBAR_MIN_WIDTH);
        let width = state.sidebar_width.clamp(SIDEBAR_MIN_WIDTH, max);
        layout.sidebar = Rect::new(x, body.y, width, body.height);
        layout.sidebar_div = Some(x.saturating_add(width));
        x = x.saturating_add(width + 1);
        remaining = remaining.saturating_sub(width + 1);
    }
    let show_inspector = term_width >= INSPECTOR_HIDE_BELOW
        && (state.inspector_enabled() || state.pane_focus == PaneFocus::Inspector);
    if show_inspector {
        let max = remaining
            .saturating_sub(MAIN_MIN_WIDTH + 1)
            .max(INSPECTOR_MIN_WIDTH);
        let width = state
            .inspector_width
            .clamp(INSPECTOR_MIN_WIDTH, max)
            .min(remaining.saturating_sub(1));
        let main_w = remaining.saturating_sub(width + 1);
        layout.main = Rect::new(x, body.y, main_w, body.height);
        layout.inspector_div = Some(x.saturating_add(main_w));
        layout.inspector = Rect::new(x.saturating_add(main_w + 1), body.y, width, body.height);
    } else if term_width < INSPECTOR_HIDE_BELOW && state.pane_focus == PaneFocus::Inspector {
        // Narrow terminal: the focused Inspector takes over the main pane.
        layout.inspector = Rect::new(x, body.y, remaining, body.height);
    } else {
        layout.main = Rect::new(x, body.y, remaining, body.height);
    }
    layout
}

fn draw_body(buf: &mut Buffer, body: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let layout = layout_body(body, out.rects.frame.width, state);
    out.rects.sidebar = layout.sidebar;
    out.rects.main = layout.main;
    out.rects.inspector = layout.inspector;
    out.rects.sidebar_divider_x = layout.sidebar_div;
    out.rects.inspector_divider_x = layout.inspector_div;

    // Whole-pane click targets first so specific rows registered later win.
    for (rect, pane) in [
        (layout.sidebar, PaneFocus::Sidebar),
        (layout.main, PaneFocus::Main),
        (layout.inspector, PaneFocus::Inspector),
    ] {
        if rect.width > 0 {
            out.hits.push(rect, HitTarget::Pane(pane));
        }
    }
    // Tonal surface fills before painting content: sidebar & inspector sit on a subtle tinted
    // surface while the main canvas keeps transparent Acrylic inheritance on editorial themes.
    if layout.sidebar.width > 0 {
        buf.set_style(layout.sidebar, ctx.theme.surface_sidebar_style());
    }
    if layout.inspector.width > 0 {
        buf.set_style(layout.inspector, ctx.theme.surface_sidebar_style());
    }
    let active_divider = state.divider_drag.active_id();
    let show_hairlines = !ctx.theme.supports_tonal_surfaces() || ctx.ascii;
    if let Some(x) = layout.sidebar_div {
        let dragging = active_divider == Some(DIVIDER_SIDEBAR);
        if dragging || show_hairlines {
            paint_vertical_divider(buf, x, body.y, body.height, dragging, &ctx.fs);
        }
    }
    if let Some(x) = layout.inspector_div {
        let dragging = active_divider == Some(DIVIDER_INSPECTOR);
        if dragging || show_hairlines {
            paint_vertical_divider(buf, x, body.y, body.height, dragging, &ctx.fs);
        }
    }
    if layout.sidebar.width > 0 {
        draw_sidebar(buf, layout.sidebar, state, ctx, out);
    }
    if layout.main.width > 0 {
        draw_main(buf, layout.main, state, ctx, out);
    }
    if layout.inspector.width > 0 {
        draw_inspector(buf, layout.inspector, state, ctx, out);
    }
}

/// Renders a quiet borderless header row (no heavy `━───` box rule) and returns the content
/// area below with a 1-row breathing gap when height allows.
fn pane_header_v2(
    buf: &mut Buffer,
    area: Rect,
    title: &str,
    focused: bool,
    surface_bg: ratatui::style::Color,
    ctx: &Ctx<'_>,
) -> (Rect, Rect) {
    let top_pad: u16 = if area.height >= 12 { 1 } else { 0 };
    let header_row = row_at(area, top_pad);
    let title_style = if focused {
        ctx.on_surface(ctx.brand(), surface_bg)
    } else {
        ctx.on_surface(ctx.secondary().add_modifier(Modifier::BOLD), surface_bg)
    };
    let mut pen = Pen::new(buf, header_row);
    pen.put(&ctx.truncate(title, pen.room()), title_style);

    let gap: u16 = if area.height >= 10 { 2 } else { 1 };
    let y = top_pad.saturating_add(gap);
    let content = Rect::new(
        area.x,
        area.y.saturating_add(y),
        area.width,
        area.height.saturating_sub(y),
    );
    (header_row, content)
}

/// The `n`-th row of `area` (zero-height when out of range so writers become no-ops).
fn row_at(area: Rect, n: u16) -> Rect {
    if n < area.height {
        Rect::new(area.x, area.y.saturating_add(n), area.width, 1)
    } else {
        Rect::new(area.x, area.y, area.width, 0)
    }
}

/// Paints a scrollable list with a 1-column selection gutter and a 1-column scrollbar.
/// Returns the clamped line offset and the scrollbar geometry (when scrollable).
fn paint_rows(
    buf: &mut Buffer,
    area: Rect,
    rows: &[Row],
    spec: ListSpec,
    ctx: &Ctx<'_>,
    hits: &mut HitMap<HitTarget>,
    target: impl Fn(usize) -> HitTarget,
) -> (usize, Option<ScrollbarGeom>) {
    let area = area.intersection(buf.area);
    if area.width < 3 || area.height == 0 {
        return (spec.offset, None);
    }
    let viewport = usize::from(area.height);
    let offset = list_offset(rows, spec, viewport);
    let text_x = area.x.saturating_add(2);
    let text_w = area.width.saturating_sub(3);
    for (idx, row) in rows.iter().enumerate().skip(offset).take(viewport) {
        let Ok(dy) = u16::try_from(idx - offset) else {
            break;
        };
        let y = area.y.saturating_add(dy);
        let rect = Rect::new(area.x, y, area.width.saturating_sub(1), 1);
        let selected = row.item.is_some() && row.item == spec.selected;
        let hovered = row.item.is_some() && ctx.hovered(rect);
        if let Some(style) = ctx.row_style(selected, spec.focused, hovered) {
            buf.set_style(rect, style);
        }
        if selected {
            let bar_style = if spec.focused {
                ctx.brand()
            } else {
                ctx.muted()
            };
            buf.set_stringn(area.x, y, ctx.marker(), 1, bar_style);
        }
        buf.set_line(text_x, y, &row.line, text_w);
        if let Some(item) = row.item {
            hits.push(rect, target(item));
        }
    }
    (offset, paint_scrollbar(buf, area, rows.len(), offset, ctx))
}

/// First row [`paint_rows`] shows: `spec.offset` clamped, then moved to keep the selection visible.
fn list_offset(rows: &[Row], spec: ListSpec, viewport: usize) -> usize {
    let total = rows.len();
    let mut offset = spec.offset.min(total.saturating_sub(viewport));
    if let Some(sel) = spec.selected {
        if let Some(first) = rows.iter().position(|r| r.item == Some(sel)) {
            offset = selection_offset(first, total, viewport, offset);
            if let Some(last) = rows.iter().rposition(|r| r.item == Some(sel)) {
                if last >= offset + viewport {
                    offset = (last + 1).saturating_sub(viewport).min(first);
                }
            }
        }
    }
    offset
}

/// Right-edge scrollbar when `total` lines overflow `area`.
fn paint_scrollbar(
    buf: &mut Buffer,
    area: Rect,
    total: usize,
    offset: usize,
    ctx: &Ctx<'_>,
) -> Option<ScrollbarGeom> {
    let viewport = usize::from(area.height);
    (total > viewport).then(|| {
        let track = Rect::new(area.right().saturating_sub(1), area.y, 1, area.height);
        let geom = ScrollbarGeom::new(track, total, viewport, offset);
        render_scrollbar(buf, geom, ctx.brand(), ctx.subtle(), ctx.scrollbar_mode());
        geom
    })
}

/// [`paint_rows`] for cached, non-selectable lines: paints only the visible window, cloning nothing.
fn paint_lines(
    buf: &mut Buffer,
    area: Rect,
    lines: &[Line<'_>],
    offset: usize,
    ctx: &Ctx<'_>,
) -> (usize, Option<ScrollbarGeom>) {
    let area = area.intersection(buf.area);
    if area.width < 3 || area.height == 0 {
        return (offset, None);
    }
    let offset = offset.min(lines.len().saturating_sub(usize::from(area.height)));
    let visible = lines.iter().skip(offset).take(usize::from(area.height));
    for (dy, line) in (0u16..).zip(visible) {
        let y = area.y.saturating_add(dy);
        buf.set_line(
            area.x.saturating_add(2),
            y,
            line,
            area.width.saturating_sub(3),
        );
    }
    (offset, paint_scrollbar(buf, area, lines.len(), offset, ctx))
}

fn put_right(buf: &mut Buffer, row: Rect, text: &str, style: Style) {
    let w = u16::try_from(UnicodeWidthStr::width(text)).unwrap_or(u16::MAX);
    if row.height == 0 || w.saturating_add(2) > row.width {
        return;
    }
    let x = row.right().saturating_sub(1).saturating_sub(w);
    buf.set_stringn(x, row.y, text, usize::from(w), style);
}

/// Width of a surface pill (` key label ` on tonal terminals, `[key label]` on NO_COLOR/ASCII).
fn pill_width(key: &str, label: &str) -> u16 {
    pill_display_width(key, label)
}

/// Surface pill (` key label ` on tonal surfaces; `[key label]` under ASCII/NO_COLOR).
fn put_pill(pen: &mut Pen<'_>, key: &str, label: &str, active: bool, ctx: &Ctx<'_>) -> Rect {
    if !pen.live {
        return Rect::ZERO;
    }
    let w = pill_display_width(key, label);
    let probe = Rect::new(pen.x, pen.y, w, 1);
    let hovered = ctx.hovered(probe);
    let rect = draw_surface_pill(
        pen.buf, pen.x, pen.y, pen.right, key, label, active, hovered, &ctx.fs,
    );
    pen.x = pen.x.saturating_add(rect.width).min(pen.right);
    rect
}

/// Action button rendered as a surface pill (replaces `[key label]` brackets).
fn put_button(pen: &mut Pen<'_>, key: &str, label: &str, ctx: &Ctx<'_>) -> Rect {
    put_pill(pen, key, label, false, ctx)
}

/// Plain text pill (no keycap) rendered on `pill_surface_bg` (e.g. app or URL chip).
fn put_chip(pen: &mut Pen<'_>, text: &str, fg_style: Style, ctx: &Ctx<'_>) -> Rect {
    let padded = if ctx.ascii || !ctx.theme.supports_tonal_surfaces() {
        format!("[{text}]")
    } else {
        format!(" {text} ")
    };
    let w = u16::try_from(UnicodeWidthStr::width(padded.as_str())).unwrap_or(0);
    let probe = Rect::new(pen.x, pen.y, w, 1);
    let hovered = ctx.hovered(probe);
    let style = if hovered {
        ctx.theme.surface_pill_style(true)
    } else if ctx.theme.supports_tonal_surfaces() && !ctx.ascii {
        fg_style.bg(ctx.theme.pill_surface_bg())
    } else {
        fg_style
    };
    pen.put(&padded, style)
}

/// Plain text that turns into a hover pill under the pointer.
fn hover_text(pen: &mut Pen<'_>, text: &str, style: Style, ctx: &Ctx<'_>) -> Rect {
    let w = u16::try_from(UnicodeWidthStr::width(text)).unwrap_or(0);
    let probe = Rect::new(pen.x, pen.y, w, 1);
    let style = if ctx.hovered(probe) {
        ctx.fs.hover_pill
    } else {
        style
    };
    pen.put(text, style)
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Left spans, then right spans flush against `width` (right side dropped if it can't fit).
fn with_right(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let lw = spans_width(&left);
    let rw = spans_width(&right);
    if lw + rw < width {
        left.push(Span::raw(" ".repeat(width - lw - rw)));
        left.extend(right);
    }
    Line::from(left)
}

fn clean(text: &str) -> String {
    sanitize_terminal_inline(text).into_owned()
}

fn short_date(day: &str) -> &str {
    day.get(5..).filter(|s| !s.is_empty()).unwrap_or(day)
}

fn due_span(due: Option<&str>, today: &str, ctx: &Ctx<'_>) -> Option<Span<'static>> {
    let due = due?.trim();
    if due.is_empty() {
        return None;
    }
    let span = if due < today {
        let style = ctx.theme.tokens().error_style();
        Span::styled(format!("overdue {}", short_date(due)), style)
    } else if due == today {
        Span::styled("due today", ctx.warning())
    } else {
        Span::styled(format!("due {}", short_date(due)), ctx.muted())
    };
    Some(span)
}

/// `◐ T-0004 P1 Title…  <suffix>` with the title truncated to fit `width`.
fn task_spans(
    task: &Task,
    ctx: &Ctx<'_>,
    width: usize,
    suffix: Vec<Span<'static>>,
) -> Vec<Span<'static>> {
    let glyph = status_glyph(task.status, ctx.ascii);
    let prefix_w = UnicodeWidthStr::width(glyph) + task.id.width() + 6;
    let budget = width.saturating_sub(prefix_w + spans_width(&suffix)).max(6);
    let title = ctx.truncate(&sanitize_terminal_inline(&task.title), budget);
    let title_style = match task.status {
        TaskStatus::Open => ctx.text(),
        TaskStatus::Started => ctx.bold(),
        TaskStatus::Done | TaskStatus::Dropped => ctx.theme.task_status_style(task.status),
    };
    let mut spans = vec![
        Span::styled(glyph, ctx.theme.task_status_style(task.status)),
        Span::raw(" "),
        Span::styled(task.id.clone(), ctx.muted()),
        Span::raw(" "),
        Span::styled(
            task.priority.as_str(),
            ctx.theme.priority_style(task.priority),
        ),
        Span::raw(" "),
        Span::styled(title, title_style),
    ];
    spans.extend(suffix);
    spans
}

fn worklog_rows(entries: &[WorklogEntry], ctx: &Ctx<'_>, show_day: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for entry in entries {
        let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
        if show_day {
            spans.push(Span::styled(
                short_date(&entry.day).to_string(),
                ctx.subtle(),
            ));
            spans.push(Span::raw(" "));
        }
        let text = clean(&entry.text);
        match entry.kind {
            WorklogKind::Checkin => {
                spans.push(Span::styled(if ctx.ascii { "@" } else { "◷" }, ctx.brand()));
                spans.push(Span::styled(format!(" Check-in {text}"), ctx.text()));
            }
            WorklogKind::Note => {
                spans.push(Span::styled(ctx.icons.bullet, ctx.subtle()));
                spans.push(Span::raw(" "));
                if let Some(m) = entry.minutes.filter(|m| *m > 0) {
                    spans.push(Span::styled(format!("{} ", format_minutes(m)), ctx.brand()));
                }
                spans.push(Span::styled(text, ctx.text()));
                if let Some(task_id) = &entry.task_id {
                    spans.push(Span::styled(format!(" {task_id}"), ctx.subtle()));
                }
            }
            WorklogKind::Checkpoint => {
                spans.push(Span::styled(if ctx.ascii { "#" } else { "◆" }, ctx.brand()));
                spans.push(Span::raw(" "));
                if let Some(task_id) = &entry.task_id {
                    spans.push(Span::styled(format!("{task_id} "), ctx.muted()));
                }
                spans.push(Span::styled(text, ctx.bold()));
            }
        }
        rows.push(Row::plain(spans));
        if entry.kind == WorklogKind::Checkpoint {
            let (done, next, blocked) = if ctx.ascii {
                ("+", "->", "!")
            } else {
                ("✓", "→", "⚠")
            };
            for (glyph, items, style) in [
                (done, &entry.meta.done, ctx.success()),
                (next, &entry.meta.next, ctx.theme.tokens().info_style()),
                (blocked, &entry.meta.blockers, ctx.warning()),
            ] {
                if items.is_empty() {
                    continue;
                }
                rows.push(Row::plain(vec![
                    Span::raw("      "),
                    Span::styled(glyph, style),
                    Span::raw(" "),
                    Span::styled(clean(&items.join(", ")), ctx.muted()),
                ]));
            }
        }
    }
    rows
}

// ───────────────────────────── Sidebar rail ─────────────────────────────

const fn view_icon(view: ActiveView, ascii: bool) -> &'static str {
    match (view, ascii) {
        (ActiveView::Focus, false) => "◎",
        (ActiveView::Board, false) => "▦",
        (ActiveView::Inbox, false) => "▤",
        (ActiveView::Review, false) => "◷",
        (ActiveView::Objectives, false) => "◆",
        (ActiveView::Focus, true) => "@",
        (ActiveView::Board, true) => "#",
        (ActiveView::Inbox, true) => "=",
        (ActiveView::Review, true) => "~",
        (ActiveView::Objectives, true) => "^",
    }
}

fn draw_sidebar(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let focused = state.pane_focus == PaneFocus::Sidebar;
    let bg = ctx.theme.sidebar_surface_bg();
    let bottom = area.bottom();
    let mut y = area.y.saturating_add(u16::from(area.height >= 12));

    // Quiet uppercase section label (no box-drawing line).
    if y < bottom {
        let mut pen = Pen::new(buf, Rect::new(area.x, y, area.width, 1));
        pen.space(2);
        let label_style = if focused {
            ctx.on_surface(ctx.brand(), bg)
        } else {
            ctx.on_surface(ctx.subtle().add_modifier(Modifier::BOLD), bg)
        };
        pen.put("WORKSPACE", label_style);
        y += 1;
    }

    let active_tasks = state.board_tasks[0].len() + state.board_tasks[1].len();
    for view in ActiveView::ALL {
        if y >= bottom {
            return;
        }
        let row = Rect::new(area.x, y, area.width, 1);
        let active = view == state.active_view;
        let hovered = ctx.hovered(row);
        if active {
            buf.set_style(row, ctx.fs.selected);
            buf.set_stringn(row.x, y, ctx.marker(), 1, ctx.brand());
        } else if hovered {
            buf.set_style(row, ctx.fs.hover);
        }
        let row_bg = if active {
            ctx.theme.tokens().selection_bg
        } else if hovered {
            ctx.theme.elevated_surface_bg()
        } else {
            bg
        };
        let count = match view {
            ActiveView::Focus => Some(state.focus.queue.len()),
            ActiveView::Board => Some(active_tasks),
            ActiveView::Inbox => Some(state.total_inbox_count()),
            ActiveView::Review => None,
            ActiveView::Objectives => Some(state.objectives.len()),
        };
        let mut pen = Pen::new(buf, row);
        pen.space(2);
        let icon_style = if active {
            ctx.on_surface(ctx.brand(), row_bg)
        } else {
            ctx.on_surface(ctx.muted(), row_bg)
        };
        pen.put(view_icon(view, ctx.ascii), icon_style);
        pen.space(1);
        let name_style = if active {
            ctx.on_surface(ctx.brand(), row_bg)
        } else {
            ctx.on_surface(ctx.text(), row_bg)
        };
        pen.put(view.label(), name_style);
        if let Some(n) = count {
            let style = if active {
                ctx.on_surface(ctx.brand(), row_bg)
            } else {
                ctx.on_surface(ctx.muted(), row_bg)
            };
            put_right(buf, row, &n.to_string(), style);
        }
        out.hits.push(row, HitTarget::RailView(view));
        y += 1;
    }

    y = y.saturating_add(1);
    if y >= bottom {
        return;
    }
    {
        let mut pen = Pen::new(buf, Rect::new(area.x, y, area.width, 1));
        pen.space(2);
        pen.put(
            "APPS",
            ctx.on_surface(ctx.subtle().add_modifier(Modifier::BOLD), bg),
        );
    }
    y += 1;
    if state.plugin_rows.is_empty() && y < bottom {
        let width = usize::from(area.width.saturating_sub(2));
        buf.set_stringn(
            area.x + 2,
            y,
            "No apps on PATH",
            width,
            ctx.on_surface(ctx.subtle(), bg),
        );
        y += 1;
    }
    for (idx, app) in state.plugin_rows.iter().enumerate() {
        if y.saturating_add(2) >= bottom {
            break;
        }
        let row = Rect::new(area.x, y, area.width, 1);
        let filtered = state.active_view == ActiveView::Inbox
            && state.inbox_filter.as_deref() == Some(app.id.as_str());
        let hovered = ctx.hovered(row);
        if filtered {
            buf.set_style(row, ctx.fs.selected);
            buf.set_stringn(row.x, y, ctx.marker(), 1, ctx.brand());
        } else if hovered {
            buf.set_style(row, ctx.fs.hover);
        }
        let row_bg = if filtered {
            ctx.theme.tokens().selection_bg
        } else if hovered {
            ctx.theme.elevated_surface_bg()
        } else {
            bg
        };
        let (dot, dot_style) = ctx.app_dot(&app.id);
        let name_style = if filtered {
            ctx.on_surface(ctx.brand(), row_bg)
        } else if app.installed {
            ctx.on_surface(ctx.text(), row_bg)
        } else {
            ctx.on_surface(ctx.subtle(), row_bg)
        };
        let mut pen = Pen::new(buf, row);
        pen.space(2);
        pen.put(&dot, ctx.on_surface(dot_style, row_bg));
        pen.space(1);
        let name_budget = pen.room().saturating_sub(4);
        pen.put(&ctx.truncate(&clean(&app.name), name_budget), name_style);
        if app.unread > 0 {
            put_right(
                buf,
                row,
                &app.unread.to_string(),
                ctx.on_surface(ctx.brand(), row_bg),
            );
        }
        out.hits.push(row, HitTarget::RailApp(idx));
        y += 1;
    }
    y = y.saturating_add(1);
    if y < bottom {
        let mut pen = Pen::new(buf, Rect::new(area.x, y, area.width, 1));
        pen.space(2);
        let rect = if state.plugin_pull_in_flight {
            let spinner = ctx.icons.spinner_frame(state.spinner_frame);
            pen.put(
                &format!("{spinner} Pulling…"),
                ctx.on_surface(ctx.brand(), bg),
            )
        } else {
            put_pill(&mut pen, "R", "Pull", false, ctx)
        };
        out.hits.push(rect, HitTarget::PullApps);
    }
}

// ───────────────────────────── Main pane ─────────────────────────────

fn main_title(state: &AppState, ctx: &Ctx<'_>) -> String {
    let sep = ctx.sep();
    match state.active_view {
        ActiveView::Focus => format!("Focus{sep}{}", today().format("%a %m-%d")),
        ActiveView::Board => "Board".to_string(),
        ActiveView::Inbox => match state.inbox_filter.as_deref() {
            Some(id) => format!("Inbox{sep}{}", clean(&state.plugin_label(id).1)),
            None => "Inbox".to_string(),
        },
        ActiveView::Review => format!("Review{sep}{}", fmt_day(state.review_day)),
        ActiveView::Objectives => format!("Objectives{sep}{}", current_quarter(today())),
    }
}

fn draw_main(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let focused = state.pane_focus == PaneFocus::Main;
    // Generous 2-cell horizontal breathing padding on normal/wide terminals.
    let pad_x: u16 = if area.width >= 44 && state.active_view != ActiveView::Board {
        2
    } else {
        1
    };
    let padded = Rect::new(
        area.x.saturating_add(pad_x),
        area.y,
        area.width.saturating_sub(pad_x.saturating_mul(2)),
        area.height,
    );
    let canvas_bg = ctx.theme.tokens().bg_canvas;
    let (header_row, content) = pane_header_v2(
        buf,
        padded,
        &main_title(state, ctx),
        focused,
        canvas_bg,
        ctx,
    );
    // Right-aligned live meta right on the main header row (clean breathing layout).
    match state.active_view {
        ActiveView::Focus => {
            let clock = if ctx.ascii { "@" } else { "◷" };
            let meta = match state.focus.today_checkin.as_deref() {
                Some(time) => format!(
                    "{clock} {}{}{} done today",
                    clean(time),
                    ctx.sep(),
                    state.focus.completed_today
                ),
                None => format!(
                    "{clock} No check-in (C){}{} done",
                    ctx.sep(),
                    state.focus.completed_today
                ),
            };
            let style = if state.focus.today_checkin.is_some() {
                ctx.muted()
            } else {
                ctx.warning()
            };
            put_right(buf, header_row, &meta, style);
        }
        ActiveView::Board if buf.area.width >= INSPECTOR_HIDE_BELOW && !state.zoomed => {
            let label = if state.inspector_enabled() {
                "Hide"
            } else {
                "Inspector"
            };
            let pw = pill_width("i", label);
            if header_row.width > pw + 12 {
                let px = header_row.right().saturating_sub(pw);
                let mut pen = Pen::new(buf, Rect::new(px, header_row.y, pw, 1));
                let rect = put_pill(&mut pen, "i", label, state.inspector_enabled(), ctx);
                out.hits
                    .push(rect, HitTarget::FrameButton(FrameButton::Inspector));
            }
        }
        _ => {}
    }
    out.rects.main_list = content;
    if content.height == 0 || content.width < 6 {
        return;
    }
    match state.active_view {
        ActiveView::Focus => draw_focus(buf, content, state, ctx, out),
        ActiveView::Board => draw_board(buf, content, state, ctx, out),
        ActiveView::Inbox => draw_inbox(buf, content, state, ctx, out),
        ActiveView::Review => draw_review(buf, content, state, ctx, out),
        ActiveView::Objectives => draw_objectives(buf, content, state, ctx, out),
    }
}

fn draw_focus(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let width = usize::from(area.width.saturating_sub(3));
    let today_str = fmt_day(today());
    let mut rows = Vec::new();

    let queued = state.focus.queue.len();
    for (idx, item) in state.focus.queue.iter().enumerate() {
        push_focus_item(&mut rows, idx, item, ctx, width, &today_str);
    }
    if !state.focus.blocked.is_empty() {
        rows.push(Row::blank());
        let style = ctx.warning().add_modifier(Modifier::BOLD);
        rows.push(Row::text(
            format!("BLOCKED{}{}", ctx.sep(), state.focus.blocked.len()),
            style,
        ));
        for (i, item) in state.focus.blocked.iter().enumerate() {
            push_focus_item(&mut rows, queued + i, item, ctx, width, &today_str);
        }
    }
    if state.focus_len() == 0 {
        rows.push(Row::text(
            ctx.chrome("Nothing queued — you're clear."),
            ctx.success(),
        ));
        rows.push(Row::text(
            ctx.chrome("a adds a task · 3 triages the Inbox · 5 plans OKRs"),
            ctx.muted(),
        ));
    }
    let spec = ListSpec {
        selected: (state.focus_len() > 0).then_some(state.focus_selected),
        focused: state.pane_focus == PaneFocus::Main,
        offset: state.focus_offset,
    };
    let hits = &mut out.hits;
    let (offset, geom) = paint_rows(buf, area, &rows, spec, ctx, hits, HitTarget::FocusRow);
    out.focus_offset = offset;
    out.rects.main_scrollbar = geom;
}

fn push_focus_item(
    rows: &mut Vec<Row>,
    idx: usize,
    item: &FocusItem,
    ctx: &Ctx<'_>,
    width: usize,
    today: &str,
) {
    let task = &item.task;
    // Right-aligned priority + due badge so the task title uses the full width without
    // premature truncation.
    let mut right: Vec<Span<'static>> = vec![Span::styled(
        task.priority.as_str(),
        ctx.theme.priority_style(task.priority),
    )];
    if let Some(span) = due_span(task.due.as_deref(), today, ctx) {
        right.push(Span::styled(ctx.sep(), ctx.subtle()));
        right.push(span);
    }
    let glyph = status_glyph(task.status, ctx.ascii);
    let glyph_w = UnicodeWidthStr::width(glyph) + 2;
    let right_w = spans_width(&right);
    let title_budget = if width > glyph_w + right_w + 10 {
        width - glyph_w - right_w - 2
    } else {
        width.saturating_sub(glyph_w).max(6)
    };
    let title = ctx.truncate(&sanitize_terminal_inline(&task.title), title_budget);
    let title_style = match task.status {
        TaskStatus::Open => ctx.text(),
        TaskStatus::Started => ctx.bold(),
        TaskStatus::Done | TaskStatus::Dropped => ctx.theme.task_status_style(task.status),
    };
    let left = vec![
        Span::styled(glyph, ctx.theme.task_status_style(task.status)),
        Span::raw(" "),
        Span::styled(title, title_style),
    ];
    rows.push(Row {
        item: Some(idx),
        line: with_right(left, right, width),
    });

    // Calm secondary line: ID · reason/blocker · estimate · steps · goals.
    let mut second = vec![
        Span::raw("  "),
        Span::styled(task.id.clone(), ctx.subtle()),
        Span::styled(ctx.sep(), ctx.subtle()),
    ];
    if item.is_blocked && !item.open_blockers.is_empty() {
        let text = format!(
            "{} waits on {}",
            ctx.icons.lock,
            item.open_blockers.join(", ")
        );
        second.push(Span::styled(text, ctx.warning()));
    } else {
        second.push(Span::styled(ctx.chrome(&clean(&item.reason)), ctx.muted()));
    }
    if let Some(m) = task.estimate_minutes.filter(|m| *m > 0) {
        second.push(Span::styled(ctx.sep(), ctx.subtle()));
        second.push(Span::styled(
            format!("~{}", format_minutes(m)),
            ctx.subtle(),
        ));
    }
    if item.subtask_total > 0 {
        second.push(Span::styled(ctx.sep(), ctx.subtle()));
        second.push(Span::styled(
            format!("{}/{}", item.subtask_done, item.subtask_total),
            ctx.subtle(),
        ));
    }
    if !item.objective_ids.is_empty() {
        let goals = format!("{}^{}", ctx.sep(), item.objective_ids.join(" ^"));
        second.push(Span::styled(goals, ctx.subtle()));
    }
    rows.push(Row::item(idx, second));
}

fn draw_board(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let col_w = area.width.saturating_sub(3) / 4;
    if col_w < 8 {
        let msg = "Widen the terminal to see the Board";
        buf.set_stringn(
            area.x + 1,
            area.y,
            msg,
            usize::from(area.width.saturating_sub(2)),
            ctx.muted(),
        );
        return;
    }
    let focused = state.pane_focus == PaneFocus::Main;
    let today_str = fmt_day(today());
    let dragging = state.dnd.active_payload().cloned();
    let mut x = area.x;
    for (col, tasks) in state.board_tasks.iter().enumerate() {
        let width = if col == 3 {
            area.right().saturating_sub(x)
        } else {
            col_w
        };
        let rect = Rect::new(x, area.y, width, area.height);
        out.rects.board_cols[col] = rect;
        out.hits.push(rect, HitTarget::BoardColumn(col));
        if col > 0 && (!ctx.theme.supports_tonal_surfaces() || ctx.ascii) {
            paint_vertical_divider(
                buf,
                x.saturating_sub(1),
                area.y,
                area.height,
                false,
                &ctx.fs,
            );
        }
        let status = TaskStatus::from_col_index(col);
        let active_col = col == state.board_col;
        let mut pen = Pen::new(buf, row_at(rect, 0));
        pen.space(1);
        pen.put(
            status_glyph(status, ctx.ascii),
            ctx.theme.task_status_style(status),
        );
        pen.space(1);
        let label_style = if active_col && focused {
            ctx.brand()
        } else {
            ctx.bold()
        };
        pen.put(status.label(), label_style);
        pen.space(1);
        pen.put(&tasks.len().to_string(), ctx.muted());

        let text_w = usize::from(width.saturating_sub(2));
        let mut rows = Vec::with_capacity(tasks.len() * 2);
        for (i, task) in tasks.iter().enumerate() {
            let ghost = dragging.as_deref() == Some(task.id.as_str());
            let mut first = vec![
                Span::styled(task.id.clone(), ctx.muted()),
                Span::raw(" "),
                Span::styled(
                    task.priority.as_str(),
                    ctx.theme.priority_style(task.priority),
                ),
            ];
            if let Some(span) = due_span(task.due.as_deref(), &today_str, ctx) {
                if spans_width(&first) + span.width() < text_w {
                    first.push(Span::raw(" "));
                    first.push(span);
                }
            }
            let title_style = if ghost {
                ctx.subtle()
            } else if status == TaskStatus::Started {
                ctx.bold()
            } else if status.is_active() {
                ctx.text()
            } else {
                ctx.theme.task_status_style(status)
            };
            let title = ctx.truncate(&sanitize_terminal_inline(&task.title), text_w);
            rows.push(Row::item(i, first));
            rows.push(Row::item(i, vec![Span::styled(title, title_style)]));
        }
        if rows.is_empty() {
            let hint = match status {
                TaskStatus::Open => "a adds a task",
                TaskStatus::Started => "s starts one",
                TaskStatus::Done => "d completes one",
                TaskStatus::Dropped => "x drops one",
            };
            rows.push(Row::text(hint, ctx.subtle()));
        }
        let spec = ListSpec {
            selected: (active_col && !tasks.is_empty()).then(|| state.board_row[col]),
            focused,
            offset: state.board_offset[col],
        };
        let list = Rect::new(
            x,
            area.y.saturating_add(1),
            width,
            area.height.saturating_sub(1),
        );
        let (offset, geom) = paint_rows(buf, list, &rows, spec, ctx, &mut out.hits, |row| {
            HitTarget::BoardCard { col, row }
        });
        out.board_offset[col] = offset;
        out.rects.board_scrollbars[col] = geom;
        x = x.saturating_add(col_w + 1);
    }
}

fn draw_inbox(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    // Filter chips: All + one per app with untriaged items (monochrome dot + name, no OS emoji).
    let mut chips: Vec<(Option<String>, String)> =
        vec![(None, format!("All {}", state.total_inbox_count()))];
    for id in state.inbox_chip_ids() {
        let (_, name) = state.plugin_label(&id);
        let (dot, _) = ctx.app_dot(&id);
        let n = state.inbox_counts.get(&id).copied().unwrap_or(0);
        chips.push((Some(id), clean(&format!("{dot} {name} {n}"))));
    }
    let mut pen = Pen::new(buf, row_at(area, 0));
    for (i, (id, label)) in chips.iter().enumerate() {
        let text = format!(" {label} ");
        let w = UnicodeWidthStr::width(text.as_str());
        if pen.room() < w + 1 {
            break;
        }
        let probe = Rect::new(pen.x, pen.y, u16::try_from(w).unwrap_or(0), 1);
        let hovered = ctx.hovered(probe);
        let style = if state.inbox_filter == *id {
            ctx.theme.brand_pill(hovered)
        } else {
            ctx.theme.surface_pill_style(hovered)
        };
        let rect = pen.put(&text, style);
        out.hits.push(rect, HitTarget::InboxChip(i));
        pen.space(1);
    }

    // Quiet inline triage bar below chips.
    let mut pen = Pen::new(buf, row_at(area, 1));
    for (idx, (key, label, id)) in INBOX_HINTS.iter().enumerate() {
        let w = UnicodeWidthStr::width(*key) + UnicodeWidthStr::width(*label) + 4;
        if pen.room() < w {
            break;
        }
        if idx > 0 {
            pen.put("  ", Style::default());
        }
        let start = pen.x;
        pen.put(key, ctx.fs.keycap);
        pen.space(1);
        pen.put(label, ctx.fs.muted);
        out.hits.push(
            Rect::new(start, pen.y, pen.x.saturating_sub(start), 1),
            HitTarget::Hint(*id),
        );
    }

    let list = Rect::new(
        area.x,
        area.y.saturating_add(3),
        area.width,
        area.height.saturating_sub(3),
    );
    let width = usize::from(list.width.saturating_sub(3));
    // Two blank placeholders per item keep scrolling exact; only visible rows get formatted.
    let mut rows: Vec<Row> = (0..state.inbox.len() * 2)
        .map(|i| Row {
            item: Some(i / 2),
            line: Line::default(),
        })
        .collect();
    if rows.is_empty() {
        rows.push(Row::text(
            format!("{} Inbox zero", ctx.icons.success),
            ctx.success(),
        ));
        rows.push(Row::text(
            ctx.chrome("R pulls your apps · I captures by hand"),
            ctx.muted(),
        ));
    }
    let spec = ListSpec {
        selected: (!state.inbox.is_empty()).then_some(state.inbox_selected),
        focused: state.pane_focus == PaneFocus::Main,
        offset: state.inbox_offset,
    };
    let viewport = usize::from(list.intersection(buf.area).height);
    let first = list_offset(&rows, spec, viewport);
    let paired = rows
        .iter_mut()
        .zip(state.inbox.iter().flat_map(|item| [item, item]));
    for (i, (row, item)) in paired.enumerate().skip(first).take(viewport) {
        row.line = if i % 2 == 0 {
            let (_, name) = state.plugin_label(&item.plugin_id);
            let (dot, dot_style) = ctx.app_dot(&item.plugin_id);
            let app_tag = clean(&name);
            let right = vec![Span::styled(app_tag.clone(), ctx.subtle())];
            let dot_w = UnicodeWidthStr::width(dot.as_str()) + 2;
            let budget = width.saturating_sub(dot_w + app_tag.width() + 2).max(8);
            let title = ctx.truncate(&sanitize_terminal_inline(&item.title), budget);
            let left = vec![
                Span::styled(dot, dot_style),
                Span::raw(" "),
                Span::styled(title, ctx.text()),
            ];
            with_right(left, right, width)
        } else {
            let mut second = vec![Span::raw("  "), Span::styled(item.id.clone(), ctx.subtle())];
            let summary = clean(&item.summary);
            if !summary.trim().is_empty() {
                second.push(Span::styled(ctx.sep(), ctx.subtle()));
                second.push(Span::styled(summary, ctx.muted()));
            }
            if item.source_url.is_some() {
                second.push(Span::styled(format!(" {}", ctx.icons.link), ctx.subtle()));
            }
            Line::from(second)
        };
    }
    let hits = &mut out.hits;
    let (offset, geom) = paint_rows(buf, list, &rows, spec, ctx, hits, HitTarget::InboxRow);
    out.inbox_offset = offset;
    out.rects.main_scrollbar = geom;
}

fn draw_review(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let today_day = today();
    let review_day = fmt_day(state.review_day);

    // Day switcher.
    let mut pen = Pen::new(buf, row_at(area, 0));
    pen.space(1);
    let prev = if ctx.ascii { "< Prev" } else { "‹ Prev" };
    let rect = hover_text(&mut pen, prev, ctx.muted(), ctx);
    out.hits.push(rect, HitTarget::ReviewPrevDay);
    pen.space(2);
    pen.put(
        &state.review_day.format("%a %Y-%m-%d").to_string(),
        ctx.bold(),
    );
    if state.review_day == today_day {
        pen.space(1);
        pen.put(" today ", ctx.theme.brand_pill(false));
    }
    pen.space(2);
    let next = if ctx.ascii { "Next >" } else { "Next ›" };
    let next_style = if state.review_day >= today_day {
        ctx.subtle()
    } else {
        ctx.muted()
    };
    let rect = hover_text(&mut pen, next, next_style, ctx);
    out.hits.push(rect, HitTarget::ReviewNextDay);

    // 7-day activity bar.
    let bars: [&str; 9] = if ctx.ascii {
        [" ", ".", ":", "-", "=", "+", "*", "#", "#"]
    } else {
        [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"]
    };
    let max_minutes = state
        .weekly
        .days
        .iter()
        .map(|d| d.minutes)
        .max()
        .unwrap_or(0)
        .max(1);
    let mut pen = Pen::new(buf, row_at(area, 1));
    pen.space(1);
    for metric in &state.weekly.days {
        let label: String = NaiveDate::parse_from_str(&metric.day, "%Y-%m-%d").map_or_else(
            |_| short_date(&metric.day).to_string(),
            |d| d.format("%a").to_string().chars().take(2).collect(),
        );
        let level = if metric.minutes > 0 {
            usize::try_from((metric.minutes * 7 / max_minutes).clamp(1, 8)).unwrap_or(1)
        } else {
            usize::from(metric.completed > 0)
        };
        let label_style = if metric.day == review_day {
            ctx.brand()
        } else {
            ctx.muted()
        };
        pen.put(&label, label_style);
        pen.put(
            bars.get(level).copied().unwrap_or(" "),
            ctx.theme.fg(ctx.theme.brand()),
        );
        if metric.completed > 0 {
            pen.put(&metric.completed.to_string(), ctx.success());
        }
        pen.space(1);
    }

    // Action buttons.
    let mut pen = Pen::new(buf, row_at(area, 2));
    pen.space(1);
    for (key, label, id) in REVIEW_BUTTONS {
        if pen.room() < key.len() + label.len() + 4 {
            break;
        }
        let rect = put_button(&mut pen, key, label, ctx);
        out.hits.push(rect, HitTarget::Hint(*id));
        pen.space(1);
    }

    let body = Rect::new(
        area.x,
        area.y.saturating_add(4),
        area.width,
        area.height.saturating_sub(4),
    );
    let rows = review_rows(state, ctx);
    let spec = ListSpec {
        selected: None,
        focused: false,
        offset: state.review_scroll,
    };
    let (offset, geom) = paint_rows(buf, body, &rows, spec, ctx, &mut out.hits, |_| {
        HitTarget::Pane(PaneFocus::Main)
    });
    out.review_scroll = offset;
    out.rects.main_scrollbar = geom;
}

fn review_rows(state: &AppState, ctx: &Ctx<'_>) -> Vec<Row> {
    let review = &state.day_review;
    let heading = ctx.brand();
    let mut rows = Vec::new();
    let checkin = match review.checkin.as_deref() {
        Some(time) => Span::styled(clean(time), ctx.text()),
        None => Span::styled("not yet — C checks in", ctx.muted()),
    };
    rows.push(Row::plain(vec![
        Span::styled("CHECK-IN", heading),
        Span::raw("  "),
        checkin,
    ]));
    rows.push(Row::blank());

    for (label, tasks) in [
        ("COMPLETED", &review.completed_tasks),
        ("IN PROGRESS", &review.started_tasks),
    ] {
        rows.push(Row::text(
            format!("{label}{}{}", ctx.sep(), tasks.len()),
            heading,
        ));
        if tasks.is_empty() {
            rows.push(Row::text(ctx.chrome("  —"), ctx.subtle()));
        }
        for task in tasks {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(task_spans(task, ctx, 200, Vec::new()));
            rows.push(Row::plain(spans));
        }
        rows.push(Row::blank());
    }

    rows.push(Row::text(
        format!(
            "WORKLOG{}{}",
            ctx.sep(),
            format_minutes(review.total_minutes)
        ),
        heading,
    ));
    if review.worklogs.is_empty() {
        rows.push(Row::text(
            ctx.chrome("  w logs work · K saves a checkpoint"),
            ctx.subtle(),
        ));
    }
    rows.extend(worklog_rows(&review.worklogs, ctx, false));
    rows.push(Row::blank());

    let week = &state.weekly;
    let arrow = if ctx.ascii { "->" } else { "→" };
    rows.push(Row::text(
        format!(
            "THIS WEEK  {} {arrow} {}",
            short_date(&week.start_day),
            short_date(&week.end_day)
        ),
        heading,
    ));
    rows.push(Row::text(
        format!(
            "  {} done{}{} logged{}{} check-ins",
            week.completed_tasks.len(),
            ctx.sep(),
            format_minutes(week.total_minutes),
            ctx.sep(),
            week.checkins_count
        ),
        ctx.secondary(),
    ));
    rows.push(Row::text(
        ctx.chrome("  r copies this day as Markdown · yr copies the week"),
        ctx.subtle(),
    ));
    rows
}

fn draw_objectives(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let width = usize::from(area.width.saturating_sub(3));
    let show_bar = width >= 44;
    // Blank placeholders keep every row's item for scrolling; only visible rows get formatted.
    let mut rows: Vec<Row> = (0..state.obj_rows.len())
        .map(|idx| Row {
            item: Some(idx),
            line: Line::default(),
        })
        .collect();
    if rows.is_empty() {
        let quarter = current_quarter(today());
        rows.push(Row::text(
            format!("No objectives for {quarter} yet."),
            ctx.muted(),
        ));
        rows.push(Row::text(
            ctx.chrome("N creates one · n adds key results"),
            ctx.subtle(),
        ));
    }
    let spec = ListSpec {
        selected: (!state.obj_rows.is_empty()).then_some(state.obj_selected),
        focused: state.pane_focus == PaneFocus::Main,
        offset: state.obj_offset,
    };
    let viewport = usize::from(area.intersection(buf.area).height);
    let first = list_offset(&rows, spec, viewport);
    let visible = rows
        .iter_mut()
        .zip(&state.obj_rows)
        .skip(first)
        .take(viewport);
    for (row, tree_row) in visible {
        row.line = obj_row_line(state, tree_row, ctx, width, show_bar);
    }
    let (offset, geom) = paint_rows(
        buf,
        area,
        &rows,
        spec,
        ctx,
        &mut out.hits,
        HitTarget::ObjRow,
    );
    out.obj_offset = offset;
    out.rects.main_scrollbar = geom;

    // Inline KR −5% / +5% pills (registered after rows so they win the hit test).
    let text_w = area.width.saturating_sub(3);
    if text_w < 24 {
        return;
    }
    let bx = area.x.saturating_add(2).saturating_add(text_w - 7);
    let visible = state
        .obj_rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(usize::from(area.height));
    let (minus, plus) = if ctx.ascii || !ctx.theme.supports_tonal_surfaces() {
        ("[-]", "[+]")
    } else {
        (" − ", " + ")
    };
    for (idx, row) in visible {
        if !matches!(row, ObjTreeRow::KeyResult { .. }) {
            continue;
        }
        let Ok(dy) = u16::try_from(idx - offset) else {
            break;
        };
        let y = area.y.saturating_add(dy);
        for (dx, label, delta) in [(0u16, minus, -5i16), (4, plus, 5)] {
            let rect = Rect::new(bx.saturating_add(dx), y, 3, 1);
            let style = ctx.theme.surface_pill_style(ctx.hovered(rect));
            buf.set_stringn(rect.x, y, label, 3, style);
            out.hits.push(rect, HitTarget::KrAdjust { row: idx, delta });
        }
    }
}

fn obj_row_line(
    state: &AppState,
    row: &ObjTreeRow,
    ctx: &Ctx<'_>,
    width: usize,
    show_bar: bool,
) -> Line<'static> {
    let progress = |pct: u8| -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        if show_bar {
            let bar = progress_bar(pct, 6, ctx.ascii);
            spans.push(Span::styled(bar, ctx.theme.progress_style(pct)));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(format!("{pct:>3}%"), ctx.text()));
        spans.push(Span::raw(" ".repeat(KR_BUTTONS_W)));
        spans
    };
    match row {
        ObjTreeRow::Objective { id } => {
            let Some(obj) = state.objective(id) else {
                return Line::from(id.clone());
            };
            let chevron = if state.collapsed_objectives.contains(id) {
                ctx.icons.chevron_right
            } else {
                ctx.icons.chevron_down
            };
            let right = progress(obj.average_progress);
            let fixed = UnicodeWidthStr::width(chevron) + id.width() + 3;
            let budget = width.saturating_sub(fixed + spans_width(&right));
            let title = ctx.truncate(&sanitize_terminal_inline(&obj.objective.title), budget);
            let left = vec![
                Span::styled(chevron, ctx.brand()),
                Span::raw(" "),
                Span::styled(id.clone(), ctx.muted()),
                Span::raw(" "),
                Span::styled(title, ctx.bold()),
            ];
            with_right(left, right, width)
        }
        ObjTreeRow::KeyResult { kr_id, .. } => {
            let Some(kr) = state.key_result(kr_id) else {
                return Line::from(format!("   {kr_id}"));
            };
            let right = progress(kr.progress);
            let budget = width.saturating_sub(kr_id.width() + 5 + spans_width(&right));
            let title = clean(&kr.title);
            let arrow = if ctx.ascii { "->" } else { "→" };
            let target = if kr.target.trim().is_empty() {
                String::new()
            } else {
                format!(" {arrow} {}", clean(&kr.target))
            };
            let (title, target) = if title.width() + target.width() <= budget {
                (title, target)
            } else {
                (ctx.truncate(&title, budget), String::new())
            };
            let left = vec![
                Span::raw("   "),
                Span::styled(kr_id.clone(), ctx.muted()),
                Span::raw(" "),
                Span::styled(title, ctx.text()),
                Span::styled(target, ctx.subtle()),
            ];
            with_right(left, right, width)
        }
        ObjTreeRow::Task { task_id, .. } => {
            let Some(task) = state.find_task(task_id) else {
                return Line::from(format!("     {task_id}"));
            };
            let mut spans = vec![Span::raw("     ")];
            spans.extend(task_spans(task, ctx, width.saturating_sub(5), Vec::new()));
            Line::from(spans)
        }
        ObjTreeRow::UnalignedHeader => {
            let chevron = if state.collapsed_objectives.contains(UNALIGNED_KEY) {
                ctx.icons.chevron_right
            } else {
                ctx.icons.chevron_down
            };
            Line::from(vec![
                Span::styled(chevron, ctx.muted()),
                Span::raw(" "),
                Span::styled("Unaligned", ctx.secondary().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(
                        " {} active tasks without a goal",
                        state.unaligned_tasks.len()
                    ),
                    ctx.subtle(),
                ),
            ])
        }
    }
}

// ───────────────────────────── Inspector ─────────────────────────────

fn draw_inspector(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    let focused = state.pane_focus == PaneFocus::Inspector;
    let bg = ctx.theme.sidebar_surface_bg();
    let pad_x: u16 = if area.width >= 26 { 2 } else { 1 };
    let padded = Rect::new(
        area.x.saturating_add(pad_x),
        area.y,
        area.width.saturating_sub(pad_x.saturating_mul(2)),
        area.height,
    );
    let title = match &state.selected_task_detail {
        Some(detail) => format!("Inspector{}{}", ctx.sep(), detail.task.id),
        None => "Inspector".to_string(),
    };
    let (header_row, inner) = pane_header_v2(buf, padded, &title, focused, bg, ctx);
    let hide_w = pill_width("i", "Hide");
    if header_row.width > hide_w + 12 {
        let hx = header_row.right().saturating_sub(hide_w);
        let mut pen = Pen::new(buf, Rect::new(hx, header_row.y, hide_w, 1));
        let rect = put_pill(&mut pen, "i", "Hide", false, ctx);
        out.hits
            .push(rect, HitTarget::FrameButton(FrameButton::Inspector));
    }
    if inner.width < 8 || inner.height < 2 {
        return;
    }
    match &state.selected_task_detail {
        Some(detail) => draw_task_detail(buf, inner, state, detail, ctx, out),
        None => draw_context_detail(buf, inner, state, ctx, out),
    }
}

fn draw_task_detail(
    buf: &mut Buffer,
    inner: Rect,
    state: &AppState,
    detail: &TaskDetail,
    ctx: &Ctx<'_>,
    out: &mut Out,
) {
    let focused = state.pane_focus == PaneFocus::Inspector;
    let task = &detail.task;
    let width = usize::from(inner.width);
    let bottom = inner.bottom();
    let mut y = inner.y;

    let title = sanitize_terminal_inline(&task.title);
    for line in wrap_plain_text(&title, width).into_iter().take(2) {
        if y >= bottom {
            return;
        }
        buf.set_stringn(inner.x, y, &line, width, ctx.bold());
        y += 1;
    }

    if y < bottom {
        let status_style = ctx.theme.task_status_style(task.status);
        let mut pen = Pen::new(buf, Rect::new(inner.x, y, inner.width, 1));
        pen.put(status_glyph(task.status, ctx.ascii), status_style);
        pen.space(1);
        pen.put(task.status.label(), status_style);
        pen.put(ctx.sep(), ctx.subtle());
        pen.put(
            task.priority.as_str(),
            ctx.theme.priority_style(task.priority),
        );
        if let Some(span) = due_span(task.due.as_deref(), &fmt_day(today()), ctx) {
            pen.put(ctx.sep(), ctx.subtle());
            pen.put(&span.content, span.style);
        }
        if let Some(m) = task.estimate_minutes.filter(|m| *m > 0) {
            pen.put(ctx.sep(), ctx.subtle());
            pen.put(&format!("~{}", format_minutes(m)), ctx.muted());
        }
        y += 1;
    }

    let mut chips: Vec<String> = task.tags.iter().map(|t| format!("#{}", clean(t))).collect();
    chips.extend(detail.objective_ids.iter().map(|o| format!("^{o}")));
    if !chips.is_empty() && y < bottom {
        buf.set_stringn(inner.x, y, chips.join(" "), width, ctx.subtle());
        y += 1;
    }
    if !detail.blocker_ids.is_empty() && y < bottom {
        let text = format!(
            "{} waits on {}",
            ctx.icons.lock,
            detail.blocker_ids.join(", ")
        );
        buf.set_stringn(inner.x, y, text, width, ctx.warning());
        y += 1;
    }
    if !detail.blocking_ids.is_empty() && y < bottom {
        let text = format!("blocks {}", detail.blocking_ids.join(", "));
        buf.set_stringn(inner.x, y, text, width, ctx.muted());
        y += 1;
    }
    if (task.source_plugin.is_some() || task.source_url.is_some()) && y < bottom {
        let mut pen = Pen::new(buf, Rect::new(inner.x, y, inner.width, 1));
        let enter = if ctx.ascii { "Enter" } else { "⏎" };
        let read_rect = put_pill(&mut pen, enter, "Read", true, ctx);
        out.hits.push(read_rect, HitTarget::InspectorSource);
        // Only registered apps get an Open App target (never `manual`).
        if let Some(pid) = state.app_plugin_id(task.source_plugin.as_deref()) {
            let (_, name) = state.plugin_label(&pid);
            let (dot, _) = ctx.app_dot(&pid);
            let label = clean(&format!("{dot} {name}"));
            if pen.room() > UnicodeWidthStr::width(label.as_str()) + 3 {
                pen.space(1);
                let rect = put_chip(&mut pen, &label, ctx.secondary(), ctx);
                out.hits.push(rect, HitTarget::InspectorOpenApp);
            }
        }
        if let Some(url) = task.source_url.as_deref() {
            if pen.room() >= 6 {
                pen.space(1);
                let url_label = if ctx.ascii { "URL" } else { "↗ URL" };
                let rect = put_chip(
                    &mut pen,
                    url_label,
                    ctx.theme.tokens().link_style(false),
                    ctx,
                );
                out.hits.push(rect, HitTarget::InspectorOpenUrl);
                out.links.add(rect, url);
            }
        }
        y += 1;
    }
    if y >= bottom {
        return;
    }
    if y + 4 < bottom {
        y += 1;
    }

    let done = detail.subtasks.iter().filter(|s| s.done).count();
    let tabs = [
        (InspectorTab::Details, "Details".to_string()),
        (
            InspectorTab::Steps,
            format!("Steps {done}/{}", detail.subtasks.len()),
        ),
        (InspectorTab::Log, format!("Log {}", detail.worklogs.len())),
    ];
    let bg = ctx.theme.sidebar_surface_bg();
    let mut pen = Pen::new(buf, Rect::new(inner.x, y, inner.width, 1));
    let mut active_span: Option<(u16, u16)> = None;
    for (tab, label) in tabs {
        let active = tab == state.inspector_tab;
        let w = u16::try_from(UnicodeWidthStr::width(label.as_str())).unwrap_or(0);
        let hovered = ctx.hovered(Rect::new(pen.x, pen.y, w, 1));
        let style = if active {
            ctx.on_surface(ctx.brand(), bg)
        } else if hovered {
            ctx.on_surface(ctx.text(), bg)
        } else {
            ctx.on_surface(ctx.muted(), bg)
        };
        let rect = pen.put(&label, style);
        if active {
            active_span = Some((rect.x, rect.width));
        }
        out.hits.push(rect, HitTarget::InspectorTab(tab));
        pen.space(2);
    }
    y += 1;
    // Crisp underline beneath the active Inspector tab.
    if y < bottom {
        if let Some((ux, uw)) = active_span {
            let line = if ctx.ascii { "-" } else { "─" }.repeat(usize::from(uw));
            buf.set_stringn(
                ux,
                y,
                &line,
                usize::from(uw),
                ctx.on_surface(ctx.brand(), bg),
            );
        }
        y += 1;
    }

    let body = Rect::new(inner.x, y, inner.width, bottom.saturating_sub(y));
    out.rects.inspector_body = body;
    if body.height == 0 {
        return;
    }
    let rows: Vec<Row> = match state.inspector_tab {
        InspectorTab::Details => {
            out.hits.push(body, HitTarget::InspectorDetails);
            if state.detail_editing {
                out.inspector_scroll = paint_editor(
                    buf,
                    body,
                    &state.detail_draft,
                    state.detail_cursor,
                    state.inspector_scroll,
                    ctx,
                );
                return;
            }
            if task.detail.trim().is_empty() {
                vec![
                    Row::text("No details yet.", ctx.muted()),
                    Row::text("e or click here to write Markdown", ctx.subtle()),
                ]
            } else {
                let md_width = body.width.saturating_sub(2);
                let lines = inspector_markdown(state, out, &task.detail, md_width, ctx);
                let (offset, geom) = paint_lines(buf, body, lines, state.inspector_scroll, ctx);
                out.inspector_scroll = offset;
                out.rects.inspector_scrollbar = geom;
                return;
            }
        }
        InspectorTab::Steps => {
            let mut rows: Vec<Row> = detail
                .subtasks
                .iter()
                .enumerate()
                .map(|(i, step)| {
                    let (glyph, style) = if step.done {
                        (
                            ctx.icons.check_on,
                            ctx.subtle().add_modifier(Modifier::CROSSED_OUT),
                        )
                    } else {
                        (ctx.icons.check_off, ctx.text())
                    };
                    let glyph_style = if step.done {
                        ctx.success()
                    } else {
                        ctx.muted()
                    };
                    Row::item(
                        i,
                        vec![
                            Span::styled(glyph, glyph_style),
                            Span::raw(" "),
                            Span::styled(clean(&step.title), style),
                        ],
                    )
                })
                .collect();
            rows.push(Row::blank());
            rows.push(Row::text(
                ctx.chrome("n adds a step · Space / click toggles"),
                ctx.subtle(),
            ));
            let spec = ListSpec {
                selected: (!detail.subtasks.is_empty()).then_some(state.selected_subtask),
                focused,
                offset: state.inspector_scroll,
            };
            let (offset, geom) = paint_rows(
                buf,
                body,
                &rows,
                spec,
                ctx,
                &mut out.hits,
                HitTarget::InspectorStep,
            );
            out.inspector_scroll = offset;
            out.rects.inspector_scrollbar = geom;
            return;
        }
        InspectorTab::Log => {
            let mut rows = worklog_rows(&detail.worklogs, ctx, true);
            if rows.is_empty() {
                rows.push(Row::text("No log entries yet.", ctx.muted()));
                rows.push(Row::text(
                    ctx.chrome("w logs work · K saves a checkpoint"),
                    ctx.subtle(),
                ));
            }
            rows
        }
    };
    let spec = ListSpec {
        selected: None,
        focused,
        offset: state.inspector_scroll,
    };
    let (offset, geom) = paint_rows(buf, body, &rows, spec, ctx, &mut out.hits, |_| {
        HitTarget::InspectorDetails
    });
    out.inspector_scroll = offset;
    out.rects.inspector_scrollbar = geom;
}

/// Inspector content when no task is selected (inbox preview, OKR summary, or tips).
fn draw_context_detail(
    buf: &mut Buffer,
    inner: Rect,
    state: &AppState,
    ctx: &Ctx<'_>,
    out: &mut Out,
) {
    let width = usize::from(inner.width);
    let bottom = inner.bottom();
    let mut y = inner.y;
    let mut rows: Vec<Row> = Vec::new();
    let selected_objective = state
        .selected_objective_id()
        .and_then(|id| state.objective(&id));
    match state.active_view {
        ActiveView::Inbox => {
            if let Some(item) = state.selected_inbox() {
                let title = sanitize_terminal_inline(&item.title);
                for line in wrap_plain_text(&title, width).into_iter().take(2) {
                    if y < bottom {
                        buf.set_stringn(inner.x, y, &line, width, ctx.bold());
                        y += 1;
                    }
                }
                if y < bottom {
                    let (_, name) = state.plugin_label(&item.plugin_id);
                    let (dot, dot_style) = ctx.app_dot(&item.plugin_id);
                    let mut pen = Pen::new(buf, Rect::new(inner.x, y, inner.width, 1));
                    pen.put(&dot, dot_style);
                    pen.space(1);
                    pen.put(&clean(&name), ctx.secondary());
                    pen.put(ctx.sep(), ctx.subtle());
                    pen.put(&item.id, ctx.muted());
                    pen.put(ctx.sep(), ctx.subtle());
                    pen.put(
                        item.status.as_str(),
                        ctx.theme.inbox_status_style(item.status),
                    );
                    y += 1;
                }
                if y < bottom {
                    let mut pen = Pen::new(buf, Rect::new(inner.x, y, inner.width, 1));
                    let enter = if ctx.ascii { "Enter" } else { "⏎" };
                    let read_rect = put_pill(&mut pen, enter, "Read", true, ctx);
                    out.hits.push(read_rect, HitTarget::InspectorSource);
                    if state.plugins.get(&item.plugin_id).is_some() && pen.room() >= 7 {
                        pen.space(1);
                        let app_rect = put_pill(&mut pen, "o", "App", false, ctx);
                        out.hits.push(app_rect, HitTarget::InspectorOpenApp);
                    }
                    if let Some(url) = item.source_url.as_deref() {
                        if pen.room() >= 7 {
                            pen.space(1);
                            let url_rect = put_pill(&mut pen, "O", "URL", false, ctx);
                            out.hits.push(url_rect, HitTarget::InspectorOpenUrl);
                            out.links.add(url_rect, url);
                        }
                    }
                    y += 1;
                }
                rows.push(Row::blank());
                let cached = state
                    .reader_cache
                    .get(&(item.plugin_id.clone(), item.source_ref.clone()))
                    .map(String::as_str);
                let body_text = cached.unwrap_or(&item.summary);
                if body_text.trim().is_empty() {
                    rows.push(Row::text(
                        "Press Enter to read this page inside WorkStack.",
                        ctx.muted(),
                    ));
                } else {
                    let md_width = inner.width.saturating_sub(2);
                    for line in inspector_markdown(state, out, body_text, md_width, ctx) {
                        let line = line.clone();
                        rows.push(Row { item: None, line });
                    }
                }
                rows.push(Row::blank());
                rows.push(Row::text(
                    ctx.chrome("Enter read · o app · O url · c task · x dismiss"),
                    ctx.subtle(),
                ));
            } else {
                rows.push(Row::text("Nothing to triage.", ctx.muted()));
                rows.push(Row::text(
                    ctx.chrome("R pulls fresh items · I captures one"),
                    ctx.subtle(),
                ));
            }
        }
        ActiveView::Objectives => match selected_objective {
            Some(obj) => {
                let title = sanitize_terminal_inline(&obj.objective.title);
                for line in wrap_plain_text(&title, width.saturating_sub(2)) {
                    rows.push(Row::text(line, ctx.bold()));
                }
                rows.push(Row::plain(vec![
                    Span::styled(obj.objective.id.clone(), ctx.muted()),
                    Span::styled(ctx.sep(), ctx.subtle()),
                    Span::styled(clean(&obj.objective.quarter), ctx.muted()),
                    Span::styled(ctx.sep(), ctx.subtle()),
                    Span::styled(obj.objective.status.as_str(), ctx.muted()),
                ]));
                let pct = obj.average_progress;
                rows.push(Row::plain(vec![
                    Span::styled(
                        progress_bar(pct, 12, ctx.ascii),
                        ctx.theme.progress_style(pct),
                    ),
                    Span::styled(format!(" {pct}%"), ctx.bold()),
                ]));
                rows.push(Row::blank());
                for kr in &obj.key_results {
                    rows.push(Row::plain(vec![
                        Span::styled(kr.id.clone(), ctx.muted()),
                        Span::raw(" "),
                        Span::styled(clean(&kr.title), ctx.text()),
                    ]));
                    let mut meta = vec![
                        Span::raw("  "),
                        Span::styled(
                            progress_bar(kr.progress, 8, ctx.ascii),
                            ctx.theme.progress_style(kr.progress),
                        ),
                        Span::styled(format!(" {}%", kr.progress), ctx.text()),
                    ];
                    if !kr.target.trim().is_empty() {
                        let target = format!("{}{}", ctx.sep(), clean(&kr.target));
                        meta.push(Span::styled(target, ctx.subtle()));
                    }
                    rows.push(Row::plain(meta));
                }
                let aligned = state.obj_tasks.get(&obj.objective.id).map_or(0, Vec::len);
                rows.push(Row::blank());
                rows.push(Row::text(
                    format!("{aligned} aligned tasks"),
                    ctx.secondary(),
                ));
                rows.push(Row::text(
                    ctx.chrome("+/- moves a KR 5% · e sets it exactly"),
                    ctx.subtle(),
                ));
            }
            None => {
                rows.push(Row::text("Select an objective or key result.", ctx.muted()));
                rows.push(Row::text(
                    ctx.chrome("N new objective · n new key result"),
                    ctx.subtle(),
                ));
            }
        },
        ActiveView::Focus | ActiveView::Review => {
            rows.push(Row::text(
                "Select a task to see details, steps and log.",
                ctx.muted(),
            ));
            rows.push(Row::text(
                ctx.chrome("a adds a task · s starts · d completes"),
                ctx.subtle(),
            ));
        }
        ActiveView::Board => {
            rows.push(Row::text("Select a card to inspect it.", ctx.muted()));
            rows.push(Row::text(
                "Drag cards between columns, or H / L",
                ctx.subtle(),
            ));
        }
    }
    let body = Rect::new(inner.x, y, inner.width, bottom.saturating_sub(y));
    out.rects.inspector_body = body;
    let spec = ListSpec {
        selected: None,
        focused: false,
        offset: state.inspector_scroll,
    };
    let (offset, geom) = paint_rows(buf, body, &rows, spec, ctx, &mut out.hits, |_| {
        HitTarget::Pane(PaneFocus::Inspector)
    });
    out.inspector_scroll = offset;
    out.rects.inspector_scrollbar = geom;
}

/// Byte-cursor single-line field: `before`, reversed cursor cell, `after` (kit windowing).
fn paint_cursor_line(buf: &mut Buffer, row: Rect, text: &str, cursor: usize, ctx: &Ctx<'_>) {
    if row.width < 2 || row.height == 0 {
        return;
    }
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let window = windowed_single_line_input(text, cursor, usize::from(row.width - 1));
    let before = sanitize_terminal_inline(&window.before_cursor);
    let after = sanitize_terminal_inline(&window.after_cursor);
    let mut rest = after.chars();
    let under = rest
        .next()
        .map_or_else(|| " ".to_string(), |c| c.to_string());
    let mut pen = Pen::new(buf, row);
    pen.put(&before, ctx.text());
    pen.put(&under, Style::default().add_modifier(Modifier::REVERSED));
    pen.put(rest.as_str(), ctx.text());
}

fn paint_input(
    buf: &mut Buffer,
    row: Rect,
    text: &str,
    cursor: usize,
    placeholder: &str,
    ctx: &Ctx<'_>,
) {
    if row.width < 4 || row.height == 0 {
        return;
    }
    let prompt = if ctx.ascii { "> " } else { "› " };
    buf.set_stringn(row.x, row.y, prompt, 2, ctx.brand());
    let field = Rect::new(row.x + 2, row.y, row.width - 2, 1);
    if text.is_empty() {
        let mut pen = Pen::new(buf, field);
        pen.put(" ", Style::default().add_modifier(Modifier::REVERSED));
        pen.put(placeholder, ctx.subtle());
    } else {
        paint_cursor_line(buf, field, text, cursor, ctx);
    }
}

/// Inline multi-line Markdown editor for task details. Returns the new scroll offset.
fn paint_editor(
    buf: &mut Buffer,
    area: Rect,
    draft: &str,
    cursor: usize,
    scroll: usize,
    ctx: &Ctx<'_>,
) -> usize {
    if area.height == 0 || area.width < 4 {
        return scroll;
    }
    buf.set_style(area, ctx.theme.tokens().elevated_style());
    let lines: Vec<&str> = draft.split('\n').collect();
    let cursor = cursor.min(draft.len());
    let (mut cur_line, mut cur_byte, mut start) = (0, 0, 0);
    for (idx, line) in lines.iter().enumerate() {
        let end = start + line.len();
        if cursor <= end {
            cur_line = idx;
            cur_byte = cursor - start;
            break;
        }
        start = end + 1;
    }
    let viewport = usize::from(area.height);
    let offset = selection_offset(cur_line, lines.len(), viewport, scroll);
    let width = area.width.saturating_sub(1);
    for (idx, line) in lines.iter().enumerate().skip(offset).take(viewport) {
        let Ok(dy) = u16::try_from(idx - offset) else {
            break;
        };
        let row = Rect::new(area.x, area.y.saturating_add(dy), width, 1);
        if idx == cur_line {
            paint_cursor_line(buf, row, line, cur_byte, ctx);
        } else {
            let text = sanitize_terminal_inline(line);
            buf.set_stringn(row.x, row.y, text.as_ref(), usize::from(width), ctx.text());
        }
    }
    offset
}

// ───────────────────────────── Status line & toasts ─────────────────────────────

fn context_hints(state: &AppState) -> Option<&'static [HintItem<'static>]> {
    match &state.modal {
        Some(ModalState::QuickAdd { .. }) => Some(QUICK_ADD_HINTS),
        Some(ModalState::Prompt { .. }) => Some(PROMPT_HINTS),
        Some(ModalState::Search { .. } | ModalState::LinkInbox { .. }) => Some(LIST_MODAL_HINTS),
        Some(ModalState::WorkspacePicker { .. }) => Some(WORKSPACE_HINTS),
        Some(ModalState::ThemePicker { .. }) => Some(THEME_HINTS),
        Some(ModalState::Help { .. }) => Some(HELP_HINTS),
        Some(ModalState::CommandPalette { .. }) => Some(PALETTE_HINTS),
        Some(ModalState::Reader(_)) => Some(READER_HINTS),
        Some(ModalState::ConfirmDelete { .. }) => Some(CONFIRM_HINTS),
        None if state.detail_editing => Some(EDIT_HINTS),
        None if state.leader.is_some() => Some(LEADER_HINTS),
        None => None,
    }
}

/// Flat borderless 1-row bottom status bar on `surface_bar`: core contextual keycap pills on
/// the left (max 5 — progressive disclosure instead of an 8-key wall) and quick palette/help
/// pills on the right.
fn draw_status_line(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>, out: &mut Out) {
    if area.height < 3 || area.width < 24 {
        return;
    }
    let y = area.bottom() - 1;
    let bar = Rect::new(area.x, y, area.width, 1);
    let bar_bg = ctx.theme.bar_surface_bg();
    buf.set_style(bar, ctx.theme.surface_bar_style());

    let pad_x: u16 = if area.width >= 60 { 2 } else { 1 };

    // Right-aligned persistent pills (Inspector toggle + Command Palette).
    let mut right_cursor = bar.right().saturating_sub(pad_x);
    let mut right_items: Vec<(&str, &str, FrameButton, bool)> = Vec::new();
    if state.modal.is_none() && area.width >= INSPECTOR_HIDE_BELOW {
        right_items.push((
            "i",
            "Inspector",
            FrameButton::Inspector,
            state.inspector_enabled(),
        ));
    }
    if state.modal.is_none() {
        right_items.push(("Ctrl+K", "Palette", FrameButton::Palette, false));
    }
    let min_left_reserve = bar.x.saturating_add(pad_x).saturating_add(24);
    for &(key, label, btn, active) in right_items.iter().rev() {
        let w = pill_width(key, label);
        if right_cursor <= min_left_reserve.saturating_add(w + 1) {
            continue;
        }
        let sx = right_cursor.saturating_sub(w);
        let mut pen = Pen::new(buf, Rect::new(sx, y, w, 1));
        let rect = put_pill(&mut pen, key, label, active, ctx);
        out.hits.push(rect, HitTarget::FrameButton(btn));
        right_cursor = sx.saturating_sub(1);
    }

    let mut pen = Pen::new(
        buf,
        Rect::new(
            bar.x.saturating_add(pad_x),
            y,
            right_cursor.saturating_sub(bar.x.saturating_add(pad_x + 1)),
            1,
        ),
    );
    if state.plugin_pull_in_flight {
        let spinner = ctx.icons.spinner_frame(state.spinner_frame);
        pen.put(
            &format!("{spinner} Pulling…"),
            ctx.on_surface(ctx.brand(), bar_bg),
        );
        pen.space(2);
    }
    if state.detail_editing {
        pen.put(" EDITING ", ctx.theme.brand_pill(false));
        pen.space(2);
    }
    if !state.undo_stack.is_empty() {
        let undo = if ctx.ascii { "undo" } else { "↶" };
        pen.put(
            &format!("{undo} {}", state.undo_stack.len()),
            ctx.on_surface(ctx.muted(), bar_bg),
        );
        pen.space(2);
    }

    let key_style = ctx.on_surface(ctx.fs.keycap, bar_bg);
    let lbl_style = ctx.on_surface(ctx.muted(), bar_bg);

    if let Some(fixed) = context_hints(state) {
        for &(raw_key, label, action) in fixed {
            let key = if ctx.ascii && raw_key == "↑↓" {
                "j/k"
            } else {
                raw_key
            };
            let need = UnicodeWidthStr::width(key) + UnicodeWidthStr::width(label) + 4;
            if pen.room() < need {
                break;
            }
            let start = pen.x;
            pen.put(key, key_style);
            pen.space(1);
            pen.put(label, lbl_style);
            if let Some(id) = action {
                out.hits.push(
                    Rect::new(start, y, pen.x.saturating_sub(start), 1),
                    HitTarget::Hint(id),
                );
            }
            pen.space(2);
        }
    } else {
        // Progressive disclosure: show the 5 highest-priority contextual actions cleanly.
        let items = hint_actions(state.scope(), ctx.ascii);
        for (key, raw_label, id) in items.into_iter().take(5) {
            let label = ctx.chrome(raw_label);
            let need =
                UnicodeWidthStr::width(key.as_str()) + UnicodeWidthStr::width(label.as_str()) + 4;
            if pen.room() < need {
                break;
            }
            let start = pen.x;
            pen.put(&key, key_style);
            pen.space(1);
            pen.put(&label, lbl_style);
            out.hits.push(
                Rect::new(start, y, pen.x.saturating_sub(start), 1),
                HitTarget::Hint(id),
            );
            pen.space(2);
        }
    }
}

fn draw_toast(buf: &mut Buffer, area: Rect, state: &AppState, ctx: &Ctx<'_>) {
    let Some(toast) = state.toasts.current() else {
        return;
    };
    if area.height < 6 || area.width < 24 {
        return;
    }
    let tokens = ctx.theme.tokens();
    let (icon, style) = match toast.level {
        ToastLevel::Info => (ctx.icons.info, tokens.info_style()),
        ToastLevel::Success => (ctx.icons.success, tokens.success_style()),
        ToastLevel::Warning => (ctx.icons.warning, tokens.warning_style()),
        ToastLevel::Error => (ctx.icons.error, tokens.error_style()),
    };
    let message = sanitize_terminal_inline(&toast.message);
    let max_w = usize::from(area.width.saturating_sub(6)).min(96);
    let text = ctx.truncate(&format!(" {icon} {message} "), max_w);
    let w = u16::try_from(UnicodeWidthStr::width(text.as_str())).unwrap_or(0);
    let rect = Rect::new(
        area.right().saturating_sub(w.saturating_add(2)),
        area.bottom().saturating_sub(2),
        w,
        1,
    );
    clear_box_area(buf, rect);
    buf.set_style(rect, tokens.elevated_style());
    buf.set_stringn(
        rect.x,
        rect.y,
        &text,
        usize::from(w),
        style.add_modifier(Modifier::BOLD),
    );
}

// ───────────────────────────── Modals ─────────────────────────────

/// Clears a centered floating card (`draw_elevated_card` from `bitefoundry-tui-chrome`) and
/// returns `(outer, padded inner)`.
fn modal_box(
    buf: &mut Buffer,
    area: Rect,
    size: (u16, u16),
    title: &str,
    ctx: &Ctx<'_>,
) -> (Rect, Rect) {
    let rect = centered_modal_rect(area, size.0, size.1);
    if rect.width < 8 || rect.height < 4 {
        return (rect, Rect::ZERO);
    }
    let inner = draw_elevated_card(buf, rect, title, Some(ctx.brand()), &ctx.fs);
    if !ctx.fs.use_tonal_chrome() {
        let padded = Rect::new(
            inner.x.saturating_add(1),
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        );
        return (rect, padded);
    }
    let pad_x: u16 = if rect.width >= 36 { 2 } else { 1 };
    let padded = Rect::new(
        rect.x.saturating_add(pad_x),
        rect.y.saturating_add(2),
        rect.width.saturating_sub(pad_x.saturating_mul(2)),
        rect.height.saturating_sub(3),
    );
    (rect, padded)
}

fn list_rect(inner: Rect, top: u16, bottom_reserve: u16) -> Rect {
    Rect::new(
        inner.x,
        inner.y.saturating_add(top),
        inner.width,
        inner.height.saturating_sub(top + bottom_reserve),
    )
}

fn modal_height(rows: usize, chrome: u16, min: u16, max: u16) -> u16 {
    u16::try_from(rows)
        .unwrap_or(max)
        .saturating_add(chrome)
        .clamp(min, max)
}

fn draw_modal(frame: &mut Frame, area: Rect, state: &mut AppState, ctx: &Ctx<'_>) {
    let Some(modal) = state.modal.as_mut() else {
        return;
    };
    apply_backdrop_scrim(frame.buffer_mut(), area, ctx.theme.tokens());
    let hits = &mut state.hits;
    match modal {
        ModalState::ThemePicker {
            state: picker,
            layout,
            ..
        } => {
            let hovered = ctx.hover.and_then(|p| layout.row_at(p.x, p.y));
            *layout = draw_theme_picker_layout(frame, area, picker, ctx.theme.tokens(), hovered);
            state.pane_rects.modal = layout.modal_area;
        }
        ModalState::Help { scroll } => {
            let cfg = HelpModalConfig {
                title: "WorkStack · keys & mouse",
                scroll: *scroll,
                two_column: area.width >= 100,
                ascii: ctx.ascii,
            };
            let styles = &ctx.theme.styles;
            let rect = render_help_modal(frame.buffer_mut(), area, &REGISTRY, &cfg, styles);
            state.pane_rects.modal = rect;
        }
        ModalState::ConfirmDelete { spec, .. } => {
            let layout =
                render_confirm_modal_with_layout(frame.buffer_mut(), area, spec, &ctx.theme.styles);
            state.pane_rects.modal = layout.modal;
            hits.push(layout.ok_button, HitTarget::ConfirmOk);
            hits.push(layout.cancel_button, HitTarget::ConfirmCancel);
        }
        ModalState::CommandPalette { state: palette, .. } => {
            let buf = frame.buffer_mut();
            let filtered = palette.filtered_indices();
            let height = modal_height(filtered.len(), 6, 10, 22);
            let (outer, inner) = modal_box(buf, area, (78, height), &palette.title, ctx);
            state.pane_rects.modal = outer;
            paint_input(
                buf,
                row_at(inner, 0),
                &palette.query,
                palette.query.len(),
                &palette.placeholder,
                ctx,
            );
            let list = list_rect(inner, 2, 0);
            let width = usize::from(list.width.saturating_sub(2));
            if filtered.is_empty() {
                Pen::new(buf, row_at(list, 0)).put("No matching commands", ctx.muted());
            } else {
                let rows: Vec<Row> = filtered
                    .iter()
                    .enumerate()
                    .filter_map(|(vis_idx, &orig_idx)| {
                        let entry = palette.entries.get(orig_idx)?;
                        let right = if entry.shortcut.is_empty() {
                            Vec::new()
                        } else {
                            vec![Span::styled(entry.shortcut.clone(), ctx.fs.keycap)]
                        };
                        let group_w = if entry.detail.is_empty() {
                            0
                        } else {
                            entry.detail.width() + 3
                        };
                        let budget = width
                            .saturating_sub(spans_width(&right) + group_w + 2)
                            .max(8);
                        let mut left =
                            vec![Span::styled(ctx.truncate(&entry.label, budget), ctx.text())];
                        if !entry.detail.is_empty() {
                            left.push(Span::styled(ctx.sep(), ctx.subtle()));
                            left.push(Span::styled(entry.detail.clone(), ctx.subtle()));
                        }
                        Some(Row {
                            item: Some(vis_idx),
                            line: with_right(left, right, width),
                        })
                    })
                    .collect();
                let spec = ListSpec {
                    selected: Some(palette.selected.min(filtered.len().saturating_sub(1))),
                    focused: true,
                    offset: 0,
                };
                paint_rows(buf, list, &rows, spec, ctx, hits, HitTarget::ModalRow);
            }
        }
        ModalState::QuickAdd { input, cursor } => {
            let buf = frame.buffer_mut();
            let (outer, inner) = modal_box(buf, area, (78, 9), "Quick add", ctx);
            state.pane_rects.modal = outer;
            let placeholder = "Review PR !P1 @내일 #ux ~45m ^O-002";
            paint_input(buf, row_at(inner, 0), input, *cursor, placeholder, ctx);
            let parsed = parse_quick_add(input, today());
            let mut pen = Pen::new(buf, row_at(inner, 2));
            if parsed.title.trim().is_empty() {
                pen.put("Type a title — shorthand becomes chips below", ctx.subtle());
            } else {
                pen.put("→ ", ctx.muted());
                pen.put(&clean(&parsed.title), ctx.bold());
            }
            let mut pen = Pen::new(buf, row_at(inner, 3));
            for chip in parsed.preview_chips() {
                let text = format!(" {} ", clean(&chip));
                if pen.room() < UnicodeWidthStr::width(text.as_str()) + 1 {
                    break;
                }
                pen.put(&text, ctx.theme.brand_pill(false));
                pen.space(1);
            }
            let help = "!P0-!P3 priority · @today @내일 @fri @+3d @YYYY-MM-DD due · #tag · \
                        ~30m / ~1.5h estimate · ^O-001 goal";
            for (i, line) in wrap_plain_text(help, usize::from(inner.width))
                .into_iter()
                .take(2)
                .enumerate()
            {
                let Ok(n) = u16::try_from(i + 5) else {
                    break;
                };
                Pen::new(buf, row_at(inner, n)).put(&line, ctx.subtle());
            }
        }
        ModalState::Search {
            query,
            cursor,
            hits: results,
            selected,
        } => {
            let buf = frame.buffer_mut();
            let height = modal_height(results.len(), 6, 9, 24);
            let (outer, inner) = modal_box(buf, area, (90, height), "Search", ctx);
            state.pane_rects.modal = outer;
            let placeholder = "tasks, objectives, logs, inbox… (한국어 OK)";
            paint_input(buf, row_at(inner, 0), query, *cursor, placeholder, ctx);
            let list = list_rect(inner, 2, 0);
            if query.trim().is_empty() {
                let hint = "Full-text search across your workspace";
                Pen::new(buf, row_at(list, 0)).put(hint, ctx.subtle());
            } else if results.is_empty() {
                let msg = format!("No matches for “{}”", clean(query));
                Pen::new(buf, row_at(list, 0)).put(&msg, ctx.muted());
            } else {
                let rows: Vec<Row> = results
                    .iter()
                    .enumerate()
                    .map(|(i, hit)| {
                        Row::item(
                            i,
                            vec![
                                Span::styled(format!("{:<10}", clean(&hit.kind)), ctx.subtle()),
                                Span::styled(hit.id.clone(), ctx.muted()),
                                Span::raw(" "),
                                Span::styled(clean(&hit.title), ctx.text()),
                                Span::styled(
                                    format!("{}{}", ctx.sep(), clean(&hit.snippet)),
                                    ctx.muted(),
                                ),
                            ],
                        )
                    })
                    .collect();
                let spec = ListSpec {
                    selected: Some(*selected),
                    focused: true,
                    offset: 0,
                };
                paint_rows(buf, list, &rows, spec, ctx, hits, HitTarget::ModalRow);
            }
        }
        ModalState::Prompt {
            kind,
            title,
            placeholder,
            input,
            cursor,
            ..
        } => {
            let buf = frame.buffer_mut();
            let (outer, inner) = modal_box(buf, area, (78, 7), title.as_str(), ctx);
            state.pane_rects.modal = outer;
            paint_input(buf, row_at(inner, 0), input, *cursor, placeholder, ctx);
            let help = match kind {
                PromptKind::Checkin => "Enter logs the current time · or type e.g. 08:45",
                PromptKind::Worklog => "~30m adds minutes · linked to the selected task",
                PromptKind::Checkpoint => "Summary | done: a, b | next: c | blockers: d",
                PromptKind::NewSubtask => "Enter adds the step",
                PromptKind::NewObjective => "Creates an objective for the current quarter",
                PromptKind::NewKeyResult => "Title | target",
                PromptKind::SetKrExact => "Progress 0–100 (%)",
                PromptKind::ManualInbox => "Title | summary | https://link",
            };
            Pen::new(buf, row_at(inner, 2)).put(help, ctx.subtle());
        }
        ModalState::LinkInbox {
            inbox_id,
            tasks,
            selected,
        } => {
            let buf = frame.buffer_mut();
            let title = format!("Link {inbox_id} to a task");
            let height = modal_height(tasks.len(), 4, 8, 22);
            let (outer, inner) = modal_box(buf, area, (80, height), &title, ctx);
            state.pane_rects.modal = outer;
            let width = usize::from(inner.width.saturating_sub(2));
            let rows: Vec<Row> = tasks
                .iter()
                .enumerate()
                .map(|(i, task)| Row::item(i, task_spans(task, ctx, width, Vec::new())))
                .collect();
            let spec = ListSpec {
                selected: Some(*selected),
                focused: true,
                offset: 0,
            };
            paint_rows(buf, inner, &rows, spec, ctx, hits, HitTarget::ModalRow);
        }
        ModalState::WorkspacePicker {
            workspaces,
            selected,
            creating,
            new_name,
            new_cursor,
        } => {
            let buf = frame.buffer_mut();
            let height = modal_height(workspaces.len() + 1, 5, 8, 20);
            let (outer, inner) = modal_box(buf, area, (60, height), "Workspaces", ctx);
            state.pane_rects.modal = outer;
            let mut rows: Vec<Row> = workspaces
                .iter()
                .enumerate()
                .map(|(i, ws)| {
                    let active = *ws == state.workspace;
                    let dot = if active { ctx.icons.active_dot } else { " " };
                    let style = if active { ctx.brand() } else { ctx.text() };
                    Row::item(
                        i,
                        vec![
                            Span::styled(dot, ctx.brand()),
                            Span::raw(" "),
                            Span::styled(clean(ws), style),
                        ],
                    )
                })
                .collect();
            rows.push(Row::item(
                workspaces.len(),
                vec![Span::styled("+ New workspace…", ctx.muted())],
            ));
            let spec = ListSpec {
                selected: Some(*selected),
                focused: !*creating,
                offset: 0,
            };
            paint_rows(
                buf,
                list_rect(inner, 0, 2),
                &rows,
                spec,
                ctx,
                hits,
                HitTarget::ModalRow,
            );
            let last = row_at(inner, inner.height.saturating_sub(1));
            if *creating {
                paint_input(buf, last, new_name, *new_cursor, "new workspace name", ctx);
            } else {
                Pen::new(buf, last).put("Each workspace is its own SQLite file", ctx.subtle());
            }
        }
        ModalState::Reader(reader) => {
            let spinner = state.spinner_frame;
            let buf = frame.buffer_mut();
            let (rect, scrollbar) = draw_reader_modal(buf, area, reader, spinner, ctx, hits);
            state.pane_rects.modal = rect;
            state.pane_rects.reader_scrollbar = scrollbar;
        }
    }
}

fn draw_reader_modal(
    buf: &mut Buffer,
    area: Rect,
    reader: &mut ReaderState,
    spinner_frame: usize,
    ctx: &Ctx<'_>,
    hits: &mut HitMap<HitTarget>,
) -> (Rect, Option<ScrollbarGeom>) {
    let w = (area.width.saturating_mul(88) / 100)
        .clamp(50, 114)
        .min(area.width.saturating_sub(2));
    let h = (area.height.saturating_mul(86) / 100)
        .clamp(12, 42)
        .min(area.height.saturating_sub(2));
    let box_title = format!("Reader{}{}", ctx.sep(), reader.item_id);
    let (outer, inner) = modal_box(buf, area, (w, h), &box_title, ctx);
    if inner.width < 10 || inner.height < 6 {
        return (outer, None);
    }

    let width = usize::from(inner.width);
    let bottom = inner.bottom();
    let mut y = inner.y;

    let title = sanitize_terminal_inline(&reader.title);
    for line in wrap_plain_text(&title, width).into_iter().take(2) {
        if y < bottom.saturating_sub(2) {
            buf.set_stringn(inner.x, y, &line, width, ctx.bold());
            y += 1;
        }
    }
    if y < bottom.saturating_sub(2) {
        let meta = ctx.truncate(&sanitize_terminal_inline(&reader.meta), width);
        buf.set_stringn(inner.x, y, &meta, width, ctx.muted());
        y += 1;
    }
    if reader.loading && y < bottom.saturating_sub(2) {
        let spin = ctx.icons.spinner_frame(spinner_frame);
        let msg = ctx.truncate(&format!("{spin} Loading full page…"), width);
        buf.set_stringn(inner.x, y, &msg, width, ctx.brand());
        y += 1;
    } else if let Some(note) = reader.note.as_deref() {
        if y < bottom.saturating_sub(2) {
            let msg = ctx.truncate(&sanitize_terminal_inline(note), width);
            buf.set_stringn(inner.x, y, &msg, width, ctx.subtle());
            y += 1;
        }
    }
    if y < bottom.saturating_sub(2) {
        let rule = if ctx.ascii { "-" } else { "─" }.repeat(width);
        buf.set_stringn(inner.x, y, &rule, width, ctx.fs.rule);
        y += 1;
    }

    // Reserve bottom row for clickable reader action buttons.
    let footer_y = bottom.saturating_sub(1);
    let body_h = footer_y.saturating_sub(y);
    let mut scrollbar = None;
    if body_h > 0 {
        let body_rect = Rect::new(inner.x, y, inner.width, body_h);
        let md_width = body_rect.width.saturating_sub(2);
        // Markdown is parsed once per (width, theme, body); hover and spinner frames reuse it.
        let key = (
            md_width,
            ctx.theme.theme_id.clone(),
            body_hash(&reader.body),
        );
        if reader.rendered.key.as_ref() != Some(&key) {
            let html = ctx.theme.to_html_theme();
            let clean_body = sanitize_terminal_text(&reader.body);
            reader.rendered = ReaderLines {
                key: Some(key),
                lines: render_markdown(&clean_body, md_width, &html, false),
            };
        }
        let lines = &reader.rendered.lines;
        let (offset, geom) = paint_lines(buf, body_rect, lines, reader.scroll, ctx);
        reader.scroll = offset;
        scrollbar = geom;
    }

    // Footer: `[y Copy] [Esc Close]` are right-reserved so they never fall off a narrow
    // terminal; the other buttons fill what is left.
    let fixed: &[(&str, &str, ActionId)] = if inner.width >= 24 {
        &[
            ("y", "Copy", ActionId::YankContext),
            ("Esc", "Close", ActionId::Back),
        ]
    } else {
        &[("Esc", "Close", ActionId::Back)]
    };
    let fixed_w: u16 = fixed
        .iter()
        .map(|(key, label, _)| button_width(key, label) + 1)
        .sum();
    let fixed_x = inner.right().saturating_sub(fixed_w.saturating_sub(1));
    let mut pen = Pen::new(
        buf,
        Rect::new(inner.x, footer_y, fixed_x.saturating_sub(inner.x), 1),
    );
    let mut buttons: Vec<(&str, &str, ActionId)> = Vec::new();
    match reader.target {
        ReaderTarget::Inbox(_) => {
            buttons.push(("c", "Task", ActionId::InboxConvert));
            buttons.push(("x", "Dismiss", ActionId::InboxDismiss));
        }
        ReaderTarget::Task(_) => {
            buttons.push(("e", "Edit", ActionId::EditDetail));
        }
    }
    if reader.plugin_id.is_some() {
        buttons.push(("o", "Open App", ActionId::OpenInApp));
    }
    if reader.source_url.is_some() {
        buttons.push(("O", "Browser", ActionId::OpenUrl));
    }

    for (key, label, action) in buttons {
        if pen.room() < usize::from(button_width(key, label)) + 1 {
            continue;
        }
        let rect = put_button(&mut pen, key, label, ctx);
        hits.push(rect, HitTarget::ReaderAction(action));
        pen.space(1);
    }
    let mut pen = Pen::new(buf, Rect::new(fixed_x, footer_y, fixed_w, 1));
    for (key, label, action) in fixed {
        let rect = put_button(&mut pen, key, label, ctx);
        hits.push(rect, HitTarget::ReaderAction(*action));
        pen.space(1);
    }

    (outer, scrollbar)
}

/// Cells a `[key label]` button occupies.
fn button_width(key: &str, label: &str) -> u16 {
    let w = UnicodeWidthStr::width(key) + UnicodeWidthStr::width(label) + 3;
    u16::try_from(w).unwrap_or(u16::MAX)
}

fn body_hash(body: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

/// Inspector Markdown parsed once per `(width, theme, body)`, like the Reader; a fresh parse
/// reaches `AppState` through `out`.
fn inspector_markdown<'a>(
    state: &'a AppState,
    out: &'a mut Out,
    body: &str,
    md_width: u16,
    ctx: &Ctx<'_>,
) -> &'a [Line<'static>] {
    let key = (md_width, ctx.theme.theme_id.clone(), body_hash(body));
    if state.inspector_md.key.as_ref() == Some(&key) {
        return &state.inspector_md.lines;
    }
    let html = ctx.theme.to_html_theme();
    let lines = render_markdown(&sanitize_terminal_text(body), md_width, &html, false);
    let rendered = out.inspector_md.insert(ReaderLines {
        key: Some(key),
        lines,
    });
    &rendered.lines
}
