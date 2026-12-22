//! Command-line interface: clap definitions and dispatch for every `bitefoundry-workstack`
//! subcommand (TUI launch, tasks, OKRs, inbox, reviews, reports, plugins, HTTP API, MCP).

use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{anyhow, bail, Context, Result};
use bitefoundry_mcp::DEFAULT_MAX_OUTPUT_CHARS;
use bitefoundry_runtime::{
    read_required_text_input, read_text_input, sanitize_terminal_inline, sanitize_terminal_text,
    updater::{check_or_apply_update, UpdaterConfig},
    write_atomic_no_follow,
};
use bitefoundry_serve::ServeOptions;
use chrono::{Datelike, Duration, Local, NaiveDate};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    config::{self, AppConfig},
    domain::{
        build_day_review, build_task_context, build_weekly_summary, compute_focus_board,
        parse_quick_add,
        quick_add::{format_minutes, parse_due_token},
        render_daily_markdown, render_task_context_markdown, render_weekly_markdown,
    },
    mcp::{http_mcp_config, run_mcp},
    models::{
        CheckpointMeta, FocusItem, InboxItem, InboxStatus, NewTask, ObjectiveWithKrs, Priority,
        Subtask, Task, TaskDetail, TaskPatch, TaskStatus, WorklogEntry,
    },
    plugins::{pull_all_into_store, resolve_program, PluginRegistry},
    serve::{serve_http, DEFAULT_PORT},
    shell_alias::{run_alias_command, AliasCommand},
    storage::{seed_demo_workspace, WorkStore},
    tui::{run_tui, TuiLaunchOptions},
};

const BIN_NAME: &str = "bitefoundry-workstack";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_UPDATE_REPO: &str = "BiteFoundry/workstack";
const UPDATE_TOKEN_ENV_VARS: [&str; 3] = ["WORKSTACK_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];
const OBSIDIAN_BIN: &str = "bitefoundry-obsidian";
const OBSIDIAN_TIMEOUT_SECS: u64 = 30;
const SERVE_TOKEN_ENV: &str = "WORKSTACK_TOKEN";

/// Failure whose details the command already printed (e.g. a JSON pull report or a doctor
/// report): `main` exits non-zero without printing a second error.
#[derive(Debug)]
pub struct AlreadyReported;

impl std::fmt::Display for AlreadyReported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the command failed; see the output above")
    }
}

impl std::error::Error for AlreadyReported {}

const AFTER_HELP: &str = "\
Examples:
  bitefoundry-workstack --demo                 Launch the TUI with rich demo data
  bitefoundry-workstack tasks add \"Ship v0.1 !P1 @내일 #release ~45m ^O-001\"
  bitefoundry-workstack focus                  Ranked Focus queue
  bitefoundry-workstack inbox pull             Pull items from installed apps
  bitefoundry-workstack context T-0001 --md    AI-ready task context
  bitefoundry-workstack report weekly --to-obsidian";

// ---------------------------------------------------------------------------------------------
// Clap definitions
// ---------------------------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(
    name = "bitefoundry-workstack",
    version,
    about = "Work App Multiplexer & personal execution hub",
    after_help = AFTER_HELP
)]
pub struct Cli {
    /// Workspace to use (defaults to the active workspace in config.toml)
    #[arg(short = 'w', long, global = true, value_name = "NAME")]
    pub workspace: Option<String>,

    /// Use an in-memory workspace seeded with rich demo data
    #[arg(long, global = true)]
    pub demo: bool,

    /// Theme override for this session (e.g. tokyo-night)
    #[arg(long, global = true, value_name = "NAME")]
    pub theme: Option<String>,

    /// Use plain ASCII glyphs instead of Nerd Font icons
    #[arg(long, global = true)]
    pub no_nerd_fonts: bool,

    /// Print machine-readable JSON (runtime errors become JSON envelopes; argument parse errors exit 2 on stderr)
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Launch the 3-pane TUI Multiplexer (default when no command is given)
    Tui,
    /// Show the ranked Focus queue
    Focus,
    /// Create, update, and move tasks
    #[command(alias = "task")]
    Tasks {
        #[command(subcommand)]
        cmd: TasksCommand,
    },
    /// Manage quarterly Objectives & Key Results
    Okr {
        #[command(subcommand)]
        cmd: OkrCommand,
    },
    /// Unified plugin inbox: list, capture, pull, convert, link, dismiss
    Inbox {
        #[command(subcommand)]
        cmd: InboxCommand,
    },
    /// Show the daily review (defaults to today)
    Review {
        /// Day to review (YYYY-MM-DD, today, yesterday, 어제)
        day: Option<String>,
    },
    /// Record a check-in (defaults to the current HH:MM)
    Checkin {
        /// Check-in time text, e.g. 09:15
        time: Option<String>,
        /// Day to record the check-in for
        #[arg(long)]
        day: Option<String>,
    },
    /// Add a worklog note, optionally tied to a task with minutes spent
    Log {
        /// Worklog text (or --text-file)
        text: Option<String>,
        /// Read the worklog text from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        text_file: Option<PathBuf>,
        /// Task ID this work belongs to
        #[arg(long)]
        task: Option<String>,
        /// Minutes spent
        #[arg(long)]
        minutes: Option<i64>,
        /// Day to log against (defaults to today)
        #[arg(long)]
        day: Option<String>,
    },
    /// Save a structured checkpoint (done / next / blockers) on a task
    Checkpoint {
        /// Task ID
        task_id: String,
        /// One-line summary (or --summary-file)
        summary: Option<String>,
        /// Read the summary from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        summary_file: Option<PathBuf>,
        /// Completed item (repeatable)
        #[arg(long)]
        done: Vec<String>,
        /// Next step (repeatable)
        #[arg(long)]
        next: Vec<String>,
        /// Blocker (repeatable)
        #[arg(long)]
        blocker: Vec<String>,
        /// Day to record the checkpoint for (defaults to today)
        #[arg(long)]
        day: Option<String>,
    },
    /// Show the 7-day weekly summary
    Weekly {
        /// Last day of the 7-day window (defaults to today)
        #[arg(long)]
        end: Option<String>,
    },
    /// Render a Markdown report (daily or weekly)
    Report {
        /// Report kind: daily or weekly
        #[arg(default_value = "weekly")]
        kind: String,
        /// Write the report to this file
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Append the report to today's Obsidian daily note via bitefoundry-obsidian
        #[arg(long)]
        to_obsidian: bool,
        /// Anchor day (daily: the day itself; weekly: last day of the window)
        #[arg(long)]
        day: Option<String>,
    },
    /// List, enable, disable, or open app plugins
    Plugins {
        #[command(subcommand)]
        cmd: PluginsCommand,
    },
    /// Print AI-ready context for a task (Markdown unless --json)
    Context {
        /// Task ID
        id: String,
        /// Always print Markdown, even with --json
        #[arg(long)]
        md: bool,
    },
    /// Full-text search across tasks, objectives, worklogs, and inbox items
    Search {
        /// Search query (Korean and English supported)
        query: String,
        /// Maximum number of hits
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Run the hardened loopback HTTP API
    Serve {
        /// Bind address
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Fixed Bearer token clients must send (default: $WORKSTACK_TOKEN, else a per-session
        /// token printed at startup). Required for non-loopback binds.
        #[arg(long, value_name = "SECRET")]
        token: Option<String>,
        /// Browser origin allowed to call the API, e.g. http://localhost:5173 (repeatable)
        #[arg(long = "allow-origin", value_name = "ORIGIN")]
        allow_origin: Vec<String>,
        /// Serve loopback without any token (loopback binds only)
        #[arg(long)]
        allow_keyless: bool,
        /// Let HTTP MCP clients (`POST /mcp`) list and call write tools (default: read-only)
        #[arg(long)]
        mcp_allow_write: bool,
        /// Maximum characters of HTTP MCP tool output before it is truncated
        #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_OUTPUT_CHARS)]
        mcp_max_output_chars: usize,
    },
    /// Run the stdio MCP server
    Mcp {
        /// Expose read-only tools only
        #[arg(long)]
        read_only: bool,
        /// Maximum characters of tool output before it is truncated
        #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_OUTPUT_CHARS)]
        max_output_chars: usize,
    },
    /// Show config/data paths, workspace database status, and plugin health
    Doctor {
        /// Back up a corrupt database and create an empty workspace
        #[arg(long)]
        repair: bool,
    },
    /// Check for or install the latest release
    Update {
        /// Only check; do not install
        #[arg(long)]
        check: bool,
        /// Reinstall even when already up to date
        #[arg(long)]
        force: bool,
        /// GitHub repository (owner/name)
        #[arg(long, default_value = DEFAULT_UPDATE_REPO)]
        repo: String,
    },
    /// Manage an optional short shell alias (e.g. `ws`)
    Alias {
        #[command(subcommand)]
        cmd: AliasCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum TasksCommand {
    /// List tasks, optionally filtered by status (open, started, done, dropped)
    List {
        /// Status filter
        status: Option<String>,
    },
    /// Show a task with steps, dependencies, and recent log
    Show {
        /// Task ID
        id: String,
    },
    /// Add a task; shorthand in the text is parsed (!P1 @내일 #tag ~45m ^O-001)
    Add {
        /// Title with optional shorthand tokens
        text: String,
        /// Markdown details
        #[arg(long)]
        detail: Option<String>,
        /// Read the Markdown details from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        detail_file: Option<PathBuf>,
        /// Priority (P0..P3), overrides `!P1` shorthand
        #[arg(long)]
        priority: Option<String>,
        /// Due date (YYYY-MM-DD, today, 내일, +3d, fri), overrides `@` shorthand
        #[arg(long)]
        due: Option<String>,
        /// Objective IDs (comma-separated), overrides `^O-001` shorthand
        #[arg(long)]
        goal: Option<String>,
    },
    /// Update task fields (`--due none` / `--goal none` clear them)
    Update {
        /// Task ID
        id: String,
        /// New title
        #[arg(long)]
        title: Option<String>,
        /// New Markdown details
        #[arg(long)]
        detail: Option<String>,
        /// Read the new Markdown details from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        detail_file: Option<PathBuf>,
        /// New priority (P0..P3)
        #[arg(long)]
        priority: Option<String>,
        /// New due date, or `none` to clear
        #[arg(long)]
        due: Option<String>,
        /// Objective IDs (comma-separated), or `none` to clear
        #[arg(long)]
        goal: Option<String>,
    },
    /// Mark a task as started
    Start {
        /// Task ID
        id: String,
    },
    /// Mark a task as done
    Done {
        /// Task ID
        id: String,
    },
    /// Reopen a task
    Reopen {
        /// Task ID
        id: String,
    },
    /// Drop a task
    Drop {
        /// Task ID
        id: String,
    },
    /// Permanently delete a task
    Delete {
        /// Task ID
        id: String,
    },
    /// Manage checklist steps
    Subtask {
        #[command(subcommand)]
        cmd: SubtaskCommand,
    },
    /// Manage blocking dependencies
    Dep {
        #[command(subcommand)]
        cmd: DepCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum SubtaskCommand {
    /// Add a step to a task
    Add {
        /// Task ID
        task_id: String,
        /// Step title
        title: String,
    },
    /// Toggle a step done/undone
    Toggle {
        /// Step ID (see `tasks subtask list`)
        subtask_id: i64,
    },
    /// List a task's steps
    List {
        /// Task ID
        task_id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum DepCommand {
    /// Mark TASK_ID as blocked by BLOCKER_ID
    Add {
        /// Blocked task ID
        task_id: String,
        /// Blocking task ID
        blocker_id: String,
    },
    /// Remove a blocking dependency
    Remove {
        /// Blocked task ID
        task_id: String,
        /// Blocking task ID
        blocker_id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum OkrCommand {
    /// List objectives with key results and progress
    List,
    /// Add an objective
    Add {
        /// Objective title
        title: String,
        /// Quarter, e.g. 2026-Q4 (defaults to the current quarter)
        #[arg(long)]
        quarter: Option<String>,
    },
    /// Add a key result to an objective
    Kr {
        /// Objective ID
        objective_id: String,
        /// Key result title
        title: String,
        /// Target description
        #[arg(long, default_value = "")]
        target: String,
    },
    /// Set key result progress (0-100)
    Progress {
        /// Key result ID
        kr_id: String,
        /// Progress percentage
        progress: u8,
    },
    /// Permanently delete an objective and its key results
    Delete {
        /// Objective ID
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum InboxCommand {
    /// List inbox items (untriaged only unless --all)
    List {
        /// Only show items from this plugin
        #[arg(long)]
        plugin: Option<String>,
        /// Include linked, converted, and dismissed items
        #[arg(long)]
        all: bool,
    },
    /// Capture an item manually
    Add {
        /// Item title
        title: String,
        /// Summary text
        #[arg(long)]
        summary: Option<String>,
        /// Read the summary from this file (`-` reads stdin)
        #[arg(long, value_name = "PATH")]
        summary_file: Option<PathBuf>,
        /// Source URL
        #[arg(long)]
        url: Option<String>,
    },
    /// Pull new items from installed, enabled plugins
    Pull {
        /// Only pull from this plugin
        plugin: Option<String>,
    },
    /// Convert an inbox item into a task
    Convert {
        /// Inbox item ID
        id: String,
        /// Priority for the new task (P0..P3)
        #[arg(long)]
        priority: Option<String>,
    },
    /// Link an inbox item to an existing task
    Link {
        /// Inbox item ID
        id: String,
        /// Task ID
        task_id: String,
    },
    /// Dismiss an inbox item
    Dismiss {
        /// Inbox item ID
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum PluginsCommand {
    /// List known app plugins with install status and unread counts
    List,
    /// Enable a plugin
    Enable {
        /// Plugin ID (e.g. outlook)
        id: String,
    },
    /// Disable a plugin
    Disable {
        /// Plugin ID (e.g. outlook)
        id: String,
    },
    /// Open a plugin's own terminal UI
    Open {
        /// Plugin ID (e.g. outlook)
        id: String,
    },
}

// ---------------------------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------------------------

struct Globals {
    workspace: Option<String>,
    demo: bool,
    theme: Option<String>,
    no_nerd_fonts: bool,
    json: bool,
}

/// An opened workspace plus the resolved global options for one invocation.
struct Session {
    store: WorkStore,
    config: AppConfig,
    workspace: String,
    demo: bool,
    theme: Option<String>,
    no_nerd_fonts: bool,
    json: bool,
    today: NaiveDate,
}

impl Session {
    fn open(globals: Globals) -> Result<Self> {
        let cfg = AppConfig::load()?;
        let workspace = resolve_workspace(globals.workspace.as_deref(), &cfg);
        let today = local_today();
        let store = open_store(&workspace, globals.demo, today)?;
        Ok(Self {
            store,
            config: cfg,
            workspace,
            demo: globals.demo,
            theme: globals.theme,
            no_nerd_fonts: globals.no_nerd_fonts,
            json: globals.json,
            today,
        })
    }
}

/// Runs a parsed CLI invocation. With no subcommand, launches the TUI.
pub async fn run(cli: Cli) -> Result<()> {
    let Cli {
        workspace,
        demo,
        theme,
        no_nerd_fonts,
        json,
        command,
    } = cli;
    let globals = Globals {
        workspace,
        demo,
        theme,
        no_nerd_fonts,
        json,
    };

    match command.unwrap_or(Command::Tui) {
        Command::Tui => launch_tui(Session::open(globals)?).await,
        Command::Focus => cmd_focus(&Session::open(globals)?),
        Command::Tasks { cmd } => cmd_tasks(&Session::open(globals)?, cmd),
        Command::Okr { cmd } => cmd_okr(&Session::open(globals)?, cmd),
        Command::Inbox { cmd } => {
            let session = Session::open(globals)?;
            cmd_inbox(&session, cmd).await
        }
        Command::Review { day } => cmd_review(&Session::open(globals)?, day.as_deref()),
        Command::Checkin { time, day } => {
            cmd_checkin(&Session::open(globals)?, time.as_deref(), day.as_deref())
        }
        Command::Log {
            text,
            text_file,
            task,
            minutes,
            day,
        } => cmd_log(
            &Session::open(globals)?,
            &read_required_text_input(text.as_deref(), text_file.as_deref(), "worklog text")?,
            task.as_deref(),
            minutes,
            day.as_deref(),
        ),
        Command::Checkpoint {
            task_id,
            summary,
            summary_file,
            done,
            next,
            blocker,
            day,
        } => {
            let meta = CheckpointMeta {
                done,
                next,
                blockers: blocker,
            };
            let summary = read_required_text_input(
                summary.as_deref(),
                summary_file.as_deref(),
                "checkpoint summary",
            )?;
            cmd_checkpoint(
                &Session::open(globals)?,
                &task_id,
                &summary,
                meta,
                day.as_deref(),
            )
        }
        Command::Weekly { end } => cmd_weekly(&Session::open(globals)?, end.as_deref()),
        Command::Report {
            kind,
            out,
            to_obsidian,
            day,
        } => {
            let session = Session::open(globals)?;
            cmd_report(&session, &kind, out.as_deref(), to_obsidian, day.as_deref()).await
        }
        Command::Plugins { cmd } => {
            let session = Session::open(globals)?;
            cmd_plugins(&session, cmd).await
        }
        Command::Context { id, md } => cmd_context(&Session::open(globals)?, &id, md),
        Command::Search { query, limit } => cmd_search(&Session::open(globals)?, &query, limit),
        Command::Serve {
            host,
            port,
            token,
            allow_origin,
            allow_keyless,
            mcp_allow_write,
            mcp_max_output_chars,
        } => {
            let session = Session::open(globals)?;
            let opts = ServeOptions {
                bind: host,
                token: token.or_else(|| std::env::var(SERVE_TOKEN_ENV).ok()),
                allow_keyless,
                allowed_origins: allow_origin,
                ..ServeOptions::loopback(port)
            };
            let mcp = http_mcp_config(mcp_allow_write, mcp_max_output_chars);
            serve_http(session.store, session.config, &opts, mcp).await
        }
        Command::Mcp {
            read_only,
            max_output_chars,
        } => {
            let session = Session::open(globals)?;
            run_mcp(session.store, session.config, read_only, max_output_chars).await
        }
        Command::Doctor { repair } => cmd_doctor(&globals, repair),
        Command::Update { check, force, repo } => {
            cmd_update(globals.json, check, force, &repo).await
        }
        Command::Alias { cmd } => run_alias_command(cmd, globals.json),
    }
}

async fn launch_tui(session: Session) -> Result<()> {
    let opts = TuiLaunchOptions {
        workspace: session.workspace,
        demo: session.demo,
        theme_override: session.theme,
        no_nerd_fonts: session.no_nerd_fonts,
    };
    run_tui(session.store, session.config, opts).await
}

fn open_store(workspace: &str, demo: bool, today: NaiveDate) -> Result<WorkStore> {
    if demo {
        let store =
            WorkStore::open_in_memory().context("failed to open in-memory demo workspace")?;
        seed_demo_workspace(&store, today).context("failed to seed demo workspace")?;
        return Ok(store);
    }
    let path = config::workspace_db_path(workspace);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create data directory: {}", parent.display()))?;
    }
    let created = !path.exists();
    let store = WorkStore::open(&path).map_err(|err| {
        if bitefoundry_sqlite::is_corruption_error(&err) {
            err.context(repair_hint(workspace))
        } else {
            err
        }
    })?;
    if created {
        // Make a mistyped `-w` visible; the first workspace ever created needs no notice.
        let existing: Vec<String> = config::list_workspaces()
            .into_iter()
            .filter(|name| name != workspace && config::workspace_db_path(name).exists())
            .collect();
        if !existing.is_empty() {
            eprintln!(
                "Created new workspace '{}' (existing: {})",
                clean(workspace),
                clean(&existing.join(", "))
            );
        }
    }
    Ok(store)
}

fn resolve_workspace(flag: Option<&str>, cfg: &AppConfig) -> String {
    config::sanitize_workspace_name(flag.unwrap_or(&cfg.active_workspace))
}

fn local_today() -> NaiveDate {
    Local::now().date_naive()
}

// ---------------------------------------------------------------------------------------------
// Focus, tasks, OKRs
// ---------------------------------------------------------------------------------------------

fn cmd_focus(s: &Session) -> Result<()> {
    let board = compute_focus_board(&s.store, s.today)?;
    if s.json {
        return print_json(&board);
    }
    let checkin = board
        .today_checkin
        .as_deref()
        .map(|time| format!(" · checked in {}", clean(time)))
        .unwrap_or_default();
    println!(
        "Focus — {}{checkin} · {} done today",
        board.day, board.completed_today
    );
    if board.queue.is_empty() {
        println!("  Nothing actionable right now. Capture something with `{BIN_NAME} tasks add`.");
    }
    for (index, item) in board.queue.iter().enumerate() {
        println!("{:>3}. {}", index + 1, focus_line(item));
    }
    if !board.blocked.is_empty() {
        println!();
        println!("Blocked");
        for item in &board.blocked {
            println!("   - {}", focus_line(item));
        }
    }
    Ok(())
}

fn cmd_tasks(s: &Session, cmd: TasksCommand) -> Result<()> {
    match cmd {
        TasksCommand::List { status } => {
            let filter = match status.as_deref().map(str::trim) {
                None | Some("" | "all") => None,
                Some(raw) => Some(parse_status(raw)?),
            };
            let tasks = s.store.list_tasks(filter)?;
            if s.json {
                return print_json(&tasks);
            }
            if tasks.is_empty() {
                println!("No tasks yet — try `{BIN_NAME} tasks add \"Draft spec !P1\"`.");
            }
            for task in &tasks {
                println!("{}", task_line(task));
            }
            Ok(())
        }
        TasksCommand::Show { id } => {
            let id = normalize_id(&id);
            let detail = s
                .store
                .get_task_detail(&id)?
                .ok_or_else(|| not_found("task", &id))?;
            if s.json {
                return print_json(&detail);
            }
            print_task_detail(&detail);
            Ok(())
        }
        TasksCommand::Add {
            text,
            detail,
            detail_file,
            priority,
            due,
            goal,
        } => {
            let detail = read_text_input(detail.as_deref(), detail_file.as_deref())?;
            let new = build_new_task(
                &text,
                detail,
                priority.as_deref(),
                due.as_deref(),
                goal.as_deref(),
                s.today,
            )?;
            let task = s.store.create_task(new)?;
            emit(s, &task, || format!("Created {}", task_line(&task)))
        }
        TasksCommand::Update {
            id,
            title,
            detail,
            detail_file,
            priority,
            due,
            goal,
        } => {
            let detail = read_text_input(detail.as_deref(), detail_file.as_deref())?;
            let patch = build_task_patch(
                title,
                detail,
                priority.as_deref(),
                due.as_deref(),
                goal.as_deref(),
                s.today,
            )?;
            let task = s.store.update_task(&normalize_id(&id), patch)?;
            emit(s, &task, || format!("Updated {}", task_line(&task)))
        }
        TasksCommand::Start { id } => set_status(s, &id, TaskStatus::Started),
        TasksCommand::Done { id } => set_status(s, &id, TaskStatus::Done),
        TasksCommand::Reopen { id } => set_status(s, &id, TaskStatus::Open),
        TasksCommand::Drop { id } => set_status(s, &id, TaskStatus::Dropped),
        TasksCommand::Delete { id } => {
            let id = normalize_id(&id);
            if !s.store.delete_task(&id)? {
                return Err(not_found("task", &id));
            }
            emit(s, &json!({ "deleted": id }), || format!("Deleted {id}"))
        }
        TasksCommand::Subtask { cmd } => cmd_subtasks(s, cmd),
        TasksCommand::Dep { cmd } => cmd_deps(s, cmd),
    }
}

fn set_status(s: &Session, raw_id: &str, status: TaskStatus) -> Result<()> {
    let id = normalize_id(raw_id);
    let task = s.store.set_task_status(&id, status)?;
    if s.json {
        return print_json(&task);
    }
    let verb = match status {
        TaskStatus::Open => "Reopened",
        TaskStatus::Started => "Started",
        TaskStatus::Done => "Completed",
        TaskStatus::Dropped => "Dropped",
    };
    let blockers = if status == TaskStatus::Done {
        open_blockers(&s.store, &task.id)?
    } else {
        Vec::new()
    };
    let note = if blockers.is_empty() {
        String::new()
    } else {
        format!(" (note: blocker {} still open)", blockers.join(", "))
    };
    println!("{verb} {} · {}{note}", task.id, clean(&task.title));
    Ok(())
}

fn open_blockers(store: &WorkStore, task_id: &str) -> Result<Vec<String>> {
    let Some(detail) = store.get_task_detail(task_id)? else {
        return Ok(Vec::new());
    };
    let mut open = Vec::new();
    for blocker_id in detail.blocker_ids {
        if store
            .get_task(&blocker_id)?
            .is_some_and(|task| task.status.is_active())
        {
            open.push(blocker_id);
        }
    }
    Ok(open)
}

fn cmd_subtasks(s: &Session, cmd: SubtaskCommand) -> Result<()> {
    match cmd {
        SubtaskCommand::Add { task_id, title } => {
            let subtask = s.store.add_subtask(&normalize_id(&task_id), &title)?;
            emit(s, &subtask, || {
                format!("Added to {}: {}", subtask.task_id, subtask_line(&subtask))
            })
        }
        SubtaskCommand::Toggle { subtask_id } => {
            let subtask = s.store.toggle_subtask(subtask_id)?;
            emit(s, &subtask, || subtask_line(&subtask))
        }
        SubtaskCommand::List { task_id } => {
            let task_id = normalize_id(&task_id);
            let subtasks = s.store.list_subtasks(&task_id)?;
            if s.json {
                return print_json(&subtasks);
            }
            if subtasks.is_empty() {
                println!("{task_id} has no steps yet.");
            }
            for subtask in &subtasks {
                println!("{}", subtask_line(subtask));
            }
            Ok(())
        }
    }
}

fn cmd_deps(s: &Session, cmd: DepCommand) -> Result<()> {
    match cmd {
        DepCommand::Add {
            task_id,
            blocker_id,
        } => {
            let (task_id, blocker_id) = (normalize_id(&task_id), normalize_id(&blocker_id));
            s.store.add_dependency(&task_id, &blocker_id)?;
            emit(
                s,
                &json!({ "task_id": task_id, "blocker_id": blocker_id, "added": true }),
                || format!("{task_id} is now blocked by {blocker_id}"),
            )
        }
        DepCommand::Remove {
            task_id,
            blocker_id,
        } => {
            let (task_id, blocker_id) = (normalize_id(&task_id), normalize_id(&blocker_id));
            let removed = s.store.remove_dependency(&task_id, &blocker_id)?;
            emit(
                s,
                &json!({ "task_id": task_id, "blocker_id": blocker_id, "removed": removed }),
                || {
                    if removed {
                        format!("{task_id} is no longer blocked by {blocker_id}")
                    } else {
                        format!("{task_id} was not blocked by {blocker_id}")
                    }
                },
            )
        }
    }
}

fn cmd_okr(s: &Session, cmd: OkrCommand) -> Result<()> {
    match cmd {
        OkrCommand::List => {
            let objectives = s.store.list_objectives()?;
            if s.json {
                return print_json(&objectives);
            }
            if objectives.is_empty() {
                println!("No objectives yet. Add one with `{BIN_NAME} okr add \"Ship v0.1\"`.");
            }
            for objective in &objectives {
                print_objective(objective);
            }
            Ok(())
        }
        OkrCommand::Add { title, quarter } => {
            let quarter = quarter
                .map(|q| q.trim().to_ascii_uppercase())
                .filter(|q| !q.is_empty())
                .unwrap_or_else(|| quarter_for(s.today));
            let objective = s.store.create_objective(&quarter, &title)?;
            emit(s, &objective, || {
                format!(
                    "Created {} · {} ({})",
                    objective.id,
                    clean(&objective.title),
                    clean(&objective.quarter)
                )
            })
        }
        OkrCommand::Kr {
            objective_id,
            title,
            target,
        } => {
            let kr = s
                .store
                .add_key_result(&normalize_id(&objective_id), &title, &target)?;
            emit(s, &kr, || {
                format!(
                    "Added {} to {} · {}",
                    kr.id,
                    kr.objective_id,
                    clean(&kr.title)
                )
            })
        }
        OkrCommand::Progress { kr_id, progress } => {
            let kr = s.store.set_kr_progress(&normalize_id(&kr_id), progress)?;
            emit(s, &kr, || {
                format!(
                    "{} · {} {} {}%",
                    kr.id,
                    clean(&kr.title),
                    progress_bar(kr.progress),
                    kr.progress
                )
            })
        }
        OkrCommand::Delete { id } => {
            let id = normalize_id(&id);
            if !s.store.delete_objective(&id)? {
                return Err(not_found("objective", &id));
            }
            emit(s, &json!({ "deleted": id }), || format!("Deleted {id}"))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Inbox & plugins
// ---------------------------------------------------------------------------------------------

async fn cmd_inbox(s: &Session, cmd: InboxCommand) -> Result<()> {
    match cmd {
        InboxCommand::List { plugin, all } => {
            let plugin = plugin
                .as_deref()
                .map(plugin_key)
                .filter(|id| !id.is_empty());
            let items = s.store.list_inbox(plugin.as_deref(), all)?;
            if s.json {
                return print_json(&items);
            }
            if items.is_empty() {
                println!("Inbox is clear. Pull from your apps with `{BIN_NAME} inbox pull`.");
            }
            for item in &items {
                println!("{}", inbox_line(item));
            }
            Ok(())
        }
        InboxCommand::Add {
            title,
            summary,
            summary_file,
            url,
        } => {
            let summary = read_text_input(summary.as_deref(), summary_file.as_deref())?;
            let summary = summary.unwrap_or_default();
            let item = s.store.add_manual_inbox(&title, &summary, url.as_deref())?;
            emit(s, &item, || format!("Captured {}", inbox_line(&item)))
        }
        InboxCommand::Pull { plugin } => cmd_inbox_pull(s, plugin.as_deref()).await,
        InboxCommand::Convert { id, priority } => {
            let id = normalize_id(&id);
            let priority = priority.as_deref().map(parse_priority).transpose()?;
            let task = s.store.convert_inbox_to_task(&id, priority)?;
            emit(s, &task, || {
                format!("Converted {id} → {}", task_line(&task))
            })
        }
        InboxCommand::Link { id, task_id } => {
            let item = s
                .store
                .link_inbox_to_task(&normalize_id(&id), &normalize_id(&task_id))?;
            emit(s, &item, || format!("Linked {}", inbox_line(&item)))
        }
        InboxCommand::Dismiss { id } => {
            let item =
                s.store
                    .set_inbox_status(&normalize_id(&id), InboxStatus::Dismissed, None)?;
            emit(s, &item, || format!("Dismissed {}", inbox_line(&item)))
        }
    }
}

async fn cmd_inbox_pull(s: &Session, plugin: Option<&str>) -> Result<()> {
    let mut registry = PluginRegistry::load(&s.config, &config::user_plugins_dir());
    let only = plugin.map(plugin_key).filter(|id| !id.is_empty());
    if let Some(id) = only.as_deref() {
        if registry.get(id).is_none() {
            return Err(unknown_plugin(id));
        }
    }

    let before = s.store.inbox_counts_by_plugin();
    let outcome = pull_all_into_store(&mut registry, &s.store, only.as_deref()).await;
    let reports = outcome.reports;
    let warning = outcome.counts_warning.or_else(|| {
        before
            .as_ref()
            .err()
            .map(|e| format!("Initial inbox counts unavailable: {e}"))
    });
    let new_items = before.ok().zip(outcome.counts).map(|(before, after)| {
        after
            .iter()
            .map(|(id, n)| n.saturating_sub(*before.get(id).unwrap_or(&0)))
            .sum::<usize>()
    });
    let failed = !reports.is_empty()
        && reports.iter().all(|report| !report.is_ok())
        && reports.iter().any(|report| !report.muted);
    if s.json {
        let warnings: Vec<_> = warning.into_iter().collect();
        print_json(&json!({ "new_items": new_items, "reports": reports, "warnings": warnings }))?;
        return reported_outcome(failed);
    }
    if let Some(warning) = warning {
        eprintln!("Warning: {}", clean(&warning));
    }
    if reports.is_empty() {
        println!("No enabled plugins are installed yet. See `{BIN_NAME} plugins list`.");
        return Ok(());
    }
    for report in &reports {
        println!("  {}", clean(&report.summary_line()));
    }
    if let Some(total) = new_items {
        println!(
            "Pulled {total} new inbox item(s) from {} app(s).",
            reports.len()
        );
    }
    reported_outcome(failed)
}

/// `Ok`, or [`AlreadyReported`] when the printed result shows a failure.
fn reported_outcome(failed: bool) -> Result<()> {
    if failed {
        Err(AlreadyReported.into())
    } else {
        Ok(())
    }
}

async fn cmd_plugins(s: &Session, cmd: PluginsCommand) -> Result<()> {
    let registry = PluginRegistry::load(&s.config, &config::user_plugins_dir());
    match cmd {
        PluginsCommand::List => {
            let counts = s.store.inbox_counts_by_plugin()?;
            let rows = plugin_rows(&registry, &s.config, &counts);
            for w in registry.warnings() {
                eprintln!("Warning: {}", clean(w));
            }
            if s.json {
                return print_json(&rows);
            }
            print_plugin_rows(&rows, !s.no_nerd_fonts);
            Ok(())
        }
        PluginsCommand::Enable { id } => toggle_plugin(s, &registry, &id, true),
        PluginsCommand::Disable { id } => toggle_plugin(s, &registry, &id, false),
        PluginsCommand::Open { id } => open_plugin(&registry, &id).await,
    }
}

fn toggle_plugin(
    s: &Session,
    registry: &PluginRegistry,
    raw_id: &str,
    enabled: bool,
) -> Result<()> {
    let id = plugin_key(raw_id);
    if registry.get(&id).is_none() {
        return Err(unknown_plugin(raw_id));
    }
    let mut cfg = s.config.clone();
    cfg.set_plugin_enabled(&id, enabled);
    let dir = config::config_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create config directory: {}", dir.display()))?;
    cfg.save()?;
    let verb = if enabled { "Enabled" } else { "Disabled" };
    emit(s, &json!({ "id": id, "enabled": enabled }), || {
        format!("{verb} plugin {}", clean(&id))
    })
}

async fn open_plugin(registry: &PluginRegistry, raw_id: &str) -> Result<()> {
    let id = plugin_key(raw_id);
    let status = registry.get(&id).ok_or_else(|| unknown_plugin(raw_id))?;
    let (program, args) = PluginRegistry::tui_command(&status.manifest)
        .ok_or_else(|| anyhow!("plugin '{}' does not provide a terminal UI", clean(&id)))?;
    let exit = match tokio::process::Command::new(&program)
        .args(args)
        .status()
        .await
    {
        Ok(exit) => exit,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            bail!("`{}` is not installed or not on PATH", clean(&program))
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to launch `{}`", clean(&program)));
        }
    };
    if !exit.success() {
        bail!("`{}` exited with {exit}", clean(&program));
    }
    Ok(())
}

/// Display projection of a registry entry, so CLI output stays stable regardless of how the
/// registry nests manifest and runtime status fields.
#[derive(Debug, Clone, Serialize)]
struct PluginRow {
    id: String,
    name: String,
    icon: String,
    installed: bool,
    enabled: bool,
    unread: usize,
    note: Option<String>,
}

fn plugin_rows(
    registry: &PluginRegistry,
    cfg: &AppConfig,
    counts: &HashMap<String, usize>,
) -> Vec<PluginRow> {
    registry
        .list()
        .iter()
        .filter_map(|status| {
            let value = serde_json::to_value(status).ok()?;
            let view = JsonView(&value);
            let id = view.text(&["id", "plugin_id"])?;
            Some(PluginRow {
                name: view
                    .text(&["name", "display_name", "label"])
                    .unwrap_or_else(|| id.clone()),
                icon: view.text(&["icon"]).unwrap_or_default(),
                installed: view
                    .flag(&["installed", "is_installed", "available"])
                    .unwrap_or(false),
                enabled: view
                    .flag(&["enabled", "is_enabled"])
                    .unwrap_or_else(|| !cfg.is_plugin_disabled(&id)),
                unread: counts.get(&id).copied().unwrap_or(0),
                note: view.text(&["status_note", "note", "last_error", "error"]),
                id,
            })
        })
        .collect()
}

fn print_plugin_rows(rows: &[PluginRow], show_icons: bool) {
    if rows.is_empty() {
        println!("No plugins registered.");
        return;
    }
    for row in rows {
        let state = if !row.installed {
            "not installed"
        } else if row.enabled {
            "enabled"
        } else {
            "disabled"
        };
        let icon = if show_icons && !row.icon.is_empty() {
            format!("{} ", clean(&row.icon))
        } else {
            String::new()
        };
        let mut line = format!(
            "  {icon}{:<12} {:<14} {state}",
            clean(&row.id),
            clean(&row.name)
        );
        if row.unread > 0 {
            line.push_str(&format!(" · {} unread", row.unread));
        }
        if let Some(note) = &row.note {
            line.push_str(" · ");
            line.push_str(&clean(note));
        }
        println!("{line}");
    }
}

/// Read-only accessor over a serialized registry value. Looks at the top level first, then a
/// nested `manifest` object.
struct JsonView<'a>(&'a Value);

impl<'a> JsonView<'a> {
    fn find(&self, keys: &[&str]) -> Option<&'a Value> {
        let root = self.0;
        [Some(root), root.get("manifest")]
            .into_iter()
            .flatten()
            .find_map(|scope| {
                keys.iter()
                    .find_map(|key| scope.get(*key).filter(|value| !value.is_null()))
            })
    }

    fn text(&self, keys: &[&str]) -> Option<String> {
        self.find(keys)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    }

    fn flag(&self, keys: &[&str]) -> Option<bool> {
        self.find(keys).and_then(Value::as_bool)
    }
}

fn plugin_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn unknown_plugin(raw: &str) -> anyhow::Error {
    anyhow!(
        "unknown plugin '{}' (see `{BIN_NAME} plugins list`)",
        clean(raw)
    )
}

// ---------------------------------------------------------------------------------------------
// Reviews, worklogs, reports, context, search
// ---------------------------------------------------------------------------------------------

fn cmd_review(s: &Session, day: Option<&str>) -> Result<()> {
    let day = parse_day_arg(day, s.today)?;
    let review = build_day_review(&s.store, day)?;
    if s.json {
        return print_json(&review);
    }
    print_markdown(&render_daily_markdown(&review));
    Ok(())
}

fn cmd_weekly(s: &Session, end: Option<&str>) -> Result<()> {
    let end = parse_day_arg(end, s.today)?;
    let summary = build_weekly_summary(&s.store, end)?;
    if s.json {
        return print_json(&summary);
    }
    print_markdown(&render_weekly_markdown(&summary));
    Ok(())
}

fn cmd_checkin(s: &Session, time: Option<&str>, day: Option<&str>) -> Result<()> {
    let day = fmt_day(parse_day_arg(day, s.today)?);
    let time = time
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| Local::now().format("%H:%M").to_string(), str::to_string);
    let entry = s.store.add_checkin(&day, &time)?;
    emit(s, &entry, || {
        format!("Checked in at {} · {day}", clean(&time))
    })
}

fn cmd_log(
    s: &Session,
    text: &str,
    task: Option<&str>,
    minutes: Option<i64>,
    day: Option<&str>,
) -> Result<()> {
    let day = fmt_day(parse_day_arg(day, s.today)?);
    let task_id = task.map(normalize_id);
    let entry = s
        .store
        .add_worklog(&day, task_id.as_deref(), minutes, text)?;
    emit(s, &entry, || format!("Logged {}", worklog_line(&entry)))
}

fn cmd_checkpoint(
    s: &Session,
    task_id: &str,
    summary: &str,
    meta: CheckpointMeta,
    day: Option<&str>,
) -> Result<()> {
    let day = fmt_day(parse_day_arg(day, s.today)?);
    let entry = s
        .store
        .add_checkpoint(&day, &normalize_id(task_id), summary, meta)?;
    if s.json {
        return print_json(&entry);
    }
    println!("Checkpoint saved · {}", worklog_line(&entry));
    print_checkpoint_meta(&entry.meta, "  ");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Daily,
    Weekly,
}

impl ReportKind {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_lowercase().as_str() {
            "daily" | "day" | "d" | "일간" => Ok(Self::Daily),
            "weekly" | "week" | "w" | "주간" => Ok(Self::Weekly),
            _ => bail!("unknown report kind '{}' (use daily or weekly)", clean(raw)),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }
}

async fn cmd_report(
    s: &Session,
    kind: &str,
    out: Option<&Path>,
    to_obsidian: bool,
    day: Option<&str>,
) -> Result<()> {
    let kind = ReportKind::parse(kind)?;
    let day = parse_day_arg(day, s.today)?;
    let markdown = match kind {
        ReportKind::Daily => render_daily_markdown(&build_day_review(&s.store, day)?),
        ReportKind::Weekly => render_weekly_markdown(&build_weekly_summary(&s.store, day)?),
    };

    let mut saved_to: Option<PathBuf> = None;
    if let Some(path) = out {
        write_report_file(path, &markdown)?;
        saved_to = Some(path.to_path_buf());
    }

    // Demo data never leaves the process: no Obsidian append, no fallback file in data_dir.
    if to_obsidian && s.demo {
        eprintln!("--demo: skipped the Obsidian handoff; the report is printed instead.");
    }
    let to_obsidian = to_obsidian && !s.demo;
    let mut obsidian_error: Option<String> = None;
    if to_obsidian {
        if let Err(err) = append_to_obsidian_daily(&markdown).await {
            obsidian_error = Some(format!("{err:#}"));
            if saved_to.is_none() {
                let fallback = default_report_path(kind, day);
                write_report_file(&fallback, &markdown)?;
                saved_to = Some(fallback);
            }
        }
    }

    if s.json {
        let obsidian = if to_obsidian {
            json!({ "appended": obsidian_error.is_none(), "error": obsidian_error })
        } else {
            Value::Null
        };
        let saved_to = saved_to.as_deref().map(|path| path.display().to_string());
        return print_json(&json!({
            "kind": kind.as_str(),
            "day": fmt_day(day),
            "markdown": markdown,
            "saved_to": saved_to,
            "obsidian": obsidian,
        }));
    }

    if to_obsidian {
        match &obsidian_error {
            None => println!(
                "Appended the {} report to today's Obsidian daily note.",
                kind.as_str()
            ),
            Some(reason) => println!("Obsidian handoff skipped: {}", clean(reason)),
        }
    }
    if let Some(path) = &saved_to {
        println!("Saved the {} report to {}", kind.as_str(), clean_path(path));
    }
    if !to_obsidian && saved_to.is_none() {
        print_markdown(&markdown);
    }
    Ok(())
}

async fn append_to_obsidian_daily(markdown: &str) -> Result<()> {
    append_to_obsidian_daily_with(&resolve_program(OBSIDIAN_BIN), markdown).await
}

/// Appends `markdown` to today's daily note through `program`. `daily --help` is read first:
/// releases that list `--append-file` get the report on stdin (`--append-file -`), older ones as
/// `--append=<markdown>`. The append runs once; a timeout, write error or failed exit is
/// reported, never retried, so the note cannot receive the report twice.
async fn append_to_obsidian_daily_with(program: &str, markdown: &str) -> Result<()> {
    let help = run_obsidian(program, &["daily", "--help"], None).await?;
    let output = if String::from_utf8_lossy(&help.stdout).contains("--append-file") {
        run_obsidian(program, &["daily", "--append-file", "-"], Some(markdown)).await?
    } else {
        let append = format!("--append={markdown}");
        run_obsidian(program, &["daily", &append], None).await?
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr.trim();
    if reason.is_empty() {
        bail!("`{OBSIDIAN_BIN} daily` exited with {}", output.status);
    }
    bail!(
        "`{OBSIDIAN_BIN} daily` exited with {}: {}",
        output.status,
        clean(reason)
    )
}

/// Runs `program args` within the Obsidian timeout, writing `input` (if any) to its stdin.
async fn run_obsidian(
    program: &str,
    args: &[&str],
    input: Option<&str>,
) -> Result<std::process::Output> {
    use tokio::io::AsyncWriteExt;

    let mut child = match tokio::process::Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            bail!("`{OBSIDIAN_BIN}` is not installed or not on PATH")
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to launch `{OBSIDIAN_BIN}`"));
        }
    };
    let stdin = child.stdin.take();
    let run = async move {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(input.as_bytes()).await?;
        }
        child.wait_with_output().await
    };
    let timeout = std::time::Duration::from_secs(OBSIDIAN_TIMEOUT_SECS);
    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(err).with_context(|| format!("failed to run `{OBSIDIAN_BIN}`")),
        Err(_) => bail!("`{OBSIDIAN_BIN}` did not finish within {OBSIDIAN_TIMEOUT_SECS}s"),
    }
}

fn default_report_path(kind: ReportKind, day: NaiveDate) -> PathBuf {
    config::data_dir()
        .join("reports")
        .join(format!("{}-{}.md", kind.as_str(), fmt_day(day)))
}

fn write_report_file(path: &Path, markdown: &str) -> Result<()> {
    write_atomic_no_follow(path, markdown.as_bytes())
        .with_context(|| format!("failed to write report: {}", path.display()))
}

fn cmd_context(s: &Session, id: &str, md: bool) -> Result<()> {
    let context = build_task_context(&s.store, &normalize_id(id))?;
    if s.json && !md {
        return print_json(&context);
    }
    print_markdown(&render_task_context_markdown(&context));
    Ok(())
}

fn cmd_search(s: &Session, query: &str, limit: usize) -> Result<()> {
    let hits = s.store.search(query, limit.max(1))?;
    if s.json {
        return print_json(&hits);
    }
    if hits.is_empty() {
        println!("No matches for \"{}\".", clean(query));
        return Ok(());
    }
    for hit in &hits {
        let mut line = format!(
            "{:<10} {:<8} {}",
            clean(&hit.kind),
            clean(&hit.id),
            clean(&hit.title)
        );
        let snippet = clean(&hit.snippet);
        let snippet = snippet.trim();
        if !snippet.is_empty() {
            line.push_str(" — ");
            line.push_str(snippet);
        }
        println!("{line}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Doctor & update
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct DbCounts {
    tasks: usize,
    objectives: usize,
    inbox: usize,
}

#[derive(Debug, Serialize)]
struct DbReport {
    path: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    counts: Option<DbCounts>,
    /// Recovery hint, set when the database cannot be opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

impl DbReport {
    fn summary(&self) -> String {
        match &self.counts {
            Some(c) => format!(
                "{} · {} tasks · {} objectives · {} inbox",
                self.status, c.tasks, c.objectives, c.inbox
            ),
            None => self.status.clone(),
        }
    }
}

fn db_counts(store: &WorkStore) -> Result<DbCounts> {
    let (tasks, objectives, inbox) = store.doctor_counts()?;
    Ok(DbCounts {
        tasks,
        objectives,
        inbox,
    })
}

fn repair_hint(workspace: &str) -> String {
    format!("Back up and reset with `{BIN_NAME} -w {workspace} doctor --repair`")
}

fn repair_database(workspace: &str, json: bool) -> Result<()> {
    let path = config::workspace_db_path(workspace);
    let check = WorkStore::probe_database::<String>(&path, "PRAGMA integrity_check");
    match check {
        Err(err) if bitefoundry_sqlite::is_corruption_error(&err) => (),
        Err(err) => return Err(err),
        Ok(result) => bail!("Database unchanged (integrity_check: {result})"),
    }
    let backup = path.with_added_extension(format!("corrupt-{}", Local::now().timestamp_millis()));
    backup_database(&path, &backup)?;
    WorkStore::open(&path).with_context(|| {
        format!(
            "Backup: {}. Empty database creation failed",
            backup.display()
        )
    })?;
    if json {
        return print_json(
            &json!({"workspace": workspace, "backup": backup, "created_empty": true}),
        );
    }
    println!(
        "Backup: {}\nCreated empty database: {}",
        clean_path(&backup),
        clean_path(&path)
    );
    Ok(())
}

fn backup_database(path: &Path, backup: &Path) -> Result<()> {
    let mut files = Vec::new();
    let copy = |suffix: &str| -> Result<()> {
        let original = path.with_extension(format!("db{suffix}"));
        if !suffix.is_empty() && !original.try_exists()? {
            return Ok(());
        }
        let mut target = backup.as_os_str().to_owned();
        target.push(suffix);
        let mut source = fs::File::open(&original)?;
        source.try_lock().context("Database file in use")?;
        let mut dest = fs::File::create_new(&target)?;
        files.push((original, target));
        std::io::copy(&mut source, &mut dest)?;
        dest.sync_all()?;
        anyhow::ensure!(
            source.metadata()?.len() == dest.metadata()?.len(),
            "Backup size mismatch"
        );
        Ok(())
    };
    if let Err(err) = ["", "-wal", "-shm", "-journal"]
        .into_iter()
        .try_for_each(copy)
    {
        for (_, target) in files {
            let _ = fs::remove_file(target);
        }
        return Err(err.context("Database backup failed"));
    }
    // Remove the main file last so an interrupted switch cannot trigger first-use creation.
    for (i, (original, _)) in files.iter().enumerate().rev() {
        if let Err(err) = fs::remove_file(original) {
            let mut rollback = Ok(());
            for (source, target) in &files[i + 1..] {
                if let Err(e) = fs::rename(target, source) {
                    rollback =
                        Err(e).with_context(|| format!("Restore failed: {}", source.display()));
                }
            }
            rollback?;
            return Err(err).with_context(|| format!("Cannot remove {}", original.display()));
        }
    }
    Ok(())
}

fn database_report(workspace: &str, demo: bool) -> DbReport {
    let db_path = config::workspace_db_path(workspace);
    let path = if demo {
        "(in-memory demo)".to_string()
    } else {
        db_path.display().to_string()
    };
    if !demo && !db_path.exists() {
        return DbReport {
            path,
            status: "not created yet (created on first use)".to_string(),
            counts: None,
            hint: None,
        };
    }
    let counts = open_store(workspace, demo, local_today()).and_then(|store| db_counts(&store));
    match counts {
        Ok(counts) => DbReport {
            path,
            status: "ok".to_string(),
            counts: Some(counts),
            hint: None,
        },
        Err(err) => DbReport {
            hint: Some(if bitefoundry_sqlite::is_corruption_error(&err) {
                repair_hint(workspace)
            } else {
                "Check database access or select another workspace with -w".into()
            }),
            path,
            status: format!("error: {err:#}"),
            counts: None,
        },
    }
}

fn cmd_doctor(globals: &Globals, repair: bool) -> Result<()> {
    let config_dir = config::config_dir();
    let config_path = config::config_file_path();
    let data_dir = config::data_dir();
    let plugins_dir = config::user_plugins_dir();
    let explicit = globals
        .workspace
        .as_deref()
        .is_some_and(|w| w.contains(|c: char| c.is_ascii_alphanumeric()));
    let (cfg, config_status) = match AppConfig::load() {
        Ok(cfg) if config_path.exists() => (cfg, "ok".to_string()),
        Ok(cfg) => (cfg, "not created yet (using defaults)".to_string()),
        Err(err) if repair && !explicit => {
            return Err(err.context("Specify a workspace with -w to repair"))
        }
        Err(err) => (AppConfig::default(), format!("unreadable: {err:#}")),
    };
    let workspace = resolve_workspace(globals.workspace.as_deref(), &cfg);
    if repair {
        anyhow::ensure!(!globals.demo, "Cannot repair a demo workspace");
        return repair_database(&workspace, globals.json);
    }
    let workspaces = config::list_workspaces();
    let database = database_report(&workspace, globals.demo);
    let registry = PluginRegistry::load(&cfg, &plugins_dir);
    let rows = plugin_rows(&registry, &cfg, &HashMap::new());
    let installed = rows.iter().filter(|row| row.installed).count();
    let enabled = rows
        .iter()
        .filter(|row| row.installed && row.enabled)
        .count();

    let db_failed = database.hint.is_some();
    if globals.json {
        let database = serde_json::to_value(&database)?;
        print_json(&json!({
            "version": VERSION,
            "config_dir": config_dir.display().to_string(),
            "config_file": config_path.display().to_string(),
            "config_status": config_status,
            "data_dir": data_dir.display().to_string(),
            "workspace": workspace,
            "demo": globals.demo,
            "workspaces": workspaces,
            "database": database,
            "plugins": {
                "known": rows.len(),
                "installed": installed,
                "enabled": enabled,
                "dir": plugins_dir.display().to_string(),
                "warnings": registry.warnings(),
            },
        }))?;
        return reported_outcome(db_failed);
    }

    let demo_note = if globals.demo { " (demo)" } else { "" };
    println!("{BIN_NAME} v{VERSION}");
    println!("  Config dir:   {}", clean_path(&config_dir));
    println!(
        "  Config file:  {} ({})",
        clean_path(&config_path),
        clean(&config_status)
    );
    println!("  Data dir:     {}", clean_path(&data_dir));
    println!("  Workspace:    {}{demo_note}", clean(&workspace));
    println!("  Workspaces:   {}", clean(&workspaces.join(", ")));
    println!(
        "  Database:     {} — {}",
        clean(&database.path),
        clean(&database.summary())
    );
    println!(
        "  Plugins:      {installed} installed · {enabled} enabled · {} known",
        rows.len()
    );
    println!("  Plugins dir:  {}", clean_path(&plugins_dir));
    for w in registry.warnings() {
        println!("  Plugin warn:  {}", clean(w));
    }
    if let Some(hint) = &database.hint {
        println!("  Hint:         {}", clean(hint));
    }
    reported_outcome(db_failed)
}

async fn cmd_update(json: bool, check: bool, force: bool, repo: &str) -> Result<()> {
    let updater = UpdaterConfig::new(
        BIN_NAME,
        BIN_NAME,
        VERSION,
        DEFAULT_UPDATE_REPO,
        UPDATE_TOKEN_ENV_VARS,
    );
    let result = check_or_apply_update(&updater, repo, check, force).await?;
    if json {
        return print_json(&result);
    }
    let current = clean(&result.current_version);
    let latest = clean(&result.latest_version);
    if result.updated {
        println!("Updated {BIN_NAME} {current} → {latest}");
    } else if result.update_available {
        println!(
            "Update available: {current} → {latest} ({})",
            clean(&result.release_url)
        );
        println!("Run `{BIN_NAME} update` to install it.");
    } else {
        println!("Already up to date (v{current}).");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Input parsing helpers
// ---------------------------------------------------------------------------------------------

fn build_new_task(
    text: &str,
    detail: Option<String>,
    priority: Option<&str>,
    due: Option<&str>,
    goal: Option<&str>,
    today: NaiveDate,
) -> Result<NewTask> {
    let parsed = parse_quick_add(text, today);
    if parsed.title.trim().is_empty() {
        bail!("task title is empty");
    }
    let mut new = parsed.into_new_task();
    if let Some(detail) = detail {
        new.detail = detail;
    }
    if let Some(raw) = priority {
        new.priority = Some(parse_priority(raw)?);
    }
    if let Some(raw) = due {
        new.due = if is_clear_token(raw) {
            None
        } else {
            Some(parse_due_value(raw, today)?)
        };
    }
    if let Some(raw) = goal {
        new.objective_ids = parse_goal_ids(raw);
    }
    Ok(new)
}

fn build_task_patch(
    title: Option<String>,
    detail: Option<String>,
    priority: Option<&str>,
    due: Option<&str>,
    goal: Option<&str>,
    today: NaiveDate,
) -> Result<TaskPatch> {
    let patch = TaskPatch {
        title: title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        detail,
        priority: priority.map(parse_priority).transpose()?,
        due: due
            .map(|raw| {
                if is_clear_token(raw) {
                    Ok(None)
                } else {
                    parse_due_value(raw, today).map(Some)
                }
            })
            .transpose()?,
        objective_ids: goal.map(parse_goal_ids),
        ..TaskPatch::default()
    };
    let has_changes = patch.title.is_some()
        || patch.detail.is_some()
        || patch.priority.is_some()
        || patch.due.is_some()
        || patch.objective_ids.is_some();
    if !has_changes {
        bail!("nothing to update — pass --title, --detail, --priority, --due, or --goal");
    }
    Ok(patch)
}

fn parse_status(raw: &str) -> Result<TaskStatus> {
    TaskStatus::parse_strict(raw).ok_or_else(|| {
        anyhow!(
            "unknown status '{}' (use open, started, done, dropped, or all)",
            clean(raw)
        )
    })
}

fn parse_priority(raw: &str) -> Result<Priority> {
    Priority::parse_strict(raw.trim().trim_start_matches('!'))
        .ok_or_else(|| anyhow!("unknown priority '{}' (use P0, P1, P2, or P3)", clean(raw)))
}

fn parse_due_value(raw: &str, today: NaiveDate) -> Result<String> {
    let token = raw.trim().trim_start_matches('@');
    parse_due_token(token, today).map(fmt_day).ok_or_else(|| {
        anyhow!(
            "could not understand due date '{}' (try YYYY-MM-DD, today, 내일, +3d, or fri)",
            clean(raw)
        )
    })
}

/// Parses a day argument for reviews, logs, and reports. Accepts everything quick-add `@` due
/// tokens accept, plus `yesterday` / `어제` / `그제` and `-Nd`.
fn parse_day_arg(raw: Option<&str>, today: NaiveDate) -> Result<NaiveDate> {
    let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(today);
    };
    let token = raw.trim_start_matches('@');
    let lower = token.to_lowercase();
    let days_back = match lower.as_str() {
        "yesterday" | "yday" | "어제" => Some(1),
        "그제" | "그저께" => Some(2),
        _ => lower
            .strip_prefix('-')
            .and_then(|rest| rest.strip_suffix('d'))
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|n| (0..=3650).contains(n)),
    };
    if let Some(days) = days_back {
        return Ok(today - Duration::days(days));
    }
    parse_due_token(token, today).ok_or_else(|| {
        anyhow!(
            "could not understand day '{}' (try YYYY-MM-DD, today, yesterday, or 어제)",
            clean(raw)
        )
    })
}

fn parse_goal_ids(raw: &str) -> Vec<String> {
    if is_clear_token(raw) {
        return Vec::new();
    }
    let mut ids: Vec<String> = Vec::new();
    for part in raw.split([',', ' ']) {
        let id = normalize_id(part.trim().trim_start_matches('^'));
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn is_clear_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "" | "none" | "clear" | "null"
    )
}

/// IDs are generated upper-case (`T-0001`, `O-001`, `KR-01`, `C-0001`); accept any casing.
fn normalize_id(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn quarter_for(day: NaiveDate) -> String {
    format!("{}-Q{}", day.year(), day.month0() / 3 + 1)
}

fn fmt_day(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

fn not_found(kind: &str, id: &str) -> anyhow::Error {
    anyhow!("{kind} {} not found", clean(id))
}

// ---------------------------------------------------------------------------------------------
// Output helpers
// ---------------------------------------------------------------------------------------------

fn clean(text: &str) -> Cow<'_, str> {
    sanitize_terminal_inline(text)
}

fn clean_path(path: &Path) -> String {
    sanitize_terminal_inline(&path.display().to_string()).into_owned()
}

fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Prints `value` as JSON with `--json`, otherwise the human-readable line from `human`.
fn emit<T: Serialize + ?Sized>(
    s: &Session,
    value: &T,
    human: impl FnOnce() -> String,
) -> Result<()> {
    if s.json {
        return print_json(value);
    }
    println!("{}", human());
    Ok(())
}

fn print_markdown(markdown: &str) {
    println!("{}", sanitize_terminal_text(markdown).trim_end());
}

fn task_line(task: &Task) -> String {
    let mut line = format!(
        "{:<7} {} {:<7} {}",
        task.id,
        task.priority.as_str(),
        task.status.as_str(),
        clean(&task.title)
    );
    if let Some(due) = &task.due {
        line.push_str(" · due ");
        line.push_str(&clean(due));
    }
    if let Some(minutes) = task.estimate_minutes {
        line.push_str(" · ~");
        line.push_str(&format_minutes(minutes));
    }
    if !task.tags.is_empty() {
        line.push(' ');
        line.push_str(&tags_label(&task.tags));
    }
    if let Some(plugin) = &task.source_plugin {
        line.push_str(" · ");
        line.push_str(&clean(plugin));
    }
    line
}

fn focus_line(item: &FocusItem) -> String {
    let mut line = format!(
        "{} [{}] {}",
        item.task.id,
        item.task.priority.as_str(),
        clean(&item.task.title)
    );
    if item.subtask_total > 0 {
        line.push_str(&format!(" ({}/{})", item.subtask_done, item.subtask_total));
    }
    line.push_str(" — ");
    line.push_str(&clean(&item.reason));
    if let Some(plugin) = &item.task.source_plugin {
        line.push_str(" · ");
        line.push_str(&clean(plugin));
    }
    line
}

fn inbox_line(item: &InboxItem) -> String {
    let plugin = format!("[{}]", clean(&item.plugin_id));
    let mut line = format!(
        "{:<7} {plugin:<12} {:<9} {}",
        item.id,
        item.status.as_str(),
        clean(&item.title)
    );
    let summary = clean(&item.summary);
    let summary = summary.trim();
    if !summary.is_empty() {
        line.push_str(" — ");
        line.push_str(&truncate_chars(summary, 72));
    }
    if let Some(task_id) = &item.linked_task_id {
        line.push_str(" → ");
        line.push_str(&clean(task_id));
    }
    line
}

fn subtask_line(subtask: &Subtask) -> String {
    let mark = if subtask.done { "x" } else { " " };
    format!("[{mark}] #{} {}", subtask.id, clean(&subtask.title))
}

fn worklog_line(entry: &WorklogEntry) -> String {
    let mut line = format!("{} {}", clean(&entry.day), entry.kind.as_str());
    if let Some(task_id) = &entry.task_id {
        line.push_str(" [");
        line.push_str(&clean(task_id));
        line.push(']');
    }
    line.push(' ');
    line.push_str(&clean(&entry.text));
    if let Some(minutes) = entry.minutes {
        line.push_str(" (");
        line.push_str(&format_minutes(minutes));
        line.push(')');
    }
    line
}

fn print_checkpoint_meta(meta: &CheckpointMeta, indent: &str) {
    for item in &meta.done {
        println!("{indent}- Done: {}", clean(item));
    }
    for item in &meta.next {
        println!("{indent}- Next: {}", clean(item));
    }
    for item in &meta.blockers {
        println!("{indent}- Blocker: {}", clean(item));
    }
}

fn print_task_detail(detail: &TaskDetail) {
    let task = &detail.task;
    println!("{} · {}", task.id, clean(&task.title));
    let mut meta = vec![
        format!("Status: {}", task.status.label()),
        format!("Priority: {}", task.priority.as_str()),
    ];
    if let Some(due) = &task.due {
        meta.push(format!("Due: {}", clean(due)));
    }
    if let Some(scheduled) = &task.scheduled {
        meta.push(format!("Scheduled: {}", clean(scheduled)));
    }
    if let Some(minutes) = task.estimate_minutes {
        meta.push(format!("Est: {}", format_minutes(minutes)));
    }
    println!("  {}", meta.join(" · "));
    if !task.tags.is_empty() {
        println!("  Tags: {}", tags_label(&task.tags));
    }
    print_id_list("Goals", &detail.objective_ids);
    print_id_list("Blocked by", &detail.blocker_ids);
    print_id_list("Blocks", &detail.blocking_ids);
    if let Some(source) = source_label(task) {
        println!("  Source: {source}");
    }

    let body = task.detail.trim();
    if !body.is_empty() {
        println!();
        for line in sanitize_terminal_text(body).lines() {
            println!("  {line}");
        }
    }

    if !detail.subtasks.is_empty() {
        let done = detail.subtasks.iter().filter(|st| st.done).count();
        println!();
        println!("Steps ({done}/{})", detail.subtasks.len());
        for subtask in &detail.subtasks {
            println!("  {}", subtask_line(subtask));
        }
    }

    if !detail.worklogs.is_empty() {
        println!();
        println!("Log");
        for entry in &detail.worklogs {
            println!("  {}", worklog_line(entry));
            print_checkpoint_meta(&entry.meta, "    ");
        }
    }
}

fn print_id_list(label: &str, ids: &[String]) {
    if !ids.is_empty() {
        println!("  {label}: {}", clean(&ids.join(", ")));
    }
}

fn source_label(task: &Task) -> Option<String> {
    let plugin = task.source_plugin.as_deref()?;
    let mut label = clean(plugin).into_owned();
    if let Some(reference) = task.source_ref.as_deref() {
        label.push_str(" (");
        label.push_str(&clean(reference));
        label.push(')');
    }
    if let Some(url) = task.source_url.as_deref() {
        label.push_str(" — ");
        label.push_str(&clean(url));
    }
    Some(label)
}

fn print_objective(objective: &ObjectiveWithKrs) {
    let o = &objective.objective;
    println!(
        "{}  {}  {} {}% · {} · {}",
        o.id,
        clean(&o.title),
        progress_bar(objective.average_progress),
        objective.average_progress,
        clean(&o.quarter),
        o.status.as_str()
    );
    for kr in &objective.key_results {
        let target = if kr.target.trim().is_empty() {
            String::new()
        } else {
            format!(" (target: {})", clean(&kr.target))
        };
        println!(
            "    {}  {}  {} {}%{target}",
            kr.id,
            clean(&kr.title),
            progress_bar(kr.progress),
            kr.progress
        );
    }
}

fn tags_label(tags: &[String]) -> String {
    tags.iter()
        .map(|tag| format!("#{}", clean(tag)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn progress_bar(percent: u8) -> String {
    const WIDTH: usize = 10;
    let filled = usize::from(percent.min(100)) * WIDTH / 100;
    format!("[{}{}]", "█".repeat(filled), "░".repeat(WIDTH - filled))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn sidecar_backup_collision_preserves_originals_and_cleans_partial_copies() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("personal.db");
        let backup = dir.path().join("personal.db.corrupt-1");
        let wal = dir.path().join("personal.db-wal");
        let collision = dir.path().join("personal.db.corrupt-1-wal");
        fs::write(&db, "broken").unwrap();
        fs::write(&wal, "wal").unwrap();
        fs::write(&collision, "existing").unwrap();
        assert!(backup_database(&db, &backup).is_err());
        assert!(!backup.exists());
        assert_eq!(fs::read_to_string(&collision).unwrap(), "existing");
        assert_eq!(fs::read_to_string(&wal).unwrap(), "wal");
        assert_eq!(fs::read_to_string(&db).unwrap(), "broken");
        assert!(WorkStore::open(&db).is_err());
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once(BIN_NAME).chain(args.iter().copied()))
            .unwrap_or_else(|err| panic!("failed to parse {args:?}: {err}"))
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn clap_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bare_invocation_launches_tui_with_global_flags() {
        let cli = parse(&["--demo", "-w", "Work", "--theme", "nord", "--no-nerd-fonts"]);
        assert!(cli.command.is_none());
        assert!(cli.demo);
        assert!(cli.no_nerd_fonts);
        assert!(!cli.json);
        assert_eq!(cli.workspace.as_deref(), Some("Work"));
        assert_eq!(cli.theme.as_deref(), Some("nord"));
        assert!(matches!(parse(&["tui"]).command, Some(Command::Tui)));
    }

    #[test]
    fn global_flags_are_accepted_after_subcommands() {
        let cli = parse(&[
            "tasks",
            "list",
            "started",
            "--json",
            "--workspace",
            "company",
        ]);
        assert!(cli.json);
        assert_eq!(cli.workspace.as_deref(), Some("company"));
        assert!(matches!(
            cli.command,
            Some(Command::Tasks { cmd: TasksCommand::List { status: Some(ref s) } }) if s == "started"
        ));
        assert!(matches!(
            parse(&["task", "list"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::List { status: None }
            })
        ));
    }

    #[test]
    fn tasks_add_keeps_shorthand_text_and_override_flags() {
        let cli = parse(&[
            "tasks",
            "add",
            "Ship v0.1 !P1 @내일 #release",
            "--priority",
            "P0",
            "--due",
            "2026-12-24",
            "--goal",
            "O-002",
            "--detail",
            "notes",
        ]);
        let Some(Command::Tasks {
            cmd:
                TasksCommand::Add {
                    text,
                    detail,
                    priority,
                    due,
                    goal,
                    ..
                },
        }) = cli.command
        else {
            panic!("expected tasks add");
        };
        assert_eq!(text, "Ship v0.1 !P1 @내일 #release");
        assert_eq!(detail.as_deref(), Some("notes"));
        assert_eq!(priority.as_deref(), Some("P0"));
        assert_eq!(due.as_deref(), Some("2026-12-24"));
        assert_eq!(goal.as_deref(), Some("O-002"));
    }

    #[test]
    fn task_status_subtask_and_dependency_commands_parse() {
        for (verb, expected) in [
            ("start", "start"),
            ("done", "done"),
            ("reopen", "reopen"),
            ("drop", "drop"),
            ("delete", "delete"),
        ] {
            let cli = parse(&["tasks", verb, "T-0001"]);
            let parsed = match cli.command {
                Some(Command::Tasks {
                    cmd: TasksCommand::Start { .. },
                }) => "start",
                Some(Command::Tasks {
                    cmd: TasksCommand::Done { .. },
                }) => "done",
                Some(Command::Tasks {
                    cmd: TasksCommand::Reopen { .. },
                }) => "reopen",
                Some(Command::Tasks {
                    cmd: TasksCommand::Drop { .. },
                }) => "drop",
                Some(Command::Tasks {
                    cmd: TasksCommand::Delete { .. },
                }) => "delete",
                other => panic!("unexpected parse for {verb}: {other:?}"),
            };
            assert_eq!(parsed, expected);
        }

        assert!(matches!(
            parse(&["tasks", "subtask", "toggle", "7"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Subtask {
                    cmd: SubtaskCommand::Toggle { subtask_id: 7 }
                }
            })
        ));
        assert!(matches!(
            parse(&["tasks", "subtask", "add", "T-0001", "Write tests"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Subtask {
                    cmd: SubtaskCommand::Add { ref task_id, ref title }
                }
            }) if task_id == "T-0001" && title == "Write tests"
        ));
        assert!(matches!(
            parse(&["tasks", "dep", "add", "T-0004", "T-0002"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Dep {
                    cmd: DepCommand::Add { ref task_id, ref blocker_id }
                }
            }) if task_id == "T-0004" && blocker_id == "T-0002"
        ));
        assert!(matches!(
            parse(&["tasks", "update", "T-0001", "--due", "none"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Update { due: Some(ref d), title: None, .. }
            }) if d == "none"
        ));
    }

    #[test]
    fn okr_and_inbox_commands_parse() {
        assert!(matches!(
            parse(&["okr", "list"]).command,
            Some(Command::Okr {
                cmd: OkrCommand::List
            })
        ));
        assert!(matches!(
            parse(&["okr", "add", "Ship v0.1"]).command,
            Some(Command::Okr {
                cmd: OkrCommand::Add { quarter: None, .. }
            })
        ));
        assert!(matches!(
            parse(&["okr", "kr", "O-001", "Ship"]).command,
            Some(Command::Okr { cmd: OkrCommand::Kr { ref target, .. } }) if target.is_empty()
        ));
        assert!(matches!(
            parse(&["okr", "progress", "KR-01", "75"]).command,
            Some(Command::Okr {
                cmd: OkrCommand::Progress { progress: 75, .. }
            })
        ));
        assert!(Cli::try_parse_from([BIN_NAME, "okr", "progress", "KR-01", "300"]).is_err());

        assert!(matches!(
            parse(&["inbox", "list", "--plugin", "outlook", "--all"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::List { plugin: Some(ref p), all: true }
            }) if p == "outlook"
        ));
        assert!(matches!(
            parse(&["inbox", "add", "Follow up"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Add {
                    summary: None,
                    url: None,
                    ..
                }
            })
        ));
        assert!(matches!(
            parse(&["inbox", "pull"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Pull { plugin: None }
            })
        ));
        assert!(matches!(
            parse(&["inbox", "convert", "C-0001", "--priority", "P1"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Convert { priority: Some(ref p), .. }
            }) if p == "P1"
        ));
        assert!(matches!(
            parse(&["inbox", "link", "C-0001", "T-0003"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Link { .. }
            })
        ));
        assert!(matches!(
            parse(&["inbox", "dismiss", "C-0001"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Dismiss { .. }
            })
        ));
    }

    #[test]
    fn review_worklog_and_checkpoint_commands_parse() {
        assert!(matches!(
            parse(&["review"]).command,
            Some(Command::Review { day: None })
        ));
        assert!(matches!(
            parse(&["checkin"]).command,
            Some(Command::Checkin {
                time: None,
                day: None
            })
        ));
        assert!(matches!(
            parse(&["checkin", "09:15", "--day", "2026-12-03"]).command,
            Some(Command::Checkin { time: Some(ref t), day: Some(_) }) if t == "09:15"
        ));
        assert!(matches!(
            parse(&["log", "Paired on FTS", "--task", "T-0001", "--minutes", "45"]).command,
            Some(Command::Log { minutes: Some(45), task: Some(ref t), .. }) if t == "T-0001"
        ));
        assert!(matches!(
            parse(&["weekly", "--end", "2026-12-06"]).command,
            Some(Command::Weekly { end: Some(_) })
        ));

        let cli = parse(&[
            "checkpoint",
            "T-0003",
            "Wired storage",
            "--done",
            "schema",
            "--done",
            "fts",
            "--next",
            "tui",
            "--blocker",
            "review",
        ]);
        let Some(Command::Checkpoint {
            task_id,
            summary,
            done,
            next,
            blocker,
            day,
            ..
        }) = cli.command
        else {
            panic!("expected checkpoint");
        };
        assert_eq!(task_id, "T-0003");
        assert_eq!(summary.as_deref(), Some("Wired storage"));
        assert_eq!(done, ["schema", "fts"]);
        assert_eq!(next, ["tui"]);
        assert_eq!(blocker, ["review"]);
        assert!(day.is_none());
    }

    #[test]
    fn report_defaults_to_weekly_and_accepts_outputs() {
        let Some(Command::Report {
            kind,
            out,
            to_obsidian,
            day,
        }) = parse(&["report"]).command
        else {
            panic!("expected report");
        };
        assert_eq!(kind, "weekly");
        assert!(out.is_none());
        assert!(!to_obsidian);
        assert!(day.is_none());

        let Some(Command::Report {
            kind,
            out,
            to_obsidian,
            ..
        }) = parse(&["report", "daily", "--out", "daily.md", "--to-obsidian"]).command
        else {
            panic!("expected report");
        };
        assert_eq!(kind, "daily");
        assert_eq!(out, Some(PathBuf::from("daily.md")));
        assert!(to_obsidian);
    }

    #[test]
    fn server_plugin_and_maintenance_commands_parse_with_defaults() {
        assert!(matches!(
            parse(&["serve"]).command,
            Some(Command::Serve {
                ref host,
                port,
                token: None,
                ref allow_origin,
                allow_keyless: false,
                mcp_allow_write: false,
                mcp_max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            }) if host == "127.0.0.1" && port == DEFAULT_PORT && allow_origin.is_empty()
        ));
        assert!(matches!(
            parse(&[
                "serve",
                "--mcp-allow-write",
                "--mcp-max-output-chars",
                "5000"
            ])
            .command,
            Some(Command::Serve {
                mcp_allow_write: true,
                mcp_max_output_chars: 5000,
                ..
            })
        ));
        assert!(matches!(
            parse(&[
                "serve",
                "--token",
                "s3cret",
                "--allow-origin",
                "http://localhost:5173",
                "--allow-origin",
                "https://app.example",
            ])
            .command,
            Some(Command::Serve { token: Some(ref token), ref allow_origin, .. })
                if token == "s3cret" && allow_origin.len() == 2
        ));
        assert!(matches!(
            parse(&["serve", "--allow-keyless"]).command,
            Some(Command::Serve {
                allow_keyless: true,
                ..
            })
        ));
        assert!(matches!(
            parse(&["serve", "--port", "9100"]).command,
            Some(Command::Serve { port: 9100, .. })
        ));
        assert!(matches!(
            parse(&["mcp", "--read-only"]).command,
            Some(Command::Mcp {
                read_only: true,
                max_output_chars: DEFAULT_MAX_OUTPUT_CHARS
            })
        ));
        assert!(matches!(
            parse(&["mcp", "--max-output-chars", "1000"]).command,
            Some(Command::Mcp {
                max_output_chars: 1000,
                ..
            })
        ));
        assert!(matches!(
            parse(&["update", "--check"]).command,
            Some(Command::Update { check: true, force: false, ref repo }) if repo == DEFAULT_UPDATE_REPO
        ));
        assert!(matches!(
            parse(&["doctor"]).command,
            Some(Command::Doctor { repair: false })
        ));
        assert!(matches!(
            parse(&["context", "T-0001", "--md"]).command,
            Some(Command::Context { md: true, .. })
        ));
        assert!(matches!(
            parse(&["search", "OAuth"]).command,
            Some(Command::Search { limit: 20, .. })
        ));
        assert!(matches!(
            parse(&["plugins", "open", "outlook"]).command,
            Some(Command::Plugins { cmd: PluginsCommand::Open { ref id } }) if id == "outlook"
        ));
        assert!(matches!(
            parse(&["plugins", "disable", "teams"]).command,
            Some(Command::Plugins {
                cmd: PluginsCommand::Disable { .. }
            })
        ));
    }

    #[test]
    fn build_new_task_lets_explicit_flags_override_shorthand() {
        let today = day(2026, 12, 3);
        let new = build_new_task(
            "Ship v0.1 !P1 @내일 #release ~45m ^O-001",
            Some("notes".into()),
            Some("p0"),
            Some("2026-12-24"),
            Some("^o-002, O-003"),
            today,
        )
        .unwrap();
        assert_eq!(new.title, "Ship v0.1");
        assert_eq!(new.detail, "notes");
        assert_eq!(new.priority, Some(Priority::P0));
        assert_eq!(new.due.as_deref(), Some("2026-12-24"));
        assert_eq!(new.objective_ids, ["O-002", "O-003"]);
        assert_eq!(new.tags, ["release"]);
        assert_eq!(new.estimate_minutes, Some(45));

        let plain = build_new_task(
            "Reply to alice@corp.com @tomorrow",
            None,
            None,
            None,
            None,
            today,
        )
        .unwrap();
        assert_eq!(plain.title, "Reply to alice@corp.com");
        assert_eq!(plain.due.as_deref(), Some("2026-12-04"));
        assert_eq!(plain.priority, None);

        assert!(build_new_task("Fix", None, Some("urgent-ish"), None, None, today).is_err());
        assert!(build_new_task("Fix", None, None, Some("someday"), None, today).is_err());
    }

    #[test]
    fn build_task_patch_supports_clearing_and_rejects_empty_updates() {
        let today = day(2026, 12, 3);
        let patch = build_task_patch(
            Some(" New title ".into()),
            None,
            Some("!P3"),
            Some("none"),
            Some("none"),
            today,
        )
        .unwrap();
        assert_eq!(patch.title.as_deref(), Some("New title"));
        assert_eq!(patch.priority, Some(Priority::P3));
        assert_eq!(patch.due, Some(None));
        assert_eq!(patch.objective_ids, Some(Vec::new()));

        let due = build_task_patch(None, None, None, Some("@모레"), None, today).unwrap();
        assert_eq!(due.due, Some(Some("2026-12-05".to_string())));

        assert!(build_task_patch(None, None, None, None, None, today).is_err());
    }

    #[test]
    fn day_quarter_and_id_helpers() {
        let today = day(2026, 12, 3);
        assert_eq!(parse_day_arg(None, today).unwrap(), today);
        assert_eq!(parse_day_arg(Some("  "), today).unwrap(), today);
        assert_eq!(
            parse_day_arg(Some("yesterday"), today).unwrap(),
            day(2026, 12, 2)
        );
        assert_eq!(
            parse_day_arg(Some("어제"), today).unwrap(),
            day(2026, 12, 2)
        );
        assert_eq!(
            parse_day_arg(Some("-3d"), today).unwrap(),
            day(2026, 11, 30)
        );
        assert_eq!(
            parse_day_arg(Some("2026-11-20"), today).unwrap(),
            day(2026, 11, 20)
        );
        assert_eq!(parse_day_arg(Some("@today"), today).unwrap(), today);
        assert!(parse_day_arg(Some("someday"), today).is_err());

        assert_eq!(quarter_for(today), "2026-Q4");
        assert_eq!(quarter_for(day(2027, 1, 15)), "2027-Q1");
        assert_eq!(quarter_for(day(2027, 6, 30)), "2027-Q2");

        assert_eq!(normalize_id(" t-0001 "), "T-0001");
        assert_eq!(parse_goal_ids("O-1,^o-2 O-1"), ["O-1", "O-2"]);
        assert!(parse_goal_ids("none").is_empty());
        assert!(parse_status("all").is_err());
        assert_eq!(parse_status("doing").unwrap(), TaskStatus::Started);
    }

    #[test]
    fn report_kind_progress_bar_and_truncation() {
        assert_eq!(ReportKind::parse("Weekly").unwrap(), ReportKind::Weekly);
        assert_eq!(ReportKind::parse("day").unwrap(), ReportKind::Daily);
        assert_eq!(ReportKind::parse("주간").unwrap(), ReportKind::Weekly);
        assert!(ReportKind::parse("monthly").is_err());

        assert_eq!(progress_bar(0), "[░░░░░░░░░░]");
        assert_eq!(progress_bar(65), "[██████░░░░]");
        assert_eq!(progress_bar(250), "[██████████]");

        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("한국어 요약 텍스트", 5), "한국어 …");
    }

    #[test]
    fn long_text_options_accept_a_file_or_stdin() {
        assert!(matches!(
            parse(&["log", "--text-file", "-"]).command,
            Some(Command::Log { text: None, text_file: Some(ref f), .. }) if f.as_os_str() == "-"
        ));
        assert!(matches!(
            parse(&["checkpoint", "T-0001", "--summary-file", "notes.md"]).command,
            Some(Command::Checkpoint {
                summary: None,
                summary_file: Some(_),
                ..
            })
        ));
        assert!(matches!(
            parse(&["tasks", "add", "Write spec", "--detail-file", "spec.md"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Add {
                    detail: None,
                    detail_file: Some(_),
                    ..
                }
            })
        ));
        assert!(matches!(
            parse(&["tasks", "update", "T-0001", "--detail-file", "-"]).command,
            Some(Command::Tasks {
                cmd: TasksCommand::Update {
                    detail_file: Some(_),
                    ..
                }
            })
        ));
        assert!(matches!(
            parse(&["inbox", "add", "Follow up", "--summary-file", "-"]).command,
            Some(Command::Inbox {
                cmd: InboxCommand::Add {
                    summary: None,
                    summary_file: Some(_),
                    ..
                }
            })
        ));
    }

    /// A stand-in `bitefoundry-obsidian` whose `daily --help` lists `help_flag`. Every other call
    /// appends its first three arguments to `calls.txt`, saves its stdin as `stdin.txt` and exits
    /// with `code`.
    fn mock_obsidian(dir: &Path, help_flag: &str, code: i32) -> String {
        let calls = dir.join("calls.txt").display().to_string();
        let stdin = dir.join("stdin.txt").display().to_string();
        #[cfg(windows)]
        let (path, script) = (
            dir.join("obsidian.cmd"),
            format!(
                "@echo off\r\nif \"%~2\"==\"--help\" (\r\n  echo       {help_flag}  Text to append\r\n  \
                 exit /b 0\r\n)\r\n>>\"{calls}\" echo [%~1] [%~2] [%~3]\r\n\
                 findstr \"^\" > \"{stdin}\"\r\nexit /b {code}\r\n"
            ),
        );
        #[cfg(not(windows))]
        let (path, script) = (
            dir.join("obsidian"),
            format!(
                "#!/bin/sh\nif [ \"$2\" = --help ]; then echo '      {help_flag}  Text to append'; \
                 exit 0; fi\necho \"[$1] [$2] [$3]\" >> '{calls}'\ncat > '{stdin}'\nexit {code}\n"
            ),
        );
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path.display().to_string()
    }

    fn mock_calls(dir: &Path) -> (Vec<String>, String) {
        let calls = fs::read_to_string(dir.join("calls.txt")).unwrap_or_default();
        let stdin = fs::read_to_string(dir.join("stdin.txt")).unwrap_or_default();
        (calls.lines().map(str::to_string).collect(), stdin)
    }

    #[tokio::test]
    async fn obsidian_handoff_follows_the_installed_release_and_never_resends() {
        let report = "## Daily review\n- shipped 한글 note\n";

        // 0.8+ lists --append-file: the report goes through stdin, in one call.
        let new = tempfile::tempdir().unwrap();
        let program = mock_obsidian(new.path(), "--append-file PATH", 0);
        append_to_obsidian_daily_with(&program, report)
            .await
            .unwrap();
        let (calls, stdin) = mock_calls(new.path());
        assert_eq!(calls, ["[daily] [--append-file] [-]"]);
        assert_eq!(stdin, report);

        // 0.7 only has --append: the legacy argument form, in one call.
        let old = tempfile::tempdir().unwrap();
        let program = mock_obsidian(old.path(), "--append APPEND", 0);
        append_to_obsidian_daily_with(&program, "- shipped the weekly report")
            .await
            .unwrap();
        let (calls, stdin) = mock_calls(old.path());
        assert_eq!(calls, ["[daily] [--append=- shipped the weekly report] []"]);
        assert_eq!(stdin, "");

        // A failed append is reported, not sent again.
        let failing = tempfile::tempdir().unwrap();
        let program = mock_obsidian(failing.path(), "--append-file PATH", 3);
        let err = append_to_obsidian_daily_with(&program, report)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("exited with"), "{err:#}");
        assert_eq!(mock_calls(failing.path()).0.len(), 1);
    }

    #[test]
    fn json_view_reads_top_level_then_nested_manifest_fields() {
        let value = json!({
            "manifest": { "id": "outlook", "name": "Outlook", "icon": "📧" },
            "installed": true,
            "error": null,
            "note": "auth required",
        });
        let view = JsonView(&value);
        assert_eq!(view.text(&["id"]).as_deref(), Some("outlook"));
        assert_eq!(
            view.text(&["display_name", "name"]).as_deref(),
            Some("Outlook")
        );
        assert_eq!(view.flag(&["installed"]), Some(true));
        assert_eq!(view.flag(&["enabled"]), None);
        assert_eq!(
            view.text(&["error", "note"]).as_deref(),
            Some("auth required")
        );
    }
}
