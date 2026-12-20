//! Settings → Extensions: unified hub for agent-native Skills/Plugins and
//! Composio MCP Connectors.
//!
//! - **Skills** come from `LIST_HARNESS_EXTENSIONS`:
//!   - `Origin::Komet` skills live in `~/.komet/skills/<id>/SKILL.md` and are
//!     exposed to agents only when running inside Komet.
//!   - `Origin::External` skills live in each agent CLI's own config and are
//!     exposed read-only, grouped once per skill with the agent brand icons.
//! - **Connectors** combine Composio MCP integrations with agent-configured
//!   MCP servers.

use std::collections::BTreeMap;

use gpui::{
    Anchor, AnyElement, Context, Entity, Render, SharedString, Subscription, Task, Window,
    anchored, deferred, div, prelude::*, px,
};
use komet_harness::ext::{ExtItem, ExtKind, Origin};
use komet_proto::HarnessId;
use komet_rpc::methods;
use serde::Deserialize;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::icons;
use crate::pickers::harness_brand_icon;
use crate::settings::integrations::{
    ComposioRefreshState, ConnectedAccount, IntegrationApp, featured_apps, integration_logo,
    parse_apps,
};
use crate::settings::providers::harness_display_name;
use crate::settings::widgets;
use crate::state::AppState;
use crate::theme::{Theme, ink};

const LIST_PREVIEW_LIMIT: usize = 5;
const GRID_PREVIEW_LIMIT: usize = 8;
const EXPANDED_PAGE_STEP: usize = 24;

/// One inventory row: the shared `ExtItem` flattened with the engine's
/// per-agent effective enabled map (`{"claude-code": true, …}`).
#[derive(Debug, Clone, Deserialize)]
struct ExtEntry {
    #[serde(flatten)]
    item: ExtItem,
    #[serde(default)]
    enabled: BTreeMap<String, bool>,
    /// Agent slug → reason the row is read-only for that agent.
    #[serde(default)]
    read_only: BTreeMap<String, String>,
}

/// One per-agent state inside a grouped extension item.
#[derive(Clone)]
struct AgentBinding {
    uid: usize,
    agent: HarnessId,
    agent_slug: String,
    enabled: bool,
    read_only_reason: Option<String>,
    source_hint: String,
}

/// Deduplicated extension group: one skill/MCP/plugin across all agents that
/// declare it, with a precomputed lowercase search blob.
#[derive(Clone)]
struct GroupedExt {
    entry_ix: usize,
    id: String,
    kind: ExtKind,
    origin: Origin,
    name: SharedString,
    detail: Option<SharedString>,
    bindings: Vec<AgentBinding>,
    search_blob: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtTab {
    All,
    Connectors,
    Skills,
}

impl ExtTab {
    const ALL: [(ExtTab, &'static str); 3] = [
        (ExtTab::All, "All"),
        (ExtTab::Connectors, "Connectors"),
        (ExtTab::Skills, "Skills"),
    ];

    fn shows_skills_section(self) -> bool {
        matches!(self, Self::All | Self::Skills)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SectionKey {
    InstalledConnectors,
    MostUsedConnectors,
    MoreConnectors,
    KometSkills,
    YourSkills,
}

/// Precomputed filtered slices so `render()` does zero string lowercasing or
/// inventory grouping during scroll/hover frames.
#[derive(Default)]
struct CachedLists {
    agents: Vec<HarnessId>,
    /// Indices into `ExtensionsPage::grouped` (no per-keystroke item cloning).
    komet_skills: Vec<usize>,
    agent_skills: Vec<usize>,
    /// Komet-managed MCP servers (`Origin::Komet`) — installed in Komet.
    komet_mcps: Vec<usize>,
    installed_accounts: Vec<usize>,
    featured_connectors: Vec<usize>,
    extra_connectors: Vec<usize>,
}

pub enum ExtensionsPageEvent {
    OpenComposio,
}

impl gpui::EventEmitter<ExtensionsPageEvent> for ExtensionsPage {}

pub struct ExtensionsPage {
    state: Entity<AppState>,
    entries: Vec<ExtEntry>,
    grouped: Vec<GroupedExt>,
    loaded: bool,
    composio_configured: Option<bool>,
    composio_apps: Vec<IntegrationApp>,
    composio_featured: Vec<IntegrationApp>,
    composio_accounts: Vec<ConnectedAccount>,
    search_input: Entity<ComposerInput>,
    search_query: String,
    add_skill_open: bool,
    skill_id_input: Entity<ComposerInput>,
    skill_url_input: Entity<ComposerInput>,
    active_tab: ExtTab,
    filter_agent: Option<HarnessId>,
    filter_menu_open: bool,
    more_menu_open: bool,
    expanded_limits: BTreeMap<SectionKey, usize>,
    cache: CachedLists,
    inventory_refresh_task: Option<Task<()>>,
    composio_refresh_task: Option<Task<()>>,
    mutation_task: Option<Task<()>>,
    status: Option<SharedString>,
    status_is_error: bool,
    _subscriptions: Vec<Subscription>,
}

fn kind_icon(kind: ExtKind) -> &'static str {
    match kind {
        ExtKind::Skill => icons::PEN,
        ExtKind::McpServer => icons::PLUG,
        ExtKind::Plugin => icons::WIDGET,
    }
}

fn mcp_logo(id: &str, name: &str) -> Option<&'static str> {
    let id = id.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    if id.contains("composio") || name.contains("composio") {
        Some(icons::COMPOSIO_MARK)
    } else if id.contains("browser-use")
        || id.contains("browseruse")
        || name.contains("browser use")
        || name.contains("chrome devtools")
    {
        Some(icons::CHROME_DEVTOOLS_MARK)
    } else {
        integration_logo(name.trim())
            .map(|(path, _)| path)
            .or_else(|| mcp_logo_by_slug(&id))
    }
}

fn mcp_logo_by_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "gmail" => Some(icons::GMAIL_MARK),
        "googlecalendar" | "google-calendar" | "google_calendar" => {
            Some(icons::GOOGLE_CALENDAR_MARK)
        }
        "googledrive" | "google-drive" | "google_drive" => Some(icons::GOOGLE_DRIVE_MARK),
        "slack" => Some(icons::SLACK_MARK),
        "notion" => Some(icons::NOTION_MARK),
        "linear" => Some(icons::LINEAR_MARK),
        "posthog" => Some(icons::POSTHOG_MARK),
        "sentry" => Some(icons::SENTRY_MARK),
        "stripe" => Some(icons::STRIPE_MARK),
        "supabase" => Some(icons::SUPABASE_MARK),
        "hubspot" => Some(icons::HUBSPOT_MARK),
        "outlook" | "microsoftoutlook" | "microsoft-outlook" => Some(icons::MICROSOFT_OUTLOOK_MARK),
        _ => None,
    }
}

fn kind_singular(kind: ExtKind) -> &'static str {
    match kind {
        ExtKind::Skill => "Skill",
        ExtKind::McpServer => "MCP server",
        ExtKind::Plugin => "Plugin",
    }
}

/// Skills and connectors split the same way: Komet-owned installs get their
/// own section, agent-CLI-native ones are read-only under "Your …".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtBucket {
    KometSkill,
    AgentSkill,
    KometConnector,
    AgentConnector,
}

fn ext_bucket(kind: ExtKind, origin: Origin) -> ExtBucket {
    match (kind, origin) {
        (ExtKind::Skill, Origin::Komet) => ExtBucket::KometSkill,
        (ExtKind::McpServer, Origin::Komet) => ExtBucket::KometConnector,
        (ExtKind::McpServer, _) => ExtBucket::AgentConnector,
        _ => ExtBucket::AgentSkill,
    }
}

fn target_param(device: &Option<String>) -> serde_json::Value {
    match device {
        Some(device) => serde_json::json!({ "targetDeviceId": device }),
        None => serde_json::json!({}),
    }
}

fn matches_grouped_ext(
    item: &GroupedExt,
    agent_filter: Option<HarnessId>,
    query_lower: &str,
) -> bool {
    if let Some(agent) = agent_filter
        && !item.bindings.iter().any(|b| b.agent == agent)
    {
        return false;
    }
    query_lower.is_empty() || item.search_blob.contains(query_lower)
}

fn composio_catalog_loading(refresh_running: bool) -> bool {
    refresh_running
}

fn extensions_empty_state_visible(
    loaded: bool,
    has_any_content: bool,
    show_connectors: bool,
    composio_configured: Option<bool>,
) -> bool {
    loaded && !has_any_content && (!show_connectors || composio_configured == Some(true))
}

fn matches_composio_app(app: &IntegrationApp, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    app.name.to_lowercase().contains(query_lower)
        || app.slug.to_lowercase().contains(query_lower)
        || app.description.to_lowercase().contains(query_lower)
}

fn build_grouped_entries(entries: &[ExtEntry]) -> (Vec<GroupedExt>, Vec<HarnessId>) {
    let mut grouped = Vec::with_capacity(entries.len());
    let mut agents = Vec::new();
    let mut uid = 0usize;

    for (entry_ix, entry) in entries.iter().enumerate() {
        let mut bindings = Vec::new();
        let mut search_parts = vec![entry.item.name.to_lowercase(), entry.item.id.to_lowercase()];
        if let Some(detail) = &entry.item.detail {
            search_parts.push(detail.to_lowercase());
        }

        for (slug, enabled) in &entry.enabled {
            let Some(agent) = HarnessId::from_slug(slug) else {
                continue;
            };
            if !agents.contains(&agent) {
                agents.push(agent);
            }
            let source_hint = entry
                .item
                .sources
                .iter()
                .find(|s| s.agent == agent)
                .and_then(|s| s.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            search_parts.push(harness_display_name(agent).to_lowercase());
            if !source_hint.is_empty() {
                search_parts.push(source_hint.to_lowercase());
            }
            bindings.push(AgentBinding {
                uid,
                agent,
                agent_slug: slug.clone(),
                enabled: *enabled,
                read_only_reason: entry.read_only.get(slug).cloned(),
                source_hint,
            });
            uid += 1;
        }

        if bindings.is_empty() {
            continue;
        }
        bindings.sort_by_key(|b| harness_display_name(b.agent));
        grouped.push(GroupedExt {
            entry_ix,
            id: entry.item.id.clone(),
            kind: entry.item.kind,
            origin: entry.item.origin,
            name: SharedString::from(entry.item.name.clone()),
            detail: entry.item.detail.clone().map(SharedString::from),
            bindings,
            search_blob: search_parts.join(" "),
        });
    }

    agents.sort_by_key(|a| harness_display_name(*a));
    (grouped, agents)
}

impl ExtensionsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| ComposerInput::with_context("Search", "Composer", cx));
        let search_sub = cx.subscribe(
            &search_input,
            |this: &mut Self,
             input: Entity<ComposerInput>,
             event: &ComposerInputEvent,
             cx: &mut Context<Self>| {
                if matches!(event, ComposerInputEvent::Edited) {
                    this.search_query = input.read(cx).text().trim().to_string();
                    this.rebuild_cache();
                    cx.notify();
                }
            },
        );
        let skill_id_input =
            cx.new(|cx| ComposerInput::with_context("Skill id (e.g. code-review)", "Composer", cx));
        let skill_url_input = cx
            .new(|cx| ComposerInput::with_context("https://…/SKILL.md (optional)", "Composer", cx));

        let mut page = Self {
            state,
            entries: Vec::new(),
            grouped: Vec::new(),
            loaded: false,
            composio_configured: None,
            composio_apps: Vec::new(),
            composio_featured: Vec::new(),
            composio_accounts: Vec::new(),
            search_input,
            search_query: String::new(),
            add_skill_open: false,
            skill_id_input,
            skill_url_input,
            active_tab: ExtTab::All,
            filter_agent: None,
            filter_menu_open: false,
            more_menu_open: false,
            expanded_limits: BTreeMap::new(),
            cache: CachedLists::default(),
            inventory_refresh_task: None,
            composio_refresh_task: None,
            mutation_task: None,
            status: None,
            status_is_error: false,
            _subscriptions: vec![search_sub],
        };
        page.refresh(cx);
        page
    }

    pub fn on_shown(&mut self, cx: &mut Context<Self>) {
        self.refresh_inventory(cx);
        if !self.loaded {
            self.refresh(cx);
        }
    }

    fn rebuild_cache(&mut self) {
        let query_lower = self.search_query.to_lowercase();
        let agent_filter = self.filter_agent;

        let mut komet_skills = Vec::new();
        let mut agent_skills = Vec::new();
        let mut komet_mcps = Vec::new();

        for (ix, item) in self.grouped.iter().enumerate() {
            if !matches_grouped_ext(item, agent_filter, &query_lower) {
                continue;
            }
            match ext_bucket(item.kind, item.origin) {
                ExtBucket::KometSkill => komet_skills.push(ix),
                ExtBucket::AgentSkill => agent_skills.push(ix),
                ExtBucket::KometConnector => komet_mcps.push(ix),
                ExtBucket::AgentConnector => {}
            }
        }

        let installed_accounts: Vec<usize> = self
            .composio_accounts
            .iter()
            .enumerate()
            .filter(|(_, acc)| {
                query_lower.is_empty()
                    || acc.toolkit_slug.to_lowercase().contains(&query_lower)
                    || acc
                        .label
                        .as_deref()
                        .is_some_and(|l| l.to_lowercase().contains(&query_lower))
            })
            .map(|(ix, _)| ix)
            .collect();

        let featured_connectors: Vec<usize> = self
            .composio_featured
            .iter()
            .enumerate()
            .filter(|(_, app)| matches_composio_app(app, &query_lower))
            .map(|(ix, _)| ix)
            .collect();

        let extra_connectors: Vec<usize> = self
            .composio_apps
            .iter()
            .enumerate()
            .filter(|(_, app)| {
                matches_composio_app(app, &query_lower)
                    && !self.composio_featured.iter().any(|f| f.slug == app.slug)
            })
            .map(|(ix, _)| ix)
            .collect();

        self.cache.komet_skills = komet_skills;
        self.cache.agent_skills = agent_skills;
        self.cache.komet_mcps = komet_mcps;
        self.cache.installed_accounts = installed_accounts;
        self.cache.featured_connectors = featured_connectors;
        self.cache.extra_connectors = extra_connectors;
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_inventory(cx);
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            return;
        };

        if self.composio_refresh_task.is_none() {
            self.composio_refresh_task = Some(cx.spawn(async move |this, cx| {
                let configured = engine
                    .client()
                    .call(methods::GET_COMPOSIO_STATUS, serde_json::json!({}))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|value| {
                        value
                            .get("configured")
                            .and_then(serde_json::Value::as_bool)
                            .ok_or_else(|| "Invalid Composio status response".to_string())
                    });
                let composio_state = match configured {
                    Ok(false) => ComposioRefreshState::from_results(
                        Ok(false),
                        Ok(Vec::new()),
                        Ok(Vec::new()),
                    ),
                    Ok(true) => {
                        let apps = engine.client().call(
                            methods::SEARCH_COMPOSIO_INTEGRATIONS,
                            serde_json::json!({ "query": "" }),
                        );
                        let accounts = engine
                            .client()
                            .call(methods::LIST_COMPOSIO_ACCOUNTS, serde_json::json!({}));
                        let (apps, accounts) = futures::join!(apps, accounts);
                        let apps = apps.map_err(|e| e.to_string()).and_then(parse_apps);
                        let accounts = accounts.map_err(|e| e.to_string()).and_then(|value| {
                            serde_json::from_value::<Vec<ConnectedAccount>>(
                                value
                                    .get("accounts")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::Value::Array(Vec::new())),
                            )
                            .map_err(|e| e.to_string())
                        });
                        ComposioRefreshState::from_results(Ok(true), apps, accounts)
                    }
                    Err(error) => ComposioRefreshState::from_results(
                        Err(error),
                        Ok(Vec::new()),
                        Ok(Vec::new()),
                    ),
                };

                this.update(cx, |page, cx| {
                    page.composio_refresh_task = None;
                    if let Some(configured) = composio_state.configured {
                        page.composio_configured = Some(configured);
                    }
                    if composio_state.configured == Some(false) {
                        page.composio_featured.clear();
                        page.composio_apps.clear();
                        page.composio_accounts.clear();
                    } else {
                        if let Some(apps) = composio_state.apps {
                            page.composio_featured = featured_apps(apps.clone());
                            page.composio_apps = apps;
                        }
                        if let Some(accounts) = composio_state.accounts {
                            page.composio_accounts = accounts;
                        }
                    }
                    if let Some(error) = composio_state.error {
                        page.set_status(error, true);
                    }
                    page.rebuild_cache();
                    cx.notify();
                })
                .ok();
            }));
        }
    }

    fn refresh_inventory(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            return;
        };
        self.status = None;
        self.status_is_error = false;
        if self.inventory_refresh_task.is_some() {
            return;
        }
        let target = self.state.read(cx).active_workspace_device();
        self.inventory_refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_HARNESS_EXTENSIONS, target_param(&target))
                .await
                .map_err(|error| error.to_string())
                .and_then(|value| {
                    serde_json::from_value::<Vec<ExtEntry>>(value).map_err(|e| e.to_string())
                });
            this.update(cx, |page, cx| {
                page.inventory_refresh_task = None;
                match result {
                    Ok(entries) => {
                        let (grouped, agents) = build_grouped_entries(&entries);
                        page.entries = entries;
                        page.grouped = grouped;
                        page.cache.agents = agents;
                        page.loaded = true;
                        page.rebuild_cache();
                    }
                    Err(error) => page.set_status(error, true),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn mutate(
        &mut self,
        entry_ix: usize,
        agent_slug: String,
        enabled: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if self.mutation_task.is_some() {
            return;
        }
        let Some(entry) = self.entries.get(entry_ix) else {
            return;
        };
        let target = self.state.read(cx).active_workspace_device();
        let mut params = serde_json::json!({
            "kind": entry.item.kind.as_str(),
            "origin": entry.item.origin.as_str(),
            "harness": agent_slug,
            "id": entry.item.id,
            "enabled": enabled,
        });
        if let Some(device) = &target
            && let Some(object) = params.as_object_mut()
        {
            object.insert("targetDeviceId".into(), device.clone().into());
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            cx.notify();
            return;
        };
        self.mutation_task = Some(cx.spawn(async move |this, cx| {
            let write = engine
                .client()
                .call(methods::SET_HARNESS_EXTENSION_ENABLED, params)
                .await;
            let list = engine
                .client()
                .call(methods::LIST_HARNESS_EXTENSIONS, target_param(&target))
                .await
                .ok()
                .and_then(|value| serde_json::from_value::<Vec<ExtEntry>>(value).ok());
            this.update(cx, |page, cx| {
                page.mutation_task = None;
                match write {
                    Err(error) => page.set_status(error.to_string(), true),
                    Ok(_) => {
                        if let Some(entries) = list {
                            let (grouped, agents) = build_grouped_entries(&entries);
                            page.entries = entries;
                            page.grouped = grouped;
                            page.cache.agents = agents;
                            page.loaded = true;
                        } else if let Some(e) = enabled
                            && let Some(entry) = page.entries.get_mut(entry_ix)
                        {
                            entry.enabled.insert(agent_slug.clone(), e);
                            let (grouped, agents) = build_grouped_entries(&page.entries);
                            page.grouped = grouped;
                            page.cache.agents = agents;
                            page.set_status(
                                "Saved, but the inventory could not be refreshed.",
                                true,
                            );
                        }
                        page.rebuild_cache();
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn toggle(
        &mut self,
        entry_ix: usize,
        agent_slug: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.mutate(entry_ix, agent_slug, Some(!enabled), cx);
    }

    fn connect_composio(&mut self, toolkit_slug: String, cx: &mut Context<Self>) {
        if self.mutation_task.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            cx.notify();
            return;
        };
        self.set_status("Preparing secure authorization…", false);
        self.mutation_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::CONNECT_COMPOSIO_INTEGRATION,
                    serde_json::json!({ "toolkitSlug": toolkit_slug }),
                )
                .await
                .and_then(|value| {
                    value
                        .get("url")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            komet_rpc::RpcError::Failed(
                                "Composio response did not include an authorization URL".into(),
                            )
                        })
                });
            this.update(cx, |page, cx| {
                page.mutation_task = None;
                match result {
                    Ok(url) => {
                        cx.open_url(&url);
                        page.set_status(
                            "Finish authorization in your browser, then click Refresh.",
                            false,
                        );
                    }
                    Err(error) => page.set_status(error.to_string(), true),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn disconnect_composio(&mut self, account_id: String, cx: &mut Context<Self>) {
        if self.mutation_task.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            cx.notify();
            return;
        };
        self.status = None;
        self.status_is_error = false;
        self.mutation_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::DISCONNECT_COMPOSIO_ACCOUNT,
                    serde_json::json!({ "accountId": account_id }),
                )
                .await;
            this.update(cx, |page, cx| {
                page.mutation_task = None;
                match result {
                    Ok(_) => {
                        page.set_status("Connector disconnected.", false);
                        page.refresh(cx);
                    }
                    Err(error) => page.set_status(error.to_string(), true),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn install_komet_skill(&mut self, cx: &mut Context<Self>) {
        if self.mutation_task.is_some() {
            return;
        }
        let id = self.skill_id_input.read(cx).text().trim().to_string();
        let url = self.skill_url_input.read(cx).text().trim().to_string();
        if id.is_empty() {
            self.set_status("Enter a skill id to install into Komet.", true);
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            cx.notify();
            return;
        };
        let target = self.state.read(cx).active_workspace_device();
        let mut params = serde_json::json!({
            "id": id,
            "name": id,
            "sourceUrl": (!url.is_empty()).then_some(url),
        });
        if let Some(device) = &target
            && let Some(object) = params.as_object_mut()
        {
            object.insert("targetDeviceId".into(), device.clone().into());
        }
        self.status = None;
        self.status_is_error = false;
        self.mutation_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::INSTALL_KOMET_SKILL, params)
                .await;
            this.update(cx, |page, cx| {
                page.mutation_task = None;
                match result {
                    Ok(_) => {
                        page.add_skill_open = false;
                        page.skill_id_input.update(cx, |i, cx| i.set_text("", cx));
                        page.skill_url_input.update(cx, |i, cx| i.set_text("", cx));
                        page.set_status(
                            "Skill installed in Komet (isolated from agent CLIs).",
                            false,
                        );
                        page.refresh(cx);
                    }
                    Err(error) => page.set_status(error.to_string(), true),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn remove_komet_skill(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mutation_task.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.set_status("The local engine is unavailable.", true);
            cx.notify();
            return;
        };
        let target = self.state.read(cx).active_workspace_device();
        let mut params = serde_json::json!({ "id": id });
        if let Some(device) = &target
            && let Some(object) = params.as_object_mut()
        {
            object.insert("targetDeviceId".into(), device.clone().into());
        }
        self.status = None;
        self.status_is_error = false;
        self.mutation_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::REMOVE_KOMET_SKILL, params)
                .await;
            this.update(cx, |page, cx| {
                page.mutation_task = None;
                match result {
                    Ok(_) => {
                        page.set_status("Komet skill removed.", false);
                        page.refresh(cx);
                    }
                    Err(error) => page.set_status(error.to_string(), true),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_status(&mut self, message: impl Into<SharedString>, is_error: bool) {
        self.status = Some(message.into());
        self.status_is_error = is_error;
    }

    fn clear_filters(&mut self, cx: &mut Context<Self>) {
        self.active_tab = ExtTab::All;
        self.filter_agent = None;
        self.search_query.clear();
        self.search_input.update(cx, |input, cx| {
            input.set_text("", cx);
        });
        self.rebuild_cache();
        cx.notify();
    }

    fn section_limit(&self, key: SectionKey, default_limit: usize) -> usize {
        self.expanded_limits
            .get(&key)
            .copied()
            .unwrap_or(default_limit)
    }

    fn toggle_section_expand(
        &mut self,
        key: SectionKey,
        total: usize,
        default_limit: usize,
        cx: &mut Context<Self>,
    ) {
        let current = self.section_limit(key, default_limit);
        if current >= total {
            self.expanded_limits.remove(&key);
        } else {
            self.expanded_limits
                .insert(key, (current + EXPANDED_PAGE_STEP).min(total));
        }
        cx.notify();
    }

    fn render_section_header(
        &self,
        theme: &Theme,
        title: impl Into<SharedString>,
        count: usize,
        key: SectionKey,
        default_limit: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let current_limit = self.section_limit(key, default_limit);
        let can_expand = count > default_limit;
        let fully_expanded = current_limit >= count;
        let id_suffix = match key {
            SectionKey::InstalledConnectors => "installed-connectors",
            SectionKey::MostUsedConnectors => "most-used-connectors",
            SectionKey::MoreConnectors => "more-connectors",
            SectionKey::KometSkills => "komet-skills",
            SectionKey::YourSkills => "your-skills",
        };
        let label = if fully_expanded {
            "Show less".to_string()
        } else if current_limit > default_limit {
            format!("Show more ({} left)", count - current_limit)
        } else {
            "Show all".to_string()
        };

        div()
            .mt(px(28.0))
            .mb(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title.into()),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(SharedString::from(format!("{count}"))),
                    ),
            )
            .when(can_expand, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("ext-expand-{id_suffix}")))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .px(px(6.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .text_size(px(12.5))
                        .text_color(theme.text_muted)
                        .cursor_pointer()
                        .hover(|s| s.text_color(theme.text).bg(ink(0.04)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_section_expand(key, count, default_limit, cx);
                        }))
                        .child(SharedString::from(label))
                        .child(
                            icons::icon(if fully_expanded {
                                icons::ARROW_UP
                            } else {
                                icons::ARROW_RIGHT
                            })
                            .size(px(12.0))
                            .text_color(theme.text_muted),
                        ),
                )
            })
    }

    /// One Komet-installed skill row (`Origin::Komet`) with clickable per-agent
    /// chips and a Remove action.
    fn render_komet_skill_row(
        &self,
        theme: &Theme,
        item: &GroupedExt,
        mutating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let remove_id = item.id.clone();
        let entry_ix = item.entry_ix;
        let subtitle = item
            .detail
            .clone()
            .unwrap_or_else(|| SharedString::from("Komet skill · ~/.komet/skills"));

        div()
            .py(px(12.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(theme.border.opacity(0.65))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_none()
                    .size(px(32.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border.opacity(0.65))
                    .bg(ink(0.04))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icons::icon(icons::PEN)
                            .size(px(15.0))
                            .text_color(theme.text_muted),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(widgets::row_title(theme, item.name.clone()))
                            .child(verified_badge(theme)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .children(item.bindings.iter().map(|b| {
                        let (agent_icon, agent_tint) = harness_brand_icon(b.agent);
                        let slug = b.agent_slug.clone();
                        let enabled = b.enabled;
                        let uid = b.uid;
                        div()
                            .id(gpui::ElementId::named_usize("ext-komet-agent", uid))
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if enabled {
                                theme.border_strong.opacity(0.7)
                            } else {
                                theme.border.opacity(0.4)
                            })
                            .bg(if enabled { ink(0.07) } else { ink(0.02) })
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!enabled, |el| el.opacity(0.35))
                            .when(!mutating, |el| {
                                el.cursor_pointer().hover(|s| s.bg(ink(0.11))).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle(entry_ix, slug.clone(), enabled, cx);
                                    }),
                                )
                            })
                            .child(
                                icons::icon(agent_icon)
                                    .size(px(12.0))
                                    .text_color(agent_tint.unwrap_or(theme.text_muted)),
                            )
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ext-rm-{}", item.id)))
                    .flex_none()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .when(!mutating, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.text_color(theme.danger).bg(ink(0.05)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_komet_skill(remove_id.clone(), cx);
                            }))
                    })
                    .when(mutating, |el| el.opacity(0.4))
                    .child("Remove"),
            )
            .into_any_element()
    }

    /// Grouped read-only agent CLI skill/plugin card: rendered ONCE per unique
    /// skill with the logos of all agents where it is installed.
    fn render_grouped_skill_card(&self, theme: &Theme, item: &GroupedExt) -> AnyElement {
        let description = item.detail.clone().unwrap_or_else(|| {
            let hint = item
                .bindings
                .first()
                .map(|b| b.source_hint.as_str())
                .filter(|h| !h.is_empty());
            match hint {
                Some(h) => SharedString::from(format!("Configured in {h}")),
                None => SharedString::from("Agent CLI skill"),
            }
        });

        let agent_count = item.bindings.len();
        let agent_label: SharedString = if agent_count == 1 {
            SharedString::from(harness_display_name(item.bindings[0].agent))
        } else {
            SharedString::from(format!("{agent_count} agents"))
        };

        div()
            .flex_1()
            .min_w_0()
            .py(px(14.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(theme.border.opacity(0.65))
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .child(
                div()
                    .flex_none()
                    .size(px(36.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme.border.opacity(0.7))
                    .bg(ink(0.045))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icons::icon(kind_icon(item.kind))
                            .size(px(16.0))
                            .text_color(theme.text_muted),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(widgets::row_title(theme, item.name.clone()))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(description),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted.opacity(0.75))
                            .child(SharedString::from(kind_singular(item.kind)))
                            .child("·")
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .children(item.bindings.iter().map(|b| {
                                        let (agent_icon, agent_tint) = harness_brand_icon(b.agent);
                                        icons::icon(agent_icon)
                                            .size(px(12.0))
                                            .text_color(agent_tint.unwrap_or(theme.text_muted))
                                    })),
                            )
                            .child(agent_label),
                    ),
            )
            .into_any_element()
    }

    /// Agent-configured MCP server row (in Connectors).
    fn render_agent_mcp_row(
        &self,
        theme: &Theme,
        item: &GroupedExt,
        mutating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(first) = item.bindings.first() else {
            return div().into_any_element();
        };
        let entry_ix = item.entry_ix;
        let slug = first.agent_slug.clone();
        let enabled = first.enabled;
        let read_only = first.read_only_reason.is_some();
        let uid = first.uid;
        let subtitle = item
            .detail
            .clone()
            .unwrap_or_else(|| SharedString::from(harness_display_name(first.agent)));

        div()
            .py(px(12.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(theme.border.opacity(0.65))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_none()
                    .size(px(32.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border.opacity(0.65))
                    .bg(ink(0.04))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if let Some(path) = mcp_logo(&item.id, item.name.as_ref()) {
                        icons::icon(path).size(px(18.0))
                    } else {
                        icons::icon(icons::PLUG)
                            .size(px(15.0))
                            .text_color(theme.text_muted)
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(widgets::row_title(theme, item.name.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .children(item.bindings.iter().map(|b| {
                                let (agent_icon, agent_tint) = harness_brand_icon(b.agent);
                                icons::icon(agent_icon)
                                    .size(px(11.0))
                                    .text_color(agent_tint.unwrap_or(theme.text_muted))
                            }))
                            .child(div().min_w_0().truncate().child(subtitle)),
                    ),
            )
            .when(!read_only, |el| {
                let toggle = widgets::toggle_switch(theme, enabled)
                    .id(gpui::ElementId::named_usize("ext-mcp-toggle", uid));
                if mutating {
                    el.child(toggle.opacity(0.4))
                } else {
                    el.child(toggle.cursor_pointer().on_click(cx.listener(
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle(entry_ix, slug.clone(), enabled, cx);
                        },
                    )))
                }
            })
            .into_any_element()
    }

    fn render_composio_installed_row(
        &self,
        theme: &Theme,
        account: &ConnectedAccount,
        app_name: &str,
        mutating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let account_id = account.id.clone();
        let subtitle = match &account.label {
            Some(label) if !label.is_empty() => {
                format!("Composio MCP · {label} · {}", account.status)
            }
            _ => format!("Composio MCP · {}", account.status),
        };
        let logo_app = self
            .composio_apps
            .iter()
            .find(|app| app.slug.eq_ignore_ascii_case(&account.toolkit_slug))
            .cloned()
            .unwrap_or_else(|| IntegrationApp {
                slug: account.toolkit_slug.clone(),
                name: app_name.to_string(),
                description: String::new(),
                no_auth: false,
            });

        div()
            .py(px(12.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(theme.border.opacity(0.65))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(composio_logo_tile(theme, &logo_app, 32.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(widgets::row_title(theme, app_name.to_string()))
                            .child(verified_badge(theme)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(subtitle)),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ext-comp-disc-{}", account.id)))
                    .flex_none()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(theme.border)
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .when(!mutating, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.disconnect_composio(account_id.clone(), cx);
                            }))
                    })
                    .when(mutating, |el| el.opacity(0.4))
                    .child("Disconnect"),
            )
            .into_any_element()
    }

    fn render_composio_grid_item(
        &self,
        theme: &Theme,
        app: &IntegrationApp,
        connected_account: Option<&ConnectedAccount>,
        mutating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let slug = app.slug.clone();
        let is_connected = connected_account.is_some();
        let disconnect_id = connected_account.map(|a| a.id.clone());
        let description = if app.description.trim().is_empty() {
            format!("Connect {} via Composio MCP", app.name)
        } else {
            app.description.clone()
        };

        div()
            .flex_1()
            .min_w_0()
            .py(px(14.0))
            .px(px(4.0))
            .border_b_1()
            .border_color(theme.border.opacity(0.65))
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .child(composio_logo_tile(theme, app, 36.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(widgets::row_title(theme, app.name.clone()))
                            .child(verified_badge(theme)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(description)),
                    )
                    .child(
                        div()
                            .mt(px(3.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted.opacity(0.72))
                            .child("Connector")
                            .child("·")
                            .child("By Composio"),
                    ),
            )
            .child(div().pt(px(2.0)).flex_none().child(if is_connected {
                div()
                    .id(SharedString::from(format!("ext-comp-conn-{}", app.slug)))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(theme.success.opacity(0.12))
                    .text_size(px(11.0))
                    .text_color(theme.success_muted.opacity(0.95))
                    .when(!mutating, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(theme.success.opacity(0.20)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(id) = &disconnect_id {
                                    this.disconnect_composio(id.clone(), cx);
                                }
                            }))
                    })
                    .when(mutating, |el| el.opacity(0.4))
                    .child("Connected")
            } else {
                div()
                    .id(SharedString::from(format!("ext-comp-add-{}", app.slug)))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(theme.border)
                    .text_size(px(11.5))
                    .text_color(theme.text)
                    .when(!mutating, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(ink(0.07)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.connect_composio(slug.clone(), cx);
                            }))
                    })
                    .when(mutating, |el| el.opacity(0.4))
                    .child("Connect")
            }))
            .into_any_element()
    }

    fn render_two_col_grid(&self, items: Vec<AnyElement>) -> gpui::Div {
        let mut iter = items.into_iter();
        let mut grid = div().flex().flex_col();
        while let Some(left) = iter.next() {
            let right = iter
                .next()
                .unwrap_or_else(|| div().flex_1().min_w_0().into_any_element());
            grid = grid.child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .gap(px(28.0))
                    .child(left)
                    .child(right),
            );
        }
        grid
    }

    fn render_categories_section(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        const CATEGORIES: [(&str, &str, &str); 16] = [
            (icons::COMMAND, "APIs", "api"),
            (icons::GIT_BRANCH, "Automation", "workflow"),
            (icons::HARD_DRIVE, "Databases", "sql"),
            (icons::TERMINAL, "Code", "git"),
            (icons::IMAGE, "Design & Media", "design"),
            (icons::DOCUMENT, "Documentation", "docs"),
            (icons::CHAT_ROUND_LINE, "Email & Messaging", "mail"),
            (icons::FOLDER, "Files & Docs", "drive"),
            (icons::LAPTOP, "Engineering", "issue"),
            (icons::CLOUD, "Cloud & Servers", "cloud"),
            (icons::TAG, "Marketing", "marketing"),
            (icons::CHECKLIST, "Tasks & Issues", "task"),
            (icons::GLOBAL, "Websites", "web"),
            (icons::SORT_VERTICAL, "Analytics", "analytics"),
            (icons::THINKING, "AI & Agents", "ai"),
            (icons::SETTINGS_MINIMALISTIC, "Tools", "tool"),
        ];

        let mut rows = div().mt(px(8.0)).flex().flex_col().gap(px(4.0));
        for chunk in CATEGORIES.chunks(4) {
            let mut row = div().flex().flex_row().items_center().gap(px(16.0));
            for &(icon_path, label, query) in chunk {
                row = row.child(
                    div()
                        .id(SharedString::from(format!("ext-cat-{label}")))
                        .flex_1()
                        .min_w_0()
                        .py(px(7.0))
                        .px(px(6.0))
                        .rounded(px(7.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(ink(0.05)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.active_tab = ExtTab::Connectors;
                            this.search_query = query.to_string();
                            this.search_input.update(cx, |input, cx| {
                                input.set_text(query, cx);
                            });
                            this.rebuild_cache();
                            cx.notify();
                        }))
                        .child(
                            icons::icon(icon_path)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.5))
                                .text_color(theme.text)
                                .child(label),
                        ),
                );
            }
            rows = rows.child(row);
        }

        div()
            .mt(px(28.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Categories"),
            )
            .child(rows)
    }

    fn render_toolbar(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let has_query = !self.search_query.is_empty();
        let has_agent_filter = self.filter_agent.is_some();

        div()
            .mt(px(18.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(34.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(ink(0.04))
                    .px(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        icons::icon(icons::MAGNIFER)
                            .size(px(14.0))
                            .text_color(theme.text_muted.opacity(0.75)),
                    )
                    .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                    .when(has_query, |el| {
                        el.child(
                            div()
                                .id("ext-search-clear")
                                .flex_none()
                                .size(px(18.0))
                                .rounded(px(4.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(ink(0.08)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.search_query.clear();
                                    this.search_input.update(cx, |input, cx| {
                                        input.set_text("", cx);
                                    });
                                    this.rebuild_cache();
                                    cx.notify();
                                }))
                                .child(
                                    icons::icon(icons::CLOSE)
                                        .size(px(11.0))
                                        .text_color(theme.text_muted),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(34.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(ink(0.03))
                    .p(px(2.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .children(ExtTab::ALL.into_iter().map(|(tab, label)| {
                        let active = self.active_tab == tab;
                        div()
                            .id(SharedString::from(format!("ext-tab-{label}")))
                            .h_full()
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                gpui::FontWeight::MEDIUM
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if active { theme.text } else { theme.text_muted })
                            .when(active, |el| {
                                el.bg(ink(0.10))
                                    .border_1()
                                    .border_color(theme.border_strong.opacity(0.6))
                            })
                            .when(!active, |el| {
                                el.hover(|s| s.text_color(theme.text).bg(ink(0.04)))
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.active_tab = tab;
                                cx.notify();
                            }))
                            .child(label)
                    })),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("ext-agent-filter")
                            .size(px(34.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(if has_agent_filter {
                                theme.border_strong
                            } else {
                                theme.border
                            })
                            .bg(if has_agent_filter {
                                ink(0.09)
                            } else {
                                ink(0.03)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(ink(0.07)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.more_menu_open = false;
                                this.filter_menu_open = !this.filter_menu_open;
                                cx.notify();
                            }))
                            .child(icons::icon(icons::TUNING).size(px(15.0)).text_color(
                                if has_agent_filter {
                                    theme.accent
                                } else {
                                    theme.text_muted
                                },
                            )),
                    )
                    .when(self.filter_menu_open, |el| {
                        el.child(self.render_agent_menu(theme, cx))
                    }),
            )
            .when(self.active_tab != ExtTab::Connectors, |bar| {
                bar.child(
                    div()
                        .id("ext-add-skill-btn")
                        .flex_none()
                        .h(px(34.0))
                        .px(px(13.0))
                        .rounded(px(8.0))
                        .bg(theme.text)
                        .text_color(theme.on_solid)
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.88))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.add_skill_open = !this.add_skill_open;
                            cx.notify();
                        }))
                        .child(
                            icons::icon(icons::PLUS)
                                .size(px(13.0))
                                .text_color(theme.on_solid),
                        )
                        .child("Add skill"),
                )
            })
    }

    fn render_agent_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut items: Vec<(Option<HarnessId>, SharedString)> =
            vec![(None, SharedString::from("All agents"))];
        for agent in &self.cache.agents {
            items.push((
                Some(*agent),
                SharedString::from(harness_display_name(*agent)),
            ));
        }

        deferred(
            anchored()
                .anchor(Anchor::TopRight)
                .snap_to_window_with_margin(px(8.0))
                .child(
                    div()
                        .id("ext-agent-menu-surface")
                        .mt(px(4.0))
                        .min_w(px(180.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border_strong)
                        .bg(theme.surface_overlay)
                        .p(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.filter_menu_open = false;
                            cx.notify();
                        }))
                        .children(items.into_iter().map(|(agent, label)| {
                            let selected = self.filter_agent == agent;
                            div()
                                .id(SharedString::from(format!("ext-agent-opt-{label}")))
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .text_size(px(12.5))
                                .text_color(if selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .when(selected, |el| el.bg(ink(0.08)))
                                .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.filter_agent = agent;
                                    this.filter_menu_open = false;
                                    this.rebuild_cache();
                                    cx.notify();
                                }))
                                .child(label)
                                .when(selected, |el| {
                                    el.child(
                                        icons::icon(icons::CHECK)
                                            .size(px(12.0))
                                            .text_color(theme.accent),
                                    )
                                })
                        })),
                ),
        )
        .into_any_element()
    }

    fn render_more_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let all_expanded = !self.expanded_limits.is_empty();
        deferred(
            anchored()
                .anchor(Anchor::TopRight)
                .snap_to_window_with_margin(px(8.0))
                .child(
                    div()
                        .id("ext-more-menu-surface")
                        .mt(px(4.0))
                        .min_w(px(176.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border_strong)
                        .bg(theme.surface_overlay)
                        .p(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.more_menu_open = false;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id("ext-more-refresh")
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .text_size(px(12.5))
                                .text_color(theme.text_muted)
                                .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.more_menu_open = false;
                                    this.refresh(cx);
                                }))
                                .child("Refresh inventory"),
                        )
                        .child(
                            div()
                                .id("ext-more-toggle-expand")
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .text_size(px(12.5))
                                .text_color(theme.text_muted)
                                .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.more_menu_open = false;
                                    if all_expanded {
                                        this.expanded_limits.clear();
                                    } else {
                                        for key in [
                                            SectionKey::InstalledConnectors,
                                            SectionKey::MostUsedConnectors,
                                            SectionKey::MoreConnectors,
                                            SectionKey::KometSkills,
                                            SectionKey::YourSkills,
                                        ] {
                                            this.expanded_limits.insert(key, EXPANDED_PAGE_STEP);
                                        }
                                    }
                                    cx.notify();
                                }))
                                .child(if all_expanded {
                                    "Collapse sections"
                                } else {
                                    "Expand sections"
                                }),
                        )
                        .child(
                            div()
                                .id("ext-more-clear-filters")
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .text_size(px(12.5))
                                .text_color(theme.text_muted)
                                .hover(|s| s.bg(ink(0.06)).text_color(theme.text))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.more_menu_open = false;
                                    this.clear_filters(cx);
                                }))
                                .child("Clear filters"),
                        ),
                ),
        )
        .into_any_element()
    }
}

fn composio_logo_url(slug: &str) -> Option<String> {
    let slug = slug.trim().to_ascii_lowercase();
    if slug.is_empty()
        || slug.len() > 128
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    Some(format!("https://logos.composio.dev/api/{slug}"))
}

fn composio_logo_tile(theme: &Theme, app: &IntegrationApp, size_px: f32) -> gpui::Div {
    let icon_el: AnyElement = if let Some((path, color)) = integration_logo(&app.name) {
        icons::icon(path)
            .size(px(size_px * 0.5))
            .text_color(color)
            .into_any_element()
    } else if let Some(url) = composio_logo_url(&app.slug) {
        let initial = app
            .name
            .chars()
            .next()
            .unwrap_or('?')
            .to_ascii_uppercase()
            .to_string();
        let fallback_theme = theme.clone();
        gpui::img(url)
            .size(px(size_px * 0.62))
            .with_fallback(move || {
                div()
                    .text_size(px(size_px * 0.38))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(fallback_theme.text)
                    .child(initial.clone())
                    .into_any_element()
            })
            .into_any_element()
    } else {
        div()
            .text_size(px(size_px * 0.38))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.text)
            .child(
                app.name
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_ascii_uppercase()
                    .to_string(),
            )
            .into_any_element()
    };
    div()
        .flex_none()
        .size(px(size_px))
        .rounded(px(9.0))
        .border_1()
        .border_color(theme.border.opacity(0.7))
        .bg(ink(0.045))
        .flex()
        .items_center()
        .justify_center()
        .child(icon_el)
}

fn verified_badge(theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .size(px(14.0))
        .rounded_full()
        .bg(ink(0.09))
        .flex()
        .items_center()
        .justify_center()
        .child(
            icons::icon(icons::CHECK)
                .size(px(9.0))
                .text_color(theme.text_muted),
        )
}

impl Render for ExtensionsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let loaded = self.loaded;
        let mutating = self.mutation_task.is_some();
        let status = self.status.clone();
        let status_is_error = self.status_is_error;
        let is_searching = !self.search_query.is_empty();
        let is_filtered =
            is_searching || self.active_tab != ExtTab::All || self.filter_agent.is_some();

        let show_connectors = matches!(self.active_tab, ExtTab::All | ExtTab::Connectors);
        let show_skills = matches!(self.active_tab, ExtTab::All | ExtTab::Skills);

        let installed_total = self.cache.installed_accounts.len() + self.cache.komet_mcps.len();
        let featured_total = self.cache.featured_connectors.len();
        let extra_total = self.cache.extra_connectors.len();
        let komet_skills_total = self.cache.komet_skills.len();
        let agent_skills_total = self.cache.agent_skills.len();
        let composio_missing = self.composio_configured == Some(false);

        let has_any_content = (show_connectors
            && (installed_total > 0 || featured_total > 0 || extra_total > 0))
            || (show_skills && (komet_skills_total > 0 || agent_skills_total > 0));

        // Installed connectors (1-column list, capped)
        let installed_limit =
            self.section_limit(SectionKey::InstalledConnectors, LIST_PREVIEW_LIMIT);
        let mut installed_connector_items: Vec<AnyElement> = Vec::new();
        if show_connectors {
            for &acc_ix in self.cache.installed_accounts.iter().take(installed_limit) {
                let acc = &self.composio_accounts[acc_ix];
                let app_name = self
                    .composio_apps
                    .iter()
                    .find(|a| a.slug.eq_ignore_ascii_case(&acc.toolkit_slug))
                    .map(|a| a.name.as_str())
                    .unwrap_or(&acc.toolkit_slug);
                installed_connector_items
                    .push(self.render_composio_installed_row(&theme, acc, app_name, mutating, cx));
            }
            let remaining = installed_limit.saturating_sub(installed_connector_items.len());
            for &ix in self.cache.komet_mcps.iter().take(remaining) {
                installed_connector_items.push(self.render_agent_mcp_row(
                    &theme,
                    &self.grouped[ix],
                    mutating,
                    cx,
                ));
            }
        }

        // Most used connectors (2-column grid, capped)
        let most_used_default = if self.active_tab == ExtTab::Connectors {
            12
        } else {
            GRID_PREVIEW_LIMIT
        };
        let most_used_limit = if is_searching {
            EXPANDED_PAGE_STEP
        } else {
            self.section_limit(SectionKey::MostUsedConnectors, most_used_default)
        };
        let most_used_items: Vec<AnyElement> = if show_connectors {
            self.cache
                .featured_connectors
                .iter()
                .take(most_used_limit)
                .map(|&ix| {
                    let app = &self.composio_featured[ix];
                    let connected = self
                        .composio_accounts
                        .iter()
                        .find(|a| a.toolkit_slug.eq_ignore_ascii_case(&app.slug));
                    self.render_composio_grid_item(&theme, app, connected, mutating, cx)
                })
                .collect()
        } else {
            Vec::new()
        };

        // More connectors (paginated, visible on both All and Connectors)
        let more_limit = self.section_limit(SectionKey::MoreConnectors, GRID_PREVIEW_LIMIT);
        let more_connector_items: Vec<AnyElement> = if show_connectors {
            self.cache
                .extra_connectors
                .iter()
                .take(more_limit)
                .map(|&ix| {
                    let app = &self.composio_apps[ix];
                    let connected = self
                        .composio_accounts
                        .iter()
                        .find(|a| a.toolkit_slug.eq_ignore_ascii_case(&app.slug));
                    self.render_composio_grid_item(&theme, app, connected, mutating, cx)
                })
                .collect()
        } else {
            Vec::new()
        };

        // Installed in Komet skills (1-column list, capped)
        let komet_limit = self.section_limit(SectionKey::KometSkills, LIST_PREVIEW_LIMIT);
        let visible_komet_skills: Vec<AnyElement> = if show_skills {
            self.cache
                .komet_skills
                .iter()
                .take(komet_limit)
                .map(|&ix| self.render_komet_skill_row(&theme, &self.grouped[ix], mutating, cx))
                .collect()
        } else {
            Vec::new()
        };

        // Your skills: one card per unique skill, with the logos of every agent
        // that declares it (never one row per agent).
        let your_skills_limit = self.section_limit(SectionKey::YourSkills, GRID_PREVIEW_LIMIT);
        let visible_your_skills: Vec<AnyElement> = if show_skills {
            self.cache
                .agent_skills
                .iter()
                .take(your_skills_limit)
                .map(|&ix| self.render_grouped_skill_card(&theme, &self.grouped[ix]))
                .collect()
        } else {
            Vec::new()
        };

        div()
            .id("extensions-page")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .max_w(px(860.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(32.0))
                    .pb(px(64.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(22.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("Extensions"),
                            )
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        div()
                                            .id("ext-more-btn")
                                            .size(px(30.0))
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(ink(0.06)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.filter_menu_open = false;
                                                this.more_menu_open = !this.more_menu_open;
                                                cx.notify();
                                            }))
                                            .child(
                                                icons::icon(icons::MORE)
                                                    .size(px(16.0))
                                                    .text_color(theme.text_muted),
                                            ),
                                    )
                                    .when(self.more_menu_open, |el| {
                                        el.child(self.render_more_menu(&theme, cx))
                                    }),
                            ),
                    )
                    .child(self.render_toolbar(&theme, cx))
                    .when(
                        self.add_skill_open && self.active_tab != ExtTab::Connectors,
                        |page| {
                        page.child(
                            div()
                                .mt(px(12.0))
                                .p(px(14.0))
                                .rounded(px(10.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(ink(0.03))
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("Install a skill into Komet (available to agents inside Komet only — never modifies agent CLI configs)"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .w(px(210.0))
                                                .h(px(32.0))
                                                .rounded(px(7.0))
                                                .border_1()
                                                .border_color(theme.border)
                                                .bg(ink(0.04))
                                                .px(px(8.0))
                                                .flex()
                                                .items_center()
                                                .child(self.skill_id_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .h(px(32.0))
                                                .rounded(px(7.0))
                                                .border_1()
                                                .border_color(theme.border)
                                                .bg(ink(0.04))
                                                .px(px(8.0))
                                                .flex()
                                                .items_center()
                                                .child(self.skill_url_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .id("ext-install-skill-submit")
                                                .flex_none()
                                                .h(px(32.0))
                                                .px(px(12.0))
                                                .rounded(px(7.0))
                                                .bg(theme.text)
                                                .text_color(theme.on_solid)
                                                .text_size(px(12.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .flex()
                                                .items_center()
                                                .when(!mutating, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| s.opacity(0.88))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.install_komet_skill(cx);
                                                        }))
                                                })
                                                .when(mutating, |el| el.opacity(0.4))
                                                .child("Install"),
                                        ),
                                ),
                        )
                    })
                    .when_some(status, |page, message| {
                        page.child(if status_is_error {
                            widgets::error_strip(&theme, message)
                        } else {
                            widgets::warning_strip(&theme, message)
                        })
                        .when(status_is_error, |strip| {
                            strip.child(
                                div()
                                    .id("ext-retry")
                                    .flex_none()
                                    .mt(px(2.0))
                                    .text_size(px(11.5))
                                    .text_color(theme.accent)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.text))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.refresh(cx);
                                    }))
                                    .child("Retry"),
                            )
                        })
                    })
                    .when(!loaded && self.inventory_refresh_task.is_some(), |page| {
                        page.child(
                            div()
                                .mt(px(24.0))
                                .py(px(18.0))
                                .text_size(px(12.5))
                                .text_color(theme.text_muted)
                                .child("Loading skills, plugins and MCP servers…"),
                        )
                    })
                    .when(
                        show_connectors
                            && composio_catalog_loading(self.composio_refresh_task.is_some()),
                        |page| {
                            page.child(
                                div()
                                    .mt(px(16.0))
                                    .py(px(12.0))
                                    .text_size(px(12.5))
                                    .text_color(theme.text_muted)
                                    .child("Loading connector catalog…"),
                            )
                        },
                    )
                    .when(
                        extensions_empty_state_visible(
                            loaded,
                            has_any_content,
                            show_connectors,
                            self.composio_configured,
                        ),
                        |page| {
                        page.child(
                            div()
                                .mt(px(32.0))
                                .py(px(28.0))
                                .px(px(20.0))
                                .rounded(px(10.0))
                                .border_1()
                                .border_color(theme.border.opacity(0.6))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(theme.text_muted)
                                        .child(if is_filtered {
                                            "No extensions or connectors match your current filter."
                                        } else {
                                            "No extensions or connectors found."
                                        }),
                                )
                                .when(is_filtered, |el| {
                                    el.child(
                                        div()
                                            .id("ext-empty-clear")
                                            .text_size(px(12.5))
                                            .text_color(theme.accent)
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(theme.text))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.clear_filters(cx);
                                            }))
                                            .child("Clear filters"),
                                    )
                                }),
                        )
                    })
                    .when(show_connectors && installed_total > 0, |page| {
                        page.child(self.render_section_header(
                            &theme,
                            "Installed connectors",
                            installed_total,
                            SectionKey::InstalledConnectors,
                            LIST_PREVIEW_LIMIT,
                            cx,
                        ))
                        .child(div().flex().flex_col().children(installed_connector_items))
                    })
                    .when(show_connectors && !most_used_items.is_empty(), |page| {
                        page.child(self.render_section_header(
                            &theme,
                            "Most used",
                            featured_total,
                            SectionKey::MostUsedConnectors,
                            most_used_default,
                            cx,
                        ))
                        .child(self.render_two_col_grid(most_used_items))
                    })
                    .when(!more_connector_items.is_empty(), |page| {
                        page.child(self.render_section_header(
                            &theme,
                            "More connectors",
                            extra_total,
                            SectionKey::MoreConnectors,
                            GRID_PREVIEW_LIMIT,
                            cx,
                        ))
                        .child(self.render_two_col_grid(more_connector_items))
                    })
                    .when(show_skills && self.active_tab.shows_skills_section(), |page| {
                        page.child(self.render_section_header(
                            &theme,
                            "Installed in Komet",
                            komet_skills_total,
                            SectionKey::KometSkills,
                            LIST_PREVIEW_LIMIT,
                            cx,
                        ))
                        .child(if komet_skills_total > 0 {
                            div()
                                .flex()
                                .flex_col()
                                .children(visible_komet_skills)
                                .into_any_element()
                        } else {
                            div()
                                .py(px(20.0))
                                .text_size(px(12.5))
                                .text_color(theme.text_muted)
                                .child(if is_filtered {
                                    "No Komet-installed skills match the current filters."
                                } else {
                                    "No skills installed in Komet yet. Use Add skill above to install one for Komet-launched agents."
                                })
                                .into_any_element()
                        })
                    })
                    .when(show_skills && agent_skills_total > 0, |page| {
                        page.child(self.render_section_header(
                            &theme,
                            "Your skills",
                            agent_skills_total,
                            SectionKey::YourSkills,
                            GRID_PREVIEW_LIMIT,
                            cx,
                        ))
                        .child(self.render_two_col_grid(visible_your_skills))
                    })
                    .when(show_connectors && composio_missing, |page| {
                        page.child(
                            div()
                                .mt(px(28.0))
                                .p(px(18.0))
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(theme.border.opacity(0.7))
                                .bg(ink(0.03))
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(
                                            icons::icon(icons::COMPOSIO_MARK)
                                                .size(px(20.0))
                                                .text_color(theme.text),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(14.0))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .child("More connectors"),
                                        ),
                                )
                                .child(
                                    div()
                                        .max_w(px(560.0))
                                        .text_size(px(12.5))
                                        .line_height(px(18.0))
                                        .text_color(theme.text_muted)
                                        .child("Composio provides the connector catalog. Connect your Composio API key to browse and connect external MCP servers."),
                                )
                                .child(
                                    div()
                                        .id("ext-open-composio")
                                        .self_start()
                                        .mt(px(2.0))
                                        .px(px(13.0))
                                        .py(px(7.0))
                                        .rounded(px(8.0))
                                        .bg(theme.text)
                                        .text_color(theme.on_solid)
                                        .text_size(px(12.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.88))
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(ExtensionsPageEvent::OpenComposio);
                                        }))
                                        .child("Configure Composio →"),
                                ),
                        )
                    })
                    .when(
                        show_connectors && !composio_missing && !is_searching,
                        |page| page.child(self.render_categories_section(&theme, cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_grouped(name: &str, kind: ExtKind, agents: &[HarnessId]) -> GroupedExt {
        let bindings = agents
            .iter()
            .enumerate()
            .map(|(uid, agent)| AgentBinding {
                uid,
                agent: *agent,
                agent_slug: harness_display_name(*agent).to_lowercase(),
                enabled: true,
                read_only_reason: None,
                source_hint: "skills".to_string(),
            })
            .collect();
        GroupedExt {
            entry_ix: 0,
            id: name.to_string(),
            kind,
            origin: Origin::External,
            name: SharedString::from(name.to_string()),
            detail: Some(SharedString::from("Accessibility audit")),
            bindings,
            search_blob: format!("{name} accessibility audit claude code codex"),
        }
    }

    #[test]
    fn grouped_skill_deduplicates_across_agents_and_filters() {
        let skill = sample_grouped(
            "accessibility",
            ExtKind::Skill,
            &[HarnessId::ClaudeCode, HarnessId::Codex],
        );
        assert_eq!(skill.bindings.len(), 2);
        assert!(matches_grouped_ext(&skill, None, ""));
        assert!(matches_grouped_ext(
            &skill,
            Some(HarnessId::ClaudeCode),
            "audit"
        ));
        assert!(!matches_grouped_ext(
            &skill,
            Some(HarnessId::Opencode),
            "audit"
        ));
    }

    #[test]
    fn connectors_split_komet_owned_from_agent_native() {
        assert_eq!(
            ext_bucket(ExtKind::McpServer, Origin::Komet),
            ExtBucket::KometConnector
        );
        assert_eq!(
            ext_bucket(ExtKind::McpServer, Origin::External),
            ExtBucket::AgentConnector
        );
        assert_eq!(
            ext_bucket(ExtKind::Skill, Origin::Komet),
            ExtBucket::KometSkill
        );
        assert_eq!(
            ext_bucket(ExtKind::Skill, Origin::External),
            ExtBucket::AgentSkill
        );
    }

    #[test]
    fn mcp_logo_resolves_known_brands_and_falls_back_for_unknown_servers() {
        assert_eq!(
            mcp_logo("browser-use", "Browser use (Chrome DevTools)"),
            Some(icons::CHROME_DEVTOOLS_MARK)
        );
        assert_eq!(mcp_logo("COMPOSIO", "Composio"), Some(icons::COMPOSIO_MARK));
        assert_eq!(mcp_logo("slack", "Slack MCP"), Some(icons::SLACK_MARK));
        assert_eq!(mcp_logo("my-custom-server", "Private tool"), None);
    }

    #[test]
    fn composio_logo_urls_use_only_safe_catalog_slugs() {
        assert_eq!(
            composio_logo_url("google-calendar"),
            Some("https://logos.composio.dev/api/google-calendar".to_string())
        );
        assert_eq!(composio_logo_url("../private"), None);
        assert_eq!(composio_logo_url(""), None);
    }

    #[test]
    fn skills_tab_visibility_includes_empty_komet_section() {
        assert!(ExtTab::All.shows_skills_section());
        assert!(ExtTab::Skills.shows_skills_section());
        assert!(!ExtTab::Connectors.shows_skills_section());
    }

    #[test]
    fn composio_catalog_logos_prefer_local_brand_marks_then_use_catalog_slug() {
        assert_eq!(
            mcp_logo("googlecalendar", "Google Calendar"),
            Some(icons::GOOGLE_CALENDAR_MARK)
        );
        assert_eq!(mcp_logo("unlisted-toolkit", "Unknown toolkit"), None);
        assert!(composio_logo_url("unlisted-toolkit").is_some());
    }

    #[test]
    fn composio_catalog_loading_only_while_configuration_is_pending() {
        assert!(composio_catalog_loading(true));
        assert!(!composio_catalog_loading(false));
    }

    #[test]
    fn empty_state_waits_until_visible_sources_have_loaded() {
        assert!(!extensions_empty_state_visible(true, false, true, None));
        assert!(extensions_empty_state_visible(
            true,
            false,
            true,
            Some(true)
        ));
        assert!(!extensions_empty_state_visible(
            true,
            false,
            true,
            Some(false)
        ));
        assert!(extensions_empty_state_visible(true, false, false, None));
        assert!(!extensions_empty_state_visible(false, false, false, None));
        assert!(!extensions_empty_state_visible(true, true, true, None));
    }

    #[test]
    fn filter_matches_composio_app() {
        let app = IntegrationApp {
            slug: "googlecalendar".to_string(),
            name: "Google Calendar".to_string(),
            description: "Manage your schedule".to_string(),
            no_auth: false,
        };
        assert!(matches_composio_app(&app, ""));
        assert!(matches_composio_app(&app, "calendar"));
        assert!(matches_composio_app(&app, "schedule"));
        assert!(!matches_composio_app(&app, "slack"));
    }
}
