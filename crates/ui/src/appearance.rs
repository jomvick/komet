//! Light/dark switching: what the user asked for, what the OS reports, and the
//! plumbing that turns a change in either into a repaint.
//!
//! Three pieces, following the pattern zed uses (`crates/theme/src/theme.rs`
//! `SystemAppearance` + `reload_theme` + `cx.refresh_windows`):
//!
//! 1. [`AppearanceMode`] — the persisted user choice: follow the OS, or pin one.
//! 2. [`AppearanceState`] — a gpui global holding that choice alongside the last
//!    appearance the OS reported, so [`resolve`] can combine them.
//! 3. [`observe_window`] — subscribes to the platform's appearance notification
//!    (macOS `viewDidChangeEffectiveAppearance`) and re-applies.
//!
//! # Why `refresh_windows` and not `notify`
//!
//! Colors are read *imperatively* (`Theme::of(cx).text`) at paint time, not
//! through a reactive binding, so no view knows its colors went stale — a
//! `notify()` on some entity would repaint that entity and nothing else.
//! [`App::refresh_windows`] marks every window dirty *and* disables gpui's
//! per-view prepaint cache for the frame, which is the only thing that forces
//! already-laid-out elements to re-run their paint with the new palette.

use std::path::{Path, PathBuf};
use std::{fs, io};

use gpui::{App, Global, Subscription, Window};
use serde::{Deserialize, Serialize};

use crate::settings::{AccentColor, CustomTheme, ThemePreset, UiSettings, wallpaper};
use crate::theme::{Appearance, Theme};

/// The user's appearance preference. Persisted in `ui-settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppearanceMode {
    /// Follow the OS. The default — matches every other native app on the
    /// machine, including when the user has macOS set to switch at sunset.
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    /// Menu/label text.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];
}

/// Global state behind the current theme: what the user chose, and what the OS
/// last said. Kept separate from [`Theme`] itself so that flipping the OS
/// appearance while the user has pinned Light still records the new system value
/// (and takes effect the moment they switch back to `System`).
pub struct AppearanceState {
    pub mode: AppearanceMode,
    pub system: Appearance,
    pub accent_color: AccentColor,
    pub theme_preset: ThemePreset,
    /// Looks the user saved, shown next to the built-in presets.
    pub custom_themes: Vec<CustomTheme>,
    /// Name of the saved theme currently applied, for the picker's selection.
    pub active_custom: Option<String>,
    /// Where `ui-settings.json` lives, so a menu action can persist the choice
    /// without routing through the shell entity that normally owns settings.
    pub data_dir: PathBuf,
}

impl Global for AppearanceState {}

/// Combine the user's choice with the OS state.
pub fn resolve(mode: AppearanceMode, system: Appearance) -> Appearance {
    match mode {
        AppearanceMode::System => system,
        AppearanceMode::Light => Appearance::Light,
        AppearanceMode::Dark => Appearance::Dark,
    }
}

/// Install the appearance globals and the matching theme. Call once at boot,
/// before any window opens, so the first frame is already the right palette
/// (installing later produces a visible dark-to-light flash).
pub fn init(mode: AppearanceMode, data_dir: impl Into<PathBuf>, cx: &mut App) {
    let data_dir = data_dir.into();
    let settings = UiSettings::load(&data_dir);
    let accent_color = settings.accent_color;
    let theme_preset = settings.theme_preset;
    let custom_themes = settings.custom_themes;
    let active_custom = settings.active_custom_theme;
    let system = Appearance::from_window(cx.window_appearance());
    tracing::debug!(?mode, ?system, "appearance: initial");
    cx.set_global(AppearanceState {
        mode,
        system,
        accent_color,
        theme_preset,
        custom_themes,
        active_custom,
        data_dir,
    });
    sync_ns_appearance(mode);
    Theme::install(resolve(mode, system), cx);
}

pub fn theme_preset(cx: &App) -> ThemePreset {
    cx.try_global::<AppearanceState>()
        .map(|state| state.theme_preset)
        .unwrap_or_default()
}

pub fn set_theme_preset(preset: ThemePreset, cx: &mut App) {
    let Some((current, mode, system, data_dir)) = cx.try_global::<AppearanceState>().map(|state| {
        (
            state.theme_preset,
            state.mode,
            state.system,
            state.data_dir.clone(),
        )
    }) else {
        return;
    };
    if current == preset {
        return;
    }
    cx.global_mut::<AppearanceState>().theme_preset = preset;
    let mut settings = UiSettings::load(&data_dir);
    settings.theme_preset = preset;
    if let Err(error) = settings.save(&data_dir) {
        tracing::warn!(error = %error, "could not persist theme preset");
    }
    Theme::install(resolve(mode, system), cx);
    cx.refresh_windows();
}

/// Apply a built-in theme as a complete selection, resetting custom accents
/// and wallpaper settings instead of carrying them across from a saved look.
pub fn select_theme_preset(preset: ThemePreset, cx: &mut App) -> io::Result<()> {
    if wallpaper::effect(cx) != wallpaper::BackgroundEffect::None {
        wallpaper::set_effect(wallpaper::BackgroundEffect::None, cx)?;
    }
    if wallpaper::path(cx).is_some() {
        wallpaper::set_path(None, cx)?;
    }
    if wallpaper::scope(cx) != wallpaper::WallpaperScope::Window {
        wallpaper::set_scope(wallpaper::WallpaperScope::Window, cx)?;
    }

    set_accent_color(AccentColor::default(), cx);
    set_theme_preset(preset, cx);
    set_active_custom(None, cx);
    Ok(())
}

pub fn custom_themes(cx: &App) -> Vec<CustomTheme> {
    cx.try_global::<AppearanceState>()
        .map(|state| state.custom_themes.clone())
        .unwrap_or_default()
}

pub fn active_custom(cx: &App) -> Option<String> {
    cx.try_global::<AppearanceState>()
        .and_then(|state| state.active_custom.clone())
}

/// Record (or clear) the saved theme the current look came from and persist it.
/// Called when the user picks a built-in preset or an accent directly, because
/// the look no longer matches the saved theme.
pub fn set_active_custom(name: Option<String>, cx: &mut App) {
    let Some((current, data_dir)) = cx
        .try_global::<AppearanceState>()
        .map(|state| (state.active_custom.clone(), state.data_dir.clone()))
    else {
        return;
    };
    if current == name {
        return;
    }
    cx.global_mut::<AppearanceState>().active_custom = name.clone();
    let mut settings = UiSettings::load(&data_dir);
    settings.active_custom_theme = name;
    if let Err(error) = settings.save(&data_dir) {
        tracing::warn!(error = %error, "could not persist the active saved theme");
    }
}

/// Apply a saved theme: its wallpaper and scope, accent, and palette family.
pub fn apply_custom_theme(theme: &CustomTheme, cx: &mut App) -> std::io::Result<()> {
    crate::settings::wallpaper::set_scope(theme.wallpaper_scope, cx)?;
    let path = theme.wallpaper_path.as_deref().map(PathBuf::from);
    crate::settings::wallpaper::set_path(path, cx)?;
    set_accent_color(theme.accent_color, cx);
    set_theme_preset(theme.preset, cx);
    set_active_custom(Some(theme.name.clone()), cx);
    Ok(())
}

/// Remove a saved theme and any wallpaper copy that is no longer referenced.
pub fn remove_custom_theme(name: &str, cx: &mut App) -> io::Result<()> {
    let (data_dir, saved, active) = cx
        .try_global::<AppearanceState>()
        .and_then(|state| {
            state
                .custom_themes
                .iter()
                .find(|theme| theme.name == name)
                .cloned()
                .map(|saved| {
                    (
                        state.data_dir.clone(),
                        saved,
                        state.active_custom.as_deref() == Some(name),
                    )
                })
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "saved theme was not found"))?;

    if active
        && let (Some(saved_path), Some(live_path)) =
            (saved.wallpaper_path.as_deref(), wallpaper::path(cx))
        && paths_match(Path::new(saved_path), &live_path)
    {
        if wallpaper::effect(cx).is_ascii() {
            wallpaper::set_effect(wallpaper::BackgroundEffect::None, cx)?;
        }
        wallpaper::set_path(None, cx)?;
    }

    let mut settings = UiSettings::load(&data_dir);
    settings.custom_themes.retain(|theme| theme.name != name);
    if active {
        settings.active_custom_theme = None;
    }
    settings.save(&data_dir)?;

    let wallpaper_still_used = saved.wallpaper_path.as_deref().is_some_and(|path| {
        settings.custom_themes.iter().any(|theme| {
            theme
                .wallpaper_path
                .as_deref()
                .is_some_and(|saved| paths_match(Path::new(saved), Path::new(path)))
        })
    });
    let live_wallpaper = wallpaper::path(cx);
    let state = cx.global_mut::<AppearanceState>();
    state.custom_themes = settings.custom_themes;
    if active {
        state.active_custom = None;
    }

    if let Some(path) = saved.wallpaper_path.as_deref().map(Path::new)
        && is_managed_wallpaper(&data_dir, path)
        && !wallpaper_still_used
        && !live_wallpaper.is_some_and(|live| paths_match(&live, path))
        && let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not remove unreferenced saved theme wallpaper");
    }

    Ok(())
}

fn is_theme_wallpaper(data_dir: &Path, path: &Path) -> bool {
    path_is_within(&data_dir.join("themes"), path)
}

fn is_managed_wallpaper(data_dir: &Path, path: &Path) -> bool {
    is_theme_wallpaper(data_dir, path) || path_is_within(&data_dir.join("wallpapers"), path)
}

fn path_is_within(directory: &Path, path: &Path) -> bool {
    let directory = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_path_buf());
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.starts_with(directory)
}

fn paths_match(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

pub fn accent_color(cx: &App) -> AccentColor {
    cx.try_global::<AppearanceState>()
        .map(|state| state.accent_color)
        .unwrap_or_default()
}

pub fn set_accent_color(color: AccentColor, cx: &mut App) {
    let Some((current, mode, system, data_dir)) = cx.try_global::<AppearanceState>().map(|state| {
        (
            state.accent_color,
            state.mode,
            state.system,
            state.data_dir.clone(),
        )
    }) else {
        return;
    };
    if current == color {
        return;
    }
    cx.global_mut::<AppearanceState>().accent_color = color;
    let mut settings = UiSettings::load(&data_dir);
    settings.accent_color = color;
    if let Err(error) = settings.save(&data_dir) {
        tracing::warn!(error = %error, "could not persist accent color");
    }
    Theme::install(resolve(mode, system), cx);
    cx.refresh_windows();
}

/// The mode currently in effect (defaults to `System` before [`init`]).
pub fn mode(cx: &App) -> AppearanceMode {
    cx.try_global::<AppearanceState>()
        .map(|s| s.mode)
        .unwrap_or_default()
}

/// Change the user's preference, repaint if that changed the palette, and write
/// the choice to disk.
pub fn set_mode(mode: AppearanceMode, cx: &mut App) {
    let Some((current_mode, system)) = cx
        .try_global::<AppearanceState>()
        .map(|state| (state.mode, state.system))
    else {
        return;
    };
    if current_mode == mode {
        return;
    }
    let palette_unchanged = cx
        .try_global::<Theme>()
        .is_some_and(|theme| theme.appearance == resolve(mode, system));
    let data_dir = {
        let state = cx.global_mut::<AppearanceState>();
        state.mode = mode;
        state.data_dir.clone()
    };
    apply(cx);
    if palette_unchanged {
        Theme::install(resolve(mode, system), cx);
        cx.refresh_windows();
    }
    persist(mode, &data_dir);
}

/// Read-modify-write `ui-settings.json` for just the appearance key.
///
/// Deliberately a fresh load rather than a write of some cached struct: the
/// shell holds its own `UiSettings` and saves it debounced, so writing a stale
/// snapshot from here would silently roll back a pane resize the user made
/// seconds earlier. Reloading keeps this to the one field we own.
fn persist(mode: AppearanceMode, data_dir: &Path) {
    let mut settings = UiSettings::load(data_dir);
    settings.appearance = mode;
    if let Err(err) = settings.save(data_dir) {
        tracing::warn!(error = %err, "could not persist appearance");
    }
}

/// Subscribe a window to OS appearance changes. The returned [`Subscription`]
/// must outlive the window — callers typically `.detach()` it.
///
/// The notification is *per window*, but the appearance it reports is a system
/// setting, so any one window is enough to learn about the change; re-applying
/// is idempotent when several fire.
pub fn observe_window(window: &mut Window, cx: &mut App) -> Subscription {
    // Reconcile against the *window's* appearance before subscribing.
    //
    // [`init`] runs before any window exists and can only ask the platform
    // (`App::window_appearance`), which on macOS reads `NSApp.effectiveAppearance`
    // — and that is not reliably populated that early in launch. When it guesses
    // wrong the app paints the wrong palette until some unrelated event happens to
    // fire the appearance notification, which reads as "it booted dark and fixed
    // itself when I clicked something". The window knows for certain, so ask it.
    sync(Appearance::from_window(window.appearance()), cx);
    window.observe_window_appearance(|window, cx| {
        sync(Appearance::from_window(window.appearance()), cx);
    })
}

/// Record the OS appearance and re-apply if it moved.
fn sync(system: Appearance, cx: &mut App) {
    if !cx.has_global::<AppearanceState>() {
        return;
    }
    let state = cx.global_mut::<AppearanceState>();
    if state.system == system {
        return;
    }
    tracing::debug!(?system, "appearance: system changed");
    state.system = system;
    apply(cx);
}

/// Re-resolve the palette and, if it moved, swap the theme and force a full
/// repaint. A no-op when the resolved appearance is unchanged — the OS fires the
/// notification for vibrancy and accent-color changes too, and repainting every
/// window for those would be a visible hitch for nothing.
pub fn apply(cx: &mut App) {
    let Some(state) = cx.try_global::<AppearanceState>() else {
        return;
    };
    sync_ns_appearance(state.mode);
    let wanted = resolve(state.mode, state.system);
    let changed = !cx
        .try_global::<Theme>()
        .is_some_and(|t| t.appearance == wanted);
    if changed {
        tracing::debug!(?wanted, "appearance: installing palette");
        Theme::install(wanted, cx);
        cx.refresh_windows();
    }
    // Unconditional, even when the palette did not move: this is the only thing
    // that keeps macOS vibrancy alive. gpui's macOS backend removes the
    // `NSVisualEffectView` from the window the moment the background appearance
    // is anything but `Blurred`, and nothing puts it back on its own — so a
    // single missed re-apply leaves the sidebar and tab strip permanently
    // opaque, which is exactly how the frost died. zed runs the same loop on
    // every settings change (`crates/zed/src/main.rs`).
    reapply_window_background(cx);
}

/// Tell AppKit which appearance the app's windows use, so the chrome *it*
/// draws — the traffic lights above all — matches the palette *we* paint.
/// gpui never sets `NSAppearance`, so before this a pinned in-app theme left
/// the window chrome following the OS setting: a light window rendered
/// dark-appearance inactive traffic lights when the system was dark (user
/// report). Pinned modes name the appearance explicitly; `System` clears the
/// override (`setAppearance: nil`) so AppKit follows the OS again — resolving
/// to a name there too would freeze the chrome across OS sunset switches
/// until our own notification round-trip repainted it.
#[cfg(target_os = "macos")]
fn sync_ns_appearance(mode: AppearanceMode) {
    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};
    // NSAppearanceName constants are NSStrings whose value equals the
    // constant's own name (AppKit documents them as stable identifiers), so
    // building them from literals avoids linking the extern statics.
    let name = match mode {
        AppearanceMode::System => None,
        AppearanceMode::Light => Some(c"NSAppearanceNameAqua"),
        AppearanceMode::Dark => Some(c"NSAppearanceNameDarkAqua"),
    };
    unsafe {
        let appearance: *mut Object = match name {
            None => std::ptr::null_mut(),
            Some(name) => {
                let name: *mut Object =
                    msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
                msg_send![class!(NSAppearance), appearanceNamed: name]
            }
        };
        let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, setAppearance: appearance];
    }
}

#[cfg(not(target_os = "macos"))]
fn sync_ns_appearance(_mode: AppearanceMode) {}

/// Push the theme's window background appearance onto every open window.
pub fn reapply_window_background(cx: &mut App) {
    let Some(wanted) = cx
        .try_global::<Theme>()
        .map(|theme| theme.window_background_appearance())
    else {
        return;
    };
    for window in cx.windows() {
        window
            .update(cx, |_, window, _| {
                window.set_background_appearance(wanted);
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_mode_follows_the_os() {
        assert_eq!(
            resolve(AppearanceMode::System, Appearance::Light),
            Appearance::Light
        );
        assert_eq!(
            resolve(AppearanceMode::System, Appearance::Dark),
            Appearance::Dark
        );
    }

    #[test]
    fn pinned_modes_ignore_the_os() {
        for system in [Appearance::Light, Appearance::Dark] {
            assert_eq!(resolve(AppearanceMode::Light, system), Appearance::Light);
            assert_eq!(resolve(AppearanceMode::Dark, system), Appearance::Dark);
        }
    }

    #[test]
    fn default_mode_is_system() {
        assert_eq!(AppearanceMode::default(), AppearanceMode::System);
    }

    /// The setting round-trips through the settings file as a lowercase string.
    #[test]
    fn mode_serialises_stably() {
        for (mode, json) in [
            (AppearanceMode::System, "\"system\""),
            (AppearanceMode::Light, "\"light\""),
            (AppearanceMode::Dark, "\"dark\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<AppearanceMode>(json).unwrap(),
                mode,
                "{json} should parse back"
            );
        }
    }

    #[test]
    fn theme_wallpaper_detection_does_not_match_regular_wallpapers() {
        let data_dir = Path::new("/komet-data");
        assert!(is_theme_wallpaper(
            data_dir,
            Path::new("/komet-data/themes/sky.png")
        ));
        assert!(!is_theme_wallpaper(
            data_dir,
            Path::new("/komet-data/wallpapers/sky.png")
        ));
    }
}
