//! In-memory TUI state: cached snapshots, mouse/hit-test state, and one-keypress
//! undoable mutations.
//!
//! Every frequent action (`s` `d` `x` `o` `p`, inbox `c`/`x`, KR `+`/`-`, step toggles)
//! runs immediately with zero confirmation and pushes an [`UndoAction`] so `u` / `Ctrl+Z`
//! restores the previous value. Only permanent hard deletes go through a
//! `ConfirmSpec::destructive` modal.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};
use bitefoundry_runtime::{is_openable_url, sanitize_terminal_inline};
use bitefoundry_theme::{discover_app_themes, ThemePickerLayout, ThemePickerState};
use bitefoundry_tui_chrome::{
    ConfirmSpec, IconSet, LeaderState, PaletteEntry, PaletteState, ToastQueue,
};
use bitefoundry_tui_mouse::{
    encode_osc52_auto, ClickTracker, DragDropState, DragSelectionState, HitMap, HoverState,
    LinkHitMap, PaneDividerDrag, ScrollbarDrag, ScrollbarGeom,
};
use chrono::{Datelike, Duration, Local, NaiveDate};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::config::{config_dir, list_workspaces, user_plugins_dir, AppConfig};
use crate::domain::{
    build_day_review, build_task_context, build_weekly_summary, compute_focus_board,
    parse_quick_add, render_daily_markdown, render_task_context_markdown, render_weekly_markdown,
};
use crate::models::{
    CheckpointMeta, DayReview, FocusBoard, FocusItem, InboxItem, InboxStatus, KeyResult,
    ObjectiveWithKrs, SearchHit, Task, TaskDetail, TaskPatch, TaskStatus, UndoAction,
    WeeklySummary,
};
use crate::plugins::{PluginRegistry, PluginStatus, PullReport};
use crate::storage::WorkStore;
use crate::ui::actions::{ActionId, ActionScope, WORKSTACK_ACTIONS};
use crate::ui::theme::Theme;

pub const DEFAULT_SIDEBAR_WIDTH: u16 = 24;
pub const DEFAULT_INSPECTOR_WIDTH: u16 = 38;
pub const SIDEBAR_MIN_WIDTH: u16 = 16;
pub const INSPECTOR_MIN_WIDTH: u16 = 28;
pub const DIVIDER_SIDEBAR: u8 = 0;
pub const DIVIDER_INSPECTOR: u8 = 1;
pub const SCROLL_MAIN: u8 = 0;
pub const SCROLL_INSPECTOR: u8 = 1;
pub const SCROLL_READER: u8 = 2;
/// Board column scrollbars use ids `SCROLL_BOARD..SCROLL_BOARD + 4`.
pub const SCROLL_BOARD: u8 = 10;
/// Collapse key for the synthetic `Unaligned` group in the Objectives tree.
pub const UNALIGNED_KEY: &str = "__unaligned__";
const SEARCH_LIMIT: usize = 30;
const DEMO_NO_EXTERNAL: &str = "Opening external apps is disabled in --demo mode";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveView {
    Focus,
    Board,
    Inbox,
    Review,
    Objectives,
}

impl ActiveView {
    pub const ALL: [Self; 5] = [
        Self::Focus,
        Self::Board,
        Self::Inbox,
        Self::Review,
        Self::Objectives,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Focus => 0,
            Self::Board => 1,
            Self::Inbox => 2,
            Self::Review => 3,
            Self::Objectives => 4,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Focus,
            1 => Self::Board,
            2 => Self::Inbox,
            3 => Self::Review,
            _ => Self::Objectives,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Focus => "Focus",
            Self::Board => "Board",
            Self::Inbox => "Inbox",
            Self::Review => "Review",
            Self::Objectives => "Objectives",
        }
    }

    pub const fn tab_label(self) -> &'static str {
        match self {
            Self::Objectives => "OKRs",
            other => other.label(),
        }
    }

    pub const fn scope(self) -> ActionScope {
        match self {
            Self::Focus => ActionScope::Focus,
            Self::Board => ActionScope::Board,
            Self::Inbox => ActionScope::Inbox,
            Self::Review => ActionScope::Review,
            Self::Objectives => ActionScope::Objectives,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneFocus {
    Sidebar,
    Main,
    Inspector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InspectorTab {
    Details,
    Steps,
    Log,
}

impl InspectorTab {
    pub const ALL: [Self; 3] = [Self::Details, Self::Steps, Self::Log];

    pub const fn next(self) -> Self {
        match self {
            Self::Details => Self::Steps,
            Self::Steps => Self::Log,
            Self::Log => Self::Details,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::Details => Self::Log,
            Self::Steps => Self::Details,
            Self::Log => Self::Steps,
        }
    }
}

/// Native app TUI handoff executed by `tui.rs` with the terminal suspended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHandoff {
    pub plugin_id: String,
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
}

/// Non-blocking in-app reader fetch executed by `tui.rs` off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRead {
    pub request_id: u64,
    pub plugin_id: String,
    pub source_ref: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaderTarget {
    Inbox(String),
    Task(String),
}

/// Full-pane in-app Reader overlay (`Enter` / double-click) — never auto-navigates out of `ws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderState {
    pub target: ReaderTarget,
    pub item_id: String,
    pub title: String,
    pub plugin_id: Option<String>,
    pub source_ref: Option<String>,
    pub source_url: Option<String>,
    pub meta: String,
    pub body: String,
    pub loading: bool,
    pub note: Option<String>,
    pub request_id: u64,
    pub scroll: usize,
    /// Rendered body, reused while width, theme and body are unchanged.
    pub rendered: ReaderLines,
}

/// Markdown lines cached per `(width, theme id, body hash)` so hover and spinner frames never
/// re-parse the Reader body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReaderLines {
    pub key: Option<(u16, String, u64)>,
    pub lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptKind {
    Checkin,
    Worklog,
    Checkpoint,
    NewSubtask,
    NewObjective,
    NewKeyResult,
    SetKrExact,
    ManualInbox,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteTarget {
    Task(String),
    Objective(String),
}

impl DeleteTarget {
    pub fn id(&self) -> &str {
        match self {
            Self::Task(id) | Self::Objective(id) => id,
        }
    }
}

/// Active modal overlay. Cursors are byte offsets kept on `char` boundaries.
#[derive(Debug)]
pub enum ModalState {
    QuickAdd {
        input: String,
        cursor: usize,
    },
    Search {
        query: String,
        cursor: usize,
        hits: Vec<SearchHit>,
        selected: usize,
    },
    Prompt {
        kind: PromptKind,
        title: String,
        placeholder: String,
        input: String,
        cursor: usize,
        /// Task / objective / key-result id the prompt applies to.
        target: Option<String>,
    },
    LinkInbox {
        inbox_id: String,
        tasks: Vec<Task>,
        selected: usize,
    },
    WorkspacePicker {
        workspaces: Vec<String>,
        selected: usize,
        creating: bool,
        new_name: String,
        new_cursor: usize,
    },
    ThemePicker {
        state: Box<ThemePickerState>,
        layout: ThemePickerLayout,
        /// Exact theme active when the picker opened (restored on `Esc`).
        original: Box<Theme>,
    },
    Help {
        scroll: usize,
    },
    ConfirmDelete {
        spec: ConfirmSpec,
        target: DeleteTarget,
    },
    CommandPalette {
        state: Box<PaletteState>,
        actions: Vec<ActionId>,
    },
    Reader(Box<ReaderState>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameButton {
    Palette,
    Inspector,
    Theme,
    Help,
}

/// Every clickable region registered while rendering a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    Tab(usize),
    FrameButton(FrameButton),
    Pane(PaneFocus),
    RailView(ActiveView),
    RailApp(usize),
    PullApps,
    FocusRow(usize),
    BoardColumn(usize),
    BoardCard {
        col: usize,
        row: usize,
    },
    InboxChip(usize),
    InboxRow(usize),
    ReviewPrevDay,
    ReviewNextDay,
    ObjRow(usize),
    /// Inline `[-]` / `[+]` buttons on a key-result row.
    KrAdjust {
        row: usize,
        delta: i16,
    },
    InspectorTab(InspectorTab),
    InspectorDetails,
    InspectorStep(usize),
    InspectorSource,
    InspectorOpenApp,
    InspectorOpenUrl,
    ReaderAction(ActionId),
    Hint(ActionId),
    ModalRow(usize),
    ConfirmOk,
    ConfirmCancel,
}

/// One visible row of the collapsible Objectives tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjTreeRow {
    Objective {
        id: String,
    },
    KeyResult {
        objective_id: String,
        kr_id: String,
    },
    Task {
        objective_id: Option<String>,
        task_id: String,
    },
    UnalignedHeader,
}

/// Rail-friendly snapshot of an installed/enabled app plugin.
///
/// This is the single place that reads `PluginStatus` fields so the rest of the UI stays
/// decoupled from the plugin engine's internal layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRow {
    pub id: String,
    pub name: String,
    pub icon: String,
    /// Manifest ASCII badge (`M` Outlook, `O` Obsidian, `1` OneNote, …).
    pub ascii: String,
    pub installed: bool,
    pub enabled: bool,
    pub unread: usize,
    /// Last pull error, and whether it is an expected (muted) one such as "sign in needed".
    pub last_error: Option<String>,
    pub muted: bool,
}

/// Stable plugin id of a registry entry.
pub fn plugin_status_id(status: &PluginStatus) -> String {
    status.manifest.id.to_string()
}

impl PluginRow {
    pub fn from_status(status: &PluginStatus, unread: usize, enabled: bool) -> Self {
        Self {
            id: plugin_status_id(status),
            name: status.manifest.name.to_string(),
            icon: status.manifest.icon.to_string(),
            ascii: status.manifest.ascii.to_string(),
            installed: status.installed,
            enabled,
            unread,
            last_error: status.last_error.clone(),
            muted: status.muted,
        }
    }

    /// Icon for the rail and chips (ASCII mode uses the manifest badge, e.g. `[M]`).
    pub fn glyph(&self, ascii: bool) -> String {
        if ascii || self.icon.is_empty() {
            let badge = self
                .ascii
                .chars()
                .find(char::is_ascii_graphic)
                .or_else(|| self.name.chars().find(char::is_ascii_alphanumeric))
                .map_or('?', |c| c.to_ascii_uppercase());
            format!("[{badge}]")
        } else {
            self.icon.clone()
        }
    }
}

/// Pane geometry captured during the last render (for mouse routing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneRects {
    pub frame: Rect,
    pub body: Rect,
    pub sidebar: Rect,
    pub main: Rect,
    pub inspector: Rect,
    pub main_list: Rect,
    pub inspector_body: Rect,
    pub sidebar_divider_x: Option<u16>,
    pub inspector_divider_x: Option<u16>,
    pub board_cols: [Rect; 4],
    pub main_scrollbar: Option<ScrollbarGeom>,
    pub inspector_scrollbar: Option<ScrollbarGeom>,
    pub board_scrollbars: [Option<ScrollbarGeom>; 4],
    pub reader_scrollbar: Option<ScrollbarGeom>,
    pub modal: Rect,
}

pub struct AppState {
    pub store: WorkStore,
    pub config: AppConfig,
    pub workspace: String,
    pub demo: bool,

    pub theme: Theme,
    pub icons: IconSet,
    pub ascii: bool,

    pub active_view: ActiveView,
    pub pane_focus: PaneFocus,
    pub inspector_tab: InspectorTab,
    /// Explicit Inspector visibility (`None` = auto: visible on Focus/Inbox/Review/OKRs,
    /// collapsed on Board so the 4 Kanban columns stay wide).
    pub inspector_open: Option<bool>,
    pub zoomed: bool,
    pub sidebar_width: u16,
    pub inspector_width: u16,
    pub divider_drag: PaneDividerDrag<u8>,

    pub focus: FocusBoard,
    pub focus_selected: usize,
    pub focus_offset: usize,

    pub board_tasks: [Vec<Task>; 4],
    /// `(column, row)` of every `board_tasks` entry, rebuilt with it in `try_reload`.
    pub task_by_id: HashMap<String, (usize, usize)>,
    pub board_col: usize,
    pub board_row: [usize; 4],
    pub board_offset: [usize; 4],

    pub inbox: Vec<InboxItem>,
    pub inbox_counts: HashMap<String, usize>,
    pub inbox_filter: Option<String>,
    pub inbox_selected: usize,
    pub inbox_offset: usize,

    pub review_day: NaiveDate,
    pub day_review: DayReview,
    pub weekly: WeeklySummary,
    pub review_scroll: usize,

    pub objectives: Vec<ObjectiveWithKrs>,
    pub obj_tasks: HashMap<String, Vec<Task>>,
    pub unaligned_tasks: Vec<Task>,
    pub obj_rows: Vec<ObjTreeRow>,
    pub obj_selected: usize,
    pub obj_offset: usize,
    pub collapsed_objectives: HashSet<String>,

    pub selected_task_detail: Option<TaskDetail>,
    pub inspector_scroll: usize,
    pub selected_subtask: usize,
    pub detail_editing: bool,
    pub detail_draft: String,
    pub detail_cursor: usize,
    /// Task, detail text and `updated_at` the open edit started from: the save goes to that
    /// task only if it is unchanged since.
    pub detail_baseline_task_id: String,
    pub detail_baseline_text: String,
    pub detail_baseline_updated_at: String,
    /// An explicit save failed: the next `Esc` / `Ctrl+C` discards the draft.
    pub detail_save_failed: bool,

    pub plugins: PluginRegistry,
    pub plugin_rows: Vec<PluginRow>,
    pub plugin_pull_in_flight: bool,
    pub pending_pull: Option<Option<String>>,
    pub pending_handoff: Option<PendingHandoff>,
    pub reader_cache: HashMap<(String, String), String>,
    /// Inspector Markdown (task detail or inbox preview), reused like the Reader's lines.
    pub inspector_md: ReaderLines,
    pub pending_read: Option<PendingRead>,
    pub reader_in_flight: bool,
    pub reader_request_seq: u64,

    pub undo_stack: Vec<UndoAction>,
    pub modal: Option<ModalState>,
    pub leader: Option<LeaderState>,
    pub toasts: ToastQueue,

    pub hits: HitMap<HitTarget>,
    pub links: LinkHitMap,
    pub hover: HoverState,
    pub clicks: ClickTracker,
    pub selection: DragSelectionState,
    pub dnd: DragDropState<String, usize>,
    pub scrollbar_drag: ScrollbarDrag<u8>,
    pub last_buffer: Option<Buffer>,
    pub pane_rects: PaneRects,
    pub spinner_frame: usize,
    /// OSC 52 clipboard sequence waiting to be written by the terminal loop.
    pub pending_osc52: Option<String>,

    pub should_quit: bool,
    pub workspace_switch_to: Option<String>,

    clipboard: Option<arboard::Clipboard>,
}

impl AppState {
    pub fn new(
        store: WorkStore,
        config: AppConfig,
        workspace: impl Into<String>,
        demo: bool,
        theme: Theme,
        icons: IconSet,
    ) -> Self {
        let plugins = PluginRegistry::load(&config, &user_plugins_dir());
        let today = today();
        let day = fmt_day(today);
        let mut state = Self {
            store,
            config,
            workspace: workspace.into(),
            demo,
            theme,
            ascii: icons.is_ascii(),
            icons,
            active_view: ActiveView::Focus,
            pane_focus: PaneFocus::Main,
            inspector_tab: InspectorTab::Details,
            inspector_open: None,
            zoomed: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            inspector_width: DEFAULT_INSPECTOR_WIDTH,
            divider_drag: PaneDividerDrag::new(),
            focus: empty_focus(&day),
            focus_selected: 0,
            focus_offset: 0,
            board_tasks: Default::default(),
            task_by_id: HashMap::new(),
            board_col: 0,
            board_row: [0; 4],
            board_offset: [0; 4],
            inbox: Vec::new(),
            inbox_counts: HashMap::new(),
            inbox_filter: None,
            inbox_selected: 0,
            inbox_offset: 0,
            review_day: today,
            day_review: empty_day_review(&day),
            weekly: empty_weekly(today),
            review_scroll: 0,
            objectives: Vec::new(),
            obj_tasks: HashMap::new(),
            unaligned_tasks: Vec::new(),
            obj_rows: Vec::new(),
            obj_selected: 0,
            obj_offset: 0,
            collapsed_objectives: HashSet::new(),
            selected_task_detail: None,
            inspector_scroll: 0,
            selected_subtask: 0,
            detail_editing: false,
            detail_draft: String::new(),
            detail_cursor: 0,
            detail_baseline_task_id: String::new(),
            detail_baseline_text: String::new(),
            detail_baseline_updated_at: String::new(),
            detail_save_failed: false,
            plugins,
            plugin_rows: Vec::new(),
            plugin_pull_in_flight: false,
            pending_pull: None,
            pending_handoff: None,
            reader_cache: HashMap::new(),
            inspector_md: ReaderLines::default(),
            pending_read: None,
            reader_in_flight: false,
            reader_request_seq: 0,
            undo_stack: Vec::new(),
            modal: None,
            leader: None,
            toasts: ToastQueue::new(),
            hits: HitMap::new(),
            links: LinkHitMap::new(),
            hover: HoverState::new(),
            clicks: ClickTracker::new(),
            selection: DragSelectionState::default(),
            dnd: DragDropState::default(),
            scrollbar_drag: ScrollbarDrag::new(),
            last_buffer: None,
            pane_rects: PaneRects::default(),
            spinner_frame: 0,
            pending_osc52: None,
            should_quit: false,
            workspace_switch_to: None,
            clipboard: None,
        };
        state.reload_all();
        state
    }

    // ───────────────────────────── Snapshots ─────────────────────────────

    /// Refreshes every cached snapshot from the store (cheap local SQLite reads).
    pub fn reload_all(&mut self) {
        if let Err(err) = self.try_reload() {
            self.toasts.error(format!("Refresh failed: {err:#}"));
        }
    }

    fn try_reload(&mut self) -> Result<()> {
        // Selections follow their ids, so background pulls and re-sorts never move the cursor
        // onto a different item.
        let prev_focus = self
            .focus_item(self.focus_selected)
            .map(|item| item.task.id.clone());
        let prev_board: Vec<Option<String>> = self
            .board_tasks
            .iter()
            .zip(self.board_row)
            .map(|(col, row)| col.get(row).map(|t| t.id.clone()))
            .collect();
        let prev_inbox = self.selected_inbox().map(|item| item.id.clone());
        let prev_obj = self.selected_obj_row().cloned();

        let today = today();
        self.focus = compute_focus_board(&self.store, today)?;

        let mut tasks = self.store.list_tasks(None)?;
        tasks.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        let mut cols: [Vec<Task>; 4] = Default::default();
        for task in &tasks {
            cols[task.status.col_index()].push(task.clone());
        }
        for col in cols.iter_mut().skip(2) {
            col.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        }
        self.board_tasks = cols;
        self.task_by_id = self
            .board_tasks
            .iter()
            .enumerate()
            .flat_map(|(col, tasks)| {
                let ids = tasks.iter().enumerate();
                ids.map(move |(row, task)| (task.id.clone(), (col, row)))
            })
            .collect();

        self.inbox_counts = self.store.inbox_counts_by_plugin()?;
        self.inbox = self.store.list_inbox(self.inbox_filter.as_deref(), false)?;
        self.plugins.sync_counts(&self.inbox_counts);
        self.rebuild_plugin_rows();

        self.day_review = build_day_review(&self.store, self.review_day)?;
        self.weekly = build_weekly_summary(&self.store, self.review_day)?;

        self.objectives = self.store.list_objectives()?;
        let links = self.store.all_task_objective_map()?;
        let mut obj_tasks: HashMap<String, Vec<Task>> = HashMap::new();
        let mut unaligned = Vec::new();
        for task in tasks.iter().filter(|t| t.status != TaskStatus::Dropped) {
            match links.get(&task.id) {
                Some(ids) if !ids.is_empty() => {
                    for oid in ids {
                        obj_tasks.entry(oid.clone()).or_default().push(task.clone());
                    }
                }
                _ => {
                    if task.status.is_active() {
                        unaligned.push(task.clone());
                    }
                }
            }
        }
        self.obj_tasks = obj_tasks;
        self.unaligned_tasks = unaligned;
        self.rebuild_obj_rows();

        if let Some(id) = prev_focus {
            if let Some(idx) = (0..self.focus_len())
                .find(|&i| self.focus_item(i).is_some_and(|item| item.task.id == id))
            {
                self.focus_selected = idx;
            }
        }
        for (col, prev) in prev_board.into_iter().enumerate() {
            let found = prev.and_then(|id| self.board_tasks[col].iter().position(|t| t.id == id));
            if let Some(row) = found {
                self.board_row[col] = row;
            }
        }
        if let Some(pos) = prev_inbox.and_then(|id| self.inbox.iter().position(|i| i.id == id)) {
            self.inbox_selected = pos;
        }
        if let Some(pos) = prev_obj.and_then(|row| self.obj_rows.iter().position(|r| *r == row)) {
            self.obj_selected = pos;
        }

        self.clamp_selections();
        self.sync_inspector();
        Ok(())
    }

    fn rebuild_plugin_rows(&mut self) {
        let rows = self
            .plugins
            .list()
            .iter()
            .map(|status| {
                let id = plugin_status_id(status);
                let unread = self.inbox_counts.get(&id).copied().unwrap_or(0);
                let enabled = !self.config.is_plugin_disabled(&id);
                PluginRow::from_status(status, unread, enabled)
            })
            .filter(|row| row.enabled && (row.installed || row.unread > 0))
            .collect();
        self.plugin_rows = rows;
    }

    pub fn rebuild_obj_rows(&mut self) {
        let mut rows = Vec::new();
        for obj in &self.objectives {
            let id = obj.objective.id.clone();
            rows.push(ObjTreeRow::Objective { id: id.clone() });
            if self.collapsed_objectives.contains(&id) {
                continue;
            }
            for kr in &obj.key_results {
                rows.push(ObjTreeRow::KeyResult {
                    objective_id: id.clone(),
                    kr_id: kr.id.clone(),
                });
            }
            for task in self.obj_tasks.get(&id).into_iter().flatten() {
                rows.push(ObjTreeRow::Task {
                    objective_id: Some(id.clone()),
                    task_id: task.id.clone(),
                });
            }
        }
        if !self.unaligned_tasks.is_empty() {
            rows.push(ObjTreeRow::UnalignedHeader);
            if !self.collapsed_objectives.contains(UNALIGNED_KEY) {
                for task in &self.unaligned_tasks {
                    rows.push(ObjTreeRow::Task {
                        objective_id: None,
                        task_id: task.id.clone(),
                    });
                }
            }
        }
        self.obj_rows = rows;
    }

    fn clamp_selections(&mut self) {
        self.focus_selected = clamp_idx(self.focus_selected, self.focus_len());
        for (idx, col) in self.board_tasks.iter().enumerate() {
            self.board_row[idx] = clamp_idx(self.board_row[idx], col.len());
        }
        self.board_col = self.board_col.min(3);
        self.inbox_selected = clamp_idx(self.inbox_selected, self.inbox.len());
        self.obj_selected = clamp_idx(self.obj_selected, self.obj_rows.len());
    }

    /// Loads the Inspector detail for the current selection (committing any open edit).
    pub fn sync_inspector(&mut self) {
        let id = self.selected_task_id();
        let current = self
            .selected_task_detail
            .as_ref()
            .map(|d| d.task.id.clone());
        if id != current {
            if self.detail_editing {
                self.commit_detail_edit();
                if self.detail_editing {
                    // The save failed: keep the draft attached to the task it was written for.
                    return;
                }
            }
            self.inspector_scroll = 0;
            self.selected_subtask = 0;
        }
        let detail = match id.as_deref() {
            Some(task_id) => match self.store.get_task_detail(task_id) {
                Ok(detail) => detail,
                Err(err) => {
                    self.toasts
                        .error(format!("Couldn't load {task_id}: {err:#}"));
                    None
                }
            },
            None => None,
        };
        if let Some(d) = &detail {
            self.selected_subtask = self
                .selected_subtask
                .min(d.subtasks.len().saturating_sub(1));
        }
        self.selected_task_detail = detail;
    }

    // ───────────────────────────── Lookups ─────────────────────────────

    pub fn scope(&self) -> ActionScope {
        if self.pane_focus == PaneFocus::Inspector {
            ActionScope::Inspector
        } else {
            self.active_view.scope()
        }
    }

    pub fn focus_len(&self) -> usize {
        self.focus.queue.len() + self.focus.blocked.len()
    }

    /// Focus items are addressed as queue first, then the `BLOCKED` section.
    pub fn focus_item(&self, idx: usize) -> Option<&FocusItem> {
        let queued = self.focus.queue.len();
        if idx < queued {
            self.focus.queue.get(idx)
        } else {
            self.focus.blocked.get(idx - queued)
        }
    }

    pub fn find_task(&self, id: &str) -> Option<&Task> {
        let &(col, row) = self.task_by_id.get(id)?;
        self.board_tasks[col].get(row)
    }

    pub fn objective(&self, id: &str) -> Option<&ObjectiveWithKrs> {
        self.objectives.iter().find(|o| o.objective.id == id)
    }

    pub fn key_result(&self, kr_id: &str) -> Option<&KeyResult> {
        self.objectives
            .iter()
            .flat_map(|o| o.key_results.iter())
            .find(|kr| kr.id == kr_id)
    }

    pub fn board_selected_row(&self) -> usize {
        self.board_row.get(self.board_col).copied().unwrap_or(0)
    }

    pub fn selected_obj_row(&self) -> Option<&ObjTreeRow> {
        self.obj_rows.get(self.obj_selected)
    }

    pub fn selected_inbox(&self) -> Option<&InboxItem> {
        self.inbox.get(self.inbox_selected)
    }

    pub fn selected_kr(&self) -> Option<&KeyResult> {
        match self.selected_obj_row() {
            Some(ObjTreeRow::KeyResult { kr_id, .. }) => self.key_result(kr_id),
            _ => None,
        }
    }

    /// Objective id for the selected tree row (objective, KR, or aligned task).
    pub fn selected_objective_id(&self) -> Option<String> {
        match self.selected_obj_row()? {
            ObjTreeRow::Objective { id } => Some(id.clone()),
            ObjTreeRow::KeyResult { objective_id, .. } => Some(objective_id.clone()),
            ObjTreeRow::Task { objective_id, .. } => objective_id.clone(),
            ObjTreeRow::UnalignedHeader => None,
        }
    }

    /// The task the Inspector and task actions operate on for the active view.
    pub fn selected_task_id(&self) -> Option<String> {
        match self.active_view {
            ActiveView::Focus | ActiveView::Review => self
                .focus_item(self.focus_selected)
                .map(|item| item.task.id.clone()),
            ActiveView::Board => self
                .board_tasks
                .get(self.board_col)
                .and_then(|col| col.get(self.board_selected_row()))
                .map(|t| t.id.clone()),
            ActiveView::Inbox => self.selected_inbox().and_then(|i| i.linked_task_id.clone()),
            ActiveView::Objectives => match self.selected_obj_row() {
                Some(ObjTreeRow::Task { task_id, .. }) => Some(task_id.clone()),
                _ => None,
            },
        }
    }

    pub fn selected_task(&self) -> Option<Task> {
        let id = self.selected_task_id()?;
        self.find_task(&id).cloned()
    }

    fn open_blockers_of(&self, task_id: &str) -> Vec<String> {
        self.focus
            .blocked
            .iter()
            .find(|item| item.task.id == task_id)
            .map(|item| item.open_blockers.clone())
            .unwrap_or_default()
    }

    pub fn total_inbox_count(&self) -> usize {
        self.inbox_counts.values().sum()
    }

    /// `(icon, name)` for a plugin id, falling back gracefully for manual captures.
    pub fn plugin_label(&self, id: &str) -> (String, String) {
        if let Some(row) = self.plugin_rows.iter().find(|r| r.id == id) {
            return (row.glyph(self.ascii), row.name.clone());
        }
        if let Some(status) = self.plugins.get(id) {
            let row = PluginRow::from_status(status, 0, true);
            return (row.glyph(self.ascii), row.name);
        }
        match id {
            "" | "manual" => (
                if self.ascii { "[*]" } else { "✎" }.to_string(),
                "Manual".to_string(),
            ),
            other => (
                if self.ascii { "[?]" } else { "•" }.to_string(),
                other.to_string(),
            ),
        }
    }

    /// Plugin ids with untriaged inbox items, in registry order (chip order).
    pub fn inbox_chip_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .inbox_counts
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(id, _)| id.clone())
            .collect();
        if let Some(filter) = &self.inbox_filter {
            if !ids.contains(filter) {
                ids.push(filter.clone());
            }
        }
        ids.sort_by(|a, b| {
            self.plugin_order(a)
                .cmp(&self.plugin_order(b))
                .then_with(|| a.cmp(b))
        });
        ids
    }

    fn plugin_order(&self, id: &str) -> usize {
        self.plugins
            .list()
            .iter()
            .position(|s| plugin_status_id(s) == id)
            .unwrap_or(usize::MAX)
    }

    // ───────────────────────────── Navigation ─────────────────────────────

    pub fn set_view(&mut self, view: ActiveView) {
        if self.detail_editing {
            self.commit_detail_edit();
        }
        self.active_view = view;
        if self.pane_focus == PaneFocus::Sidebar {
            self.pane_focus = PaneFocus::Main;
        }
        self.selection.clear();
        let _ = self.dnd.cancel();
        self.sync_inspector();
    }

    /// Whether the Inspector drawer is open for the current view (ignoring terminal width).
    pub fn inspector_enabled(&self) -> bool {
        self.inspector_open
            .unwrap_or(self.active_view != ActiveView::Board)
    }

    /// Toggles the Inspector drawer (`i` key / clickable pill).
    pub fn toggle_inspector(&mut self) {
        let next = !self.inspector_enabled();
        self.inspector_open = Some(next);
        if !next && self.pane_focus == PaneFocus::Inspector {
            if self.detail_editing {
                self.commit_detail_edit();
            }
            self.pane_focus = PaneFocus::Main;
        }
    }

    /// `Tab` / `Shift+Tab`. The Inspector is always reachable: on narrow terminals it takes
    /// over the main pane while focused.
    pub fn cycle_pane(&mut self, forward: bool) {
        let mut order = Vec::with_capacity(3);
        if self.pane_rects.sidebar.width > 0 {
            order.push(PaneFocus::Sidebar);
        }
        order.push(PaneFocus::Main);
        order.push(PaneFocus::Inspector);
        let pos = order
            .iter()
            .position(|p| *p == self.pane_focus)
            .unwrap_or(0);
        let next = if forward {
            (pos + 1) % order.len()
        } else {
            (pos + order.len() - 1) % order.len()
        };
        self.pane_focus = order.get(next).copied().unwrap_or(PaneFocus::Main);
    }

    pub fn move_selection(&mut self, delta: isize) {
        match self.pane_focus {
            PaneFocus::Sidebar => {
                let next = step(self.active_view.index(), delta, ActiveView::ALL.len());
                self.set_view(ActiveView::from_index(next));
                self.pane_focus = PaneFocus::Sidebar;
                return;
            }
            PaneFocus::Inspector => {
                match self.inspector_tab {
                    InspectorTab::Steps => {
                        let len = self
                            .selected_task_detail
                            .as_ref()
                            .map_or(0, |d| d.subtasks.len());
                        self.selected_subtask = step(self.selected_subtask, delta, len);
                    }
                    InspectorTab::Details | InspectorTab::Log => {
                        self.inspector_scroll = self.inspector_scroll.saturating_add_signed(delta);
                    }
                }
                return;
            }
            PaneFocus::Main => {}
        }
        match self.active_view {
            ActiveView::Focus => {
                self.focus_selected = step(self.focus_selected, delta, self.focus_len());
            }
            ActiveView::Board => {
                let col = self.board_col.min(3);
                let len = self.board_tasks[col].len();
                self.board_row[col] = step(self.board_row[col], delta, len);
            }
            ActiveView::Inbox => {
                self.inbox_selected = step(self.inbox_selected, delta, self.inbox.len());
            }
            ActiveView::Review => {
                self.review_scroll = self.review_scroll.saturating_add_signed(delta);
            }
            ActiveView::Objectives => {
                self.obj_selected = step(self.obj_selected, delta, self.obj_rows.len());
            }
        }
        self.sync_inspector();
    }

    pub fn board_col_step(&mut self, delta: isize) {
        self.board_col = step(self.board_col, delta, 4);
        self.sync_inspector();
    }

    /// Selects `id` in every view that lists it (Focus, Board, Objectives).
    pub fn select_task(&mut self, id: &str) {
        if let Some(idx) =
            (0..self.focus_len()).find(|&i| self.focus_item(i).is_some_and(|it| it.task.id == id))
        {
            self.focus_selected = idx;
        }
        let mut found_col = None;
        for (col_idx, col) in self.board_tasks.iter().enumerate() {
            if let Some(row) = col.iter().position(|t| t.id == id) {
                self.board_row[col_idx] = row;
                found_col = Some(col_idx);
            }
        }
        if let (Some(col), ActiveView::Board) = (found_col, self.active_view) {
            self.board_col = col;
        }
        if let Some(row) = self
            .obj_rows
            .iter()
            .position(|r| matches!(r, ObjTreeRow::Task { task_id, .. } if task_id == id))
        {
            self.obj_selected = row;
        }
        self.sync_inspector();
    }

    pub fn shift_review_day(&mut self, delta: i64) {
        let next = self
            .review_day
            .checked_add_signed(Duration::days(delta))
            .unwrap_or(self.review_day);
        if next > today() {
            self.toasts
                .info("That's the future — nothing to review yet");
            return;
        }
        self.review_day = next;
        self.review_scroll = 0;
        self.reload_all();
    }

    pub fn toggle_fold(&mut self) {
        let key = match self.selected_obj_row() {
            Some(ObjTreeRow::Objective { id }) => id.clone(),
            Some(ObjTreeRow::UnalignedHeader) => UNALIGNED_KEY.to_string(),
            Some(ObjTreeRow::KeyResult { objective_id, .. })
            | Some(ObjTreeRow::Task {
                objective_id: Some(objective_id),
                ..
            }) => objective_id.clone(),
            Some(ObjTreeRow::Task {
                objective_id: None, ..
            }) => UNALIGNED_KEY.to_string(),
            None => return,
        };
        if !self.collapsed_objectives.remove(&key) {
            self.collapsed_objectives.insert(key.clone());
        }
        self.rebuild_obj_rows();
        if let Some(pos) = self.obj_rows.iter().position(|row| match row {
            ObjTreeRow::Objective { id } => *id == key,
            ObjTreeRow::UnalignedHeader => key == UNALIGNED_KEY,
            _ => false,
        }) {
            self.obj_selected = pos;
        }
        self.sync_inspector();
    }

    pub fn set_inbox_filter(&mut self, filter: Option<String>) {
        self.inbox_filter = filter;
        self.inbox_selected = 0;
        self.inbox_offset = 0;
        self.reload_all();
    }

    pub fn cycle_inbox_filter(&mut self) {
        let mut chips: Vec<Option<String>> = vec![None];
        chips.extend(self.inbox_chip_ids().into_iter().map(Some));
        let pos = chips
            .iter()
            .position(|c| *c == self.inbox_filter)
            .unwrap_or(0);
        let next = chips.get((pos + 1) % chips.len()).cloned().flatten();
        self.set_inbox_filter(next);
    }

    // ─────────────────────── One-keypress task mutations ───────────────────────

    pub fn set_selected_task_status(&mut self, status: TaskStatus) {
        let Some(task) = self.selected_task() else {
            self.toasts.info("Select a task first");
            return;
        };
        self.apply_task_status(&task, status);
    }

    /// Changes status immediately (no confirm) and pushes an undo entry. Completing a
    /// blocked task is allowed and only produces a friendly informational note.
    pub fn apply_task_status(&mut self, task: &Task, status: TaskStatus) {
        if task.status == status {
            self.toasts
                .info(format!("{} is already {}", task.id, status.label()));
            return;
        }
        let open_blockers = self.open_blockers_of(&task.id);
        match self.store.set_task_status(&task.id, status) {
            Ok(_) => {
                let verb = status_verb(status);
                self.undo_stack.push(UndoAction::RestoreTaskStatus {
                    task_id: task.id.clone(),
                    previous: task.status,
                    label: format!("{verb} {}", task.id),
                });
                if status == TaskStatus::Done && !open_blockers.is_empty() {
                    let noun = if open_blockers.len() == 1 {
                        "blocker"
                    } else {
                        "blockers"
                    };
                    self.toasts.info(format!(
                        "Completed {} (note: {noun} {} still open)",
                        task.id,
                        open_blockers.join(", ")
                    ));
                } else {
                    self.toasts
                        .success(format!("{verb} {} · u to undo", task.id));
                }
                self.reload_all();
            }
            Err(err) => self
                .toasts
                .error(format!("Couldn't update {}: {err:#}", task.id)),
        }
    }

    pub fn cycle_selected_priority(&mut self) {
        let Some(task) = self.selected_task() else {
            self.toasts.info("Select a task first");
            return;
        };
        let next = task.priority.cycle();
        let patch = TaskPatch {
            priority: Some(next),
            ..TaskPatch::default()
        };
        match self.store.update_task(&task.id, patch) {
            Ok(_) => {
                self.undo_stack.push(UndoAction::RestoreTaskPriority {
                    task_id: task.id.clone(),
                    previous: task.priority,
                    label: format!("priority {}", task.id),
                });
                self.toasts.success(format!(
                    "{} {} → {}",
                    task.id,
                    task.priority.as_str(),
                    next.as_str()
                ));
                self.reload_all();
            }
            Err(err) => self
                .toasts
                .error(format!("Couldn't change priority: {err:#}")),
        }
    }

    pub fn move_board_card(&mut self, forward: bool) {
        let Some(task) = self.selected_task() else {
            self.toasts.info("Select a card first");
            return;
        };
        let next = if forward {
            task.status.next_col()
        } else {
            task.status.prev_col()
        };
        if next == task.status {
            self.toasts
                .info(format!("{} is already in {}", task.id, next.label()));
            return;
        }
        self.apply_task_status(&task, next);
        self.board_col = next.col_index();
        self.select_task(&task.id);
    }

    /// Board drag-and-drop completion: moves `task_id` into column `col`.
    pub fn drop_task_to_column(&mut self, task_id: &str, col: usize) {
        let Some(task) = self.find_task(task_id).cloned() else {
            return;
        };
        let status = TaskStatus::from_col_index(col);
        if status == task.status {
            return;
        }
        self.apply_task_status(&task, status);
        self.board_col = col.min(3);
        self.select_task(task_id);
    }

    pub fn toggle_selected_subtask(&mut self) {
        let Some(step_item) = self
            .selected_task_detail
            .as_ref()
            .and_then(|d| d.subtasks.get(self.selected_subtask))
            .cloned()
        else {
            self.toasts.info("No steps yet — press n to add one");
            return;
        };
        match self.store.set_subtask_done(step_item.id, !step_item.done) {
            Ok(_) => {
                self.undo_stack.push(UndoAction::RestoreSubtaskDone {
                    subtask_id: step_item.id,
                    previous: step_item.done,
                    label: "step toggle".to_string(),
                });
                self.reload_all();
            }
            Err(err) => self.toasts.error(format!("Couldn't toggle step: {err:#}")),
        }
    }

    pub fn toggle_subtask_at(&mut self, idx: usize) {
        self.selected_subtask = idx;
        self.toggle_selected_subtask();
    }

    /// Pops the latest undo entry (a `Convert` pops its task + inbox pair together).
    pub fn undo(&mut self) {
        let Some(first) = self.undo_stack.pop() else {
            self.toasts.info("Nothing to undo");
            return;
        };
        let label = undo_label(&first).to_string();
        let mut batch = vec![first];
        if label.starts_with("Convert ") {
            while self
                .undo_stack
                .last()
                .is_some_and(|next| undo_label(next) == label)
            {
                if let Some(next) = self.undo_stack.pop() {
                    batch.push(next);
                }
            }
        }
        let errors: Vec<String> = batch
            .iter()
            .filter_map(|action| self.apply_undo(action).err())
            .map(|err| format!("{err:#}"))
            .collect();
        if errors.is_empty() {
            self.toasts.success(format!("Undid {label}"));
        } else {
            self.toasts
                .error(format!("Undo {label} failed: {}", errors.join("; ")));
        }
        self.reload_all();
    }

    fn apply_undo(&self, action: &UndoAction) -> Result<()> {
        match action {
            UndoAction::RestoreTaskStatus {
                task_id, previous, ..
            } => {
                self.store.set_task_status(task_id, *previous)?;
            }
            UndoAction::RestoreTaskPriority {
                task_id, previous, ..
            } => {
                let patch = TaskPatch {
                    priority: Some(*previous),
                    ..TaskPatch::default()
                };
                self.store.update_task(task_id, patch)?;
            }
            UndoAction::RestoreInboxStatus {
                inbox_id,
                previous,
                previous_linked,
                ..
            } => {
                self.store
                    .set_inbox_status(inbox_id, *previous, previous_linked.as_deref())?;
            }
            UndoAction::RestoreKrProgress {
                kr_id, previous, ..
            } => {
                self.store.set_kr_progress(kr_id, *previous)?;
            }
            UndoAction::RestoreSubtaskDone {
                subtask_id,
                previous,
                ..
            } => {
                self.store.set_subtask_done(*subtask_id, *previous)?;
            }
        }
        Ok(())
    }

    // ───────────────────────────── Inbox ─────────────────────────────

    pub fn convert_selected_inbox(&mut self) {
        match self.selected_inbox().map(|item| item.id.clone()) {
            Some(id) => self.convert_inbox_by_id(&id),
            None => self.toasts.info("Inbox zero — nothing to convert"),
        }
    }

    fn inbox_item_by_id(&mut self, id: &str) -> Option<InboxItem> {
        let item = self.inbox.iter().find(|item| item.id == id).cloned();
        if item.is_none() {
            self.toasts.info(format!("{id} is no longer in the Inbox"));
        }
        item
    }

    /// Converts exactly `id` (the Reader's item), whatever the list cursor points at.
    pub fn convert_inbox_by_id(&mut self, id: &str) {
        let Some(item) = self.inbox_item_by_id(id) else {
            return;
        };
        match self.store.convert_inbox_to_task(&item.id, None) {
            Ok(task) => {
                let label = format!("Convert {}", item.id);
                self.undo_stack.push(UndoAction::RestoreTaskStatus {
                    task_id: task.id.clone(),
                    previous: TaskStatus::Dropped,
                    label: label.clone(),
                });
                self.undo_stack.push(UndoAction::RestoreInboxStatus {
                    inbox_id: item.id.clone(),
                    previous: item.status,
                    previous_linked: item.linked_task_id.clone(),
                    label,
                });
                self.toasts
                    .success(format!("Converted {} → {} · u to undo", item.id, task.id));
                self.reload_all();
            }
            Err(err) => self
                .toasts
                .error(format!("Couldn't convert {}: {err:#}", item.id)),
        }
    }

    pub fn dismiss_selected_inbox(&mut self) {
        match self.selected_inbox().map(|item| item.id.clone()) {
            Some(id) => self.dismiss_inbox_by_id(&id),
            None => self.toasts.info("Inbox zero — nothing to dismiss"),
        }
    }

    /// Dismisses exactly `id` (the Reader's item), whatever the list cursor points at.
    pub fn dismiss_inbox_by_id(&mut self, id: &str) {
        let Some(item) = self.inbox_item_by_id(id) else {
            return;
        };
        match self
            .store
            .set_inbox_status(&item.id, InboxStatus::Dismissed, None)
        {
            Ok(_) => {
                self.undo_stack.push(UndoAction::RestoreInboxStatus {
                    inbox_id: item.id.clone(),
                    previous: item.status,
                    previous_linked: item.linked_task_id.clone(),
                    label: format!("Dismiss {}", item.id),
                });
                self.toasts
                    .success(format!("Dismissed {} · u to undo", item.id));
                self.reload_all();
            }
            Err(err) => self
                .toasts
                .error(format!("Couldn't dismiss {}: {err:#}", item.id)),
        }
    }

    pub fn open_link_modal(&mut self) {
        let Some(item) = self.selected_inbox() else {
            self.toasts.info("Select an inbox item to link");
            return;
        };
        let inbox_id = item.id.clone();
        let tasks: Vec<Task> = self.board_tasks[..2].iter().flatten().cloned().collect();
        if tasks.is_empty() {
            self.toasts
                .info("No open tasks yet — press c to convert this item instead");
            return;
        }
        self.modal = Some(ModalState::LinkInbox {
            inbox_id,
            tasks,
            selected: 0,
        });
    }

    pub fn link_inbox(&mut self, inbox_id: &str, task_id: &str) {
        let previous = self.inbox.iter().find(|i| i.id == inbox_id).cloned();
        match self.store.link_inbox_to_task(inbox_id, task_id) {
            Ok(_) => {
                if let Some(prev) = previous {
                    self.undo_stack.push(UndoAction::RestoreInboxStatus {
                        inbox_id: prev.id.clone(),
                        previous: prev.status,
                        previous_linked: prev.linked_task_id,
                        label: format!("Link {}", prev.id),
                    });
                }
                self.toasts
                    .success(format!("Linked {inbox_id} → {task_id} · u to undo"));
                self.reload_all();
            }
            Err(err) => self.toasts.error(format!("Couldn't link: {err:#}")),
        }
    }

    // ───────────────────────────── Objectives ─────────────────────────────

    pub fn adjust_selected_kr(&mut self, delta: i16) {
        let Some(kr) = self.selected_kr().cloned() else {
            self.toasts.info("Select a key result row first");
            return;
        };
        let next = u8::try_from((i16::from(kr.progress) + delta).clamp(0, 100)).unwrap_or(0);
        if next == kr.progress {
            self.toasts
                .info(format!("{} is already at {}%", kr.id, kr.progress));
            return;
        }
        self.set_kr_progress(&kr, next);
    }

    fn set_kr_progress(&mut self, kr: &KeyResult, progress: u8) {
        match self.store.set_kr_progress(&kr.id, progress) {
            Ok(_) => {
                self.undo_stack.push(UndoAction::RestoreKrProgress {
                    kr_id: kr.id.clone(),
                    previous: kr.progress,
                    label: format!("{} progress", kr.id),
                });
                self.toasts
                    .success(format!("{} {}% → {}%", kr.id, kr.progress, progress));
                self.reload_all();
            }
            Err(err) => self
                .toasts
                .error(format!("Couldn't update {}: {err:#}", kr.id)),
        }
    }

    // ───────────────────────────── Hard delete ─────────────────────────────

    /// Opens the ONLY confirmation modal in the app: permanent task/objective deletion.
    pub fn request_delete(&mut self) {
        if self.active_view == ActiveView::Objectives && self.pane_focus != PaneFocus::Inspector {
            let objective_id = match self.selected_obj_row() {
                Some(ObjTreeRow::Objective { id }) => Some(id.clone()),
                _ => None,
            };
            if let Some(id) = objective_id {
                let (title, krs) = self
                    .objective(&id)
                    .map(|o| (o.objective.title.clone(), o.key_results.len()))
                    .unwrap_or_default();
                let target = format!("{id} · {}", sanitize_terminal_inline(&title));
                let spec = ConfirmSpec::destructive(
                    "Delete objective",
                    format!("Permanently delete {id} and its key results? Aligned tasks stay."),
                )
                .with_blast_radius("Objective", target)
                .with_blast_radius("Key results", krs.to_string());
                self.modal = Some(ModalState::ConfirmDelete {
                    spec,
                    target: DeleteTarget::Objective(id),
                });
                return;
            }
        }
        let Some(task) = self.selected_task() else {
            self.toasts.info("Select a task or objective to delete");
            return;
        };
        let steps = self
            .selected_task_detail
            .as_ref()
            .filter(|d| d.task.id == task.id)
            .map_or(0, |d| d.subtasks.len());
        let spec = ConfirmSpec::destructive(
            "Delete task",
            format!(
                "Permanently delete {} with its steps, links and logs? This cannot be undone.",
                task.id
            ),
        )
        .with_blast_radius(
            "Task",
            format!("{} · {}", task.id, sanitize_terminal_inline(&task.title)),
        )
        .with_blast_radius("Status", task.status.label())
        .with_blast_radius("Steps", steps.to_string());
        self.modal = Some(ModalState::ConfirmDelete {
            spec,
            target: DeleteTarget::Task(task.id),
        });
    }

    pub fn perform_delete(&mut self, target: &DeleteTarget) {
        let id = target.id().to_string();
        // Undo entries pointing at rows that are about to vanish become stale.
        let mut gone: HashSet<String> = HashSet::from([id.clone()]);
        let mut gone_steps: HashSet<i64> = HashSet::new();
        match target {
            DeleteTarget::Task(_) => {
                if let Some(detail) = self.selected_task_detail.as_ref() {
                    if detail.task.id == id {
                        gone_steps.extend(detail.subtasks.iter().map(|s| s.id));
                    }
                }
            }
            DeleteTarget::Objective(_) => {
                if let Some(obj) = self.objective(&id) {
                    gone.extend(obj.key_results.iter().map(|kr| kr.id.clone()));
                }
            }
        }
        let result = match target {
            DeleteTarget::Task(task_id) => self.store.delete_task(task_id),
            DeleteTarget::Objective(objective_id) => self.store.delete_objective(objective_id),
        };
        match result {
            Ok(true) => {
                self.undo_stack
                    .retain(|action| !undo_refers_to(action, &gone, &gone_steps));
                self.toasts.success(format!("Deleted {id}"));
            }
            Ok(false) => self.toasts.info(format!("{id} was already gone")),
            Err(err) => self.toasts.error(format!("Couldn't delete {id}: {err:#}")),
        }
        self.reload_all();
    }

    // ───────────────────────────── Capture ─────────────────────────────

    /// Creates a task from KR/EN quick-add shorthand (`!P1 @내일 #ux ~45m ^O-002`).
    pub fn create_quick_task(&mut self, raw: &str) -> bool {
        let raw = raw.trim();
        if raw.is_empty() {
            self.toasts
                .info("Type a title first — e.g. Review PR !P1 @내일 ~30m");
            return false;
        }
        let mut new_task = parse_quick_add(raw, today()).into_new_task();
        if self.active_view == ActiveView::Board
            && self.board_col == TaskStatus::Started.col_index()
        {
            new_task.status = Some(TaskStatus::Started);
        }
        match self.store.create_task(new_task) {
            Ok(task) => {
                self.toasts
                    .success(format!("Added {} · {}", task.id, task.title));
                self.reload_all();
                self.select_task(&task.id);
                true
            }
            Err(err) => {
                self.toasts.error(format!("Couldn't add task: {err:#}"));
                false
            }
        }
    }

    pub fn open_quick_add(&mut self, prefill: &str) {
        self.modal = Some(ModalState::QuickAdd {
            input: prefill.to_string(),
            cursor: prefill.len(),
        });
    }

    pub fn open_search(&mut self) {
        self.modal = Some(ModalState::Search {
            query: String::new(),
            cursor: 0,
            hits: Vec::new(),
            selected: 0,
        });
    }

    /// Opens the fuzzy `Ctrl+K` Command Palette populated from [`WORKSTACK_ACTIONS`].
    pub fn open_command_palette(&mut self) {
        let scope = self.scope();
        let mut entries = Vec::new();
        let mut actions = Vec::new();
        let mut seen: HashSet<(ActionId, &'static str)> = HashSet::new();
        for desc in WORKSTACK_ACTIONS {
            if matches!(
                desc.id,
                ActionId::CommandPalette
                    | ActionId::MoveDown
                    | ActionId::MoveUp
                    | ActionId::PageDown
                    | ActionId::PageUp
                    | ActionId::Back
                    | ActionId::LaunchApp(_)
            ) {
                continue;
            }
            if !seen.insert((desc.id, desc.label)) {
                continue;
            }
            let in_scope = desc.scopes.is_empty() || desc.scopes.contains(&scope);
            let shortcut = if desc.leader.is_some() {
                desc.keys.join(" ")
            } else {
                desc.keys
                    .iter()
                    .copied()
                    .filter(|k| !self.ascii || k.is_ascii())
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let priority = if in_scope {
                100 - i32::from(desc.priority.min(99))
            } else {
                -i32::from(desc.priority)
            };
            entries.push(
                PaletteEntry::new(desc.label, shortcut)
                    .with_detail(desc.group)
                    .with_priority(priority),
            );
            actions.push(desc.id);
        }
        let palette =
            PaletteState::new("Commands", entries).with_placeholder("Type a command or shortcut…");
        self.modal = Some(ModalState::CommandPalette {
            state: Box::new(palette),
            actions,
        });
    }

    pub fn search_hits(&mut self, query: &str) -> Vec<SearchHit> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        match self.store.search(query, SEARCH_LIMIT) {
            Ok(hits) => hits,
            Err(err) => {
                self.toasts.error(format!("Search failed: {err:#}"));
                Vec::new()
            }
        }
    }

    /// Jumps to the view that owns a search hit and selects it.
    pub fn jump_to_hit(&mut self, hit: &SearchHit) {
        let id = hit.id.as_str();
        let kind = hit.kind.to_ascii_lowercase();
        if id.starts_with("T-") || kind == "task" {
            let in_focus = (0..self.focus_len())
                .any(|i| self.focus_item(i).is_some_and(|it| it.task.id == id));
            self.set_view(if in_focus {
                ActiveView::Focus
            } else {
                ActiveView::Board
            });
            self.select_task(id);
        } else if id.starts_with("O-") || id.starts_with("KR-") || kind == "objective" {
            self.set_view(ActiveView::Objectives);
            self.collapsed_objectives.clear();
            self.rebuild_obj_rows();
            if let Some(pos) = self.obj_rows.iter().position(|row| match row {
                ObjTreeRow::Objective { id: oid } => oid == id,
                ObjTreeRow::KeyResult { kr_id, .. } => kr_id == id,
                _ => false,
            }) {
                self.obj_selected = pos;
            }
            self.sync_inspector();
        } else if id.starts_with("C-") || kind == "inbox" {
            self.inbox_filter = None;
            self.reload_all();
            self.set_view(ActiveView::Inbox);
            if let Some(pos) = self.inbox.iter().position(|i| i.id == id) {
                self.inbox_selected = pos;
            }
            self.sync_inspector();
        } else {
            if kind == "worklog" {
                if let Some(day) = id.parse::<i64>().ok().and_then(|wid| self.worklog_day(wid)) {
                    self.review_day = day;
                    self.review_scroll = 0;
                }
            }
            self.set_view(ActiveView::Review);
            self.reload_all();
        }
    }

    /// Day a worklog entry belongs to (search hits only carry the entry id).
    fn worklog_day(&mut self, id: i64) -> Option<NaiveDate> {
        let entries = match self
            .store
            .list_worklogs_range("0001-01-01", &fmt_day(today()))
        {
            Ok(entries) => entries,
            Err(err) => {
                self.toasts
                    .error(format!("Couldn't open that log: {err:#}"));
                return None;
            }
        };
        let entry = entries.into_iter().find(|entry| entry.id == id)?;
        NaiveDate::parse_from_str(&entry.day, "%Y-%m-%d").ok()
    }

    pub fn open_prompt(&mut self, kind: PromptKind) {
        let (title, placeholder, input, target) = match kind {
            PromptKind::Checkin => (
                "Check-in".to_string(),
                format!("Arrival time, e.g. {} — Enter logs now", now_hhmm()),
                String::new(),
                None,
            ),
            PromptKind::Worklog => (
                "Log work".to_string(),
                "What did you do? (~30m adds minutes)".to_string(),
                String::new(),
                self.selected_task_id(),
            ),
            PromptKind::Checkpoint => {
                let Some(id) = self
                    .selected_task_id()
                    .or_else(|| self.first_started_task())
                else {
                    self.toasts.info("Select a task to checkpoint");
                    return;
                };
                (
                    format!("Checkpoint {id}"),
                    "Summary | done: a, b | next: c | blockers: d".to_string(),
                    String::new(),
                    Some(id),
                )
            }
            PromptKind::NewSubtask => {
                let Some(id) = self.selected_task_id() else {
                    self.toasts.info("Select a task to add a step to");
                    return;
                };
                (
                    format!("New step for {id}"),
                    "Step title".to_string(),
                    String::new(),
                    Some(id),
                )
            }
            PromptKind::NewObjective => (
                format!("New objective · {}", current_quarter(today())),
                "Objective title, e.g. Ship WorkStack v0.2".to_string(),
                String::new(),
                None,
            ),
            PromptKind::NewKeyResult => {
                let Some(id) = self.selected_objective_id() else {
                    self.toasts
                        .info("Select an objective first (N creates one)");
                    return;
                };
                (
                    format!("New key result for {id}"),
                    "Title | target, e.g. Ship 3 apps | 3 releases".to_string(),
                    String::new(),
                    Some(id),
                )
            }
            PromptKind::SetKrExact => {
                let Some(kr) = self.selected_kr() else {
                    self.toasts.info("Select a key result row first");
                    return;
                };
                (
                    format!("Set {} progress", kr.id),
                    "0-100".to_string(),
                    kr.progress.to_string(),
                    Some(kr.id.clone()),
                )
            }
            PromptKind::ManualInbox => (
                "Capture to inbox".to_string(),
                "Title | optional summary | https://link".to_string(),
                String::new(),
                None,
            ),
        };
        let cursor = input.len();
        self.modal = Some(ModalState::Prompt {
            kind,
            title,
            placeholder,
            input,
            cursor,
            target,
        });
    }

    fn first_started_task(&self) -> Option<String> {
        self.focus
            .queue
            .iter()
            .find(|i| i.task.status == TaskStatus::Started)
            .map(|i| i.task.id.clone())
    }

    /// Submits a prompt; returns `true` when the modal should close.
    pub fn submit_prompt(&mut self, kind: PromptKind, input: &str, target: Option<&str>) -> bool {
        let text = input.trim();
        let day = self.action_day();
        let needs_text = !matches!(kind, PromptKind::Checkin);
        if needs_text && text.is_empty() {
            self.toasts.info("Type something first (Esc cancels)");
            return false;
        }
        let result: Result<String> = match kind {
            PromptKind::Checkin => {
                let time = if text.is_empty() {
                    now_hhmm()
                } else {
                    text.to_string()
                };
                self.store
                    .add_checkin(&day, &time)
                    .map(|_| format!("Checked in at {time}"))
            }
            PromptKind::Worklog => {
                let (body, minutes) = split_minutes(text);
                self.store
                    .add_worklog(&day, target, minutes, &body)
                    .map(|_| match minutes {
                        Some(m) => format!("Logged {m}m"),
                        None => "Logged work".to_string(),
                    })
            }
            PromptKind::Checkpoint => match target {
                Some(task_id) => {
                    let (summary, meta) = parse_checkpoint(text);
                    self.store
                        .add_checkpoint(&day, task_id, &summary, meta)
                        .map(|_| format!("Checkpoint saved for {task_id}"))
                }
                None => Err(anyhow!("no task selected")),
            },
            PromptKind::NewSubtask => match target {
                Some(task_id) => self
                    .store
                    .add_subtask(task_id, text)
                    .map(|_| format!("Added step to {task_id}")),
                None => Err(anyhow!("no task selected")),
            },
            PromptKind::NewObjective => self
                .store
                .create_objective(&current_quarter(today()), text)
                .map(|o| format!("Created {} · {}", o.id, o.title)),
            PromptKind::NewKeyResult => match target {
                Some(objective_id) => {
                    let (title, goal) = text.split_once('|').unwrap_or((text, ""));
                    self.store
                        .add_key_result(objective_id, title.trim(), goal.trim())
                        .map(|kr| format!("Added {} to {objective_id}", kr.id))
                }
                None => Err(anyhow!("no objective selected")),
            },
            PromptKind::SetKrExact => {
                let value = text
                    .trim_end_matches('%')
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .filter(|v| *v <= 100);
                let kr = target.and_then(|id| self.key_result(id).cloned());
                return match (value, kr) {
                    (Some(value), Some(kr)) => {
                        if value != kr.progress {
                            self.set_kr_progress(&kr, value);
                        }
                        true
                    }
                    (None, _) => {
                        self.toasts.info("Enter a whole number from 0 to 100");
                        false
                    }
                    (Some(_), None) => {
                        self.toasts.info("That key result no longer exists");
                        true
                    }
                };
            }
            PromptKind::ManualInbox => {
                let (title, summary, url) = parse_manual_inbox(text);
                self.store
                    .add_manual_inbox(&title, &summary, url.as_deref())
                    .map(|item| format!("Captured {}", item.id))
            }
        };
        match result {
            Ok(message) => {
                self.toasts.success(message);
                self.reload_all();
                true
            }
            Err(err) => {
                self.toasts.error(format!("Couldn't save: {err:#}"));
                false
            }
        }
    }

    /// Day used for check-ins/logs: the Review day when reviewing, otherwise today.
    pub fn action_day(&self) -> String {
        if self.active_view == ActiveView::Review {
            fmt_day(self.review_day)
        } else {
            fmt_day(today())
        }
    }

    // ───────────────────────────── Inline detail editor ─────────────────────────────

    pub fn begin_detail_edit(&mut self) {
        let Some(detail) = &self.selected_task_detail else {
            self.toasts.info("Select a task to edit its details");
            return;
        };
        self.detail_baseline_task_id = detail.task.id.clone();
        self.detail_baseline_text = detail.task.detail.clone();
        self.detail_baseline_updated_at = detail.task.updated_at.clone();
        self.detail_draft = detail.task.detail.clone();
        self.detail_cursor = self.detail_draft.len();
        self.detail_editing = true;
        self.detail_save_failed = false;
        self.inspector_open = Some(true);
        self.pane_focus = PaneFocus::Inspector;
        self.inspector_tab = InspectorTab::Details;
    }

    /// Saves the inline draft (Esc / Ctrl+S / click-away all save). An unchanged draft writes
    /// nothing, so it never reverts an edit made elsewhere meanwhile. The save is refused when
    /// the task changed or vanished since editing began; the editor then stays open with the
    /// draft intact.
    pub fn commit_detail_edit(&mut self) {
        if !self.detail_editing {
            return;
        }
        if self.detail_draft == self.detail_baseline_text {
            self.end_detail_edit();
            return;
        }
        let id = self.detail_baseline_task_id.clone();
        let patch = TaskPatch {
            detail: Some(self.detail_draft.clone()),
            ..TaskPatch::default()
        };
        let expected = Some(self.detail_baseline_updated_at.as_str());
        match self.store.update_task_checked(&id, patch, expected) {
            Ok(_) => {
                self.end_detail_edit();
                self.toasts.success(format!("Saved details for {id}"));
                self.reload_all();
            }
            Err(err) => self.toasts.error(format!(
                "Couldn't save details for {id}: {err:#} (draft kept · Esc to discard · Ctrl+S to retry)"
            )),
        }
    }

    pub fn end_detail_edit(&mut self) {
        self.detail_editing = false;
        self.detail_save_failed = false;
        self.detail_cursor = 0;
        self.detail_draft.clear();
    }

    // ───────────────────────────── Modals ─────────────────────────────

    pub fn open_workspace_picker(&mut self) {
        let mut workspaces = list_workspaces();
        if !workspaces.contains(&self.workspace) {
            workspaces.insert(0, self.workspace.clone());
        }
        let selected = workspaces
            .iter()
            .position(|w| *w == self.workspace)
            .unwrap_or(0);
        self.modal = Some(ModalState::WorkspacePicker {
            workspaces,
            selected,
            creating: false,
            new_name: String::new(),
            new_cursor: 0,
        });
    }

    pub fn open_theme_picker(&mut self) {
        let catalog = discover_app_themes(&config_dir());
        let picker = ThemePickerState::new(catalog, &self.theme.theme_id);
        self.modal = Some(ModalState::ThemePicker {
            state: Box::new(picker),
            layout: ThemePickerLayout::default(),
            original: Box::new(self.theme.clone()),
        });
    }

    /// Persists the chosen theme id into `config.toml`.
    pub fn persist_theme(&mut self, id: &str) {
        self.config.theme = Some(id.to_string());
        match self.config.save() {
            Ok(()) => self.toasts.success(format!("Theme set to {id}")),
            Err(err) => self
                .toasts
                .warn(format!("Theme applied but not saved: {err:#}")),
        }
    }

    // ───────────────────────────── Apps & links ─────────────────────────────

    pub fn request_pull(&mut self, only: Option<String>) {
        if self.demo {
            self.toasts.info("Pull is disabled in --demo mode");
            return;
        }
        if self.plugin_pull_in_flight {
            self.toasts.info("Already pulling app inboxes…");
            return;
        }
        let what = only
            .as_deref()
            .map_or_else(|| "all apps".to_string(), |id| self.plugin_label(id).1);
        self.pending_pull = Some(only);
        self.plugin_pull_in_flight = true;
        self.toasts.info(format!("Pulling {what}…"));
    }

    /// Applies a finished background pull (fresh registry statuses + new inbox counts) and
    /// reports failures instead of a green "up to date".
    pub fn finish_pull(
        &mut self,
        registry: PluginRegistry,
        reports: &[PullReport],
        only: Option<String>,
    ) {
        let before = self.total_inbox_count();
        self.plugins = registry;
        self.plugin_pull_in_flight = false;
        // Pulled items may have changed upstream: the next Reader open fetches them again.
        self.reader_cache.clear();
        self.reload_all();
        let added = self.total_inbox_count().saturating_sub(before);
        let what = only
            .as_deref()
            .map_or_else(|| "apps".to_string(), |id| self.plugin_label(id).1);
        let failed: Vec<&PullReport> = reports.iter().filter(|r| !r.is_ok() && !r.muted).collect();
        let muted: Vec<&PullReport> = reports.iter().filter(|r| !r.is_ok() && r.muted).collect();
        if !failed.is_empty() {
            let detail: Vec<String> = failed.iter().map(|r| r.summary_line()).collect();
            let new = if added > 0 {
                format!(" · {added} new in Inbox")
            } else {
                String::new()
            };
            self.toasts
                .error(format!("Pull failed · {}{new}", detail.join("; ")));
        } else if reports.is_empty() {
            self.toasts
                .info(format!("No installed {what} to pull from yet"));
        } else if added > 0 {
            self.toasts
                .success(format!("Pulled {what} · {added} new in Inbox"));
        } else if let Some(first) = muted.first() {
            let ids: Vec<&str> = muted.iter().map(|r| r.plugin_id.as_str()).collect();
            let reason = first.error.as_deref().unwrap_or("needs attention");
            self.toasts
                .warn(format!("{} not pulled · {reason}", ids.join(", ")));
        } else {
            self.toasts
                .success(format!("Pulled {what} · inbox up to date"));
        }
    }

    /// Opens an app's own TUI (rail slot `6..9`) with the terminal handed over.
    pub fn launch_plugin(&mut self, idx: usize) {
        let Some(row) = self.plugin_rows.get(idx).cloned() else {
            self.toasts.info(format!("No app in slot {}", idx + 6));
            return;
        };
        let command = self
            .plugins
            .get(&row.id)
            .and_then(|status| PluginRegistry::tui_command(&status.manifest));
        match command {
            Some(_) if self.demo => self.toasts.info(DEMO_NO_EXTERNAL),
            Some((program, args)) => {
                self.pending_handoff = Some(PendingHandoff {
                    plugin_id: row.id,
                    label: row.name,
                    program,
                    args,
                });
            }
            None => self.toasts.info(format!("{} has no TUI to open", row.name)),
        }
    }

    /// Explicit `o` / `[App]` handoff on a task: native app TUI when available, else OS browser.
    pub fn open_task_source(&mut self, task: &Task) -> bool {
        self.open_source(
            task.source_plugin.as_deref(),
            task.source_ref.as_deref(),
            task.source_url.as_deref(),
            &task.id,
        )
    }

    /// Explicit `o` / `[App]` handoff on an inbox item: native app TUI when available, else URL.
    pub fn open_inbox_item(&mut self, item: &InboxItem) -> bool {
        self.open_source(
            Some(&item.plugin_id),
            Some(&item.source_ref),
            item.source_url.as_deref(),
            &item.id,
        )
    }

    /// `Enter` / double-click on an inbox item: opens the in-app Reader overlay immediately
    /// with the cached summary, then enriches with `read_item` in the background if available.
    pub fn open_inbox_reader(&mut self, item: &InboxItem) {
        let (_, app_name) = self.plugin_label(&item.plugin_id);
        let dot = if self.ascii { "*" } else { "●" };
        let mut meta_parts = vec![
            format!("{dot} {app_name}"),
            item.id.clone(),
            item.status.as_str().to_string(),
        ];
        if !item.source_ref.trim().is_empty() && item.source_ref != item.title {
            meta_parts.push(item.source_ref.clone());
        }
        let meta = meta_parts.join(self.sep());
        let fallback_body = if item.summary.trim().is_empty() {
            "No saved summary yet.".to_string()
        } else {
            item.summary.clone()
        };

        let (body, loading, note, request_id) = self.resolve_reader_content(
            Some(&item.plugin_id),
            Some(&item.source_ref),
            fallback_body,
        );

        let plugin_id = self.app_plugin_id(Some(&item.plugin_id));
        self.modal = Some(ModalState::Reader(Box::new(ReaderState {
            target: ReaderTarget::Inbox(item.id.clone()),
            item_id: item.id.clone(),
            title: item.title.clone(),
            plugin_id,
            source_ref: (!item.source_ref.trim().is_empty()).then(|| item.source_ref.clone()),
            source_url: item.source_url.clone(),
            meta,
            body,
            loading,
            note,
            request_id,
            scroll: 0,
            rendered: ReaderLines::default(),
        })));
    }

    /// Plugin id worth an `[o Open App]` button: registered apps only (never `manual`).
    pub fn app_plugin_id(&self, plugin_id: Option<&str>) -> Option<String> {
        plugin_id
            .filter(|pid| self.plugins.get(pid).is_some())
            .map(str::to_string)
    }

    /// Inline separator honouring `--no-nerd-fonts` ASCII mode.
    pub const fn sep(&self) -> &'static str {
        if self.ascii {
            " | "
        } else {
            " · "
        }
    }

    /// `Enter` / double-click on a task: opens the in-app Reader overlay with the task's
    /// Markdown details (and fetches linked plugin content in the background if detail is empty).
    pub fn open_task_reader(&mut self, task: &Task) {
        let mut meta_parts = vec![
            task.id.clone(),
            task.status.label().to_string(),
            task.priority.as_str().to_string(),
        ];
        if let Some(due) = task.due.as_deref() {
            meta_parts.push(format!("due {due}"));
        }
        if let Some(pid) = task.source_plugin.as_deref() {
            let (_, name) = self.plugin_label(pid);
            let dot = if self.ascii { "*" } else { "●" };
            meta_parts.push(format!("{dot} {name}"));
        }
        let meta = meta_parts.join(self.sep());

        let mut sections = Vec::new();
        if !task.detail.trim().is_empty() {
            sections.push(task.detail.trim().to_string());
        }
        if let Some(detail) = self
            .selected_task_detail
            .as_ref()
            .filter(|d| d.task.id == task.id)
        {
            if !detail.subtasks.is_empty() {
                let mut steps = String::from("## Steps\n");
                for step in &detail.subtasks {
                    let mark = if step.done { "x" } else { " " };
                    steps.push_str(&format!("- [{mark}] {}\n", step.title));
                }
                sections.push(steps.trim_end().to_string());
            }
        }
        let has_local_detail = !task.detail.trim().is_empty();
        let fallback_body = if sections.is_empty() {
            "No details yet. Press `e` to write Markdown notes.".to_string()
        } else {
            sections.join("\n\n")
        };

        let (body, loading, note, request_id) = if !has_local_detail && task.source_plugin.is_some()
        {
            self.resolve_reader_content(
                task.source_plugin.as_deref(),
                task.source_ref.as_deref(),
                fallback_body,
            )
        } else {
            (fallback_body, false, None, 0)
        };

        let plugin_id = self.app_plugin_id(task.source_plugin.as_deref());
        self.modal = Some(ModalState::Reader(Box::new(ReaderState {
            target: ReaderTarget::Task(task.id.clone()),
            item_id: task.id.clone(),
            title: task.title.clone(),
            plugin_id,
            source_ref: task.source_ref.clone(),
            source_url: task.source_url.clone(),
            meta,
            body,
            loading,
            note,
            request_id,
            scroll: 0,
            rendered: ReaderLines::default(),
        })));
    }

    fn resolve_reader_content(
        &mut self,
        plugin_id: Option<&str>,
        source_ref: Option<&str>,
        fallback_body: String,
    ) -> (String, bool, Option<String>, u64) {
        let (Some(pid), Some(sref)) = (
            plugin_id,
            source_ref.map(str::trim).filter(|s| !s.is_empty()),
        ) else {
            return (fallback_body, false, None, 0);
        };
        let key = (pid.to_string(), sref.to_string());
        if let Some(cached) = self.reader_cache.get(&key) {
            return (cached.clone(), false, None, 0);
        }
        let Some(status) = self.plugins.get(pid) else {
            return (fallback_body, false, None, 0);
        };
        if !status.enabled || !status.installed {
            let why = if status.enabled {
                "isn't installed on PATH"
            } else {
                "is disabled"
            };
            let note = format!("{} {why}; showing saved preview", status.manifest.name);
            return (fallback_body, false, Some(note), 0);
        }
        // `--demo` reads the saved preview: no plugin CLI runs.
        if self.demo || PluginRegistry::read_item_command(&status.manifest, sref).is_none() {
            return (fallback_body, false, None, 0);
        }
        self.reader_request_seq = self.reader_request_seq.wrapping_add(1).max(1);
        let request_id = self.reader_request_seq;
        self.reader_in_flight = true;
        self.pending_read = Some(PendingRead {
            request_id,
            plugin_id: status.manifest.id.clone(),
            source_ref: sref.to_string(),
            label: status.manifest.name.clone(),
        });
        (fallback_body, true, None, request_id)
    }

    /// Applies the result of a background in-app reader fetch.
    pub fn finish_read(
        &mut self,
        request_id: u64,
        plugin_id: String,
        source_ref: String,
        result: std::result::Result<String, String>,
    ) {
        if request_id == self.reader_request_seq {
            self.reader_in_flight = false;
        }
        match result {
            Ok(content) => {
                self.reader_cache
                    .insert((plugin_id, source_ref), content.clone());
                if let Some(ModalState::Reader(reader)) = self.modal.as_mut() {
                    if reader.request_id == request_id {
                        reader.body = content;
                        reader.loading = false;
                        reader.note = None;
                    }
                }
            }
            Err(reason) => {
                if let Some(ModalState::Reader(reader)) = self.modal.as_mut() {
                    if reader.request_id == request_id {
                        reader.loading = false;
                        reader.note = Some(format!("Showing saved summary · {reason}"));
                    }
                }
            }
        }
    }

    /// Explicit `O`: opens the selected item's external web URL in the OS browser.
    pub fn open_selected_url(&mut self) -> bool {
        let inspector = self.pane_focus == PaneFocus::Inspector;
        let (url, label) = if self.active_view == ActiveView::Inbox
            && !(inspector && self.selected_task_detail.is_some())
        {
            match self.selected_inbox() {
                Some(item) => (item.source_url.clone(), item.id.clone()),
                None => {
                    self.toasts.info("Select an item to open its web URL");
                    return false;
                }
            }
        } else {
            match self.selected_task() {
                Some(task) => (task.source_url.clone(), task.id.clone()),
                None => {
                    self.toasts.info("Select an item to open its web URL");
                    return false;
                }
            }
        };
        match url.as_deref().filter(|u| is_openable_url(u)) {
            Some(valid) => {
                self.open_url(valid);
                true
            }
            None => {
                self.toasts.info(format!("{label} has no web URL to open"));
                false
            }
        }
    }

    fn open_source(
        &mut self,
        plugin: Option<&str>,
        source_ref: Option<&str>,
        url: Option<&str>,
        label: &str,
    ) -> bool {
        if self.demo {
            self.toasts.info(DEMO_NO_EXTERNAL);
            return false;
        }
        // Built-in BiteFoundry apps launch their interactive TUI (`tui_command`); custom
        // plugins honor `open_item` first, then fall back to `tui_command`.
        let native = plugin
            .and_then(|pid| self.plugins.get(pid))
            .and_then(|status| {
                let (program, args) = if status.builtin {
                    PluginRegistry::tui_command(&status.manifest)?
                } else {
                    source_ref
                        .and_then(|sref| PluginRegistry::open_item_command(&status.manifest, sref))
                        .or_else(|| PluginRegistry::tui_command(&status.manifest))?
                };
                Some((
                    PluginRow::from_status(status, 0, status.enabled),
                    program,
                    args,
                ))
            });
        let url = url.filter(|u| is_openable_url(u));
        if let Some((row, program, args)) = native {
            if row.enabled && row.installed {
                self.pending_handoff = Some(PendingHandoff {
                    plugin_id: row.id,
                    label: format!("{} · {label}", row.name),
                    program,
                    args,
                });
                return true;
            }
            if url.is_none() {
                let why = if row.enabled {
                    "isn't installed on PATH"
                } else {
                    "is disabled"
                };
                self.toasts.info(format!("{} {why}", row.name));
                return false;
            }
        }
        if let Some(url) = url {
            self.open_url(url);
            return true;
        }
        self.toasts
            .info(format!("{label} has no source link to open"));
        false
    }

    pub fn open_url(&mut self, url: &str) {
        if !is_openable_url(url) {
            self.toasts.warn("That link can't be opened safely");
            return;
        }
        match open::that(url) {
            Ok(()) => self.toasts.success(format!(
                "Opened {}",
                bitefoundry_tui_chrome::truncate_width(url, 48)
            )),
            Err(err) => self.toasts.error(format!("Couldn't open link: {err}")),
        }
    }

    // ───────────────────────────── Clipboard ─────────────────────────────

    /// Yank chords (`yi` `yt` `yc` `yr`) and Review `r` Copy MD.
    pub fn yank(&mut self, what: ActionId) {
        match what {
            ActionId::YankId | ActionId::YankTitle => {
                let picked = match (self.selected_task(), self.selected_inbox()) {
                    (Some(task), _) => Some((task.id, task.title)),
                    (None, Some(item)) if self.active_view == ActiveView::Inbox => {
                        Some((item.id.clone(), item.title.clone()))
                    }
                    _ => None,
                };
                let Some((id, title)) = picked else {
                    self.toasts.info("Nothing selected to yank");
                    return;
                };
                if what == ActionId::YankId {
                    self.copy_to_clipboard(&id, &id);
                } else {
                    self.copy_to_clipboard(&title, &format!("title of {id}"));
                }
            }
            ActionId::YankContext => {
                let Some(id) = self.selected_task_id() else {
                    self.toasts.info("Select a task to yank its AI context");
                    return;
                };
                match build_task_context(&self.store, &id) {
                    Ok(ctx) => {
                        let md = render_task_context_markdown(&ctx);
                        self.copy_to_clipboard(&md, &format!("{id} context Markdown"));
                    }
                    Err(err) => self
                        .toasts
                        .error(format!("Couldn't build context: {err:#}")),
                }
            }
            ActionId::YankReport => {
                let md = render_weekly_markdown(&self.weekly);
                self.copy_to_clipboard(&md, "weekly report Markdown");
            }
            ActionId::CopyReport => {
                let md = render_daily_markdown(&self.day_review);
                let label = format!("{} review Markdown", self.day_review.day);
                self.copy_to_clipboard(&md, &label);
            }
            _ => {}
        }
    }

    /// Copies via the native clipboard (`arboard`), falling back to OSC 52 (also used
    /// over SSH so the text lands on the local machine).
    pub fn copy_to_clipboard(&mut self, text: &str, what: &str) {
        if text.is_empty() {
            self.toasts.info("Nothing to copy");
            return;
        }
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        let native_ok = self
            .clipboard
            .as_mut()
            .is_some_and(|cb| cb.set_text(text).is_ok());
        let remote =
            std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
        if !native_ok || remote {
            self.pending_osc52 = Some(encode_osc52_auto(text));
        }
        self.toasts.success(format!("Copied {what}"));
    }
}

// ───────────────────────────── Helpers ─────────────────────────────

pub fn today() -> NaiveDate {
    Local::now().date_naive()
}

pub fn fmt_day(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

pub fn now_hhmm() -> String {
    Local::now().format("%H:%M").to_string()
}

pub fn current_quarter(day: NaiveDate) -> String {
    format!("{}-Q{}", day.year(), day.month0() / 3 + 1)
}

fn clamp_idx(idx: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        idx.min(len - 1)
    }
}

fn step(idx: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        idx.saturating_add_signed(delta).min(len - 1)
    }
}

const fn status_verb(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Open => "Reopened",
        TaskStatus::Started => "Started",
        TaskStatus::Done => "Completed",
        TaskStatus::Dropped => "Dropped",
    }
}

fn undo_label(action: &UndoAction) -> &str {
    match action {
        UndoAction::RestoreTaskStatus { label, .. }
        | UndoAction::RestoreTaskPriority { label, .. }
        | UndoAction::RestoreInboxStatus { label, .. }
        | UndoAction::RestoreKrProgress { label, .. }
        | UndoAction::RestoreSubtaskDone { label, .. } => label,
    }
}

fn undo_refers_to(action: &UndoAction, ids: &HashSet<String>, steps: &HashSet<i64>) -> bool {
    match action {
        UndoAction::RestoreTaskStatus { task_id, .. }
        | UndoAction::RestoreTaskPriority { task_id, .. } => ids.contains(task_id),
        UndoAction::RestoreKrProgress { kr_id, .. } => ids.contains(kr_id),
        UndoAction::RestoreSubtaskDone { subtask_id, .. } => steps.contains(subtask_id),
        UndoAction::RestoreInboxStatus { .. } => false,
    }
}

fn empty_focus(day: &str) -> FocusBoard {
    FocusBoard {
        day: day.to_string(),
        queue: Vec::new(),
        blocked: Vec::new(),
        today_checkin: None,
        completed_today: 0,
    }
}

fn empty_day_review(day: &str) -> DayReview {
    DayReview {
        day: day.to_string(),
        checkin: None,
        completed_tasks: Vec::new(),
        started_tasks: Vec::new(),
        worklogs: Vec::new(),
        total_minutes: 0,
    }
}

fn empty_weekly(end: NaiveDate) -> WeeklySummary {
    let start = end.checked_sub_signed(Duration::days(6)).unwrap_or(end);
    WeeklySummary {
        start_day: fmt_day(start),
        end_day: fmt_day(end),
        days: Vec::new(),
        completed_tasks: Vec::new(),
        worklogs: Vec::new(),
        objectives: Vec::new(),
        total_minutes: 0,
        checkins_count: 0,
    }
}

/// Splits `~30m` / `~1.5h` estimate tokens out of a worklog line.
fn split_minutes(text: &str) -> (String, Option<i64>) {
    let mut minutes = None;
    let mut words = Vec::new();
    for token in text.split_whitespace() {
        if token.starts_with('~') {
            if let Some(m) = parse_quick_add(token, today()).estimate_minutes {
                minutes = Some(minutes.unwrap_or(0) + m);
                continue;
            }
        }
        words.push(token);
    }
    let body = if words.is_empty() {
        text.to_string()
    } else {
        words.join(" ")
    };
    (body, minutes)
}

/// Parses `Summary | done: a, b | next: c | blockers: d` (KR keys `완료/다음/막힘` too).
fn parse_checkpoint(raw: &str) -> (String, CheckpointMeta) {
    let mut meta = CheckpointMeta::default();
    let mut parts = raw.split('|');
    let mut summary = parts.next().unwrap_or_default().trim().to_string();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once(':').unwrap_or(("", part));
        let items: Vec<String> = value
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        match key.trim().to_lowercase().as_str() {
            "done" | "완료" => meta.done.extend(items),
            "next" | "다음" => meta.next.extend(items),
            "blocker" | "blockers" | "blocked" | "막힘" => meta.blockers.extend(items),
            _ => {
                if !summary.is_empty() {
                    summary.push_str(" · ");
                }
                summary.push_str(part);
            }
        }
    }
    (summary, meta)
}

/// Parses `Title | summary | https://link` (a bare URL anywhere also works).
fn parse_manual_inbox(raw: &str) -> (String, String, Option<String>) {
    let mut parts = raw.split('|').map(str::trim);
    let head = parts.next().unwrap_or_default();
    let mut url: Option<String> = None;
    let mut summary = Vec::new();
    for part in parts {
        if url.is_none() && part.contains("://") && is_openable_url(part) {
            url = Some(part.to_string());
        } else if !part.is_empty() {
            summary.push(part);
        }
    }
    let mut title_words = Vec::new();
    for token in head.split_whitespace() {
        if url.is_none() && token.contains("://") && is_openable_url(token) {
            url = Some(token.to_string());
        } else {
            title_words.push(token);
        }
    }
    let title = if title_words.is_empty() {
        url.clone().unwrap_or_else(|| head.to_string())
    } else {
        title_words.join(" ")
    };
    (title, summary.join(" · "), url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_shorthand_parses_kr_and_en_keys() {
        let (summary, meta) = parse_checkpoint(
            "Auth flow wired | done: login, refresh | 다음: logout | blockers: SSO",
        );
        assert_eq!(summary, "Auth flow wired");
        assert_eq!(meta.done, vec!["login", "refresh"]);
        assert_eq!(meta.next, vec!["logout"]);
        assert_eq!(meta.blockers, vec!["SSO"]);
    }

    #[test]
    fn worklog_minutes_are_extracted_without_losing_tags() {
        let (body, minutes) = split_minutes("Pairing on #ux review ~45m");
        assert_eq!(body, "Pairing on #ux review");
        assert_eq!(minutes, Some(45));
    }

    #[test]
    fn manual_inbox_detects_urls() {
        let (title, summary, url) =
            parse_manual_inbox("Read RFC https://example.com/rfc | skim section 3");
        assert_eq!(title, "Read RFC");
        assert_eq!(summary, "skim section 3");
        assert_eq!(url.as_deref(), Some("https://example.com/rfc"));
    }

    #[test]
    fn quarter_labels() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        assert_eq!(current_quarter(day), "2026-Q4");
    }
}
