use super::*;
use crate::icons;
use crate::settings::browser::BrowserSettingsEvent;
use gpui_tokio::Tokio;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    /// Devices, Security, Files and Memory consolidated on one scrolling page.
    General,
    /// One card per agent: enablement, CLI install state and its logins.
    Providers,
    /// Provider quota windows + Komet-measured token usage (issue #53).
    Usage,
    Appearance,
    /// Built-in browser settings (search engine, history, zoom, captures…).
    Browser,
    /// Encrypted credential store for browser autofill + agent sign-ins.
    Vault,
    Notifications,
    Voice,
    Shortcuts,
    Archived,
    /// Local project memory: controls, projects and inspection.
    Memory,
    Sync,
    Integrations,
}

impl SettingsSection {
    pub const ALL: &[SettingsSection] = &[
        SettingsSection::General,
        SettingsSection::Providers,
        SettingsSection::Usage,
        SettingsSection::Appearance,
        SettingsSection::Browser,
        SettingsSection::Vault,
        SettingsSection::Notifications,
        SettingsSection::Voice,
        SettingsSection::Shortcuts,
        SettingsSection::Archived,
        SettingsSection::Memory,
        SettingsSection::Sync,
        SettingsSection::Integrations,
    ];

    /// Sidebar + header label (komet settings-sidebar.tsx SECTIONS / __root.tsx
    /// `settingsTitle` — the same strings in both places).
    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::General => "General",
            SettingsSection::Providers => "Providers",
            SettingsSection::Usage => "Usage",
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Browser => "Browser",
            SettingsSection::Vault => "Vault",
            SettingsSection::Notifications => "Notifications",
            SettingsSection::Voice => "Voice",
            SettingsSection::Shortcuts => "Shortcuts",
            SettingsSection::Archived => "Archived sessions",
            SettingsSection::Memory => "Memory",
            SettingsSection::Sync => "Sync",
            SettingsSection::Integrations => "Composio",
        }
    }

    pub fn label_in(self, language: crate::settings::Language) -> &'static str {
        if language == crate::settings::Language::English {
            return self.label();
        }
        match self {
            SettingsSection::General => "Général",
            SettingsSection::Providers => "Fournisseurs",
            SettingsSection::Usage => "Utilisation",
            SettingsSection::Appearance => "Apparence",
            SettingsSection::Browser => "Navigateur",
            SettingsSection::Vault => "Coffre",
            SettingsSection::Notifications => "Notifications",
            SettingsSection::Voice => "Voix",
            SettingsSection::Shortcuts => "Raccourcis",
            SettingsSection::Archived => "Sessions archivées",
            SettingsSection::Memory => "Mémoire",
            SettingsSection::Sync => "Synchronisation",
            SettingsSection::Integrations => "Composio",
        }
    }

    /// Outline glyphs identify distinct destinations. The selected destination
    /// receives a solid tile in the navigation, keeping hierarchy without
    /// reusing one generic settings icon for unrelated pages.
    pub const fn nav_icon(self) -> &'static str {
        match self {
            SettingsSection::General => icons::SETTINGS_MINIMALISTIC,
            SettingsSection::Providers => icons::WIDGET,
            SettingsSection::Usage => icons::SORT_VERTICAL,
            SettingsSection::Appearance => icons::TUNING,
            SettingsSection::Browser => icons::GLOBAL,
            SettingsSection::Vault => icons::KEY_MINIMALISTIC,
            SettingsSection::Notifications => icons::BELL,
            SettingsSection::Voice => icons::MICROPHONE,
            SettingsSection::Shortcuts => icons::KEYBOARD,
            SettingsSection::Archived => icons::ARCHIVE_MINIMALISTIC,
            SettingsSection::Memory => icons::HARD_DRIVE,
            SettingsSection::Sync => icons::CLOUD,
            SettingsSection::Integrations => icons::PLUG,
        }
    }

    /// Sidebar group caption — `None` for ungrouped entries. Groups must be
    /// contiguous in `ALL` or the caption would repeat.
    pub const fn group(self) -> Option<&'static str> {
        match self {
            SettingsSection::Providers | SettingsSection::Usage => Some("Agents"),
            SettingsSection::Appearance
            | SettingsSection::Browser
            | SettingsSection::Vault
            | SettingsSection::Notifications
            | SettingsSection::Voice
            | SettingsSection::Shortcuts => Some("App"),
            SettingsSection::Archived | SettingsSection::Memory | SettingsSection::Sync => {
                Some("Data")
            }
            _ => None,
        }
    }

    pub const fn group_in(self, language: crate::settings::Language) -> Option<&'static str> {
        if matches!(language, crate::settings::Language::English) {
            return self.group();
        }
        match self {
            SettingsSection::Providers | SettingsSection::Usage => Some("Agents"),
            SettingsSection::Appearance
            | SettingsSection::Browser
            | SettingsSection::Vault
            | SettingsSection::Notifications
            | SettingsSection::Voice
            | SettingsSection::Shortcuts => Some("Application"),
            SettingsSection::Archived | SettingsSection::Memory | SettingsSection::Sync => {
                Some("Données")
            }
            _ => None,
        }
    }
}

/// A scroll anchor inside the General settings page — the sections the
/// navigation chips jump to, in render order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneralAnchor {
    Devices,
    Security,
    Files,
    Accessibility,
}

impl GeneralAnchor {
    pub const ALL: [GeneralAnchor; 4] = [
        GeneralAnchor::Devices,
        GeneralAnchor::Security,
        GeneralAnchor::Files,
        GeneralAnchor::Accessibility,
    ];

    pub fn label(self) -> &'static str {
        match self {
            GeneralAnchor::Devices => "Devices",
            GeneralAnchor::Security => "Security",
            GeneralAnchor::Files => "Files",
            GeneralAnchor::Accessibility => "Accessibility",
        }
    }

    /// Index of this anchor's section among the General page's direct scroll
    /// children: child 0 is the header + chips block, the sections follow in
    /// [`Self::ALL`] order — `scroll_to_item` addresses them by this index.
    pub fn scroll_index(self) -> usize {
        1 + Self::ALL
            .iter()
            .position(|anchor| *anchor == self)
            .unwrap_or(0)
    }
}

/// What the main outlet shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Chat,
    Extensions,
    /// Scheduled and event-triggered agent runs (2026-12-03 automations).
    Automations,
    Settings(SettingsSection),
}

/// One right-pane surface tab: a Servo browser, workspace browser, individual
/// workspace file editor, git-diff page, embedded terminal, or subagent
/// transcript. `Picker` is the empty surface chooser.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RightSurface {
    #[default]
    Picker,
    Browser,
    Files,
    File(u64),
    Diff(u64),
    Terminal(u64),
    /// A subagent's transcript, read-only (per-subagent viz) — the handle
    /// keys [`Shell::subagent_tabs`].
    Subagent(u64),
    /// GitHub pull request details opened from the Overview menu (no `+`
    /// surface-picker button — opened exclusively from PR links).
    PullRequest(u64),
}

pub fn push_unique_right_surface(tabs: &mut Vec<RightSurface>, surface: RightSurface) -> bool {
    if tabs.contains(&surface) {
        false
    } else {
        tabs.push(surface);
        true
    }
}

pub fn workspace_file_title(path: &str) -> SharedString {
    path.rsplit('/').next().unwrap_or(path).to_string().into()
}

/// Per-chat panel open flags (komet parity: `sessionPanels` — the terminal and
/// changes panels open *per session*, in memory only; heights and every other
/// persisted setting stay global).
///
/// Everything defaults CLOSED — the right pane included (user request,
/// revising the earlier default-open: it popped open on every session you
/// visited). Opening is an explicit act, remembered per chat for the rest of
/// the app run; a fresh open with no surface tabs lands on the picker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChatPanels {
    pub terminal_open: bool,
    /// Right pane visible (the surface host — historically the Changes pane).
    pub changes_open: bool,
    /// Which surface tab renders; validated against the live tab list each
    /// frame (a closed tab falls back gracefully).
    pub right_active: RightSurface,
}

/// The session-scoped panel map. Keys are chat ids; the new-chat canvas uses
/// the empty key. Not persisted — a fresh app starts with everything closed.
#[derive(Debug, Default)]
pub struct SessionPanels {
    map: std::collections::HashMap<String, ChatPanels>,
}

impl SessionPanels {
    pub fn get(&self, key: &str) -> ChatPanels {
        self.map.get(key).copied().unwrap_or_default()
    }

    /// Flip the terminal flag for `key`; returns the new value.
    pub fn toggle_terminal(&mut self, key: &str) -> bool {
        let entry = self.map.entry(key.to_string()).or_default();
        entry.terminal_open = !entry.terminal_open;
        entry.terminal_open
    }

    /// Flip the changes flag for `key`; returns the new value.
    pub fn toggle_changes(&mut self, key: &str) -> bool {
        let entry = self.map.entry(key.to_string()).or_default();
        entry.changes_open = !entry.changes_open;
        entry.changes_open
    }

    /// Mutate `key`'s flags in place (right-pane surface bookkeeping).
    pub fn update(&mut self, key: &str, f: impl FnOnce(&mut ChatPanels)) {
        f(self.map.entry(key.to_string()).or_default());
    }
}

/// One route-history entry (komet parity: the renderer's TanStack memory
/// history — every route the user visited, browser-style).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavEntry {
    /// A chat route; the id of the selected chat ("" = the new-chat canvas).
    Chat(String),
    Extensions,
    Automations,
    Settings(SettingsSection),
}

/// Browser-style navigation history for the titlebar back/forward buttons
/// (komet window-controls.tsx semantics): every route change pushes an entry;
/// Back/Forward walk the stack without changing it; pushing while behind the
/// tip truncates the entries ahead (a new branch, exactly like a browser).
#[derive(Debug)]
pub struct NavHistory {
    entries: Vec<NavEntry>,
    index: usize,
}

impl NavHistory {
    pub fn new(initial: NavEntry) -> Self {
        Self {
            entries: vec![initial],
            index: 0,
        }
    }

    pub fn current(&self) -> &NavEntry {
        &self.entries[self.index]
    }

    /// Record a route change. Re-navigating to the current route is a no-op
    /// (selecting the already-selected chat never happened as a navigation);
    /// otherwise any forward branch is truncated and the entry appended.
    pub fn push(&mut self, entry: NavEntry) {
        if *self.current() == entry {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(entry);
        self.index += 1;
    }

    /// Swap the current entry in place without growing the stack — the native
    /// equivalent of a `replace: true` navigation (komet's boot redirect from
    /// `/` into the last-used chat leaves no dead Back target behind).
    pub fn replace(&mut self, entry: NavEntry) {
        self.entries[self.index] = entry;
    }

    pub fn can_back(&self) -> bool {
        self.index > 0
    }

    /// Memory history keeps every entry, so "behind the last entry" is exactly
    /// "can go forward" (komet window-controls.tsx).
    pub fn can_forward(&self) -> bool {
        self.index + 1 < self.entries.len()
    }

    pub fn back(&mut self) -> Option<NavEntry> {
        if !self.can_back() {
            return None;
        }
        self.index -= 1;
        Some(self.current().clone())
    }

    pub fn forward(&mut self) -> Option<NavEntry> {
        if !self.can_forward() {
            return None;
        }
        self.index += 1;
        Some(self.current().clone())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Sidebar resort glide (feature-inventory §1.6): 260ms
/// `cubic-bezier(0.22,1,0.36,1)` per-row translate, the View Transitions
/// equivalent.
pub const RESORT: MotionSpec = MotionSpec::new(260, motion::EASE_RESORT);

/// FLIP diff for a keyed list: given the previously rendered order and the new
/// order (key + row height), return each surviving key's paint-only start
/// offset `old_y - new_y` (only keys whose position actually moved). `gap` is
/// the flex gap between rows. Pure — drives the sidebar resort glide.
pub fn resort_offsets(
    old: &[(String, f32)],
    new: &[(String, f32)],
    gap: f32,
) -> std::collections::HashMap<String, f32> {
    let mut old_y = std::collections::HashMap::new();
    let mut y = 0.0_f32;
    for (key, height) in old {
        old_y.insert(key.as_str(), y);
        y += height + gap;
    }
    let mut offsets = std::collections::HashMap::new();
    let mut y = 0.0_f32;
    for (key, height) in new {
        if let Some(prev) = old_y.get(key.as_str()) {
            let dy = prev - y;
            if dy.abs() > 0.5 {
                offsets.insert(key.clone(), dy);
            }
        }
        y += height + gap;
    }
    offsets
}

/// Estimated sidebar row height for the resort diff (title line 17px inside
/// 6px vertical padding + the location subline's 14px line + 2px gap — Active
/// rows always carry the folder · device subline).
/// Session row height (FLIP estimate): space line + title + meta line
/// (harness mark, plus branch for worktrees).
pub const CHAT_ROW_HEIGHT: f32 = 61.0;
/// Flex gap between sidebar list items.
pub const SIDEBAR_LIST_GAP: f32 = 2.0;

/// Ramp height of the sidebar's scroll-edge fade (the gpui
/// [`gpui::EdgeFade`] scope — per-primitive, so text fades per glyph).
pub const SIDEBAR_GLASS_FADE_BAND: f32 = 32.0;

impl Shell {
    // ---- routes / settings ----

    /// Close the user menu through the exit animation (no-op when closed).
    pub(super) fn close_user_menu(&mut self, cx: &mut Context<Self>) {
        if self.user_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.user_menu);
            cx.notify();
        }
    }

    /// Close the session-row context menu through the exit animation.
    pub(super) fn close_chat_menu(&mut self, cx: &mut Context<Self>) {
        if self.chat_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.chat_menu);
            cx.notify();
        }
    }

    pub(super) fn open_settings(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if section != SettingsSection::General {
            self.pending_general_anchor = None;
        }
        self.route = Route::Settings(section);
        self.nav.push(NavEntry::Settings(section));
        self.settings_section_entered(section, cx);
        self.close_user_menu(cx);
        self.close_chat_menu(cx);
        cx.notify();
    }

    /// A settings section just became visible — via [`Self::open_settings`]
    /// or a back/forward [`NavEntry::Settings`]. Pages that re-probe on entry
    /// refresh here, NOT inside `settings_outlet`: that runs on every shell
    /// repaint, which would re-fire the fetch on unrelated renders.
    pub(super) fn open_extensions(&mut self, cx: &mut Context<Self>) {
        self.pending_general_anchor = None;
        self.route = Route::Extensions;
        self.nav.push(NavEntry::Extensions);
        if let Some(page) = &self.extensions_page {
            page.update(cx, |page, cx| page.on_shown(cx));
        }
        self.close_user_menu(cx);
        self.close_chat_menu(cx);
        cx.notify();
    }

    pub(super) fn extensions_outlet(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.extensions_page.is_none() {
            let state = self.state.clone();
            let page = cx.new(|cx| ExtensionsPage::new(state, cx));
            cx.subscribe(
                &page,
                |this, _, event: &crate::settings::extensions::ExtensionsPageEvent, cx| {
                    if matches!(
                        event,
                        crate::settings::extensions::ExtensionsPageEvent::OpenComposio
                    ) {
                        this.open_settings(SettingsSection::Integrations, cx);
                    }
                },
            )
            .detach();
            self.extensions_page = Some(page);
        }
        match &self.extensions_page {
            Some(page) => page.clone().into_any_element(),
            None => Empty.into_any_element(),
        }
    }

    /// Open the Automations destination (scheduled/event agent runs).
    /// Mirrors [`Self::open_extensions`]: history push, menus closed, notify.
    pub(super) fn open_automations(&mut self, cx: &mut Context<Self>) {
        self.pending_general_anchor = None;
        self.route = Route::Automations;
        self.nav.push(NavEntry::Automations);
        if let Some(page) = &self.automations_page {
            page.update(cx, |page, cx| page.on_shown(cx));
        }
        self.close_user_menu(cx);
        self.close_chat_menu(cx);
        cx.notify();
    }

    pub(super) fn open_automation_detail(&mut self, automation_id: String, cx: &mut Context<Self>) {
        self.open_automations(cx);
        let _ = self.automations_outlet(cx);
        if let Some(page) = &self.automations_page {
            page.update(cx, |page, cx| page.show_detail(automation_id, cx));
        }
    }

    /// Lazily create the shell-owned Automations page and return it renderable.
    pub(super) fn automations_outlet(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.automations_page.is_none() {
            let state = self.state.clone();
            let page = cx.new(|cx| AutomationsPage::new(state, cx));
            self.automations_sub = Some(cx.subscribe(
                &page,
                |this: &mut Shell, _, event: &AutomationsEvent, cx| match event {
                    AutomationsEvent::StartChatWithPrompt {
                        prompt,
                        harness,
                        model,
                    } => {
                        this.automation_return = None;
                        this.open_new_thread(cx);
                        this.composer.update(cx, |composer, cx| {
                            if let Some(harness) = harness {
                                composer.pickers().update(cx, |pickers, cx| {
                                    pickers.set_new_chat_model(*harness, model.clone(), cx);
                                });
                                composer.submit_text_with_mcp_and_model(
                                    prompt.clone(),
                                    *harness,
                                    model.clone(),
                                    cx,
                                );
                            } else {
                                composer.submit_text_with_mcp(prompt.clone(), cx);
                            }
                        });
                    }
                    AutomationsEvent::OpenSession {
                        chat_id,
                        automation_id,
                    } => {
                        this.automation_return = Some((chat_id.clone(), automation_id.clone()));
                        this.route = Route::Chat;
                        this.nav.push(NavEntry::Chat(chat_id.clone()));
                        this.state.update(cx, |state, cx| {
                            state.select_chat(Some(chat_id.clone()), cx);
                        });
                        this.close_user_menu(cx);
                        this.close_chat_menu(cx);
                        cx.notify();
                    }
                },
            ));
            page.update(cx, |page, cx| page.on_shown(cx));
            self.automations_page = Some(page);
        }
        match &self.automations_page {
            Some(page) => page.clone().into_any_element(),
            None => Empty.into_any_element(),
        }
    }

    fn ensure_usage_page(&mut self, cx: &mut Context<Self>) {
        if self.usage_page.is_some() {
            return;
        }
        let state = self.state.clone();
        let page = cx.new(|cx| UsagePage::new(state, cx));
        self.usage_sub = Some(cx.subscribe(
            &page,
            |this: &mut Shell, _, event: &crate::settings::usage::UsageEvent, cx| match event {
                crate::settings::usage::UsageEvent::ReportLoaded(report) => {
                    this.apply_sidebar_usage_report((**report).clone(), cx);
                }
            },
        ));
        self.usage_page = Some(page);
    }

    fn settings_section_entered(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if section == SettingsSection::Usage {
            if let Some(page) = &self.usage_page {
                page.update(cx, |page, cx| page.on_shown(cx));
            }
        } else if self.usage_page.is_none() && self.state.read(cx).engine().is_some() {
            self.ensure_usage_page(cx);
        }
    }

    /// Open Settings → General, remembering the section the caller asked for
    /// (Devices / Security / Files). The pending anchor is consumed by
    /// [`Self::settings_outlet`] once the page exists.
    pub fn open_general(&mut self, anchor: GeneralAnchor, cx: &mut Context<Self>) {
        self.pending_general_anchor = Some(anchor);
        self.open_settings(SettingsSection::General, cx);
    }

    pub(super) fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.nav.push(NavEntry::Chat(self.active_chat.clone()));
        cx.notify();
    }

    // ---- back/forward (route history) ----

    pub(super) fn navigate_back(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.nav.back() {
            self.apply_nav(entry, cx);
        }
    }

    pub(super) fn navigate_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.nav.forward() {
            self.apply_nav(entry, cx);
        }
    }

    /// Land on a history entry WITHOUT recording a new one: the stack already
    /// points at `entry` (back/forward moved the index); the selection change
    /// this triggers dedups against `current()` in [`Self::on_state_changed`].
    pub(super) fn apply_nav(&mut self, entry: NavEntry, cx: &mut Context<Self>) {
        match entry {
            NavEntry::Chat(chat_id) => {
                self.route = Route::Chat;
                let target = (!chat_id.is_empty()).then_some(chat_id);
                if self.state.read(cx).selected_chat != target {
                    self.state.update(cx, |s, cx| s.select_chat(target, cx));
                }
            }
            NavEntry::Extensions => {
                self.route = Route::Extensions;
                if let Some(page) = &self.extensions_page {
                    page.update(cx, |page, cx| page.on_shown(cx));
                }
            }
            NavEntry::Automations => {
                self.route = Route::Automations;
                if let Some(page) = &self.automations_page {
                    page.update(cx, |page, cx| page.on_shown(cx));
                }
            }
            NavEntry::Settings(section) => {
                self.route = Route::Settings(section);
                self.settings_section_entered(section, cx);
            }
        }
        self.close_user_menu(cx);
        self.close_chat_menu(cx);
        cx.notify();
    }

    /// Lazily create the entity for a settings section and return it renderable.
    pub(super) fn settings_outlet(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match section {
            SettingsSection::General => {
                self.ensure_general_pages(window, cx);
                if let Some(anchor) = self.pending_general_anchor.take()
                    && let Some(page) = &self.general_page
                {
                    page.update(cx, |page, cx| page.scroll_to(anchor, cx));
                }
                match &self.general_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Providers => {
                if self.providers_page.is_none() {
                    let state = self.state.clone();
                    self.providers_page = Some(cx.new(|cx| ProvidersPage::new(state, cx)));
                }
                match &self.providers_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Usage => {
                self.ensure_usage_page(cx);
                match &self.usage_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Appearance => {
                if self.appearance_page.is_none() {
                    self.appearance_page = Some(cx.new(AppearancePage::new));
                }
                match &self.appearance_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Browser => {
                if self.browser_page.is_none() {
                    let page = cx.new(|cx| BrowserPage::new(self.settings.browser.clone(), cx));
                    // Persiste les préférences à chaque retouche et vide les
                    // fichiers d'historique sur les actions « Clear… ».
                    self.browser_page_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &crate::settings::browser::BrowserSettingsEvent, cx| {
                            match event {
                                BrowserSettingsEvent::Changed(prefs) => {
                                    this.settings.browser = prefs.clone();
                                    this.schedule_save(cx);
                                    // Répercute sur les surfaces ouvertes
                                    // (rétention ; recherche/captures sont
                                    // lus à l'usage).
                                    for surface in this.browsers.values() {
                                        surface.update(cx, |surface, cx| {
                                            surface.update_prefs(prefs.clone(), cx);
                                        });
                                    }
                                }
                                BrowserSettingsEvent::ClearHistory => {
                                    // Mémoire + disque sur toutes les surfaces
                                    // (historique ET favoris, comme annoncé),
                                    // puis les fichiers en ceinture+bretelles.
                                    for surface in this.browsers.values() {
                                        surface.update(cx, |surface, cx| {
                                            surface.clear_history_and_favorites(cx);
                                        });
                                    }
                                    if let Err(err) =
                                        crate::browser::clear_storage_files(&this.data_dir)
                                    {
                                        tracing::warn!(error = %err, "failed to clear browser storage");
                                    }
                                }
                                // « Clear browsing data… » = le même dialogue
                                // que le menu « … » : on l'ouvre sur la surface
                                // du panneau courant (panneau droit affiché) ;
                                // sans surface, repli sur les fichiers.
                                BrowserSettingsEvent::ClearBrowsingData => {
                                    let key = this.panel_key(cx);
                                    if this.browsers.contains_key(&key) {
                                        this.add_browser_surface(cx);
                                        if let Some(surface) = this.browsers.get(&key) {
                                            let surface = surface.clone();
                                            surface.update(cx, |surface, cx| {
                                                surface.open_clear_dialog(cx);
                                            });
                                        }
                                    } else if let Err(err) =
                                        crate::browser::clear_storage_files(&this.data_dir)
                                    {
                                        tracing::warn!(error = %err, "failed to clear browser storage");
                                    }
                                }
                                BrowserSettingsEvent::Import(source_id) => {
                                    let source_id = source_id.clone();
                                    let data_dir = this.data_dir.clone();
                                    let page = this.browser_page.clone();
                                    cx.spawn(async move |this, cx| {
                                        let result = cx
                                            .background_executor()
                                            .spawn(async move {
                                                let imported = crate::browser::import::import_source(
                                                    &source_id,
                                                )?;
                                                let mut history =
                                                    crate::browser::BrowserHistory::load(&data_dir);
                                                let history_count =
                                                    history.import_entries(imported.history.clone());
                                                history.flush();
                                                Ok::<_, String>((imported, history_count))
                                            })
                                            .await;
                                        this.update(cx, |shell, cx| {
                                            let status = match result {
                                                Ok((imported, history_count)) => {
                                                    for surface in shell.browsers.values() {
                                                        let cookies = imported.cookies.clone();
                                                        surface.update(cx, |surface, _| {
                                                            surface.import_cookies(cookies);
                                                        });
                                                    }
                                                    let skipped = imported.skipped_encrypted_cookies;
                                                    let mut message = format!(
                                                        "Imported {history_count} history entries and {} cookies.",
                                                        imported.cookies.len()
                                                    );
                                                    if skipped > 0 {
                                                        message.push_str(&format!(
                                                            " {skipped} encrypted cookies were skipped."
                                                        ));
                                                    }
                                                    message
                                                }
                                                Err(error) => {
                                                    tracing::warn!(%error, "browser profile import failed");
                                                    format!("Import failed: {error}")
                                                }
                                            };
                                            if let Some(page) = page {
                                                page.update(cx, |page, cx| {
                                                    page.set_import_status(status, cx);
                                                });
                                            }
                                            cx.notify();
                                        })
                                        .ok();
                                    })
                                    .detach();
                                }
                            }
                            cx.notify();
                        },
                    ));
                    self.browser_page = Some(page);
                }
                match &self.browser_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Vault => {
                if self.vault_page.is_none() {
                    let page = cx.new(|cx| VaultPage::new(self.state.clone(), cx));
                    self.vault_page = Some(page);
                }
                match &self.vault_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Notifications => {
                if self.notifications_page.is_none() {
                    let page = cx.new(|cx| {
                        NotificationsPage::new(
                            self.settings.sound_enabled,
                            self.settings.notifications_enabled,
                            self.settings.notifications_background_only,
                            cx,
                        )
                    });
                    // Persist the flags whenever the page flips one.
                    self.notifications_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &NotificationsEvent, cx| {
                            let NotificationsEvent::Changed {
                                sound,
                                desktop,
                                background_only,
                            } = *event;
                            this.settings.sound_enabled = sound;
                            this.settings.notifications_enabled = desktop;
                            this.settings.notifications_background_only = background_only;
                            this.schedule_save(cx);
                            cx.notify();
                        },
                    ));
                    self.notifications_page = Some(page);
                }
                match &self.notifications_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Voice => {
                if self.voice_page.is_none() {
                    let page = cx.new(|cx| {
                        VoiceSettingsPage::new(self.data_dir.clone(), self.settings.voice_model, cx)
                    });
                    self.voice_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &VoiceSettingsEvent, cx| match event {
                            VoiceSettingsEvent::ModelChanged(model) => {
                                this.settings.voice_model = *model;
                                let data_dir = this.data_dir.clone();
                                this.composer.update(cx, |composer, cx| {
                                    composer.configure_voice(data_dir, *model, cx);
                                });
                                this.schedule_save(cx);
                            }
                            VoiceSettingsEvent::Install(model) => {
                                this.start_voice_install(*model, cx);
                            }
                            VoiceSettingsEvent::CancelInstall => {
                                if let Some(cancel) = this.voice_cancel.take() {
                                    let _ = cancel.send(true);
                                }
                            }
                            VoiceSettingsEvent::Remove(model) => {
                                this.start_voice_remove(*model, cx);
                            }
                        },
                    ));
                    self.voice_page = Some(page);
                }
                match &self.voice_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Shortcuts => {
                if self.shortcuts_page.is_none() {
                    let state = self.state.clone();
                    let keymap = self.settings.keymap.clone();
                    let page = cx.new(|cx| ShortcutsPage::new(state, keymap, cx));
                    // Persist + re-apply the keymap whenever the page changes it.
                    self.shortcuts_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &ShortcutsEvent, cx| {
                            let ShortcutsEvent::Changed(keymap) = event;
                            this.settings.keymap = keymap.clone();
                            apply_keymap(cx, keymap);
                            this.schedule_save(cx);
                            cx.notify();
                        },
                    ));
                    self.shortcuts_page = Some(page);
                }
                match &self.shortcuts_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Archived => {
                if self.archived_page.is_none() {
                    let state = self.state.clone();
                    self.archived_page = Some(cx.new(|cx| ArchivedPage::new(state, cx)));
                }
                match &self.archived_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Memory => {
                if self.memory_page.is_none() {
                    let state = self.state.clone();
                    self.memory_page = Some(cx.new(|cx| MemoryPage::new(state, cx)));
                }
                match &self.memory_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Sync => {
                if self.sync_page.is_none() {
                    let state = self.state.clone();
                    let page = cx.new(|cx| SyncPage::new(state, cx));
                    self.sync_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &SyncEvent, cx| {
                            let SyncEvent::OpenWorkspace(env_id) = event;
                            let env_id = env_id.clone();
                            this.close_settings(cx);
                            this.select_workspace(&env_id, cx);
                        },
                    ));
                    self.sync_page = Some(page);
                }
                match &self.sync_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Integrations => {
                if self.integrations_page.is_none() {
                    let state = self.state.clone();
                    self.integrations_page = Some(cx.new(|cx| IntegrationsPage::new(state, cx)));
                }
                match &self.integrations_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
        }
    }

    fn start_voice_install(&mut self, model: crate::voice::VoiceModel, cx: &mut Context<Self>) {
        if self.voice_cancel.is_some() {
            return;
        }
        let data_dir = self.data_dir.clone();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        self.voice_cancel = Some(cancel_tx);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let last_progress = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let progress_last = last_progress.clone();
        let progress = move |progress: crate::voice::VoiceInstallProgress| {
            let should_send = match progress {
                crate::voice::VoiceInstallProgress::Downloading {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    let previous = progress_last.load(std::sync::atomic::Ordering::Relaxed);
                    downloaded_bytes == 0
                        || downloaded_bytes.saturating_sub(previous) >= 1_000_000
                        || total_bytes == Some(downloaded_bytes)
                }
                _ => true,
            };
            if should_send {
                if let crate::voice::VoiceInstallProgress::Downloading {
                    downloaded_bytes, ..
                } = progress
                {
                    progress_last.store(downloaded_bytes, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = progress_tx.send(progress);
            }
        };
        let mut install = Tokio::spawn(cx, async move {
            crate::voice::install_model(model, &data_dir, cancel_rx, progress).await
        });
        cx.spawn(async move |this, cx| {
            loop {
                tokio::select! {
                    result = &mut install => {
                        let error = match result {
                            Ok(Ok(_)) | Ok(Err(crate::voice::VoiceError::Cancelled)) => None,
                            Ok(Err(err)) => Some(err.to_string()),
                            Err(err) => Some(err.to_string()),
                        };
                        let update = this.update(cx, |shell, cx| {
                            shell.voice_cancel = None;
                            if let Some(page) = shell.voice_page.clone() {
                                page.update(cx, |page, cx| page.finish_install(error, cx));
                            }
                            cx.notify();
                        });
                        if update.is_err() {
                            tracing::debug!("voice settings closed before model installation completed");
                        }
                        break;
                    }
                    progress = progress_rx.recv() => {
                        if let Some(progress) = progress {
                            let update = this.update(cx, |shell, cx| {
                                if let Some(page) = shell.voice_page.clone() {
                                    page.update(cx, |page, cx| page.update_progress(progress, cx));
                                }
                            });
                            if update.is_err() {
                                tracing::debug!("voice settings closed during model installation");
                                break;
                            }
                        }
                    }
                }
            }
        })
        .detach();
    }

    fn start_voice_remove(&mut self, model: crate::voice::VoiceModel, cx: &mut Context<Self>) {
        let data_dir = self.data_dir.clone();
        let remove = Tokio::spawn(
            cx,
            tokio::task::spawn_blocking(move || crate::voice::remove_model(model, &data_dir)),
        );
        cx.spawn(async move |this, cx| {
            let result = match remove.await {
                Ok(Ok(result)) => result.map_err(|err| err.to_string()),
                Ok(Err(err)) => Err(format!("Voice model removal worker failed: {err}")),
                Err(err) => Err(format!("Voice model removal task failed: {err}")),
            };
            let error = result.err();
            let update = this.update(cx, |shell, cx| {
                if let Some(page) = shell.voice_page.clone() {
                    page.update(cx, |page, cx| page.finish_remove(error, cx));
                }
            });
            if update.is_err() {
                tracing::debug!("voice settings closed before model removal completed");
            }
        })
        .detach();
    }

    /// Lazily create the embedded pages of the General section plus the
    /// `GeneralPage` hosting them. The child entities and their subscriptions
    /// stay on the Shell (same lifetime rules as the standalone pages had):
    /// settings edits persist via `schedule_save` and propagate to surfaces.
    fn ensure_general_pages(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.general_page.is_some() {
            return;
        }
        let state = self.state.clone();
        if self.devices_page.is_none() {
            self.devices_page = Some(cx.new(|cx| DevicesPage::new_embedded(state.clone(), cx)));
        }
        if self.security_page.is_none() {
            let level = state
                .read(cx)
                .data_dir
                .as_deref()
                .map(SecurityDefaults::load)
                .unwrap_or_default()
                .default_sandbox;
            let page = cx.new(|cx| SecurityPage::new_embedded(level, cx));
            self.security_sub = Some(cx.subscribe(
                &page,
                |this: &mut Shell, _, event: &SecurityEvent, cx| {
                    let SecurityEvent::DefaultSandboxChanged(level) = *event;
                    if let Some(data_dir) = this.state.read(cx).data_dir.clone() {
                        let defaults = SecurityDefaults {
                            default_sandbox: level,
                        };
                        if let Err(err) = defaults.save(&data_dir) {
                            tracing::warn!(error = %err, "security-defaults save failed");
                        }
                    }
                    this.state.update(cx, |s, _| {
                        // The default only seeds NEW chats; the level of
                        // the chat currently open (if any) is its own.
                        s.set_new_chat_access(level);
                    });
                    cx.notify();
                },
            ));
            self.security_page = Some(page);
        }
        if self.files_settings_page.is_none() {
            let page = cx.new(|cx| {
                FilesSettingsPage::new_embedded(
                    self.settings.files_autosave_delay_ms,
                    self.settings.files_editor_font_size,
                    self.settings.files_word_wrap,
                    self.settings.files_show_all,
                    cx,
                )
            });
            // Persist + propagate whenever the page flips a setting. Kept in
            // a Shell field: a `Subscription` dropped at end of scope
            // unsubscribes, which is what silently broke Files persistence.
            self.files_settings_sub = Some(cx.subscribe_in(
                &page,
                window,
                |this: &mut Shell,
                 _,
                 event: &crate::settings::files::FilesSettingsEvent,
                 window,
                 cx| {
                    use crate::settings::files::FilesSettingsEvent;
                    match *event {
                        FilesSettingsEvent::AutosaveDelayChanged(ms) => {
                            this.set_files_autosave_delay_ms(ms, cx);
                        }
                        FilesSettingsEvent::EditorFontSizeChanged(size) => {
                            this.set_files_editor_font_size(size, cx);
                        }
                        FilesSettingsEvent::WordWrapChanged(word_wrap) => {
                            this.set_files_word_wrap(word_wrap, window, cx);
                        }
                        FilesSettingsEvent::ShowAllFilesChanged(show_all) => {
                            this.set_files_show_all(show_all, cx);
                        }
                    }
                    cx.notify();
                },
            ));
            self.files_settings_page = Some(page);
        }
        let devices = self.devices_page.clone().unwrap();
        let security = self.security_page.clone().unwrap();
        let files = self.files_settings_page.clone().unwrap();
        let reduce_motion = self.settings.reduce_motion;
        let language = self.settings.language;
        let page =
            cx.new(|cx| GeneralPage::new(devices, security, files, reduce_motion, language, cx));
        self.general_page_sub = Some(cx.subscribe_in(
            &page,
            window,
            |this: &mut Shell, _, event: &crate::settings::general::GeneralSettingsEvent, _, cx| {
                match *event {
                    crate::settings::general::GeneralSettingsEvent::ReduceMotionChanged(value) => {
                        this.settings.reduce_motion = value;
                        crate::motion::set_reduced_motion(cx, value);
                        this.schedule_save(cx);
                    }
                    crate::settings::general::GeneralSettingsEvent::LanguageChanged(language) => {
                        this.settings.language = language;
                        this.schedule_save(cx);
                    }
                }
                cx.notify();
            },
        ));
        self.general_page = Some(page);
    }
}

/// Navigation memory: what the active device last looked at (session or new-task).
impl Shell {
    /// Record the current navigation for the active device (session or new-task).
    pub(super) fn remember_current_navigation(&mut self, cx: &mut Context<Self>) {
        let (device_id, selected_chat, project_id, ready) = {
            let state = self.state.read(cx);
            (
                state.local_device_id.clone(),
                state.selected_chat.clone(),
                if state.no_project {
                    None
                } else {
                    state.selected_space.clone()
                },
                state.chats_synced && state.spaces_synced,
            )
        };
        let Some(device_id) = device_id.filter(|_| ready) else {
            return;
        };
        let nav = if let Some(id) = selected_chat {
            RememberedNavigation::Session { id }
        } else {
            RememberedNavigation::NewTask { project_id }
        };
        if self.settings.last_session_by_device.get(&device_id) != Some(&nav) {
            self.settings.last_session_by_device.insert(device_id, nav);
            self.schedule_save(cx);
        }
    }

    /// Prune stale remembered entries (archived/deleted sessions, deleted projects)
    /// — same rule as `open_tabs` pruning against the doc.
    pub(super) fn prune_remembered_navigation(&mut self, cx: &mut Context<Self>) -> bool {
        let unsynced = {
            let state = self.state.read(cx);
            !state.chats_synced || !state.spaces_synced
        };
        if unsynced {
            return false;
        }

        let mut to_remove = Vec::new();
        for (device_id, nav) in &self.settings.last_session_by_device {
            let keep = match nav {
                RememberedNavigation::Session { id } => {
                    let state = self.state.read(cx);
                    let chat = state.chats.iter().find(|c| &c.id == id);
                    match chat {
                        Some(c) if !c.archived => match &c.space_id {
                            Some(sid) => state.space_row(sid).is_some(),
                            None => true,
                        },
                        _ => false,
                    }
                }
                RememberedNavigation::NewTask { project_id } => match project_id {
                    None => true,
                    Some(pid) => self.state.read(cx).space_row(pid).is_some(),
                },
            };
            if !keep {
                to_remove.push(device_id.clone());
            }
        }
        let pruned = !to_remove.is_empty();
        for id in to_remove {
            self.settings.last_session_by_device.remove(&id);
        }
        // Drop folder expansion state for deleted spaces (same rule as the
        // remembered destinations above).
        let before = self.settings.expanded_spaces.len();
        let state = self.state.read(cx);
        self.settings
            .expanded_spaces
            .retain(|id| state.space_row(id).is_some());
        // Same for a deleted session's subagent-collapse entry: a chat id that
        // is gone has nothing left to collapse, and a later chat reusing the
        // id would otherwise open hidden.
        let collapsed_before = self.settings.collapsed_subagents.len();
        self.settings
            .collapsed_subagents
            .retain(|id| state.chats.iter().any(|chat| &chat.id == id));
        if self.settings.collapsed_subagents.len() != collapsed_before {
            self.collapsed_subagents = self.settings.collapsed_subagents.clone();
        }
        pruned
            || self.settings.expanded_spaces.len() != before
            || self.settings.collapsed_subagents.len() != collapsed_before
    }
}
