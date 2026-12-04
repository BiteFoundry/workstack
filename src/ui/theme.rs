//! Emerald `#34D399` brand theme resolution and WorkStack-specific semantic styles.
//!
//! Every palette comes from `bitefoundry-theme`: the default is `editorial-dark` with the
//! [`EMERALD_BRAND`] accent overlaid via [`SemanticStyles::with_brand_accent`], `NO_COLOR`
//! is honoured through [`resolve_named_theme`], and drop-in `.toml` themes work unchanged.

use std::ops::Deref;
use std::path::Path;

use bitefoundry_html::HtmlTheme;
use bitefoundry_theme::{
    builtin_theme, detect_terminal_tier, editorial_dark, no_color, normalize_theme_id,
    resolve_named_theme, resolve_named_theme_with_no_color, BrandAccent, NamedThemeResolution,
    SemanticStyles, TerminalColorTier, ThemeTokens,
};
use ratatui::style::{Color, Modifier, Style};

use crate::models::{InboxStatus, Priority, TaskStatus};

/// Theme id used when neither `--theme` nor the saved config names a theme.
pub const DEFAULT_THEME_ID: &str = "editorial-dark";
/// Theme id resolved for `--theme auto` and first runs: OSC 11 picks light or dark.
pub const AUTO_THEME_ID: &str = "editorial-auto";

/// WorkStack Emerald brand: `#34D399` on dark surfaces, `#059669` on light surfaces.
pub const EMERALD_BRAND: BrandAccent = BrandAccent {
    // Primary emerald (Tailwind emerald-600 / emerald-400).
    primary_light: Color::Rgb(5, 150, 105),
    primary_dark: Color::Rgb(52, 211, 153),
    // Secondary teal (teal-600 / teal-400).
    secondary_light: Color::Rgb(13, 148, 136),
    secondary_dark: Color::Rgb(45, 212, 191),
    // Tertiary deep/soft emerald (emerald-700 / emerald-300).
    tertiary_light: Color::Rgb(4, 120, 87),
    tertiary_dark: Color::Rgb(110, 231, 183),
    // Soft resting pills (emerald-800 on emerald-100 / emerald-200 on emerald-900).
    pill_fg_light: Color::Rgb(6, 95, 70),
    pill_bg_light: Color::Rgb(209, 250, 229),
    pill_fg_dark: Color::Rgb(167, 243, 208),
    pill_bg_dark: Color::Rgb(6, 78, 59),
    // Solid hovered pills.
    pill_hover_fg_light: Color::Rgb(255, 255, 255),
    pill_hover_bg_light: Color::Rgb(5, 150, 105),
    pill_hover_fg_dark: Color::Rgb(2, 44, 34),
    pill_hover_bg_dark: Color::Rgb(52, 211, 153),
    // Emerald-tinted row selection.
    selected_fg_light: Color::Rgb(6, 78, 59),
    selected_bg_light: Color::Rgb(236, 253, 245),
    selected_fg_dark: Color::Rgb(236, 253, 245),
    selected_bg_dark: Color::Rgb(6, 60, 46),
};

/// Active WorkStack theme: shared semantic styles plus the id shown in the Theme Picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub styles: SemanticStyles,
    pub theme_id: String,
}

impl Deref for Theme {
    type Target = SemanticStyles;

    fn deref(&self) -> &SemanticStyles {
        &self.styles
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_tokens(&editorial_dark(), DEFAULT_THEME_ID)
    }
}

impl Theme {
    /// Resolves the startup theme with canonical BiteFoundry precedence
    /// (`NO_COLOR` > `--theme` > saved config > Emerald `editorial-auto`, which probes the
    /// terminal background so light terminals never get white-on-white text).
    pub fn resolve(
        theme_name: Option<&str>,
        cli_override: Option<&str>,
        config_dir: &Path,
    ) -> Self {
        let tier = detect_terminal_tier();
        match resolve_named_theme(cli_override, theme_name, config_dir) {
            NamedThemeResolution::NoColor => Self::from_tokens(&no_color(), "no-color"),
            NamedThemeResolution::Resolved(tokens) => {
                // Name the candidate that actually resolved: an unknown `--theme` falls back to
                // the saved theme and must not keep the bad name.
                let cli_resolves = cli_override.is_some_and(|cli| {
                    matches!(
                        resolve_named_theme_with_no_color(Some(cli), None, config_dir, false),
                        NamedThemeResolution::Resolved(_)
                    )
                });
                let id = if cli_resolves {
                    cli_override
                } else {
                    theme_name
                }
                .map(normalize_theme_id)
                .unwrap_or_else(|| DEFAULT_THEME_ID.to_string());
                Self::from_tokens(&tokens, id).adapt_to_terminal(tier)
            }
            NamedThemeResolution::Auto | NamedThemeResolution::Unresolved => {
                Self::auto().adapt_to_terminal(tier)
            }
        }
    }

    /// `editorial-auto` (light or dark from the terminal background), else `editorial-dark`.
    fn auto() -> Self {
        builtin_theme(AUTO_THEME_ID).map_or_else(Self::default, |tokens| {
            Self::from_tokens(&tokens, AUTO_THEME_ID)
        })
    }

    /// Builds a theme from raw tokens, overlaying the Emerald brand on neutral presets.
    pub fn from_tokens(tokens: &ThemeTokens, id: impl Into<String>) -> Self {
        Self {
            styles: SemanticStyles::with_brand_accent(tokens.clone(), EMERALD_BRAND),
            theme_id: id.into(),
        }
    }

    /// Quantizes the palette for 256/16-colour terminals (no-op on truecolor).
    #[must_use]
    pub fn adapt_to_terminal(self, tier: TerminalColorTier) -> Self {
        if matches!(tier, TerminalColorTier::TrueColor) {
            return self;
        }
        Self {
            styles: self.styles.adapt_to_tier(tier),
            theme_id: self.theme_id,
        }
    }

    /// Maps the active palette onto `bitefoundry-html`'s Markdown renderer theme.
    pub fn to_html_theme(&self) -> HtmlTheme {
        let t = self.styles.tokens();
        if t.no_color {
            return HtmlTheme {
                text: Color::Reset,
                muted: Color::Reset,
                heading: Color::Reset,
                accent: Color::Reset,
                link: Color::Reset,
                code_fg: Color::Reset,
                code_bg: Color::Reset,
                quote_border: Color::Reset,
                border: Color::Reset,
                control_fg: Color::Reset,
                control_bg: Color::Reset,
                focus_fg: Color::Reset,
                focus_bg: Color::Reset,
                raw_tag: Color::Reset,
                raw_attr: Color::Reset,
            };
        }
        HtmlTheme {
            text: t.fg_primary,
            muted: t.fg_muted,
            heading: self.brand(),
            accent: t.accent,
            link: t.info,
            code_fg: t.code_fg,
            code_bg: t.bg_code,
            quote_border: t.border,
            border: t.border,
            control_fg: t.fg_primary,
            control_bg: t.bg_elevated,
            focus_fg: t.selection_fg,
            focus_bg: t.selection_bg,
            raw_tag: t.accent,
            raw_attr: t.warning,
        }
    }

    /// The brand accent: Emerald on neutral presets, the curated theme's own accent otherwise,
    /// already quantized for 256/16-colour terminals.
    pub fn brand(&self) -> Color {
        let t = self.styles.tokens();
        if t.no_color {
            Color::Reset
        } else {
            t.accent
        }
    }

    /// Foreground-only style that degrades to the terminal default under `NO_COLOR`.
    pub fn fg(&self, color: Color) -> Style {
        if self.styles.tokens().no_color {
            Style::default()
        } else {
            Style::default().fg(color)
        }
    }

    /// Bold Emerald text (logo, active markers, progress fill).
    pub fn brand_style(&self) -> Style {
        self.fg(self.brand()).add_modifier(Modifier::BOLD)
    }

    /// Emerald pill used for the `DEMO` mode badge and active chips.
    pub fn brand_pill(&self, hovered: bool) -> Style {
        self.styles
            .brand_pill_style(hovered)
            .add_modifier(Modifier::BOLD)
    }

    /// `P0` error · `P1` warning · `P2` Emerald accent · `P3` muted.
    pub fn priority_color(&self, priority: Priority) -> Color {
        let t = self.styles.tokens();
        match priority {
            Priority::P0 => t.error,
            Priority::P1 => t.warning,
            Priority::P2 => self.brand(),
            Priority::P3 => t.fg_muted,
        }
    }

    /// Priority badge style (bold for `P0`/`P1` so it survives `NO_COLOR`).
    pub fn priority_style(&self, priority: Priority) -> Style {
        let style = self.fg(self.priority_color(priority));
        match priority {
            Priority::P0 | Priority::P1 => style.add_modifier(Modifier::BOLD),
            Priority::P2 | Priority::P3 => style,
        }
    }

    pub fn task_status_color(&self, status: TaskStatus) -> Color {
        let t = self.styles.tokens();
        match status {
            TaskStatus::Open => t.fg_secondary,
            TaskStatus::Started => t.info,
            TaskStatus::Done => t.success,
            TaskStatus::Dropped => t.fg_subtle,
        }
    }

    pub fn task_status_style(&self, status: TaskStatus) -> Style {
        let style = self.fg(self.task_status_color(status));
        match status {
            TaskStatus::Started => style.add_modifier(Modifier::BOLD),
            TaskStatus::Dropped => style.add_modifier(Modifier::CROSSED_OUT),
            TaskStatus::Open | TaskStatus::Done => style,
        }
    }

    pub fn inbox_status_style(&self, status: InboxStatus) -> Style {
        let t = self.styles.tokens();
        match status {
            InboxStatus::Inbox => self.fg(self.brand()),
            InboxStatus::Linked => self.fg(t.info),
            InboxStatus::Converted => self.fg(t.success),
            InboxStatus::Dismissed => self.fg(t.fg_subtle),
        }
    }

    /// Progress-bar fill colour: success ≥ 70%, Emerald ≥ 40%, warning below.
    pub fn progress_style(&self, pct: u8) -> Style {
        let t = self.styles.tokens();
        let color = if pct >= 70 {
            t.success
        } else if pct >= 40 {
            self.brand()
        } else {
            t.warning
        };
        self.fg(color)
    }

    /// True when tonal background surfaces can separate panes without hard box-drawing lines.
    pub fn supports_tonal_surfaces(&self) -> bool {
        let t = self.styles.tokens();
        !t.no_color && !t.ansi16_only
    }

    /// Calibrated subtle surface fill for the sidebar rail and inspector drawer.
    ///
    /// On opaque themes (`tokyo-night`, `catppuccin`, …) uses the theme's `bg_sidebar`;
    /// on hybrid transparent presets (`editorial-dark`/`editorial-light`), lays down a soft
    /// tinted surface while `bg_canvas` stays transparent for terminal Acrylic.
    pub fn sidebar_bg(&self) -> Color {
        let t = self.styles.tokens();
        if !self.supports_tonal_surfaces() {
            Color::Reset
        } else if t.bg_sidebar != Color::Reset {
            t.bg_sidebar
        } else if t.is_light {
            Color::Rgb(243, 244, 247)
        } else {
            Color::Rgb(22, 24, 29)
        }
    }

    /// Calibrated surface fill for the flat top header bar and bottom status bar.
    pub fn bar_bg(&self) -> Color {
        let t = self.styles.tokens();
        if !self.supports_tonal_surfaces() {
            Color::Reset
        } else if t.bg_header != Color::Reset {
            t.bg_header
        } else if t.is_light {
            Color::Rgb(236, 238, 243)
        } else {
            Color::Rgb(28, 30, 37)
        }
    }

    /// Calibrated surface fill for floating modals, action pills, and toast cards.
    pub fn elevated_bg(&self) -> Color {
        let t = self.styles.tokens();
        if !self.supports_tonal_surfaces() {
            Color::Reset
        } else if t.bg_elevated != Color::Reset {
            t.bg_elevated
        } else if t.is_light {
            Color::Rgb(246, 247, 250)
        } else {
            Color::Rgb(35, 38, 46)
        }
    }

    pub fn surface_sidebar(&self) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            Style::default()
        } else {
            Style::default().bg(self.sidebar_bg()).fg(t.fg_primary)
        }
    }

    pub fn surface_bar(&self) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            Style::default()
        } else {
            Style::default().bg(self.bar_bg()).fg(t.fg_primary)
        }
    }

    pub fn surface_elevated(&self) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            Style::default()
        } else {
            Style::default().bg(self.elevated_bg()).fg(t.fg_primary)
        }
    }

    /// Subtle raised surface pill (replaces `[key label]` ASCII brackets).
    pub fn pill_surface(&self, hovered: bool) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            return if hovered {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default().add_modifier(Modifier::UNDERLINED)
            };
        }
        if hovered {
            self.brand_pill(true)
        } else if self.supports_tonal_surfaces() {
            Style::default().fg(t.fg_primary).bg(self.elevated_bg())
        } else {
            Style::default().fg(t.fg_primary).bg(t.bg_selected)
        }
    }

    /// Keycap style inside a surface pill or flat status bar.
    pub fn keycap_pill(&self, hovered: bool) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            return Style::default().add_modifier(if hovered {
                Modifier::REVERSED | Modifier::BOLD
            } else {
                Modifier::BOLD
            });
        }
        if hovered {
            self.brand_pill(true)
        } else if self.supports_tonal_surfaces() {
            Style::default()
                .fg(self.brand())
                .bg(self.elevated_bg())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.brand())
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Muted foreground painted over a surface pill background.
    pub fn pill_label(&self, hovered: bool) -> Style {
        let t = self.styles.tokens();
        if t.no_color {
            return if hovered {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
        }
        if hovered {
            self.brand_pill(true)
        } else if self.supports_tonal_surfaces() {
            Style::default().fg(t.fg_secondary).bg(self.elevated_bg())
        } else {
            Style::default().fg(t.fg_secondary)
        }
    }

    /// Softened backdrop scrim `(fg, bg)` painted over underlying cells when a modal floats above.
    pub fn scrim_colors(&self) -> Option<(Color, Color)> {
        let t = self.styles.tokens();
        if !self.supports_tonal_surfaces() {
            return None;
        }
        if t.is_light {
            Some((Color::Rgb(168, 172, 180), Color::Rgb(224, 226, 232)))
        } else {
            Some((Color::Rgb(62, 66, 76), Color::Rgb(13, 14, 18)))
        }
    }

    /// Curated muted brand dot colour for each BiteFoundry app (replaces jarring OS colour emojis
    /// in sidebar/chip chrome with crisp monochrome-aligned coloured dots).
    pub fn app_dot_color(&self, plugin_id: &str) -> Color {
        let t = self.styles.tokens();
        if t.no_color {
            return Color::Reset;
        }
        let light = t.is_light;
        match plugin_id {
            "outlook" => {
                if light {
                    Color::Rgb(2, 132, 199)
                } else {
                    Color::Rgb(56, 189, 248)
                }
            }
            "teams" => {
                if light {
                    Color::Rgb(79, 70, 229)
                } else {
                    Color::Rgb(129, 140, 248)
                }
            }
            "linear" => {
                if light {
                    Color::Rgb(124, 58, 237)
                } else {
                    Color::Rgb(167, 139, 250)
                }
            }
            "atlassian" => {
                if light {
                    Color::Rgb(37, 99, 235)
                } else {
                    Color::Rgb(96, 165, 250)
                }
            }
            "obsidian" => {
                if light {
                    Color::Rgb(147, 51, 234)
                } else {
                    Color::Rgb(192, 132, 252)
                }
            }
            "notion" => t.fg_secondary,
            "gdocs" => {
                if light {
                    Color::Rgb(29, 78, 216)
                } else {
                    Color::Rgb(96, 165, 250)
                }
            }
            "onenote" => {
                if light {
                    Color::Rgb(126, 34, 206)
                } else {
                    Color::Rgb(216, 180, 254)
                }
            }
            "sharepoint" => {
                if light {
                    Color::Rgb(13, 148, 136)
                } else {
                    Color::Rgb(45, 212, 191)
                }
            }
            _ => self.brand(),
        }
    }
}

/// Status glyph for task rows (`○ ◐ ● ⊘`, or ASCII `[ ] [~] [x] [-]`).
pub const fn status_glyph(status: TaskStatus, ascii: bool) -> &'static str {
    match (status, ascii) {
        (TaskStatus::Open, false) => "○",
        (TaskStatus::Started, false) => "◐",
        (TaskStatus::Done, false) => "●",
        (TaskStatus::Dropped, false) => "⊘",
        (TaskStatus::Open, true) => "[ ]",
        (TaskStatus::Started, true) => "[~]",
        (TaskStatus::Done, true) => "[x]",
        (TaskStatus::Dropped, true) => "[-]",
    }
}

/// Renders a compact progress bar such as `████░░` (or `####--` in ASCII mode).
pub fn progress_bar(pct: u8, width: usize, ascii: bool) -> String {
    let pct = usize::from(pct.min(100));
    let filled = (pct * width + 50) / 100;
    let (on, off) = if ascii { ("#", "-") } else { ("█", "░") };
    let mut bar = on.repeat(filled.min(width));
    bar.push_str(&off.repeat(width.saturating_sub(filled)));
    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emerald_brand_matches_spec() {
        assert_eq!(EMERALD_BRAND.primary(false), Color::Rgb(52, 211, 153));
        assert_eq!(EMERALD_BRAND.primary(true), Color::Rgb(5, 150, 105));
    }

    #[test]
    fn default_theme_carries_emerald_identity() {
        let theme = Theme::default();
        assert_eq!(theme.theme_id, DEFAULT_THEME_ID);
        assert_eq!(theme.brand(), Color::Rgb(52, 211, 153));
        let html = theme.to_html_theme();
        assert_eq!(html.heading, Color::Rgb(52, 211, 153));
    }

    #[test]
    fn unknown_cli_theme_keeps_the_saved_theme_id() {
        let dir = std::env::temp_dir();
        let theme = Theme::resolve(Some("Nord"), Some("no-such-theme"), &dir);
        if !theme.tokens().no_color {
            assert_eq!(theme.theme_id, "nord");
        }
    }

    #[test]
    fn explicit_auto_resolves_editorial_auto() {
        let dir = std::env::temp_dir();
        let theme = Theme::resolve(Some("auto"), None, &dir);
        if !theme.tokens().no_color {
            assert_eq!(theme.theme_id, AUTO_THEME_ID);
        }
    }

    #[test]
    fn progress_bar_rounds_cleanly() {
        assert_eq!(progress_bar(65, 6, false), "████░░");
        assert_eq!(progress_bar(0, 4, true), "----");
        assert_eq!(progress_bar(100, 4, true), "####");
    }
}
