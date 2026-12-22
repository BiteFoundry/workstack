//! WorkStack 3-pane Emerald TUI multiplexer.
//!
//! * [`state`] — cached snapshots plus one-keypress, undoable mutations.
//! * [`input`] — keyboard / mouse / paste routing (the only confirmation is hard delete).
//! * [`render`] — Ratatui painting with the shared BiteFoundry chrome and mouse primitives.
//! * [`actions`] — the action registry behind keymaps, which-key popups, hints and Help.
//! * [`theme`] — Emerald `#34D399` brand overlay on `bitefoundry-theme` palettes.
//!
//! The terminal loop lives in [`crate::tui`].

pub mod actions;
pub mod input;
pub mod render;
pub mod state;
pub mod theme;

pub use actions::{ActionId, ActionScope, REGISTRY, WORKSTACK_ACTIONS};
pub use input::{dispatch, handle_key, handle_mouse, handle_paste};
pub use render::{draw, INSPECTOR_HIDE_BELOW, SIDEBAR_HIDE_BELOW};
pub use state::{ActiveView, AppState, PaneFocus};
pub use theme::{Theme, DEFAULT_THEME_ID, EMERALD_BRAND};

#[cfg(test)]
mod tests {
    use bitefoundry_tui_chrome::IconSet;
    use chrono::Duration;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;

    use super::*;
    use crate::config::AppConfig;
    use crate::models::{InboxItem, InboxStatus, Priority, TaskPatch, TaskStatus};
    use crate::plugins::{builtin_manifests, PluginRegistry, PullReport};
    use crate::storage::{seed_demo_workspace, WorkStore, MANUAL_PLUGIN_ID};
    use crate::ui::state::{fmt_day, today, ModalState};

    const SIZES: [(u16, u16); 2] = [(120, 36), (72, 24)];

    /// The seeded demo workspace in memory, run as `--demo` or (`demo: false`) as a normal one.
    fn seeded_state(demo: bool) -> AppState {
        let store = WorkStore::open_in_memory().expect("in-memory store");
        seed_demo_workspace(&store, today()).expect("seed demo");
        AppState::new(
            store,
            AppConfig::default(),
            "demo",
            demo,
            Theme::default(),
            IconSet::unicode(),
        )
    }

    fn demo_state() -> AppState {
        seeded_state(true)
    }

    fn terminal(width: u16, height: u16) -> Terminal<TestBackend> {
        let backend = TestBackend::new(width, height);
        Terminal::new(backend).expect("test terminal")
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Presses one character key (uppercase letters carry `SHIFT`, like a real terminal).
    fn press(state: &mut AppState, ch: char) {
        let mods = if ch.is_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        handle_key(state, KeyEvent::new(KeyCode::Char(ch), mods));
    }

    fn type_text(state: &mut AppState, text: &str) {
        for ch in text.chars() {
            press(state, ch);
        }
    }

    /// Draws one frame and returns the screen as newline-separated rows.
    fn render(terminal: &mut Terminal<TestBackend>, state: &mut AppState) -> String {
        terminal.draw(|f| draw(f, state)).expect("draw");
        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        screen
    }

    /// Column where `needle` (ASCII) starts on `row` of the last rendered frame.
    fn find_cell(terminal: &Terminal<TestBackend>, row: u16, needle: &str) -> Option<u16> {
        let buf = terminal.backend().buffer();
        let len = u16::try_from(needle.len()).ok()?;
        (0..buf.area.width.saturating_sub(len)).find(|&x| {
            let text: String = (x..x + len).map(|cx| buf[(cx, row)].symbol()).collect();
            text == needle
        })
    }

    fn has_toast(state: &AppState, needle: &str) -> bool {
        state
            .toasts
            .visible()
            .iter()
            .any(|toast| toast.message.contains(needle))
    }

    /// Normal-mode state over the built-in manifests only, with `obsidian` (no `open_item`)
    /// installed or not.
    fn state_with_obsidian(installed: bool) -> AppState {
        let mut state = seeded_state(false);
        state.plugins = PluginRegistry::from_manifests(builtin_manifests(), &AppConfig::default());
        state
            .plugins
            .get_mut("obsidian")
            .expect("builtin")
            .installed = installed;
        state
    }

    fn inbox_item(plugin_id: &str) -> InboxItem {
        InboxItem {
            id: "C-0002".into(),
            plugin_id: plugin_id.into(),
            source_ref: "Daily.md:12".into(),
            source_url: None,
            title: "Ship v0.1.1".into(),
            summary: String::new(),
            status: InboxStatus::Inbox,
            linked_task_id: None,
            fetched_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn open_inbox_item_falls_back_to_plugin_tui_when_open_item_is_none() {
        let mut state = state_with_obsidian(true);
        assert!(state.open_inbox_item(&inbox_item("obsidian")));
        let handoff = state
            .pending_handoff
            .take()
            .expect("hands off to the app TUI");
        assert_eq!(handoff.plugin_id, "obsidian");
        assert!(
            handoff.program.contains("bitefoundry-obsidian"),
            "{}",
            handoff.program
        );
        assert!(handoff.args.is_empty());
        assert!(!has_toast(&state, "has no source link"));
    }

    #[test]
    fn open_inbox_item_without_url_reports_not_installed_when_plugin_missing() {
        let mut state = state_with_obsidian(false);
        assert!(!state.open_inbox_item(&inbox_item("obsidian")));
        assert!(state.pending_handoff.is_none());
        assert!(has_toast(&state, "Obsidian isn't installed on PATH"));
    }

    #[test]
    fn open_manual_inbox_item_without_plugin_or_url_shows_no_source_link() {
        let mut state = state_with_obsidian(true);
        assert!(!state.open_inbox_item(&inbox_item(MANUAL_PLUGIN_ID)));
        assert!(state.pending_handoff.is_none());
        assert!(has_toast(&state, "C-0002 has no source link to open"));
    }

    #[test]
    fn enter_on_inbox_opens_in_app_reader_without_leaving_ws() {
        let mut state = seeded_state(false);
        press(&mut state, '3');
        assert_eq!(state.active_view, ActiveView::Inbox);

        handle_key(&mut state, key(KeyCode::Enter));
        assert!(
            state.pending_handoff.is_none(),
            "Enter must stay inside ws instead of auto-launching external apps"
        );
        let req_id = match &state.modal {
            Some(ModalState::Reader(reader)) => reader.request_id,
            other => panic!("expected in-app Reader modal, got {other:?}"),
        };

        for (width, height) in SIZES {
            let mut term = terminal(width, height);
            let screen = render(&mut term, &mut state);
            assert!(
                screen.contains("Reader"),
                "Reader renders at {width}x{height}:\n{screen}"
            );
        }

        state.finish_read(
            req_id,
            "outlook".into(),
            "ref-1".into(),
            Ok("# Full Email\nBody from plugin".into()),
        );
        assert_eq!(
            state
                .reader_cache
                .get(&("outlook".into(), "ref-1".into()))
                .map(String::as_str),
            Some("# Full Email\nBody from plugin")
        );

        handle_key(&mut state, key(KeyCode::Esc));
        assert!(state.modal.is_none(), "Esc closes the in-app Reader");
    }

    #[test]
    fn enter_on_task_opens_in_app_reader_and_o_explicitly_hands_off() {
        let mut state = state_with_obsidian(true);
        state
            .store
            .upsert_plugin_inbox_items(&[crate::models::PulledInboxItem {
                plugin_id: "obsidian".into(),
                source_ref: "Daily.md:12".into(),
                source_url: Some("https://example.com/doc".into()),
                title: "Read inside ws first".into(),
                summary: "Cached preview text".into(),
                activity: None,
            }])
            .expect("insert inbox item");
        state.reload_all();
        press(&mut state, '3');
        state.inbox_selected = state
            .inbox
            .iter()
            .position(|i| i.source_ref == "Daily.md:12")
            .expect("inserted obsidian inbox item");
        state.sync_inspector();

        // Enter reads in-app (never auto-leaves ws)
        handle_key(&mut state, key(KeyCode::Enter));
        assert!(matches!(state.modal, Some(ModalState::Reader(_))));
        assert!(state.pending_handoff.is_none());

        // Explicit `o` inside Reader hands off to the native app TUI
        press(&mut state, 'o');
        assert!(state.modal.is_none());
        let handoff = state
            .pending_handoff
            .take()
            .expect("explicit o hands off to app");
        assert_eq!(handoff.plugin_id, "obsidian");
    }

    #[test]
    fn all_views_render_at_wide_and_narrow_sizes() {
        for (width, height) in SIZES {
            let mut state = demo_state();
            let mut term = terminal(width, height);
            for view in ActiveView::ALL {
                state.set_view(view);
                let screen = render(&mut term, &mut state);
                let ctx = format!("{view:?} at {width}x{height}:\n{screen}");
                assert!(state.pane_rects.main.width > 0, "main pane missing: {ctx}");
                assert_eq!(
                    state.pane_rects.inspector.width > 0,
                    width >= INSPECTOR_HIDE_BELOW && state.inspector_enabled(),
                    "inspector visibility: {ctx}"
                );
                assert_eq!(
                    state.pane_rects.sidebar.width > 0,
                    width >= SIDEBAR_HIDE_BELOW,
                    "sidebar visibility: {ctx}"
                );
                if width >= SIDEBAR_HIDE_BELOW {
                    assert!(screen.contains("WORKSPACE"), "sidebar rail: {ctx}");
                }
                if width >= 120 {
                    assert!(screen.contains("DEMO"), "demo badge: {ctx}");
                }
            }
        }
    }

    #[test]
    fn done_then_undo_restores_status_without_any_modal() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");
        let before = state.find_task(&id).expect("selected task").status;
        assert_ne!(before, TaskStatus::Done);

        press(&mut state, 'd');
        assert!(
            state.modal.is_none(),
            "completing never asks for confirmation"
        );
        assert_eq!(
            state.find_task(&id).map(|t| t.status),
            Some(TaskStatus::Done)
        );
        assert_eq!(state.undo_stack.len(), 1);

        press(&mut state, 'u');
        assert!(state.modal.is_none());
        assert_eq!(state.find_task(&id).map(|t| t.status), Some(before));
        assert!(state.undo_stack.is_empty());
    }

    #[test]
    fn completing_a_blocked_task_succeeds_with_a_friendly_note() {
        let mut state = demo_state();
        let blocked = state
            .focus
            .blocked
            .first()
            .map(|item| item.task.id.clone())
            .expect("demo seeds a blocked task");
        state.select_task(&blocked);
        assert_eq!(state.selected_task_id().as_deref(), Some(blocked.as_str()));

        press(&mut state, 'd');
        assert!(state.modal.is_none());
        assert_eq!(
            state.find_task(&blocked).map(|t| t.status),
            Some(TaskStatus::Done)
        );
        assert!(has_toast(
            &state,
            &format!("Completed {blocked} (note: blocker")
        ));
        assert!(has_toast(&state, "still open"));
    }

    #[test]
    fn hard_delete_opens_confirm_and_only_shift_y_deletes() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");

        press(&mut state, 'D');
        assert!(matches!(
            state.modal,
            Some(ModalState::ConfirmDelete { .. })
        ));
        press(&mut state, 'y');
        handle_key(&mut state, key(KeyCode::Enter));
        assert!(
            matches!(state.modal, Some(ModalState::ConfirmDelete { .. })),
            "lowercase y and Enter must not confirm a destructive delete"
        );
        assert!(state.find_task(&id).is_some());

        press(&mut state, 'Y');
        assert!(state.modal.is_none());
        assert!(state.find_task(&id).is_none());
        assert!(state.store.get_task(&id).expect("store query").is_none());
    }

    #[test]
    fn delete_key_confirm_can_be_cancelled() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");
        handle_key(&mut state, key(KeyCode::Delete));
        assert!(matches!(
            state.modal,
            Some(ModalState::ConfirmDelete { .. })
        ));
        press(&mut state, 'n');
        assert!(state.modal.is_none());
        assert!(state.find_task(&id).is_some());
        assert!(has_toast(&state, &format!("Kept {id}")));
    }

    #[test]
    fn quick_add_parses_korean_and_english_shorthand() {
        let mut state = demo_state();
        press(&mut state, 'a');
        assert!(matches!(state.modal, Some(ModalState::QuickAdd { .. })));

        type_text(&mut state, "Ship release notes !P1 @내일 #Docs ~45m");
        handle_key(&mut state, key(KeyCode::Enter));
        assert!(
            state.modal.is_none(),
            "Quick Add closes after creating the task"
        );

        let tasks = state.store.list_tasks(None).expect("list tasks");
        let task = tasks
            .iter()
            .find(|t| t.title == "Ship release notes")
            .expect("quick-added task exists");
        assert_eq!(task.priority, Priority::P1);
        let tomorrow = fmt_day(today() + Duration::days(1));
        assert_eq!(task.due.as_deref(), Some(tomorrow.as_str()));
        assert_eq!(task.estimate_minutes, Some(45));
        assert_eq!(task.tags, ["docs"]);
        assert_eq!(state.selected_task_id().as_deref(), Some(task.id.as_str()));
    }

    #[test]
    fn inbox_convert_and_dismiss_are_undoable() {
        let mut state = demo_state();
        press(&mut state, '3');
        assert_eq!(state.active_view, ActiveView::Inbox);
        let start = state.total_inbox_count();
        assert!(start >= 2, "demo seeds several inbox items");
        let tasks_before = state.store.list_tasks(None).expect("list tasks").len();
        let inbox = state.selected_inbox().unwrap().id.clone();

        press(&mut state, 'c');
        assert_eq!(state.undo_stack.len(), 1);
        let created = state
            .store
            .get_inbox_item(&inbox)
            .unwrap()
            .unwrap()
            .linked_task_id
            .unwrap();
        assert!(state.modal.is_none());
        assert_eq!(state.total_inbox_count(), start - 1);
        let tasks_after = state.store.list_tasks(None).expect("list tasks").len();
        assert_eq!(tasks_after, tasks_before + 1, "convert creates a task");

        press(&mut state, 'x');
        assert!(state.modal.is_none());
        assert_eq!(state.total_inbox_count(), start - 2);

        press(&mut state, 'u');
        assert_eq!(state.total_inbox_count(), start - 1);
        press(&mut state, 'u');
        assert_eq!(state.total_inbox_count(), start);
        assert!(state.undo_stack.is_empty());
        assert_eq!(state.store.list_tasks(None).unwrap().len(), tasks_before);
        assert!(state.store.get_task(&created).unwrap().is_none());
        let restored = state.store.get_inbox_item(&inbox).unwrap().unwrap();
        assert_eq!(restored.status, InboxStatus::Inbox);
        assert_eq!(restored.linked_task_id, None);
    }

    #[test]
    fn stale_inbox_conversion_never_owns_an_existing_task() {
        let mut state = demo_state();
        let inbox = state.inbox[0].id.clone();
        let task = state.store.convert_inbox_to_task(&inbox, None).unwrap();
        state.convert_inbox_by_id(&inbox);
        assert!(state.undo_stack.is_empty());
        assert_eq!(state.store.get_task(&task.id).unwrap().unwrap(), task);
    }

    #[test]
    fn convert_undo_preserves_changed_tasks_and_links() {
        for change in [
            "detail", "step", "log", "blocked", "blocker", "linked", "relinked",
        ] {
            let mut state = demo_state();
            let inbox = state.inbox[0].id.clone();
            let other = state.inbox[1].id.clone();
            state.convert_inbox_by_id(&inbox);
            let store = &state.store;
            let id = store
                .get_inbox_item(&inbox)
                .unwrap()
                .unwrap()
                .linked_task_id
                .unwrap();
            match change {
                "detail" => {
                    store
                        .update_task(
                            &id,
                            TaskPatch {
                                detail: Some("edited".into()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                }
                "step" => {
                    store.add_subtask(&id, "step").unwrap();
                }
                "log" => {
                    store
                        .add_worklog(&fmt_day(today()), Some(&id), Some(5), "work")
                        .unwrap();
                }
                "blocked" => store.add_dependency(&id, "T-0001").unwrap(),
                "blocker" => store.add_dependency("T-0001", &id).unwrap(),
                _ => {
                    store.link_inbox_to_task(&other, &id).unwrap();
                    if change == "relinked" {
                        store
                            .set_inbox_status(&inbox, InboxStatus::Inbox, None)
                            .unwrap();
                    }
                }
            }
            let detail = store.get_task_detail(&id).unwrap().unwrap();
            let links = store.list_inbox(None, true).unwrap();
            state.undo();
            assert!(has_toast(&state, "Cannot undo"), "{change}");
            assert_eq!(state.store.get_task_detail(&id).unwrap().unwrap(), detail);
            assert_eq!(state.store.list_inbox(None, true).unwrap(), links);
        }
    }

    #[test]
    fn failed_board_updates_keep_the_cursor() {
        let mut state = demo_state();
        press(&mut state, '2');
        let id = state.selected_task_id().unwrap();
        let col = state.board_col;
        state.store.delete_task(&id).unwrap();
        state.move_board_card(true);
        assert!(has_toast(&state, "Couldn't update"));
        assert_eq!(state.board_col, col);
        state.drop_task_to_column(&id, (col + 1) % 4);
        assert_eq!(state.board_col, col);
        assert_eq!(state.selected_task_id(), Some(id));
    }

    #[test]
    fn theme_picker_live_previews_and_esc_reverts() {
        let mut state = demo_state();
        let original = state.theme.clone();
        let mut term = terminal(120, 36);

        press(&mut state, 'T');
        assert!(matches!(state.modal, Some(ModalState::ThemePicker { .. })));
        render(&mut term, &mut state);

        handle_key(&mut state, key(KeyCode::Down));
        if state.theme.theme_id == original.theme_id {
            handle_key(&mut state, key(KeyCode::Up));
        }
        assert_ne!(
            state.theme.theme_id, original.theme_id,
            "moving the picker selection previews the theme live"
        );
        render(&mut term, &mut state);

        handle_key(&mut state, key(KeyCode::Esc));
        assert!(state.modal.is_none());
        assert_eq!(
            state.theme, original,
            "Esc restores the exact original theme"
        );
    }

    #[test]
    fn every_modal_renders_at_wide_and_narrow_sizes() {
        for (width, height) in SIZES {
            let mut state = demo_state();
            let mut term = terminal(width, height);
            for opener in ['a', '/', '?', 'T', 'D'] {
                press(&mut state, opener);
                assert!(state.modal.is_some(), "{opener} opens a modal");
                let screen = render(&mut term, &mut state);
                assert!(
                    state.pane_rects.modal.width > 0,
                    "{opener} modal at {width}x{height}:\n{screen}"
                );
                handle_key(&mut state, key(KeyCode::Esc));
                assert!(state.modal.is_none(), "Esc closes the {opener} modal");
            }
        }
    }

    #[test]
    fn leader_chord_switches_views() {
        let mut state = demo_state();
        press(&mut state, 'g');
        assert!(state.leader.is_some());
        let mut term = terminal(120, 36);
        render(&mut term, &mut state);
        press(&mut state, 'i');
        assert!(state.leader.is_none());
        assert_eq!(state.active_view, ActiveView::Inbox);
    }

    #[test]
    fn clicking_a_tab_switches_view() {
        // Wide terminal: single-nav rail click switches view.
        let mut state = demo_state();
        let mut wide = terminal(120, 36);
        render(&mut wide, &mut state);
        let (row, col) = (0..36u16)
            .find_map(|r| find_cell(&wide, r, "Board").map(|c| (r, c)))
            .expect("Board in sidebar rail");
        handle_mouse(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(state.active_view, ActiveView::Board);

        // Narrow terminal (sidebar hidden): top-bar compact tab switches view.
        let mut narrow = terminal(60, 20);
        render(&mut narrow, &mut state);
        let col = find_cell(&narrow, 0, "1").expect("Focus tab on narrow top bar");
        handle_mouse(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(state.active_view, ActiveView::Focus);
    }

    #[test]
    fn command_palette_and_inspector_toggle_work() {
        let mut state = demo_state();
        let mut term = terminal(120, 36);
        render(&mut term, &mut state);
        assert!(state.pane_rects.inspector.width > 0);

        // `i` collapses Inspector on Focus, and opens it on Board.
        press(&mut state, 'i');
        render(&mut term, &mut state);
        assert_eq!(state.pane_rects.inspector.width, 0);

        // Ctrl+K opens Command Palette, filters, and runs a command on Enter.
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        );
        assert!(matches!(
            state.modal,
            Some(ModalState::CommandPalette { .. })
        ));
        let screen = render(&mut term, &mut state);
        assert!(screen.contains("Commands"), "palette rendered:\n{screen}");
        type_text(&mut state, "Board view");
        handle_key(&mut state, key(KeyCode::Enter));
        assert!(state.modal.is_none());
        assert_eq!(state.active_view, ActiveView::Board);
    }

    #[test]
    fn paste_outside_a_field_opens_prefilled_quick_add() {
        let mut state = demo_state();
        handle_paste(&mut state, "Call 김 대리 @오늘");
        let Some(ModalState::QuickAdd { input, .. }) = &state.modal else {
            panic!("expected Quick Add, got {:?}", state.modal);
        };
        assert_eq!(input, "Call 김 대리 @오늘");
    }

    #[test]
    fn failed_detail_save_keeps_the_draft_open() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");
        state.begin_detail_edit();
        state.detail_draft = "unsaved notes".into();
        state
            .store
            .delete_task(&id)
            .expect("delete behind the UI's back");

        state.commit_detail_edit();
        assert!(state.detail_editing, "a failed save keeps the editor open");
        assert_eq!(state.detail_draft, "unsaved notes");
        assert!(has_toast(&state, "draft kept"));
    }

    #[test]
    fn detail_esc_never_reverts_an_external_edit() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");
        let agent_edit = |state: &AppState, text: &str| {
            let patch = TaskPatch {
                detail: Some(text.into()),
                ..TaskPatch::default()
            };
            state
                .store
                .update_task(&id, patch)
                .expect("edit via MCP/CLI");
        };
        let stored = |state: &AppState| state.store.get_task(&id).unwrap().unwrap().detail;

        press(&mut state, 'e');
        assert!(state.detail_editing);
        agent_edit(&state, "AGENT EDIT");
        state.reload_all();
        handle_key(&mut state, key(KeyCode::Esc));
        assert!(!state.detail_editing);
        assert_eq!(
            stored(&state),
            "AGENT EDIT",
            "an unchanged draft writes nothing"
        );

        // A real edit started before another external edit is refused and keeps the draft.
        press(&mut state, 'e');
        agent_edit(&state, "AGENT EDIT 2");
        state.reload_all();
        type_text(&mut state, " + mine");
        handle_key(&mut state, key(KeyCode::Esc));
        assert!(state.detail_editing && state.detail_save_failed);
        assert_eq!(state.detail_draft, "AGENT EDIT + mine");
        assert_eq!(stored(&state), "AGENT EDIT 2");
        assert!(has_toast(&state, "was changed since it was read"));
    }

    #[test]
    fn second_esc_discards_a_draft_whose_task_was_deleted() {
        let mut state = demo_state();
        let id = state.selected_task_id().expect("selected task");
        press(&mut state, 'e');
        type_text(&mut state, "note");
        state
            .store
            .delete_task(&id)
            .expect("delete behind the UI's back");
        // The reload's background save fails too, but only a failed Esc arms the discard.
        state.reload_all();
        handle_key(&mut state, key(KeyCode::Esc));
        assert!(state.detail_editing && state.detail_save_failed);
        assert!(state.detail_draft.ends_with("note"));

        // Editing the draft again makes the next Esc a save attempt, not a discard.
        press(&mut state, '!');
        assert!(!state.detail_save_failed);
        handle_key(&mut state, key(KeyCode::Esc));
        assert!(state.detail_editing && state.detail_draft.ends_with("note!"));

        handle_key(&mut state, key(KeyCode::Esc));
        assert!(!state.detail_editing, "the second failed Esc discards");
        assert!(has_toast(&state, "Discarded unsaved detail draft"));
        let shown = state.selected_task_detail.as_ref().map(|d| &d.task.id);
        assert_ne!(shown, Some(&id), "the Inspector moves off the deleted task");
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(state.should_quit);
    }

    /// `--demo` never hands off to an app, opens a source link, runs a plugin Reader fetch or
    /// pulls; the same seeded workspace in normal mode queues each of them.
    #[test]
    fn demo_mode_keeps_handoffs_reads_and_pulls_inside_ws() {
        for demo in [false, true] {
            let mut state = state_with_obsidian(true);
            state.demo = demo;
            state.plugins.get_mut("outlook").expect("builtin").installed = true;
            state.reload_all();
            let mut term = terminal(120, 36);
            render(&mut term, &mut state);
            let rail = state.pane_rects.sidebar;
            let (row, column) = (0..36u16)
                .find_map(|r| {
                    let col = find_cell(&term, r, "Outlook").filter(|&c| c < rail.right());
                    col.map(|c| (r, c))
                })
                .expect("Outlook badge in the rail");
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };
            let check_handoff = |state: &mut AppState, what: &str| {
                let queued = state.pending_handoff.take().is_some();
                assert_eq!(queued, !demo, "{what} hand-off (demo: {demo})");
                let toast = has_toast(state, "Opening external apps is disabled in --demo mode");
                assert_eq!(toast, demo, "{what} toast (demo: {demo})");
            };

            handle_mouse(&mut state, click);
            handle_mouse(&mut state, click);
            check_handoff(&mut state, "badge double-click");
            press(&mut state, '6');
            check_handoff(&mut state, "6");
            press(&mut state, 'o');
            check_handoff(&mut state, "o");

            handle_key(&mut state, key(KeyCode::Enter));
            assert!(matches!(state.modal, Some(ModalState::Reader(_))));
            let fetch = state.pending_read.take().is_some();
            assert_eq!(fetch, !demo, "Reader plugin fetch (demo: {demo})");
            handle_key(&mut state, key(KeyCode::Esc));

            press(&mut state, 'R');
            assert_eq!(state.pending_pull.is_some(), !demo, "R pull (demo: {demo})");
            assert_eq!(state.plugin_pull_in_flight, !demo);
            assert_eq!(has_toast(&state, "Pull is disabled in --demo mode"), demo);
        }
    }

    #[test]
    fn reader_convert_targets_the_item_being_read() {
        let mut state = demo_state();
        press(&mut state, '3');
        let before = state.inbox.len();
        handle_key(&mut state, key(KeyCode::Enter));
        let read_id = match &state.modal {
            Some(ModalState::Reader(reader)) => reader.item_id.clone(),
            other => panic!("expected the Reader, got {other:?}"),
        };
        // A background reload moved the list cursor to another item.
        state.inbox_selected = before - 1;
        assert_ne!(state.inbox[state.inbox_selected].id, read_id);

        press(&mut state, 'c');
        assert_eq!(state.inbox.len(), before - 1);
        assert!(
            state.inbox.iter().all(|item| item.id != read_id),
            "c converts the item on screen, not the one under the list cursor"
        );
    }

    #[test]
    fn pull_failures_are_reported_instead_of_up_to_date() {
        let report = |plugin: &str, error: &str, muted: bool| PullReport {
            plugin_id: plugin.into(),
            fetched: 0,
            inserted: 0,
            error: Some(error.into()),
            muted,
            elapsed_ms: 1,
        };
        let registry = PluginRegistry::from_manifests(builtin_manifests(), &AppConfig::default());

        let mut state = demo_state();
        state.finish_pull(
            registry.clone(),
            &[report("teams", "exit status 1", false)],
            None,
            None,
        );
        assert!(has_toast(&state, "Pull failed"));
        assert!(has_toast(&state, "teams"));
        assert!(!has_toast(&state, "up to date"));

        let mut state = demo_state();
        state.finish_pull(
            registry,
            &[report("outlook", "sign in needed", true)],
            None,
            None,
        );
        assert!(has_toast(&state, "outlook not pulled"));
        assert!(!has_toast(&state, "up to date"));
    }

    #[test]
    fn inbox_pull_drops_cached_reader_bodies() {
        let mut state = demo_state();
        state
            .reader_cache
            .insert(("outlook".into(), "ref-1".into()), "Old body".into());
        let registry = PluginRegistry::from_manifests(builtin_manifests(), &AppConfig::default());
        state.finish_pull(registry, &[], None, None);
        assert!(state.reader_cache.is_empty());
    }

    #[test]
    fn rendered_text_is_sanitized() {
        let mut state = demo_state();
        assert!(state.create_quick_task("Evil \u{1b}[31mred\u{7} title"));
        for (width, height) in SIZES {
            let mut term = terminal(width, height);
            let screen = render(&mut term, &mut state);
            assert!(!screen.contains('\u{1b}'), "ESC leaked at {width}x{height}");
            assert!(!screen.contains('\u{7}'), "BEL leaked at {width}x{height}");
        }
    }

    #[test]
    fn inspector_markdown_is_reparsed_when_its_body_changes() {
        let md = |state: &AppState| -> String {
            let lines = state.inspector_md.lines.iter();
            lines.map(ToString::to_string).collect()
        };
        let mut state = demo_state();
        let mut term = terminal(120, 36);
        let detail = state.selected_task_detail.as_mut().expect("task");
        detail.task.detail = "First body".into();
        render(&mut term, &mut state);
        assert!(md(&state).contains("First body"));

        let detail = state.selected_task_detail.as_mut().expect("task");
        detail.task.detail = "Second body".into();
        let screen = render(&mut term, &mut state);
        assert!(md(&state).contains("Second body"), "{screen}");
        assert!(screen.contains("Second body"));

        // The Inbox preview shares the cache and re-parses its own body.
        press(&mut state, '3');
        assert!(state.selected_task_detail.is_none());
        state.inbox[state.inbox_selected].summary = "Inbox preview body".into();
        let screen = render(&mut term, &mut state);
        assert!(md(&state).contains("Inbox preview body"));
        assert!(screen.contains("Inbox preview body"), "{screen}");
    }

    #[test]
    fn find_task_index_is_rebuilt_when_a_task_changes_column() {
        let mut state = demo_state();
        let id = state.board_tasks[0].first().expect("open task").id.clone();
        state
            .store
            .set_task_status(&id, TaskStatus::Done)
            .expect("complete");
        state.reload_all();
        let (col, row) = state.task_by_id[&id];
        assert_eq!(col, TaskStatus::Done.col_index());
        assert_eq!(state.board_tasks[col][row].id, id);
        assert_eq!(
            state.find_task(&id).map(|t| t.status),
            Some(TaskStatus::Done)
        );
    }

    #[test]
    fn scrolled_lists_format_the_rows_they_show() {
        let mut state = demo_state();
        let items: Vec<_> = (0..30)
            .map(|i| crate::models::PulledInboxItem {
                plugin_id: "obsidian".into(),
                source_ref: format!("Note{i}.md"),
                source_url: None,
                title: format!("Inbox row {i:02}"),
                summary: String::new(),
                activity: None,
            })
            .collect();
        state
            .store
            .upsert_plugin_inbox_items(&items)
            .expect("insert inbox items");
        state.reload_all();
        // Below the Inspector breakpoint, so only the list itself can show the selected row.
        let mut term = terminal(90, 16);

        state.set_view(ActiveView::Inbox);
        state.inbox_selected = state.inbox.len() - 1;
        let screen = render(&mut term, &mut state);
        let last = state.inbox[state.inbox_selected].title.clone();
        assert!(state.inbox_offset > 0, "{screen}");
        assert!(screen.contains(&last), "{last} missing:\n{screen}");

        state.set_view(ActiveView::Objectives);
        state.obj_selected = state.obj_rows.len() - 1;
        let screen = render(&mut term, &mut state);
        let needle = match state.obj_rows.last().expect("objective rows") {
            state::ObjTreeRow::Objective { id } => id.clone(),
            state::ObjTreeRow::KeyResult { kr_id, .. } => kr_id.clone(),
            state::ObjTreeRow::Task { task_id, .. } => task_id.clone(),
            state::ObjTreeRow::UnalignedHeader => "Unaligned".into(),
        };
        assert!(state.obj_offset > 0, "{screen}");
        assert!(screen.contains(&needle), "{needle} missing:\n{screen}");
    }
}
