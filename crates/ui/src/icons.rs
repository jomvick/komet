//! Embedded icon assets + the gpui [`AssetSource`] that serves them.
//!
//! The set mirrors the original komet's icon usage exactly:
//! - Most glyphs come from the **Solar Icons** set (Linear weight) by 480 Design,
//!   the same set the Electron app used via `@solar-icons/react`. Solar Icons is
//!   licensed under CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/);
//!   attribution: "Solar Icons by 480 Design".
//! - The terminal tab glyphs (`terminal`, `plus`, `close`) and the stop square
//!   are ports of the hand-drawn inline SVGs in komet's `terminal-panel.tsx` /
//!   `composer-actions.tsx`.
//! - AI harness brand marks are sourced from LobeHub's
//!   `@lobehub/icons-static-svg` package and embedded as static SVGs because
//!   Komet renders with gpui. Claude's mark keeps its brand-orange tint.
//!
//! Integration marks are sourced from Simple Icons (CC0 1.0).
//!
//! Icons render via [`icon`]: `icon(icons::PAPERCLIP).size(px(16.)).text_color(…)`.

use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Result, SharedString, Styled as _, Svg, svg};

macro_rules! icon_assets {
    ($(($const_name:ident, $path:literal)),+ $(,)?) => {
        $(pub const $const_name: &str = concat!("icons/", $path, ".svg");)+

        /// Serves the embedded icons to gpui's SVG renderer.
        pub struct Assets;

        impl AssetSource for Assets {
            fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
                Ok(match path {
                    $(concat!("icons/", $path, ".svg") => Some(Cow::Borrowed(
                        include_bytes!(concat!("../assets/icons/", $path, ".svg")).as_slice(),
                    )),)+
                    _ => None,
                })
            }

            fn list(&self, path: &str) -> Result<Vec<SharedString>> {
                let all = [$(concat!("icons/", $path, ".svg")),+];
                Ok(all
                    .iter()
                    .filter(|p| p.starts_with(path))
                    .map(|p| SharedString::from(*p))
                    .collect())
            }
        }
    };
}

icon_assets![
    // Solar Icons (Linear), CC BY 4.0 — 480 Design.
    (MONITOR, "monitor"),
    (LAPTOP, "laptop"),
    (VSCODE_MARK, "vscode-mark"),
    // Storage glyph for Settings → Memory (the asset exists; it had no const).
    (HARD_DRIVE, "hard-drive"),
    (PEN_NEW_SQUARE, "pen-new-square"),
    (SORT_VERTICAL, "sort-vertical"),
    (LIST, "list"),
    (FOLDER_WITH_FILES, "folder-with-files"),
    (FOLDER, "folder"),
    // Hand-drawn git-branch glyph in the Solar Linear style (like the
    // terminal/plus/return ports) — the set has no branch icon.
    (GIT_BRANCH, "git-branch"),
    (GITHUB, "github"),
    (PULL_REQUEST, "pull-request"),
    (GIT_COMMIT, "git-commit"),
    (FILE_DIFF, "file-diff"),
    // Compact history-ref glyphs, drawn in the same linear style.
    (CLOUD, "cloud"),
    // Custom connector glyph: integrations need a distinct semantic from the
    // generic agent/widget mark used by harness configuration.
    (PLUG, "plug"),
    // Outlined calendar/list glyph for the Automations destination (drawn in
    // the Solar Linear style — the row mark and page heading share it).
    (AUTOMATION, "automation-mark"),
    // Orchestrator view: planner/executor roles in the model picker and
    // Settings → Orchestrator.
    (ORCHESTRATOR, "orchestrator"),
    (TAG, "tag"),
    // Crosshair/target glyph for the browser's "Add element" picker.
    (TARGET, "target"),
    // Cursor with click rays, matching the browser's annotation tool.
    (ANNOTATE_CURSOR, "annotate-cursor"),
    // Loupe pour la ligne « Search … » des suggestions de la barre d'adresse.
    (SEARCH, "search"),
    // Réglages du navigateur : horloge (rétention), loupe + (zoom),
    // appareil photo (dossier des captures) — style Solar Linear maison.
    (CLOCK, "clock"),
    (ZOOM_IN, "zoom-in"),
    (CAMERA, "camera"),
    // Barre d'émulation device : rotation du cadre (PR 7).
    (ROTATE, "rotate"),
    (HOME, "home"),
    (SIDEBAR_MINIMALISTIC, "sidebar-minimalistic"),
    // Mirrored variant (komet window-controls.tsx `-scale-x-100`): the LEFT
    // sidebar toggle shows the panel line on the left; gpui divs have no
    // scale transform at the pinned rev, so the flip is baked into the asset.
    (SIDEBAR_MINIMALISTIC_LEFT, "sidebar-minimalistic-left"),
    (KEY_MINIMALISTIC, "key-minimalistic"),
    // Hand-drawn shield-check glyph in the Solar Linear style (like the
    // terminal/plus/return ports) — the set has no shield icon.
    (SHIELD, "shield"),
    (KEYBOARD, "keyboard"),
    (ARROW_LEFT, "arrow-left"),
    (ARROW_RIGHT, "arrow-right"),
    (ARROW_UP, "arrow-up"),
    (ARROW_UP_RIGHT, "arrow-up-right"),
    // arrow-up mirrored (like the sidebar flip) — the Solar Linear set here
    // has no plain arrow-down.
    (ARROW_DOWN, "arrow-down"),
    // Hand-drawn return/enter arrow in the Solar Linear style (like the
    // terminal/plus/close ports) — the set has no return glyph.
    (RETURN, "return"),
    (ALT_ARROW_DOWN, "alt-arrow-down"),
    // Hand-drawn expand/maximize arrows in the Solar Linear style (like the
    // terminal/plus/return ports) — the set has no expand glyph.
    (EXPAND_ARROWS, "expand-arrows"),
    (COLLAPSE_ARROWS, "collapse-arrows"),
    (WINDOW_MINIMIZE, "window-minimize"),
    (WINDOW_MAXIMIZE, "window-maximize"),
    (WINDOW_RESTORE, "window-restore"),
    (WINDOW_CLOSE, "window-close"),
    (THINKING, "thinking"),
    // Swap arrows for the model-switch divider (zcode's "⇄ Model switched").
    (SWITCH, "switch"),
    // Hand-drawn fold-all chevrons, drawn as a family with EXPAND_ARROWS
    // (same stroke, caps, 90° joints) — Solar has no unfold-less either.
    (FOLD_VERTICAL, "fold-vertical"),
    (SPLIT_COLUMNS, "split-columns"),
    (ALT_ARROW_LEFT, "alt-arrow-left"),
    (ALT_ARROW_RIGHT, "alt-arrow-right"),
    (SMARTPHONE, "smartphone"),
    (ARCHIVE_UP_MINIMALISTIC, "archive-up-minimalistic"),
    (REFRESH, "refresh"),
    (RESTART, "restart"),
    (ADD_CIRCLE, "add-circle"),
    (TUNING, "tuning"),
    (EYE, "eye"),
    (EYE_CLOSED, "eye-closed"),
    (IMAGE, "image"),
    (PAPERCLIP, "paperclip"),
    (PEN, "pen"),
    (PIN, "pin"),
    (ARCHIVE_MINIMALISTIC, "archive-minimalistic"),
    (TRASH_BIN_MINIMALISTIC, "trash-bin-minimalistic"),
    (SETTINGS_MINIMALISTIC, "settings-minimalistic"),
    (LOGOUT_2, "logout-2"),
    (MAGNIFER, "magnifer"),
    (COMMAND, "command"),
    (DOCUMENT, "document"),
    (DOCUMENT_ADD, "document-add"),
    (GLOBAL, "global"),
    (CHECKLIST, "checklist"),
    (WIDGET, "widget"),
    (WIFI_OFF, "wifi-off"),
    (CLOSE_CIRCLE, "close-circle"),
    // Hand-drawn info glyph in the Solar Linear style (like the terminal/
    // plus/return ports) — the embedded set has no info-circle.
    (INFO_CIRCLE, "info-circle"),
    (DANGER_TRIANGLE, "danger-triangle"),
    (CHAT_ROUND_LINE, "chat-round-line"),
    // Hand-drawn bell + speaker in the Solar Linear style (like the terminal/
    // plus/return ports) — the embedded set has neither.
    (BELL, "bell"),
    (VOLUME_LOUD, "volume-loud"),
    (MICROPHONE, "microphone"),
    // Hand-drawn komet glyphs (terminal-panel.tsx / composer-actions.tsx /
    // menu-check.tsx / logo.tsx).
    (TERMINAL, "terminal"),
    (PLUS, "plus"),
    (CLOSE, "close"),
    (STOP, "stop"),
    (CHECK, "check"),
    (COPY, "copy"),
    (REPLY, "reply"),
    // Hand-drawn ellipsis in the Solar Linear style — the "…" overflow menu.
    (MORE, "more"),
    // Hand-drawn star pair in the Solar Linear style (like the terminal/
    // plus/return ports) — outline for the favorite affordance, bold for the
    // favorited state and the picker's favorites rail tab.
    (STAR, "star"),
    (STAR_BOLD, "star-bold"),
    (KOMET_LOGO, "komet-logo"),
    (COMPOSIO_MARK, "composio-mark"),
    // Official Chrome DevTools circular mark from ChromeDevTools/devtools-logo (CC BY 4.0).
    (CHROME_DEVTOOLS_MARK, "chrome-devtools-mark"),
    // Blobatar animated avatar layers
    (BLOBATAR_BODY, "blobatar-body"),
    (BLOBATAR_EYE, "blobatar-eye"),
    (BLOBATAR_EYE_WINK, "blobatar-eye-wink"),
    (BLOBATAR_MOUTH, "blobatar-mouth"),
    (BLOBATAR_BLUSH, "blobatar-blush"),
    // AI harness brand marks (LobeHub Icons; static SVG).
    (CLAUDE_MARK, "claude-mark"),
    (OPENAI_MARK, "openai-mark"),
    (CURSOR_MARK, "cursor-mark"),
    (GROK_MARK, "grok-mark"),
    (HERMES_MARK, "hermes-mark"),
    (OPENCODE_MARK, "opencode-mark"),
    (ANTIGRAVITY_MARK, "antigravity-mark"),
    (PI_MARK, "pi-mark"),
    (CLINE_MARK, "cline-mark"),
    (QODER_MARK, "qoder-mark"),
    (DEVIN_MARK, "devin-mark"),
    (MUSE_MARK, "muse-mark"),
    (COPILOT_MARK, "copilot-mark"),
    // Common model providers (LobeHub Icons; static SVG).
    (ANTHROPIC_MARK, "anthropic-mark"),
    (GEMINI_MARK, "gemini-mark"),
    (META_MARK, "meta-mark"),
    (MISTRAL_MARK, "mistral-mark"),
    (QWEN_MARK, "qwen-mark"),
    (DEEPSEEK_MARK, "deepseek-mark"),
    (COHERE_MARK, "cohere-mark"),
    (MICROSOFT_AI_MARK, "microsoft-ai-mark"),
    (NVIDIA_MARK, "nvidia-mark"),
    (PERPLEXITY_MARK, "perplexity-mark"),
    (OPENROUTER_MARK, "openrouter-mark"),
    (XAI_MARK, "xai-mark"),
    (GMAIL_MARK, "gmail-mark"),
    (GOOGLE_CALENDAR_MARK, "google-calendar-mark"),
    (GOOGLE_DRIVE_MARK, "google-drive-mark"),
    (SLACK_MARK, "slack-mark"),
    (NOTION_MARK, "notion-mark"),
    (LINEAR_MARK, "linear-mark"),
    (POSTHOG_MARK, "posthog-mark"),
    (SENTRY_MARK, "sentry-mark"),
    (STRIPE_MARK, "stripe-mark"),
    (SUPABASE_MARK, "supabase-mark"),
    (HUBSPOT_MARK, "hubspot-mark"),
    (MICROSOFT_OUTLOOK_MARK, "microsoft-outlook-mark"),
    // Language & framework file icons.
    (LANG_RUST, "lang-rust"),
    (LANG_TYPESCRIPT, "lang-typescript"),
    (LANG_JAVASCRIPT, "lang-javascript"),
    (LANG_REACT, "lang-react"),
    (LANG_PYTHON, "lang-python"),
    (LANG_GO, "lang-go"),
    (LANG_JSON, "lang-json"),
    (LANG_HTML, "lang-html"),
    (LANG_CSS, "lang-css"),
    (LANG_MARKDOWN, "lang-markdown"),
    (LANG_TOML, "lang-toml"),
    (LANG_VUE, "lang-vue"),
    (LANG_SVELTE, "lang-svelte"),
];

/// The Claude mark's brand orange (`#D97757`) — komet keeps it even on the
/// monochrome surface.
pub fn claude_brand() -> Hsla {
    gpui::rgb(0xD97757).into()
}

pub fn muse_brand() -> Hsla {
    gpui::rgb(0x131313).into()
}

/// An icon element for an embedded asset path. Size and colour are set by the
/// caller (`.size(..)`, `.text_color(..)`), matching the web app's
/// `[&_svg]:size-4` idiom.
pub fn icon(path: &'static str) -> Svg {
    svg().path(path).flex_none()
}

/// Official language/framework icon and brand tint for a workspace file path.
pub fn file_icon_for_path(path: &str) -> (&'static str, Option<Hsla>) {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if lower == "dockerfile" || lower.starts_with("dockerfile.") {
        return (COMMAND, Some(gpui::rgb(0x2496ED).into()));
    }
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match ext {
        "rs" => (LANG_RUST, Some(gpui::rgb(0xDEA584).into())),
        "ts" | "mts" | "cts" => (LANG_TYPESCRIPT, Some(gpui::rgb(0x3178C6).into())),
        "tsx" | "jsx" => (LANG_REACT, Some(gpui::rgb(0x61DAFB).into())),
        "js" | "mjs" | "cjs" => (LANG_JAVASCRIPT, Some(gpui::rgb(0xF7DF1E).into())),
        "py" | "pyi" => (LANG_PYTHON, Some(gpui::rgb(0x4B8BBE).into())),
        "go" => (LANG_GO, Some(gpui::rgb(0x00ADD8).into())),
        "json" | "jsonc" => (LANG_JSON, Some(gpui::rgb(0xCBCB41).into())),
        "html" | "htm" => (LANG_HTML, Some(gpui::rgb(0xE34F26).into())),
        "css" | "scss" | "sass" | "less" => (LANG_CSS, Some(gpui::rgb(0x42A5F5).into())),
        "md" | "mdx" => (LANG_MARKDOWN, Some(gpui::rgb(0x79B8FF).into())),
        "toml" => (LANG_TOML, Some(gpui::rgb(0xE07A5F).into())),
        "yml" | "yaml" => (LIST, Some(gpui::rgb(0xCB171E).into())),
        "vue" => (LANG_VUE, Some(gpui::rgb(0x42B883).into())),
        "svelte" => (LANG_SVELTE, Some(gpui::rgb(0xFF3E00).into())),
        "sh" | "bash" | "zsh" | "fish" => (TERMINAL, Some(gpui::rgb(0x89E051).into())),
        "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" => {
            (IMAGE, Some(gpui::rgb(0xA78BFA).into()))
        }
        _ => (DOCUMENT, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_icon_loads_and_parses() {
        let assets = Assets;
        for path in assets.list("icons/").unwrap() {
            let bytes = assets
                .load(&path)
                .unwrap()
                .unwrap_or_else(|| panic!("missing asset {path}"));
            let text = std::str::from_utf8(&bytes).expect("icon svg is utf-8");
            assert!(text.contains("<svg"), "{path} is not an svg");
            assert!(text.contains("viewBox"), "{path} lacks a viewBox");
        }
    }

    #[test]
    fn linux_caption_icons_render_visible_pixels() {
        let assets = Assets;
        let renderer = gpui::SvgRenderer::new(std::sync::Arc::new(Assets));
        for path in [
            WINDOW_MINIMIZE,
            WINDOW_MAXIMIZE,
            WINDOW_RESTORE,
            WINDOW_CLOSE,
        ] {
            let bytes = assets
                .load(path)
                .unwrap()
                .unwrap_or_else(|| panic!("missing asset {path}"));
            let image = renderer
                .render_single_frame(&bytes, 1.0)
                .unwrap_or_else(|error| panic!("failed to render {path}: {error}"));
            assert!(
                image.as_bytes(0).is_some_and(|pixels| pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[3] > 0)),
                "{path} rendered without visible pixels"
            );
        }
    }

    #[test]
    fn unknown_paths_are_none() {
        assert!(Assets.load("icons/nope.svg").unwrap().is_none());
    }

    #[test]
    fn list_filters_by_prefix() {
        assert!(!Assets.list("icons/").unwrap().is_empty());
        assert!(Assets.list("fonts/").unwrap().is_empty());
    }
}
