//! Concurrent inbox pulls: run each app's `--json` command, parse its schema into
//! [`PulledInboxItem`]s, and upsert them into the workspace inbox.
//!
//! Expected failures (sign-in needed, slow network) are reported as friendly, *muted* statuses so
//! the UI can render them dimmed instead of shouting.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::ErrorKind,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use bitefoundry_runtime::{is_openable_url, sanitize_terminal_inline, sanitize_terminal_text};
use chrono::{DateTime, Local};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::{process::Command, task::JoinSet};

use super::{resolve_program, PluginManifest, PluginRegistry};
use crate::{
    models::PulledInboxItem,
    storage::{now_timestamp, WorkStore},
};

/// Pull timeout used when a manifest does not set `inbox.timeout_secs`.
pub const DEFAULT_PULL_TIMEOUT_SECS: u64 = 20;
/// In-app Reader fetch timeout per item.
pub const DEFAULT_READ_TIMEOUT_SECS: u64 = 10;
const MAX_PULL_TIMEOUT_SECS: u64 = 600;
const MAX_READ_TIMEOUT_SECS: u64 = 30;
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_SUMMARY_CHARS: usize = 280;
const MAX_ERROR_CHARS: usize = 240;
const MAX_ITEMS_PER_PULL: usize = 500;
const MAX_WRAPPER_DEPTH: usize = 4;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Object keys that wrap the item array in plugin JSON output (checked in this order).
pub const WRAPPER_KEYS: &[&str] = &[
    "items",
    "messages",
    "mails",
    "chats",
    "issues",
    "notifications",
    "tasks",
    "pages",
    "files",
    "drives",
    "data",
    "results",
    "value",
    "documents",
    "docs",
];

/// Keys that mark a bare object as a single item rather than an envelope.
const ITEM_HINT_KEYS: &[&str] = &[
    "id",
    "title",
    "subject",
    "name",
    "key",
    "identifier",
    "topic",
    "text",
];

const GENERIC_REF_KEYS: &[&str] = &[
    "id",
    "source_ref",
    "sourceRef",
    "key",
    "identifier",
    "uid",
    "uuid",
    "ref",
    "path",
    "url",
    "webUrl",
    "web_url",
    "link",
];
const GENERIC_TITLE_KEYS: &[&str] = &[
    "title",
    "subject",
    "name",
    "topic",
    "displayName",
    "display_name",
    "text",
    "summary",
    "label",
    "heading",
    "key",
    "identifier",
];
const GENERIC_SUMMARY_KEYS: &[&str] = &[
    "summary",
    "preview",
    "snippet",
    "bodyPreview",
    "body_preview",
    "description",
    "excerpt",
    "body.content",
    "body",
    "content",
    "message",
    "detail",
];
const GENERIC_URL_KEYS: &[&str] = &[
    "url",
    "webUrl",
    "web_url",
    "webLink",
    "web_link",
    "webViewLink",
    "html_url",
    "htmlUrl",
    "link",
    "permalink",
    "href",
    "uri",
];

const AUTH_MARKERS: &[&str] = &[
    "unauthorized",
    "unauthenticated",
    "not logged in",
    "not signed in",
    "login required",
    "log in",
    "sign in",
    "sign-in",
    "auth_required",
    "authentication",
    "reauthenticate",
    "re-authenticate",
    "token expired",
    "token has expired",
    "expired token",
    "session expired",
    "invalid_grant",
    "invalid token",
    "forbidden",
    "credentials",
    "로그인",
    "인증",
];

/// Outcome of pulling one plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PullReport {
    pub plugin_id: String,
    /// Items parsed from the plugin output.
    pub fetched: usize,
    /// Items that were new to the inbox.
    pub inserted: usize,
    /// Friendly, terminal-safe error message.
    pub error: Option<String>,
    /// Expected failure (sign-in needed, timeout, skipped) that should render dimmed.
    pub muted: bool,
    pub elapsed_ms: u64,
}

impl PullReport {
    fn failed(plugin_id: &str, error: String, muted: bool, elapsed_ms: u64) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            fetched: 0,
            inserted: 0,
            error: Some(error),
            muted,
            elapsed_ms,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }

    /// One-line human summary, e.g. `outlook: 4 fetched · 2 new`.
    pub fn summary_line(&self) -> String {
        match &self.error {
            Some(error) => format!("{}: {error}", self.plugin_id),
            None => format!(
                "{}: {} fetched · {} new",
                self.plugin_id, self.fetched, self.inserted
            ),
        }
    }
}

/// Error returned by [`pull_plugin`] when the command exceeds its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullTimeout {
    pub secs: u64,
}

impl fmt::Display for PullTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "timed out after {}s", self.secs)
    }
}

impl std::error::Error for PullTimeout {}

/// Runs the plugin's inbox command (killed after `timeout_secs`) and parses its stdout JSON.
pub async fn pull_plugin(
    manifest: &PluginManifest,
    timeout_secs: u64,
) -> Result<Vec<PulledInboxItem>> {
    let inbox = manifest
        .inbox
        .as_ref()
        .with_context(|| format!("plugin `{}` has no inbox command", manifest.id))?;
    let Some((program, args)) = inbox.command.split_first() else {
        bail!("plugin `{}` has an empty inbox command", manifest.id);
    };
    let name = one_line(program);
    let secs = timeout_secs.clamp(1, MAX_PULL_TIMEOUT_SECS);

    let mut command = Command::new(resolve_program(program));
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let output = match tokio::time::timeout(Duration::from_secs(secs), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => {
            bail!("`{name}` is not installed or not on PATH")
        }
        Ok(Err(err)) => return Err(err).with_context(|| format!("failed to run `{name}`")),
        Err(_elapsed) => return Err(PullTimeout { secs }.into()),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().map_or_else(
            || "a signal".to_string(),
            |code| format!("exit code {code}"),
        );
        let detail = failure_detail(&stdout, &stderr);
        if detail.is_empty() {
            bail!("`{name}` failed with {code}");
        }
        bail!("`{name}` failed with {code}: {detail}");
    }
    parse_plugin_json(&inbox.parser, &manifest.id, &stdout)
}

/// Fetches a single item's readable Markdown/text body for the in-app Reader.
///
/// Runs the plugin's `read_item` command off-screen (no interactive terminal, `NO_COLOR=1`) and
/// returns terminal-safe Markdown/text, extracting the body field when the plugin prints JSON.
pub async fn read_plugin_item(
    manifest: &PluginManifest,
    source_ref: &str,
    timeout_secs: u64,
) -> Result<String> {
    let Some((program, args)) = PluginRegistry::read_item_command(manifest, source_ref) else {
        bail!("plugin `{}` has no in-app reader command", manifest.id);
    };
    let name = one_line(&program);
    let secs = timeout_secs.clamp(1, MAX_READ_TIMEOUT_SECS);

    let mut command = Command::new(&program);
    command
        .args(&args)
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let output = match tokio::time::timeout(Duration::from_secs(secs), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => {
            bail!("`{name}` is not installed or not on PATH")
        }
        Ok(Err(err)) => return Err(err).with_context(|| format!("failed to run `{name}`")),
        Err(_elapsed) => return Err(PullTimeout { secs }.into()),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().map_or_else(
            || "a signal".to_string(),
            |code| format!("exit code {code}"),
        );
        let detail = failure_detail(&stdout, &stderr);
        if detail.is_empty() {
            bail!("`{name}` failed with {code}");
        }
        bail!("`{name}` failed with {code}: {detail}");
    }

    extract_readable_content(&stdout)
}

/// Normalizes plugin `read_item` stdout (Markdown, plain text, or JSON envelope) into clean,
/// terminal-safe text bounded to `MAX_READ_BYTES`.
pub fn extract_readable_content(raw: &str) -> Result<String> {
    let trimmed = strip_bom(raw).trim();
    if trimmed.is_empty() {
        bail!("empty response");
    }
    let body = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => {
                if let Some(err) = envelope_error(&value) {
                    bail!("{}", clip(&one_line(&err), MAX_ERROR_CHARS));
                }
                extract_json_body(&value).unwrap_or_else(|| {
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| trimmed.to_string())
                })
            }
            Err(_) => trimmed.to_string(),
        }
    } else {
        trimmed.to_string()
    };

    let clean = sanitize_terminal_text(&body);
    let clean = clean.trim();
    if clean.is_empty() {
        bail!("empty content");
    }
    if clean.len() <= MAX_READ_BYTES {
        Ok(clean.to_string())
    } else {
        let mut end = MAX_READ_BYTES;
        while end > 0 && !clean.is_char_boundary(end) {
            end -= 1;
        }
        Ok(format!("{}\n\n… (truncated)", &clean[..end]))
    }
}

fn extract_json_body(value: &Value) -> Option<String> {
    const BODY_PATHS: &[&str] = &[
        "markdown",
        "data.markdown",
        "body.content",
        "data.body.content",
        "body",
        "data.body",
        "content",
        "data.content",
        "description",
        "data.description",
        "fields.description",
        "text",
        "data.text",
        "summary",
    ];
    let raw = text(value, BODY_PATHS)?;
    let trimmed = raw.trim();
    if trimmed.starts_with('<') && trimmed.contains('>') {
        non_blank(&strip_html(trimmed))
    } else {
        Some(trimmed.to_string())
    }
}

pub struct PullOutcome {
    pub reports: Vec<PullReport>,
    pub counts: Option<HashMap<String, usize>>,
    pub counts_warning: Option<String>,
}

/// Pulls every enabled + installed plugin concurrently (or only `only_plugin`), upserts the
/// results into `store`, records per-plugin status on `registry`, and refreshes its inbox
/// counts. A count failure leaves the ordered reports available.
pub async fn pull_all_into_store(
    registry: &mut PluginRegistry,
    store: &WorkStore,
    only_plugin: Option<&str>,
) -> PullOutcome {
    let only = only_plugin
        .map(|id| id.trim().to_ascii_lowercase())
        .filter(|id| !id.is_empty());
    let mut reports = Vec::new();
    let mut targets: Vec<PluginManifest> = Vec::new();

    match only.as_deref() {
        Some(id) => match registry.get(id) {
            None => reports.push(PullReport::failed(
                id,
                format!("unknown plugin `{}`", one_line(id)),
                false,
                0,
            )),
            Some(status) if !status.enabled => reports.push(PullReport::failed(
                status.id(),
                "plugin is disabled".to_string(),
                true,
                0,
            )),
            Some(status) if !status.installed => reports.push(PullReport::failed(
                status.id(),
                format!(
                    "`{}` is not installed or not on PATH",
                    one_line(&status.manifest.bin)
                ),
                true,
                0,
            )),
            Some(status) if status.manifest.inbox.is_none() => reports.push(PullReport::failed(
                status.id(),
                "plugin has no inbox command".to_string(),
                true,
                0,
            )),
            Some(status) => targets.push(status.manifest.clone()),
        },
        None => targets.extend(
            registry
                .list()
                .iter()
                .filter(|status| status.can_pull())
                .map(|status| status.manifest.clone()),
        ),
    }

    let mut pending: HashSet<String> = HashSet::new();
    let mut set = JoinSet::new();
    for manifest in targets {
        let timeout = manifest
            .inbox
            .as_ref()
            .and_then(|inbox| inbox.timeout_secs)
            .unwrap_or(DEFAULT_PULL_TIMEOUT_SECS);
        pending.insert(manifest.id.clone());
        set.spawn(async move {
            let started = Instant::now();
            let result = pull_plugin(&manifest, timeout).await;
            (manifest, started.elapsed(), result)
        });
    }

    while let Some(joined) = set.join_next().await {
        // A panicked task stays in `pending` and is reported below.
        let Ok((manifest, elapsed, result)) = joined else {
            continue;
        };
        pending.remove(&manifest.id);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let report = match result {
            Ok(items) => match store.upsert_plugin_inbox_items(&items) {
                Ok(inserted) => PullReport {
                    plugin_id: manifest.id.clone(),
                    fetched: items.len(),
                    inserted,
                    error: None,
                    muted: false,
                    elapsed_ms,
                },
                Err(err) => PullReport::failed(
                    &manifest.id,
                    clip(
                        &one_line(&format!("could not save items: {err:#}")),
                        MAX_ERROR_CHARS,
                    ),
                    false,
                    elapsed_ms,
                ),
            },
            Err(err) => {
                let (message, muted) = friendly_error(&manifest, &err);
                PullReport::failed(&manifest.id, message, muted, elapsed_ms)
            }
        };
        record(registry, &report);
        reports.push(report);
    }

    for id in pending {
        let report = PullReport::failed(
            &id,
            "stopped unexpectedly — will retry on the next refresh".to_string(),
            true,
            0,
        );
        record(registry, &report);
        reports.push(report);
    }

    reports.sort_by_key(|report| registry_position(registry, &report.plugin_id));
    let counts = store.inbox_counts_by_plugin();
    if let Ok(counts) = &counts {
        registry.sync_counts(counts);
    }
    PullOutcome {
        reports,
        counts_warning: counts
            .as_ref()
            .err()
            .map(|e| format!("Inbox counts unavailable: {e}")),
        counts: counts.ok(),
    }
}

fn record(registry: &mut PluginRegistry, report: &PullReport) {
    if let Some(status) = registry.get_mut(&report.plugin_id) {
        status.record_pull(&now_timestamp(), report.error.clone(), report.muted);
    }
}

fn registry_position(registry: &PluginRegistry, id: &str) -> usize {
    registry
        .list()
        .iter()
        .position(|status| status.id().eq_ignore_ascii_case(id))
        .unwrap_or(usize::MAX)
}

/// Maps a pull error to a friendly message and whether it is an expected (muted) condition.
fn friendly_error(manifest: &PluginManifest, err: &anyhow::Error) -> (String, bool) {
    if let Some(timeout) = err.downcast_ref::<PullTimeout>() {
        return (
            format!(
                "timed out after {}s — will retry on the next refresh",
                timeout.secs
            ),
            true,
        );
    }
    let detail = format!("{err:#}");
    if is_auth_error(&detail) {
        return (
            format!("sign-in needed — run `{} login`", one_line(&manifest.bin)),
            true,
        );
    }
    (clip(&one_line(&detail), MAX_ERROR_CHARS), false)
}

/// `true` when a plugin error message looks like an authentication / sign-in problem.
pub fn is_auth_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    AUTH_MARKERS.iter().any(|marker| lower.contains(marker))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "401")
}

fn failure_detail(stdout: &str, stderr: &str) -> String {
    let from_json = [stdout, stderr].into_iter().find_map(|stream| {
        let value: Value = serde_json::from_str(strip_bom(stream).trim()).ok()?;
        envelope_error(&value)
    });
    let detail = from_json.unwrap_or_else(|| {
        if stderr.trim().is_empty() {
            stdout.to_string()
        } else {
            stderr.to_string()
        }
    });
    clip(&one_line(&detail), MAX_ERROR_CHARS)
}

// -------------------------------------------------------------------------------------------
// JSON parsing
// -------------------------------------------------------------------------------------------

/// Parses plugin JSON output with the named schema `parser` (`outlook`, `teams`, `linear`,
/// `atlassian`, `obsidian`, `notion`, `gdocs`, `onenote`, `sharepoint`, or `generic_json`; unknown
/// names fall back to `generic_json`).
///
/// Accepts a top-level array, an object wrapping the array under one of [`WRAPPER_KEYS`] (nested
/// wrappers such as `{"data": {"results": [...]}}` included), or a single item object. Error
/// envelopes (`{"ok": false, "error": ...}`) become errors. Read / done / archived items are
/// skipped, items are de-duplicated by `source_ref`, and all text is made terminal-safe.
pub fn parse_plugin_json(
    parser: &str,
    plugin_id: &str,
    raw_json: &str,
) -> Result<Vec<PulledInboxItem>> {
    let plugin_id = plugin_id.trim();
    let raw = strip_bom(raw_json).trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw)
        .with_context(|| format!("`{}` did not print valid JSON", one_line(plugin_id)))?;
    if let Some(message) = envelope_error(&value) {
        let message = clip(&one_line(&message), MAX_ERROR_CHARS);
        bail!("{message}");
    }

    let parse_row: fn(&Value) -> Option<Entry> = match parser.trim().to_ascii_lowercase().as_str() {
        "outlook" | "mail" => outlook_row,
        "teams" => teams_row,
        "linear" => linear_row,
        "atlassian" | "jira" | "confluence" => atlassian_row,
        "obsidian" => obsidian_row,
        "notion" => notion_row,
        "gdocs" | "google" | "google_docs" | "gdrive" => gdocs_row,
        "onenote" => onenote_row,
        "sharepoint" => sharepoint_row,
        _ => generic_row,
    };

    let mut seen = HashSet::new();
    Ok(extract_rows(&value, 0)
        .into_iter()
        .filter_map(parse_row)
        .filter_map(|entry| entry.finish(plugin_id))
        .filter(|item| seen.insert(item.source_ref.clone()))
        .take(MAX_ITEMS_PER_PULL)
        .collect())
}

fn strip_bom(raw: &str) -> &str {
    raw.trim_start_matches('\u{feff}')
}

/// Error message of an `{"ok": false, ...}` / `{"error": ...}` envelope without item rows.
fn envelope_error(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    let explicit_failure = ["ok", "success"]
        .iter()
        .any(|key| obj.get(*key).and_then(Value::as_bool) == Some(false));
    let error = ["error", "errors"]
        .iter()
        .filter_map(|key| obj.get(*key))
        .find_map(error_text);
    let has_rows = WRAPPER_KEYS.iter().any(|key| {
        obj.get(*key)
            .is_some_and(|inner| inner.is_array() || inner.is_object())
    });
    if explicit_failure {
        Some(
            error
                .or_else(|| text(value, &["message", "detail"]))
                .unwrap_or_else(|| "plugin reported a failure".to_string()),
        )
    } else if has_rows {
        None
    } else {
        error
    }
}

fn error_text(value: &Value) -> Option<String> {
    match value {
        Value::String(message) => non_blank(message),
        Value::Object(_) => text(
            value,
            &[
                "message",
                "detail",
                "error_description",
                "description",
                "code",
                "type",
            ],
        ),
        Value::Array(errors) => errors.iter().find_map(error_text),
        Value::Bool(true) => Some("plugin reported an error".to_string()),
        _ => None,
    }
}

fn extract_rows(value: &Value, depth: usize) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().filter(|item| !item.is_null()).collect(),
        Value::Object(map) => {
            if depth < MAX_WRAPPER_DEPTH {
                let wrapped = WRAPPER_KEYS
                    .iter()
                    .filter_map(|key| map.get(*key))
                    .filter(|inner| inner.is_array() || inner.is_object())
                    .map(|inner| extract_rows(inner, depth + 1))
                    .find(|rows| !rows.is_empty());
                if let Some(rows) = wrapped {
                    return rows;
                }
                if WRAPPER_KEYS
                    .iter()
                    .any(|key| map.get(*key).is_some_and(Value::is_array))
                {
                    return Vec::new();
                }
            }
            if looks_like_item(map) {
                vec![value]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn looks_like_item(map: &Map<String, Value>) -> bool {
    ITEM_HINT_KEYS.iter().any(|key| map.contains_key(*key))
}

/// Raw fields of one item before sanitizing.
#[derive(Debug, Default)]
struct Entry {
    source_ref: String,
    title: String,
    summary: String,
    url: Option<String>,
    activity: Option<String>,
}

impl Entry {
    /// Best-effort extraction from common field names (also handles bare string rows).
    fn generic(row: &Value) -> Self {
        if let Some(raw) = row.as_str() {
            return Self {
                source_ref: raw.to_string(),
                title: raw.to_string(),
                ..Self::default()
            };
        }
        Self {
            source_ref: text(row, GENERIC_REF_KEYS).unwrap_or_default(),
            title: text(row, GENERIC_TITLE_KEYS).unwrap_or_default(),
            summary: text(row, GENERIC_SUMMARY_KEYS)
                .map(|summary| strip_html(&summary))
                .unwrap_or_default(),
            url: link(row, GENERIC_URL_KEYS),
            activity: None,
        }
    }

    /// Sanitizes, clips, and fills fallbacks (ref ← url ← title, title ← ref).
    fn finish(self, plugin_id: &str) -> Option<PulledInboxItem> {
        let source_url = self
            .url
            .map(|url| url.trim().to_string())
            .filter(|url| is_openable_url(url));
        let mut title = clip(&one_line(&self.title), MAX_TITLE_CHARS);
        let mut source_ref = one_line(&self.source_ref);
        if source_ref.is_empty() {
            source_ref = source_url.clone().unwrap_or_else(|| title.clone());
        }
        if source_ref.is_empty() {
            return None;
        }
        if title.is_empty() {
            title = clip(&source_ref, MAX_TITLE_CHARS);
        }
        let summary = clip(&one_line(&self.summary), MAX_SUMMARY_CHARS);
        let activity = self
            .activity
            .map(|raw| clip(&one_line(&raw), MAX_TITLE_CHARS))
            .filter(|raw| !raw.is_empty());
        Some(PulledInboxItem {
            plugin_id: plugin_id.to_string(),
            source_ref,
            source_url,
            summary: if summary == title {
                String::new()
            } else {
                summary
            },
            title,
            activity,
        })
    }
}

fn generic_row(row: &Value) -> Option<Entry> {
    let finished = flag(
        row,
        &[
            "isRead",
            "is_read",
            "read",
            "done",
            "completed",
            "archived",
            "dismissed",
        ],
    );
    if finished == Some(true) {
        return None;
    }
    Some(Entry::generic(row))
}

/// Outlook mail: Graph-style `subject` / `from.emailAddress` / `bodyPreview` / `webLink`.
fn outlook_row(row: &Value) -> Option<Entry> {
    if flag(row, &["isRead", "is_read", "read", "seen"]) == Some(true)
        || flag(row, &["unread", "isUnread", "is_unread"]) == Some(false)
    {
        return None;
    }
    let mut entry = Entry::generic(row);
    if let Some(id) = text(
        row,
        &[
            "id",
            "messageId",
            "message_id",
            "internetMessageId",
            "internet_message_id",
        ],
    ) {
        entry.source_ref = id;
    }
    if entry.title.is_empty() {
        entry.title = "(no subject)".to_string();
    }
    let from = text(
        row,
        &[
            "from.emailAddress.name",
            "from.emailAddress.address",
            "from.name",
            "from.address",
            "from_name",
            "fromName",
            "sender.emailAddress.name",
            "sender.name",
            "from",
            "sender",
        ],
    );
    let received = text(
        row,
        &[
            "receivedDateTime",
            "received_at",
            "receivedAt",
            "received",
            "date",
            "sentDateTime",
        ],
    );
    let preview = text(
        row,
        &[
            "bodyPreview",
            "body_preview",
            "preview",
            "snippet",
            "body.content",
            "body",
        ],
    )
    .map(|preview| strip_html(&preview));
    entry.summary = join_parts([from, received.as_deref().map(short_time), preview]);
    entry.url = link(
        row,
        &["webLink", "web_link", "webUrl", "web_url", "url", "link"],
    )
    .or(entry.url);
    Some(entry)
}

/// Teams chats: sibling `teams chats --json` rows (`conv_key`, `last_msg_*`) or Graph-style
/// `topic`, `unreadCount`, `lastMessage{from, body|preview, createdDateTime}`.
fn teams_row(row: &Value) -> Option<Entry> {
    let unread = int(
        row,
        &[
            "unreadCount",
            "unread_count",
            "unreadMessageCount",
            "unread_messages",
        ],
    );
    if unread == Some(0)
        || (unread.is_none() && flag(row, &["unread", "isUnread", "is_unread"]) == Some(false))
        || flag(row, &["isRead", "is_read"]) == Some(true)
    {
        return None;
    }
    let mut entry = Entry::generic(row);
    // `conv_key` (`chat:<id>` / `chan:<team>:<channel>`) is what `teams read` resolves first.
    if let Some(id) = text(
        row,
        &[
            "conv_key",
            "target.chat_id",
            "id",
            "chatId",
            "chat_id",
            "threadId",
            "thread_id",
        ],
    ) {
        entry.source_ref = id;
    }
    let sender = text(
        row,
        &[
            "last_msg_author",
            "lastMessage.from.user.displayName",
            "lastMessage.from.displayName",
            "lastMessage.from.name",
            "lastMessage.from",
            "lastMessage.sender",
            "lastMessagePreview.from.user.displayName",
            "last_message.from",
            "last_message.sender",
            "from.user.displayName",
            "from.displayName",
            "from",
            "sender",
            "last_sender",
        ],
    );
    let preview = text(
        row,
        &[
            "last_msg_preview",
            "lastMessage.preview",
            "lastMessage.body.content",
            "lastMessage.content",
            "lastMessage.text",
            "lastMessagePreview.body.content",
            "last_message.preview",
            "last_message.text",
            "last_message.content",
            "preview",
            "snippet",
            "body.content",
            "text",
        ],
    )
    .map(|preview| strip_html(&preview));
    let when = text(
        row,
        &[
            "last_updated_at",
            "lastMessage.createdDateTime",
            "lastMessagePreview.createdDateTime",
            "last_message.created_at",
            "lastMessageAt",
            "last_message_at",
            "lastUpdatedDateTime",
            "updated_at",
            "createdDateTime",
        ],
    );
    if let Some(topic) = text(
        row,
        &[
            "topic",
            "title",
            "displayName",
            "display_name",
            "chatName",
            "chat_name",
        ],
    ) {
        entry.title = topic;
    } else if let Some(sender) = &sender {
        entry.title = format!("Chat with {sender}");
    }
    entry.summary = join_parts([
        sender,
        unread
            .filter(|count| *count > 1)
            .map(|count| format!("{count} unread")),
        when.as_deref().map(short_time),
        preview,
    ]);
    entry.url = link(row, &["webUrl", "web_url", "url", "link", "deepLink"]).or(entry.url);
    entry.activity = text(row, &["last_msg_id", "lastMessage.id", "last_message.id"]).or(when);
    Some(entry)
}

/// Linear inbox notifications (sibling `notification_type`, `issue_*`, `subject_*` rows or
/// GraphQL-style `type`, `readAt`, `actor`, `issue{identifier,title,url,state}`) or plain issues.
fn linear_row(row: &Value) -> Option<Entry> {
    if present(row, &["readAt", "read_at", "archivedAt", "archived_at"])
        || flag(row, &["read", "isRead", "is_read"]) == Some(true)
    {
        return None;
    }
    let mut entry = Entry::generic(row);
    let identifier = text(
        row,
        &[
            "issue.identifier",
            "issue_identifier",
            "issueIdentifier",
            "identifier",
        ],
    );
    let issue_title = text(
        row,
        &[
            "issue.title",
            "issue_title",
            "issueTitle",
            "title",
            "subject_title",
            "project_name",
        ],
    );
    if let Some(reference) = identifier.clone().or_else(|| text(row, &["id"])) {
        entry.source_ref = reference;
    }
    entry.title = match (identifier, issue_title) {
        (Some(id), Some(title)) if !title.starts_with(id.as_str()) => format!("{id} {title}"),
        (_, Some(title)) => title,
        (Some(id), None) => id,
        (None, None) => std::mem::take(&mut entry.title),
    };
    let kind = text(row, &["notification_type", "type", "kind", "reason"])
        .map(|kind| humanize_event(&kind));
    let actor = text(
        row,
        &[
            "actor.displayName",
            "actor.name",
            "actor",
            "actor_name",
            "user.name",
        ],
    );
    let state = text(
        row,
        &["issue.state.name", "issue_state", "state.name", "state"],
    );
    let when = text(row, &["createdAt", "created_at", "updatedAt", "updated_at"]);
    entry.summary = join_parts([kind, actor, state, when.as_deref().map(short_time)]);
    entry.url = link(
        row,
        &["subject_url", "issue.url", "issue_url", "issueUrl", "url"],
    )
    .or(entry.url);
    entry.activity = text(row, &["id"]).or(when);
    Some(entry)
}

/// Atlassian / Jira issues: `key`, `fields{summary,status,priority,duedate,updated}`, `self`.
fn atlassian_row(row: &Value) -> Option<Entry> {
    let category = text(
        row,
        &[
            "fields.status.statusCategory.key",
            "status.statusCategory.key",
            "status.category",
            "statusCategory",
            "status_category",
        ],
    );
    if category.is_some_and(|category| category.eq_ignore_ascii_case("done")) {
        return None;
    }
    let mut entry = Entry::generic(row);
    let key = text(row, &["key", "issueKey", "issue_key"]);
    let summary = text(row, &["fields.summary", "summary", "title", "name"]);
    if let Some(key) = &key {
        entry.source_ref = key.clone();
    }
    let browse_url = key.as_deref().and_then(|key| jira_browse_url(row, key));
    entry.title = match (key, summary) {
        (Some(key), Some(summary)) if !summary.starts_with(key.as_str()) => {
            format!("{key} {summary}")
        }
        (_, Some(summary)) => summary,
        (Some(key), None) => key,
        (None, None) => std::mem::take(&mut entry.title),
    };
    let status = text(row, &["fields.status.name", "status.name", "status"]);
    let priority = text(row, &["fields.priority.name", "priority.name", "priority"]);
    let due = text(row, &["fields.duedate", "duedate", "due", "due_date"])
        .map(|due| format!("due {due}"));
    let updated = text(row, &["fields.updated", "updated", "updated_at"]);
    entry.summary = join_parts([status, priority, due, updated.as_deref().map(short_time)]);
    entry.url = link(
        row,
        &[
            "url",
            "browseUrl",
            "browse_url",
            "webUrl",
            "web_url",
            "link",
        ],
    )
    .or(browse_url)
    .or(entry.url);
    Some(entry)
}

/// `https://site/rest/api/2/issue/10001` + `KEY-1` → `https://site/browse/KEY-1`.
fn jira_browse_url(row: &Value, key: &str) -> Option<String> {
    let api = text(row, &["self"])?;
    let base = &api[..api.find("/rest/api/")?];
    is_openable_url(base).then(|| format!("{base}/browse/{key}"))
}

/// Obsidian checklist tasks: `text` (`- [ ] ...`), `path`, `line`, `checked`, `due`, `tags`.
fn obsidian_row(row: &Value) -> Option<Entry> {
    let raw = text(row, &["text", "task", "title", "content", "description"])
        .or_else(|| row.as_str().and_then(non_blank))?;
    let (checkbox, body) = checkbox_state(&raw);
    let checked = flag(row, &["checked", "completed", "done", "isDone", "is_done"]).or(checkbox);
    let closed_status = text(row, &["status"]).is_some_and(|status| {
        matches!(
            status.to_ascii_lowercase().as_str(),
            "x" | "done" | "completed" | "cancelled" | "canceled" | "-"
        )
    });
    if checked == Some(true) || closed_status || body.is_empty() {
        return None;
    }
    let path = text(
        row,
        &[
            "path",
            "file",
            "note",
            "note_path",
            "notePath",
            "file.path",
            "source",
        ],
    );
    let line = int(
        row,
        &[
            "line_no",
            "line",
            "line_number",
            "lineNumber",
            "position.start.line",
        ],
    );
    let source_ref =
        text(row, &["id", "uid", "block_id", "blockId"]).unwrap_or_else(|| match &path {
            Some(path) => format!("{path}::{body}"),
            None => body.to_string(),
        });
    let location = path.map(|path| match line {
        Some(line) => format!("{path}:{line}"),
        None => path,
    });
    let due =
        text(row, &["due", "due_date", "dueDate", "scheduled"]).map(|due| format!("due {due}"));
    Some(Entry {
        source_ref,
        title: body.to_string(),
        summary: join_parts([location, due, tags_text(row)]),
        url: link(row, &["url", "uri", "link"]),
        activity: None,
    })
}

/// Notion pages: rich-text `properties.<title>.title[].plain_text`, `last_edited_time`, `url`.
fn notion_row(row: &Value) -> Option<Entry> {
    if flag(row, &["archived", "in_trash", "is_archived", "trashed"]) == Some(true) {
        return None;
    }
    let mut entry = Entry::generic(row);
    if let Some(title) = notion_title(row) {
        entry.title = title;
    }
    let parent = text(
        row,
        &["parent.title", "parent_title", "database", "workspace"],
    );
    let editor = text(
        row,
        &["last_edited_by.name", "last_edited_by", "editor", "author"],
    );
    let edited = text(
        row,
        &[
            "last_edited_time",
            "lastEditedTime",
            "edited_time",
            "updated_at",
        ],
    )
    .map(|when| format!("edited {}", short_time(&when)));
    entry.summary = join_parts([parent, editor, edited]);
    entry.url = link(row, &["url", "public_url", "webUrl", "link"]).or(entry.url);
    Some(entry)
}

fn notion_title(row: &Value) -> Option<String> {
    if let Some(title) = text(row, &["title", "name"]) {
        return Some(title);
    }
    let rich_text = |value: &Value| -> Option<String> {
        let joined: String = value
            .as_array()?
            .iter()
            .filter_map(|part| {
                lookup(part, "plain_text")
                    .or_else(|| lookup(part, "text.content"))
                    .and_then(Value::as_str)
            })
            .collect();
        non_blank(&joined)
    };
    if let Some(title) = row.get("title").and_then(rich_text) {
        return Some(title);
    }
    row.get("properties")?
        .as_object()?
        .values()
        .find_map(|property| {
            if property.get("type").and_then(Value::as_str) == Some("title") {
                property.get("title").and_then(rich_text)
            } else {
                None
            }
        })
}

/// Google Docs / Drive files: sibling `gdocs list --json` rows (`doc_id`, `owners: [String]`) or
/// Drive-style `name`, `mimeType`, `webViewLink`, `modifiedTime`.
fn gdocs_row(row: &Value) -> Option<Entry> {
    if flag(row, &["trashed", "explicitlyTrashed"]) == Some(true) {
        return None;
    }
    let mut entry = Entry::generic(row);
    if let Some(id) = text(row, &["doc_id", "id"]) {
        entry.source_ref = id;
    }
    if let Some(name) = text(row, &["name", "title"]) {
        entry.title = name;
    }
    let kind = text(row, &["mimeType", "mime_type"]).and_then(|mime| gdocs_kind(&mime));
    let who = text(
        row,
        &[
            "lastModifyingUser.displayName",
            "last_modifying_user",
            "modified_by",
            "owners.0.displayName",
            "owners.0",
            "owner",
        ],
    );
    let edited = text(
        row,
        &[
            "modifiedTime",
            "modified_time",
            "modified",
            "updatedTime",
            "updated_at",
        ],
    )
    .map(|when| format!("edited {}", short_time(&when)));
    entry.summary = join_parts([kind, who, edited]);
    entry.url = link(
        row,
        &[
            "webViewLink",
            "web_view_link",
            "alternateLink",
            "url",
            "link",
            "webUrl",
        ],
    )
    .or(entry.url);
    Some(entry)
}

fn gdocs_kind(mime: &str) -> Option<String> {
    let kind = match mime.rsplit('.').next()? {
        "document" => "Doc",
        "spreadsheet" => "Sheet",
        "presentation" => "Slides",
        "form" => "Form",
        "folder" => "Folder",
        _ => return None,
    };
    Some(kind.to_string())
}

/// OneNote pages: sibling `onenote pages --json` rows (`page_key`, `notebook_name`,
/// `section_name`, `preview_text`) or Graph-style `title`, `parentNotebook` / `parentSection`,
/// `links.oneNoteWebUrl.href`.
fn onenote_row(row: &Value) -> Option<Entry> {
    let mut entry = Entry::generic(row);
    // `page_key` (`<scope>|<id>`) keeps group / site pages resolvable by `onenote read`.
    if let Some(key) = text(row, &["page_key", "id"]) {
        entry.source_ref = key;
    }
    let notebook = text(
        row,
        &[
            "parentNotebook.displayName",
            "parent_notebook",
            "notebook",
            "notebook_name",
        ],
    );
    let section = text(
        row,
        &[
            "parentSection.displayName",
            "parent_section",
            "section",
            "section_name",
        ],
    );
    let location = match (notebook, section) {
        (Some(notebook), Some(section)) => Some(format!("{notebook} › {section}")),
        (notebook, section) => notebook.or(section),
    };
    let edited = text(
        row,
        &[
            "lastModifiedDateTime",
            "last_modified_at",
            "last_modified",
            "lastModified",
            "modified",
            "updated_at",
        ],
    )
    .map(|when| format!("edited {}", short_time(&when)));
    let preview = text(row, &["preview_text"]);
    entry.summary = join_parts([location, edited, preview]);
    entry.url = link(
        row,
        &[
            "links.oneNoteWebUrl.href",
            "webUrl",
            "web_url",
            "url",
            "link",
        ],
    )
    .or(entry.url);
    Some(entry)
}

/// SharePoint drives / drive items: `name`, `driveType`, `owner`, `webUrl`, `description`.
fn sharepoint_row(row: &Value) -> Option<Entry> {
    if present(row, &["deleted"]) {
        return None;
    }
    let mut entry = Entry::generic(row);
    if let Some(name) = text(row, &["name", "displayName", "title"]) {
        entry.title = name;
    }
    let kind = text(row, &["driveType", "drive_type"]).map(|kind| humanize_event(&kind));
    let site = text(row, &["site", "site_name", "siteName"]);
    let owner = text(
        row,
        &[
            "owner.user.displayName",
            "owner.group.displayName",
            "owner.displayName",
            "owner_name",
            "owner",
            "lastModifiedBy.user.displayName",
        ],
    );
    let edited = text(
        row,
        &[
            "lastModifiedDateTime",
            "last_modified",
            "modified",
            "updated_at",
        ],
    )
    .map(|when| format!("edited {}", short_time(&when)));
    let description = text(row, &["description"]);
    entry.summary = join_parts([kind, site, owner, edited, description]);
    entry.url = link(row, &["webUrl", "web_url", "url", "link"]).or(entry.url);
    Some(entry)
}

// -------------------------------------------------------------------------------------------
// Value helpers
// -------------------------------------------------------------------------------------------

/// Dotted-path lookup (`from.emailAddress.name`, `owners.0.displayName`).
fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(value, |current, segment| match current {
            Value::Object(map) => map.get(segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        })
}

/// First non-blank string (or number) at any of `paths`.
fn text(value: &Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|path| match lookup(value, path)? {
        Value::String(raw) => non_blank(raw),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

/// First boolean-ish value at any of `paths`.
fn flag(value: &Value, paths: &[&str]) -> Option<bool> {
    paths.iter().find_map(|path| match lookup(value, path)? {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

fn int(value: &Value, paths: &[&str]) -> Option<i64> {
    paths.iter().find_map(|path| match lookup(value, path)? {
        Value::Number(number) => number.as_i64(),
        Value::String(raw) => raw.trim().parse().ok(),
        _ => None,
    })
}

/// `true` when any of `paths` holds a non-null, non-empty, non-`false` value.
fn present(value: &Value, paths: &[&str]) -> bool {
    paths.iter().any(|path| match lookup(value, path) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(raw)) => !raw.trim().is_empty(),
        Some(_) => true,
    })
}

/// First openable (`http`, `https`, `mailto`) URL at any of `paths`.
fn link(value: &Value, paths: &[&str]) -> Option<String> {
    paths
        .iter()
        .filter_map(|&path| text(value, &[path]))
        .find(|url| is_openable_url(url))
}

fn tags_text(row: &Value) -> Option<String> {
    let tags: Vec<String> = row
        .get("tags")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(|tag| {
            if tag.starts_with('#') {
                tag.to_string()
            } else {
                format!("#{tag}")
            }
        })
        .collect();
    (!tags.is_empty()).then(|| tags.join(" "))
}

fn non_blank(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn join_parts(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts
        .into_iter()
        .flatten()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Single terminal-safe line: whitespace collapsed, control characters removed.
fn one_line(raw: &str) -> String {
    let words: Vec<String> = raw
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect();
    sanitize_terminal_inline(&words.join(" ")).into_owned()
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    out
}

/// Compact local time (`12-03 09:15`) for RFC 3339 or epoch timestamps; other text is kept.
fn short_time(raw: &str) -> String {
    let raw = raw.trim();
    if let Ok(ts) = DateTime::parse_from_rfc3339(raw) {
        return ts.with_timezone(&Local).format("%m-%d %H:%M").to_string();
    }
    if let Ok(number) = raw.parse::<i64>() {
        // Epoch seconds (>= 2001-09-09) or milliseconds; smaller numbers are not timestamps.
        let secs = if number >= 100_000_000_000 {
            number / 1000
        } else {
            number
        };
        if secs >= 1_000_000_000 {
            if let Some(ts) = DateTime::from_timestamp(secs, 0) {
                return ts.with_timezone(&Local).format("%m-%d %H:%M").to_string();
            }
        }
    }
    raw.chars()
        .take(16)
        .map(|c| if c == 'T' { ' ' } else { c })
        .collect()
}

/// `issueAssignedToYou` → `Assigned to you`, `documentLibrary` → `Document library`.
fn humanize_event(raw: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for c in raw.trim().chars() {
        if matches!(c, '_' | '-' | '.') || c.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else if c.is_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
            current.extend(c.to_lowercase());
        } else {
            current.extend(c.to_lowercase());
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    if words.len() > 1 && words[0] == "issue" {
        words.remove(0);
    }
    let sentence = words.join(" ");
    let mut chars = sentence.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Splits a Markdown checkbox (`- [ ] `, `* [x] `) from task text. Returns `Some(true)` for
/// `[x]` / `[X]` / `[-]` (done or cancelled), `Some(false)` for other single-character marks.
fn checkbox_state(raw: &str) -> (Option<bool>, &str) {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix(|c: char| matches!(c, '-' | '*' | '+'))
        .map_or(trimmed, str::trim_start);
    if let Some(inner) = rest.strip_prefix('[') {
        if let Some(close) = inner.find(']') {
            let mark = &inner[..close];
            if mark.chars().count() <= 1 {
                let done = matches!(mark, "x" | "X" | "-");
                return (Some(done), inner[close + 1..].trim());
            }
        }
    }
    (None, trimmed)
}

/// Removes HTML tags and decodes the common entities (Teams / Outlook bodies).
fn strip_html(raw: &str) -> String {
    let mut out = if raw.contains('<') && raw.contains('>') {
        let mut out = String::with_capacity(raw.len());
        let mut in_tag = false;
        for c in raw.chars() {
            match c {
                '<' => in_tag = true,
                '>' if in_tag => {
                    in_tag = false;
                    out.push(' ');
                }
                _ if !in_tag => out.push(c),
                _ => {}
            }
        }
        out
    } else {
        raw.to_string()
    };
    if out.contains('&') {
        out = out
            .replace("&nbsp;", " ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{
        config::AppConfig,
        plugins::{PluginInboxConfig, PluginTuiConfig, GENERIC_PARSER},
    };

    fn parse(parser: &str, raw: &str) -> Vec<PulledInboxItem> {
        parse_plugin_json(parser, parser, raw).unwrap()
    }

    #[test]
    fn outlook_parses_graph_messages_and_drops_read_and_unsafe_links() {
        let raw = r#"{"messages": [
            {"id": "AAMk1", "subject": "Q4 roadmap review",
             "from": {"emailAddress": {"name": "Kim Jihyun", "address": "jihyun@example.com"}},
             "receivedDateTime": "2026-12-02T08:30:00Z",
             "bodyPreview": "Can we meet Thursday?\r\nThanks", "isRead": false,
             "webLink": "https://outlook.office.com/mail/id/AAMk1"},
            {"id": "AAMk2", "subject": "Already read", "isRead": true},
            {"id": "AAMk3", "subject": "Phish \u001b[31mred", "from": "x@example.com",
             "webLink": "javascript:alert(1)"},
            {"id": "AAMk1", "subject": "Duplicate"}
        ]}"#;
        let items = parse("outlook", raw);
        assert_eq!(items.len(), 2, "{items:?}");

        let first = &items[0];
        assert_eq!(first.plugin_id, "outlook");
        assert_eq!(first.source_ref, "AAMk1");
        assert_eq!(first.title, "Q4 roadmap review");
        assert!(first.summary.contains("Kim Jihyun"), "{}", first.summary);
        assert!(first.summary.contains("Can we meet Thursday? Thanks"));
        assert_eq!(
            first.source_url.as_deref(),
            Some("https://outlook.office.com/mail/id/AAMk1")
        );

        let phish = &items[1];
        assert_eq!(phish.source_ref, "AAMk3");
        assert!(!phish.title.contains('\u{1b}'));
        assert!(phish.source_url.is_none());
        assert!(phish.summary.contains("x@example.com"));
    }

    #[test]
    fn teams_keeps_unread_chats_only() {
        let raw = r#"{"chats": [
            {"id": "19:abc@thread.v2", "topic": "Release sync", "unreadCount": 3,
             "lastMessage": {"from": {"user": {"displayName": "Alex"}},
                             "body": {"content": "<p>Beta notice &amp; timeline</p>"},
                             "createdDateTime": "2026-12-02T09:00:00Z"},
             "webUrl": "https://teams.microsoft.com/l/chat/19:abc"},
            {"id": "19:def", "topic": "Quiet chat", "unreadCount": 0},
            {"id": "19:ghi", "unread": true, "lastMessage": {"from": "Mina", "preview": "ping"}},
            {"id": "19:jkl", "topic": "Muted", "unread": false}
        ]}"#;
        let items = parse("teams", raw);
        assert_eq!(items.len(), 2, "{items:?}");

        assert_eq!(items[0].source_ref, "19:abc@thread.v2");
        assert_eq!(items[0].title, "Release sync");
        for needle in ["Alex", "3 unread", "Beta notice & timeline"] {
            assert!(items[0].summary.contains(needle), "{}", items[0].summary);
        }
        assert!(items[0].source_url.is_some());

        assert_eq!(items[1].title, "Chat with Mina");
        assert!(items[1].summary.ends_with("ping"), "{}", items[1].summary);
    }

    #[test]
    fn linear_notifications_skip_read_and_prefix_identifier() {
        let raw = r#"{"notifications": [
            {"id": "n1", "type": "issueAssignedToYou", "readAt": null,
             "createdAt": "2026-12-02T10:00:00Z", "actor": {"name": "Mina"},
             "issue": {"identifier": "LIN-142", "title": "Fix flicker",
                       "url": "https://linear.app/acme/issue/LIN-142",
                       "state": {"name": "In Progress"}}},
            {"id": "n2", "type": "issueNewComment", "readAt": "2026-12-01T10:00:00Z",
             "issue": {"identifier": "LIN-100", "title": "Old"}},
            {"id": "n3", "type": "issue_mention", "issue_identifier": "LIN-150",
             "issue_title": "LIN-150 spec review", "issue_url": "https://linear.app/acme/issue/LIN-150"}
        ]}"#;
        let items = parse("linear", raw);
        assert_eq!(items.len(), 2, "{items:?}");

        assert_eq!(items[0].source_ref, "LIN-142");
        assert_eq!(items[0].title, "LIN-142 Fix flicker");
        for needle in ["Assigned to you", "Mina", "In Progress"] {
            assert!(items[0].summary.contains(needle), "{}", items[0].summary);
        }
        assert_eq!(
            items[0].source_url.as_deref(),
            Some("https://linear.app/acme/issue/LIN-142")
        );

        assert_eq!(items[1].source_ref, "LIN-150");
        assert_eq!(items[1].title, "LIN-150 spec review");
        assert!(
            items[1].summary.starts_with("Mention"),
            "{}",
            items[1].summary
        );
    }

    #[test]
    fn obsidian_tasks_skip_checked_and_build_stable_refs() {
        let raw = r##"{"tasks": [
            {"path": "Projects/WorkStack.md", "line": 12,
             "text": "- [ ] Draft weekly template", "checked": false, "tags": ["#weekly", "review"]},
            {"path": "Daily/2026-12-02.md", "line": 3, "text": "- [x] Done thing", "checked": true},
            {"path": "Daily/2026-12-02.md", "line": 4, "text": "- [x] Checked via marker"},
            {"path": "Inbox.md", "text": "Call Jihyun", "due": "2026-12-04",
             "url": "obsidian://open?file=Inbox"}
        ]}"##;
        let items = parse("obsidian", raw);
        assert_eq!(items.len(), 2, "{items:?}");

        assert_eq!(items[0].title, "Draft weekly template");
        assert_eq!(
            items[0].source_ref,
            "Projects/WorkStack.md::Draft weekly template"
        );
        assert!(items[0].summary.contains("Projects/WorkStack.md:12"));
        assert!(
            items[0].summary.contains("#weekly #review"),
            "{}",
            items[0].summary
        );

        assert_eq!(items[1].title, "Call Jihyun");
        assert!(items[1].summary.contains("due 2026-12-04"));
        assert!(items[1].source_url.is_none(), "non-web schemes are dropped");
    }

    #[test]
    fn generic_json_handles_arrays_and_nested_wrappers() {
        let raw = r#"[
            {"id": 7, "title": "Numeric id", "url": "https://example.com/7"},
            {"name": "No id", "description": "desc"},
            "plain string",
            {"id": 7, "title": "dup"},
            {"foo": "bar"},
            null
        ]"#;
        let items = parse(GENERIC_PARSER, raw);
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].source_ref, "7");
        assert_eq!(items[0].title, "Numeric id");
        assert_eq!(items[1].source_ref, "No id");
        assert_eq!(items[1].summary, "desc");
        assert_eq!(items[2].title, "plain string");

        let nested = parse(
            "custom-parser-name",
            r#"{"data": {"results": [{"key": "DOC-1", "title": "Spec"}]}}"#,
        );
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].source_ref, "DOC-1");
        assert_eq!(nested[0].plugin_id, "custom-parser-name");

        let single = parse(
            GENERIC_PARSER,
            r#"{"id": "solo", "title": "Single object"}"#,
        );
        assert_eq!(single.len(), 1);

        for key in WRAPPER_KEYS {
            let raw = format!(r#"{{"{key}": [{{"id": "x", "title": "T"}}]}}"#);
            assert_eq!(parse(GENERIC_PARSER, &raw).len(), 1, "wrapper `{key}`");
        }
    }

    #[test]
    fn other_app_schemas_parse() {
        let jira = parse(
            "atlassian",
            r#"{"issues": [
                {"key": "OPS-7", "self": "https://acme.atlassian.net/rest/api/2/issue/10007",
                 "fields": {"summary": "Rotate staging keys", "duedate": "2026-12-05",
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "priority": {"name": "High"}}},
                {"key": "OPS-1", "fields": {"summary": "Closed",
                 "status": {"name": "Done", "statusCategory": {"key": "done"}}}}
            ]}"#,
        );
        assert_eq!(jira.len(), 1);
        assert_eq!(jira[0].title, "OPS-7 Rotate staging keys");
        assert_eq!(
            jira[0].source_url.as_deref(),
            Some("https://acme.atlassian.net/browse/OPS-7")
        );
        assert!(jira[0].summary.contains("High") && jira[0].summary.contains("due 2026-12-05"));

        let notion = parse(
            "notion",
            r#"{"results": [
                {"object": "page", "id": "pg-1", "url": "https://www.notion.so/pg1",
                 "last_edited_time": "2026-12-02T01:00:00.000Z",
                 "properties": {"Name": {"type": "title",
                   "title": [{"plain_text": "Weekly "}, {"plain_text": "notes"}]}}},
                {"id": "pg-2", "archived": true, "title": "Old"}
            ]}"#,
        );
        assert_eq!(notion.len(), 1);
        assert_eq!(notion[0].title, "Weekly notes");
        assert!(notion[0].summary.starts_with("edited "));

        let gdocs = parse(
            "gdocs",
            r#"{"files": [
                {"id": "doc1", "name": "Q4 OKR draft",
                 "mimeType": "application/vnd.google-apps.document",
                 "webViewLink": "https://docs.google.com/document/d/doc1",
                 "lastModifyingUser": {"displayName": "Kim"}},
                {"id": "doc2", "name": "Trash", "trashed": true}
            ]}"#,
        );
        assert_eq!(gdocs.len(), 1);
        assert_eq!(gdocs[0].summary, "Doc · Kim");

        let onenote = parse(
            "onenote",
            r#"{"pages": [{"id": "p1", "title": "1:1 notes",
                "parentNotebook": {"displayName": "Work"},
                "parentSection": {"displayName": "Meetings"},
                "links": {"oneNoteWebUrl": {"href": "https://onenote.example.com/p1"}}}]}"#,
        );
        assert_eq!(onenote[0].summary, "Work › Meetings");
        assert_eq!(
            onenote[0].source_url.as_deref(),
            Some("https://onenote.example.com/p1")
        );

        let sharepoint = parse(
            "sharepoint",
            r#"{"drives": [{"id": "b!1", "name": "Documents", "driveType": "documentLibrary",
                "webUrl": "https://acme.sharepoint.com/Shared%20Documents",
                "owner": {"group": {"displayName": "Product Team"}}}]}"#,
        );
        assert_eq!(sharepoint[0].title, "Documents");
        assert_eq!(sharepoint[0].summary, "Document library · Product Team");
    }

    #[test]
    fn envelopes_errors_and_empty_output() {
        let err = parse_plugin_json(
            "outlook",
            "outlook",
            r#"{"ok": false, "error": {"code": "unauthorized", "message": "Not logged in"}}"#,
        )
        .unwrap_err();
        assert!(is_auth_error(&format!("{err:#}")), "{err:#}");

        let err = parse_plugin_json("teams", "teams", r#"{"error": "rate limited"}"#).unwrap_err();
        assert!(!is_auth_error(&err.to_string()));
        assert!(err.to_string().contains("rate limited"));

        assert!(parse_plugin_json("linear", "linear", "not json").is_err());
        assert!(parse("linear", "  \n").is_empty());
        assert!(parse("linear", r#"{"items": [], "error": null}"#).is_empty());
        assert_eq!(parse("linear", "\u{feff}[{\"id\": \"a\"}]").len(), 1);

        assert!(is_auth_error("HTTP 401 from graph.microsoft.com"));
        assert!(is_auth_error(
            "Error: token has expired, please sign in again"
        ));
        assert!(is_auth_error("로그인이 필요합니다"));
        assert!(!is_auth_error("HTTP 4012 bytes read"));
        assert!(!is_auth_error("connection reset by peer"));
    }

    #[test]
    fn friendly_errors_mute_timeouts_and_sign_in() {
        let manifest = test_manifest("outlook", "outlook", vec!["outlook".into()]);
        let timeout = anyhow::Error::from(PullTimeout { secs: 20 });
        let (message, muted) = friendly_error(&manifest, &timeout);
        assert!(muted);
        assert!(message.starts_with("timed out after 20s"), "{message}");

        let auth = anyhow::anyhow!("`outlook` failed with exit code 1: Unauthorized");
        let (message, muted) = friendly_error(&manifest, &auth);
        assert!(muted);
        assert_eq!(message, "sign-in needed — run `outlook login`");

        let other = anyhow::anyhow!("boom\n\u{1b}[31mstack");
        let (message, muted) = friendly_error(&manifest, &other);
        assert!(!muted);
        assert!(
            !message.contains('\n') && !message.contains('\u{1b}'),
            "{message}"
        );
    }

    #[test]
    fn text_helpers() {
        assert_eq!(humanize_event("issueAssignedToYou"), "Assigned to you");
        assert_eq!(humanize_event("issue_status_changed"), "Status changed");
        assert_eq!(humanize_event("issue"), "Issue");
        assert_eq!(
            checkbox_state("- [ ] Write intro"),
            (Some(false), "Write intro")
        );
        assert_eq!(checkbox_state("* [X] Shipped"), (Some(true), "Shipped"));
        assert_eq!(checkbox_state("Plain text"), (None, "Plain text"));
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
        assert_eq!(one_line("  a\n\tb  \u{7}c "), "a b c");
        assert_eq!(
            strip_html("<b>Hi</b>&nbsp;there &amp; you").trim(),
            "Hi  there & you"
        );
        assert_eq!(short_time("20261204"), "20261204");
        assert_eq!(short_time("2026-12-04"), "2026-12-04");
    }

    fn test_manifest(id: &str, bin: &str, command: Vec<String>) -> PluginManifest {
        PluginManifest {
            id: id.to_string(),
            name: id.to_string(),
            icon: "🔌".to_string(),
            ascii: "X".to_string(),
            accent: "#94A3B8".to_string(),
            bin: bin.to_string(),
            description: String::new(),
            tui: PluginTuiConfig {
                command: vec![bin.to_string()],
                open_item: None,
            },
            inbox: Some(PluginInboxConfig {
                command,
                parser: GENERIC_PARSER.to_string(),
                timeout_secs: None,
                read_item: None,
            }),
        }
    }

    /// A plugin whose inbox command is a tiny shell script (`.cmd` on Windows, `sh -c` elsewhere).
    #[cfg(windows)]
    fn shell_plugin(dir: &Path, id: &str, _unix: &str, windows_script: &str) -> PluginManifest {
        let path = dir.join(format!("{id}.cmd"));
        std::fs::write(&path, format!("@echo off\r\n{windows_script}\r\n")).unwrap();
        let program = path.to_string_lossy().into_owned();
        test_manifest(id, &program, vec![program.clone()])
    }

    #[cfg(not(windows))]
    fn shell_plugin(_dir: &Path, id: &str, unix_script: &str, _windows: &str) -> PluginManifest {
        test_manifest(
            id,
            "sh",
            vec!["sh".to_string(), "-c".to_string(), unix_script.to_string()],
        )
    }

    const OK_JSON: &str = r#"{"items":[{"id":"a1","title":"Hello"},{"id":"a2","title":"World"}]}"#;

    fn ok_plugin(dir: &Path, id: &str) -> PluginManifest {
        shell_plugin(
            dir,
            id,
            &format!("printf '%s\\n' '{OK_JSON}'"),
            &format!("echo {OK_JSON}"),
        )
    }

    fn auth_failing_plugin(dir: &Path, id: &str) -> PluginManifest {
        shell_plugin(
            dir,
            id,
            "echo 'Error: not logged in' >&2; exit 1",
            "echo Error: not logged in 1>&2\r\nexit /b 1",
        )
    }

    #[tokio::test]
    async fn pull_plugin_runs_command_and_parses_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = ok_plugin(dir.path(), "fake-ok");
        let items = pull_plugin(&plugin, 15).await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].plugin_id, "fake-ok");
        assert_eq!(items[1].title, "World");

        let failing = auth_failing_plugin(dir.path(), "fake-auth");
        let err = pull_plugin(&failing, 15).await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("exit code 1"), "{message}");
        assert!(is_auth_error(&message), "{message}");

        let ghost = test_manifest(
            "ghost",
            "workstack-test-missing-bin",
            vec!["workstack-test-missing-bin".into()],
        );
        let err = pull_plugin(&ghost, 15).await.unwrap_err();
        assert!(err.to_string().contains("not installed"), "{err:#}");
    }

    #[tokio::test]
    async fn pull_plugin_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let slow = shell_plugin(dir.path(), "slow", "sleep 5", "ping -n 6 127.0.0.1 >nul");
        let started = Instant::now();
        let err = pull_plugin(&slow, 1).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(
            err.downcast_ref::<PullTimeout>(),
            Some(&PullTimeout { secs: 1 })
        );
    }

    #[tokio::test]
    async fn pull_all_upserts_records_status_and_mutes_sign_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkStore::open_in_memory().unwrap();
        let ghost = test_manifest(
            "ghost",
            "workstack-test-missing-bin",
            vec!["workstack-test-missing-bin".into()],
        );
        let mut registry = PluginRegistry::from_manifests(
            vec![
                ok_plugin(dir.path(), "fake-ok"),
                auth_failing_plugin(dir.path(), "fake-auth"),
                ghost,
            ],
            &AppConfig::default(),
        );
        assert!(registry.get("fake-ok").unwrap().installed);
        assert!(!registry.get("ghost").unwrap().installed);

        let reports = pull_all_into_store(&mut registry, &store, None)
            .await
            .reports;
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert_eq!(reports[0].plugin_id, "fake-ok");
        assert!(reports[0].is_ok());
        assert_eq!((reports[0].fetched, reports[0].inserted), (2, 2));
        assert_eq!(reports[0].summary_line(), "fake-ok: 2 fetched · 2 new");
        assert_eq!(reports[1].plugin_id, "fake-auth");
        assert!(reports[1].muted);
        assert!(reports[1]
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("sign-in needed")));

        let ok = registry.get("fake-ok").unwrap();
        assert_eq!(ok.inbox_count, 2);
        assert!(ok.last_pull_at.is_some());
        assert_eq!(ok.state_label(), "ready");
        assert_eq!(
            registry.get("fake-auth").unwrap().state_label(),
            "attention"
        );
        assert!(registry.get("ghost").unwrap().last_pull_at.is_none());

        let again = pull_all_into_store(&mut registry, &store, Some(" FAKE-OK "))
            .await
            .reports;
        assert_eq!(again.len(), 1);
        assert_eq!((again[0].fetched, again[0].inserted), (2, 0));

        let skipped = pull_all_into_store(&mut registry, &store, Some("ghost"))
            .await
            .reports;
        assert!(skipped[0].muted);
        assert!(skipped[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("not installed")));

        let unknown = pull_all_into_store(&mut registry, &store, Some("nope"))
            .await
            .reports;
        assert_eq!(unknown.len(), 1);
        assert!(!unknown[0].is_ok());

        registry.set_enabled("fake-ok", false);
        let disabled = pull_all_into_store(&mut registry, &store, Some("fake-ok"))
            .await
            .reports;
        assert_eq!(disabled[0].error.as_deref(), Some("plugin is disabled"));
        assert_eq!(
            store.inbox_counts_by_plugin().unwrap().get("fake-ok"),
            Some(&2)
        );
    }

    #[test]
    fn extract_readable_content_handles_markdown_json_html_and_ansi() {
        let md = extract_readable_content("# Heading\n\nBody \u{1b}[31mtext\u{1b}[0m").unwrap();
        assert_eq!(md, "# Heading\n\nBody text");

        let html_json =
            extract_readable_content(r#"{"body":{"content":"<p>Hello <b>WorkStack</b></p>"}}"#)
                .unwrap();
        assert!(html_json.contains("Hello"), "{html_json}");
        assert!(!html_json.contains("<p>"), "{html_json}");

        let err = extract_readable_content(r#"{"ok":false,"error":"token expired"}"#).unwrap_err();
        assert!(err.to_string().contains("token expired"));
    }
}
