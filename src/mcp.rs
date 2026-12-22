//! Model Context Protocol (stdio JSON-RPC 2.0) server for BiteFoundry WorkStack.
//!
//! Exposes Focus, tasks, OKRs, the unified plugin Inbox, reviews, and search to AI agents.
//! Safety baseline (from `bitefoundry-mcp`):
//! - `--read-only` hides and rejects every write/destructive tool.
//! - Only permanent hard-delete tools (`task_delete`, `objective_delete`) require
//!   `"confirm": true`; normal writes run on the first call.
//! - Every tool schema declares `"additionalProperties": false` and handlers reject unknown keys.

use std::sync::Arc;

use anyhow::Result;
use bitefoundry_mcp::{
    run_stdio, Args, BoxFuture, McpError, McpHandler, McpServerConfig, McpToolDef, ToolAnnotations,
    ToolCallOutput,
};
use bitefoundry_serve::default_http_mcp_config;
use chrono::NaiveDate;
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    config::{user_plugins_dir, AppConfig},
    domain::{
        build_day_review, build_task_context, build_weekly_summary, compute_focus_board,
        parse_quick_add, render_task_context_markdown,
    },
    models::{CheckpointMeta, NewTask, Priority, TaskPatch, TaskStatus},
    plugins::{pull_all_into_store, PluginRegistry},
    serve::{merge_unique, normalize_objective_ids, normalize_tags, resolve_day, today},
    storage::{StaleTask, WorkStore},
};

/// Server name reported in `initialize.serverInfo.name`.
pub const SERVER_NAME: &str = "bitefoundry-workstack";

const INSTRUCTIONS: &str = "BiteFoundry WorkStack: personal execution hub. Start with `focus` \
for today's ranked queue, `task_context` for AI-ready task context, and `inbox_list` for items \
pulled from connected work apps. Dates accept YYYY-MM-DD or shorthand (today, tomorrow, +3d, fri). \
Hard deletes require \"confirm\": true.";

const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;

/// MCP handler backed by a [`WorkStore`] and the active [`AppConfig`]. Cheap to clone.
#[derive(Clone)]
pub struct WorkstackMcpHandler {
    store: WorkStore,
    config: Arc<AppConfig>,
    tools: Arc<[McpToolDef]>,
}

impl WorkstackMcpHandler {
    pub fn new(store: WorkStore, config: AppConfig) -> Self {
        Self {
            store,
            config: Arc::new(config),
            tools: workstack_tools().into(),
        }
    }

    /// Runs synchronous SQLite / plugin-manifest work on Tokio's blocking pool.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> Result<T, McpError> + Send + 'static,
    ) -> Result<T, McpError> {
        let handler = self.clone();
        tokio::task::spawn_blocking(move || work(&handler))
            .await
            .map_err(|err| McpError::internal(format!("tool task failed: {err}")))?
    }

    fn call_sync(&self, name: &str, args: Args<'_>) -> Result<ToolCallOutput, McpError> {
        let today = today();
        match name {
            // ---------------------------------------------------------------- reads
            "focus" => {
                args.reject_unknown(&[])?;
                let board = compute_focus_board(&self.store, today).map_err(store_err)?;
                structured(&board)
            }
            "tasks_list" => {
                args.reject_unknown(&["status"])?;
                let status = args
                    .optional_str("status")?
                    .map(|raw| parse_status(&raw))
                    .transpose()?;
                let tasks = self.store.list_tasks(status).map_err(store_err)?;
                structured(&json!({ "count": tasks.len(), "tasks": tasks }))
            }
            "task_context" => {
                args.reject_unknown(&["id", "format"])?;
                let id = args.required_str("id")?;
                let format = args
                    .optional_str("format")?
                    .unwrap_or_else(|| "md".to_string())
                    .to_ascii_lowercase();
                if !matches!(format.as_str(), "md" | "markdown" | "json") {
                    return Err(McpError::invalid_params(format!(
                        "unsupported format '{format}' (expected md or json)"
                    )));
                }
                self.ensure_task(&id)?;
                let ctx = build_task_context(&self.store, &id).map_err(store_err)?;
                if format == "json" {
                    structured(&ctx)
                } else {
                    Ok(ToolCallOutput::text(render_task_context_markdown(&ctx)))
                }
            }
            "okr_list" => {
                args.reject_unknown(&[])?;
                let objectives = self.store.list_objectives().map_err(store_err)?;
                structured(&json!({ "objectives": objectives }))
            }
            "inbox_list" => {
                args.reject_unknown(&["plugin_id", "include_triaged"])?;
                let plugin_id = args.optional_str("plugin_id")?;
                let include_triaged = args.optional_bool("include_triaged")?.unwrap_or(false);
                let items = self
                    .store
                    .list_inbox(plugin_id.as_deref(), include_triaged)
                    .map_err(store_err)?;
                structured(&json!({ "count": items.len(), "items": items }))
            }
            "review_day" => {
                args.reject_unknown(&["day"])?;
                let day = optional_day(&args, "day", today)?;
                let review = build_day_review(&self.store, day).map_err(store_err)?;
                structured(&review)
            }
            "review_weekly" => {
                args.reject_unknown(&["end_day"])?;
                let end_day = optional_day(&args, "end_day", today)?;
                let summary = build_weekly_summary(&self.store, end_day).map_err(store_err)?;
                structured(&summary)
            }
            "search" => {
                args.reject_unknown(&["query", "limit"])?;
                let query = args.required_str("query")?;
                let limit =
                    args.bounded_usize("limit", DEFAULT_SEARCH_LIMIT, 1, MAX_SEARCH_LIMIT)?;
                let hits = self.store.search(&query, limit).map_err(store_err)?;
                structured(&json!({ "query": query, "count": hits.len(), "hits": hits }))
            }
            "plugins_list" => {
                args.reject_unknown(&[])?;
                let counts = self.store.inbox_counts_by_plugin().map_err(store_err)?;
                let plugins_dir = user_plugins_dir();
                let mut registry = PluginRegistry::load(&self.config, &plugins_dir);
                registry.sync_counts(&counts);
                structured(&registry.remote_view(&plugins_dir))
            }

            // ---------------------------------------------------------------- writes
            "task_create" => {
                args.reject_unknown(&[
                    "title",
                    "detail",
                    "priority",
                    "due",
                    "scheduled",
                    "estimate_minutes",
                    "tags",
                    "objective_ids",
                    "parse_shorthand",
                ])?;
                let new = build_new_task(&args, today)?;
                let task = self.store.create_task(new).map_err(store_err)?;
                structured(&task)
            }
            "task_update" => {
                args.reject_unknown(&[
                    "id",
                    "title",
                    "detail",
                    "priority",
                    "due",
                    "scheduled",
                    "estimate_minutes",
                    "tags",
                    "objective_ids",
                    "expected_updated_at",
                ])?;
                let id = args.required_str("id")?;
                let expected_updated_at = args.optional_str("expected_updated_at")?;
                let patch = TaskPatch {
                    title: args.optional_str("title")?,
                    detail: args.optional_text("detail")?,
                    status: None,
                    priority: args
                        .optional_str("priority")?
                        .map(|raw| parse_priority(&raw))
                        .transpose()?,
                    due: clearable_date(&args, "due", today)?,
                    scheduled: clearable_date(&args, "scheduled", today)?,
                    estimate_minutes: clearable_i64(&args, "estimate_minutes")?,
                    tags: args
                        .optional_str_array("tags")?
                        .map(|tags| dedup(normalize_tags(tags))),
                    objective_ids: args
                        .optional_str_array("objective_ids")?
                        .map(|ids| dedup(normalize_objective_ids(ids))),
                };
                self.ensure_task(&id)?;
                let task = self
                    .store
                    .update_task_checked(&id, patch, expected_updated_at.as_deref())
                    .map_err(store_err)?;
                structured(&task)
            }
            "task_set_status" => {
                args.reject_unknown(&["id", "status"])?;
                let id = args.required_str("id")?;
                let status = parse_status(&args.required_str("status")?)?;
                self.ensure_task(&id)?;
                let task = self.store.set_task_status(&id, status).map_err(store_err)?;
                structured(&task)
            }
            "subtask_toggle" => {
                args.reject_unknown(&["subtask_id"])?;
                let subtask_id = required_i64(&args, "subtask_id")?;
                let subtask = self.store.toggle_subtask(subtask_id).map_err(store_err)?;
                structured(&subtask)
            }
            "checkpoint_add" => {
                args.reject_unknown(&["task_id", "summary", "done", "next", "blockers", "day"])?;
                let task_id = args.required_str("task_id")?;
                let summary = args.required_str("summary")?;
                let meta = CheckpointMeta {
                    done: args.optional_str_array("done")?.unwrap_or_default(),
                    next: args.optional_str_array("next")?.unwrap_or_default(),
                    blockers: args.optional_str_array("blockers")?.unwrap_or_default(),
                };
                let day = day_string(optional_day(&args, "day", today)?);
                self.ensure_task(&task_id)?;
                let entry = self
                    .store
                    .add_checkpoint(&day, &task_id, &summary, meta)
                    .map_err(store_err)?;
                structured(&entry)
            }
            "worklog_add" => {
                args.reject_unknown(&["text", "task_id", "minutes", "day"])?;
                let text = args.required_str("text")?;
                let task_id = args.optional_str("task_id")?;
                let minutes = args.optional_i64("minutes")?;
                let day = day_string(optional_day(&args, "day", today)?);
                let entry = self
                    .store
                    .add_worklog(&day, task_id.as_deref(), minutes, &text)
                    .map_err(store_err)?;
                structured(&entry)
            }
            "inbox_capture" => {
                args.reject_unknown(&["title", "summary", "source_url"])?;
                let title = args.required_str("title")?;
                let summary = args.optional_text("summary")?.unwrap_or_default();
                let source_url = args.optional_str("source_url")?;
                let item = self
                    .store
                    .add_manual_inbox(&title, &summary, source_url.as_deref())
                    .map_err(store_err)?;
                structured(&item)
            }
            "inbox_convert" => {
                args.reject_unknown(&["id", "priority"])?;
                let id = args.required_str("id")?;
                let priority = args
                    .optional_str("priority")?
                    .map(|raw| parse_priority(&raw))
                    .transpose()?;
                let task = self
                    .store
                    .convert_inbox_to_task(&id, priority)
                    .map_err(store_err)?;
                structured(&task)
            }
            "okr_progress" => {
                args.reject_unknown(&["kr_id", "progress"])?;
                let kr_id = args.required_str("kr_id")?;
                let progress = required_i64(&args, "progress")?;
                let kr = self
                    .store
                    .set_kr_progress(&kr_id, clamp_progress(progress))
                    .map_err(store_err)?;
                structured(&kr)
            }

            // ---------------------------------------------------------------- hard deletes
            "task_delete" => {
                args.reject_unknown(&["id", "confirm"])?;
                args.required_true("confirm")?;
                let id = args.required_str("id")?;
                if !self.store.delete_task(&id).map_err(store_err)? {
                    return Err(not_found("task", &id));
                }
                structured(&json!({ "deleted": id }))
            }
            "objective_delete" => {
                args.reject_unknown(&["id", "confirm"])?;
                args.required_true("confirm")?;
                let id = args.required_str("id")?;
                if !self.store.delete_objective(&id).map_err(store_err)? {
                    return Err(not_found("objective", &id));
                }
                structured(&json!({ "deleted": id }))
            }

            other => Err(McpError::unknown_tool(other)),
        }
    }

    async fn inbox_pull(&self, args: Args<'_>) -> Result<ToolCallOutput, McpError> {
        args.reject_unknown(&["plugin_id"])?;
        let plugin_id = args.optional_str("plugin_id")?;
        let mut registry = self
            .blocking(|h| Ok(PluginRegistry::load(&h.config, &user_plugins_dir())))
            .await?;
        if let Some(id) = plugin_id.as_deref() {
            if registry.get(id).is_none() {
                return Err(not_found("plugin", id));
            }
        }
        let outcome = pull_all_into_store(&mut registry, &self.store, plugin_id.as_deref()).await;
        let reports = outcome.reports;
        let failed: Vec<&str> = reports
            .iter()
            .filter(|report| !report.is_ok())
            .map(|report| report.plugin_id.as_str())
            .collect();
        let targeted_failure =
            plugin_id.is_some() && reports.iter().any(|r| r.error.is_some() && !r.muted);
        Ok(structured(&json!({
            "reports": to_json(&reports)?,
            "failed": failed,
            "inbox_counts": outcome.counts,
            "warnings": outcome.counts_warning.into_iter().collect::<Vec<_>>(),
        }))?
        .with_error(targeted_failure))
    }

    fn ensure_task(&self, id: &str) -> Result<(), McpError> {
        match self.store.get_task(id).map_err(store_err)? {
            Some(_) => Ok(()),
            None => Err(not_found("task", id)),
        }
    }
}

impl McpHandler for WorkstackMcpHandler {
    fn tools(&self) -> &[McpToolDef] {
        &self.tools
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        raw: Value,
    ) -> BoxFuture<'a, Result<ToolCallOutput, McpError>> {
        Box::pin(async move {
            if name == "inbox_pull" {
                return self.inbox_pull(Args::new(&raw)?).await;
            }
            let name = name.to_string();
            self.blocking(move |h| h.call_sync(&name, Args::new(&raw)?))
                .await
        })
    }
}

/// Stdio MCP server configuration (`--read-only` hides and rejects every write tool).
pub fn mcp_config(read_only: bool) -> McpServerConfig {
    McpServerConfig::new(SERVER_NAME, env!("CARGO_PKG_VERSION"))
        .with_instructions(INSTRUCTIONS)
        .with_read_only(read_only)
}

/// Streamable HTTP MCP (`serve`, `POST /mcp`) configuration: write tools stay hidden and
/// rejected unless `allow_write` (`--mcp-allow-write`).
pub fn http_mcp_config(allow_write: bool, max_output_chars: usize) -> McpServerConfig {
    default_http_mcp_config(SERVER_NAME, env!("CARGO_PKG_VERSION"))
        .with_instructions(INSTRUCTIONS)
        .with_read_only(!allow_write)
        .with_max_output_chars(max_output_chars)
}

/// Runs the WorkStack MCP server over stdin/stdout until EOF.
pub async fn run_mcp(
    store: WorkStore,
    config: AppConfig,
    read_only: bool,
    max_output_chars: usize,
) -> Result<()> {
    Ok(run_stdio(
        mcp_config(read_only).with_max_output_chars(max_output_chars),
        WorkstackMcpHandler::new(store, config),
    )
    .await?)
}

/// Full WorkStack tool catalog (9 read-only, 10 write, 2 destructive).
pub fn workstack_tools() -> Vec<McpToolDef> {
    let date = |desc: &str| {
        json!({
            "type": "string",
            "description": format!("{desc} (YYYY-MM-DD or shorthand: today, tomorrow, +3d, fri)")
        })
    };
    let nullable_date = |desc: &str| {
        json!({
            "type": ["string", "null"],
            "description": format!("{desc} (YYYY-MM-DD or shorthand; null or \"\" clears it)")
        })
    };
    let status = json!({
        "type": "string", "enum": ["open", "started", "done", "dropped"],
        "description": "Task status to filter by or set"
    });
    let priority = json!({
        "type": "string", "enum": ["P0", "P1", "P2", "P3"],
        "description": "Task priority from P0 (highest) to P3 (lowest)"
    });
    let string_array =
        |desc: &str| json!({ "type": "array", "items": { "type": "string" }, "description": desc });
    let text = |desc: &str| json!({ "type": "string", "description": desc });
    let confirm = json!({
        "type": "boolean",
        "description": "Must be literally true to permanently delete"
    });

    let mut tools = vec![
        // ------------------------------------------------------------------ read-only
        McpToolDef::read_only(
            "focus",
            "Today's ranked Focus queue (overdue → due/scheduled today → started → priority), \
             blocked tasks, today's check-in, and completions.",
            object_schema(json!({}), &[]),
        ),
        McpToolDef::read_only(
            "tasks_list",
            "List local tasks across all statuses, sorted by priority then due date. Filter by \
             one status (open, started, done, dropped). Returns JSON {count, tasks}. An unknown \
             status yields invalid_params. Use task_context with a returned id for subtasks and \
             worklogs, or focus for today's ranked queue.",
            object_schema(json!({ "status": status }), &[]),
        ),
        McpToolDef::read_only(
            "task_context",
            "AI-ready context for one task: details, aligned objectives, blockers, subtasks, and \
             recent checkpoints/worklogs. Markdown by default; format=json for structured output.",
            object_schema(
                json!({
                    "id": text("Task ID, e.g. T-0001"),
                    "format": { "type": "string", "enum": ["md", "json"], "description": "Output format (default md)" }
                }),
                &["id"],
            ),
        ),
        McpToolDef::read_only(
            "okr_list",
            "List objectives across all quarters with no arguments. Returns JSON with an \
             objectives array of {objective, key_results, average_progress} records. Pass a \
             key result's id to okr_progress to update its percentage.",
            object_schema(json!({}), &[]),
        ),
        McpToolDef::read_only(
            "inbox_list",
            "Read the local SQLite Inbox, newest first. Defaults to untriaged items (status \
             inbox) from all sources. Set include_triaged=true for all statuses or filter by \
             plugin_id. Returns JSON {count, items}. Use inbox_pull to refresh external items \
             or tasks_list to view tasks.",
            object_schema(
                json!({
                    "plugin_id": text("Only items from this plugin, e.g. outlook, teams, linear"),
                    "include_triaged": { "type": "boolean", "description": "Also include linked, converted, and dismissed items" }
                }),
                &[],
            ),
        ),
        McpToolDef::read_only(
            "review_day",
            "Review one day (default today). Pass day as YYYY-MM-DD or shorthand such as \
             yesterday. Invalid dates yield invalid_params. Returns JSON {day, checkin, \
             completed_tasks, started_tasks, worklogs, total_minutes}. started_tasks reflects \
             current status even for past dates. Use review_weekly for a seven-day summary.",
            object_schema(json!({ "day": date("Day to review, default today") }), &[]),
        ),
        McpToolDef::read_only(
            "review_weekly",
            "Seven-day roll-up ending on end_day: completions, minutes, check-ins, OKR progress.",
            object_schema(
                json!({ "end_day": date("Last day of the window, default today") }),
                &[],
            ),
        ),
        McpToolDef::read_only(
            "search",
            "Search local tasks, objectives, worklogs and Inbox items by Korean or English \
             text. A blank query or a limit outside 1-100 yields invalid_params. Returns JSON \
             {query, count, hits} with up to 20 hits by default. Each hit includes kind, id, \
             title and snippet. Use tasks_list to filter tasks by status.",
            object_schema(
                json!({
                    "query": text("Search text (Korean and English supported)"),
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_LIMIT, "description": "Max hits (default 20)" }
                }),
                &["query"],
            ),
        ),
        McpToolDef::read_only(
            "plugins_list",
            "List work-app plugins with install/enable status and open inbox counts.",
            object_schema(json!({}), &[]),
        ),
        // ------------------------------------------------------------------ writes
        McpToolDef::write(
            "task_create",
            "Create a task. Set parse_shorthand=true to parse quick-add tokens from the title \
             (!P1 @tomorrow ~30m #tag ^O-001); explicit fields override parsed values.",
            object_schema(
                json!({
                    "title": text("Task title"),
                    "detail": text("Markdown details"),
                    "priority": priority,
                    "due": date("Due date"),
                    "scheduled": date("Scheduled day"),
                    "estimate_minutes": { "type": "integer", "minimum": 0, "description": "Estimated effort in minutes" },
                    "tags": string_array("Tags without '#'"),
                    "objective_ids": string_array("Aligned objective IDs, e.g. O-001"),
                    "parse_shorthand": { "type": "boolean", "description": "Parse quick-add shorthand in title (default false)" }
                }),
                &["title"],
            ),
        ),
        McpToolDef::write(
            "task_update",
            "Update task fields. Omitted fields stay unchanged; tags/objective_ids replace the \
             current lists.",
            object_schema(
                json!({
                    "id": text("Task ID"),
                    "title": text("New title"),
                    "detail": text("New Markdown details"),
                    "priority": priority,
                    "due": nullable_date("Due date"),
                    "scheduled": nullable_date("Scheduled day"),
                    "estimate_minutes": { "type": ["integer", "null"], "minimum": 0, "description": "null clears it" },
                    "tags": string_array("Replacement tag list"),
                    "objective_ids": string_array("Replacement objective ID list"),
                    "expected_updated_at": text("updated_at from your last read; the update fails with a conflict if the task changed since")
                }),
                &["id"],
            ),
        ),
        McpToolDef::write(
            "task_set_status",
            "Set the status of an existing task by id to open, started, done or dropped. \
             Moving to done sets completed_at and leaving done clears it. Returns the updated \
             task as JSON. Unknown ids yield not_found and unsupported statuses yield \
             invalid_params. Use task_update for title, due date or priority changes.",
            object_schema(
                json!({ "id": text("Task ID"), "status": status }),
                &["id", "status"],
            ),
        )
        .with_annotations(ToolAnnotations::write().with_idempotent(true)),
        McpToolDef::write(
            "subtask_toggle",
            "Flip a subtask's done flag using the integer subtask_id from task_context \
             (format=json, subtasks[].id). Returns the updated subtask as JSON or not_found \
             for an unknown id. Calling twice restores the flag. Use task_set_status to \
             change the parent task's status.",
            object_schema(
                json!({ "subtask_id": { "type": "integer", "description": "Numeric subtask ID" } }),
                &["subtask_id"],
            ),
        ),
        McpToolDef::write(
            "checkpoint_add",
            "Record a progress snapshot for an existing task_id. Supply a nonempty summary \
             and optional string arrays done, next and blockers. The day defaults to today \
             (YYYY-MM-DD or shorthand). Returns the new JSON checkpoint with summary in text \
             and the arrays in meta. Unknown tasks yield not_found and invalid dates yield \
             invalid_params. Use worklog_add for notes or time and task_update to edit fields.",
            object_schema(
                json!({
                    "task_id": text("Task ID"),
                    "summary": text("One-line checkpoint summary"),
                    "done": string_array("What got done"),
                    "next": string_array("Next steps"),
                    "blockers": string_array("Current blockers"),
                    "day": date("Day to log under, default today")
                }),
                &["task_id", "summary"],
            ),
        ),
        McpToolDef::write(
            "worklog_add",
            "Append a free-form worklog entry with required nonempty text. Optionally link \
             a task_id, log minutes or set day (YYYY-MM-DD or shorthand, default today). \
             Returns the new JSON entry with kind=note. Unknown tasks yield not_found and \
             invalid dates yield invalid_params. Use checkpoint_add for structured progress.",
            object_schema(
                json!({
                    "text": text("Worklog text"),
                    "task_id": text("Related task ID"),
                    "minutes": { "type": "integer", "minimum": 0, "description": "Minutes spent on this worklog entry" },
                    "day": date("Day to log under, default today")
                }),
                &["text"],
            ),
        ),
        McpToolDef::write(
            "inbox_capture",
            "Create a manual Inbox item for later triage. Supply a nonempty title and \
             optional summary and source_url. Returns the new item as JSON with its id and \
             status=inbox. A missing or blank title yields invalid_params. Use inbox_pull \
             to import external items or inbox_convert to turn an item into a task.",
            object_schema(
                json!({
                    "title": text("Item title"),
                    "summary": text("Short summary"),
                    "source_url": text("Optional link to the source")
                }),
                &["title"],
            ),
        ),
        McpToolDef::write(
            "inbox_pull",
            "Fetch Inbox items from all enabled, installed work-app plugins or one plugin_id \
             and insert or update them in SQLite. Returns JSON {reports, failed, inbox_counts, \
             warnings}. Unknown ids yield not_found. A missing plugin executable appears in \
             failed. Only unmuted failures of a targeted plugin set isError. Use inbox_list \
             to read cached items without contacting external apps.",
            object_schema(
                json!({ "plugin_id": text("Only pull this plugin, e.g. outlook") }),
                &[],
            ),
        )
        .with_annotations(ToolAnnotations::write().with_open_world(true)),
        McpToolDef::write(
            "inbox_convert",
            "Convert an Inbox item by id from inbox_list. Copies title, summary and source \
             link into a task with optional priority (P0-P3, default P2) and marks the item \
             converted. Returns the new task as JSON or the existing linked task on repeat. \
             Unknown ids yield not_found and invalid priorities yield invalid_params.",
            object_schema(
                json!({ "id": text("Inbox item ID, e.g. C-0001"), "priority": priority }),
                &["id"],
            ),
        ),
        McpToolDef::write(
            "okr_progress",
            "Set a key result's absolute progress percentage using kr_id from okr_list. \
             Integer progress is clamped to 0-100. Returns the updated key result as JSON \
             with status done at 100 or active below 100. Unknown ids yield not_found and \
             non-integer progress yields invalid_params.",
            object_schema(
                json!({
                    "kr_id": text("Key result ID, e.g. KR-01"),
                    "progress": { "type": "integer", "minimum": 0, "maximum": 100, "description": "New completion percentage for the key result" }
                }),
                &["kr_id", "progress"],
            ),
        )
        .with_annotations(ToolAnnotations::write().with_idempotent(true)),
        // ------------------------------------------------------------------ destructive
        McpToolDef::destructive(
            "task_delete",
            "Permanently delete a task with its subtasks and links (requires confirm: true).",
            object_schema(
                json!({ "id": text("Task ID"), "confirm": confirm }),
                &["id", "confirm"],
            ),
        ),
        McpToolDef::destructive(
            "objective_delete",
            "Permanently delete an objective and its key results (requires confirm: true).",
            object_schema(
                json!({ "id": text("Objective ID, e.g. O-001"), "confirm": confirm }),
                &["id", "confirm"],
            ),
        ),
    ];
    for tool in &mut tools {
        tool.annotations.open_world_hint.get_or_insert(false);
    }
    tools
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn build_new_task(args: &Args<'_>, today: NaiveDate) -> Result<NewTask, McpError> {
    let title = args.required_str("title")?;
    let mut new = if args.optional_bool("parse_shorthand")?.unwrap_or(false) {
        parse_quick_add(&title, today).into_new_task()
    } else {
        NewTask {
            title,
            ..Default::default()
        }
    };
    if let Some(detail) = args.optional_text("detail")? {
        new.detail = detail;
    }
    if let Some(raw) = args.optional_str("priority")? {
        new.priority = Some(parse_priority(&raw)?);
    }
    if let Some(raw) = args.optional_str("due")? {
        new.due = Some(parse_date(&raw, today, "due")?);
    }
    if let Some(raw) = args.optional_str("scheduled")? {
        new.scheduled = Some(parse_date(&raw, today, "scheduled")?);
    }
    if let Some(minutes) = args.optional_i64("estimate_minutes")? {
        new.estimate_minutes = Some(minutes);
    }
    if let Some(tags) = args.optional_str_array("tags")? {
        merge_unique(&mut new.tags, normalize_tags(tags));
    }
    if let Some(ids) = args.optional_str_array("objective_ids")? {
        merge_unique(&mut new.objective_ids, normalize_objective_ids(ids));
    }
    Ok(new)
}

fn parse_status(raw: &str) -> Result<TaskStatus, McpError> {
    TaskStatus::parse_strict(raw).ok_or_else(|| {
        McpError::invalid_params(format!(
            "unknown status '{raw}' (expected open, started, done, or dropped)"
        ))
    })
}

fn parse_priority(raw: &str) -> Result<Priority, McpError> {
    Priority::parse_strict(raw).ok_or_else(|| {
        McpError::invalid_params(format!(
            "unknown priority '{raw}' (expected P0, P1, P2, or P3)"
        ))
    })
}

fn parse_date(raw: &str, today: NaiveDate, key: &str) -> Result<String, McpError> {
    resolve_day(raw, today).map(day_string).ok_or_else(|| {
        McpError::invalid_params(format!(
            "'{key}' must be YYYY-MM-DD or a shorthand like today, tomorrow, +3d, fri"
        ))
    })
}

fn optional_day(args: &Args<'_>, key: &str, today: NaiveDate) -> Result<NaiveDate, McpError> {
    match args.optional_str(key)? {
        None => Ok(today),
        Some(raw) => resolve_day(&raw, today).ok_or_else(|| {
            McpError::invalid_params(format!(
                "'{key}' must be YYYY-MM-DD or a shorthand like today, yesterday, +3d"
            ))
        }),
    }
}

/// Absent → no change, `null` / `""` → clear, string → parsed date.
fn clearable_date(
    args: &Args<'_>,
    key: &str,
    today: NaiveDate,
) -> Result<Option<Option<String>>, McpError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Some(None)),
        Some(Value::String(s)) => parse_date(s, today, key).map(|day| Some(Some(day))),
        Some(_) => Err(McpError::invalid_params(format!(
            "'{key}' must be a date string or null"
        ))),
    }
}

/// Absent → no change, `null` → clear, integer → set.
fn clearable_i64(args: &Args<'_>, key: &str) -> Result<Option<Option<i64>>, McpError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => value
            .as_i64()
            .map(|n| Some(Some(n)))
            .ok_or_else(|| McpError::invalid_params(format!("'{key}' must be an integer or null"))),
    }
}

fn required_i64(args: &Args<'_>, key: &str) -> Result<i64, McpError> {
    args.optional_i64(key)?
        .ok_or_else(|| McpError::invalid_params(format!("missing required argument: '{key}'")))
}

fn day_string(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

fn clamp_progress(progress: i64) -> u8 {
    u8::try_from(progress.clamp(0, 100)).unwrap_or(100)
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    merge_unique(&mut out, items);
    out
}

fn structured<T: Serialize>(value: &T) -> Result<ToolCallOutput, McpError> {
    ToolCallOutput::json_structured(value)
}

fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<Value, McpError> {
    serde_json::to_value(value)
        .map_err(|err| McpError::internal(format!("failed to serialize tool output: {err}")))
}

fn store_err(err: anyhow::Error) -> McpError {
    let message = format!("{err:#}");
    if err.is::<StaleTask>() {
        McpError::coded("conflict", message)
    } else if message.contains("not found") {
        McpError::coded("not_found", message)
    } else {
        McpError::internal(message)
    }
}

fn not_found(kind: &str, id: &str) -> McpError {
    McpError::coded("not_found", format!("{kind} {id} not found"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use bitefoundry_mcp::{handle_json_line, tool_catalog, validate_schema_additional_properties};

    use super::*;

    const READ_ONLY_TOOLS: [&str; 9] = [
        "focus",
        "tasks_list",
        "task_context",
        "okr_list",
        "inbox_list",
        "review_day",
        "review_weekly",
        "search",
        "plugins_list",
    ];

    fn handler() -> WorkstackMcpHandler {
        WorkstackMcpHandler::new(WorkStore::open_in_memory().unwrap(), AppConfig::default())
    }

    fn content(out: &ToolCallOutput) -> &Value {
        out.structured_content.as_ref().unwrap()
    }

    #[test]
    fn every_tool_schema_is_strict_and_names_are_unique() {
        let tools = workstack_tools();
        assert_eq!(tools.len(), 21);
        let mut names = HashSet::new();
        for tool in &tools {
            validate_schema_additional_properties(&tool.input_schema)
                .unwrap_or_else(|err| panic!("{}: {err}", tool.name));
            assert!(
                names.insert(tool.name.as_str()),
                "duplicate tool {}",
                tool.name
            );
        }
    }

    #[test]
    fn every_tool_documents_parameters_and_external_access() {
        let tools = workstack_tools();
        assert_eq!(tools.len(), 21);
        for tool in tools {
            assert_eq!(
                tool.annotations.open_world_hint,
                Some(tool.name == "inbox_pull"),
                "{}",
                tool.name
            );
            for (key, param) in tool.input_schema["properties"].as_object().unwrap() {
                assert!(
                    param["description"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "{}.{key}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn read_only_catalog_exposes_only_read_tools() {
        let tools = workstack_tools();
        let catalog = tool_catalog(&tools, true);
        let names: HashSet<&str> = catalog.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, READ_ONLY_TOOLS.into_iter().collect::<HashSet<_>>());
        assert!(catalog
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true));
        assert_eq!(tool_catalog(&tools, false).len(), 21);
    }

    #[test]
    fn only_hard_delete_tools_require_confirm() {
        for tool in workstack_tools() {
            let destructive = matches!(tool.name.as_str(), "task_delete" | "objective_delete");
            assert_eq!(tool.requires_confirm, destructive, "{}", tool.name);
            assert_eq!(
                tool.annotations.destructive_hint, destructive,
                "{}",
                tool.name
            );
        }
    }

    #[tokio::test]
    async fn task_create_then_task_context() {
        let h = handler();
        let out = h
            .call_tool(
                "task_create",
                json!({
                    "title": "Draft launch post !P1 #launch ~30m",
                    "parse_shorthand": true,
                    "detail": "## Outline\n- hook\n- demo gif",
                    "tags": ["blog"]
                }),
            )
            .await
            .unwrap();
        let task = content(&out);
        assert_eq!(task["title"], "Draft launch post");
        assert_eq!(task["priority"], "P1");
        assert_eq!(task["estimate_minutes"], 30);
        assert_eq!(task["tags"], json!(["launch", "blog"]));
        let id = task["id"].as_str().unwrap().to_string();

        let md = h
            .call_tool("task_context", json!({ "id": id }))
            .await
            .unwrap();
        assert!(md.structured_content.is_none());
        assert!(md.text.contains("Draft launch post"));
        assert!(md.text.contains("Outline"));

        let js = h
            .call_tool("task_context", json!({ "id": id, "format": "json" }))
            .await
            .unwrap();
        assert_eq!(content(&js)["task"]["id"], id.as_str());

        let literal = h
            .call_tool("task_create", json!({ "title": "Keep #literal !P0 text" }))
            .await
            .unwrap();
        assert_eq!(content(&literal)["title"], "Keep #literal !P0 text");

        let missing = h
            .call_tool("task_context", json!({ "id": "T-9999" }))
            .await
            .unwrap_err();
        assert!(matches!(missing, McpError::Coded { ref code, .. } if code == "not_found"));
    }

    #[tokio::test]
    async fn task_update_sets_and_clears_fields() {
        let h = handler();
        let created = h
            .call_tool(
                "task_create",
                json!({ "title": "Plan sprint", "due": "2026-12-20", "estimate_minutes": 60 }),
            )
            .await
            .unwrap();
        let id = content(&created)["id"].as_str().unwrap().to_string();

        let updated = h
            .call_tool(
                "task_update",
                json!({ "id": id, "priority": "p0", "due": null, "estimate_minutes": null }),
            )
            .await
            .unwrap();
        let task = content(&updated);
        assert_eq!(task["priority"], "P0");
        assert_eq!(task["due"], Value::Null);
        assert_eq!(task["estimate_minutes"], Value::Null);
        assert_eq!(task["title"], "Plan sprint");

        let started = h
            .call_tool("task_set_status", json!({ "id": id, "status": "started" }))
            .await
            .unwrap();
        assert_eq!(content(&started)["status"], "started");
    }

    #[tokio::test]
    async fn task_update_rejects_a_stale_expected_updated_at() {
        let h = handler();
        let created = h
            .call_tool("task_create", json!({ "title": "Draft" }))
            .await
            .unwrap();
        let id = content(&created)["id"].as_str().unwrap().to_string();
        let read = content(&created)["updated_at"]
            .as_str()
            .unwrap()
            .to_string();

        let mine = json!({ "id": id, "title": "Mine", "expected_updated_at": read });
        let first = h.call_tool("task_update", mine).await.unwrap();
        assert_ne!(content(&first)["updated_at"], read.as_str());
        let theirs = json!({ "id": id, "title": "Theirs", "expected_updated_at": read });
        let stale = h.call_tool("task_update", theirs).await.unwrap_err();
        assert!(matches!(stale, McpError::Coded { ref code, .. } if code == "conflict"));
        assert_eq!(h.store.get_task(&id).unwrap().unwrap().title, "Mine");
    }

    #[tokio::test]
    async fn task_delete_requires_literal_confirm_true() {
        let h = handler();
        let created = h
            .call_tool("task_create", json!({ "title": "Disposable" }))
            .await
            .unwrap();
        let id = content(&created)["id"].as_str().unwrap().to_string();

        for bad in [
            json!({ "id": id }),
            json!({ "id": id, "confirm": false }),
            json!({ "id": id, "confirm": "true" }),
        ] {
            assert!(
                h.call_tool("task_delete", bad.clone()).await.is_err(),
                "accepted {bad}"
            );
        }
        assert!(h.store.get_task(&id).unwrap().is_some());

        let out = h
            .call_tool("task_delete", json!({ "id": id, "confirm": true }))
            .await
            .unwrap();
        assert_eq!(content(&out)["deleted"], id.as_str());
        assert!(h.store.get_task(&id).unwrap().is_none());

        let again = h
            .call_tool("task_delete", json!({ "id": id, "confirm": true }))
            .await
            .unwrap_err();
        assert!(matches!(again, McpError::Coded { ref code, .. } if code == "not_found"));
    }

    #[tokio::test]
    async fn read_only_server_hides_and_blocks_write_tools() {
        let h = handler();
        let config = mcp_config(true);

        let list = handle_json_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            &config,
            &h,
        )
        .await
        .unwrap();
        let list: Value = serde_json::from_str(&list).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 9);

        let call = handle_json_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"task_create","arguments":{"title":"blocked"}}}"#,
            &config,
            &h,
        )
        .await
        .unwrap();
        let call: Value = serde_json::from_str(&call).unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert!(call["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read-only"));
        assert!(h.store.list_tasks(None).unwrap().is_empty());

        let focus = handle_json_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"focus","arguments":{}}}"#,
            &config,
            &h,
        )
        .await
        .unwrap();
        let focus: Value = serde_json::from_str(&focus).unwrap();
        assert_eq!(focus["result"]["isError"], false);
    }

    #[tokio::test]
    async fn rejects_unknown_arguments_and_bad_values() {
        let h = handler();
        assert!(h
            .call_tool("focus", json!({ "verbose": true }))
            .await
            .is_err());
        assert!(h
            .call_tool("task_create", json!({ "title": "x", "priority": "P9" }))
            .await
            .is_err());
        assert!(h
            .call_tool("task_create", json!({ "title": "x", "due": "someday" }))
            .await
            .is_err());
        assert!(matches!(
            h.call_tool("nope", json!({})).await.unwrap_err(),
            McpError::UnknownTool(_)
        ));
    }

    #[tokio::test]
    async fn inbox_pull_rejects_unknown_plugins_and_lists_failures() {
        let h = handler();
        let unknown = h
            .call_tool("inbox_pull", json!({ "plugin_id": "nope" }))
            .await
            .unwrap_err();
        assert!(matches!(unknown, McpError::Coded { ref code, .. } if code == "not_found"));

        let mut config = AppConfig::default();
        config.set_plugin_enabled("outlook", false);
        let h = WorkstackMcpHandler::new(WorkStore::open_in_memory().unwrap(), config);
        let out = h
            .call_tool("inbox_pull", json!({ "plugin_id": "outlook" }))
            .await
            .unwrap();
        assert_eq!(content(&out)["failed"], json!(["outlook"]));
        // A disabled plugin is an expected (muted) outcome, not a tool error.
        assert!(!out.is_error);
    }

    #[tokio::test]
    async fn inbox_and_okr_write_tools_round_trip() {
        let h = handler();
        let captured = h
            .call_tool(
                "inbox_capture",
                json!({ "title": "Review vendor contract", "summary": "Due Friday" }),
            )
            .await
            .unwrap();
        let inbox_id = content(&captured)["id"].as_str().unwrap().to_string();

        let converted = h
            .call_tool("inbox_convert", json!({ "id": inbox_id, "priority": "P1" }))
            .await
            .unwrap();
        assert_eq!(content(&converted)["priority"], "P1");
        let task_id = content(&converted)["id"].as_str().unwrap().to_string();

        let checkpoint = h
            .call_tool(
                "checkpoint_add",
                json!({ "task_id": task_id, "summary": "Read draft", "next": ["Send redlines"] }),
            )
            .await
            .unwrap();
        assert_eq!(content(&checkpoint)["kind"], "checkpoint");

        let objective = h
            .store
            .create_objective("2026-Q4", "Close vendors")
            .unwrap();
        let kr = h
            .store
            .add_key_result(&objective.id, "Contracts signed", "3")
            .unwrap();
        let progressed = h
            .call_tool("okr_progress", json!({ "kr_id": kr.id, "progress": 140 }))
            .await
            .unwrap();
        assert_eq!(content(&progressed)["progress"], 100);

        assert!(h
            .call_tool("objective_delete", json!({ "id": objective.id }))
            .await
            .is_err());
        let deleted = h
            .call_tool(
                "objective_delete",
                json!({ "id": objective.id, "confirm": true }),
            )
            .await
            .unwrap();
        assert_eq!(content(&deleted)["deleted"], objective.id.as_str());
    }
}
