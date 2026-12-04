//! Opt-in shell alias helper (`bitefoundry-workstack alias ...`).
//!
//! Installs a short alias (default `ws` → `bitefoundry-workstack`) inside a clearly marked,
//! idempotent managed block so re-running `install` updates in place and `uninstall` removes
//! exactly what was added:
//!
//! ```text
//! # >>> bitefoundry workstack alias >>>
//! alias ws='bitefoundry-workstack'
//! # <<< bitefoundry workstack alias <<<
//! ```
//!
//! Profiles are written atomically (dotfile symlinks such as `stow` / `chezmoi` links are
//! followed and preserved) and keep their existing line endings.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use bitefoundry_runtime::write_atomic_config;
use clap::{Subcommand, ValueEnum};
use serde_json::{json, Value};

/// Default alias name.
pub const DEFAULT_ALIAS: &str = "ws";
/// Binary the alias points at.
pub const TARGET_BIN: &str = "bitefoundry-workstack";
/// First line of the managed profile block.
pub const BLOCK_START: &str = "# >>> bitefoundry workstack alias >>>";
/// Last line of the managed profile block.
pub const BLOCK_END: &str = "# <<< bitefoundry workstack alias <<<";

const POWERSHELL_PROFILE_FILE: &str = "Microsoft.PowerShell_profile.ps1";

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    #[value(alias = "pwsh")]
    Powershell,
    Zsh,
    Bash,
    Fish,
    Sh,
}

impl ShellKind {
    /// Detects the current shell from `$SHELL`, falling back to PowerShell on Windows and
    /// POSIX `sh` elsewhere.
    pub fn detect() -> Self {
        env::var("SHELL")
            .ok()
            .as_deref()
            .and_then(Self::from_shell_path)
            .unwrap_or(if cfg!(windows) {
                Self::Powershell
            } else {
                Self::Sh
            })
    }

    /// Maps a shell executable path or name (`/bin/zsh`, `pwsh.exe`) to a [`ShellKind`].
    pub fn from_shell_path(raw: &str) -> Option<Self> {
        let file = raw.trim().rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let stem = file.strip_suffix(".exe").unwrap_or(&file);
        match stem {
            "pwsh" | "powershell" => Some(Self::Powershell),
            "zsh" => Some(Self::Zsh),
            "bash" => Some(Self::Bash),
            "fish" => Some(Self::Fish),
            "sh" | "dash" | "ash" => Some(Self::Sh),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Powershell => "powershell",
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Fish => "fish",
            Self::Sh => "sh",
        }
    }

    /// Standard interactive profile file for this shell.
    pub fn default_profile(self) -> Result<PathBuf> {
        let home = dirs::home_dir()
            .context("could not determine your home directory; pass --profile <PATH>")?;
        let xdg_config = || env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        Ok(match self {
            Self::Powershell if cfg!(windows) => {
                let documents = dirs::document_dir().unwrap_or_else(|| home.join("Documents"));
                let edition = if find_on_path("pwsh").is_some() {
                    "PowerShell"
                } else {
                    "WindowsPowerShell"
                };
                documents.join(edition).join(POWERSHELL_PROFILE_FILE)
            }
            Self::Powershell => xdg_config()
                .join("powershell")
                .join(POWERSHELL_PROFILE_FILE),
            Self::Zsh => env_dir("ZDOTDIR")
                .unwrap_or_else(|| home.clone())
                .join(".zshrc"),
            Self::Bash => home.join(".bashrc"),
            Self::Fish => xdg_config().join("fish").join("config.fish"),
            Self::Sh => home.join(".profile"),
        })
    }

    fn reload_hint(self, profile: &Path) -> String {
        let path = profile.display();
        match self {
            Self::Powershell => format!(
                "Reload with: . '{path}'  (or open a new terminal; use --profile $PROFILE to target another profile)"
            ),
            Self::Sh => format!("Reload with: . '{path}'  (or open a new terminal)"),
            Self::Zsh | Self::Bash | Self::Fish => {
                format!("Reload with: source '{path}'  (or open a new terminal)")
            }
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum AliasCommand {
    /// Add (or update) the `ws` alias in your shell profile
    Install {
        /// Shell to configure (auto-detected when omitted)
        #[arg(long, value_enum)]
        shell: Option<ShellKind>,
        /// Profile file to edit (defaults to the shell's standard profile)
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Alias name
        #[arg(long, default_value = DEFAULT_ALIAS)]
        name: String,
        /// Install even if the alias name shadows an existing command on PATH
        #[arg(long)]
        force: bool,
        /// Show the planned change without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the managed alias block from your shell profile
    Uninstall {
        /// Shell to configure (auto-detected when omitted)
        #[arg(long, value_enum)]
        shell: Option<ShellKind>,
        /// Profile file to edit (defaults to the shell's standard profile)
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Show the planned change without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Show whether the alias is installed
    Status {
        /// Shell to inspect (auto-detected when omitted)
        #[arg(long, value_enum)]
        shell: Option<ShellKind>,
        /// Profile file to inspect (defaults to the shell's standard profile)
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Alias name
        #[arg(long, default_value = DEFAULT_ALIAS)]
        name: String,
    },
    /// Print the managed alias block for manual setup
    Snippet {
        /// Shell syntax to print (auto-detected when omitted)
        #[arg(long, value_enum)]
        shell: Option<ShellKind>,
        /// Alias name
        #[arg(long, default_value = DEFAULT_ALIAS)]
        name: String,
        /// Print even if the alias name shadows an existing command on PATH
        #[arg(long)]
        force: bool,
    },
}

/// Runs an `alias` subcommand, printing JSON with `json` and human-readable text otherwise.
pub fn run_alias_command(cmd: AliasCommand, json: bool) -> Result<()> {
    let (value, text) = match cmd {
        AliasCommand::Install {
            shell,
            profile,
            name,
            force,
            dry_run,
        } => install(shell, profile, &name, force, dry_run)?,
        AliasCommand::Uninstall {
            shell,
            profile,
            dry_run,
        } => uninstall(shell, profile, dry_run)?,
        AliasCommand::Status {
            shell,
            profile,
            name,
        } => status(shell, profile, &name)?,
        AliasCommand::Snippet { shell, name, force } => {
            validate_alias_name(&name)?;
            ensure_no_conflict(&name, force)?;
            let shell = shell.unwrap_or_else(ShellKind::detect);
            let block = managed_block(shell, &name);
            let value = json!({ "shell": shell.name(), "alias": name, "snippet": block });
            (value, block)
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!("{text}");
    }
    Ok(())
}

/// `(json, text)` result of one alias action.
type AliasOutcome = (Value, String);

fn install(
    shell: Option<ShellKind>,
    profile: Option<PathBuf>,
    name: &str,
    force: bool,
    dry_run: bool,
) -> Result<AliasOutcome> {
    validate_alias_name(name)?;
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let profile = resolve_profile(shell, profile)?;
    let current = read_profile(&profile)?;
    let updated = upsert_managed_block(&current, &alias_snippet(shell, name));
    let report = |changed: bool| {
        json!({
            "action": "install",
            "shell": shell.name(),
            "profile": profile.display().to_string(),
            "alias": name,
            "target": TARGET_BIN,
            "changed": changed,
            "dry_run": dry_run,
        })
    };
    if updated == current {
        let text = format!(
            "Alias `{name}` is already up to date in {}\n",
            profile.display()
        );
        return Ok((report(false), text));
    }
    ensure_no_conflict(name, force)?;
    if dry_run {
        let text = format!(
            "Would update {} ({}) with:\n\n{}\n",
            profile.display(),
            shell.name(),
            managed_block(shell, name)
        );
        return Ok((report(true), text));
    }
    write_atomic_config(&profile, updated.as_bytes())
        .with_context(|| format!("failed to write {}", profile.display()))?;
    let text = format!(
        "Installed alias `{name}` -> {TARGET_BIN} in {}\n{}\n",
        profile.display(),
        shell.reload_hint(&profile)
    );
    Ok((report(true), text))
}

fn uninstall(
    shell: Option<ShellKind>,
    profile: Option<PathBuf>,
    dry_run: bool,
) -> Result<AliasOutcome> {
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let profile = resolve_profile(shell, profile)?;
    let current = read_profile(&profile)?;
    let report = |removed: bool| {
        json!({
            "action": "uninstall",
            "shell": shell.name(),
            "profile": profile.display().to_string(),
            "removed": removed,
            "dry_run": dry_run,
        })
    };
    let Some(updated) = remove_managed_block(&current) else {
        let text = format!("No WorkStack alias block found in {}\n", profile.display());
        return Ok((report(false), text));
    };
    if dry_run {
        let text = format!(
            "Would remove the WorkStack alias block from {}\n",
            profile.display()
        );
        return Ok((report(true), text));
    }
    write_atomic_config(&profile, updated.as_bytes())
        .with_context(|| format!("failed to write {}", profile.display()))?;
    let text = format!(
        "Removed the WorkStack alias block from {}\n\
         Open a new terminal to drop the alias from your current session.\n",
        profile.display()
    );
    Ok((report(true), text))
}

fn status(shell: Option<ShellKind>, profile: Option<PathBuf>, name: &str) -> Result<AliasOutcome> {
    validate_alias_name(name)?;
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let profile = resolve_profile(shell, profile)?;
    let current = read_profile(&profile)?;
    let installed = find_block(&current).is_some();
    let state = if !installed {
        "not installed"
    } else if upsert_managed_block(&current, &alias_snippet(shell, name)) == current {
        "installed (up to date)"
    } else {
        "installed (differs; run `alias install` to update)"
    };
    let binary = find_on_path(TARGET_BIN);
    let shadowed_by = find_on_path(name);

    let mut text = format!(
        "shell:    {}\nprofile:  {}\nalias:    {name} -> {TARGET_BIN}\nstatus:   {state}\n",
        shell.name(),
        profile.display()
    );
    match &binary {
        Some(path) => text.push_str(&format!("binary:   {}\n", path.display())),
        None => text.push_str(&format!("binary:   {TARGET_BIN} not found on PATH\n")),
    }
    if let Some(path) = &shadowed_by {
        text.push_str(&format!(
            "note:     `{name}` also resolves to {} on PATH\n",
            path.display()
        ));
    }
    let value = json!({
        "shell": shell.name(),
        "profile": profile.display().to_string(),
        "alias": name,
        "target": TARGET_BIN,
        "installed": installed,
        "status": state,
        "binary": binary.map(|p| p.display().to_string()),
        "shadowed_by": shadowed_by.map(|p| p.display().to_string()),
    });
    Ok((value, text))
}

/// Shell-specific alias definition (without block markers).
pub fn alias_snippet(shell: ShellKind, name: &str) -> String {
    match shell {
        ShellKind::Powershell => format!("Set-Alias -Name {name} -Value {TARGET_BIN}"),
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Sh => {
            format!("alias {name}='{TARGET_BIN}'")
        }
        ShellKind::Fish => format!(
            "function {name} --wraps {TARGET_BIN} --description 'BiteFoundry WorkStack'\n    command {TARGET_BIN} $argv\nend"
        ),
    }
}

/// Full managed block (markers + snippet), `\n`-terminated.
pub fn managed_block(shell: ShellKind, name: &str) -> String {
    render_block(&alias_snippet(shell, name), "\n")
}

/// Inserts `snippet` as the managed block, replacing any existing block in place or appending
/// it after a blank separator line. Preserves the file's existing `\r\n` line endings.
pub fn upsert_managed_block(content: &str, snippet: &str) -> String {
    let eol = line_ending(content);
    let block = render_block(snippet, eol);
    if let Some((start, end)) = find_block(content) {
        return format!("{}{}{}", &content[..start], block, &content[end..]);
    }
    let mut out = String::with_capacity(content.len() + block.len() + 2 * eol.len());
    out.push_str(content);
    if !content.is_empty() {
        if !content.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol);
    }
    out.push_str(&block);
    out
}

/// Removes the managed block (and the blank separator line added on install when the block
/// sits at the end of the file). Returns `None` when no block is present.
pub fn remove_managed_block(content: &str) -> Option<String> {
    let (start, end) = find_block(content)?;
    let mut out = content[..start].to_string();
    let after = &content[end..];
    if after.is_empty() {
        for separator in ["\r\n\r\n", "\n\n"] {
            if out.ends_with(separator) {
                out.truncate(out.len() - separator.len() / 2);
                break;
            }
        }
    }
    out.push_str(after);
    Some(out)
}

/// Accepts `[A-Za-z0-9_-]{1,32}` not starting with `-` (safe to embed in every shell syntax).
pub fn validate_alias_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !valid {
        bail!(
            "invalid alias name '{name}': use 1-32 letters, digits, '-' or '_' (not starting with '-')"
        );
    }
    if name.eq_ignore_ascii_case(TARGET_BIN) {
        bail!("alias name '{name}' is the binary itself; choose a shorter name such as `{DEFAULT_ALIAS}`");
    }
    Ok(())
}

/// Byte range `[start, end)` of the managed block, covering whole lines.
fn find_block(content: &str) -> Option<(usize, usize)> {
    let marker = content.find(BLOCK_START)?;
    let start = content[..marker].rfind('\n').map_or(0, |i| i + 1);
    let end_marker = marker + content[marker..].find(BLOCK_END)?;
    let rest = &content[end_marker..];
    let end = end_marker + rest.find('\n').map_or(rest.len(), |i| i + 1);
    Some((start, end))
}

fn render_block(snippet: &str, eol: &str) -> String {
    let mut out = String::new();
    for line in std::iter::once(BLOCK_START)
        .chain(snippet.lines())
        .chain(std::iter::once(BLOCK_END))
    {
        out.push_str(line);
        out.push_str(eol);
    }
    out
}

fn line_ending(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn resolve_profile(shell: ShellKind, explicit: Option<PathBuf>) -> Result<PathBuf> {
    match explicit {
        Some(path) => Ok(path),
        None => shell.default_profile(),
    }
}

fn read_profile(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to read {} (profiles must be UTF-8 text; `alias snippet` prints the block for manual setup)",
                path.display()
            )
        }),
    }
}

fn ensure_no_conflict(name: &str, force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    if let Some(existing) = find_on_path(name) {
        bail!(
            "`{name}` already resolves to {}; pass --force to shadow it or choose another --name",
            existing.display()
        );
    }
    Ok(())
}

fn env_dir(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    } else {
        Vec::new()
    };
    env::split_paths(&path).find_map(|dir| {
        if extensions.is_empty() {
            let candidate = dir.join(program);
            is_executable(&candidate).then_some(candidate)
        } else {
            extensions
                .iter()
                .map(|ext| dir.join(format!("{program}{ext}")))
                .find(|candidate| candidate.is_file())
        }
    })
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
    use clap::Parser;

    use super::*;

    #[derive(Parser, Debug)]
    struct TestCli {
        #[command(subcommand)]
        cmd: AliasCommand,
    }

    #[test]
    fn snippets_cover_every_shell() {
        assert_eq!(
            alias_snippet(ShellKind::Powershell, "ws"),
            "Set-Alias -Name ws -Value bitefoundry-workstack"
        );
        for shell in [ShellKind::Zsh, ShellKind::Bash, ShellKind::Sh] {
            assert_eq!(
                alias_snippet(shell, "ws"),
                "alias ws='bitefoundry-workstack'"
            );
        }
        let fish = alias_snippet(ShellKind::Fish, "wk");
        assert!(fish.starts_with("function wk --wraps bitefoundry-workstack"));
        assert!(fish.contains("command bitefoundry-workstack $argv"));
        assert!(fish.ends_with("end"));
    }

    #[test]
    fn managed_block_is_wrapped_in_markers() {
        let block = managed_block(ShellKind::Bash, "ws");
        assert_eq!(
            block,
            format!("{BLOCK_START}\nalias ws='bitefoundry-workstack'\n{BLOCK_END}\n")
        );
        let fish = managed_block(ShellKind::Fish, "ws");
        assert!(fish.starts_with(BLOCK_START));
        assert!(fish.ends_with(&format!("end\n{BLOCK_END}\n")));
    }

    #[test]
    fn upsert_is_idempotent_and_replaces_in_place() {
        let original = "export PATH=\"$HOME/bin:$PATH\"\n";
        let once = upsert_managed_block(original, &alias_snippet(ShellKind::Zsh, "ws"));
        let twice = upsert_managed_block(&once, &alias_snippet(ShellKind::Zsh, "ws"));
        assert_eq!(once, twice);
        assert!(once.starts_with(original));
        assert_eq!(once.matches(BLOCK_START).count(), 1);

        let renamed = upsert_managed_block(&once, &alias_snippet(ShellKind::Zsh, "wk"));
        assert_eq!(renamed.matches(BLOCK_START).count(), 1);
        assert!(renamed.contains("alias wk='bitefoundry-workstack'"));
        assert!(!renamed.contains("alias ws="));
        assert!(renamed.starts_with(original));

        // Block in the middle of a profile keeps surrounding lines untouched.
        let middle = format!("a=1\n{}b=2\n", managed_block(ShellKind::Bash, "old"));
        let updated = upsert_managed_block(&middle, &alias_snippet(ShellKind::Bash, "ws"));
        assert_eq!(
            updated,
            format!("a=1\n{}b=2\n", managed_block(ShellKind::Bash, "ws"))
        );
    }

    #[test]
    fn remove_restores_original_profile() {
        for original in [
            "",
            "export A=1\n",
            "export A=1\n\n",
            "# trailing blank\n\n\n",
        ] {
            let installed = upsert_managed_block(original, &alias_snippet(ShellKind::Bash, "ws"));
            assert_eq!(remove_managed_block(&installed).as_deref(), Some(original));
        }
        assert_eq!(remove_managed_block("export A=1\n"), None);

        let middle = format!("a=1\n{}b=2\n", managed_block(ShellKind::Bash, "ws"));
        assert_eq!(remove_managed_block(&middle).as_deref(), Some("a=1\nb=2\n"));
    }

    #[test]
    fn crlf_profiles_keep_crlf_line_endings() {
        let original = "Import-Module posh-git\r\n";
        let installed = upsert_managed_block(original, &alias_snippet(ShellKind::Powershell, "ws"));
        assert!(installed.contains("Set-Alias -Name ws -Value bitefoundry-workstack\r\n"));
        assert_eq!(
            installed.matches('\n').count(),
            installed.matches("\r\n").count()
        );
        assert_eq!(remove_managed_block(&installed).as_deref(), Some(original));
    }

    #[test]
    fn alias_names_are_validated() {
        for ok in ["ws", "w-s_2", "WS"] {
            assert!(validate_alias_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-ws",
            "w s",
            "ws;rm",
            "ws'",
            "$(x)",
            "bitefoundry-workstack",
        ] {
            assert!(validate_alias_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn shell_kind_from_path() {
        assert_eq!(ShellKind::from_shell_path("/bin/zsh"), Some(ShellKind::Zsh));
        assert_eq!(
            ShellKind::from_shell_path("/usr/bin/bash"),
            Some(ShellKind::Bash)
        );
        assert_eq!(
            ShellKind::from_shell_path("/usr/local/bin/fish"),
            Some(ShellKind::Fish)
        );
        assert_eq!(ShellKind::from_shell_path("/bin/dash"), Some(ShellKind::Sh));
        assert_eq!(
            ShellKind::from_shell_path(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            Some(ShellKind::Powershell)
        );
        assert_eq!(ShellKind::from_shell_path("/bin/tcsh"), None);
    }

    #[test]
    fn clap_parses_alias_subcommands() {
        let cli =
            TestCli::try_parse_from(["x", "install", "--shell", "pwsh", "--dry-run"]).unwrap();
        match cli.cmd {
            AliasCommand::Install {
                shell,
                name,
                force,
                dry_run,
                profile,
            } => {
                assert_eq!(shell, Some(ShellKind::Powershell));
                assert_eq!(name, DEFAULT_ALIAS);
                assert!(!force);
                assert!(dry_run);
                assert!(profile.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }

        let cli =
            TestCli::try_parse_from(["x", "snippet", "--shell", "fish", "--name", "wk"]).unwrap();
        assert!(matches!(
            cli.cmd,
            AliasCommand::Snippet { shell: Some(ShellKind::Fish), ref name, force: false } if name == "wk"
        ));
        assert!(TestCli::try_parse_from(["x", "install", "--shell", "tcsh"]).is_err());
    }

    #[test]
    fn install_and_uninstall_round_trip_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join(".bashrc");
        let original = "export EDITOR=vim\n";
        fs::write(&profile, original).unwrap();

        let install_cmd = || AliasCommand::Install {
            shell: Some(ShellKind::Bash),
            profile: Some(profile.clone()),
            name: DEFAULT_ALIAS.to_string(),
            force: true,
            dry_run: false,
        };

        run_alias_command(install_cmd(), false).unwrap();
        let installed = fs::read_to_string(&profile).unwrap();
        assert!(installed.contains("alias ws='bitefoundry-workstack'"));

        run_alias_command(install_cmd(), true).unwrap();
        assert_eq!(fs::read_to_string(&profile).unwrap(), installed);

        let (again, _) = install(
            Some(ShellKind::Bash),
            Some(profile.clone()),
            DEFAULT_ALIAS,
            true,
            false,
        )
        .unwrap();
        assert_eq!(again["changed"], false);
        let (state, _) =
            status(Some(ShellKind::Bash), Some(profile.clone()), DEFAULT_ALIAS).unwrap();
        assert_eq!(state["installed"], true);
        assert_eq!(state["status"], "installed (up to date)");

        run_alias_command(
            AliasCommand::Uninstall {
                shell: Some(ShellKind::Bash),
                profile: Some(profile.clone()),
                dry_run: true,
            },
            false,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&profile).unwrap(), installed);

        let (removed, _) = uninstall(Some(ShellKind::Bash), Some(profile.clone()), false).unwrap();
        assert_eq!(removed["removed"], true);
        assert_eq!(fs::read_to_string(&profile).unwrap(), original);
        let (nothing, _) = uninstall(Some(ShellKind::Bash), Some(profile.clone()), false).unwrap();
        assert_eq!(nothing["removed"], false);

        let fresh = dir.path().join("nested").join("config.fish");
        run_alias_command(
            AliasCommand::Install {
                shell: Some(ShellKind::Fish),
                profile: Some(fresh.clone()),
                name: "wk".to_string(),
                force: true,
                dry_run: true,
            },
            false,
        )
        .unwrap();
        assert!(!fresh.exists());
    }
}
