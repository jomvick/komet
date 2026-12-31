//! UI settings persisted to a small JSON file in the data dir — pane widths and
//! collapse flags (komet persisted the same set in localStorage).
//!
//! Loaded once at boot; saved debounced by the shell ([`SAVE_DEBOUNCE_MS`]).
//! Corrupt or missing files fall back to defaults; loaded values are clamped so a
//! hand-edited file can't wedge the layout.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

fn default_project_tree_expanded() -> bool {
    true
}

fn default_threads_expanded() -> bool {
    true
}

/// Language used by Komet's interface. Missing settings follow the system
/// language once, then the chosen value is persisted with the other UI prefs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[serde(rename = "en")]
    English,
    #[serde(rename = "fr")]
    French,
}

impl Language {
    pub fn system() -> Self {
        let language = std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LC_MESSAGES"))
            .or_else(|_| std::env::var("LANG"))
            .unwrap_or_default();
        Self::from_locale(&language)
    }

    pub fn from_locale(language: &str) -> Self {
        if language.split(['_', '-', '.']).next() == Some("fr") {
            Self::French
        } else {
            Self::English
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::French => "Français",
        }
    }

    pub const fn text(self, english: &'static str, french: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::French => french,
        }
    }
}

impl Default for Language {
    fn default() -> Self {
        Self::system()
    }
}

/// Last visited location per device (waku parity: `navigation-memory.ts`).
/// Persisted in `ui-settings.json` as `lastSessionByDevice`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RememberedNavigation {
    Session {
        id: String,
    },
    NewTask {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
    },
}

pub mod appearance;
pub mod archived;
pub mod automations;
pub mod browser;
pub mod composer;
pub mod devices;
pub mod extensions;
pub mod files;
pub mod general;
pub mod integrations;
pub mod memory;
pub mod notifications;
pub mod orchestrator;
pub mod prompts;
pub mod providers;
pub mod security;
pub mod shortcuts;
pub mod sync;
pub mod usage;
pub mod vault;
pub mod voice;
pub mod wallpaper;
pub mod widgets;

pub const FILES_AUTOSAVE_DELAY_DEFAULT_MS: u64 = 1_000;
pub const FILES_AUTOSAVE_DELAY_MIN_MS: u64 = 250;
pub const FILES_AUTOSAVE_DELAY_MAX_MS: u64 = 10_000;

pub const FILES_EDITOR_FONT_SIZE_DEFAULT: f32 = 13.0;
pub const FILES_EDITOR_FONT_SIZE_MIN: f32 = 10.0;
pub const FILES_EDITOR_FONT_SIZE_MAX: f32 = 24.0;

/// Sidebar drag-resize bounds (px).
pub const SIDEBAR_MIN: f32 = 208.0;
pub const SIDEBAR_MAX: f32 = 400.0;
pub const SIDEBAR_DEFAULT: f32 = 256.0;

/// Right ("Changes") pane drag-resize bounds (px).
pub const RIGHT_PANE_MIN: f32 = 360.0;
pub const RIGHT_PANE_MAX: f32 = 2400.0;
pub const RIGHT_PANE_DEFAULT: f32 = 520.0;

/// Terminal panel height bounds: 160px … 55% of the viewport (§1.10). The
/// viewport-relative cap applies at runtime; the absolute cap here only heals
/// hand-edited files.
pub const TERMINAL_MIN_HEIGHT: f32 = 160.0;
pub const TERMINAL_MAX_VH: f32 = 0.55;
pub const TERMINAL_ABS_MAX_HEIGHT: f32 = 2000.0;
pub const TERMINAL_DEFAULT_HEIGHT: f32 = 280.0;

/// Terminal grid font size (px) — Ctrl+= / Ctrl+- / Ctrl+0 zoom it live.
/// The line height follows at the shipped 18/13 ratio (see `line_height_for`
/// in the terminal view), so one knob moves the whole grid consistently.
pub const TERMINAL_FONT_SIZE_DEFAULT: f32 = 13.0;
pub const TERMINAL_FONT_SIZE_MIN: f32 = 9.0;
pub const TERMINAL_FONT_SIZE_MAX: f32 = 28.0;

/// Scrollback capacity per terminal tab (lines). `alacritty_terminal` fixes
/// this when the grid is built, so a change applies to *newly opened* tabs.
pub const TERMINAL_SCROLLBACK_DEFAULT: u32 = 10_000;
pub const TERMINAL_SCROLLBACK_MIN: u32 = 256;
pub const TERMINAL_SCROLLBACK_MAX: u32 = 200_000;

/// Debounce for settings writes after a drag/toggle.
pub const SAVE_DEBOUNCE_MS: u64 = 400;

const FILE_NAME: &str = "ui-settings.json";

/// A hand-edited or newer-build `backgroundEffect` must not reset every other
/// preference (widths, keymap): an unreadable effect falls back to `None`.
fn lenient_effect<'de, D>(deserializer: D) -> Result<wallpaper::BackgroundEffect, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Original Komet palettes organized around familiar editor-theme moods.
/// Labels are references for discovery; every Komet palette is authored here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemePreset {
    #[default]
    Komet,
    TokyoNight,
    Catppuccin,
    CatppuccinLight,
    Dracula,
    Gruvbox,
}

impl ThemePreset {
    pub const ALL: [Self; 6] = [
        Self::Komet,
        Self::TokyoNight,
        Self::Catppuccin,
        Self::CatppuccinLight,
        Self::Dracula,
        Self::Gruvbox,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Komet => "Komet",
            Self::TokyoNight => "Tokyo Night",
            Self::Catppuccin => "Catppuccin",
            Self::CatppuccinLight => "Catppuccin Light",
            Self::Dracula => "Dracula",
            Self::Gruvbox => "Gruvbox",
        }
    }
}

/// A look the user saved from the current palette family and wallpaper, shown
/// next to the built-in presets.
///
/// The image is copied under `{data_dir}/themes/` and this theme owns that copy,
/// so replacing or removing the live wallpaper never blanks a saved theme.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomTheme {
    pub name: String,
    pub preset: ThemePreset,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_path: Option<String>,
    #[serde(default)]
    pub wallpaper_scope: wallpaper::WallpaperScope,
}

fn lenient_theme_preset<'de, D>(deserializer: D) -> Result<ThemePreset, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiSettings {
    /// Persisted UI language (`en` / `fr`); absent values detect the OS locale.
    pub language: Language,
    pub sidebar_width: f32,
    pub sidebar_collapsed: bool,
    /// Legacy: the grouped-by-project toggle predates spaces (which group by
    /// folder inherently). Kept for file compatibility; no longer read.
    pub sidebar_grouped: bool,
    /// The last selected space — restored on boot when the row still exists;
    /// also the new-tab default when the sidebar filter is "All".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_space_id: Option<String>,
    /// Last navigation per device (device id -> session or new-task).
    /// Pruned against existing chats/spaces like `open_tabs` (see `Shell::prune_remembered_navigation`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub last_session_by_device: HashMap<String, RememberedNavigation>,
    /// Open session tabs in visual order (drag-reorder edits in place).
    /// Device-local: a tab is a local viewport onto the synced session list —
    /// closing one never archives the session. Ids of archived/deleted chats
    /// are pruned against the doc ([`Shell::sync_open_tabs`]). `None` = file
    /// written by a pre-tabs build; seeded once from the last space's sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_tabs: Option<Vec<String>>,
    /// Sidebar session filter: a space id, or `None` for the Project tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_filter: Option<String>,
    /// The standing project filter of every workspace the user visited
    /// (workspace id -> space id). `space_filter` is the live value for the
    /// ACTIVE workspace; this map is what makes leaving and re-entering a
    /// workspace restore its own pick instead of the other one's — a filter
    /// pointing at a project that only exists on another machine would
    /// otherwise hide every row here.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub space_filters: HashMap<String, String>,
    /// The workspace the sidebar was showing (device id), restored once that
    /// device is paired and reachable again. `None`/`"local"` = this computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
    /// Legacy: per-space tab order, from when tabs were the selected space's
    /// non-archived sessions. Kept for file compatibility; no longer read.
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub tab_order: std::collections::HashMap<String, Vec<String>>,
    /// Legacy: manual sidebar space order, from when spaces were a sidebar
    /// list. Kept for file compatibility; no longer read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub space_order: Vec<String>,
    /// "All projects" folders the user expanded, by space id. Absent =
    /// collapsed (the default on first launch); pruned against existing
    /// spaces like the remembered-navigation map.
    #[serde(default, skip_serializing_if = "std::collections::HashSet::is_empty")]
    pub expanded_spaces: std::collections::HashSet<String>,
    /// Sessions whose subagent rows are hidden in the sidebar, by chat id.
    /// The double-click on a session row toggles membership; the choice
    /// survives reopening the app. Pruned with the chats.
    #[serde(default, skip_serializing_if = "std::collections::HashSet::is_empty")]
    pub collapsed_subagents: std::collections::HashSet<String>,
    /// Whether the "Project" parent in the grouped sidebar shows its space
    /// folders. Defaults to expanded for settings files written before it
    /// existed.
    #[serde(default = "default_project_tree_expanded")]
    pub project_tree_expanded: bool,
    /// Whether the project-independent Threads section shows its sessions.
    #[serde(default = "default_threads_expanded")]
    pub threads_expanded: bool,
    /// Session notification chimes (done / awaiting-input). `KOMET_DISABLE_SOUND`
    /// overrides.
    pub sound_enabled: bool,
    /// Reduce interface animations; the operating system's accessibility
    /// preference is also respected.
    pub reduce_motion: bool,
    /// Desktop banner notifications on the same transitions.
    /// `KOMET_DISABLE_NOTIFICATIONS` overrides.
    pub notifications_enabled: bool,
    /// Suppress the banner while a Komet window is focused (the chime covers
    /// the foreground case).
    pub notifications_background_only: bool,
    /// Local speech recognition model selected for composer dictation.
    #[serde(deserialize_with = "lenient_voice_model")]
    pub voice_model: crate::voice::VoiceModel,
    pub right_pane_width: f32,
    /// Legacy: panel *open* flags are session-scoped in-memory state now
    /// (`shell::SessionPanels`, komet `sessionPanels` parity). Kept for file
    /// compatibility; no longer read or written by the shell.
    pub right_pane_open: bool,
    pub terminal_height: f32,
    /// Legacy — see [`Self::right_pane_open`].
    pub terminal_open: bool,
    /// Terminal grid font size (px); the line height derives from it.
    pub terminal_font_size: f32,
    /// Scrollback lines kept per terminal tab. Applied when a tab's emulator
    /// is built — a running tab keeps its current capacity until reopened.
    pub terminal_scrollback_lines: u32,
    /// Customizable shortcut combos (feature-inventory §1.4).
    pub keymap: KeymapConfig,
    /// Light/dark preference. Defaults to following the OS.
    #[serde(deserialize_with = "deserialize_appearance")]
    pub appearance: crate::appearance::AppearanceMode,
    /// Curated color-family preset, independent from light/dark mode.
    #[serde(deserialize_with = "lenient_theme_preset")]
    pub theme_preset: ThemePreset,
    /// Looks saved from the current palette family and wallpaper.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_themes: Vec<CustomTheme>,
    /// Name of the saved theme currently applied, for the picker's selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_custom_theme: Option<String>,
    /// Local image painted behind translucent app surfaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper_path: Option<String>,
    /// Where the wallpaper is painted: whole window or main panel.
    pub wallpaper_scope: wallpaper::WallpaperScope,
    /// Opacity of the tint laid over a wallpaper in the main panel.
    pub wallpaper_panel_opacity: f32,
    /// What is painted over the wallpaper: the image itself or an ASCII pass.
    #[serde(default, deserialize_with = "lenient_effect")]
    pub background_effect: wallpaper::BackgroundEffect,
    /// Idle time before an edited workspace file is saved automatically.
    pub files_autosave_delay_ms: u64,
    /// Wrap long lines in workspace file editors and previews.
    pub files_word_wrap: bool,
    /// Font size used by editable workspace-file buffers.
    pub files_editor_font_size: f32,
    /// Include hidden and ignored entries in workspace file trees.
    pub files_show_all: bool,
    /// Agents shown on Settings › Usage (harness slugs). Starts with the
    /// providers whose quotas Komet can read.
    #[serde(default = "default_usage_agents")]
    pub usage_agents: Vec<String>,
    /// Réglages du navigateur intégré (Settings → Browser).
    #[serde(default)]
    pub browser: BrowserPrefs,
    /// Device-local planner/executor defaults; disabled for existing installs.
    #[serde(default)]
    pub orchestrator: orchestrator::OrchestratorPrefs,
    /// Whether the first-run onboarding finished. `None` = the key is absent,
    /// which is ambiguous: an existing file that predates the flag belongs to
    /// a user who has been driving Komet already (migrated to done at load,
    /// see [`UiSettings::load`]), while a missing file is a true first
    /// install and stays unfinished. `Some(false)` is only ever written by
    /// the explicit "Show onboarding" replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onboarding_completed: Option<bool>,
    /// URLs récentes des surfaces Browser (les plus récentes d'abord, 10
    /// max) : à la réouverture du panneau sans page d'accueil configurée,
    /// la dernière page visitée est restaurée.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_urls: Vec<String>,
    /// Set by [`UiSettings::load`] when the file parsed but carried no
    /// `onboardingCompleted` key. Never persisted, never serialized: only the
    /// debug-build replay reads it so `cargo run` shows the tour on a
    /// developer machine without re-onboarding release users, whose migrated
    /// `Some(true)` is the end of it.
    #[serde(skip)]
    pub onboarding_key_absent: bool,
}

/// Réglages du navigateur intégré (Settings → Browser). `searchUrl` est un
/// modèle avec `{q}` ; `KOMET_SEARCH_URL` reste prioritaire s'il est défini.
/// `historyRetentionDays` : `None` = illimité. `zoomDefault`/`rememberZoom`
/// et `emulationPreset` sont consommés par les PR zoom/émulation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserPrefs {
    /// Page d'accueil : `None`/vide = onglet vierge (état « Open Address… »).
    pub home_url: Option<String>,
    /// Modèle de recherche (`{q}` remplacé par la requête encodée).
    pub search_url: String,
    /// Enregistrer les visites dans l'historique.
    pub history_enabled: bool,
    /// Jours de rétention de l'historique ; `None` = illimité.
    pub history_retention_days: Option<u32>,
    /// Zoom par défaut des nouvelles surfaces (1.0 = 100 %).
    pub zoom_default: f32,
    /// Mémoriser le zoom par hôte.
    pub remember_zoom: bool,
    /// Dossier des captures d'écran ; `None` = dossier Téléchargements.
    pub capture_dir: Option<String>,
    /// Dossier des téléchargements ; `None` = dossier Téléchargements de
    /// l'OS. Appliqué à la session CDP via `Browser.setDownloadBehavior`.
    pub download_dir: Option<String>,
    /// Preset d'émulation par défaut (`None` = responsive désactivé).
    pub emulation_preset: Option<String>,
}

impl Default for BrowserPrefs {
    fn default() -> Self {
        Self {
            home_url: None,
            search_url: crate::browser::DEFAULT_SEARCH_URL.into(),
            history_enabled: true,
            history_retention_days: Some(90),
            zoom_default: 1.0,
            remember_zoom: false,
            capture_dir: None,
            download_dir: None,
            emulation_preset: None,
        }
    }
}

impl BrowserPrefs {
    /// Migration à la lecture (en mémoire, à chaque boot) : l'ancien défaut
    /// DuckDuckGo devient Google ; tout autre choix explicite est conservé.
    pub fn migrate(&mut self) {
        if crate::browser::LEGACY_DEFAULT_SEARCH_URLS.contains(&self.search_url.trim()) {
            self.search_url = crate::browser::DEFAULT_SEARCH_URL.to_string();
        }
    }
}

/// Mémorise une URL de surface Browser : les plus récentes d'abord, sans
/// doublon, 10 max (plafond volontaire — ce n'est pas un historique).
pub fn remember_browser_url(urls: &mut Vec<String>, url: &str) {
    let url = url.trim();
    if url.is_empty() || url.starts_with("about:") {
        return;
    }
    urls.retain(|u| u != url);
    urls.insert(0, url.to_owned());
    urls.truncate(10);
}

fn default_usage_agents() -> Vec<String> {
    vec![
        "claude-code".into(),
        "codex".into(),
        "antigravity".into(),
        "grok".into(),
    ]
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            language: Language::default(),
            sidebar_width: SIDEBAR_DEFAULT,
            sidebar_collapsed: false,
            sidebar_grouped: false,
            last_space_id: None,
            last_session_by_device: HashMap::new(),
            open_tabs: None,
            space_filter: None,
            space_filters: HashMap::new(),
            active_workspace: None,
            tab_order: std::collections::HashMap::new(),
            space_order: Vec::new(),
            expanded_spaces: std::collections::HashSet::new(),
            collapsed_subagents: std::collections::HashSet::new(),
            project_tree_expanded: true,
            threads_expanded: true,
            sound_enabled: true,
            reduce_motion: false,
            notifications_enabled: true,
            notifications_background_only: true,
            voice_model: crate::voice::VoiceModel::default(),
            right_pane_width: RIGHT_PANE_DEFAULT,
            right_pane_open: false,
            terminal_height: TERMINAL_DEFAULT_HEIGHT,
            terminal_open: false,
            terminal_font_size: TERMINAL_FONT_SIZE_DEFAULT,
            terminal_scrollback_lines: TERMINAL_SCROLLBACK_DEFAULT,
            keymap: KeymapConfig::default(),
            appearance: crate::appearance::AppearanceMode::default(),
            theme_preset: ThemePreset::default(),
            custom_themes: Vec::new(),
            active_custom_theme: None,
            wallpaper_path: None,
            wallpaper_scope: wallpaper::WallpaperScope::default(),
            wallpaper_panel_opacity: wallpaper::DEFAULT_PANEL_SCRIM_ALPHA,
            background_effect: wallpaper::BackgroundEffect::default(),
            files_autosave_delay_ms: FILES_AUTOSAVE_DELAY_DEFAULT_MS,
            files_word_wrap: false,
            files_editor_font_size: FILES_EDITOR_FONT_SIZE_DEFAULT,
            files_show_all: false,
            usage_agents: default_usage_agents(),
            browser: BrowserPrefs::default(),
            orchestrator: orchestrator::OrchestratorPrefs::default(),
            browser_urls: Vec::new(),
            onboarding_completed: None,
            onboarding_key_absent: false,
        }
    }
}

fn lenient_voice_model<'de, D>(deserializer: D) -> Result<crate::voice::VoiceModel, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn deserialize_appearance<'de, D>(
    deserializer: D,
) -> Result<crate::appearance::AppearanceMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value == "digitalHand" {
        Ok(crate::appearance::AppearanceMode::Dark)
    } else {
        crate::appearance::AppearanceMode::deserialize(serde::de::value::StringDeserializer::<
            D::Error,
        >::new(value))
    }
}

// ---------------------------------------------------------------------------
// Keymap (customizable shortcuts, §1.4)
// ---------------------------------------------------------------------------

/// The rebindable app shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutId {
    ToggleSidebar,
    ToggleChanges,
    ToggleTerminal,
    NewSession,
}

impl ShortcutId {
    pub const ALL: [ShortcutId; 4] = [
        ShortcutId::ToggleSidebar,
        ShortcutId::ToggleChanges,
        ShortcutId::ToggleTerminal,
        ShortcutId::NewSession,
    ];

    /// Row label (komet lib/shortcuts.ts `SHORTCUT_DEFINITIONS`, verbatim).
    pub fn label(self) -> &'static str {
        match self {
            ShortcutId::ToggleSidebar => "Toggle left sidebar",
            ShortcutId::ToggleChanges => "Toggle right sidebar",
            ShortcutId::ToggleTerminal => "Toggle terminal",
            ShortcutId::NewSession => "New session",
        }
    }

    pub fn default_combo(self) -> &'static str {
        match self {
            ShortcutId::ToggleSidebar => "mod-s",
            ShortcutId::ToggleChanges => "mod-b",
            ShortcutId::ToggleTerminal => "mod-j",
            ShortcutId::NewSession => "mod-n",
        }
    }
}

/// Persisted shortcut combos. Stored platform-neutral ("mod-s"); translated to
/// "cmd-s"/"ctrl-s" at bind time by [`platform_combo`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct KeymapConfig {
    pub toggle_sidebar: String,
    pub toggle_changes: String,
    pub toggle_terminal: String,
    pub new_session: String,
}

impl Default for KeymapConfig {
    fn default() -> Self {
        Self {
            toggle_sidebar: ShortcutId::ToggleSidebar.default_combo().into(),
            toggle_changes: ShortcutId::ToggleChanges.default_combo().into(),
            toggle_terminal: ShortcutId::ToggleTerminal.default_combo().into(),
            new_session: ShortcutId::NewSession.default_combo().into(),
        }
    }
}

impl KeymapConfig {
    pub fn get(&self, id: ShortcutId) -> &str {
        match id {
            ShortcutId::ToggleSidebar => &self.toggle_sidebar,
            ShortcutId::ToggleChanges => &self.toggle_changes,
            ShortcutId::ToggleTerminal => &self.toggle_terminal,
            ShortcutId::NewSession => &self.new_session,
        }
    }

    pub fn set(&mut self, id: ShortcutId, combo: String) {
        match id {
            ShortcutId::ToggleSidebar => self.toggle_sidebar = combo,
            ShortcutId::ToggleChanges => self.toggle_changes = combo,
            ShortcutId::ToggleTerminal => self.toggle_terminal = combo,
            ShortcutId::NewSession => self.new_session = combo,
        }
    }

    pub fn reset(&mut self, id: ShortcutId) {
        self.set(id, id.default_combo().to_string());
    }
}

/// Build a combo string from a recorded keystroke. The primary modifier
/// (cmd on macOS, ctrl elsewhere — either recorded key maps in) becomes "mod";
/// bare modifier presses record nothing.
pub fn combo_from_keystroke(
    ctrl: bool,
    alt: bool,
    shift: bool,
    cmd: bool,
    key: &str,
) -> Option<String> {
    let key = key.trim().to_lowercase();
    if key.is_empty()
        || matches!(
            key.as_str(),
            "ctrl" | "control" | "alt" | "shift" | "cmd" | "platform" | "fn"
        )
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if ctrl || cmd {
        parts.push("mod");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    parts.push(&key);
    Some(parts.join("-"))
}

/// Shortcut ids whose combos collide with another shortcut (conflict detection).
pub fn conflicted_shortcuts(keymap: &KeymapConfig) -> Vec<ShortcutId> {
    ShortcutId::ALL
        .into_iter()
        .filter(|&id| {
            let combo = keymap.get(id);
            !combo.is_empty()
                && ShortcutId::ALL
                    .into_iter()
                    .any(|other| other != id && keymap.get(other) == combo)
        })
        .collect()
}

/// Translate a stored combo into a bindable keystroke for this platform.
pub fn platform_combo(combo: &str) -> String {
    let primary = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    combo
        .split('-')
        .map(|part| if part == "mod" { primary } else { part })
        .collect::<Vec<_>>()
        .join("-")
}

/// Human-readable combo for the shortcuts table ("mod-s" → "Cmd+S"/"Ctrl+S").
pub fn display_combo(combo: &str) -> String {
    combo
        .split('-')
        .map(|part| match part {
            "mod" => {
                if cfg!(target_os = "macos") {
                    "Cmd".to_string()
                } else {
                    "Ctrl".to_string()
                }
            }
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

impl UiSettings {
    /// Clamp widths into their legal ranges (also heals NaN to defaults).
    /// Migrations one-shot entre versions de `ui-settings.json`. Appliquées
    /// uniquement à la lecture : tant que la version courante n'a pas
    /// sauvegardé, le fichier reste tel quel.
    pub fn migrate(&mut self) {
        self.browser.migrate();
        // Antigravity and Grok quotas are now available in the sidebar and Usage page.
        // Expand only the untouched old defaults; preserve explicit selections.
        if self.usage_agents == ["claude-code".to_string(), "codex".to_string()] {
            self.usage_agents.push("antigravity".into());
            self.usage_agents.push("grok".into());
        } else if self.usage_agents
            == [
                "claude-code".to_string(),
                "codex".to_string(),
                "antigravity".to_string(),
            ]
        {
            self.usage_agents.push("grok".into());
        }
    }

    pub fn clamped(mut self) -> Self {
        self.sidebar_width = clamp_or(
            self.sidebar_width,
            SIDEBAR_MIN,
            SIDEBAR_MAX,
            SIDEBAR_DEFAULT,
        );
        self.right_pane_width = clamp_or(
            self.right_pane_width,
            RIGHT_PANE_MIN,
            RIGHT_PANE_MAX,
            RIGHT_PANE_DEFAULT,
        );
        self.terminal_height = clamp_or(
            self.terminal_height,
            TERMINAL_MIN_HEIGHT,
            TERMINAL_ABS_MAX_HEIGHT,
            TERMINAL_DEFAULT_HEIGHT,
        );
        self.terminal_font_size = clamp_or(
            self.terminal_font_size,
            TERMINAL_FONT_SIZE_MIN,
            TERMINAL_FONT_SIZE_MAX,
            TERMINAL_FONT_SIZE_DEFAULT,
        );
        self.terminal_scrollback_lines = self
            .terminal_scrollback_lines
            .clamp(TERMINAL_SCROLLBACK_MIN, TERMINAL_SCROLLBACK_MAX);
        self.background_effect = self.background_effect.clamped();
        self.wallpaper_panel_opacity = clamp_or(
            self.wallpaper_panel_opacity,
            wallpaper::MIN_PANEL_SCRIM_ALPHA,
            wallpaper::MAX_PANEL_SCRIM_ALPHA,
            wallpaper::DEFAULT_PANEL_SCRIM_ALPHA,
        );
        self.files_autosave_delay_ms = self
            .files_autosave_delay_ms
            .clamp(FILES_AUTOSAVE_DELAY_MIN_MS, FILES_AUTOSAVE_DELAY_MAX_MS);
        self.files_editor_font_size = clamp_or(
            self.files_editor_font_size,
            FILES_EDITOR_FONT_SIZE_MIN,
            FILES_EDITOR_FONT_SIZE_MAX,
            FILES_EDITOR_FONT_SIZE_DEFAULT,
        );
        self
    }

    /// Load from `{data_dir}/ui-settings.json`; defaults on any failure.
    ///
    /// A file that exists but lacks `onboardingCompleted` was written by an
    /// earlier build: that user has been driving Komet and must not be thrown
    /// into the first-run tour. The key stays absent in memory (so saving does
    /// not invent it) and [`Self::onboarding_completed`] reads the observation
    /// — which also lets a debug build replay the tour until it is finished
    /// for real (and `Some(true)` gets written). A MISSING file is a true
    /// first install: nothing is absent, and the tour shows.
    pub fn load(data_dir: &Path) -> Self {
        match std::fs::read_to_string(Self::path(data_dir)) {
            Ok(text) => match serde_json::from_str::<UiSettings>(&text) {
                Ok(mut settings) => {
                    settings.onboarding_key_absent = settings.onboarding_completed.is_none();
                    settings.migrate();
                    settings.clamped()
                }
                Err(err) => {
                    tracing::warn!(error = %err, "ui-settings corrupt; using defaults");
                    // A corrupt file still proves the app ran before.
                    Self {
                        onboarding_completed: Some(true),
                        ..Self::default()
                    }
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// The onboarding gate: explicitly done, or a pre-flag file (whose owner
    /// has already been using Komet).
    pub fn onboarding_completed(&self) -> bool {
        self.onboarding_completed == Some(true) || self.onboarding_key_absent
    }

    /// Write atomically (temp file + rename) so a crash mid-write never corrupts.
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)
    }

    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(FILE_NAME)
    }
}

fn clamp_or(value: f32, min: f32, max: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let settings = UiSettings {
            language: Language::French,
            sidebar_width: 300.0,
            sidebar_collapsed: true,
            sidebar_grouped: true,
            last_space_id: Some("space-1".into()),
            active_workspace: Some("env-1".into()),
            last_session_by_device: HashMap::from([
                (
                    "device-1".to_string(),
                    RememberedNavigation::Session {
                        id: "sess-1".into(),
                    },
                ),
                (
                    "device-2".to_string(),
                    RememberedNavigation::NewTask {
                        project_id: Some("space-1".into()),
                    },
                ),
            ]),
            open_tabs: Some(vec!["b".to_string(), "a".to_string()]),
            space_filter: Some("space-1".into()),
            space_filters: HashMap::from([
                ("local".to_string(), "space-1".to_string()),
                ("env-1".to_string(), "space-2".to_string()),
            ]),
            tab_order: std::collections::HashMap::from([(
                "space-1".to_string(),
                vec!["b".to_string(), "a".to_string()],
            )]),
            space_order: vec!["space-2".to_string(), "space-1".to_string()],
            expanded_spaces: std::collections::HashSet::from(["space-1".to_string()]),
            collapsed_subagents: std::collections::HashSet::from(["chat-1".to_string()]),
            project_tree_expanded: false,
            threads_expanded: false,
            sound_enabled: false,
            reduce_motion: true,
            notifications_enabled: false,
            notifications_background_only: false,
            right_pane_width: 700.0,
            right_pane_open: true,
            terminal_height: 320.0,
            terminal_open: true,
            terminal_font_size: 15.0,
            terminal_scrollback_lines: 5_000,
            voice_model: crate::voice::VoiceModel::default(),
            keymap: KeymapConfig {
                toggle_sidebar: "mod-shift-s".into(),
                ..KeymapConfig::default()
            },
            appearance: crate::appearance::AppearanceMode::Light,
            theme_preset: ThemePreset::TokyoNight,
            custom_themes: vec![CustomTheme {
                name: "My theme".into(),
                preset: ThemePreset::Dracula,
                wallpaper_path: Some("/themes/aurora.webp".into()),
                wallpaper_scope: wallpaper::WallpaperScope::Window,
            }],
            active_custom_theme: Some("My theme".into()),
            wallpaper_path: Some("/wallpapers/aurora.webp".into()),
            wallpaper_scope: wallpaper::WallpaperScope::Panel,
            wallpaper_panel_opacity: wallpaper::DEFAULT_PANEL_SCRIM_ALPHA,
            background_effect: wallpaper::BackgroundEffect::Ascii(wallpaper::AsciiParams::default()),
            files_autosave_delay_ms: 1000,
            files_word_wrap: true,
            files_editor_font_size: 13.0,
            files_show_all: false,
            usage_agents: vec!["claude-code".into(), "cursor".into()],
            browser: BrowserPrefs {
                home_url: Some("https://start.example".into()),
                search_url: "https://searx.example/?q={q}".into(),
                history_enabled: false,
                history_retention_days: None,
                zoom_default: 1.25,
                remember_zoom: true,
                capture_dir: Some("/tmp/shots".into()),
                download_dir: Some("/tmp/dl".into()),
                emulation_preset: Some("iphone-se".into()),
            },
            orchestrator: orchestrator::OrchestratorPrefs::default(),
            browser_urls: vec!["https://example.com".into()],
            onboarding_completed: Some(true),
            onboarding_key_absent: false,
        };
        settings.save(dir.path()).unwrap();
        let json = std::fs::read_to_string(UiSettings::path(dir.path())).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            saved["expandedSpaces"][0], "space-1",
            "expanded folder state is written under the camelCase key"
        );
        assert_eq!(
            saved["collapsedSubagents"][0], "chat-1",
            "subagent-collapse state is written under the camelCase key"
        );
        assert_eq!(saved["projectTreeExpanded"], false);
        assert_eq!(saved["threadsExpanded"], false);
        assert_eq!(UiSettings::load(dir.path()), settings);
    }

    #[test]
    fn settings_without_wallpaper_default_to_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"sidebarWidth": 300, "soundEnabled": false}"#,
        )
        .unwrap();

        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.wallpaper_path, None);
        assert_eq!(loaded.sidebar_width, 300.0);
        assert!(!loaded.reduce_motion);
        assert!(loaded.threads_expanded);
        assert!(loaded.collapsed_subagents.is_empty());
    }

    #[test]
    fn browser_urls_keep_most_recent_first_without_duplicates() {
        let mut urls = Vec::new();
        remember_browser_url(&mut urls, "https://a.example");
        remember_browser_url(&mut urls, "https://b.example");
        remember_browser_url(&mut urls, "https://a.example");
        assert_eq!(urls, vec!["https://a.example", "https://b.example"]);
        // pages internes et vides jamais mémorisées
        remember_browser_url(&mut urls, "about:blank");
        remember_browser_url(&mut urls, "   ");
        assert_eq!(urls.len(), 2);
        // plafond 10
        for i in 0..15 {
            remember_browser_url(&mut urls, &format!("https://h{i}.example"));
        }
        assert_eq!(urls.len(), 10);
        assert_eq!(urls[0], "https://h14.example");
    }

    #[test]
    fn legacy_usage_defaults_add_antigravity_without_overwriting_custom_selection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"usageAgents": ["claude-code", "codex"]}"#,
        )
        .unwrap();

        let loaded = UiSettings::load(dir.path());
        assert_eq!(
            loaded.usage_agents,
            vec!["claude-code", "codex", "antigravity", "grok"]
        );

        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"usageAgents": ["claude-code", "codex", "antigravity"]}"#,
        )
        .unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).usage_agents,
            vec!["claude-code", "codex", "antigravity", "grok"]
        );

        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"usageAgents": ["codex"]}"#,
        )
        .unwrap();
        assert_eq!(UiSettings::load(dir.path()).usage_agents, vec!["codex"]);
    }

    #[test]
    fn default_usage_agents_include_antigravity() {
        assert_eq!(
            UiSettings::default().usage_agents,
            vec!["claude-code", "codex", "antigravity", "grok"]
        );
    }

    #[test]
    fn legacy_search_default_migrates_to_google_and_explicit_engines_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"browser": {"searchUrl": "https://duckduckgo.com/?q={q}"}}"#,
        )
        .unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).browser.search_url,
            crate::browser::DEFAULT_SEARCH_URL
        );

        // Google reste le défaut pour les installations déjà réglées sur Google.
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"browser": {"searchUrl": "https://www.google.com/search?q={q}"}}"#,
        )
        .unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).browser.search_url,
            crate::browser::DEFAULT_SEARCH_URL
        );

        // Un choix explicite (autre preset ou custom) est conservé.
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"browser": {"searchUrl": "https://search.brave.com/search?q={q}"}}"#,
        )
        .unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).browser.search_url,
            "https://search.brave.com/search?q={q}"
        );
    }

    #[test]
    fn background_effect_defaults_to_none_for_old_files() {
        let loaded: UiSettings = serde_json::from_str(r#"{"soundEnabled": false}"#).unwrap();
        assert_eq!(loaded.background_effect, wallpaper::BackgroundEffect::None);
    }

    #[test]
    fn voice_model_defaults_and_round_trips_leniently() {
        let legacy: UiSettings = serde_json::from_str(r#"{"soundEnabled": false}"#).unwrap();
        assert_eq!(legacy.voice_model, crate::voice::VoiceModel::ParakeetInt8);

        let fp32: UiSettings = serde_json::from_str(r#"{"voiceModel": "parakeetFp32"}"#).unwrap();
        assert_eq!(fp32.voice_model, crate::voice::VoiceModel::ParakeetFp32);
        let encoded = serde_json::to_string(&fp32).unwrap();
        let decoded: UiSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.voice_model, crate::voice::VoiceModel::ParakeetFp32);

        let unknown: UiSettings =
            serde_json::from_str(r#"{"voiceModel": "futureProfile"}"#).unwrap();
        assert_eq!(unknown.voice_model, crate::voice::VoiceModel::ParakeetInt8);
    }

    #[test]
    fn a_malformed_background_effect_does_not_wipe_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"sidebarWidth": 300, "backgroundEffect": "ascii"}"#,
        )
        .unwrap();

        let loaded = UiSettings::load(dir.path());
        assert_eq!(
            loaded.background_effect,
            wallpaper::BackgroundEffect::None,
            "an unreadable effect falls back to none"
        );
        assert_eq!(
            loaded.sidebar_width, 300.0,
            "the rest of the settings must survive an unreadable effect"
        );
    }

    #[test]
    fn the_default_ascii_grid_is_120_columns() {
        assert_eq!(wallpaper::AsciiParams::default().columns, 120);
        assert_eq!(wallpaper::DEFAULT_COLUMNS, 120);
    }

    #[test]
    fn ascii_effect_round_trips_and_clamps() {
        let params = wallpaper::AsciiParams {
            columns: 10_000,
            opacity: 5.0,
            ..Default::default()
        };
        let json = serde_json::to_string(&wallpaper::BackgroundEffect::Ascii(params)).unwrap();
        assert!(json.contains(r#""ascii""#), "got {json}");
        let decoded: wallpaper::BackgroundEffect = serde_json::from_str(&json).unwrap();
        let wallpaper::BackgroundEffect::Ascii(params) = decoded.clamped() else {
            panic!("expected ascii");
        };
        assert_eq!(params.columns, 240);
        assert_eq!(params.opacity, 1.0);
    }

    #[test]
    fn nan_ascii_opacity_heals_to_default() {
        let healed = wallpaper::AsciiParams {
            opacity: f32::NAN,
            ..Default::default()
        }
        .clamped();
        assert_eq!(healed.opacity, wallpaper::DEFAULT_OPACITY);
    }

    #[test]
    fn project_tree_defaults_to_expanded_for_older_settings() {
        let settings: UiSettings = serde_json::from_str(r#"{"soundEnabled": false}"#).unwrap();
        assert!(settings.project_tree_expanded);
    }

    /// A settings file written before light mode existed has no `appearance`
    /// key; it must load as "follow the OS" rather than failing the whole parse
    /// and resetting every other preference to defaults.
    #[test]
    fn settings_without_appearance_default_to_system() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"sidebarWidth": 300, "soundEnabled": false}"#,
        )
        .unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.appearance, crate::appearance::AppearanceMode::System);
        assert_eq!(loaded.sidebar_width, 300.0);
        assert!(!loaded.sound_enabled, "other keys still parse");
        assert!(
            loaded.notifications_enabled,
            "pre-banner files default banners on"
        );
        assert!(
            loaded.notifications_background_only,
            "pre-banner files default background-only on"
        );
    }

    #[test]
    fn removed_digital_hand_appearance_migrates_to_dark() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"appearance":"digitalHand","sidebarWidth":300,"soundEnabled":false}"#,
        )
        .unwrap();

        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.appearance, crate::appearance::AppearanceMode::Dark);
        assert_eq!(loaded.sidebar_width, 300.0);
        assert!(!loaded.sound_enabled);
    }

    #[test]
    fn missing_and_corrupt_files_yield_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(UiSettings::load(dir.path()), UiSettings::default());
        std::fs::write(UiSettings::path(dir.path()), "{not json").unwrap();
        // A corrupt file still proves the app ran before: onboarding is done,
        // every other preference resets to defaults.
        let loaded = UiSettings::load(dir.path());
        assert_eq!(
            loaded,
            UiSettings {
                onboarding_completed: Some(true),
                ..UiSettings::default()
            }
        );
    }

    /// An existing file written before the flag existed reads as "completed" —
    /// users of earlier builds must never see the first-run tour — while the
    /// key stays absent so saving does not invent it, and the rest of their
    /// preferences survive untouched.
    #[test]
    fn onboarding_flag_migrates_existing_files_to_completed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"sidebarWidth": 300, "soundEnabled": false}"#,
        )
        .unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.onboarding_completed, None);
        assert!(loaded.onboarding_key_absent);
        assert!(loaded.onboarding_completed());
        assert_eq!(loaded.sidebar_width, 300.0, "other keys still parse");
        assert!(!loaded.sound_enabled);
    }

    /// A missing file is a true first install: onboarding stays unfinished.
    #[test]
    fn a_missing_file_leaves_onboarding_unfinished() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(UiSettings::load(dir.path()).onboarding_completed, None);
    }

    /// `onboarding_key_absent` records "the file predates the flag" so a debug
    /// build replays the tour until it is finished for real; it is never
    /// serialized and a file that carries the key (even `false`) is never
    /// "absent".
    #[test]
    fn a_legacy_file_reports_the_absent_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(UiSettings::path(dir.path()), r#"{"sidebarWidth": 300}"#).unwrap();
        let legacy = UiSettings::load(dir.path());
        assert!(legacy.onboarding_key_absent);
        assert!(legacy.onboarding_completed());
        // Saving a legacy load does not add the key, so the observation
        // survives the write.
        legacy.save(dir.path()).unwrap();
        let json = std::fs::read_to_string(UiSettings::path(dir.path())).unwrap();
        assert!(!json.contains("onboardingKeyAbsent"));
        assert!(!json.contains("onboardingCompleted"));
        assert!(UiSettings::load(dir.path()).onboarding_key_absent);

        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"onboardingCompleted": false}"#,
        )
        .unwrap();
        assert!(!UiSettings::load(dir.path()).onboarding_key_absent);

        let settings = UiSettings {
            onboarding_completed: Some(true),
            ..UiSettings::default()
        };
        settings.save(dir.path()).unwrap();
        assert!(!UiSettings::load(dir.path()).onboarding_key_absent);
    }

    /// Only the explicit replay writes `false` — and it must survive a load
    /// (the migration above only fires for `None`).
    #[test]
    fn an_explicit_false_survives_the_migration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"onboardingCompleted": false}"#,
        )
        .unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.onboarding_completed, Some(false));
        assert!(!loaded.onboarding_completed());
    }

    /// The round trip writes the flag under the camelCase key once it is set.
    #[test]
    fn onboarding_flag_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let settings = UiSettings {
            onboarding_completed: Some(true),
            ..UiSettings::default()
        };
        settings.save(dir.path()).unwrap();
        let json = std::fs::read_to_string(UiSettings::path(dir.path())).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(saved["onboardingCompleted"], true);
        assert_eq!(
            UiSettings::load(dir.path()).onboarding_completed,
            Some(true)
        );
    }

    #[test]
    fn loaded_values_are_clamped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"sidebarWidth": 10000, "rightPaneWidth": 1}"#,
        )
        .unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.sidebar_width, SIDEBAR_MAX);
        assert_eq!(loaded.right_pane_width, RIGHT_PANE_MIN);
    }

    #[test]
    fn nan_heals_to_default() {
        let healed = UiSettings {
            sidebar_width: f32::NAN,
            ..Default::default()
        }
        .clamped();
        assert_eq!(healed.sidebar_width, SIDEBAR_DEFAULT);
    }

    #[test]
    fn defaults_match_komet() {
        let d = UiSettings::default();
        assert_eq!(d.sidebar_width, 256.0);
        assert_eq!(d.right_pane_width, 520.0);
        assert_eq!(d.terminal_height, 280.0);
        assert!(!d.sidebar_collapsed && !d.right_pane_open && !d.terminal_open);
    }

    #[test]
    fn keymap_defaults_and_reset() {
        let mut keymap = KeymapConfig::default();
        assert_eq!(keymap.get(ShortcutId::ToggleSidebar), "mod-s");
        assert_eq!(keymap.get(ShortcutId::ToggleChanges), "mod-b");
        assert_eq!(keymap.get(ShortcutId::ToggleTerminal), "mod-j");
        keymap.set(ShortcutId::ToggleSidebar, "mod-shift-x".into());
        assert_eq!(keymap.get(ShortcutId::ToggleSidebar), "mod-shift-x");
        keymap.reset(ShortcutId::ToggleSidebar);
        assert_eq!(keymap.get(ShortcutId::ToggleSidebar), "mod-s");
    }

    #[test]
    fn combo_recording() {
        // Primary modifier (ctrl or cmd) normalizes to "mod".
        assert_eq!(
            combo_from_keystroke(true, false, false, false, "s"),
            Some("mod-s".into())
        );
        assert_eq!(
            combo_from_keystroke(false, false, false, true, "s"),
            Some("mod-s".into())
        );
        assert_eq!(
            combo_from_keystroke(true, true, true, false, "K"),
            Some("mod-alt-shift-k".into())
        );
        // Plain keys record without modifiers (Esc is filtered by the caller).
        assert_eq!(
            combo_from_keystroke(false, false, false, false, "f5"),
            Some("f5".into())
        );
        // Bare modifier presses record nothing.
        assert_eq!(
            combo_from_keystroke(true, false, false, false, "ctrl"),
            None
        );
        assert_eq!(
            combo_from_keystroke(false, false, true, false, "shift"),
            None
        );
        assert_eq!(combo_from_keystroke(false, false, false, false, ""), None);
    }

    #[test]
    fn conflict_detection() {
        let mut keymap = KeymapConfig::default();
        assert!(conflicted_shortcuts(&keymap).is_empty());
        keymap.set(ShortcutId::ToggleChanges, "mod-s".into());
        let conflicts = conflicted_shortcuts(&keymap);
        assert!(conflicts.contains(&ShortcutId::ToggleSidebar));
        assert!(conflicts.contains(&ShortcutId::ToggleChanges));
        assert!(!conflicts.contains(&ShortcutId::ToggleTerminal));
        keymap.reset(ShortcutId::ToggleChanges);
        assert!(conflicted_shortcuts(&keymap).is_empty());
    }

    #[test]
    fn combo_translation() {
        let primary = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        assert_eq!(platform_combo("mod-s"), format!("{primary}-s"));
        assert_eq!(platform_combo("alt-f4"), "alt-f4");
        let display_primary = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        assert_eq!(
            display_combo("mod-shift-s"),
            format!("{display_primary}+Shift+S")
        );
        assert_eq!(display_combo("f5"), "F5");
    }

    #[test]
    fn keymap_survives_old_settings_files() {
        // Files written before the keymap existed load with defaults.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(UiSettings::path(dir.path()), r#"{"sidebarWidth": 300}"#).unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.keymap, KeymapConfig::default());
        assert!(!loaded.sidebar_grouped);
        // A file without the key means "every folder collapsed".
        assert!(loaded.expanded_spaces.is_empty());
        assert!(loaded.collapsed_subagents.is_empty());
    }

    #[test]
    fn terminal_height_clamps_on_load() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(UiSettings::path(dir.path()), r#"{"terminalHeight": 5}"#).unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).terminal_height,
            TERMINAL_MIN_HEIGHT
        );
        std::fs::write(UiSettings::path(dir.path()), r#"{"terminalHeight": 99999}"#).unwrap();
        assert_eq!(
            UiSettings::load(dir.path()).terminal_height,
            TERMINAL_ABS_MAX_HEIGHT
        );
    }

    /// The chrome settings (font size, scrollback) must load,
    /// clamp on hand-edited files, and stay absent-safe for older files.
    #[test]
    fn terminal_chrome_settings_round_trip_and_clamp() {
        let d = UiSettings::default();
        assert_eq!(d.terminal_font_size, 13.0);
        assert_eq!(d.terminal_scrollback_lines, 10_000);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            UiSettings::path(dir.path()),
            r#"{"terminalFontSize": 40, "terminalScrollbackLines": 7, "terminalBellAudible": true}"#,
        )
        .unwrap();
        let loaded = UiSettings::load(dir.path());
        assert_eq!(loaded.terminal_font_size, TERMINAL_FONT_SIZE_MAX);
        assert_eq!(loaded.terminal_scrollback_lines, TERMINAL_SCROLLBACK_MIN);

        // A file from before these settings existed keeps defaults, not a
        // failed parse.
        std::fs::write(UiSettings::path(dir.path()), r#"{"sidebarWidth": 300}"#).unwrap();
        let old = UiSettings::load(dir.path());
        assert_eq!(old.terminal_font_size, TERMINAL_FONT_SIZE_DEFAULT);
        assert_eq!(old.terminal_scrollback_lines, TERMINAL_SCROLLBACK_DEFAULT);
    }

    #[test]
    fn language_persists_and_old_settings_follow_system_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(UiSettings::path(dir.path()), r#"{"language":"fr"}"#).unwrap();
        assert_eq!(UiSettings::load(dir.path()).language, Language::French);

        std::fs::write(UiSettings::path(dir.path()), r#"{"sidebarWidth": 300}"#).unwrap();
        assert_eq!(UiSettings::load(dir.path()).language, Language::system());
        assert_eq!(serde_json::to_string(&Language::English).unwrap(), "\"en\"");
        assert_eq!(serde_json::to_string(&Language::French).unwrap(), "\"fr\"");
        assert_eq!(Language::from_locale("fr_FR.UTF-8"), Language::French);
        assert_eq!(Language::from_locale("fr-CA"), Language::French);
        assert_eq!(Language::from_locale("en_GB.UTF-8"), Language::English);
        assert_eq!(Language::from_locale("C.UTF-8"), Language::English);
    }
}
