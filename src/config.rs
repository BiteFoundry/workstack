//! Configuration, workspace paths, and atomic persistence (`config.toml`).

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use bitefoundry_runtime::{is_windows_reserved_name, write_atomic_config};
use serde::{Deserialize, Serialize};

pub const APP_DIR_NAME: &str = "bitefoundry-workstack";
pub const DEFAULT_WORKSPACE: &str = "personal";
pub const DEFAULT_INBOX_REFRESH_SECS: u64 = 120;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppConfig {
    pub active_workspace: String,
    pub theme: Option<String>,
    pub disabled_plugins: Vec<String>,
    pub inbox_refresh_secs: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_workspace: DEFAULT_WORKSPACE.to_string(),
            theme: None,
            disabled_plugins: Vec::new(),
            inbox_refresh_secs: DEFAULT_INBOX_REFRESH_SECS,
        }
    }
}

impl AppConfig {
    pub fn load() -> Result<Self> {
        Self::load_from(&config_file_path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config: {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config: {}", path.display()))?;
        cfg.active_workspace = sanitize_workspace_name(&cfg.active_workspace);
        if cfg.inbox_refresh_secs == 0 {
            cfg.inbox_refresh_secs = DEFAULT_INBOX_REFRESH_SECS;
        }
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_file_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let body = toml::to_string_pretty(self).context("failed to serialize config")?;
        write_atomic_config(path, body.as_bytes())
            .with_context(|| format!("failed to write config: {}", path.display()))?;
        Ok(())
    }

    pub fn is_plugin_disabled(&self, id: &str) -> bool {
        self.disabled_plugins
            .iter()
            .any(|p| p.eq_ignore_ascii_case(id))
    }

    pub fn set_plugin_enabled(&mut self, id: &str, enabled: bool) {
        let key = id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if enabled {
            self.disabled_plugins
                .retain(|p| !p.eq_ignore_ascii_case(&key));
        } else if !self
            .disabled_plugins
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&key))
        {
            self.disabled_plugins.push(key);
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("WORKSTACK_CONFIG_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_DIR_NAME)
}

pub fn config_file_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn user_plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("WORKSTACK_DATA_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_DIR_NAME)
}

pub fn workspaces_dir() -> PathBuf {
    data_dir().join("workspaces")
}

pub fn sanitize_workspace_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch.to_ascii_lowercase()
            } else if ch.is_whitespace() {
                '-'
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        DEFAULT_WORKSPACE.to_string()
    } else if is_windows_reserved_name(trimmed) {
        // `con.db` and the like cannot exist on Windows. The `_` is trimmed and added back on
        // every pass, so the name still normalizes to itself.
        format!("{trimmed}_")
    } else {
        trimmed.chars().take(48).collect()
    }
}

pub fn workspace_db_path(name: &str) -> PathBuf {
    workspaces_dir().join(format!("{}.db", sanitize_workspace_name(name)))
}

pub fn list_workspaces() -> Vec<String> {
    list_workspaces_in(&workspaces_dir())
}

pub fn list_workspaces_in(dir: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    names.insert(DEFAULT_WORKSPACE.to_string());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("db") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let clean = sanitize_workspace_name(stem);
                    if !clean.is_empty() {
                        names.insert(clean);
                    }
                }
            }
        }
    }
    names.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_workspace_name_normalizes_safely() {
        assert_eq!(sanitize_workspace_name("  Personal  "), "personal");
        assert_eq!(sanitize_workspace_name("Work 2026!"), "work-2026");
        assert_eq!(sanitize_workspace_name("../../../etc"), "etc");
        assert_eq!(sanitize_workspace_name("   "), DEFAULT_WORKSPACE);
    }

    #[test]
    fn sanitize_workspace_name_avoids_windows_device_names_idempotently() {
        assert_eq!(sanitize_workspace_name("CON"), "con_");
        assert_eq!(sanitize_workspace_name("Lpt1"), "lpt1_");
        assert_eq!(sanitize_workspace_name("console"), "console");
        for raw in [
            "CON",
            "nul.",
            " aux ",
            "com9",
            "con_",
            "Work 2026!",
            "personal",
        ] {
            let once = sanitize_workspace_name(raw);
            assert!(!is_windows_reserved_name(&once), "{once}");
            assert_eq!(sanitize_workspace_name(&once), once, "{raw}");
            assert_eq!(workspace_db_path(raw), workspace_db_path(&once));
        }
    }

    #[test]
    fn config_roundtrip_and_plugin_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = AppConfig {
            active_workspace: "company".into(),
            theme: Some("tokyo-night".into()),
            ..Default::default()
        };
        cfg.set_plugin_enabled("outlook", false);
        assert!(cfg.is_plugin_disabled("outlook"));
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded.active_workspace, "company");
        assert_eq!(loaded.theme.as_deref(), Some("tokyo-night"));
        assert!(loaded.is_plugin_disabled("outlook"));

        let mut loaded = loaded;
        loaded.set_plugin_enabled("outlook", true);
        assert!(!loaded.is_plugin_disabled("outlook"));
    }

    #[test]
    fn config_written_by_older_versions_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "active_workspace = \"work\"\ndisabled_plugins = [\"teams\"]\n\
             enabled_plugins = [\"outlook\"]\n",
        )
        .unwrap();
        let cfg = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg.active_workspace, "work");
        assert!(cfg.is_plugin_disabled("teams"));
        assert!(!cfg.is_plugin_disabled("outlook"));
    }
}
