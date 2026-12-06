//! Hardened loopback HTTP API for BiteFoundry WorkStack (`bitefoundry-workstack serve`).
//!
//! Every route lives under `/api/v1` except the auth-exempt `/health` probe. [`serve_http`]
//! binds through [`bitefoundry_serve::bind_and_serve`], which layers the standard BiteFoundry
//! DNS-rebinding `Host` guard, foreign-`Origin` / `Sec-Fetch-Site` rejection, exact-origin
//! CORS, and constant-time Bearer auth (a per-session token is generated on loopback).
//!
//! Request bodies must be sent as `Content-Type: application/json`; failures render as the
//! shared `{"ok": false, "error": {"code", "message"}}` envelope.

use std::sync::Arc;

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use bitefoundry_mcp::McpServerConfig;
use bitefoundry_serve::{
    bind_and_serve, harden_router, mcp_router, require_json_content_type,
    require_json_content_type_for_body, ApiError, HardenedServeConfig, ServeOptions,
};
use chrono::{Datelike, Duration, Local, NaiveDate};
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{json, Value};

use crate::{
    config::{user_plugins_dir, AppConfig},
    domain::{
        build_day_review, build_task_context, build_weekly_summary, compute_focus_board,
        parse_quick_add, quick_add::parse_due_token, render_daily_markdown,
        render_task_context_markdown, render_weekly_markdown,
    },
    mcp::{http_mcp_config, WorkstackMcpHandler},
    models::{
        DayReview, FocusBoard, InboxItem, InboxStatus, KeyResult, NewTask, Objective, Priority,
        Subtask, Task, TaskDetail, TaskPatch, TaskStatus, WeeklySummary,
    },
    plugins::{read_plugin_item, PluginRegistry, DEFAULT_READ_TIMEOUT_SECS},
    storage::{StaleTask, WorkStore},
};

/// Default loopback port for `bitefoundry-workstack serve`.
pub const DEFAULT_PORT: u16 = 8795;

const SERVICE_NAME: &str = "bitefoundry-workstack";
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 200;

type ApiResult<T> = Result<T, ApiError>;

#[derive(Clone)]
struct ApiState {
    store: WorkStore,
    config: Arc<AppConfig>,
}

/// Builds the WorkStack API router WITHOUT security middleware (use for in-process tests or
/// when the caller applies [`harden_router`] itself). `POST /mcp` serves read-only MCP.
pub fn raw_http_router(store: WorkStore, config: AppConfig) -> Router {
    let mcp = http_mcp_config(false, bitefoundry_mcp::DEFAULT_MAX_OUTPUT_CHARS);
    raw_http_router_with_mcp(store, config, mcp)
}

/// [`raw_http_router`] with Streamable HTTP MCP (`POST /mcp`) served under `mcp`.
pub fn raw_http_router_with_mcp(
    store: WorkStore,
    config: AppConfig,
    mcp: McpServerConfig,
) -> Router {
    let handler = Arc::new(WorkstackMcpHandler::new(store.clone(), config.clone()));
    let state = ApiState {
        store,
        config: Arc::new(config),
    };
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/focus", get(focus))
        .route("/api/v1/tasks", get(list_tasks).post(create_task))
        .route(
            "/api/v1/tasks/{id}",
            get(get_task).patch(update_task).delete(delete_task),
        )
        .route("/api/v1/tasks/{id}/status", post(set_task_status))
        .route("/api/v1/tasks/{id}/context", get(task_context))
        .route("/api/v1/tasks/{id}/subtasks", post(add_subtask))
        .route("/api/v1/subtasks/{id}/toggle", post(toggle_subtask))
        .route("/api/v1/okr", get(list_objectives).post(create_objective))
        .route("/api/v1/okr/{id}", delete(delete_objective))
        .route("/api/v1/kr/{id}/progress", post(set_kr_progress))
        .route("/api/v1/inbox", get(list_inbox).post(capture_inbox))
        .route("/api/v1/inbox/{id}/content", get(inbox_content))
        .route("/api/v1/inbox/{id}/convert", post(convert_inbox))
        .route("/api/v1/inbox/{id}/dismiss", post(dismiss_inbox))
        .route("/api/v1/review", get(review_day))
        .route("/api/v1/review/weekly", get(review_weekly))
        .route("/api/v1/report/{kind}", get(report))
        .route("/api/v1/plugins", get(list_plugins))
        .route("/api/v1/search", get(search))
        .with_state(state)
        .merge(mcp_router(mcp, handler))
}

/// Builds the WorkStack API router wrapped in the BiteFoundry security middleware stack.
pub fn build_http_router(
    store: WorkStore,
    config: AppConfig,
    serve_cfg: &HardenedServeConfig,
) -> Router {
    harden_router(raw_http_router(store, config), serve_cfg)
}

/// Binds the hardened API per `opts` and serves until `Ctrl+C` / `SIGTERM`.
///
/// Without an explicit token, loopback binds print a one-time generated Bearer token to stderr.
/// Non-loopback binds are refused by `bitefoundry-serve` unless an explicit token is configured.
pub async fn serve_http(
    store: WorkStore,
    config: AppConfig,
    opts: &ServeOptions,
    mcp: McpServerConfig,
) -> Result<()> {
    let bound = bind_and_serve(raw_http_router_with_mcp(store, config, mcp), opts).await?;
    eprintln!(
        "bitefoundry-workstack API listening on http://{}",
        bound.local_addr()
    );
    if bound.auth().is_generated() {
        if let Some(token) = bound.auth().token() {
            eprintln!("bearer token: {token}");
        }
    }
    Ok(bound.serve().await?)
}

// ---------------------------------------------------------------------------
// Request bodies & queries
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateTaskBody {
    quick_add: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    due: Option<String>,
    scheduled: Option<String>,
    estimate_minutes: Option<i64>,
    tags: Option<Vec<String>>,
    objective_ids: Option<Vec<String>>,
    parent_id: Option<String>,
    source_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpdateTaskBody {
    title: Option<String>,
    detail: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    #[serde(deserialize_with = "double_option")]
    due: Option<Option<String>>,
    #[serde(deserialize_with = "double_option")]
    scheduled: Option<Option<String>>,
    #[serde(deserialize_with = "double_option")]
    estimate_minutes: Option<Option<i64>>,
    tags: Option<Vec<String>>,
    objective_ids: Option<Vec<String>>,
    /// Fails with 409 when the task's `updated_at` no longer equals this value.
    expected_updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatusBody {
    status: String,
}

#[derive(Debug, Deserialize)]
struct TitleBody {
    title: String,
}

#[derive(Debug, Deserialize)]
struct ObjectiveBody {
    #[serde(default)]
    quarter: Option<String>,
    title: String,
}

#[derive(Debug, Deserialize)]
struct ProgressBody {
    progress: i64,
}

#[derive(Debug, Deserialize)]
struct InboxCaptureBody {
    title: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    source_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ConvertBody {
    priority: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StatusQuery {
    status: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FormatQuery {
    format: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct InboxQuery {
    plugin: Option<String>,
    all: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DayQuery {
    #[serde(alias = "end", alias = "end_day")]
    day: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchQuery {
    q: Option<String>,
    limit: Option<usize>,
}

/// Distinguishes an absent field (`None`) from an explicit `null` (`Some(None)`).
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": SERVICE_NAME,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn focus(State(api): State<ApiState>) -> ApiResult<Json<FocusBoard>> {
    let board = compute_focus_board(&api.store, today()).map_err(read_err)?;
    Ok(Json(board))
}

async fn list_tasks(
    State(api): State<ApiState>,
    Query(query): Query<StatusQuery>,
) -> ApiResult<Json<Value>> {
    let status = non_blank(query.status)
        .map(|raw| parse_status(&raw))
        .transpose()?;
    let tasks = api.store.list_tasks(status).map_err(read_err)?;
    Ok(Json(json!({ "count": tasks.len(), "tasks": tasks })))
}

async fn create_task(
    State(api): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Task>)> {
    let raw: Value = parse_json_body(&headers, &body)?;
    let body = match raw {
        Value::String(text) => CreateTaskBody {
            quick_add: Some(text),
            ..Default::default()
        },
        other => serde_json::from_value(other)
            .map_err(|err| ApiError::bad_request(format!("invalid task body: {err}")))?,
    };
    let new = build_new_task(body, today())?;
    let task = api.store.create_task(new).map_err(write_err)?;
    Ok((StatusCode::CREATED, Json(task)))
}

async fn get_task(
    State(api): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<TaskDetail>> {
    let detail = api
        .store
        .get_task_detail(&id)
        .map_err(read_err)?
        .ok_or_else(|| task_not_found(&id))?;
    Ok(Json(detail))
}

async fn update_task(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Task>> {
    let body: UpdateTaskBody = parse_json_body(&headers, &body)?;
    ensure_task(&api.store, &id)?;
    let expected = body.expected_updated_at.clone();
    let patch = build_task_patch(body, today())?;
    let task = api
        .store
        .update_task_checked(&id, patch, expected.as_deref())
        .map_err(write_err)?;
    Ok(Json(task))
}

async fn delete_task(
    State(api): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !api.store.delete_task(&id).map_err(write_err)? {
        return Err(task_not_found(&id));
    }
    Ok(Json(json!({ "deleted": id })))
}

async fn set_task_status(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Task>> {
    let body: StatusBody = parse_json_body(&headers, &body)?;
    let status = parse_status(&body.status)?;
    ensure_task(&api.store, &id)?;
    let task = api.store.set_task_status(&id, status).map_err(write_err)?;
    Ok(Json(task))
}

async fn task_context(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<FormatQuery>,
) -> ApiResult<Response> {
    let format = non_blank(query.format)
        .unwrap_or_else(|| "json".to_string())
        .to_ascii_lowercase();
    if !matches!(format.as_str(), "json" | "md" | "markdown") {
        return Err(ApiError::bad_request(format!(
            "unsupported format '{format}' (expected md or json)"
        )));
    }
    ensure_task(&api.store, &id)?;
    let ctx = build_task_context(&api.store, &id).map_err(read_err)?;
    if format == "json" {
        return Ok(Json(ctx).into_response());
    }
    Ok((
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        render_task_context_markdown(&ctx),
    )
        .into_response())
}

async fn add_subtask(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Subtask>)> {
    let body: TitleBody = parse_json_body(&headers, &body)?;
    let title = required_text(&body.title, "title")?;
    ensure_task(&api.store, &id)?;
    let subtask = api.store.add_subtask(&id, &title).map_err(write_err)?;
    Ok((StatusCode::CREATED, Json(subtask)))
}

async fn toggle_subtask(
    State(api): State<ApiState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Subtask>> {
    let subtask = api.store.toggle_subtask(id).map_err(write_err)?;
    Ok(Json(subtask))
}

async fn list_objectives(State(api): State<ApiState>) -> ApiResult<Json<Value>> {
    let objectives = api.store.list_objectives().map_err(read_err)?;
    Ok(Json(json!({ "objectives": objectives })))
}

async fn create_objective(
    State(api): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Objective>)> {
    let body: ObjectiveBody = parse_json_body(&headers, &body)?;
    let title = required_text(&body.title, "title")?;
    let quarter = non_blank(body.quarter).unwrap_or_else(|| current_quarter(today()));
    let objective = api
        .store
        .create_objective(&quarter, &title)
        .map_err(write_err)?;
    Ok((StatusCode::CREATED, Json(objective)))
}

async fn delete_objective(
    State(api): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !api.store.delete_objective(&id).map_err(write_err)? {
        return Err(ApiError::not_found(format!("objective {id} not found")));
    }
    Ok(Json(json!({ "deleted": id })))
}

async fn set_kr_progress(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<KeyResult>> {
    let body: ProgressBody = parse_json_body(&headers, &body)?;
    let kr = api
        .store
        .set_kr_progress(&id, clamp_progress(body.progress))
        .map_err(write_err)?;
    Ok(Json(kr))
}

async fn list_inbox(
    State(api): State<ApiState>,
    Query(query): Query<InboxQuery>,
) -> ApiResult<Json<Value>> {
    let plugin = non_blank(query.plugin);
    let include_triaged = query.all.as_deref().is_some_and(is_truthy);
    let items = api
        .store
        .list_inbox(plugin.as_deref(), include_triaged)
        .map_err(read_err)?;
    Ok(Json(json!({ "count": items.len(), "items": items })))
}

async fn capture_inbox(
    State(api): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<InboxItem>)> {
    let body: InboxCaptureBody = parse_json_body(&headers, &body)?;
    let title = required_text(&body.title, "title")?;
    let source_url = non_blank(body.source_url);
    let item = api
        .store
        .add_manual_inbox(&title, &body.summary, source_url.as_deref())
        .map_err(write_err)?;
    Ok((StatusCode::CREATED, Json(item)))
}

async fn convert_inbox(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Task>)> {
    let body: ConvertBody = parse_optional_json_body(&headers, &body)?;
    let priority = non_blank(body.priority)
        .map(|raw| parse_priority(&raw))
        .transpose()?;
    let task = api
        .store
        .convert_inbox_to_task(&id, priority)
        .map_err(write_err)?;
    Ok((StatusCode::CREATED, Json(task)))
}

async fn dismiss_inbox(
    State(api): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<InboxItem>> {
    let item = api
        .store
        .set_inbox_status(&id, InboxStatus::Dismissed, None)
        .map_err(write_err)?;
    Ok(Json(item))
}

async fn inbox_content(
    State(api): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let Some(item) = api.store.get_inbox_item(&id).map_err(read_err)? else {
        return Err(ApiError::not_found(format!("inbox item '{id}' not found")));
    };
    let registry = PluginRegistry::load(&api.config, &user_plugins_dir());
    let mut note = None;
    if let Some(status) = registry.get(&item.plugin_id) {
        if status.enabled
            && status.installed
            && PluginRegistry::read_item_command(&status.manifest, &item.source_ref).is_some()
        {
            match read_plugin_item(
                &status.manifest,
                &item.source_ref,
                DEFAULT_READ_TIMEOUT_SECS,
            )
            .await
            {
                Ok(content) => {
                    return Ok(Json(json!({
                        "ok": true,
                        "id": item.id,
                        "source": "plugin",
                        "content": content,
                    })));
                }
                Err(err) => note = Some(format!("{err:#}")),
            }
        }
    }
    Ok(Json(json!({
        "ok": true,
        "id": item.id,
        "source": "summary",
        "content": item.summary,
        "note": note,
    })))
}

async fn review_day(
    State(api): State<ApiState>,
    Query(query): Query<DayQuery>,
) -> ApiResult<Json<DayReview>> {
    let day = day_or_today(query.day)?;
    let review = build_day_review(&api.store, day).map_err(read_err)?;
    Ok(Json(review))
}

async fn review_weekly(
    State(api): State<ApiState>,
    Query(query): Query<DayQuery>,
) -> ApiResult<Json<WeeklySummary>> {
    let end_day = day_or_today(query.day)?;
    let summary = build_weekly_summary(&api.store, end_day).map_err(read_err)?;
    Ok(Json(summary))
}

async fn report(
    State(api): State<ApiState>,
    Path(kind): Path<String>,
    Query(query): Query<DayQuery>,
) -> ApiResult<Json<Value>> {
    let day = day_or_today(query.day)?;
    let (kind, markdown) = match kind.trim().to_ascii_lowercase().as_str() {
        "daily" | "day" => {
            let review = build_day_review(&api.store, day).map_err(read_err)?;
            ("daily", render_daily_markdown(&review))
        }
        "weekly" | "week" => {
            let summary = build_weekly_summary(&api.store, day).map_err(read_err)?;
            ("weekly", render_weekly_markdown(&summary))
        }
        other => {
            return Err(ApiError::bad_request(format!(
                "unknown report kind '{other}' (expected daily or weekly)"
            )));
        }
    };
    Ok(Json(json!({ "kind": kind, "markdown": markdown })))
}

async fn list_plugins(State(api): State<ApiState>) -> ApiResult<Json<Value>> {
    let counts = api.store.inbox_counts_by_plugin().map_err(read_err)?;
    let plugins_dir = user_plugins_dir();
    let mut registry = PluginRegistry::load(&api.config, &plugins_dir);
    registry.sync_counts(&counts);
    Ok(Json(registry.remote_view(&plugins_dir)))
}

async fn search(
    State(api): State<ApiState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Value>> {
    let q = non_blank(query.q)
        .ok_or_else(|| ApiError::bad_request("query parameter 'q' is required"))?;
    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let hits = api.store.search(&q, limit).map_err(read_err)?;
    Ok(Json(
        json!({ "query": q, "count": hits.len(), "hits": hits }),
    ))
}

// ---------------------------------------------------------------------------
// Request → domain conversion
// ---------------------------------------------------------------------------

fn build_new_task(body: CreateTaskBody, today: NaiveDate) -> ApiResult<NewTask> {
    let mut new = match non_blank(body.quick_add) {
        Some(text) => parse_quick_add(&text, today).into_new_task(),
        None => NewTask::default(),
    };
    if let Some(title) = non_blank(body.title) {
        new.title = title;
    }
    if new.title.trim().is_empty() {
        return Err(ApiError::bad_request(
            "either 'quick_add' or 'title' is required",
        ));
    }
    if let Some(detail) = body.detail {
        new.detail = detail;
    }
    if let Some(raw) = non_blank(body.status) {
        new.status = Some(parse_status(&raw)?);
    }
    if let Some(raw) = non_blank(body.priority) {
        new.priority = Some(parse_priority(&raw)?);
    }
    if let Some(raw) = non_blank(body.due) {
        new.due = Some(parse_date(&raw, today, "due")?);
    }
    if let Some(raw) = non_blank(body.scheduled) {
        new.scheduled = Some(parse_date(&raw, today, "scheduled")?);
    }
    if body.estimate_minutes.is_some() {
        new.estimate_minutes = body.estimate_minutes;
    }
    if let Some(tags) = body.tags {
        merge_unique(&mut new.tags, normalize_tags(tags));
    }
    if let Some(ids) = body.objective_ids {
        merge_unique(&mut new.objective_ids, normalize_objective_ids(ids));
    }
    new.parent_id = non_blank(body.parent_id);
    new.source_url = non_blank(body.source_url);
    Ok(new)
}

fn build_task_patch(body: UpdateTaskBody, today: NaiveDate) -> ApiResult<TaskPatch> {
    if body
        .title
        .as_deref()
        .is_some_and(|title| title.trim().is_empty())
    {
        return Err(ApiError::bad_request("'title' must not be blank"));
    }
    Ok(TaskPatch {
        title: non_blank(body.title),
        detail: body.detail,
        status: non_blank(body.status)
            .map(|raw| parse_status(&raw))
            .transpose()?,
        priority: non_blank(body.priority)
            .map(|raw| parse_priority(&raw))
            .transpose()?,
        due: patch_date(body.due, today, "due")?,
        scheduled: patch_date(body.scheduled, today, "scheduled")?,
        estimate_minutes: body.estimate_minutes,
        tags: body.tags.map(|tags| dedup(normalize_tags(tags))),
        objective_ids: body
            .objective_ids
            .map(|ids| dedup(normalize_objective_ids(ids))),
    })
}

fn patch_date(
    raw: Option<Option<String>>,
    today: NaiveDate,
    field: &str,
) -> ApiResult<Option<Option<String>>> {
    match raw {
        None => Ok(None),
        Some(value) => match non_blank(value) {
            None => Ok(Some(None)),
            Some(text) => parse_date(&text, today, field).map(|day| Some(Some(day))),
        },
    }
}

fn parse_status(raw: &str) -> ApiResult<TaskStatus> {
    TaskStatus::parse_strict(raw).ok_or_else(|| {
        ApiError::bad_request(format!(
            "unknown status '{raw}' (expected open, started, done, or dropped)"
        ))
    })
}

fn parse_priority(raw: &str) -> ApiResult<Priority> {
    Priority::parse_strict(raw).ok_or_else(|| {
        ApiError::bad_request(format!(
            "unknown priority '{raw}' (expected P0, P1, P2, or P3)"
        ))
    })
}

fn parse_date(raw: &str, today: NaiveDate, field: &str) -> ApiResult<String> {
    resolve_day(raw, today)
        .map(|day| day.format("%Y-%m-%d").to_string())
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "'{field}' must be YYYY-MM-DD or a shorthand like today, tomorrow, +3d, fri"
            ))
        })
}

fn day_or_today(raw: Option<String>) -> ApiResult<NaiveDate> {
    let today = today();
    match non_blank(raw) {
        None => Ok(today),
        Some(text) => resolve_day(&text, today).ok_or_else(|| {
            ApiError::bad_request(format!(
                "invalid day '{text}' (expected YYYY-MM-DD, today, yesterday, ...)"
            ))
        }),
    }
}

fn required_text(raw: &str, field: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(format!(
            "'{field}' must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn ensure_task(store: &WorkStore, id: &str) -> ApiResult<()> {
    match store.get_task(id).map_err(read_err)? {
        Some(_) => Ok(()),
        None => Err(task_not_found(id)),
    }
}

fn task_not_found(id: &str) -> ApiError {
    ApiError::not_found(format!("task {id} not found"))
}

fn parse_json_body<T: DeserializeOwned>(headers: &HeaderMap, body: &[u8]) -> ApiResult<T> {
    require_json_content_type(headers)?;
    serde_json::from_slice(body)
        .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))
}

fn parse_optional_json_body<T: DeserializeOwned + Default>(
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<T> {
    require_json_content_type_for_body(headers, body)?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))
}

fn read_err(err: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{err:#}"))
}

fn write_err(err: anyhow::Error) -> ApiError {
    let message = format!("{err:#}");
    if err.is::<StaleTask>() {
        return ApiError::conflict(message);
    }
    // Database and disk failures (locked, I/O, disk full) are the server's, not the request's.
    if err
        .chain()
        .any(|e| e.is::<rusqlite::Error>() || e.is::<std::io::Error>())
    {
        ApiError::internal(message)
    } else if message.contains("not found") {
        ApiError::not_found(message)
    } else {
        ApiError::bad_request(message)
    }
}

fn is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn clamp_progress(progress: i64) -> u8 {
    u8::try_from(progress.clamp(0, 100)).unwrap_or(100)
}

fn current_quarter(day: NaiveDate) -> String {
    format!("{}-Q{}", day.year(), day.month0() / 3 + 1)
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    merge_unique(&mut out, items);
    out
}

// ---------------------------------------------------------------------------
// Shared request-normalization helpers (also used by `crate::mcp`)
// ---------------------------------------------------------------------------

/// Local calendar day used for Focus ranking, reviews, and relative date shorthand.
pub(crate) fn today() -> NaiveDate {
    Local::now().date_naive()
}

/// Resolves `YYYY-MM-DD` or quick-add date shorthand (`today`, `내일`, `+3d`, `fri`, ...),
/// plus `yesterday` / `어제` for reviews.
pub(crate) fn resolve_day(raw: &str, today: NaiveDate) -> Option<NaiveDate> {
    let trimmed = raw.trim().trim_start_matches('@');
    match trimmed.to_ascii_lowercase().as_str() {
        "yesterday" | "어제" => Some(today - Duration::days(1)),
        _ => parse_due_token(trimmed, today),
    }
}

/// Trims a value, mapping blank strings to `None`.
pub(crate) fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Normalizes tags like the quick-add parser (`#UX` → `ux`).
pub(crate) fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    tags.into_iter()
        .map(|t| t.trim().trim_start_matches('#').to_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Normalizes objective IDs like the quick-add parser (`^o-002` → `O-002`).
pub(crate) fn normalize_objective_ids(ids: Vec<String>) -> Vec<String> {
    ids.into_iter()
        .map(|id| id.trim().trim_start_matches('^').to_ascii_uppercase())
        .filter(|id| !id.is_empty())
        .collect()
}

/// Appends items from `extra` that are not already present in `into`.
pub(crate) fn merge_unique(into: &mut Vec<String>, extra: Vec<String>) {
    for item in extra {
        if !into.contains(&item) {
            into.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    fn test_router() -> (WorkStore, Router) {
        let store = WorkStore::open_in_memory().unwrap();
        let router = raw_http_router(store.clone(), AppConfig::default());
        (store, router)
    }

    async fn send(router: &Router, req: Request<Body>) -> (StatusCode, Value) {
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, value)
    }

    fn get_req(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn json_req(method: &str, uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn empty_req(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn health_reports_service_and_version() {
        let (_, router) = test_router();
        let (status, body) = send(&router, get_req("/health")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["service"], "bitefoundry-workstack");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn task_crud_roundtrip() {
        let (_, router) = test_router();

        // Quick-add shorthand
        let (status, task) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/tasks",
                json!({ "quick_add": "Ship API docs !P1 #docs ~45m" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        assert_eq!(task["title"], "Ship API docs");
        assert_eq!(task["priority"], "P1");
        assert_eq!(task["tags"], json!(["docs"]));
        assert_eq!(task["estimate_minutes"], 45);
        let id = task["id"].as_str().unwrap().to_string();

        // Structured fields
        let (status, plain) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/tasks",
                json!({ "title": "Plain task", "priority": "p3", "due": "2026-12-31" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(plain["priority"], "P3");
        assert_eq!(plain["due"], "2026-12-31");

        // Bare JSON string body is treated as quick-add text
        let (status, bare) = send(
            &router,
            json_req("POST", "/api/v1/tasks", json!("Bare string task !P0")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(bare["title"], "Bare string task");
        assert_eq!(bare["priority"], "P0");

        // Read
        let (status, detail) = send(&router, get_req(&format!("/api/v1/tasks/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["task"]["title"], "Ship API docs");

        // Patch (set + clear)
        let (status, patched) = send(
            &router,
            json_req(
                "PATCH",
                &format!("/api/v1/tasks/{id}"),
                json!({ "title": "Ship API reference", "due": "2027-01-15" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["title"], "Ship API reference");
        assert_eq!(patched["due"], "2027-01-15");

        let (status, cleared) = send(
            &router,
            json_req(
                "PATCH",
                &format!("/api/v1/tasks/{id}"),
                json!({ "due": null }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cleared["due"], Value::Null);
        assert_eq!(cleared["title"], "Ship API reference");

        // Status
        let (status, started) = send(
            &router,
            json_req(
                "POST",
                &format!("/api/v1/tasks/{id}/status"),
                json!({ "status": "started" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(started["status"], "started");

        let (_, listed) = send(&router, get_req("/api/v1/tasks?status=started")).await;
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["tasks"][0]["id"], id.as_str());

        // Context (markdown + json)
        let (status, md) = send(
            &router,
            get_req(&format!("/api/v1/tasks/{id}/context?format=md")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(md.as_str().unwrap().contains("Ship API reference"));

        let (status, ctx) = send(&router, get_req(&format!("/api/v1/tasks/{id}/context"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctx["task"]["id"], id.as_str());

        // Subtasks
        let (status, subtask) = send(
            &router,
            json_req(
                "POST",
                &format!("/api/v1/tasks/{id}/subtasks"),
                json!({ "title": "Draft endpoint table" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(subtask["done"], false);
        let sub_id = subtask["id"].as_i64().unwrap();
        let (status, toggled) = send(
            &router,
            empty_req("POST", &format!("/api/v1/subtasks/{sub_id}/toggle")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(toggled["done"], true);

        // Delete
        let (status, deleted) =
            send(&router, empty_req("DELETE", &format!("/api/v1/tasks/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(deleted["deleted"], id.as_str());
        let (status, missing) = send(&router, get_req(&format!("/api/v1/tasks/{id}"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["error"]["code"], "not_found");
        let (status, _) = send(&router, empty_req("DELETE", &format!("/api/v1/tasks/{id}"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn task_writes_validate_content_type_and_fields() {
        let (_, router) = test_router();

        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/tasks")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"title":"x"}"#))
            .unwrap();
        let (status, body) = send(&router, req).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["ok"], false);

        let (status, _) = send(&router, json_req("POST", "/api/v1/tasks", json!({}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/tasks",
                json!({ "title": "x", "priority": "P9" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/tasks/T-9999/status",
                json!({ "status": "done" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn focus_ranks_due_today_ahead_of_priority() {
        let (store, router) = test_router();
        let today = today().format("%Y-%m-%d").to_string();
        store
            .create_task(NewTask {
                title: "Urgent but undated".into(),
                priority: Some(Priority::P0),
                ..Default::default()
            })
            .unwrap();
        store
            .create_task(NewTask {
                title: "Low priority due today".into(),
                priority: Some(Priority::P3),
                due: Some(today.clone()),
                ..Default::default()
            })
            .unwrap();

        let (status, board) = send(&router, get_req("/api/v1/focus")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(board["day"], today.as_str());
        assert_eq!(board["queue"].as_array().unwrap().len(), 2);
        assert_eq!(board["queue"][0]["task"]["title"], "Low priority due today");
    }

    #[tokio::test]
    async fn search_finds_tasks_and_requires_query() {
        let (store, router) = test_router();
        let task = store
            .create_task(NewTask {
                title: "Quarterly roadmap sync".into(),
                ..Default::default()
            })
            .unwrap();

        let (status, body) = send(&router, get_req("/api/v1/search?q=roadmap&limit=5")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["query"], "roadmap");
        let hits = body["hits"].as_array().unwrap();
        assert!(hits.iter().any(|h| h["id"] == task.id.as_str()), "{body}");

        let (status, _) = send(&router, get_req("/api/v1/search")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn okr_inbox_and_report_flows() {
        let (store, router) = test_router();

        let (status, objective) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/okr",
                json!({ "quarter": "2026-Q4", "title": "Ship WorkStack" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let obj_id = objective["id"].as_str().unwrap().to_string();
        let kr = store
            .add_key_result(&obj_id, "HTTP API", "20 routes")
            .unwrap();

        let (status, kr_body) = send(
            &router,
            json_req(
                "POST",
                &format!("/api/v1/kr/{}/progress", kr.id),
                json!({ "progress": 150 }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(kr_body["progress"], 100);

        let (_, okrs) = send(&router, get_req("/api/v1/okr")).await;
        assert_eq!(okrs["objectives"].as_array().unwrap().len(), 1);

        let (status, item) = send(
            &router,
            json_req(
                "POST",
                "/api/v1/inbox",
                json!({ "title": "Reply to vendor", "summary": "Pricing question" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let inbox_id = item["id"].as_str().unwrap().to_string();

        let (status, converted) = send(
            &router,
            empty_req("POST", &format!("/api/v1/inbox/{inbox_id}/convert")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{converted}");
        assert_eq!(converted["title"], "Reply to vendor");

        let (_, second) = send(
            &router,
            json_req("POST", "/api/v1/inbox", json!({ "title": "Newsletter" })),
        )
        .await;
        let second_id = second["id"].as_str().unwrap().to_string();
        let (status, dismissed) = send(
            &router,
            empty_req("POST", &format!("/api/v1/inbox/{second_id}/dismiss")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dismissed["status"], "dismissed");

        let (_, open_inbox) = send(&router, get_req("/api/v1/inbox")).await;
        assert_eq!(open_inbox["count"], 0);
        let (_, all_inbox) = send(&router, get_req("/api/v1/inbox?all=true")).await;
        assert_eq!(all_inbox["count"], 2);

        let (status, daily) = send(&router, get_req("/api/v1/report/daily")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(daily["kind"], "daily");
        assert!(daily["markdown"].as_str().unwrap().contains("Daily Review"));

        let (status, _) = send(&router, get_req("/api/v1/report/monthly")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = send(
            &router,
            empty_req("DELETE", &format!("/api/v1/okr/{obj_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    fn mcp_req(token: Option<&str>, id: u32, method: &str, params: Value) -> Request<Body> {
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1:8795")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        req.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn http_mcp_needs_the_token_and_opt_in_for_writes() {
        let opts = ServeOptions {
            token: Some("test-secret".to_string()),
            ..ServeOptions::loopback(DEFAULT_PORT)
        };
        let (_, cfg) = HardenedServeConfig::from_options(&opts).unwrap();
        let token = Some("test-secret");
        for allow_write in [false, true] {
            let store = WorkStore::open_in_memory().unwrap();
            let mcp = http_mcp_config(allow_write, bitefoundry_mcp::DEFAULT_MAX_OUTPUT_CHARS);
            let raw = raw_http_router_with_mcp(store.clone(), AppConfig::default(), mcp);
            let router = harden_router(raw, &cfg);

            let (status, _) = send(&router, mcp_req(None, 1, "initialize", json!({}))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            let init = json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            });
            let (status, body) = send(&router, mcp_req(token, 1, "initialize", init)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body["result"]["serverInfo"]["name"],
                "bitefoundry-workstack"
            );

            let (_, list) = send(&router, mcp_req(token, 2, "tools/list", json!({}))).await;
            let tools = list["result"]["tools"].as_array().unwrap();
            let has = |name: &str| tools.iter().any(|tool| tool["name"] == name);
            assert!(has("focus") && has("plugins_list"));
            assert_eq!(has("task_create"), allow_write);

            let call = json!({ "name": "task_create", "arguments": { "title": "From MCP" } });
            let (_, created) = send(&router, mcp_req(token, 3, "tools/call", call)).await;
            assert_eq!(created["result"]["isError"], !allow_write, "{created}");
            if !allow_write {
                let reason = created["result"]["content"][0]["text"].as_str().unwrap();
                assert!(
                    reason.contains("read-only") && reason.contains("--mcp-allow-write"),
                    "{reason}"
                );
            }
            assert_eq!(
                store.list_tasks(None).unwrap().len(),
                usize::from(allow_write)
            );
            let call = json!({ "name": "focus", "arguments": {} });
            let (_, focus) = send(&router, mcp_req(token, 4, "tools/call", call)).await;
            assert_eq!(focus["result"]["isError"], false, "{focus}");
        }
    }

    #[tokio::test]
    async fn patch_with_a_stale_expected_updated_at_is_a_conflict() {
        let (store, router) = test_router();
        let task = store
            .create_task(NewTask {
                title: "Draft".into(),
                ..Default::default()
            })
            .unwrap();
        let uri = format!("/api/v1/tasks/{}", task.id);
        let mine = json!({ "title": "Mine", "expected_updated_at": task.updated_at });
        let (status, updated) = send(&router, json_req("PATCH", &uri, mine)).await;
        assert_eq!(status, StatusCode::OK, "{updated}");

        let theirs = json!({ "title": "Theirs", "expected_updated_at": task.updated_at });
        let (status, body) = send(&router, json_req("PATCH", &uri, theirs)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(store.get_task(&task.id).unwrap().unwrap().title, "Mine");

        let fresh = json!({ "title": "Theirs", "expected_updated_at": updated["updated_at"] });
        let (status, _) = send(&router, json_req("PATCH", &uri, fresh)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn hardened_router_blocks_foreign_host_and_origin() {
        let store = WorkStore::open_in_memory().unwrap();
        let opts = ServeOptions {
            allow_keyless: true,
            ..ServeOptions::loopback(DEFAULT_PORT)
        };
        let (_, cfg) = HardenedServeConfig::from_options(&opts).unwrap();
        let router = build_http_router(store, AppConfig::default(), &cfg);

        let rebinding = Request::builder()
            .uri("/api/v1/tasks")
            .header(header::HOST, "evil.example:8795")
            .body(Body::empty())
            .unwrap();
        let (status, body) = send(&router, rebinding).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "forbidden_host");

        let cross_origin = Request::builder()
            .uri("/api/v1/tasks")
            .header(header::HOST, "127.0.0.1:8795")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let (status, body) = send(&router, cross_origin).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "forbidden_origin");

        let loopback = Request::builder()
            .uri("/api/v1/tasks")
            .header(header::HOST, "127.0.0.1:8795")
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&router, loopback).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn hardened_router_requires_bearer_token_except_health() {
        let store = WorkStore::open_in_memory().unwrap();
        let opts = ServeOptions {
            token: Some("test-secret".to_string()),
            ..ServeOptions::loopback(DEFAULT_PORT)
        };
        let (_, cfg) = HardenedServeConfig::from_options(&opts).unwrap();
        let router = build_http_router(store, AppConfig::default(), &cfg);

        let (status, _) = send(&router, get_req("/api/v1/tasks")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let authed = Request::builder()
            .uri("/api/v1/tasks")
            .header(header::AUTHORIZATION, "Bearer test-secret")
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&router, authed).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(&router, get_req("/health")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn blank_title_patch_and_unknown_goal_are_client_errors() {
        let (store, router) = test_router();
        let id = store
            .create_task(NewTask {
                title: "Keep my title".into(),
                ..Default::default()
            })
            .unwrap()
            .id;

        let (status, body) = send(
            &router,
            json_req(
                "PATCH",
                &format!("/api/v1/tasks/{id}"),
                json!({ "title": "   " }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _) = send(
            &router,
            json_req(
                "PATCH",
                &format!("/api/v1/tasks/{id}"),
                json!({ "objective_ids": ["O-999"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(store.get_task(&id).unwrap().unwrap().title, "Keep my title");
    }

    #[test]
    fn write_err_maps_storage_failures_to_500() {
        let status = |err: anyhow::Error| write_err(err).into_response().status();
        let locked = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".into()),
        );
        assert_eq!(
            status(anyhow::Error::new(locked).context("failed to save task")),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            status(anyhow::Error::new(std::io::Error::other("disk full"))),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            status(anyhow::anyhow!("task T-0404 not found")),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(anyhow::anyhow!("task title must not be empty")),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn allowed_origin_passes_the_hardened_router() {
        let store = WorkStore::open_in_memory().unwrap();
        let opts = ServeOptions {
            token: Some("test-secret".to_string()),
            allowed_origins: vec!["http://localhost:5173".to_string()],
            ..ServeOptions::loopback(DEFAULT_PORT)
        };
        let (_, cfg) = HardenedServeConfig::from_options(&opts).unwrap();
        let router = build_http_router(store, AppConfig::default(), &cfg);
        let web = Request::builder()
            .uri("/api/v1/tasks")
            .header(header::HOST, "127.0.0.1:8795")
            .header(header::ORIGIN, "http://localhost:5173")
            .header(header::AUTHORIZATION, "Bearer test-secret")
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&router, web).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn resolve_day_accepts_iso_and_shorthand() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        assert_eq!(
            resolve_day("2026-12-25", today),
            NaiveDate::from_ymd_opt(2026, 12, 25)
        );
        assert_eq!(
            resolve_day("yesterday", today),
            NaiveDate::from_ymd_opt(2026, 12, 2)
        );
        assert_eq!(
            resolve_day("@tomorrow", today),
            NaiveDate::from_ymd_opt(2026, 12, 4)
        );
        assert_eq!(resolve_day("not-a-date", today), None);
        assert_eq!(current_quarter(today), "2026-Q4");
        assert_eq!(clamp_progress(-5), 0);
        assert_eq!(clamp_progress(250), 100);
    }
}
