//! Plugin registry: built-in manifests for the 9 BiteFoundry work apps, drop-in custom
//! manifests, `PATH` detection, and TUI / open-item launch commands.
//!
//! Custom plugins are `*.toml` files in the user plugins directory
//! (`~/.config/bitefoundry-workstack/plugins/`). Malformed files are skipped and reported via
//! [`PluginRegistry::warnings`]. A custom manifest whose `id` matches a built-in replaces it.
//!
//! ```toml
//! id = "jira-cloud"
//! name = "Jira Cloud"
//! icon = "🧩"
//! ascii = "J"
//! accent = "#2684FF"
//! bin = "jira"
//!
//! [tui]
//! command = ["jira"]
//! open_item = ["jira", "issue", "view", "{source_ref}"]
//!
//! [inbox]
//! command = ["jira", "issue", "list", "--mine", "--json"]
//! parser = "generic_json"
//! timeout_secs = 30
//! ```

pub mod pull;

pub use pull::{
    is_auth_error, parse_plugin_json, pull_all_into_store, pull_plugin, read_plugin_item,
    PullOutcome, PullReport, DEFAULT_PULL_TIMEOUT_SECS, DEFAULT_READ_TIMEOUT_SECS,
};

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{config::AppConfig, storage::MANUAL_PLUGIN_ID};

/// Placeholder substituted with an inbox item's `source_ref` in `open_item` commands.
pub const SOURCE_REF_PLACEHOLDER: &str = "{source_ref}";
/// Parser name for arbitrary JSON arrays / object wrappers.
pub const GENERIC_PARSER: &str = "generic_json";

const DEFAULT_ICON: &str = "🔌";
const DEFAULT_ACCENT: &str = "#94A3B8";
const MAX_PLUGIN_ID_LEN: usize = 32;

/// How to launch the app's own TUI, optionally focused on one item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiConfig {
    /// Program + args that open the app (e.g. `["outlook"]`).
    pub command: Vec<String>,
    /// Program + args that open a single item; `{source_ref}` is substituted.
    #[serde(default)]
    pub open_item: Option<Vec<String>>,
}

/// How to pull inbox items as JSON and read individual items in-app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInboxConfig {
    /// Program + args that print JSON to stdout (e.g. `["outlook", "mail", "--unread", "--json"]`).
    pub command: Vec<String>,
    /// Schema parser: one of the 9 app ids or `generic_json`.
    pub parser: String,
    /// Per-plugin pull timeout (defaults to [`DEFAULT_PULL_TIMEOUT_SECS`]).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Optional non-interactive command that prints a single item's Markdown/text/JSON body
    /// for WorkStack's in-app Reader (`{source_ref}` is substituted).
    #[serde(default)]
    pub read_item: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    /// Emoji badge for Unicode-capable terminals.
    pub icon: String,
    /// Single-character ASCII badge fallback.
    pub ascii: String,
    /// Accent color (`#RRGGBB`).
    pub accent: String,
    /// Executable looked up on `PATH` to decide whether the plugin is installed.
    pub bin: String,
    #[serde(default)]
    pub description: String,
    pub tui: PluginTuiConfig,
    #[serde(default)]
    pub inbox: Option<PluginInboxConfig>,
}

impl PluginManifest {
    /// Badge text: emoji `icon`, or the single-character `ascii` fallback.
    pub fn badge(&self, ascii_only: bool) -> &str {
        if ascii_only {
            &self.ascii
        } else {
            &self.icon
        }
    }
}

/// Runtime state of one plugin: manifest, enablement, `PATH` detection, and last pull result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginStatus {
    pub manifest: PluginManifest,
    /// `true` for built-in manifests, `false` for drop-in `.toml` files.
    pub builtin: bool,
    /// Custom manifest file path.
    pub source_path: Option<PathBuf>,
    pub enabled: bool,
    pub installed: bool,
    pub bin_path: Option<PathBuf>,
    /// Untriaged (`status = inbox`) items for this plugin.
    pub inbox_count: usize,
    pub last_pull_at: Option<String>,
    pub last_error: Option<String>,
    /// Friendly, expected failure (sign-in needed, timeout) that the UI should render dimmed.
    pub muted: bool,
}

impl PluginStatus {
    fn detect(manifest: PluginManifest, source_path: Option<PathBuf>, config: &AppConfig) -> Self {
        let bin_path = find_on_path(&manifest.bin);
        Self {
            enabled: !config.is_plugin_disabled(&manifest.id),
            installed: bin_path.is_some(),
            bin_path,
            builtin: source_path.is_none(),
            source_path,
            manifest,
            inbox_count: 0,
            last_pull_at: None,
            last_error: None,
            muted: false,
        }
    }

    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// Enabled, installed, and has an inbox command.
    pub fn can_pull(&self) -> bool {
        self.enabled && self.installed && self.manifest.inbox.is_some()
    }

    /// Short state label for status bars and `plugins` listings.
    pub fn state_label(&self) -> &'static str {
        if !self.enabled {
            "disabled"
        } else if !self.installed {
            "not installed"
        } else if self.muted {
            "attention"
        } else if self.last_error.is_some() {
            "error"
        } else {
            "ready"
        }
    }

    /// Records the outcome of a pull.
    pub fn record_pull(&mut self, at: &str, error: Option<String>, muted: bool) {
        self.last_pull_at = Some(at.to_string());
        self.muted = error.is_some() && muted;
        self.last_error = error;
    }
}

#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    plugins: Vec<PluginStatus>,
    warnings: Vec<String>,
}

impl PluginRegistry {
    /// Built-in manifests plus drop-in `*.toml` manifests from `custom_dir`, with enablement from
    /// `config` and installation detected on `PATH`. Never fails: malformed custom manifests are
    /// skipped and listed in [`Self::warnings`].
    pub fn load(config: &AppConfig, custom_dir: &Path) -> Self {
        let (custom, warnings) = load_custom_manifests(custom_dir);
        let mut entries: Vec<(PluginManifest, Option<PathBuf>)> = builtin_manifests()
            .into_iter()
            .map(|manifest| (manifest, None))
            .collect();
        for (manifest, path) in custom {
            match entries
                .iter_mut()
                .find(|(existing, _)| existing.id == manifest.id)
            {
                Some(slot) => *slot = (manifest, Some(path)),
                None => entries.push((manifest, Some(path))),
            }
        }
        let plugins = entries
            .into_iter()
            .map(|(manifest, path)| PluginStatus::detect(manifest, path, config))
            .collect();
        Self { plugins, warnings }
    }

    /// Registry over explicit manifests (no built-ins, no custom directory).
    pub fn from_manifests(manifests: Vec<PluginManifest>, config: &AppConfig) -> Self {
        Self {
            plugins: manifests
                .into_iter()
                .map(|manifest| PluginStatus::detect(manifest, None, config))
                .collect(),
            warnings: Vec::new(),
        }
    }

    pub fn list(&self) -> &[PluginStatus] {
        &self.plugins
    }

    pub fn list_mut(&mut self) -> &mut [PluginStatus] {
        &mut self.plugins
    }

    /// Case-insensitive lookup by plugin id.
    pub fn get(&self, id: &str) -> Option<&PluginStatus> {
        let id = id.trim();
        self.plugins
            .iter()
            .find(|p| p.manifest.id.eq_ignore_ascii_case(id))
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut PluginStatus> {
        let id = id.trim();
        self.plugins
            .iter_mut()
            .find(|p| p.manifest.id.eq_ignore_ascii_case(id))
    }

    /// Plugins that are both enabled and found on `PATH`.
    pub fn enabled_installed(&self) -> Vec<&PluginStatus> {
        self.plugins
            .iter()
            .filter(|p| p.enabled && p.installed)
            .collect()
    }

    /// Warnings collected while loading custom manifests.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Plugins and warnings as remote clients (HTTP API, MCP) see them: without the host paths
    /// `source_path` / `bin_path`, and with warnings naming manifests relative to `custom_dir`.
    pub fn remote_view(&self, custom_dir: &Path) -> serde_json::Value {
        let plugins: Vec<serde_json::Value> = self
            .plugins
            .iter()
            .map(|status| {
                let mut value = serde_json::json!(status);
                if let Some(fields) = value.as_object_mut() {
                    fields.remove("source_path");
                    fields.remove("bin_path");
                }
                value
            })
            .collect();
        let mut view = serde_json::json!({ "plugins": plugins });
        if !self.warnings.is_empty() {
            let prefix = format!("{}{}", custom_dir.display(), std::path::MAIN_SEPARATOR);
            let warnings: Vec<String> = self
                .warnings
                .iter()
                .map(|w| w.replace(&prefix, ""))
                .collect();
            view["warnings"] = serde_json::json!(warnings);
        }
        view
    }

    /// Toggles a plugin in memory; returns `false` for unknown ids. Persist via
    /// [`AppConfig::set_plugin_enabled`].
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        match self.get_mut(id) {
            Some(status) => {
                status.enabled = enabled;
                true
            }
            None => false,
        }
    }

    /// Re-runs `PATH` detection (e.g. after the user installs an app).
    pub fn refresh_installed(&mut self) {
        for status in &mut self.plugins {
            status.bin_path = find_on_path(&status.manifest.bin);
            status.installed = status.bin_path.is_some();
        }
    }

    /// Applies `plugin_id -> untriaged count` (see `WorkStore::inbox_counts_by_plugin`).
    pub fn sync_counts(&mut self, counts: &HashMap<String, usize>) {
        for status in &mut self.plugins {
            status.inbox_count = counts.get(&status.manifest.id).copied().unwrap_or(0);
        }
    }

    /// `(program, args)` that launch the app's TUI. The program is resolved on `PATH` (so npm
    /// `.cmd` shims work on Windows).
    pub fn tui_command(manifest: &PluginManifest) -> Option<(String, Vec<String>)> {
        let (program, args) = manifest.tui.command.split_first()?;
        if program.trim().is_empty() {
            return None;
        }
        Some((resolve_program(program), args.to_vec()))
    }

    /// `(program, args)` that open one item, with `{source_ref}` substituted.
    ///
    /// Returns `None` when the plugin has no `open_item` command or when `source_ref` is empty,
    /// contains control characters, or starts with `-` (so it can never be parsed as a flag).
    pub fn open_item_command(
        manifest: &PluginManifest,
        source_ref: &str,
    ) -> Option<(String, Vec<String>)> {
        let template = manifest.tui.open_item.as_ref()?;
        substitute_ref_command(template, source_ref)
    }

    /// `(program, args)` that fetch one item's readable body for the in-app Reader.
    ///
    /// Uses `[inbox].read_item` when configured, falling back to `[tui].open_item` for custom
    /// manifests. Normalizes Obsidian's `path::task` / `path:line` refs to the note path so
    /// `bitefoundry-obsidian notes read` opens the note cleanly.
    pub fn read_item_command(
        manifest: &PluginManifest,
        source_ref: &str,
    ) -> Option<(String, Vec<String>)> {
        let template = manifest
            .inbox
            .as_ref()
            .and_then(|inbox| inbox.read_item.as_ref())
            .or(manifest.tui.open_item.as_ref())?;
        let normalized = normalize_read_ref(&manifest.id, source_ref);
        substitute_ref_command(template, normalized)
    }
}

fn normalize_read_ref<'a>(plugin_id: &str, source_ref: &'a str) -> &'a str {
    let trimmed = source_ref.trim();
    if plugin_id.eq_ignore_ascii_case("obsidian") {
        let without_task = trimmed
            .split_once("::")
            .map_or(trimmed, |(path, _)| path.trim());
        if let Some((path, line)) = without_task.rsplit_once(':') {
            if !path.is_empty() && !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) {
                return path;
            }
        }
        return without_task;
    }
    trimmed
}

fn substitute_ref_command(template: &[String], source_ref: &str) -> Option<(String, Vec<String>)> {
    let source_ref = source_ref.trim();
    if source_ref.is_empty()
        || source_ref.starts_with('-')
        || source_ref.chars().any(char::is_control)
    {
        return None;
    }
    let (program, args) = template.split_first()?;
    if program.trim().is_empty() {
        return None;
    }
    let args = args
        .iter()
        .map(|arg| arg.replace(SOURCE_REF_PLACEHOLDER, source_ref))
        .collect();
    Some((resolve_program(program), args))
}

// -------------------------------------------------------------------------------------------
// Built-in manifests
// -------------------------------------------------------------------------------------------

struct BuiltinSpec {
    id: &'static str,
    name: &'static str,
    icon: &'static str,
    ascii: &'static str,
    accent: &'static str,
    bin: &'static str,
    description: &'static str,
    tui: &'static [&'static str],
    /// Built-ins leave this `None`: WorkStack opens built-in apps through their interactive TUI
    /// (`tui_command`), and their per-item commands (`outlook read`, `teams read`, …) print and
    /// exit, so using them as a TUI handoff would only flash the screen.
    open_item: Option<&'static [&'static str]>,
    /// Empty means no default pull (`inbox: None`); a drop-in manifest can still add one.
    inbox: &'static [&'static str],
    read_item: Option<&'static [&'static str]>,
    parser: &'static str,
}

impl BuiltinSpec {
    fn to_manifest(&self) -> PluginManifest {
        let owned = |items: &[&str]| items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        PluginManifest {
            id: self.id.to_string(),
            name: self.name.to_string(),
            icon: self.icon.to_string(),
            ascii: self.ascii.to_string(),
            accent: self.accent.to_string(),
            bin: self.bin.to_string(),
            description: self.description.to_string(),
            tui: PluginTuiConfig {
                command: owned(self.tui),
                open_item: self.open_item.map(owned),
            },
            inbox: (!self.inbox.is_empty()).then(|| PluginInboxConfig {
                command: owned(self.inbox),
                parser: self.parser.to_string(),
                timeout_secs: None,
                read_item: self.read_item.map(owned),
            }),
        }
    }
}

const BUILTINS: [BuiltinSpec; 9] = [
    BuiltinSpec {
        id: "outlook",
        name: "Outlook",
        icon: "📧",
        ascii: "M",
        accent: "#0078D4",
        bin: "outlook",
        description: "Unread Outlook mail",
        tui: &["outlook"],
        open_item: None,
        inbox: &["outlook", "mail", "--unread", "--json", "--full"],
        read_item: Some(&["outlook", "read", SOURCE_REF_PLACEHOLDER, "--cached"]),
        parser: "outlook",
    },
    BuiltinSpec {
        id: "teams",
        name: "Teams",
        icon: "💬",
        ascii: "T",
        accent: "#6264A7",
        bin: "teams",
        description: "Unread Teams chats",
        tui: &["teams"],
        open_item: None,
        inbox: &["teams", "chats", "--json"],
        read_item: Some(&[
            "teams",
            "read",
            SOURCE_REF_PLACEHOLDER,
            "--cached",
            "--limit",
            "20",
        ]),
        parser: "teams",
    },
    BuiltinSpec {
        id: "linear",
        name: "Linear",
        icon: "🔷",
        ascii: "L",
        accent: "#5E6AD2",
        bin: "linear",
        description: "Unread Linear inbox notifications",
        tui: &["linear"],
        open_item: None,
        inbox: &["linear", "inbox", "--refresh", "--unread", "--json"],
        read_item: Some(&[
            "linear",
            "issues",
            "get",
            SOURCE_REF_PLACEHOLDER,
            "--print",
            "--no-color",
        ]),
        parser: "linear",
    },
    BuiltinSpec {
        id: "atlassian",
        name: "Atlassian",
        icon: "🟦",
        ascii: "A",
        accent: "#0052CC",
        bin: "atlassian",
        description: "Open Jira issues assigned to you",
        tui: &["atlassian"],
        open_item: None,
        inbox: &["atlassian", "issues", "--mine", "--json"],
        read_item: Some(&["atlassian", "view", SOURCE_REF_PLACEHOLDER]),
        parser: "atlassian",
    },
    BuiltinSpec {
        id: "obsidian",
        name: "Obsidian",
        icon: "🟣",
        ascii: "O",
        accent: "#A78BFA",
        bin: "bitefoundry-obsidian",
        description: "Open checklist tasks from your vault",
        tui: &["bitefoundry-obsidian"],
        open_item: None,
        inbox: &["bitefoundry-obsidian", "tasks", "--open", "--json"],
        read_item: Some(&[
            "bitefoundry-obsidian",
            "notes",
            "read",
            SOURCE_REF_PLACEHOLDER,
        ]),
        parser: "obsidian",
    },
    BuiltinSpec {
        id: "notion",
        name: "Notion",
        icon: "📝",
        ascii: "N",
        accent: "#E2E8F0",
        bin: "notion",
        description: "Recently edited Notion pages",
        tui: &["notion"],
        open_item: None,
        inbox: &["notion", "pages", "list", "--json"],
        read_item: Some(&[
            "notion",
            "pages",
            "get",
            SOURCE_REF_PLACEHOLDER,
            "--format",
            "md",
        ]),
        parser: "notion",
    },
    BuiltinSpec {
        id: "gdocs",
        name: "Google Docs",
        icon: "📄",
        ascii: "G",
        accent: "#4285F4",
        bin: "gdocs",
        description: "Recent Google Docs",
        tui: &["gdocs"],
        open_item: None,
        inbox: &["gdocs", "list", "--json"],
        read_item: Some(&["gdocs", "get", SOURCE_REF_PLACEHOLDER]),
        parser: "gdocs",
    },
    BuiltinSpec {
        id: "onenote",
        name: "OneNote",
        icon: "📓",
        ascii: "1",
        accent: "#7719AA",
        bin: "onenote",
        description: "Recent OneNote pages",
        tui: &["onenote"],
        open_item: None,
        // `onenote pages` requires a section, so there is no default pull. Add a drop-in
        // `onenote.toml` with e.g. `command = ["onenote", "pages", "Work/Meetings", "--cached",
        // "--json"]` and `read_item = ["onenote", "read", "{source_ref}", "--cached"]`.
        inbox: &[],
        read_item: None,
        parser: "onenote",
    },
    BuiltinSpec {
        id: "sharepoint",
        name: "SharePoint",
        icon: "🗂",
        ascii: "S",
        accent: "#038387",
        bin: "sharepoint",
        description: "SharePoint document libraries",
        tui: &["sharepoint"],
        open_item: None,
        inbox: &["sharepoint", "drives", "--json"],
        read_item: None,
        parser: "sharepoint",
    },
];

/// Manifests for the 9 built-in BiteFoundry apps, in display order.
pub fn builtin_manifests() -> Vec<PluginManifest> {
    BUILTINS.iter().map(BuiltinSpec::to_manifest).collect()
}

// -------------------------------------------------------------------------------------------
// Custom drop-in manifests
// -------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ManifestFile {
    id: String,
    name: Option<String>,
    icon: Option<String>,
    ascii: Option<String>,
    accent: Option<String>,
    bin: Option<String>,
    description: Option<String>,
    tui: Option<TuiSection>,
    inbox: Option<InboxSection>,
}

#[derive(Debug, Default, Deserialize)]
struct TuiSection {
    command: Option<Vec<String>>,
    open_item: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct InboxSection {
    command: Option<Vec<String>>,
    parser: Option<String>,
    timeout_secs: Option<u64>,
    read_item: Option<Vec<String>>,
}

impl ManifestFile {
    fn into_manifest(self) -> Result<PluginManifest> {
        let id = normalize_plugin_id(&self.id).ok_or_else(|| {
            anyhow!(
                "plugin `id` must be 1-{MAX_PLUGIN_ID_LEN} letters, digits, `-` or `_` (got `{}`)",
                self.id
            )
        })?;
        if id == MANUAL_PLUGIN_ID {
            bail!("plugin `id` `{MANUAL_PLUGIN_ID}` is reserved for manually captured inbox items");
        }
        let name = non_empty(self.name).unwrap_or_else(|| id.clone());
        let bin = non_empty(self.bin).unwrap_or_else(|| id.clone());
        let ascii = [non_empty(self.ascii), Some(name.clone()), Some(id.clone())]
            .into_iter()
            .flatten()
            .find_map(|candidate| candidate.chars().find(char::is_ascii_alphanumeric))
            .map_or_else(|| "?".to_string(), |c| c.to_ascii_uppercase().to_string());
        let accent = non_empty(self.accent)
            .filter(|accent| is_hex_color(accent))
            .unwrap_or_else(|| DEFAULT_ACCENT.to_string());
        let icon = non_empty(self.icon).unwrap_or_else(|| DEFAULT_ICON.to_string());

        let tui_section = self.tui.unwrap_or_default();
        let tui_command = clean_command(tui_section.command.unwrap_or_default());
        let tui = PluginTuiConfig {
            command: if tui_command.is_empty() {
                vec![bin.clone()]
            } else {
                tui_command
            },
            open_item: tui_section
                .open_item
                .map(clean_command)
                .filter(|command| !command.is_empty()),
        };

        let inbox = match self.inbox {
            Some(section) => {
                let command = clean_command(section.command.unwrap_or_default());
                if command.is_empty() {
                    bail!("[inbox] `command` must list a program and its arguments");
                }
                let parser = non_empty(section.parser)
                    .map(|p| p.to_ascii_lowercase())
                    .unwrap_or_else(|| GENERIC_PARSER.to_string());
                Some(PluginInboxConfig {
                    command,
                    parser,
                    timeout_secs: section.timeout_secs.filter(|secs| *secs > 0),
                    read_item: section
                        .read_item
                        .map(clean_command)
                        .filter(|cmd| !cmd.is_empty()),
                })
            }
            None => None,
        };

        Ok(PluginManifest {
            id,
            name,
            icon,
            ascii,
            accent,
            bin,
            description: non_empty(self.description).unwrap_or_default(),
            tui,
            inbox,
        })
    }
}

/// Parses one custom plugin manifest from TOML.
pub fn parse_manifest_toml(raw: &str) -> Result<PluginManifest> {
    let file: ManifestFile = toml::from_str(raw).context("invalid plugin manifest TOML")?;
    file.into_manifest()
}

/// Loads every `*.toml` manifest in `dir` (sorted by file name). Returns the manifests with their
/// file paths plus human-readable warnings for files that were skipped. A missing directory is
/// not an error.
pub fn load_custom_manifests(dir: &Path) -> (Vec<(PluginManifest, PathBuf)>, Vec<String>) {
    let mut manifests: Vec<(PluginManifest, PathBuf)> = Vec::new();
    let mut warnings = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return (manifests, warnings);
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        })
        .collect();
    paths.sort();
    for path in paths {
        let parsed = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))
            .and_then(|raw| parse_manifest_toml(&raw));
        match parsed {
            Ok(manifest) if manifests.iter().any(|(m, _)| m.id == manifest.id) => {
                warnings.push(format!(
                    "{}: duplicate plugin id `{}` ignored",
                    path.display(),
                    manifest.id
                ));
            }
            Ok(manifest) => manifests.push((manifest, path)),
            Err(err) => warnings.push(format!("{}: {err:#} (skipped)", path.display())),
        }
    }
    (manifests, warnings)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn clean_command(command: Vec<String>) -> Vec<String> {
    let mut command: Vec<String> = command
        .into_iter()
        .map(|arg| arg.trim().to_string())
        .collect();
    // The program must be non-empty; empty trailing args are dropped.
    while command.last().is_some_and(String::is_empty) {
        command.pop();
    }
    if command.first().is_some_and(String::is_empty) {
        return Vec::new();
    }
    command
}

fn normalize_plugin_id(raw: &str) -> Option<String> {
    let id = raw.trim().to_ascii_lowercase();
    let valid = !id.is_empty()
        && id.len() <= MAX_PLUGIN_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    valid.then_some(id)
}

fn is_hex_color(raw: &str) -> bool {
    raw.strip_prefix('#')
        .is_some_and(|hex| matches!(hex.len(), 3 | 6) && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

// -------------------------------------------------------------------------------------------
// PATH detection
// -------------------------------------------------------------------------------------------

/// Finds `bin` on `PATH` (or checks it directly when it contains a path separator).
///
/// On Windows, `PATHEXT` launchable extensions (`.exe`, `.cmd`, `.bat`, `.com`) are tried so npm
/// `.cmd` shims are detected; on Unix the file must be executable.
pub fn find_on_path(bin: &str) -> Option<PathBuf> {
    let bin = bin.trim();
    if bin.is_empty() {
        return None;
    }
    let candidate = Path::new(bin);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        return resolve_executable(candidate);
    }
    let path_var = env::var_os("PATH")?;
    find_in_dirs(bin, env::split_paths(&path_var))
}

/// Finds `bin` in `dirs` using the same rules as [`find_on_path`].
pub fn find_in_dirs(bin: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let bin = bin.trim();
    if bin.is_empty() {
        return None;
    }
    dirs.into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| resolve_executable(&dir.join(bin)))
}

/// Resolves `program` on `PATH` to a full path string, or returns it unchanged.
pub(crate) fn resolve_program(program: &str) -> String {
    find_on_path(program).map_or_else(
        || program.trim().to_string(),
        |path| path.to_string_lossy().into_owned(),
    )
}

fn resolve_executable(base: &Path) -> Option<PathBuf> {
    executable_candidates(base)
        .into_iter()
        .find(|path| is_executable(path))
}

#[cfg(windows)]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    const LAUNCHABLE: [&str; 4] = [".exe", ".cmd", ".bat", ".com"];
    let mut extensions: Vec<String> = env::var("PATHEXT")
        .unwrap_or_default()
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| LAUNCHABLE.contains(&ext.as_str()))
        .collect();
    if extensions.is_empty() {
        extensions = LAUNCHABLE.iter().map(|ext| (*ext).to_string()).collect();
    }
    let has_launchable_ext = base
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|known| known.trim_start_matches('.').eq_ignore_ascii_case(ext))
        });
    let mut candidates = Vec::with_capacity(extensions.len() + 1);
    if has_launchable_ext {
        candidates.push(base.to_path_buf());
    }
    for ext in &extensions {
        let mut name = base.as_os_str().to_os_string();
        name.push(ext);
        candidates.push(PathBuf::from(name));
    }
    candidates
}

#[cfg(not(windows))]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_view_leaves_out_host_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("broken.toml"), "id = [").unwrap();
        let registry = PluginRegistry::load(&AppConfig::default(), dir.path());
        assert!(registry.warnings()[0].contains(&dir.path().display().to_string()));

        let view = registry.remote_view(dir.path());
        let plugins = view["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), registry.list().len());
        for plugin in plugins {
            assert!(plugin.get("source_path").is_none() && plugin.get("bin_path").is_none());
            assert!(plugin["manifest"]["id"].is_string() && plugin["inbox_count"].is_number());
        }
        let warning = view["warnings"][0].as_str().unwrap();
        assert!(warning.starts_with("broken.toml: "), "{warning}");
    }

    fn builtin(id: &str) -> PluginManifest {
        builtin_manifests()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap()
    }

    #[test]
    fn builtins_cover_all_nine_apps_with_exact_commands() {
        let manifests = builtin_manifests();
        let ids: Vec<&str> = manifests.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "outlook",
                "teams",
                "linear",
                "atlassian",
                "obsidian",
                "notion",
                "gdocs",
                "onenote",
                "sharepoint"
            ]
        );

        let outlook = builtin("outlook");
        assert_eq!(
            (
                outlook.icon.as_str(),
                outlook.ascii.as_str(),
                outlook.accent.as_str()
            ),
            ("📧", "M", "#0078D4")
        );
        assert_eq!(outlook.tui.command, vec!["outlook"]);
        let inbox = outlook.inbox.unwrap();
        assert_eq!(
            inbox.command,
            vec!["outlook", "mail", "--unread", "--json", "--full"]
        );
        assert_eq!(inbox.parser, "outlook");
        assert_eq!(
            builtin("linear").inbox.unwrap().command,
            vec!["linear", "inbox", "--refresh", "--unread", "--json"]
        );
        assert_eq!(
            builtin("atlassian").inbox.unwrap().command,
            vec!["atlassian", "issues", "--mine", "--json"]
        );
        assert_eq!(
            builtin("obsidian").inbox.unwrap().command,
            vec!["bitefoundry-obsidian", "tasks", "--open", "--json"]
        );

        assert_eq!(builtin("obsidian").bin, "bitefoundry-obsidian");
        let onenote = builtin("onenote");
        assert_eq!(onenote.ascii, "1");
        assert!(
            onenote.inbox.is_none(),
            "`onenote pages` needs a section, so no default pull"
        );
        assert_eq!(
            builtin("notion").inbox.unwrap().command,
            vec!["notion", "pages", "list", "--json"]
        );
        for manifest in &manifests {
            assert!(is_hex_color(&manifest.accent), "{}", manifest.id);
            assert_eq!(manifest.ascii.chars().count(), 1, "{}", manifest.id);
            assert!(manifest.tui.open_item.is_none(), "{}", manifest.id);
            if let Some(inbox) = &manifest.inbox {
                assert_eq!(inbox.parser, manifest.id);
            }
        }
    }

    #[test]
    fn open_item_substitutes_source_ref_safely() {
        let custom = parse_manifest_toml(
            "id = \"mail\"\n[tui]\nopen_item = [\"mail\", \"--tui\", \"{source_ref}\"]",
        )
        .unwrap();
        let (program, args) = PluginRegistry::open_item_command(&custom, "  AAMkAGI2=  ").unwrap();
        assert!(program.to_ascii_lowercase().contains("mail"), "{program}");
        assert_eq!(args, vec!["--tui", "AAMkAGI2="]);

        assert!(PluginRegistry::open_item_command(&builtin("outlook"), "AAMk").is_none());
        assert!(PluginRegistry::open_item_command(&custom, "").is_none());
        assert!(PluginRegistry::open_item_command(&custom, "--delete-all").is_none());
        assert!(PluginRegistry::open_item_command(&custom, "id\u{1b}[2J").is_none());
    }

    #[test]
    fn read_item_commands_normalize_obsidian_and_support_builtins() {
        let (_, outlook_args) =
            PluginRegistry::read_item_command(&builtin("outlook"), "MSG-42").unwrap();
        assert_eq!(outlook_args, vec!["read", "MSG-42", "--cached"]);

        let (_, obs_args) = PluginRegistry::read_item_command(
            &builtin("obsidian"),
            "Projects/WorkStack.md::Ship v0.1.2",
        )
        .unwrap();
        assert_eq!(obs_args, vec!["notes", "read", "Projects/WorkStack.md"]);

        let (_, obs_line_args) =
            PluginRegistry::read_item_command(&builtin("obsidian"), "Daily/2026-12-03.md:19")
                .unwrap();
        assert_eq!(obs_line_args, vec!["notes", "read", "Daily/2026-12-03.md"]);

        let (_, notion_args) =
            PluginRegistry::read_item_command(&builtin("notion"), "page-123").unwrap();
        assert_eq!(
            notion_args,
            vec!["pages", "get", "page-123", "--format", "md"]
        );

        assert!(PluginRegistry::read_item_command(&builtin("sharepoint"), "drv-1").is_none());
        assert!(PluginRegistry::read_item_command(&builtin("onenote"), "me|p-1").is_none());
    }

    #[test]
    fn tui_command_splits_program_and_args() {
        let (program, args) = PluginRegistry::tui_command(&builtin("teams")).unwrap();
        assert!(program.to_ascii_lowercase().contains("teams"), "{program}");
        assert!(args.is_empty());

        let mut custom = builtin("notion");
        custom.tui.command = vec!["notion".into(), "--theme".into(), "tokyo-night".into()];
        let (_, args) = PluginRegistry::tui_command(&custom).unwrap();
        assert_eq!(args, vec!["--theme", "tokyo-night"]);

        custom.tui.command.clear();
        assert!(PluginRegistry::tui_command(&custom).is_none());
    }

    #[test]
    fn loads_custom_toml_overrides_and_skips_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("jira.toml"),
            r##"
id = "Jira-Cloud"
name = "Jira Cloud"
icon = "🧩"
accent = "#2684FF"
bin = "jira-cli-that-does-not-exist"

[tui]
open_item = ["jira", "issue", "view", "{source_ref}"]

[inbox]
command = ["jira", "issue", "list", "--json"]
timeout_secs = 45
"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("notion.toml"),
            r#"
id = "notion"
name = "Notion (work)"
bin = "notion-work"

[inbox]
command = ["notion-work", "pages", "list", "--json"]
parser = "notion"
"#,
        )
        .unwrap();
        fs::write(dir.path().join("broken.toml"), "id = [this is not toml").unwrap();
        fs::write(dir.path().join("bad-id.toml"), "id = \"../evil\"").unwrap();
        fs::write(dir.path().join("readme.txt"), "ignored").unwrap();

        let registry = PluginRegistry::load(&AppConfig::default(), dir.path());
        assert_eq!(registry.list().len(), 10);
        assert_eq!(registry.warnings().len(), 2, "{:?}", registry.warnings());
        assert!(registry
            .warnings()
            .iter()
            .any(|w| w.contains("broken.toml")));

        let jira = registry.get("JIRA-CLOUD").unwrap();
        assert!(!jira.builtin);
        assert!(jira.source_path.is_some());
        assert!(!jira.installed);
        assert!(jira.enabled);
        assert_eq!(jira.state_label(), "not installed");
        assert_eq!(jira.manifest.id, "jira-cloud");
        assert_eq!(jira.manifest.ascii, "J");
        assert_eq!(jira.manifest.accent, "#2684FF");
        assert_eq!(
            jira.manifest.tui.command,
            vec!["jira-cli-that-does-not-exist"]
        );
        let inbox = jira.manifest.inbox.as_ref().unwrap();
        assert_eq!(inbox.parser, GENERIC_PARSER);
        assert_eq!(inbox.timeout_secs, Some(45));
        let (_, args) = PluginRegistry::open_item_command(&jira.manifest, "OPS-7").unwrap();
        assert_eq!(args, vec!["issue", "view", "OPS-7"]);

        let notion = registry.get("notion").unwrap();
        assert!(!notion.builtin);
        assert_eq!(notion.manifest.name, "Notion (work)");
        assert_eq!(notion.manifest.icon, DEFAULT_ICON);
        assert_eq!(notion.manifest.inbox.as_ref().unwrap().parser, "notion");
        let position = registry
            .list()
            .iter()
            .position(|p| p.id() == "notion")
            .unwrap();
        assert_eq!(position, 5, "overrides keep the built-in slot");
    }

    #[test]
    fn missing_custom_dir_and_invalid_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PluginRegistry::load(&AppConfig::default(), &dir.path().join("nope"));
        assert_eq!(registry.list().len(), 9);
        assert!(registry.warnings().is_empty());

        assert!(parse_manifest_toml("name = \"no id\"").is_err());
        assert!(parse_manifest_toml("id = \"x\"\n[inbox]\ncommand = []").is_err());
        let reserved = parse_manifest_toml("id = \" Manual \"").unwrap_err();
        assert!(format!("{reserved:#}").contains("reserved"), "{reserved:#}");
        let minimal = parse_manifest_toml("id = \"todoist\"").unwrap();
        assert_eq!(minimal.bin, "todoist");
        assert_eq!(minimal.tui.command, vec!["todoist"]);
        assert_eq!(minimal.ascii, "T");
        assert!(minimal.inbox.is_none());
    }

    #[test]
    fn config_disables_plugins_and_counts_sync() {
        let mut config = AppConfig::default();
        config.set_plugin_enabled("teams", false);
        let mut registry = PluginRegistry::from_manifests(builtin_manifests(), &config);

        assert!(!registry.get("teams").unwrap().enabled);
        assert_eq!(registry.get("teams").unwrap().state_label(), "disabled");
        assert!(registry.get("outlook").unwrap().enabled);
        assert!(registry
            .enabled_installed()
            .iter()
            .all(|p| p.id() != "teams"));

        let counts = HashMap::from([("outlook".to_string(), 3), ("manual".to_string(), 9)]);
        registry.sync_counts(&counts);
        assert_eq!(registry.get("outlook").unwrap().inbox_count, 3);
        assert_eq!(registry.get("linear").unwrap().inbox_count, 0);

        assert!(registry.set_enabled("teams", true));
        assert!(registry.get("teams").unwrap().enabled);
        assert!(!registry.set_enabled("unknown", true));

        for status in registry.list_mut() {
            status.installed = true;
        }
        assert_eq!(registry.enabled_installed().len(), 9);

        let status = registry.get_mut("outlook").unwrap();
        status.record_pull(
            "2026-12-03T09:15:00+09:00",
            Some("sign-in needed".into()),
            true,
        );
        assert!(status.muted);
        assert_eq!(status.state_label(), "attention");
        status.record_pull("2026-12-03T09:20:00+09:00", None, false);
        assert_eq!(status.state_label(), "ready");
    }

    #[test]
    fn find_in_dirs_detects_launchable_files() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = || vec![PathBuf::new(), dir.path().to_path_buf()];

        #[cfg(windows)]
        {
            fs::write(dir.path().join("fakeapp.cmd"), "@echo off\r\n").unwrap();
            fs::write(dir.path().join("fakeapp"), "#!/bin/sh\n").unwrap();
            fs::write(dir.path().join("notes.txt"), "x").unwrap();
            let found = find_in_dirs("fakeapp", dirs()).unwrap();
            assert_eq!(found, dir.path().join("fakeapp.cmd"));
            assert!(find_in_dirs("notes", dirs()).is_none());
            assert_eq!(
                find_in_dirs("fakeapp.cmd", dirs()),
                Some(dir.path().join("fakeapp.cmd"))
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exe = dir.path().join("fakeapp");
            fs::write(&exe, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(dir.path().join("plain"), "x").unwrap();
            assert_eq!(find_in_dirs("fakeapp", dirs()), Some(exe.clone()));
            assert!(find_in_dirs("plain", dirs()).is_none());
            assert_eq!(find_on_path(exe.to_str().unwrap()), Some(exe));
        }

        assert!(find_in_dirs("definitely-not-here", dirs()).is_none());
        assert!(find_in_dirs("  ", dirs()).is_none());
        assert!(find_on_path("").is_none());
    }
}
