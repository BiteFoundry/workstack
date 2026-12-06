//! Keyboard, mouse and paste routing.
//!
//! Frequent actions run in a single keypress or click with no confirmation (each pushes an
//! undo entry inside [`AppState`]); the only confirmation is the hard-delete modal, which
//! accepts `Shift+Y` exclusively. Input is never refused: pasted text and IME keys are
//! normalised and routed to the focused field, or open Quick Add.

use std::time::Instant;

use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_theme::{detect_terminal_tier, ThemePickerOutcome, ThemePickerState};
use bitefoundry_tui_chrome::{
    is_actionable_key, normalize_ime_key, printable_text_char, truncate_width, ConfirmOutcome,
    LeaderState, PaletteOutcome, WHICH_KEY_TIMEOUT,
};
use bitefoundry_tui_mouse::{
    divider_hit_rect, extract_selection_text, ClickKind, DragDropOutcome, DragStep, DropFeedback,
    DropPosition, ScrollbarGeom,
};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::sanitize_workspace_name;
use crate::models::TaskStatus;
use crate::ui::actions::{ActionId, REGISTRY};
use crate::ui::state::{
    ActiveView, AppState, FrameButton, HitTarget, InspectorTab, ModalState, ObjTreeRow, PaneFocus,
    PromptKind, ReaderState, ReaderTarget, DIVIDER_INSPECTOR, DIVIDER_SIDEBAR, INSPECTOR_MIN_WIDTH,
    SCROLL_BOARD, SCROLL_INSPECTOR, SCROLL_MAIN, SCROLL_READER, SIDEBAR_MIN_WIDTH,
};
use crate::ui::theme::Theme;

/// Columns the main pane keeps when the Inspector divider is dragged wide.
const MAIN_KEEP_WIDTH: u16 = 32;
/// Wheel step for free-scrolling panes (Review, Inspector details/log, Help).
const WHEEL_LINES: isize = 3;

// ───────────────────────────── Keyboard ─────────────────────────────

/// Routes one key event: modal → inline editor → leader chord → keymap.
pub fn handle_key(state: &mut AppState, key: KeyEvent) {
    if !is_actionable_key(key) {
        return;
    }
    // Text fields get the raw key so Korean/IME text is typed verbatim; the confirm modal
    // and theme picker normalise 2-beolsik navigation keys themselves.
    if state.modal.is_some() {
        handle_modal_key(state, key);
        return;
    }
    if state.detail_editing {
        handle_editor_key(state, key);
        return;
    }
    // Shortcuts work with a Korean layout active (ㅇ → d, ㅕ → u, …).
    let key = normalize_ime_key(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Ctrl+C / y copy a committed drag-selection; otherwise Ctrl+C quits.
    if matches!(key.code, KeyCode::Char('c' | 'C')) && ctrl {
        if !copy_selection(state) {
            state.should_quit = true;
        }
        return;
    }
    if key.code == KeyCode::Char('y') && state.selection.has_selection() && copy_selection(state) {
        return;
    }

    if let Some(leader) = state.leader.take() {
        if !leader.is_expired(Instant::now(), WHICH_KEY_TIMEOUT) {
            if let KeyCode::Char(chord) = key.code {
                match REGISTRY.resolve_leader_chord(leader.leader, chord, state.scope()) {
                    Some(action) => dispatch(state, action),
                    None => state
                        .toasts
                        .info(format!("No {}{chord} shortcut", leader.leader)),
                }
            }
            return;
        }
    }

    if let KeyCode::Char(ch) = key.code {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if plain && REGISTRY.is_leader(ch, state.scope()) {
            state.leader = Some(LeaderState::new(ch, Instant::now()));
            return;
        }
    }
    if let Some(action) = map_key(state, key) {
        dispatch(state, action);
    }
}

/// Resolves a key to an action for the current view and pane (context-sensitive keys such
/// as `x`, `l`, `k`, `e`, `n` and `Space` change meaning per view).
fn map_key(state: &AppState, key: KeyEvent) -> Option<ActionId> {
    let mods = key.modifiers;
    if mods.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('z' | 'Z') => Some(ActionId::Undo),
            KeyCode::Char('k' | 'K') => Some(ActionId::CommandPalette),
            KeyCode::Char('f' | 'F') => Some(ActionId::Search),
            KeyCode::Char('d' | 'D') => Some(ActionId::PageDown),
            KeyCode::Char('u' | 'U') => Some(ActionId::PageUp),
            _ => None,
        };
    }
    if mods.contains(KeyModifiers::ALT) {
        return None;
    }
    let inspector = state.pane_focus == PaneFocus::Inspector;
    let view = state.active_view;
    match key.code {
        KeyCode::Tab => Some(ActionId::CyclePane),
        KeyCode::BackTab => Some(ActionId::CyclePaneBack),
        KeyCode::Esc => Some(ActionId::Back),
        KeyCode::Enter => Some(ActionId::Open),
        KeyCode::Down => Some(ActionId::MoveDown),
        KeyCode::Up => Some(ActionId::MoveUp),
        KeyCode::PageDown => Some(ActionId::PageDown),
        KeyCode::PageUp => Some(ActionId::PageUp),
        KeyCode::Delete => Some(ActionId::Delete),
        KeyCode::Left => horizontal(view, inspector, false),
        KeyCode::Right => horizontal(view, inspector, true),
        KeyCode::Char(ch) => map_char(state, ch),
        _ => None,
    }
}

const fn horizontal(view: ActiveView, inspector: bool, forward: bool) -> Option<ActionId> {
    match (inspector, view, forward) {
        (true, _, false) => Some(ActionId::InspectorTabPrev),
        (true, _, true) => Some(ActionId::InspectorTabNext),
        (false, ActiveView::Board, false) => Some(ActionId::BoardColLeft),
        (false, ActiveView::Board, true) => Some(ActionId::BoardColRight),
        (false, ActiveView::Review, false) => Some(ActionId::PrevDay),
        (false, ActiveView::Review, true) => Some(ActionId::NextDay),
        _ => None,
    }
}

fn map_char(state: &AppState, ch: char) -> Option<ActionId> {
    let view = state.active_view;
    let inspector = state.pane_focus == PaneFocus::Inspector;
    let main = !inspector;
    let okrs = view == ActiveView::Objectives && main;
    let row = if okrs { state.selected_obj_row() } else { None };
    let on_kr = matches!(row, Some(ObjTreeRow::KeyResult { .. }));
    let on_goal = on_kr || matches!(row, Some(ObjTreeRow::Objective { .. }));
    let action = match ch {
        'q' => ActionId::Quit,
        '?' => ActionId::Help,
        'T' => ActionId::ThemePicker,
        '/' => ActionId::Search,
        'a' => ActionId::QuickAdd,
        'u' => ActionId::Undo,
        'W' => ActionId::Workspaces,
        'i' => ActionId::ToggleInspector,
        'z' => ActionId::ToggleZoom,
        '1' => ActionId::ViewFocus,
        '2' => ActionId::ViewBoard,
        '3' => ActionId::ViewInbox,
        '4' => ActionId::ViewReview,
        '5' => ActionId::ViewObjectives,
        '6'..='9' => ActionId::LaunchApp(u8::try_from(u32::from(ch) - u32::from('6')).ok()?),
        'R' => ActionId::PullApps,
        'I' => ActionId::InboxCapture,
        'C' => ActionId::Checkin,
        'w' => ActionId::Worklog,
        'K' => ActionId::Checkpoint,
        'j' => ActionId::MoveDown,
        'k' => ActionId::MoveUp,
        's' => ActionId::Start,
        'd' => ActionId::Done,
        'x' if view == ActiveView::Inbox && main => ActionId::InboxDismiss,
        'x' => ActionId::Drop,
        'o' if view == ActiveView::Inbox && main => ActionId::OpenInApp,
        'o' => ActionId::Reopen,
        'O' => ActionId::OpenUrl,
        'p' => ActionId::CyclePriority,
        'e' if on_kr => ActionId::KrSetExact,
        'e' => ActionId::EditDetail,
        'D' => ActionId::Delete,
        'n' if on_goal => ActionId::NewKeyResult,
        'n' => ActionId::AddStep,
        'N' => ActionId::NewObjective,
        ' ' if okrs => ActionId::ToggleFold,
        ' ' if inspector => ActionId::ToggleStep,
        ']' => ActionId::InspectorTabNext,
        '[' => ActionId::InspectorTabPrev,
        'c' if view == ActiveView::Inbox => ActionId::InboxConvert,
        'f' if view == ActiveView::Inbox => ActionId::InboxFilter,
        'r' if view == ActiveView::Review => ActionId::CopyReport,
        'h' => return horizontal(view, inspector, false),
        'l' if view == ActiveView::Inbox && main => ActionId::InboxLink,
        'l' => return horizontal(view, inspector, true),
        'H' | '<' if view == ActiveView::Board => ActionId::BoardMoveLeft,
        'L' | '>' if view == ActiveView::Board => ActionId::BoardMoveRight,
        '<' if view == ActiveView::Review => ActionId::PrevDay,
        '>' if view == ActiveView::Review => ActionId::NextDay,
        '+' | '=' if view == ActiveView::Objectives => ActionId::KrIncrease,
        '-' | '_' if view == ActiveView::Objectives => ActionId::KrDecrease,
        _ => return None,
    };
    Some(action)
}

/// Executes an action (shared by keys, leader chords and clickable hints).
pub fn dispatch(state: &mut AppState, action: ActionId) {
    match action {
        ActionId::Quit => state.should_quit = true,
        ActionId::Help => state.modal = Some(ModalState::Help { scroll: 0 }),
        ActionId::CommandPalette => state.open_command_palette(),
        ActionId::ThemePicker => state.open_theme_picker(),
        ActionId::Search => state.open_search(),
        ActionId::QuickAdd => state.open_quick_add(""),
        ActionId::Undo => state.undo(),
        ActionId::Workspaces => state.open_workspace_picker(),
        ActionId::CyclePane => state.cycle_pane(true),
        ActionId::CyclePaneBack => state.cycle_pane(false),
        ActionId::ToggleInspector => state.toggle_inspector(),
        ActionId::ToggleZoom => state.zoomed = !state.zoomed,
        ActionId::Back => back(state),
        ActionId::ViewFocus | ActionId::GoFocus => state.set_view(ActiveView::Focus),
        ActionId::ViewBoard | ActionId::GoBoard => state.set_view(ActiveView::Board),
        ActionId::ViewInbox | ActionId::GoInbox => state.set_view(ActiveView::Inbox),
        ActionId::ViewReview | ActionId::GoReview => state.set_view(ActiveView::Review),
        ActionId::ViewObjectives | ActionId::GoObjectives => {
            state.set_view(ActiveView::Objectives);
        }
        ActionId::LaunchApp(slot) => state.launch_plugin(usize::from(slot)),
        ActionId::PullApps => state.request_pull(None),
        ActionId::MoveDown => state.move_selection(1),
        ActionId::MoveUp => state.move_selection(-1),
        ActionId::PageDown => state.move_selection(page_step(state)),
        ActionId::PageUp => state.move_selection(-page_step(state)),
        ActionId::Open => open_selected(state),
        ActionId::OpenInApp => open_selected_in_app(state),
        ActionId::OpenUrl => {
            let _ = state.open_selected_url();
        }
        ActionId::Start => state.set_selected_task_status(TaskStatus::Started),
        ActionId::Done => state.set_selected_task_status(TaskStatus::Done),
        ActionId::Drop => state.set_selected_task_status(TaskStatus::Dropped),
        ActionId::Reopen => state.set_selected_task_status(TaskStatus::Open),
        ActionId::CyclePriority => state.cycle_selected_priority(),
        // The `e Edit` hint on a key-result row means "set progress", exactly like the key.
        ActionId::EditDetail
            if state.active_view == ActiveView::Objectives
                && state.pane_focus != PaneFocus::Inspector
                && matches!(state.selected_obj_row(), Some(ObjTreeRow::KeyResult { .. })) =>
        {
            state.open_prompt(PromptKind::SetKrExact);
        }
        ActionId::EditDetail => state.begin_detail_edit(),
        ActionId::Delete => state.request_delete(),
        ActionId::AddStep => state.open_prompt(PromptKind::NewSubtask),
        ActionId::ToggleStep => {
            state.inspector_tab = InspectorTab::Steps;
            state.toggle_selected_subtask();
        }
        ActionId::InspectorTabNext => set_inspector_tab(state, state.inspector_tab.next()),
        ActionId::InspectorTabPrev => set_inspector_tab(state, state.inspector_tab.prev()),
        ActionId::BoardColLeft => state.board_col_step(-1),
        ActionId::BoardColRight => state.board_col_step(1),
        ActionId::BoardMoveLeft => state.move_board_card(false),
        ActionId::BoardMoveRight => state.move_board_card(true),
        ActionId::InboxConvert => state.convert_selected_inbox(),
        ActionId::InboxLink => state.open_link_modal(),
        ActionId::InboxDismiss => state.dismiss_selected_inbox(),
        ActionId::InboxCapture => state.open_prompt(PromptKind::ManualInbox),
        ActionId::InboxFilter => state.cycle_inbox_filter(),
        ActionId::PrevDay => state.shift_review_day(-1),
        ActionId::NextDay => state.shift_review_day(1),
        ActionId::Checkin => state.open_prompt(PromptKind::Checkin),
        ActionId::Worklog => state.open_prompt(PromptKind::Worklog),
        ActionId::Checkpoint => state.open_prompt(PromptKind::Checkpoint),
        ActionId::CopyReport
        | ActionId::YankId
        | ActionId::YankTitle
        | ActionId::YankContext
        | ActionId::YankReport => state.yank(action),
        ActionId::KrIncrease => state.adjust_selected_kr(5),
        ActionId::KrDecrease => state.adjust_selected_kr(-5),
        ActionId::KrSetExact => state.open_prompt(PromptKind::SetKrExact),
        ActionId::NewObjective => state.open_prompt(PromptKind::NewObjective),
        ActionId::NewKeyResult => state.open_prompt(PromptKind::NewKeyResult),
        ActionId::ToggleFold => state.toggle_fold(),
    }
}

fn set_inspector_tab(state: &mut AppState, tab: InspectorTab) {
    state.inspector_tab = tab;
    state.inspector_scroll = 0;
}

fn page_step(state: &AppState) -> isize {
    let rows = state.pane_rects.main_list.height / 2;
    isize::try_from(rows).unwrap_or(8).max(1)
}

/// `Esc`: peel back one layer (selection → drag → zoom → pane focus → inbox filter).
fn back(state: &mut AppState) {
    if state.selection.pane().is_some() {
        state.selection.clear();
    } else if state.dnd.cancel() {
        // Drag cancelled.
    } else if state.zoomed {
        state.zoomed = false;
    } else if state.pane_focus != PaneFocus::Main {
        state.pane_focus = PaneFocus::Main;
    } else if state.active_view == ActiveView::Inbox && state.inbox_filter.is_some() {
        state.set_inbox_filter(None);
    }
}

/// `Enter`: open the selected item/page inside WorkStack's in-app Reader (never auto-leaves `ws`).
fn open_selected(state: &mut AppState) {
    if state.pane_focus == PaneFocus::Sidebar {
        state.pane_focus = PaneFocus::Main;
        return;
    }
    let inspector = state.pane_focus == PaneFocus::Inspector;
    match state.active_view {
        ActiveView::Inbox if !(inspector && state.selected_task_detail.is_some()) => {
            match state.selected_inbox().cloned() {
                Some(item) => state.open_inbox_reader(&item),
                None => state.toasts.info("Inbox zero — nothing to read"),
            }
            return;
        }
        ActiveView::Objectives if !inspector => match state.selected_obj_row() {
            Some(ObjTreeRow::Objective { .. } | ObjTreeRow::UnalignedHeader) => {
                state.toggle_fold();
                return;
            }
            Some(ObjTreeRow::KeyResult { .. }) => {
                state.open_prompt(PromptKind::SetKrExact);
                return;
            }
            Some(ObjTreeRow::Task { .. }) | None => {}
        },
        _ => {}
    }
    let Some(task) = state.selected_task() else {
        state.toasts.info("Select something to read");
        return;
    };
    state.open_task_reader(&task);
}

/// Explicit `o` / `[App]`: hand off to the native BiteFoundry app TUI (or URL if none).
fn open_selected_in_app(state: &mut AppState) {
    let inspector = state.pane_focus == PaneFocus::Inspector;
    if state.active_view == ActiveView::Inbox
        && !(inspector && state.selected_task_detail.is_some())
    {
        match state.selected_inbox().cloned() {
            Some(item) => {
                let _ = state.open_inbox_item(&item);
            }
            None => state.toasts.info("Inbox zero — nothing to open"),
        }
        return;
    }
    match state.selected_task() {
        Some(task) => {
            let _ = state.open_task_source(&task);
        }
        None => state.toasts.info("Select something to open"),
    }
}

fn copy_selection(state: &mut AppState) -> bool {
    let Some((pane, anchor, cursor)) = state.selection.active_range() else {
        return false;
    };
    let text = state
        .last_buffer
        .as_ref()
        .map(|buf| extract_selection_text(buf, pane, anchor, cursor))
        .unwrap_or_default();
    state.selection.clear();
    if text.trim().is_empty() {
        return false;
    }
    let label = format!("{} chars", text.chars().count());
    state.copy_to_clipboard(&text, &label);
    true
}

// ───────────────────────────── Text editing ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEdit {
    Changed,
    Unchanged,
    Submit,
    Cancel,
    Up,
    Down,
}

fn clamp_cursor(text: &str, cursor: usize) -> usize {
    let mut at = cursor.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn prev_boundary(text: &str, at: usize) -> usize {
    text.get(..at)
        .and_then(|head| head.char_indices().next_back())
        .map_or(0, |(idx, _)| idx)
}

fn next_boundary(text: &str, at: usize) -> usize {
    text.get(at..)
        .and_then(|tail| tail.chars().next())
        .map_or(at, |ch| at + ch.len_utf8())
}

fn insert_text(text: &mut String, cursor: &mut usize, insert: &str) {
    let at = clamp_cursor(text, *cursor);
    text.insert_str(at, insert);
    *cursor = at + insert.len();
}

/// Single-line field editing (cursor is a byte offset on a `char` boundary).
fn edit_line(input: &mut String, cursor: &mut usize, key: KeyEvent) -> LineEdit {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let mut at = clamp_cursor(input, *cursor);
    let outcome = match key.code {
        KeyCode::Esc => LineEdit::Cancel,
        KeyCode::Char('c' | 'C') if ctrl => LineEdit::Cancel,
        KeyCode::Enter => LineEdit::Submit,
        KeyCode::Up | KeyCode::BackTab => LineEdit::Up,
        KeyCode::Down | KeyCode::Tab => LineEdit::Down,
        KeyCode::Char('p' | 'P') if ctrl => LineEdit::Up,
        KeyCode::Char('n' | 'N') if ctrl => LineEdit::Down,
        KeyCode::Left => {
            at = prev_boundary(input, at);
            LineEdit::Unchanged
        }
        KeyCode::Right => {
            at = next_boundary(input, at);
            LineEdit::Unchanged
        }
        KeyCode::Home => {
            at = 0;
            LineEdit::Unchanged
        }
        KeyCode::Char('a' | 'A') if ctrl => {
            at = 0;
            LineEdit::Unchanged
        }
        KeyCode::End => {
            at = input.len();
            LineEdit::Unchanged
        }
        KeyCode::Char('e' | 'E') if ctrl => {
            at = input.len();
            LineEdit::Unchanged
        }
        KeyCode::Backspace if at > 0 => {
            let start = prev_boundary(input, at);
            input.replace_range(start..at, "");
            at = start;
            LineEdit::Changed
        }
        KeyCode::Delete if at < input.len() => {
            let end = next_boundary(input, at);
            input.replace_range(at..end, "");
            LineEdit::Changed
        }
        KeyCode::Char('u' | 'U') if ctrl && at > 0 => {
            input.replace_range(..at, "");
            at = 0;
            LineEdit::Changed
        }
        KeyCode::Char('w' | 'W') if ctrl && at > 0 => {
            let head = input.get(..at).unwrap_or_default();
            let trimmed = head.trim_end();
            let start = trimmed
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(idx, c)| idx + c.len_utf8());
            input.replace_range(start..at, "");
            at = start;
            LineEdit::Changed
        }
        _ => match printable_text_char(key) {
            Some(ch) => {
                input.insert(at, ch);
                at += ch.len_utf8();
                LineEdit::Changed
            }
            None => LineEdit::Unchanged,
        },
    };
    *cursor = at;
    outcome
}

/// Inline Markdown editor for task details. `Esc` / `Ctrl+S` / `Ctrl+C` save. After one of
/// them failed to save, `Ctrl+S` retries and the next `Esc` / `Ctrl+C` discards the draft.
fn handle_editor_key(state: &mut AppState, key: KeyEvent) {
    // Save chords also work with a Korean layout active (Ctrl+ㄴ → Ctrl+S); text stays raw.
    let chord = normalize_ime_key(key);
    let ctrl = chord.modifiers.contains(KeyModifiers::CONTROL);
    let leave =
        chord.code == KeyCode::Esc || (ctrl && matches!(chord.code, KeyCode::Char('c' | 'C')));
    if leave && state.detail_save_failed {
        state.end_detail_edit();
        state.toasts.info("Discarded unsaved detail draft");
        state.sync_inspector();
        return;
    }
    if leave || (ctrl && matches!(chord.code, KeyCode::Char('s' | 'S'))) {
        state.commit_detail_edit();
        // Only a failed save the user asked for arms the discard; background saves never do.
        state.detail_save_failed = state.detail_editing;
        return;
    }
    let draft = &mut state.detail_draft;
    let before = draft.len();
    let mut at = clamp_cursor(draft, state.detail_cursor);
    let line_start = draft
        .get(..at)
        .and_then(|head| head.rfind('\n'))
        .map_or(0, |idx| idx + 1);
    let line_end = draft
        .get(at..)
        .and_then(|tail| tail.find('\n'))
        .map_or(draft.len(), |idx| at + idx);
    // Display column, so Up/Down stay visually aligned across Hangul (2-cell) and ASCII lines.
    let column = draft.get(line_start..at).map_or(0, UnicodeWidthStr::width);
    match key.code {
        KeyCode::Enter => insert_text(draft, &mut at, "\n"),
        KeyCode::Tab => insert_text(draft, &mut at, "  "),
        KeyCode::Backspace if at > 0 => {
            let start = prev_boundary(draft, at);
            draft.replace_range(start..at, "");
            at = start;
        }
        KeyCode::Delete if at < draft.len() => {
            let end = next_boundary(draft, at);
            draft.replace_range(at..end, "");
        }
        KeyCode::Left => at = prev_boundary(draft, at),
        KeyCode::Right => at = next_boundary(draft, at),
        KeyCode::Home => at = line_start,
        KeyCode::End => at = line_end,
        KeyCode::Up => {
            at = if line_start == 0 {
                0
            } else {
                let prev_end = line_start - 1;
                let prev_start = draft
                    .get(..prev_end)
                    .and_then(|head| head.rfind('\n'))
                    .map_or(0, |idx| idx + 1);
                advance_cols(draft, prev_start, prev_end, column)
            };
        }
        KeyCode::Down => {
            at = if line_end >= draft.len() {
                draft.len()
            } else {
                let next_start = line_end + 1;
                let next_end = draft
                    .get(next_start..)
                    .and_then(|tail| tail.find('\n'))
                    .map_or(draft.len(), |idx| next_start + idx);
                advance_cols(draft, next_start, next_end, column)
            };
        }
        _ => {
            if let Some(ch) = printable_text_char(key) {
                draft.insert(at, ch);
                at += ch.len_utf8();
            }
        }
    }
    if draft.len() != before {
        state.detail_save_failed = false;
    }
    state.detail_cursor = at;
}

/// Byte offset of display column `cols` within `text[start..end]` (clamped to `end`; a wide
/// character straddling the column is not split).
fn advance_cols(text: &str, start: usize, end: usize, cols: usize) -> usize {
    let Some(line) = text.get(start..end) else {
        return end;
    };
    let mut used = 0;
    for (idx, ch) in line.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > cols {
            return start + idx;
        }
        used += w;
    }
    end
}

// ───────────────────────────── Modals ─────────────────────────────

fn handle_modal_key(state: &mut AppState, key: KeyEvent) {
    let Some(mut modal) = state.modal.take() else {
        return;
    };
    let keep = modal_key(state, &mut modal, key);
    if keep && state.modal.is_none() {
        state.modal = Some(modal);
    }
}

/// Handles a key inside `modal`; returns `true` when the modal stays open.
fn modal_key(state: &mut AppState, modal: &mut ModalState, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match modal {
        ModalState::QuickAdd { input, cursor } => match edit_line(input, cursor, key) {
            LineEdit::Submit => !state.create_quick_task(input),
            LineEdit::Cancel => false,
            LineEdit::Changed | LineEdit::Unchanged | LineEdit::Up | LineEdit::Down => true,
        },
        ModalState::Search {
            query,
            cursor,
            hits,
            selected,
        } => match edit_line(query, cursor, key) {
            LineEdit::Changed => {
                *hits = state.search_hits(query);
                *selected = 0;
                true
            }
            LineEdit::Up => {
                *selected = selected.saturating_sub(1);
                true
            }
            LineEdit::Down => {
                *selected = (*selected + 1).min(hits.len().saturating_sub(1));
                true
            }
            LineEdit::Submit => match hits.get(*selected).cloned() {
                Some(hit) => {
                    state.jump_to_hit(&hit);
                    false
                }
                None => true,
            },
            LineEdit::Cancel => false,
            LineEdit::Unchanged => true,
        },
        ModalState::Prompt {
            kind,
            input,
            cursor,
            target,
            ..
        } => match edit_line(input, cursor, key) {
            LineEdit::Submit => !state.submit_prompt(*kind, input, target.as_deref()),
            LineEdit::Cancel => false,
            LineEdit::Changed | LineEdit::Unchanged | LineEdit::Up | LineEdit::Down => true,
        },
        ModalState::LinkInbox {
            inbox_id,
            tasks,
            selected,
        } => match normalize_ime_key(key).code {
            KeyCode::Esc | KeyCode::Char('q') => false,
            KeyCode::Char('c') if ctrl => false,
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(tasks.len().saturating_sub(1));
                true
            }
            KeyCode::Enter => {
                if let Some(task_id) = tasks.get(*selected).map(|t| t.id.clone()) {
                    state.link_inbox(inbox_id, &task_id);
                }
                false
            }
            _ => true,
        },
        ModalState::WorkspacePicker {
            workspaces,
            selected,
            creating,
            new_name,
            new_cursor,
        } => {
            if *creating {
                return match edit_line(new_name, new_cursor, key) {
                    LineEdit::Submit if new_name.trim().is_empty() => {
                        state.toasts.info("Type a workspace name first");
                        true
                    }
                    LineEdit::Submit => {
                        switch_workspace(state, new_name);
                        false
                    }
                    LineEdit::Cancel => {
                        *creating = false;
                        new_name.clear();
                        *new_cursor = 0;
                        true
                    }
                    LineEdit::Changed | LineEdit::Unchanged | LineEdit::Up | LineEdit::Down => true,
                };
            }
            match normalize_ime_key(key).code {
                KeyCode::Esc | KeyCode::Char('q') => false,
                KeyCode::Char('c') if ctrl => false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(workspaces.len());
                    true
                }
                KeyCode::Char('n' | '+') => {
                    *creating = true;
                    true
                }
                KeyCode::Enter => match workspaces.get(*selected).cloned() {
                    Some(name) => {
                        switch_workspace(state, &name);
                        false
                    }
                    None => {
                        *creating = true;
                        true
                    }
                },
                _ => true,
            }
        }
        ModalState::ThemePicker {
            state: picker,
            original,
            ..
        } => match picker.handle_key(key) {
            ThemePickerOutcome::PreviewChanged(id) => {
                preview_theme(state, picker, &id);
                true
            }
            ThemePickerOutcome::Confirmed(id) => {
                preview_theme(state, picker, &id);
                state.persist_theme(&id);
                false
            }
            ThemePickerOutcome::Cancelled { .. } => {
                state.theme = (**original).clone();
                false
            }
            ThemePickerOutcome::None | ThemePickerOutcome::FilterChanged => true,
        },
        ModalState::Help { scroll } => {
            match normalize_ime_key(key).code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?') => return false,
                KeyCode::Char('c') if ctrl => return false,
                KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => *scroll = scroll.saturating_add(10),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::Home | KeyCode::Char('g') => *scroll = 0,
                _ => {}
            }
            true
        }
        ModalState::ConfirmDelete { spec, target } => match spec.handle_key(key) {
            ConfirmOutcome::Confirmed => {
                state.perform_delete(target);
                false
            }
            ConfirmOutcome::Cancelled => {
                state.toasts.info(format!("Kept {}", target.id()));
                false
            }
            ConfirmOutcome::Ignored => true,
        },
        ModalState::CommandPalette {
            state: palette,
            actions,
        } => match palette.handle_key(key) {
            PaletteOutcome::Selected(idx) => {
                if let Some(&action) = actions.get(idx) {
                    dispatch(state, action);
                }
                false
            }
            PaletteOutcome::Handled => true,
            PaletteOutcome::Closed => false,
        },
        ModalState::Reader(reader) => {
            let key = normalize_ime_key(key);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => false,
                KeyCode::Char('c') if ctrl => false,
                KeyCode::Down | KeyCode::Char('j') => {
                    reader.scroll = reader.scroll.saturating_add(1);
                    true
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    reader.scroll = reader.scroll.saturating_sub(1);
                    true
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    reader.scroll = reader.scroll.saturating_add(10);
                    true
                }
                KeyCode::PageUp => {
                    reader.scroll = reader.scroll.saturating_sub(10);
                    true
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    reader.scroll = 0;
                    true
                }
                KeyCode::Char('o') => run_reader_action(state, reader, ActionId::OpenInApp),
                KeyCode::Char('O') => run_reader_action(state, reader, ActionId::OpenUrl),
                KeyCode::Char('c') => run_reader_action(state, reader, ActionId::InboxConvert),
                KeyCode::Char('x') => run_reader_action(state, reader, ActionId::InboxDismiss),
                KeyCode::Char('e') => run_reader_action(state, reader, ActionId::EditDetail),
                KeyCode::Char('y') => run_reader_action(state, reader, ActionId::YankContext),
                _ => true,
            }
        }
    }
}

/// Runs an explicit action from inside the in-app Reader; returns `true` if the Reader stays open.
fn run_reader_action(state: &mut AppState, reader: &ReaderState, action: ActionId) -> bool {
    match action {
        ActionId::Back => false,
        ActionId::OpenInApp => {
            let launched = match &reader.target {
                ReaderTarget::Inbox(id) => state
                    .inbox
                    .iter()
                    .find(|i| i.id == *id)
                    .cloned()
                    .is_some_and(|item| state.open_inbox_item(&item)),
                ReaderTarget::Task(id) => state
                    .find_task(id)
                    .cloned()
                    .is_some_and(|task| state.open_task_source(&task)),
            };
            !launched
        }
        ActionId::OpenUrl => {
            match reader.source_url.as_deref() {
                Some(url) => state.open_url(url),
                None => state
                    .toasts
                    .info(format!("{} has no web URL to open", reader.item_id)),
            }
            true
        }
        // `c` / `x` act on the item being read, never on whatever the list cursor points at.
        ActionId::InboxConvert | ActionId::InboxDismiss => match &reader.target {
            ReaderTarget::Inbox(id) => {
                if action == ActionId::InboxConvert {
                    state.convert_inbox_by_id(id);
                } else {
                    state.dismiss_inbox_by_id(id);
                }
                false
            }
            ReaderTarget::Task(_) => true,
        },
        ActionId::EditDetail if matches!(reader.target, ReaderTarget::Task(_)) => {
            state.pane_focus = PaneFocus::Inspector;
            state.inspector_tab = InspectorTab::Details;
            state.begin_detail_edit();
            false
        }
        ActionId::YankContext => {
            state.copy_to_clipboard(&reader.body, &format!("{} content", reader.item_id));
            true
        }
        _ => true,
    }
}

/// Live-previews a picker entry (Emerald brand overlaid, quantised for the terminal).
fn preview_theme(state: &mut AppState, picker: &ThemePickerState, id: &str) {
    if let Some(entry) = picker.entry_by_id(id) {
        let tier = detect_terminal_tier();
        state.theme = Theme::from_tokens(&entry.tokens, id).adapt_to_terminal(tier);
    }
}

fn switch_workspace(state: &mut AppState, raw: &str) {
    let name = sanitize_workspace_name(raw);
    if name == state.workspace && !state.demo {
        state.toasts.info(format!("Already in {name}"));
        return;
    }
    state.workspace_switch_to = Some(name);
}

// ───────────────────────────── Paste ─────────────────────────────

/// Bracketed paste: goes into the focused field, or opens Quick Add pre-filled.
pub fn handle_paste(state: &mut AppState, text: &str) {
    if text.is_empty() {
        return;
    }
    let one_line = single_line(text);
    let Some(mut modal) = state.modal.take() else {
        if state.detail_editing {
            state.detail_save_failed = false;
            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            insert_text(
                &mut state.detail_draft,
                &mut state.detail_cursor,
                &normalized,
            );
        } else if !one_line.is_empty() {
            state.open_quick_add(&one_line);
        }
        return;
    };
    match &mut modal {
        ModalState::QuickAdd { input, cursor } | ModalState::Prompt { input, cursor, .. } => {
            insert_text(input, cursor, &one_line);
        }
        ModalState::Search {
            query,
            cursor,
            hits,
            selected,
        } => {
            insert_text(query, cursor, &one_line);
            *hits = state.search_hits(query);
            *selected = 0;
        }
        ModalState::WorkspacePicker {
            creating,
            new_name,
            new_cursor,
            ..
        } => {
            *creating = true;
            insert_text(new_name, new_cursor, &one_line);
        }
        ModalState::ThemePicker { state: picker, .. } => {
            if let ThemePickerOutcome::PreviewChanged(id) = picker.handle_paste(&one_line) {
                preview_theme(state, picker, &id);
            }
        }
        ModalState::CommandPalette { state: palette, .. } => {
            palette.handle_paste(&one_line);
        }
        ModalState::ConfirmDelete { .. }
        | ModalState::Help { .. }
        | ModalState::LinkInbox { .. }
        | ModalState::Reader(_) => {}
    }
    if state.modal.is_none() {
        state.modal = Some(modal);
    }
}

fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace('\t', " ")
}

// ───────────────────────────── Mouse ─────────────────────────────

/// Routes one mouse event (hover, clicks, divider/scrollbar drags, board drag-and-drop,
/// drag-to-select copy, and wheel scrolling). Returns `true` when a redraw is needed: plain
/// pointer moves only redraw when the hovered target changes.
pub fn handle_mouse(state: &mut AppState, mouse: MouseEvent) -> bool {
    let pos = Position::new(mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::Moved => {
            let before = hover_target(state);
            let _ = state.hover.set_coords(mouse.column, mouse.row);
            hover_target(state) != before
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let _ = state.hover.set_coords(mouse.column, mouse.row);
            on_left_down(state, pos);
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let _ = state.hover.set_coords(mouse.column, mouse.row);
            on_left_drag(state, pos);
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            on_left_up(state, pos);
            true
        }
        MouseEventKind::ScrollDown => {
            on_wheel(state, pos, 1);
            true
        }
        MouseEventKind::ScrollUp => {
            on_wheel(state, pos, -1);
            true
        }
        _ => false,
    }
}

/// What the pointer visibly highlights: the topmost hit region under it (plus the theme
/// picker row, which is laid out outside the hit map).
fn hover_target(state: &AppState) -> (Option<(Rect, HitTarget)>, Option<usize>) {
    let Some(pos) = state.hover.pos else {
        return (None, None);
    };
    let picker_row = match &state.modal {
        Some(ModalState::ThemePicker { layout, .. }) => layout.row_at(pos.x, pos.y),
        _ => None,
    };
    let hit = state
        .hits
        .entries()
        .iter()
        .rev()
        .find(|(rect, _)| rect.contains(pos))
        .map(|(rect, target)| (*rect, *target));
    (hit, picker_row)
}

/// Every scrollbar the current frame exposes, with its routing id.
fn scrollbars(state: &AppState) -> Vec<(u8, ScrollbarGeom)> {
    let rects = &state.pane_rects;
    if state.modal.is_some() {
        return rects
            .reader_scrollbar
            .map(|geom| (SCROLL_READER, geom))
            .into_iter()
            .collect();
    }
    let board = (SCROLL_BOARD..).zip(rects.board_scrollbars);
    [
        (SCROLL_MAIN, rects.main_scrollbar),
        (SCROLL_INSPECTOR, rects.inspector_scrollbar),
    ]
    .into_iter()
    .chain(board)
    .filter_map(|(id, geom)| geom.map(|geom| (id, geom)))
    .collect()
}

/// Scrollbar track click (pages / jumps) or thumb grab (starts a drag). `true` if handled.
fn click_scrollbar(state: &mut AppState, pos: Position) -> bool {
    let Some((id, geom)) = scrollbars(state)
        .into_iter()
        .find(|(_, geom)| geom.track.contains(pos))
    else {
        return false;
    };
    if let Some(offset) = state.scrollbar_drag.handle_click(id, geom, pos.y) {
        apply_scroll(state, id, offset);
    }
    true
}

fn on_left_down(state: &mut AppState, pos: Position) {
    let click = state.clicks.record(pos);
    if state.modal.is_some() {
        if !click_scrollbar(state, pos) {
            click_modal(state, pos, click);
        }
        return;
    }
    if state.selection.pane().is_some() {
        state.selection.clear();
    }
    let rects = state.pane_rects;
    let in_body = rects.body.contains(pos);

    // Pane dividers: a 3-cell grab target around each 1-cell divider.
    if in_body {
        let grab = |x: Option<u16>| {
            x.is_some_and(|x| divider_hit_rect(x, rects.body.y, rects.body.height, 1).contains(pos))
        };
        if grab(rects.sidebar_divider_x) {
            state
                .divider_drag
                .start(DIVIDER_SIDEBAR, pos.x, rects.sidebar.width);
            return;
        }
        if grab(rects.inspector_divider_x) {
            state
                .divider_drag
                .start(DIVIDER_INSPECTOR, pos.x, rects.inspector.width);
            return;
        }
    }

    if click_scrollbar(state, pos) {
        return;
    }

    // Clicking anywhere outside the editor saves the inline draft.
    if state.detail_editing && !rects.inspector_body.contains(pos) {
        state.commit_detail_edit();
    }

    let Some(target) = state.hits.hit(pos.x, pos.y) else {
        return;
    };
    let selectable_text = matches!(
        target,
        HitTarget::Pane(_)
            | HitTarget::FocusRow(_)
            | HitTarget::InboxRow(_)
            | HitTarget::ObjRow(_)
            | HitTarget::InspectorDetails
    );
    if selectable_text && !state.detail_editing {
        let pane = [rects.main_list, rects.inspector_body, rects.sidebar]
            .into_iter()
            .find(|r| r.contains(pos));
        if let Some(pane) = pane {
            state.selection.on_down(pane, pos);
        }
    }
    click_target(state, target, pos, click);
}

fn focus_pane(state: &mut AppState, pane: PaneFocus) {
    if state.detail_editing && pane != PaneFocus::Inspector {
        state.commit_detail_edit();
    }
    state.pane_focus = pane;
}

fn click_target(state: &mut AppState, target: HitTarget, pos: Position, click: ClickKind) {
    let double = click.is_double();
    match target {
        HitTarget::Tab(idx) => state.set_view(ActiveView::from_index(idx)),
        HitTarget::FrameButton(FrameButton::Palette) => state.open_command_palette(),
        HitTarget::FrameButton(FrameButton::Inspector) => state.toggle_inspector(),
        HitTarget::FrameButton(FrameButton::Theme) => state.open_theme_picker(),
        HitTarget::FrameButton(FrameButton::Help) => dispatch(state, ActionId::Help),
        HitTarget::Pane(pane) => focus_pane(state, pane),
        HitTarget::RailView(view) => state.set_view(view),
        HitTarget::RailApp(idx) => {
            if double {
                state.launch_plugin(idx);
            } else if let Some(id) = state.plugin_rows.get(idx).map(|row| row.id.clone()) {
                if state.active_view != ActiveView::Inbox {
                    state.set_view(ActiveView::Inbox);
                }
                let next = (state.inbox_filter.as_deref() != Some(id.as_str())).then_some(id);
                state.set_inbox_filter(next);
            }
        }
        HitTarget::PullApps => state.request_pull(None),
        HitTarget::FocusRow(idx) => {
            focus_pane(state, PaneFocus::Main);
            state.focus_selected = idx;
            state.sync_inspector();
            if double {
                open_selected(state);
            }
        }
        HitTarget::BoardColumn(col) => {
            focus_pane(state, PaneFocus::Main);
            state.board_col = col.min(3);
            state.sync_inspector();
        }
        HitTarget::BoardCard { col, row } => {
            focus_pane(state, PaneFocus::Main);
            state.board_col = col.min(3);
            if let Some(slot) = state.board_row.get_mut(col) {
                *slot = row;
            }
            state.sync_inspector();
            if double {
                open_selected(state);
                return;
            }
            let card = state
                .board_tasks
                .get(col)
                .and_then(|tasks| tasks.get(row))
                .map(|task| {
                    let label = format!("{} {}", task.id, sanitize_terminal_inline(&task.title));
                    (task.id.clone(), truncate_width(&label, 36))
                });
            if let Some((task_id, label)) = card {
                state.dnd.begin_pending(task_id, label, pos);
            }
        }
        HitTarget::InboxChip(idx) => {
            let filter = idx
                .checked_sub(1)
                .and_then(|i| state.inbox_chip_ids().into_iter().nth(i));
            state.set_inbox_filter(filter);
        }
        HitTarget::InboxRow(idx) => {
            focus_pane(state, PaneFocus::Main);
            state.inbox_selected = idx;
            state.sync_inspector();
            if double {
                open_selected(state);
            }
        }
        HitTarget::ReviewPrevDay => state.shift_review_day(-1),
        HitTarget::ReviewNextDay => state.shift_review_day(1),
        HitTarget::ObjRow(idx) => {
            focus_pane(state, PaneFocus::Main);
            state.obj_selected = idx;
            state.sync_inspector();
            if double {
                open_selected(state);
            }
        }
        HitTarget::KrAdjust { row, delta } => {
            focus_pane(state, PaneFocus::Main);
            state.obj_selected = row;
            state.sync_inspector();
            state.adjust_selected_kr(delta);
        }
        HitTarget::InspectorTab(tab) => {
            focus_pane(state, PaneFocus::Inspector);
            set_inspector_tab(state, tab);
        }
        HitTarget::InspectorDetails => {
            focus_pane(state, PaneFocus::Inspector);
            let empty = state
                .selected_task_detail
                .as_ref()
                .is_some_and(|d| d.task.detail.trim().is_empty());
            if !state.detail_editing && (double || empty) {
                state.selection.clear();
                state.begin_detail_edit();
            }
        }
        HitTarget::InspectorStep(idx) => {
            focus_pane(state, PaneFocus::Inspector);
            state.toggle_subtask_at(idx);
        }
        HitTarget::InspectorSource => {
            if let Some(task) = state.selected_task_detail.as_ref().map(|d| d.task.clone()) {
                state.open_task_reader(&task);
            } else if let Some(item) = state.selected_inbox().cloned() {
                state.open_inbox_reader(&item);
            }
        }
        HitTarget::InspectorOpenApp => {
            if let Some(task) = state.selected_task_detail.as_ref().map(|d| d.task.clone()) {
                let _ = state.open_task_source(&task);
            } else if let Some(item) = state.selected_inbox().cloned() {
                let _ = state.open_inbox_item(&item);
            }
        }
        HitTarget::InspectorOpenUrl => {
            if let Some(url) = state
                .selected_task_detail
                .as_ref()
                .and_then(|d| d.task.source_url.clone())
                .or_else(|| state.selected_inbox().and_then(|i| i.source_url.clone()))
                .or_else(|| state.links.hit(pos.x, pos.y).map(str::to_string))
            {
                state.open_url(&url);
            }
        }
        HitTarget::Hint(action) => dispatch(state, action),
        HitTarget::ModalRow(_)
        | HitTarget::ConfirmOk
        | HitTarget::ConfirmCancel
        | HitTarget::ReaderAction(_) => {}
    }
}

/// Mouse click while a modal is open; clicking away closes list/help modals and cancels
/// the delete confirmation, but never discards typed Quick Add / prompt text.
fn click_modal(state: &mut AppState, pos: Position, click: ClickKind) {
    let Some(mut modal) = state.modal.take() else {
        return;
    };
    let inside = state.pane_rects.modal.contains(pos);
    let hit = state.hits.hit(pos.x, pos.y);
    let keep = match &mut modal {
        ModalState::ThemePicker {
            state: picker,
            layout,
            original,
        } => {
            if let Some(idx) = layout.row_at(pos.x, pos.y) {
                let id = picker.select_filtered(idx).map(|entry| entry.id.clone());
                match id {
                    Some(id) => {
                        preview_theme(state, picker, &id);
                        if click.is_double() {
                            state.persist_theme(&id);
                            false
                        } else {
                            true
                        }
                    }
                    None => true,
                }
            } else if layout.is_in_modal(pos.x, pos.y) {
                true
            } else {
                state.theme = (**original).clone();
                false
            }
        }
        ModalState::ConfirmDelete { target, .. } => match hit {
            Some(HitTarget::ConfirmOk) => {
                state.perform_delete(target);
                false
            }
            Some(HitTarget::ConfirmCancel) => false,
            _ => inside,
        },
        ModalState::Search { hits, selected, .. } => match hit {
            Some(HitTarget::ModalRow(idx)) => match hits.get(idx).cloned() {
                Some(found) => {
                    *selected = idx;
                    state.jump_to_hit(&found);
                    false
                }
                None => true,
            },
            _ => inside,
        },
        ModalState::LinkInbox {
            inbox_id, tasks, ..
        } => match hit {
            Some(HitTarget::ModalRow(idx)) => match tasks.get(idx).map(|t| t.id.clone()) {
                Some(task_id) => {
                    state.link_inbox(inbox_id, &task_id);
                    false
                }
                None => true,
            },
            _ => inside,
        },
        ModalState::WorkspacePicker {
            workspaces,
            selected,
            creating,
            ..
        } => match hit {
            Some(HitTarget::ModalRow(idx)) => {
                *selected = idx;
                match workspaces.get(idx).cloned() {
                    Some(name) => {
                        switch_workspace(state, &name);
                        false
                    }
                    None => {
                        *creating = true;
                        true
                    }
                }
            }
            _ => inside,
        },
        ModalState::Help { .. } => inside,
        ModalState::CommandPalette {
            state: palette,
            actions,
        } => match hit {
            Some(HitTarget::ModalRow(idx)) => {
                let filtered = palette.filtered_indices();
                if let Some(&orig_idx) = filtered.get(idx) {
                    palette.select(idx);
                    if let Some(&action) = actions.get(orig_idx) {
                        dispatch(state, action);
                    }
                    false
                } else {
                    inside
                }
            }
            _ => inside,
        },
        ModalState::Reader(reader) => match hit {
            Some(HitTarget::ReaderAction(action)) => run_reader_action(state, reader, action),
            _ => inside,
        },
        ModalState::QuickAdd { .. } | ModalState::Prompt { .. } => true,
    };
    if keep && state.modal.is_none() {
        state.modal = Some(modal);
    }
}

fn on_left_drag(state: &mut AppState, pos: Position) {
    let rects = state.pane_rects;
    if state.divider_drag.is_dragging() {
        match state.divider_drag.active_id() {
            Some(DIVIDER_SIDEBAR) => {
                let max = (rects.body.width / 3).max(SIDEBAR_MIN_WIDTH);
                if let Some(width) = state.divider_drag.update(pos.x, SIDEBAR_MIN_WIDTH, max) {
                    state.sidebar_width = width;
                }
            }
            Some(DIVIDER_INSPECTOR) => {
                let used = rects.sidebar.width.saturating_add(MAIN_KEEP_WIDTH);
                let max = rects
                    .body
                    .width
                    .saturating_sub(used)
                    .max(INSPECTOR_MIN_WIDTH);
                let next = state
                    .divider_drag
                    .update_reversed(pos.x, INSPECTOR_MIN_WIDTH, max);
                if let Some(width) = next {
                    state.inspector_width = width;
                }
            }
            _ => {}
        }
        return;
    }
    if state.scrollbar_drag.is_dragging() {
        if let (Some(id), Some(offset)) = (
            state.scrollbar_drag.active_id(),
            state.scrollbar_drag.update(pos.y),
        ) {
            apply_scroll(state, id, offset);
        }
        return;
    }
    if state.dnd.pending_or_active_payload().is_some() {
        if matches!(
            state.dnd.on_drag(pos),
            DragStep::Activated | DragStep::Moved
        ) {
            let feedback = rects
                .board_cols
                .iter()
                .enumerate()
                .find(|(_, rect)| rect.contains(pos))
                .map(|(col, rect)| {
                    let label = format!("Move to {}", TaskStatus::from_col_index(col).label());
                    DropFeedback::valid(DropPosition::Into(col), *rect, label)
                });
            state.dnd.set_feedback(feedback);
        }
        return;
    }
    let _ = state.selection.on_drag(pos);
}

fn on_left_up(state: &mut AppState, pos: Position) {
    if state.divider_drag.is_dragging() {
        let _ = state.divider_drag.end();
        return;
    }
    if state.scrollbar_drag.is_dragging() {
        let _ = state.scrollbar_drag.end();
        return;
    }
    if state.dnd.pending_or_active_payload().is_some() {
        if let DragDropOutcome::Dropped { payload, target } = state.dnd.on_up(pos) {
            state.drop_task_to_column(&payload, *target.target());
        }
        return;
    }
    if let Some((pane, anchor, cursor)) = state.selection.on_up(pos) {
        let text = state
            .last_buffer
            .as_ref()
            .map(|buf| extract_selection_text(buf, pane, anchor, cursor))
            .unwrap_or_default();
        if !text.trim().is_empty() {
            let label = format!("{} chars", text.chars().count());
            state.copy_to_clipboard(&text, &label);
        }
    }
}

fn on_wheel(state: &mut AppState, pos: Position, dir: isize) {
    if state.modal.is_some() {
        let code = if dir > 0 { KeyCode::Down } else { KeyCode::Up };
        handle_modal_key(state, KeyEvent::new(code, KeyModifiers::NONE));
        return;
    }
    let rects = state.pane_rects;
    if rects.inspector.contains(pos) {
        if state.inspector_tab == InspectorTab::Steps && state.selected_task_detail.is_some() {
            let len = state
                .selected_task_detail
                .as_ref()
                .map_or(0, |d| d.subtasks.len());
            state.selected_subtask = state
                .selected_subtask
                .saturating_add_signed(dir)
                .min(len.saturating_sub(1));
        } else {
            state.inspector_scroll = state
                .inspector_scroll
                .saturating_add_signed(dir * WHEEL_LINES);
        }
        return;
    }
    if !rects.main.contains(pos) {
        return;
    }
    match state.active_view {
        ActiveView::Review => {
            state.review_scroll = state.review_scroll.saturating_add_signed(dir * WHEEL_LINES);
        }
        ActiveView::Board => {
            if let Some(col) = rects.board_cols.iter().position(|r| r.contains(pos)) {
                state.board_col = col;
            }
            move_main_selection(state, dir);
        }
        ActiveView::Focus | ActiveView::Inbox | ActiveView::Objectives => {
            move_main_selection(state, dir);
        }
    }
}

/// Moves the main-pane selection without stealing keyboard focus from another pane.
fn move_main_selection(state: &mut AppState, delta: isize) {
    let previous = state.pane_focus;
    state.pane_focus = PaneFocus::Main;
    state.move_selection(delta);
    state.pane_focus = previous;
}

/// Applies a scrollbar click/drag offset (line-based) to the owning pane.
fn apply_scroll(state: &mut AppState, id: u8, offset: usize) {
    if id == SCROLL_READER {
        if let Some(ModalState::Reader(reader)) = state.modal.as_mut() {
            reader.scroll = offset;
        }
        return;
    }
    if let Some(col) = id
        .checked_sub(SCROLL_BOARD)
        .map(usize::from)
        .filter(|col| *col < 4)
    {
        // Two lines per card.
        let last = state.board_tasks[col].len().saturating_sub(1);
        state.board_col = col;
        state.board_row[col] = (offset / 2).min(last);
        state.board_offset[col] = offset;
        state.sync_inspector();
        return;
    }
    if id == SCROLL_INSPECTOR {
        if state.inspector_tab == InspectorTab::Steps {
            let len = state
                .selected_task_detail
                .as_ref()
                .map_or(0, |d| d.subtasks.len());
            state.selected_subtask = offset.min(len.saturating_sub(1));
        }
        state.inspector_scroll = offset;
        return;
    }
    match state.active_view {
        ActiveView::Focus => {
            // Rows: status line + blank, then two lines per item.
            let last = state.focus_len().saturating_sub(1);
            state.focus_selected = (offset.saturating_sub(2) / 2).min(last);
            state.focus_offset = offset;
            state.sync_inspector();
        }
        ActiveView::Inbox => {
            let last = state.inbox.len().saturating_sub(1);
            state.inbox_selected = (offset / 2).min(last);
            state.inbox_offset = offset;
            state.sync_inspector();
        }
        ActiveView::Objectives => {
            let last = state.obj_rows.len().saturating_sub(1);
            state.obj_selected = offset.min(last);
            state.obj_offset = offset;
            state.sync_inspector();
        }
        ActiveView::Review => state.review_scroll = offset,
        ActiveView::Board => {}
    }
}
