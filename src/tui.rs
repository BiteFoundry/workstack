//! Terminal event loop for the WorkStack TUI.
//!
//! Built entirely on the shared BiteFoundry terminal stack: a panic-safe [`TerminalGuard`],
//! the cursor-safe resilient backend, a background [`EventReader`], synchronized-output frames
//! paced by [`FramePacer`], hover-storm coalescing via [`TermEventBacklog`], Windows ConPTY
//! paste-burst detection, and zero-CPU idle sleeps scheduled by [`next_loop_deadline`].
//! App inbox pulls run off the UI thread, and native app TUIs get the real terminal through
//! [`run_with_suspended_tui`].

use std::io::{self, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bitefoundry_tui_chrome::{
    draw_synchronized, event_invalidates_hitmap, install_panic_hook, next_loop_deadline,
    open_resilient_stdout, run_with_suspended_tui, EventReader, FramePacer, IconSet,
    PasteBurstDetector, TermEventBacklog, TerminalGuard, TerminalOptions, BATCH_EVENT_CAP,
    BATCH_TIME_CAP, WHICH_KEY_TIMEOUT,
};
use ratatui::backend::Backend;
use ratatui::crossterm::event::Event;
use ratatui::Terminal;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::{sleep_until, Instant as TokioInstant};

use crate::config::{config_dir, user_plugins_dir, workspace_db_path, AppConfig};
use crate::plugins::{
    pull_all_into_store, read_plugin_item, PluginRegistry, PullOutcome, DEFAULT_READ_TIMEOUT_SECS,
};
use crate::storage::WorkStore;
use crate::ui::state::{PendingHandoff, PendingRead};
use crate::ui::{self, AppState, Theme};

/// Pull-spinner animation step.
const SPINNER_INTERVAL: Duration = Duration::from_millis(80);
/// Lower bound for the periodic background inbox refresh.
const MIN_REFRESH_SECS: u64 = 30;

/// How `bitefoundry-workstack` (no subcommand) launches the TUI.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub workspace: String,
    pub demo: bool,
    pub theme_override: Option<String>,
    pub no_nerd_fonts: bool,
}

/// Runs the 3-pane TUI until the user quits. The terminal is always restored, including on
/// errors and panics.
pub async fn run_tui(store: WorkStore, config: AppConfig, opts: TuiLaunchOptions) -> Result<()> {
    let theme = Theme::resolve(
        config.theme.as_deref(),
        opts.theme_override.as_deref(),
        &config_dir(),
    );
    let icons = IconSet::resolve(opts.no_nerd_fonts);
    let mut state = AppState::new(store, config, opts.workspace, opts.demo, theme, icons);

    install_panic_hook();
    let guard = TerminalGuard::enter_with_options(TerminalOptions::default())
        .context("failed to enter the terminal UI")?;
    let terminal = open_resilient_stdout();
    let terminal = terminal.context("failed to open the terminal")?;
    let (event_tx, events) = unbounded_channel();
    let reader = EventReader::spawn(move |event| event_tx.send(event).is_ok())
        .context("failed to start the terminal input reader")?;
    // Without bracketed paste (Windows ConPTY), multi-line pastes arrive as key bursts.
    let coalesce_bursts = !guard.bracketed_paste_enabled();
    let mut screen = Screen {
        reader,
        terminal,
        guard,
        pacer: FramePacer::default(),
        dirty: true,
        coalesce_bursts,
    };

    let result = event_loop(&mut state, &mut screen, events).await;
    // Input EOF, quit or a draw error: never drop an open inline detail draft.
    state.commit_detail_edit();
    // Field order stops the input reader before the guard restores the terminal.
    drop(screen);
    result
}

/// Terminal resources. Fields drop in declaration order: reader → terminal → guard.
struct Screen<B: Backend> {
    reader: EventReader,
    terminal: Terminal<B>,
    guard: TerminalGuard,
    pacer: FramePacer,
    dirty: bool,
    coalesce_bursts: bool,
}

impl<B: Backend> Screen<B> {
    /// Draws a frame when something changed (and the pacer allows it, unless `force`).
    fn render(&mut self, state: &mut AppState, force: bool) -> Result<()> {
        let now = Instant::now();
        if !self.dirty && !force {
            return Ok(());
        }
        if !force && self.pacer.next_render_deadline(now).is_some() {
            return Ok(());
        }
        draw_synchronized(&mut self.terminal, |frame| ui::draw(frame, state))
            .context("failed to draw the TUI")?;
        self.pacer.mark_rendered(now);
        self.dirty = false;
        Ok(())
    }

    /// Hands the real terminal to a native app TUI, then refreshes that app's inbox.
    fn handoff(&mut self, state: &mut AppState, handoff: PendingHandoff) {
        let PendingHandoff {
            plugin_id,
            label,
            program,
            args,
        } = handoff;
        let result = run_with_suspended_tui(
            &mut self.terminal,
            &mut self.guard,
            Some(&self.reader),
            || Command::new(&program).args(&args).status(),
        );
        match result {
            Ok(status) => {
                if !status.success() {
                    state.toasts.warn(format!("{label} exited with {status}"));
                }
                state.request_pull(Some(plugin_id));
            }
            Err(err) => state.toasts.error(format!("Couldn't open {label}: {err}")),
        }
        self.dirty = true;
    }
}

/// Outcome of a background app pull, applied on the UI thread.
struct PullDone {
    /// Workspace the pull wrote into; completions for another workspace are ignored.
    workspace: String,
    registry: PluginRegistry,
    outcome: PullOutcome,
    only: Option<String>,
}

/// Outcome of a background in-app reader fetch, applied on the UI thread.
struct ReadDone {
    request_id: u64,
    plugin_id: String,
    source_ref: String,
    result: std::result::Result<String, String>,
}

async fn event_loop<B: Backend>(
    state: &mut AppState,
    screen: &mut Screen<B>,
    mut events: UnboundedReceiver<Event>,
) -> Result<()> {
    let (pull_tx, mut pulls) = unbounded_channel::<PullDone>();
    let (read_tx, mut reads) = unbounded_channel::<ReadDone>();
    let mut backlog = TermEventBacklog::new();
    let mut next_refresh = refresh_deadline(state, Instant::now());
    let mut last_spin = Instant::now();
    if !state.demo {
        state.request_pull(None);
    }

    while !state.should_quit {
        apply_side_effects(state, screen, &pull_tx, &read_tx);
        if state.should_quit {
            break;
        }

        let now = Instant::now();
        if state.toasts.tick(now) {
            screen.dirty = true;
        }
        let leader_expired = state
            .leader
            .as_ref()
            .is_some_and(|leader| leader.is_expired(now, WHICH_KEY_TIMEOUT));
        if leader_expired {
            state.leader = None;
            screen.dirty = true;
        }
        let spinning = state.plugin_pull_in_flight || state.reader_in_flight;
        if spinning && now.saturating_duration_since(last_spin) >= SPINNER_INTERVAL {
            state.spinner_frame = state.spinner_frame.wrapping_add(1);
            last_spin = now;
            screen.dirty = true;
        }
        if next_refresh.is_none() {
            // A workspace switch can leave demo mode; start the refresh timer then.
            next_refresh = refresh_deadline(state, now);
        }
        if next_refresh.is_some_and(|at| now >= at) {
            next_refresh = refresh_deadline(state, now);
            if !state.plugin_pull_in_flight {
                state.request_pull(None);
                screen.dirty = true;
                continue;
            }
        }

        screen.render(state, false)?;
        flush_osc52(state);

        let render_wait = if screen.dirty {
            screen.pacer.next_render_deadline(now)
        } else {
            None
        };
        let deadline = next_loop_deadline(
            spinning,
            SPINNER_INTERVAL,
            state.toasts.next_expiry(),
            state
                .leader
                .as_ref()
                .map(|leader| leader.expiry(WHICH_KEY_TIMEOUT)),
            render_wait,
            next_refresh,
            now,
        );

        tokio::select! {
            received = events.recv() => {
                let Some(event) = received else {
                    state.commit_detail_edit();
                    break;
                };
                backlog.push(event);
                while let Ok(event) = events.try_recv() {
                    backlog.push(event);
                }
                process_backlog(state, screen, &mut backlog)?;
                flush_osc52(state);
            }
            Some(done) = pulls.recv() => {
                apply_pull(state, done);
                screen.dirty = true;
            }
            Some(done) = reads.recv() => {
                state.finish_read(done.request_id, done.plugin_id, done.source_ref, done.result);
                screen.dirty = true;
            }
            () = wait_for(deadline) => {}
        }
    }
    Ok(())
}

/// Routes queued input: paste bursts → paste, otherwise dual-bounded batches with a redraw
/// after any hit-map-invalidating event so later clicks resolve against fresh geometry.
fn process_backlog<B: Backend>(
    state: &mut AppState,
    screen: &mut Screen<B>,
    backlog: &mut TermEventBacklog,
) -> Result<()> {
    while !backlog.is_empty() && !state.should_quit {
        if screen.coalesce_bursts && backlog.peek().is_some_and(is_burst_candidate) {
            let mut burst = PasteBurstDetector::new();
            while let Some(Event::Key(key)) = backlog.peek() {
                if !PasteBurstDetector::is_candidate_key(key) {
                    break;
                }
                burst.push(*key);
                let _ = backlog.pop();
            }
            match burst.into_paste_or_keys() {
                Ok(text) => ui::handle_paste(state, &text),
                Err(keys) => {
                    for key in keys {
                        ui::handle_key(state, key);
                    }
                }
            }
            screen.dirty = true;
            continue;
        }
        let batch = backlog.drain_batch(BATCH_EVENT_CAP, BATCH_TIME_CAP);
        if batch.is_empty() {
            break;
        }
        let invalidated = batch.iter().any(event_invalidates_hitmap);
        for event in batch {
            if handle_event(state, event) {
                screen.dirty = true;
            }
        }
        if invalidated && !backlog.is_empty() {
            screen.render(state, true)?;
        }
    }
    Ok(())
}

fn is_burst_candidate(event: &Event) -> bool {
    matches!(event, Event::Key(key) if PasteBurstDetector::is_candidate_key(key))
}

/// Applies one terminal event; returns `true` when the screen needs a redraw (pointer moves
/// only redraw when they change the hover target or a drag).
fn handle_event(state: &mut AppState, event: Event) -> bool {
    match event {
        Event::Key(key) => {
            ui::handle_key(state, key);
            true
        }
        Event::Mouse(mouse) => ui::handle_mouse(state, mouse),
        Event::Paste(text) => {
            ui::handle_paste(state, &text);
            true
        }
        // Resize / focus changes only need a redraw.
        _ => true,
    }
}

/// Spawns pulls, reader fetches, native app handoffs and workspace switches requested by the UI.
fn apply_side_effects<B: Backend>(
    state: &mut AppState,
    screen: &mut Screen<B>,
    pull_tx: &UnboundedSender<PullDone>,
    read_tx: &UnboundedSender<ReadDone>,
) {
    if let Some(handoff) = state.pending_handoff.take() {
        screen.handoff(state, handoff);
    }
    if let Some(name) = state.workspace_switch_to.take() {
        switch_workspace(state, &name);
        screen.dirty = true;
    }
    if let Some(only) = state.pending_pull.take() {
        spawn_pull(state, only, pull_tx.clone());
        screen.dirty = true;
    }
    if let Some(req) = state.pending_read.take() {
        spawn_read(state, req, read_tx.clone());
        screen.dirty = true;
    }
}

/// Runs `read_plugin_item` off the UI thread so slow CLIs never freeze scrolling or input.
fn spawn_read(state: &mut AppState, req: PendingRead, tx: UnboundedSender<ReadDone>) {
    let manifest = state
        .plugins
        .get(&req.plugin_id)
        .map(|status| status.manifest.clone());
    let Some(manifest) = manifest else {
        state.finish_read(
            req.request_id,
            req.plugin_id,
            req.source_ref,
            Err(format!("plugin `{}` not found", req.label)),
        );
        return;
    };
    let request_id = req.request_id;
    let plugin_id = req.plugin_id.clone();
    let source_ref = req.source_ref.clone();
    let runtime = Handle::current();
    let spawned = thread::Builder::new()
        .name("workstack-read".to_string())
        .spawn(move || {
            // As a runtime task, a read still running at quit is cancelled with the runtime
            // instead of panicking this thread on the shut-down timer.
            let item_ref = req.source_ref.clone();
            let read = runtime.spawn(async move {
                read_plugin_item(&manifest, &item_ref, DEFAULT_READ_TIMEOUT_SECS).await
            });
            let result = match runtime.block_on(read) {
                Ok(read) => read.map_err(|err| format!("{err:#}")),
                Err(err) => Err(err.to_string()),
            };
            let _ = tx.send(ReadDone {
                request_id: req.request_id,
                plugin_id: req.plugin_id,
                source_ref: req.source_ref,
                result,
            });
        });
    if let Err(err) = spawned {
        state.finish_read(request_id, plugin_id, source_ref, Err(err.to_string()));
    }
}

/// Runs `pull_all_into_store` on a worker thread (driven by the app runtime) so slow app CLIs
/// never block input or rendering.
fn spawn_pull(state: &mut AppState, only: Option<String>, tx: UnboundedSender<PullDone>) {
    let store = state.store.clone();
    let config = state.config.clone();
    let workspace = state.workspace.clone();
    let runtime = Handle::current();
    let spawned = thread::Builder::new()
        .name("workstack-pull".to_string())
        .spawn(move || {
            let done = run_pull(&runtime, &store, &config, workspace, only);
            let _ = tx.send(done);
        });
    if let Err(err) = spawned {
        state.plugin_pull_in_flight = false;
        state
            .toasts
            .error(format!("Couldn't start the app pull: {err}"));
    }
}

fn run_pull(
    runtime: &Handle,
    store: &WorkStore,
    config: &AppConfig,
    workspace: String,
    only: Option<String>,
) -> PullDone {
    let mut registry = PluginRegistry::load(config, &user_plugins_dir());
    let pull = pull_all_into_store(&mut registry, store, only.as_deref());
    PullDone {
        workspace,
        outcome: runtime.block_on(pull),
        registry,
        only,
    }
}

fn apply_pull(state: &mut AppState, done: PullDone) {
    if done.workspace != state.workspace {
        // Finished after a workspace switch: its registry and counts belong elsewhere.
        return;
    }
    state.finish_pull(
        done.registry,
        &done.outcome.reports,
        done.only,
        done.outcome.counts_warning,
    );
}

#[tokio::test]
async fn pull_done_warns_when_counts_are_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let store = WorkStore::open(root.path().join("test.db")).unwrap();
    let cfg = AppConfig::default();
    let mut state = AppState::new(
        store.clone(),
        cfg.clone(),
        "test",
        false,
        Theme::default(),
        IconSet::unicode(),
    );
    let mut registry = PluginRegistry::from_manifests(crate::plugins::builtin_manifests(), &cfg);
    registry.set_enabled("outlook", false);
    rusqlite::Connection::open(store.db_path())
        .unwrap()
        .execute_batch("DROP TABLE inbox_items")
        .unwrap();
    let only = Some("outlook".to_string());
    let outcome = pull_all_into_store(&mut registry, &store, only.as_deref()).await;
    apply_pull(
        &mut state,
        PullDone {
            workspace: "test".into(),
            registry,
            outcome,
            only,
        },
    );
    let toast = state.toasts.visible().last().unwrap();
    assert_eq!(toast.level, bitefoundry_tui_chrome::ToastLevel::Warning);
    assert!(toast.message.contains("counts unavailable"));
    assert!(!toast.message.contains("0 new"));
}

/// Opens (or creates) another workspace database and swaps it in, keeping the layout.
fn switch_workspace(state: &mut AppState, name: &str) {
    let path = workspace_db_path(name);
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            state
                .toasts
                .error(format!("Couldn't create {}: {err}", parent.display()));
            return;
        }
    }
    let store = match WorkStore::open(&path) {
        Ok(store) => store,
        Err(err) => {
            state
                .toasts
                .error(format!("Couldn't open workspace {name}: {err:#}"));
            return;
        }
    };
    let mut config = state.config.clone();
    config.active_workspace = name.to_string();
    let saved = config.save();

    let theme = state.theme.clone();
    let mut next = AppState::new(store, config, name, false, theme, state.icons);
    // Keep reader request ids monotonic so a late fetch never lands in a new Reader.
    next.reader_request_seq = state.reader_request_seq;
    next.sidebar_width = state.sidebar_width;
    next.inspector_width = state.inspector_width;
    next.zoomed = state.zoomed;
    next.set_view(state.active_view);
    match saved {
        Ok(()) => next.toasts.success(format!("Switched to {name}")),
        Err(err) => next.toasts.warn(format!(
            "Switched to {name} · not saved as default: {err:#}"
        )),
    }
    next.request_pull(None);
    *state = next;
}

/// Writes a queued OSC 52 clipboard sequence (works over SSH and inside tmux).
fn flush_osc52(state: &mut AppState) {
    if let Some(sequence) = state.pending_osc52.take() {
        let mut stdout = io::stdout().lock();
        if stdout.write_all(sequence.as_bytes()).is_ok() {
            let _ = stdout.flush();
        }
    }
}

fn refresh_deadline(state: &AppState, now: Instant) -> Option<Instant> {
    if state.demo {
        return None;
    }
    let secs = state.config.inbox_refresh_secs.max(MIN_REFRESH_SECS);
    now.checked_add(Duration::from_secs(secs))
}

/// Sleeps until `deadline`, or forever when nothing is scheduled (0% idle CPU).
async fn wait_for(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(TokioInstant::from_std(at)).await,
        None => std::future::pending::<()>().await,
    }
}
