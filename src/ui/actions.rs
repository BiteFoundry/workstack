//! Single-source-of-truth keyboard action table for the WorkStack TUI.
//!
//! The same descriptors drive the bottom hint bar, the `?` help overlay, and the
//! `g` (Go) / `y` (Yank) which-key leader popups via `bitefoundry-tui-chrome`.

use bitefoundry_tui_chrome::{ActionDescriptor, ActionRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionId {
    // Global
    Quit,
    Help,
    CommandPalette,
    ThemePicker,
    Search,
    QuickAdd,
    Undo,
    Workspaces,
    CyclePane,
    CyclePaneBack,
    ToggleZoom,
    ToggleInspector,
    Back,
    ViewFocus,
    ViewBoard,
    ViewInbox,
    ViewReview,
    ViewObjectives,
    LaunchApp(u8),
    PullApps,
    // Navigation
    MoveDown,
    MoveUp,
    PageDown,
    PageUp,
    Open,
    OpenInApp,
    OpenUrl,
    // Task (Focus / Board / OKRs / Inspector)
    Start,
    Done,
    Drop,
    Reopen,
    CyclePriority,
    EditDetail,
    Delete,
    AddStep,
    ToggleStep,
    InspectorTabNext,
    InspectorTabPrev,
    // Board
    BoardColLeft,
    BoardColRight,
    BoardMoveLeft,
    BoardMoveRight,
    // Inbox
    InboxConvert,
    InboxLink,
    InboxDismiss,
    InboxCapture,
    InboxFilter,
    // Review
    PrevDay,
    NextDay,
    Checkin,
    Worklog,
    Checkpoint,
    CopyReport,
    // Objectives
    KrIncrease,
    KrDecrease,
    KrSetExact,
    NewObjective,
    NewKeyResult,
    ToggleFold,
    // Leader chords
    GoFocus,
    GoBoard,
    GoInbox,
    GoReview,
    GoObjectives,
    YankId,
    YankTitle,
    YankContext,
    YankReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionScope {
    Global,
    Focus,
    Board,
    Inbox,
    Review,
    Objectives,
    Inspector,
}

type Action = ActionDescriptor<ActionId, ActionScope>;

const GLOBAL: &[ActionScope] = &[];
const TASK_SCOPES: &[ActionScope] = &[
    ActionScope::Focus,
    ActionScope::Board,
    ActionScope::Objectives,
    ActionScope::Inspector,
];
const STEP_SCOPES: &[ActionScope] = &[
    ActionScope::Focus,
    ActionScope::Board,
    ActionScope::Inspector,
];
const LIST_SCOPES: &[ActionScope] = &[
    ActionScope::Focus,
    ActionScope::Board,
    ActionScope::Inbox,
    ActionScope::Objectives,
    ActionScope::Inspector,
];
const BOARD: &[ActionScope] = &[ActionScope::Board];
const INBOX: &[ActionScope] = &[ActionScope::Inbox];
const REVIEW: &[ActionScope] = &[ActionScope::Review];
const OKRS: &[ActionScope] = &[ActionScope::Objectives];
const INSPECTOR: &[ActionScope] = &[ActionScope::Inspector];

const fn act(
    id: ActionId,
    keys: &'static [&'static str],
    label: &'static str,
    group: &'static str,
    scopes: &'static [ActionScope],
    priority: u8,
    hint_label: Option<&'static str>,
) -> Action {
    ActionDescriptor {
        id,
        keys,
        leader: None,
        chord: None,
        label,
        group,
        scopes,
        priority,
        hint_label,
    }
}

const fn chord(
    id: ActionId,
    leader: char,
    follow: char,
    keys: &'static [&'static str],
    label: &'static str,
    group: &'static str,
) -> Action {
    ActionDescriptor {
        id,
        keys,
        leader: Some(leader),
        chord: Some(follow),
        label,
        group,
        scopes: GLOBAL,
        priority: 200,
        hint_label: None,
    }
}

#[rustfmt::skip]
const ACTIONS: &[Action] = &[
    // ── Task actions: one keypress, no confirmation, always undoable ──
    act(ActionId::Start, &["s"], "Start task", "Task", TASK_SCOPES, 1, Some("Start")),
    act(ActionId::Done, &["d"], "Complete task (works even when blocked)", "Task", TASK_SCOPES, 2, Some("Done")),
    act(ActionId::Open, &["Enter"], "Read item / page inside WorkStack", "Task", LIST_SCOPES, 3, Some("Read")),
    act(ActionId::OpenInApp, &["o"], "Open in native BiteFoundry app TUI", "Inbox", INBOX, 3, Some("App")),
    act(ActionId::OpenUrl, &["O"], "Open external web URL in browser", "Task", LIST_SCOPES, 35, None),
    act(ActionId::CyclePriority, &["p"], "Cycle priority P0→P3", "Task", TASK_SCOPES, 5, Some("Prio")),
    act(ActionId::Drop, &["x"], "Drop task", "Task", TASK_SCOPES, 6, Some("Drop")),
    act(ActionId::Reopen, &["o"], "Reopen task", "Task", TASK_SCOPES, 7, None),
    act(ActionId::EditDetail, &["e"], "Edit details inline (Esc/Ctrl+S saves)", "Task", TASK_SCOPES, 8, Some("Edit")),
    act(ActionId::AddStep, &["n"], "Add step (subtask)", "Task", STEP_SCOPES, 9, Some("Step")),
    act(ActionId::ToggleStep, &["Space"], "Toggle selected step", "Task", INSPECTOR, 4, Some("Toggle")),
    act(ActionId::InspectorTabNext, &["]"], "Next inspector tab", "Task", INSPECTOR, 12, Some("Tab")),
    act(ActionId::InspectorTabPrev, &["["], "Previous inspector tab", "Task", INSPECTOR, 13, None),
    act(ActionId::Checkpoint, &["K"], "Checkpoint selected task", "Task", TASK_SCOPES, 30, None),
    act(ActionId::Delete, &["D", "Del"], "Delete permanently (Shift+Y confirms)", "Task", TASK_SCOPES, 40, None),
    // ── Board ──
    act(ActionId::BoardColLeft, &["h", "←"], "Previous column", "Board", BOARD, 20, None),
    act(ActionId::BoardColRight, &["l", "→"], "Next column", "Board", BOARD, 21, None),
    act(ActionId::BoardMoveLeft, &["H", "<"], "Move card to previous column", "Board", BOARD, 10, Some("Move←")),
    act(ActionId::BoardMoveRight, &["L", ">"], "Move card to next column", "Board", BOARD, 11, Some("Move→")),
    // ── Inbox ──
    act(ActionId::InboxConvert, &["c"], "Convert item to task", "Inbox", INBOX, 1, Some("Task")),
    act(ActionId::InboxLink, &["l"], "Link item to an existing task", "Inbox", INBOX, 2, Some("Link")),
    act(ActionId::InboxDismiss, &["x"], "Dismiss item", "Inbox", INBOX, 4, Some("Dismiss")),
    act(ActionId::PullApps, &["R"], "Pull app inboxes now", "Inbox", GLOBAL, 50, Some("Pull")),
    act(ActionId::InboxFilter, &["f"], "Cycle app filter", "Inbox", INBOX, 6, Some("Filter")),
    act(ActionId::InboxCapture, &["I"], "Capture a manual inbox item", "Inbox", GLOBAL, 60, None),
    // ── Review ──
    act(ActionId::PrevDay, &["h", "←", "<"], "Previous day", "Review", REVIEW, 1, None),
    act(ActionId::NextDay, &["l", "→", ">"], "Next day", "Review", REVIEW, 2, None),
    act(ActionId::Checkin, &["C"], "Check in (arrival time)", "Review", GLOBAL, 55, Some("Check-in")),
    act(ActionId::Worklog, &["w"], "Log work (~30m adds minutes)", "Review", GLOBAL, 56, Some("Log")),
    act(ActionId::Checkpoint, &["K"], "Structured checkpoint", "Review", REVIEW, 3, Some("Checkpoint")),
    act(ActionId::CopyReport, &["r"], "Copy daily review Markdown", "Review", REVIEW, 4, Some("Copy MD")),
    // ── Objectives ──
    act(ActionId::KrIncrease, &["+"], "Key result +5%", "Objectives", OKRS, 1, Some("KR +5%")),
    act(ActionId::KrDecrease, &["-"], "Key result −5%", "Objectives", OKRS, 2, Some("KR −5%")),
    act(ActionId::KrSetExact, &["e"], "Set key result % exactly", "Objectives", OKRS, 14, None),
    act(ActionId::ToggleFold, &["Space"], "Fold / unfold objective", "Objectives", OKRS, 3, Some("Fold")),
    act(ActionId::NewKeyResult, &["n"], "New key result", "Objectives", OKRS, 15, Some("KR")),
    act(ActionId::NewObjective, &["N"], "New objective", "Objectives", OKRS, 16, Some("Objective")),
    // ── Global ──
    act(ActionId::CommandPalette, &["Ctrl+K"], "Command palette (fuzzy actions)", "Global", GLOBAL, 15, None),
    act(ActionId::QuickAdd, &["a"], "Quick add (!P1 @내일 #tag ~30m ^O-001)", "Global", GLOBAL, 20, Some("Add")),
    act(ActionId::Search, &["/"], "Search everything", "Global", GLOBAL, 25, Some("Search")),
    act(ActionId::Undo, &["u", "Ctrl+Z"], "Undo last change", "Global", GLOBAL, 30, Some("Undo")),
    act(ActionId::CyclePane, &["Tab"], "Next pane", "Global", GLOBAL, 70, None),
    act(ActionId::CyclePaneBack, &["Shift+Tab"], "Previous pane", "Global", GLOBAL, 71, None),
    act(ActionId::ToggleInspector, &["i"], "Toggle inspector drawer", "Global", GLOBAL, 71, None),
    act(ActionId::ToggleZoom, &["z"], "Zoom focused pane", "Global", GLOBAL, 72, None),
    act(ActionId::MoveDown, &["j", "↓"], "Move down", "Global", GLOBAL, 80, None),
    act(ActionId::MoveUp, &["k", "↑"], "Move up", "Global", GLOBAL, 81, None),
    act(ActionId::PageDown, &["PgDn"], "Page down", "Global", GLOBAL, 82, None),
    act(ActionId::PageUp, &["PgUp"], "Page up", "Global", GLOBAL, 83, None),
    act(ActionId::Back, &["Esc"], "Back / clear selection", "Global", GLOBAL, 84, None),
    act(ActionId::ViewFocus, &["1"], "Focus view", "Views", GLOBAL, 100, None),
    act(ActionId::ViewBoard, &["2"], "Board view", "Views", GLOBAL, 101, None),
    act(ActionId::ViewInbox, &["3"], "Unified inbox", "Views", GLOBAL, 102, None),
    act(ActionId::ViewReview, &["4"], "Daily & weekly review", "Views", GLOBAL, 103, None),
    act(ActionId::ViewObjectives, &["5"], "Objectives & key results", "Views", GLOBAL, 104, None),
    act(ActionId::LaunchApp(0), &["6-9"], "Open app TUI (returns here on exit)", "Views", GLOBAL, 105, None),
    act(ActionId::Workspaces, &["W"], "Switch workspace", "Global", GLOBAL, 90, None),
    act(ActionId::ThemePicker, &["T"], "Theme picker (live preview)", "Global", GLOBAL, 91, None),
    act(ActionId::Help, &["?"], "Help", "Global", GLOBAL, 92, Some("Help")),
    act(ActionId::Quit, &["q", "Ctrl+C"], "Quit", "Global", GLOBAL, 95, Some("Quit")),
    // ── `g` Go chords ──
    chord(ActionId::GoFocus, 'g', 'f', &["g", "f"], "Go to Focus", "Go"),
    chord(ActionId::GoBoard, 'g', 'b', &["g", "b"], "Go to Board", "Go"),
    chord(ActionId::GoInbox, 'g', 'i', &["g", "i"], "Go to Inbox", "Go"),
    chord(ActionId::GoReview, 'g', 'r', &["g", "r"], "Go to Review", "Go"),
    chord(ActionId::GoObjectives, 'g', 'o', &["g", "o"], "Go to Objectives", "Go"),
    // ── `y` Yank chords ──
    chord(ActionId::YankId, 'y', 'i', &["y", "i"], "Yank task ID", "Yank"),
    chord(ActionId::YankTitle, 'y', 't', &["y", "t"], "Yank task title", "Yank"),
    chord(ActionId::YankContext, 'y', 'c', &["y", "c"], "Yank AI context Markdown", "Yank"),
    chord(ActionId::YankReport, 'y', 'r', &["y", "r"], "Yank weekly report Markdown", "Yank"),
];

/// Every WorkStack keyboard action (help overlay, hint bar, which-key popups).
pub static WORKSTACK_ACTIONS: &[ActionDescriptor<ActionId, ActionScope>] = ACTIONS;

/// Registry wrapper over [`WORKSTACK_ACTIONS`].
pub const REGISTRY: ActionRegistry<ActionId, ActionScope> = ActionRegistry::new(ACTIONS);

/// Clickable bottom-bar hints for `scope`: `(keycaps, label, action)` sorted by priority.
/// Status-line hints for `scope`; `ascii` drops non-ASCII key aliases (`→`, `↑`).
pub fn hint_actions(scope: ActionScope, ascii: bool) -> Vec<(String, &'static str, ActionId)> {
    let mut items: Vec<(u8, usize, String, &'static str, ActionId)> = REGISTRY
        .for_scope(scope)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, a)| {
            let keys: Vec<&str> = a
                .keys
                .iter()
                .copied()
                .filter(|k| !ascii || k.is_ascii())
                .collect();
            a.hint_label
                .map(|label| (a.priority, idx, keys.join("/"), label, a.id))
        })
        .collect();
    items.sort_by_key(|(prio, idx, ..)| (*prio, *idx));
    items
        .into_iter()
        .map(|(_, _, keys, label, id)| (keys, label, id))
        .collect()
}

/// Human title for a pending leader key's which-key popup.
pub const fn leader_title(leader: char) -> &'static str {
    match leader {
        'g' => "Go",
        'y' => "Yank",
        _ => "Keys",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leader_chords_resolve() {
        assert_eq!(
            REGISTRY.resolve_leader_chord('g', 'i', ActionScope::Focus),
            Some(ActionId::GoInbox)
        );
        assert_eq!(
            REGISTRY.resolve_leader_chord('y', 'c', ActionScope::Inspector),
            Some(ActionId::YankContext)
        );
        assert!(REGISTRY.is_leader('g', ActionScope::Board));
        assert!(REGISTRY.is_leader('y', ActionScope::Review));
    }

    #[test]
    fn scoped_hints_prioritise_one_key_actions() {
        let focus = hint_actions(ActionScope::Focus, false);
        assert_eq!(focus.first().map(|h| h.2), Some(ActionId::Start));
        let inbox = hint_actions(ActionScope::Inbox, false);
        assert_eq!(inbox.first().map(|h| h.2), Some(ActionId::InboxConvert));
        assert!(inbox.iter().all(|h| h.2 != ActionId::Drop));
    }

    #[test]
    fn checkpoint_is_shift_k_everywhere_so_k_always_scrolls() {
        for action in WORKSTACK_ACTIONS {
            if action.id == ActionId::Checkpoint {
                assert_eq!(action.keys, ["K"], "{}", action.label);
            }
            if action.keys.contains(&"k") {
                assert_eq!(action.id, ActionId::MoveUp, "{}", action.label);
            }
        }
    }
}
