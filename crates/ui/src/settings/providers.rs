//! Settings → Providers: one card per agent, folding what used to be two
//! pages. The header carries the enable toggle and the CLI install/update
//! state; the body carries that provider's accounts — email,
//! plan badge, Active, Switch / Forget — plus the add-account dialogs
//! (paste-code and browser-poll flows). Agents whose sign-in lives in their
//! own CLI show the hand-off command instead.
//!
//! Enablement and logins are PER-DEVICE, so the page-header device switcher
//! retargets every RPC (`targetDeviceId` passthrough). Every call surfaces
//! failures as inline UI states rather than assuming the methods exist.

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use komet_engine::harness_cli::HarnessCliStatus;
use komet_engine::registry::{HarnessDescriptor, descriptor_enabled};
use komet_proto::{
    AccountMode, AgentAccount, AgentAccountsSnapshot, AgentIdentityReport, AgentIdentityStatus,
    AgentLoginMode, AgentLoginPoll, AgentLoginStart, AgentLoginStatus, AgentUsageWindow, HarnessId,
    SteeringMode,
};
use komet_rpc::methods;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::pickers::visible_harnesses;
use crate::popover::{self, Loadable};
use crate::state::AppState;
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Consecutive transport/malformed poll replies tolerated before the browser
/// login is declared lost (issue #77). With the 1.5s→8s backoff this rides
/// out roughly half a minute of engine unavailability.
const MAX_POLL_FAILURES: u32 = 6;
/// How long the post-`Done` wait for the saved account may run before the
/// dialog offers an explicit retry instead of polling forever (issue #77).
const POST_DONE_WAIT: Duration = Duration::from_secs(60);
const CUSTOM_ACP_PRESETS: [(&str, &str, &str, &[&str]); 3] = [
    ("goose", "Goose", "goose", &["acp"]),
    ("qwen", "Qwen Code", "qwen", &["--acp"]),
    ("omp", "Oh My Pi", "omp", &["acp"]),
];

fn suggested_custom_agent_id(name: &str) -> String {
    let mut slug = String::new();
    for character in name.to_ascii_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').chars().take(64).collect()
}

fn custom_command_text(command: Option<&komet_engine::custom_acp::CustomAcpCommand>) -> String {
    command
        .map(|command| {
            std::iter::once(command.command.as_str())
                .chain(command.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn custom_command_value(text: &str) -> Option<komet_engine::custom_acp::CustomAcpCommand> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let command = lines.next()?.to_owned();
    Some(komet_engine::custom_acp::CustomAcpCommand {
        command,
        args: lines.map(str::to_owned).collect(),
    })
}

/// Provider cards shown in Settings → Providers.
pub const PROVIDERS: [(HarnessId, &str, &str); 13] = [
    (HarnessId::ClaudeCode, "Claude Code", "claude"),
    (HarnessId::Codex, "Codex", "codex"),
    (HarnessId::Antigravity, "Antigravity", "agy"),
    (HarnessId::Cursor, "Cursor", "cursor-agent"),
    (HarnessId::Devin, "Devin", "devin"),
    (HarnessId::Grok, "Grok", "grok"),
    (HarnessId::Hermes, "Hermes", "hermes"),
    (HarnessId::Opencode, "OpenCode", "opencode"),
    (HarnessId::Pi, "Pi", "pi"),
    (HarnessId::Muse, "Muse", "muse"),
    (HarnessId::Copilot, "GitHub Copilot", "copilot"),
    (HarnessId::Cline, "Cline", "cline"),
    (HarnessId::Qoder, "Qoder", "qoder"),
];

pub fn requires_login(harness: HarnessId) -> bool {
    PROVIDERS
        .iter()
        .any(|(provider, _, _)| *provider == harness)
}

pub fn supports_in_app_login(harness: HarnessId) -> bool {
    matches!(
        harness,
        HarnessId::ClaudeCode
            | HarnessId::Codex
            | HarnessId::Antigravity
            | HarnessId::Cursor
            | HarnessId::Copilot
            | HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Qoder
    )
}

/// Providers whose sign-in has no in-app flow yet: the page explains the CLI
/// command instead of showing an Add account button that cannot work.
pub fn cli_login_command(harness: HarnessId) -> Option<&'static str> {
    match harness {
        HarnessId::Hermes => Some("hermes"),
        HarnessId::Opencode => Some("opencode auth login"),
        HarnessId::Pi => Some("pi"),
        _ => None,
    }
}

pub fn login_instructions(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::Hermes => "Run `hermes` and configure/sign in to a model provider.",
        HarnessId::Opencode => "Run `opencode auth login` and choose your model provider.",
        HarnessId::Pi => "Run `pi` and use `/login` to connect a model provider.",
        _ => "Use the Add account flow to sign in.",
    }
}
/// Accounts of one provider, active first (stable otherwise). Pure.
pub fn provider_accounts(
    snapshot: &AgentAccountsSnapshot,
    harness: HarnessId,
) -> Vec<&AgentAccount> {
    let mut accounts: Vec<&AgentAccount> = snapshot
        .accounts
        .iter()
        .filter(|a| a.harness == harness)
        .collect();
    accounts.sort_by_key(|a| !a.active);
    accounts
}

fn select_active_account(snapshot: &mut AgentAccountsSnapshot, harness: HarnessId, id: &str) {
    if !snapshot
        .accounts
        .iter()
        .any(|account| account.harness == harness && account.id == id)
    {
        return;
    }
    for account in &mut snapshot.accounts {
        if account.harness == harness {
            account.active = account.id == id;
        }
    }
}

/// One-line blurb per agent (the catalog descriptor doesn't carry one).
pub fn blurb(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "Anthropic's coding agent, driven through the Claude Code CLI.",
        HarnessId::Codex => "OpenAI's coding agent, driven through the Codex CLI.",
        HarnessId::Cursor => "Cursor's coding agent, driven through the cursor-agent CLI.",
        HarnessId::Devin => "Devin's agent, driven through the Devin ACP flow.",
        HarnessId::Grok => "xAI's Grok Build agent (grok CLI).",
        HarnessId::Hermes => "Nous Research's Hermes Agent (hermes CLI).",
        HarnessId::Opencode => "The opencode coding agent, driven through the opencode CLI.",
        HarnessId::Pi => "The pi coding agent (pi CLI).",
        HarnessId::Antigravity => "Google Antigravity agent, driven through the agy CLI.",
        HarnessId::Muse => "Muse's session-based agent, driven through the MSP flow.",
        HarnessId::Copilot => "GitHub Copilot, driven through the official Copilot CLI.",
        HarnessId::Cline => "Cline's autonomous coding agent, driven through the cline CLI (ACP).",
        HarnessId::Qoder => "Alibaba's Qoder CLI, driven over its native ACP server.",
        HarnessId::Perch => "Use Perch through Custom ACP agents.",
        HarnessId::CustomAcp => "User-configured ACP agents managed only by Komet.",
        HarnessId::Mock => "Scripted test harness.",
    }
}

/// The CLI named in the not-installed hint.
pub fn cli_name(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "claude",
        HarnessId::Codex => "codex",
        HarnessId::Cursor => "cursor-agent",
        HarnessId::Devin => "devin",
        HarnessId::Grok => "grok",
        HarnessId::Hermes => "hermes",
        HarnessId::Opencode => "opencode",
        HarnessId::Pi => "pi",
        HarnessId::Antigravity => "agy",
        HarnessId::Muse => "muse",
        HarnessId::Copilot => "copilot",
        HarnessId::Cline => "cline",
        HarnessId::Qoder => "qoder",
        HarnessId::Perch => "perch",
        HarnessId::CustomAcp => "custom ACP",
        HarnessId::Mock => "mock",
    }
}

pub fn harness_display_name(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "Claude Code",
        HarnessId::Codex => "Codex",
        HarnessId::Cursor => "Cursor",
        HarnessId::Devin => "Devin",
        HarnessId::Grok => "Grok",
        HarnessId::Hermes => "Hermes",
        HarnessId::Opencode => "OpenCode",
        HarnessId::Pi => "Pi",
        HarnessId::Antigravity => "Antigravity",
        HarnessId::Muse => "Muse",
        HarnessId::Copilot => "Copilot",
        HarnessId::Cline => "Cline",
        HarnessId::Qoder => "Qoder",
        HarnessId::Perch => "Perch",
        HarnessId::CustomAcp => "Custom ACP agents",
        HarnessId::Mock => "Mock",
    }
}

/// The card list to paint before `ListHarnesses` lands: a cold engine spends
/// ~37s assembling stores and model catalogs, and the page must not be a
/// skeleton for that whole window. Real install/enabled state replaces these
/// as soon as the reply arrives.
fn placeholder_descriptors() -> Vec<HarnessDescriptor> {
    PROVIDERS
        .iter()
        .map(|(id, name, _)| HarnessDescriptor {
            id: *id,
            name: (*name).to_string(),
            supports_steering: true,
            steering_mode: SteeringMode::StepBoundary,
            reasoning_levels: Vec::new(),
            installed: true,
            enabled: None,
            surface: Default::default(),
            capabilities: Default::default(),
        })
        .collect()
}

fn newly_available_cli_update(
    statuses: &[HarnessCliStatus],
    announced: &HashSet<(HarnessId, String)>,
    enabled: &HashSet<HarnessId>,
) -> Option<HarnessCliStatus> {
    statuses
        .iter()
        .find(|status| {
            enabled.contains(&status.harness)
                && status.update_available
                && status
                    .latest_version
                    .as_ref()
                    .is_some_and(|version| !announced.contains(&(status.harness, version.clone())))
        })
        .cloned()
}

/// The collapsed card's second line: how many accounts, and which one is live.
fn account_summary(accounts: &[&AgentAccount]) -> SharedString {
    if accounts.is_empty() {
        return SharedString::default();
    }
    let noun = if accounts.len() == 1 {
        "account"
    } else {
        "accounts"
    };
    let active = accounts.iter().find(|account| account.active);
    match active {
        Some(account) => {
            let email: &str = account
                .email
                .as_deref()
                .or(account.display_name.as_deref())
                .unwrap_or("Unknown account");
            SharedString::from(format!("{} {noun} · Active: {email}", accounts.len()))
        }
        None => SharedString::from(format!("{} {noun} · Not connected", accounts.len())),
    }
}

/// The engine's typed detection state for one provider, when this snapshot
/// predates the field it is absent and the caller falls back to the account list.
fn identity_report(
    snapshot: &AgentAccountsSnapshot,
    harness: HarnessId,
) -> Option<&AgentIdentityReport> {
    snapshot
        .statuses
        .iter()
        .find(|report| report.harness == harness)
}

/// The account line for a provider card. A detection ERROR is never rendered
/// as "not connected"; an agent that never exposes an identity says so.
fn identity_summary(
    snapshot: &AgentAccountsSnapshot,
    harness: HarnessId,
    accounts: &[&AgentAccount],
) -> (SharedString, bool) {
    match identity_report(snapshot, harness).map(|report| &report.status) {
        Some(AgentIdentityStatus::Detected { identity, .. }) => {
            if accounts.is_empty() {
                (
                    SharedString::from(identity.clone().unwrap_or_else(|| "Connected".into())),
                    false,
                )
            } else {
                (account_summary(accounts), false)
            }
        }
        Some(AgentIdentityStatus::NotConnected) => (SharedString::from("Not connected"), false),
        Some(AgentIdentityStatus::NotExposed { message }) => {
            (SharedString::from(message.clone()), false)
        }
        Some(AgentIdentityStatus::Error { message, .. }) => (
            SharedString::from(format!("Account status unavailable: {message}")),
            true,
        ),
        None => (account_summary(accounts), false),
    }
}

fn account_usage_window(account: &AgentAccount) -> Option<&AgentUsageWindow> {
    let visible = account.usage_windows.iter().filter(|window| {
        if account.harness != HarnessId::Antigravity {
            return true;
        }
        let label = window.label.to_ascii_lowercase();
        !label.contains("claude") && !label.contains("gpt")
    });
    let (percent, display_value): (Vec<_>, Vec<_>) = visible
        .partition(|window| window.display_value.is_none() && window.used_fraction.is_finite());
    percent
        .into_iter()
        .max_by(|left, right| left.used_fraction.total_cmp(&right.used_fraction))
        .or_else(|| display_value.into_iter().next())
}

fn usage_period_label(window: &AgentUsageWindow) -> String {
    let label = window.label.to_ascii_lowercase();
    if label.contains("month")
        || label.contains("mensuel")
        || label.contains("30-day")
        || label.contains("30 day")
    {
        return "Mensuelle".into();
    }
    if label.contains("week")
        || label.contains("hebdo")
        || label.contains("7-day")
        || label.contains("7 day")
    {
        return "Hebdomadaire".into();
    }
    if label.contains("day") || label.contains("quotid") {
        return "Quotidienne".into();
    }
    if let Some(seconds) = window.window_seconds {
        if seconds >= 28 * 24 * 60 * 60 {
            "Mensuelle".into()
        } else if seconds >= 6 * 24 * 60 * 60 {
            "Hebdomadaire".into()
        } else if seconds >= 20 * 60 * 60 {
            "Quotidienne".into()
        } else if seconds >= 60 * 60 {
            format!("{} h", seconds.div_ceil(60 * 60))
        } else {
            format!("{} min", seconds.div_ceil(60))
        }
    } else if window.label.trim().is_empty() {
        "Usage".into()
    } else {
        window.label.clone()
    }
}

fn account_usage_badge(account: &AgentAccount) -> Option<(String, Option<u8>)> {
    account_usage_badge_at(account, Utc::now())
}

fn reset_countdown(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(resets_at) = resets_at else {
        return "reset unavailable".into();
    };
    let seconds = (resets_at - now).num_seconds();
    if seconds <= 0 {
        return "reset due".into();
    }
    let minutes = (seconds + 59) / 60;
    let days = minutes / (24 * 60);
    let hours = minutes % (24 * 60) / 60;
    let minutes = minutes % 60;
    let duration = if days > 0 {
        format!("{days} d {} h", hours)
    } else if hours > 0 {
        format!("{hours} h {} min", minutes)
    } else {
        format!("{minutes} min")
    };
    format!("resets in {duration}")
}

fn account_usage_badge_at(
    account: &AgentAccount,
    now: DateTime<Utc>,
) -> Option<(String, Option<u8>)> {
    let Some(window) = account_usage_window(account) else {
        return (account.active && matches!(account.harness, HarnessId::Codex | HarnessId::Grok))
            .then(|| ("Usage unavailable".into(), None));
    };
    let period = usage_period_label(window);
    let reset = reset_countdown(window.resets_at, now);
    if let Some(value) = &window.display_value {
        return Some((format!("{value} · {period} · {reset}"), None));
    }
    let remaining = ((1.0 - window.used_fraction.clamp(0.0, 1.0)) * 100.0).round() as u8;
    Some((
        format!("{remaining} % left · {period} · {reset}"),
        Some(remaining),
    ))
}

/// Mono-account providers replace the active login; the button must say so
/// before the user acts, not after the previous account is gone.
fn add_account_label(harness: HarnessId, has_accounts: bool) -> &'static str {
    if has_accounts
        && komet_harness::capabilities::capabilities(harness).accounts == AccountMode::MonoAccount
    {
        "Replace account"
    } else {
        "Add account"
    }
}

fn mono_account_note(harness: HarnessId, has_account: bool) -> Option<&'static str> {
    (has_account
        && komet_harness::capabilities::capabilities(harness).accounts == AccountMode::MonoAccount)
        .then_some("This provider keeps one login: signing in replaces the current account.")
}

/// The last enabled agent cannot be switched off — the composer needs
/// something to run (mirrors the engine guard). Disabling stays available even
/// when the CLI has since been uninstalled: only *enabling* needs the CLI.
fn toggle_interactive(installed: bool, enabled: bool, enabled_count: usize) -> bool {
    (enabled || installed) && !(enabled && enabled_count == 1)
}

/// Several cards may be open at once; clicking a header flips just that one.
fn toggle_expanded(expanded: &mut HashSet<HarnessId>, harness: HarnessId) {
    if !expanded.remove(&harness) {
        expanded.insert(harness);
    }
}

fn is_expanded(expanded: &HashSet<HarnessId>, harness: HarnessId) -> bool {
    expanded.contains(&harness)
}

/// Issue #77: a login only completes on a NEW account id or an UPDATED
/// `saved_at` for that provider — a pre-existing untouched account must
/// never satisfy the wait (the old "any account for the harness" check
/// dismissed the dialog on the account that was already there).
fn account_is_new_or_updated(
    prior_accounts: &HashMap<String, Option<i64>>,
    account: &AgentAccount,
) -> bool {
    prior_accounts.get(&account.id) != Some(&account.saved_at)
}

fn completed_browser_login_has_account(
    login: Option<&LoginFlow>,
    snapshot: &AgentAccountsSnapshot,
) -> bool {
    let Some(LoginFlow::Browser {
        harness,
        completed: true,
        prior_accounts,
        ..
    }) = login
    else {
        return false;
    };
    snapshot.accounts.iter().any(|account| {
        account.harness == *harness && account_is_new_or_updated(prior_accounts, account)
    })
}

/// Copilot's distinct failure: the flow finished but the account set is
/// exactly what it was before (same GitHub login already connected). Only
/// meaningful when NO Copilot account is new-or-updated — a same-account
/// re-login that bumps `saved_at` is a success, not a duplicate.
fn completed_copilot_login_is_duplicate(
    login: Option<&LoginFlow>,
    snapshot: &AgentAccountsSnapshot,
) -> bool {
    let Some(LoginFlow::Browser {
        harness: HarnessId::Copilot,
        prior_accounts,
        completed: true,
        ..
    }) = login
    else {
        return false;
    };
    if snapshot.accounts.iter().any(|account| {
        account.harness == HarnessId::Copilot && account_is_new_or_updated(prior_accounts, account)
    }) {
        return false;
    }
    snapshot.accounts.iter().any(|account| {
        account.harness == HarnessId::Copilot && prior_accounts.contains_key(&account.id)
    })
}

// ---------------------------------------------------------------------------
// Entity
// ---------------------------------------------------------------------------

enum LoginFlow {
    /// StartAgentLogin in flight.
    Starting { harness: HarnessId },
    /// Claude-style: open the URL, paste the code back.
    PasteCode {
        harness: HarnessId,
        start: AgentLoginStart,
        submitting: bool,
        error: Option<SharedString>,
    },
    /// Codex-style: open the URL, poll until the browser flow lands.
    Browser {
        harness: HarnessId,
        start: AgentLoginStart,
        message: Option<SharedString>,
        error: Option<SharedString>,
        completed: bool,
        /// Account id → `saved_at` captured when the flow started; the login
        /// only completes on a new id or a changed `saved_at` (issue #77).
        prior_accounts: HashMap<String, Option<i64>>,
        /// The post-`Done` account wait hit its bound: the dialog stays open
        /// with an explicit "check again" instead of polling forever.
        expired: bool,
    },
}

impl LoginFlow {
    /// Dialog title (komet: "Add Claude account" / "Add Codex account").
    fn title(&self) -> &'static str {
        let harness = match self {
            LoginFlow::Starting { harness }
            | LoginFlow::PasteCode { harness, .. }
            | LoginFlow::Browser { harness, .. } => *harness,
        };
        match harness {
            HarnessId::Codex => "Add Codex account",
            HarnessId::Antigravity => "Add Antigravity account",
            HarnessId::Cursor => "Add Cursor account",
            HarnessId::Devin => "Add Devin account",
            HarnessId::Grok => "Add Grok account",
            HarnessId::Muse => "Add Muse account",
            HarnessId::Cline => "Add Cline account",
            HarnessId::Qoder => "Add Qoder account",
            HarnessId::Copilot => "Add Copilot account",
            _ => "Add Claude account",
        }
    }
}

/// `codex` binary lookup without a new dependency: scan `PATH` for an
/// executable `codex` file. Pure enough to unit-test via `PATH` manipulation.
fn codex_on_path() -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("codex");
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        if dir.join("codex.exe").is_file() {
            return true;
        }
    }
    false
}

pub struct ProvidersPage {
    state: Entity<AppState>,
    /// Embedded mode (first-run onboarding): the page renders only the error
    /// strips, cards and dialogs — the toolbar, title, subtitle, footer note
    /// and the centered scroll column belong to the host page (toolbar omitted
    /// in onboarding).
    embedded: bool,
    /// Which device's harnesses and logins are shown; `None` = this device (no
    /// passthrough). Retargeted by the page-header device switcher; every RPC
    /// resolves it again through [`Self::with_target`].
    target_device: Option<String>,
    target_generation: u64,
    device_menu: popover::Popup<()>,
    /// One provider row per entry; the authoritative list of agents.
    harnesses: Loadable<Vec<HarnessDescriptor>>,
    accounts: Loadable<AgentAccountsSnapshot>,
    /// The two loads run concurrently and report their own progress: a shared
    /// `Task` slot meant starting one cancelled the other, so the card list
    /// never reached `Ready` on a visit that also asked for accounts.
    harnesses_loading: bool,
    accounts_loading: bool,
    /// Last observed engine availability, so the page can retry by itself when
    /// a cold engine finishes booting after the visit started.
    engine_connected: bool,
    cli_status: HashMap<HarnessId, HarnessCliStatus>,
    cli_update_prompt: Option<HarnessCliStatus>,
    announced_cli_updates: HashSet<(HarnessId, String)>,
    checking_updates: bool,
    managing_cli: Option<HarnessId>,
    /// Cards whose accounts are revealed; the page opens fully collapsed.
    expanded: HashSet<HarnessId>,
    /// Account id with an in-flight Switch/Forget.
    busy_account: Option<String>,
    login: Option<LoginFlow>,
    error: Option<SharedString>,
    /// Failure of the accounts list, shown apart from the harness one: a
    /// failed read must not be painted as "not connected".
    accounts_error: Option<SharedString>,
    copied_login_command: Option<HarnessId>,
    /// Replace-only providers (Copilot): pending "this overwrites the
    /// current account" confirmation before the login flow starts.
    confirm_replace: Option<HarnessId>,
    code_input: Entity<ComposerInput>,
    search_input: Entity<ComposerInput>,
    search_query: String,
    custom_agents: Vec<komet_engine::custom_acp::CustomAcpAgent>,
    expanded_custom_agents: HashSet<String>,
    adding_custom_agent: bool,
    custom_id_input: Entity<ComposerInput>,
    custom_name_input: Entity<ComposerInput>,
    custom_command_input: Entity<ComposerInput>,
    custom_args_input: Entity<ComposerInput>,
    custom_env_input: Entity<ComposerInput>,
    custom_account_list_input: Entity<ComposerInput>,
    custom_account_login_input: Entity<ComposerInput>,
    custom_accounts: HashMap<String, Vec<komet_engine::custom_acp::CustomAcpAccount>>,
    custom_accounts_loading: HashSet<String>,
    custom_accounts_adding: HashSet<String>,
    custom_accounts_errors: HashMap<String, SharedString>,
    custom_agents_loading: bool,
    custom_agents_error: Option<SharedString>,
    custom_agent_form_error: Option<SharedString>,
    custom_agent_feedback: Option<(bool, SharedString)>,
    custom_agent_saving: bool,
    custom_agent_checking: bool,
    editing_custom_agent_id: Option<String>,
    confirm_remove_custom_agent: Option<String>,
    harnesses_task: Option<Task<()>>,
    accounts_task: Option<Task<()>>,
    load_generation: u64,
    action_task: Option<Task<()>>,
    poll_task: Option<Task<()>>,
    toggle_task: Option<Task<()>>,
    cli_status_task: Option<Task<()>>,
    /// Per-card CLI status fetches. A map, not one slot: opening a second card
    /// used to cancel the first card's probe, which then never got a version.
    card_status_tasks: HashMap<HarnessId, Task<()>>,
    manage_cli_task: Option<Task<()>>,
    _observe: Subscription,
    _code_events: Subscription,
    _search_events: Subscription,
    _usage_ticker: Task<()>,
}

impl ProvidersPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&state, |page: &mut Self, state, cx| {
            let connected = state.read(cx).engine().is_some();
            if connected && !page.engine_connected {
                // A visit that started during a cold engine boot saw no handle;
                // now that it is up, retry instead of leaving the error strip
                // until the user finds Refresh.
                page.engine_connected = true;
                page.load_harnesses(cx);
                page.load_accounts(cx);
                page.load_custom_agents(cx);
            } else if !connected {
                page.engine_connected = false;
            }
            cx.notify();
        });
        let code_input = cx.new(|cx| ComposerInput::new("Paste the authorization code", cx));
        let code_events = cx.subscribe(&code_input, |this: &mut Self, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.submit_code(cx);
            }
        });
        let search_input = cx.new(|cx| {
            let mut input =
                ComposerInput::new("Search providers", cx).with_text_metrics(13.0, 16.0);
            input.set_single_line(true, cx);
            input
        });
        let search_events = cx.subscribe(
            &search_input,
            |page: &mut Self, input: Entity<ComposerInput>, event, cx| {
                if matches!(event, ComposerInputEvent::Edited) {
                    page.search_query = input.read(cx).text().trim().to_lowercase();
                    cx.notify();
                }
            },
        );
        let usage_ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let custom_id_input = cx.new(|cx| ComposerInput::new("agent-id (e.g. my-agent)", cx));
        let custom_name_input = cx.new(|cx| ComposerInput::new("Display name", cx));
        let custom_command_input =
            cx.new(|cx| ComposerInput::new("Executable path or command", cx));
        let custom_args_input = cx.new(|cx| ComposerInput::new("Arguments, one per line", cx));
        let custom_env_input =
            cx.new(|cx| ComposerInput::new("Environment variable names, one per line", cx));
        let custom_account_list_input = cx.new(|cx| {
            ComposerInput::new("Account list command: executable, then args per line", cx)
        });
        let custom_account_login_input = cx.new(|cx| {
            ComposerInput::new("Account login command: executable, then args per line", cx)
        });
        let target_device = state.read(cx).harness_target_device();
        let engine_connected = state.read(cx).engine().is_some();
        let mut page = Self {
            state,
            embedded: false,
            target_device,
            target_generation: 0,
            device_menu: popover::Popup::default(),
            harnesses: Loadable::Idle,
            accounts: Loadable::Idle,
            harnesses_loading: false,
            accounts_loading: false,
            engine_connected,
            cli_status: HashMap::new(),
            cli_update_prompt: None,
            announced_cli_updates: HashSet::new(),
            checking_updates: false,
            managing_cli: None,
            expanded: HashSet::new(),
            busy_account: None,
            login: None,
            error: None,
            accounts_error: None,
            copied_login_command: None,
            confirm_replace: None,
            code_input,
            search_input,
            search_query: String::new(),
            custom_agents: Vec::new(),
            expanded_custom_agents: HashSet::new(),
            adding_custom_agent: false,
            custom_id_input,
            custom_name_input,
            custom_command_input,
            custom_args_input,
            custom_env_input,
            custom_account_list_input,
            custom_account_login_input,
            custom_accounts: HashMap::new(),
            custom_accounts_loading: HashSet::new(),
            custom_accounts_adding: HashSet::new(),
            custom_accounts_errors: HashMap::new(),
            custom_agents_loading: false,
            custom_agents_error: None,
            custom_agent_form_error: None,
            custom_agent_feedback: None,
            custom_agent_saving: false,
            custom_agent_checking: false,
            editing_custom_agent_id: None,
            confirm_remove_custom_agent: None,
            harnesses_task: None,
            accounts_task: None,
            load_generation: 0,
            action_task: None,
            poll_task: None,
            toggle_task: None,
            cli_status_task: None,
            card_status_tasks: HashMap::new(),
            manage_cli_task: None,
            _observe: observe,
            _code_events: code_events,
            _search_events: search_events,
            _usage_ticker: usage_ticker,
        };
        page.load_harnesses(cx);
        page.load_accounts(cx);
        page.load_custom_agents(cx);
        page
    }

    /// Embedded inside the first-run onboarding's Agents step: same loads,
    /// same dialogs, but the page chrome (title, subtitle, footer, centered
    /// scroll column) is the onboarding's job. The entity is held for the
    /// whole onboarding — never recreated while a login dialog is up, or the
    /// browser-wait poll would die with it.
    pub fn new_embedded(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut page = Self::new(state, cx);
        page.embedded = true;
        page
    }

    /// The harness catalog as last loaded. The onboarding step summary reads
    /// the REAL loadable — never [`placeholder_descriptors`], whose rows all
    /// claim `installed: true` — so a still-loading catalog reads "Looking
    /// for agents…", not a false "everything is installed".
    pub fn harnesses(&self) -> &Loadable<Vec<HarnessDescriptor>> {
        &self.harnesses
    }

    /// Re-probe the harness catalog and the saved accounts (Refresh).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load_harnesses(cx);
        self.load_accounts(cx);
        self.load_custom_agents(cx);
    }

    fn load_custom_agents(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.custom_agents_loading = true;
        self.custom_agents_error = None;
        let params = self.with_target(serde_json::json!({}), cx);
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_CUSTOM_ACP_AGENTS, params)
                .await;
            this.update(cx, |page, cx| {
                page.custom_agents_loading = false;
                match result {
                    Ok(value) => match serde_json::from_value(value) {
                        Ok(agents) => {
                            page.custom_agents = agents;
                            page.custom_agents_error = None;
                        }
                        Err(error) => {
                            page.custom_agents_error =
                                Some(format!("Could not read custom ACP agents: {error}").into());
                        }
                    },
                    Err(error) => {
                        page.custom_agents_error =
                            Some(format!("Could not load custom ACP agents: {error}").into())
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_custom_agent_accounts(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.custom_accounts_loading.contains(id)
            || !self
                .custom_agents
                .iter()
                .any(|agent| agent.id == id && agent.account_list_command.is_some())
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_accounts_errors
                .insert(id.to_owned(), "Engine not connected".into());
            cx.notify();
            return;
        };
        let id = id.to_owned();
        let params = self.with_target(serde_json::json!({ "agentId": id }), cx);
        let generation = self.target_generation;
        self.custom_accounts_loading.insert(id.clone());
        self.custom_accounts_errors.remove(&id);
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_CUSTOM_ACP_ACCOUNTS, params)
                .await;
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                page.custom_accounts_loading.remove(&id);
                match result.and_then(|value| {
                    serde_json::from_value::<Vec<komet_engine::custom_acp::CustomAcpAccount>>(value)
                        .map_err(|error| komet_rpc::RpcError::Failed(error.to_string()))
                }) {
                    Ok(accounts) => {
                        page.custom_accounts.insert(id.clone(), accounts);
                        page.custom_accounts_errors.remove(&id);
                    }
                    Err(error) => {
                        page.custom_accounts_errors
                            .insert(id.clone(), error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn add_custom_agent_account(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.custom_accounts_adding.contains(id) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_accounts_errors
                .insert(id.to_owned(), "Engine not connected".into());
            cx.notify();
            return;
        };
        let id = id.to_owned();
        let params = self.with_target(serde_json::json!({ "agentId": id }), cx);
        let generation = self.target_generation;
        self.custom_accounts_adding.insert(id.clone());
        self.custom_accounts_errors.remove(&id);
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::ADD_CUSTOM_ACP_ACCOUNT, params)
                .await;
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                page.custom_accounts_adding.remove(&id);
                match result.and_then(|value| {
                    serde_json::from_value::<Vec<komet_engine::custom_acp::CustomAcpAccount>>(value)
                        .map_err(|error| komet_rpc::RpcError::Failed(error.to_string()))
                }) {
                    Ok(accounts) => {
                        page.custom_accounts.insert(id.clone(), accounts);
                        page.custom_accounts_errors.remove(&id);
                    }
                    Err(error) => {
                        page.custom_accounts_errors
                            .insert(id.clone(), error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_custom_agent_form(
        &mut self,
        agent: Option<&komet_engine::custom_acp::CustomAcpAgent>,
        cx: &mut Context<Self>,
    ) {
        let id = agent.map(|agent| agent.id.as_str()).unwrap_or_default();
        let name = agent.map(|agent| agent.name.as_str()).unwrap_or_default();
        let command = agent
            .map(|agent| agent.command.as_str())
            .unwrap_or_default();
        let args = agent.map(|agent| agent.args.join("\n")).unwrap_or_default();
        let env_names = agent
            .map(|agent| agent.env_names.join("\n"))
            .unwrap_or_default();
        let account_list_command =
            custom_command_text(agent.and_then(|agent| agent.account_list_command.as_ref()));
        let account_login_command =
            custom_command_text(agent.and_then(|agent| agent.account_login_command.as_ref()));
        self.custom_id_input
            .update(cx, |input, cx| input.set_text(id, cx));
        self.custom_name_input
            .update(cx, |input, cx| input.set_text(name, cx));
        self.custom_command_input
            .update(cx, |input, cx| input.set_text(command, cx));
        self.custom_args_input
            .update(cx, |input, cx| input.set_text(args, cx));
        self.custom_env_input
            .update(cx, |input, cx| input.set_text(env_names, cx));
        self.custom_account_list_input
            .update(cx, |input, cx| input.set_text(account_list_command, cx));
        self.custom_account_login_input
            .update(cx, |input, cx| input.set_text(account_login_command, cx));
        self.editing_custom_agent_id = agent.map(|agent| agent.id.clone());
        self.adding_custom_agent = true;
        self.custom_agent_form_error = None;
        self.custom_agent_feedback = None;
    }

    fn apply_custom_agent_preset(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some((id, name, command, args)) = CUSTOM_ACP_PRESETS.get(index) else {
            return;
        };
        self.custom_id_input
            .update(cx, |input, cx| input.set_text(*id, cx));
        self.custom_name_input
            .update(cx, |input, cx| input.set_text(*name, cx));
        self.custom_command_input
            .update(cx, |input, cx| input.set_text(*command, cx));
        self.custom_args_input
            .update(cx, |input, cx| input.set_text(args.join("\n"), cx));
        self.custom_env_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.custom_account_list_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.custom_account_login_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.custom_agent_form_error = None;
        self.custom_agent_feedback = None;
        cx.notify();
    }

    fn custom_agent_form_value(
        &self,
        cx: &Context<Self>,
    ) -> komet_engine::custom_acp::CustomAcpAgent {
        let id = self.editing_custom_agent_id.clone().unwrap_or_else(|| {
            self.custom_id_input
                .read(cx)
                .text()
                .trim()
                .to_ascii_lowercase()
        });
        let enabled = self
            .custom_agents
            .iter()
            .find(|agent| agent.id == id)
            .map(|agent| agent.enabled)
            .unwrap_or(true);
        komet_engine::custom_acp::CustomAcpAgent {
            id,
            name: self.custom_name_input.read(cx).text().trim().to_owned(),
            command: self.custom_command_input.read(cx).text().trim().to_owned(),
            args: self
                .custom_args_input
                .read(cx)
                .text()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            env_names: self
                .custom_env_input
                .read(cx)
                .text()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            account_list_command: custom_command_value(
                &self.custom_account_list_input.read(cx).text(),
            ),
            account_login_command: custom_command_value(
                &self.custom_account_login_input.read(cx).text(),
            ),
            enabled,
        }
    }

    fn save_custom_agent(&mut self, cx: &mut Context<Self>) {
        let mut agent = self.custom_agent_form_value(cx);
        if agent.id.is_empty() {
            agent.id = suggested_custom_agent_id(&agent.name);
            self.custom_id_input
                .update(cx, |input, cx| input.set_text(agent.id.clone(), cx));
        }
        if agent.name.trim().is_empty() || agent.command.trim().is_empty() {
            self.custom_agent_form_error =
                Some("Add a display name and command before saving.".into());
            cx.notify();
            return;
        }
        if agent.id.is_empty() {
            self.custom_agent_form_error =
                Some("Could not generate an agent ID; enter one using lowercase letters, digits, or hyphens.".into());
            cx.notify();
            return;
        }
        let custom_agent_id = agent.id.clone();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_agent_form_error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        let value = match serde_json::to_value(agent) {
            Ok(value) => value,
            Err(error) => {
                self.custom_agent_form_error = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let params = self.with_target(value, cx);
        self.custom_agent_saving = true;
        self.custom_agent_form_error = None;
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::SAVE_CUSTOM_ACP_AGENT, params)
                .await;
            this.update(cx, |page, cx| {
                page.custom_agent_saving = false;
                match result {
                    Ok(value) => match serde_json::from_value(value) {
                        Ok(agents) => {
                            page.custom_agents = agents;
                            page.custom_accounts.remove(&custom_agent_id);
                            if page.expanded_custom_agents.contains(&custom_agent_id) {
                                page.load_custom_agent_accounts(&custom_agent_id, cx);
                            }
                            page.adding_custom_agent = false;
                            page.editing_custom_agent_id = None;
                            page.custom_agent_feedback = Some((
                                true,
                                "Agent saved. Select one of its models in the model picker.".into(),
                            ));
                            page.custom_agent_form_error = None;
                        }
                        Err(err) => page.custom_agent_form_error = Some(err.to_string().into()),
                    },
                    Err(err) => page.custom_agent_form_error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_custom_agent(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        let Some(mut agent) = self
            .custom_agents
            .iter()
            .find(|agent| agent.id == id)
            .cloned()
        else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_agents_error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        agent.enabled = enabled;
        let params = match serde_json::to_value(agent) {
            Ok(value) => self.with_target(value, cx),
            Err(error) => {
                self.custom_agents_error = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        self.custom_agent_saving = true;
        self.custom_agents_error = None;
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::SAVE_CUSTOM_ACP_AGENT, params)
                .await;
            this.update(cx, |page, cx| {
                page.custom_agent_saving = false;
                match result {
                    Ok(value) => match serde_json::from_value(value) {
                        Ok(agents) => {
                            page.custom_agents = agents;
                            page.load_harnesses(cx);
                        }
                        Err(error) => {
                            page.custom_agents_error =
                                Some(format!("Could not read custom ACP agents: {error}").into());
                        }
                    },
                    Err(error) => {
                        page.custom_agents_error =
                            Some(format!("Could not update custom ACP agent: {error}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn check_custom_agent(&mut self, cx: &mut Context<Self>) {
        let agent = self.custom_agent_form_value(cx);
        if agent.command.trim().is_empty() {
            self.custom_agent_form_error = Some("Add a command before checking the agent.".into());
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_agent_form_error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        let value = match serde_json::to_value(agent) {
            Ok(value) => value,
            Err(error) => {
                self.custom_agent_form_error = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let params = self.with_target(value, cx);
        self.custom_agent_checking = true;
        self.custom_agent_form_error = None;
        self.custom_agent_feedback = None;
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::CHECK_CUSTOM_ACP_AGENT, params)
                .await;
            this.update(cx, |page, cx| {
                page.custom_agent_checking = false;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<komet_proto::Model>>(value) {
                        Ok(models) if models.is_empty() => {
                            page.custom_agent_feedback = Some((
                                false,
                                "The agent replied but advertised no models. Check its login and ACP setup.".into(),
                            ));
                        }
                        Ok(models) => {
                            let mut labels: Vec<_> =
                                models.iter().take(4).map(|model| model.label.as_str()).collect();
                            if models.len() > labels.len() {
                                labels.push("…");
                            }
                            page.custom_agent_feedback = Some((
                                true,
                                format!(
                                    "Connection successful: {} model(s) — {}",
                                    models.len(),
                                    labels.join(", ")
                                )
                                .into(),
                            ));
                        }
                        Err(error) => {
                            page.custom_agent_form_error =
                                Some(format!("Could not read the agent check result: {error}").into());
                        }
                    },
                    Err(error) => {
                        page.custom_agent_feedback =
                            Some((false, format!("Agent check failed: {error}").into()));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_custom_agent_card(
        &mut self,
        agent: &komet_engine::custom_acp::CustomAcpAgent,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::settings::widgets;
        let id = agent.id.clone();
        let header_id = id.clone();
        let toggle_id = id.clone();
        let remove_id = id.clone();
        let edit_agent = agent.clone();
        let enabled = agent.enabled;
        let expanded = self.expanded_custom_agents.contains(&id);
        let confirming = self.confirm_remove_custom_agent.as_deref() == Some(&id);
        let busy = self.custom_agent_saving || self.custom_agent_checking;
        let account_list_configured = agent.account_list_command.is_some();
        let account_login_configured = agent.account_login_command.is_some();
        let account_loading = self.custom_accounts_loading.contains(&id);
        let account_adding = self.custom_accounts_adding.contains(&id);
        let accounts = self.custom_accounts.get(&id).cloned();
        let account_error = self.custom_accounts_errors.get(&id).cloned();
        let command = std::iter::once(agent.command.as_str())
            .chain(agent.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let accounts_id = id.clone();
        let header = div()
            .id(SharedString::from(format!("custom-agent-card-{id}")))
            .w_full()
            .px(px(16.0))
            .py(px(11.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(16.0))
            .cursor_pointer()
            .hover(|style| style.bg(crate::theme::ink(0.025)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.expanded_custom_agents.remove(&header_id) {
                    cx.notify();
                } else {
                    this.expanded_custom_agents.insert(header_id.clone());
                    this.load_custom_agent_accounts(&accounts_id, cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .size(px(20.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        crate::icons::icon(crate::icons::PLUG)
                            .size(px(17.0))
                            .text_color(theme.text_muted),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(agent.name.clone()),
                    )
                    .child(
                        div()
                            .mt(px(3.0))
                            .text_size(px(12.5))
                            .text_color(theme.text_muted.opacity(0.8))
                            .child(if enabled {
                                "ACP agent · Enabled"
                            } else {
                                "ACP agent · Disabled"
                            }),
                    ),
            )
            .child(
                widgets::toggle_switch(theme, enabled)
                    .id(SharedString::from(format!("custom-agent-toggle-{id}")))
                    .when(!busy, |el| {
                        el.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_custom_agent(&toggle_id, !enabled, cx);
                            }))
                    }),
            )
            .child(
                crate::icons::icon(if expanded {
                    crate::icons::ALT_ARROW_DOWN
                } else {
                    crate::icons::ALT_ARROW_RIGHT
                })
                .flex_none()
                .size(px(16.0))
                .text_color(theme.text_muted.opacity(0.6)),
            );
        let mut details = div()
            .w_full()
            .px(px(16.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .text_size(px(11.5))
            .text_color(theme.text_muted)
            .child(SharedString::from(command))
            .child("Models are available in the model picker.");
        details = details.child(
            div()
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child("Accounts"),
        );
        if account_list_configured {
            if account_loading {
                details = details.child("Checking local accounts…");
            } else if let Some(error) = account_error {
                details = details.child(widgets::error_strip(theme, error));
            } else if let Some(accounts) = accounts {
                if accounts.is_empty() {
                    details = details.child("No local accounts detected.");
                } else {
                    details =
                        details.children(accounts.iter().enumerate().map(|(index, account)| {
                            div()
                                .id(("custom-agent-account", index))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(account.name.clone()),
                                )
                                .when(account.active, |row| {
                                    row.text_color(theme.accent).child("Active")
                                })
                        }));
                }
            }
            if account_login_configured {
                let login_id = id.clone();
                details = details.child(
                    widgets::ghost_action(theme)
                        .id(SharedString::from(format!("custom-agent-add-account-{id}")))
                        .hover(|style| widgets::ghost_hover(theme, style))
                        .when(!account_adding, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                this.add_custom_agent_account(&login_id, cx);
                            }))
                        })
                        .child(if account_adding {
                            "Signing in…"
                        } else {
                            "Add account"
                        }),
                );
            } else {
                details = details.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.75))
                        .child("Configure an account-login command to add another account."),
                );
            }
        } else {
            details = details.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child("Configure an account-list command to detect local accounts."),
            );
        }
        if !agent.env_names.is_empty() {
            details = details.child(SharedString::from(format!(
                "Environment: {}",
                agent.env_names.join(", ")
            )));
        }
        details = details.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .children(if confirming {
                    vec![
                        widgets::ghost_action(theme)
                            .id(SharedString::from(format!(
                                "custom-agent-remove-confirm-{id}"
                            )))
                            .hover(|style| widgets::ghost_hover(theme, style))
                            .when(!busy, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_custom_agent(&remove_id, cx);
                                }))
                            })
                            .child("Confirm remove")
                            .into_any_element(),
                        widgets::ghost_action(theme)
                            .id(SharedString::from(format!(
                                "custom-agent-remove-cancel-{id}"
                            )))
                            .hover(|style| widgets::ghost_hover(theme, style))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_remove_custom_agent = None;
                                cx.notify();
                            }))
                            .child("Cancel")
                            .into_any_element(),
                    ]
                } else {
                    vec![
                        widgets::ghost_action(theme)
                            .id(SharedString::from(format!("custom-agent-edit-{id}")))
                            .hover(|style| widgets::ghost_hover(theme, style))
                            .when(!busy, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_custom_agent_form(Some(&edit_agent), cx);
                                    cx.notify();
                                }))
                            })
                            .child("Edit")
                            .into_any_element(),
                        widgets::ghost_action(theme)
                            .id(SharedString::from(format!("custom-agent-remove-{id}")))
                            .hover(|style| widgets::ghost_hover(theme, style))
                            .when(!busy, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_remove_custom_agent = Some(id.clone());
                                    cx.notify();
                                }))
                            })
                            .child("Remove")
                            .into_any_element(),
                    ]
                }),
        );
        div()
            .w_full()
            .min_w_0()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.card_glass_bg())
            .overflow_hidden()
            .child(header)
            .when(expanded, |card| card.child(details))
            .into_any_element()
    }

    fn remove_custom_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.custom_agents_error = Some("Engine not connected".into());
            self.confirm_remove_custom_agent = None;
            cx.notify();
            return;
        };
        let id = id.to_owned();
        let params = self.with_target(serde_json::json!({ "id": id.clone() }), cx);
        self.custom_agent_saving = true;
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::REMOVE_CUSTOM_ACP_AGENT, params)
                .await;
            this.update(cx, |page, cx| {
                page.custom_agent_saving = false;
                match result {
                    Ok(value) => match serde_json::from_value::<
                        Vec<komet_engine::custom_acp::CustomAcpAgent>,
                    >(value)
                    {
                        Ok(agents) => {
                            page.custom_agents = agents;
                            page.custom_agent_feedback =
                                Some((true, "Agent removed from this device.".into()));
                            if page.editing_custom_agent_id.as_deref() == Some(id.as_str()) {
                                page.adding_custom_agent = false;
                                page.editing_custom_agent_id = None;
                            }
                        }
                        Err(err) => {
                            page.custom_agents_error =
                                Some(format!("Could not read removed agents: {err}").into())
                        }
                    },
                    Err(err) => {
                        page.custom_agents_error =
                            Some(format!("Could not remove custom ACP agent: {err}").into())
                    }
                }
                page.confirm_remove_custom_agent = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy_login_command(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if let Some(command) = cli_login_command(harness) {
            cx.write_to_clipboard(ClipboardItem::new_string(command.to_string()));
            self.copied_login_command = Some(harness);
            cx.notify();
        }
    }

    /// Retarget the page at another device's harnesses and logins: every RPC
    /// is relay-forwardable, so the whole page — list, toggle, switch, forget,
    /// login flows — follows the passthrough.
    fn close_device_menu(&mut self, cx: &mut Context<Self>) {
        if self.device_menu.begin_close() {
            popover::reap_popup(cx, |page: &mut Self| &mut page.device_menu);
            cx.notify();
        }
    }

    fn set_target_device(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        self.close_device_menu(cx);
        if self.target_device == target {
            cx.notify();
            return;
        }
        self.target_device = target;
        self.target_generation = self.target_generation.wrapping_add(1);
        // A different device = a different world: drop in-flight login/action
        // state and every cached status, then reload.
        self.login = None;
        self.busy_account = None;
        self.error = None;
        self.accounts_error = None;
        self.cli_status.clear();
        self.cli_update_prompt = None;
        self.announced_cli_updates.clear();
        self.managing_cli = None;
        self.harnesses = Loadable::Idle;
        self.accounts = Loadable::Idle;
        self.harnesses_loading = false;
        self.accounts_loading = false;
        self.card_status_tasks.clear();
        self.load_harnesses(cx);
        self.load_accounts(cx);
        self.load_custom_agents(cx);
    }

    /// Params with the `targetDeviceId` passthrough merged in. Resolved per
    /// call, so a device picked elsewhere in the app is honoured without the
    /// page having to observe it.
    fn with_target(&self, value: serde_json::Value, cx: &App) -> serde_json::Value {
        let mut value = value;
        let target = self
            .target_device
            .clone()
            .or_else(|| self.state.read(cx).harness_target_device());
        if let (Some(target), Some(object)) = (target, value.as_object_mut()) {
            object.insert("targetDeviceId".into(), serde_json::json!(target));
        }
        value
    }

    /// The page-header device switcher (komet device-switcher.tsx): a quiet
    /// trigger — platform glyph · name · presence dot · sort glyph — opening a
    /// dropdown of every registered device. Selecting one retargets the page.
    fn render_device_switcher(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        use crate::icons::{self, icon};
        let (mut devices, local_id) = {
            let s = self.state.read(cx);
            (s.devices.clone(), s.local_device_id.clone())
        };
        // Stable row order (registration time, then id) — komet's switcher
        // sorts the same way so rows never reshuffle on heartbeats.
        devices.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let effective = self.target_device.clone().or_else(|| local_id.clone());
        let selected = devices
            .iter()
            .find(|d| Some(d.id.as_str()) == effective.as_deref())
            .cloned();
        let platform_glyph = |platform: &str| match platform {
            "macos" | "darwin" => icons::LAPTOP,
            "ios" | "android" => icons::SMARTPHONE,
            _ => icons::MONITOR,
        };
        let trigger_glyph = platform_glyph(
            selected
                .as_ref()
                .map(|d| d.platform.as_str())
                .unwrap_or("macos"),
        );
        let trigger_label: SharedString = selected
            .as_ref()
            .map(|d| d.name.clone().into())
            .unwrap_or_else(|| SharedString::from("This device"));
        let emerald = theme.success;
        let open = self.device_menu.is_open();

        let mut trigger =
            div()
                .id("providers-device-switcher")
                .flex_none()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .bg(if open {
                    crate::theme::ink(0.06)
                } else {
                    gpui::transparent_black()
                })
                .when(!open, |el| el.hover(|s| s.bg(crate::theme::ink(0.04))))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, _| this.device_menu.note_trigger_press()),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    // A press that found the menu open closes it (the card's
                    // mouse-down-out already began the close) — never reopen.
                    if this.device_menu.take_press_was_open() {
                        this.close_device_menu(cx);
                    } else {
                        this.device_menu.open(());
                    }
                    cx.notify();
                }))
                .child(
                    icon(trigger_glyph)
                        .size(px(16.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(trigger_label),
                )
                .child(div().size(px(6.0)).rounded_full().flex_none().bg(
                    if effective == local_id {
                        emerald
                    } else {
                        crate::theme::ink(0.2)
                    },
                ))
                .child(
                    icon(icons::SORT_VERTICAL)
                        .size(px(14.0))
                        .flex_none()
                        .text_color(theme.text_muted.opacity(if open { 0.9 } else { 0.4 })),
                );

        if self.device_menu.get().is_some() {
            let closing = self.device_menu.closing_since();
            let menu = popover::popover_card(theme)
                .w(px(220.0))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.close_device_menu(cx);
                }))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(popover::menu_heading(theme, "Devices"))
                .children(devices.into_iter().enumerate().map(|(ix, d)| {
                    let is_active = Some(d.id.as_str()) == effective.as_deref();
                    let is_local = local_id.as_deref() == Some(d.id.as_str());
                    let glyph = platform_glyph(&d.platform);
                    let name: SharedString = d.name.clone().into();
                    let pick_local = is_local;
                    let pick_id = d.id.clone();
                    popover::menu_row(
                        theme,
                        is_active,
                        format!("accounts-device-row-{ix}"),
                        cx.entity_id(),
                    )
                    .id(("accounts-device-row", ix))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // Local device = no passthrough (calls stay direct).
                        let target = (!pick_local).then(|| pick_id.clone());
                        this.set_target_device(target, cx);
                    }))
                    .child(
                        icon(glyph)
                            .size(px(16.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .when(is_local, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted.opacity(0.35))
                                .child(SharedString::from("You")),
                        )
                    })
                    .child(
                        div()
                            .size(px(6.0))
                            .rounded_full()
                            .flex_none()
                            .bg(if is_local {
                                emerald
                            } else {
                                crate::theme::ink(0.2)
                            }),
                    )
                }))
                .into_any_element();
            trigger = trigger.child(popover::anchored_menu(
                "providers-device-menu",
                menu,
                closing,
            ));
        }
        trigger.into_any_element()
    }

    /// `ListHarnesses` against the target device (installed probe + enabled
    /// set both come from where the CLIs actually live). The reply is the
    /// card list; CLI versions and accounts follow once it lands.
    fn load_harnesses(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.harnesses_loading = false;
            if matches!(self.harnesses, Loadable::Idle) {
                self.harnesses = Loadable::Error("Engine not connected".into());
            }
            return;
        };
        let params = self.with_target(serde_json::json!({}), cx);
        let generation = self.target_generation;
        if matches!(self.harnesses, Loadable::Idle) {
            self.harnesses = Loadable::Loading;
        }
        self.harnesses_loading = true;
        self.harnesses_task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::LIST_HARNESSES, params).await;
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                page.harnesses_loading = false;
                let parsed = result.map_err(|err| err.to_string()).and_then(|value| {
                    serde_json::from_value::<Vec<HarnessDescriptor>>(value)
                        .map_err(|err| err.to_string())
                });
                match parsed {
                    Ok(list) => {
                        page.error = None;
                        page.harnesses = Loadable::Ready(list);
                    }
                    // A failed refresh keeps the cards the user can already
                    // act on; only the very first read has nothing to show.
                    Err(message) if matches!(page.harnesses, Loadable::Ready(_)) => {
                        page.error = Some(format!("Refresh failed: {message}").into());
                    }
                    Err(message) => page.harnesses = Loadable::Error(message),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// `GetHarnessCliStatus`: versions for the install/update line. `refresh`
    /// forces the probe; `check_latest` is the explicit update check.
    fn load_cli_status(&mut self, cx: &mut Context<Self>, check_latest: bool, force: bool) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.checking_updates = false;
            return;
        };
        let params = self.with_target(
            serde_json::json!({ "checkLatest": check_latest, "force": force }),
            cx,
        );
        let generation = self.target_generation;
        self.checking_updates = check_latest;
        self.cli_status_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::GET_HARNESS_CLI_STATUS, params)
                .await;
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                page.checking_updates = false;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<HarnessCliStatus>>(value) {
                        Ok(statuses) => {
                            if check_latest
                                && page.cli_update_prompt.is_none()
                                && let Some(status) = newly_available_cli_update(
                                    &statuses,
                                    &page.announced_cli_updates,
                                    &page.enabled_harness_ids(&statuses),
                                )
                            {
                                if let Some(version) = status.latest_version.clone() {
                                    page.announced_cli_updates.insert((status.harness, version));
                                }
                                page.cli_update_prompt = Some(status);
                            }
                            page.cli_status = statuses
                                .into_iter()
                                .map(|status| (status.harness, status))
                                .collect();
                        }
                        Err(err) => page.error = Some(err.to_string().into()),
                    },
                    Err(err) => page.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// One card's version line, fetched when the card is opened. The page used
    /// to probe every installed CLI as soon as the catalog landed; only the
    /// expanded card needs its own status.
    fn load_card_cli_status(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if self.cli_status.contains_key(&harness) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let params = self.with_target(
            serde_json::json!({ "harnesses": [harness], "checkLatest": false, "force": false }),
            cx,
        );
        let generation = self.target_generation;
        let task = cx.spawn(async move |this, cx| {
            let Ok(value) = engine
                .client()
                .call(methods::GET_HARNESS_CLI_STATUS, params)
                .await
            else {
                return;
            };
            let Ok(statuses) = serde_json::from_value::<Vec<HarnessCliStatus>>(value) else {
                return;
            };
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                for status in statuses {
                    page.cli_status.insert(status.harness, status);
                }
                cx.notify();
            })
            .ok();
        });
        self.card_status_tasks.insert(harness, task);
    }

    fn check_updates(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.load_cli_status(cx, true, true);
    }

    /// Enabled harnesses for prompt filtering; falls back to every status when
    /// the descriptor list has not landed yet (never suppress a real update).
    fn enabled_harness_ids(&self, statuses: &[HarnessCliStatus]) -> HashSet<HarnessId> {
        match &self.harnesses {
            Loadable::Ready(list) => list
                .iter()
                .filter(|descriptor| descriptor_enabled(descriptor))
                .map(|descriptor| descriptor.id)
                .collect(),
            _ => statuses.iter().map(|status| status.harness).collect(),
        }
    }

    fn render_cli_update_dialog(
        &mut self,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let status = self.cli_update_prompt.as_ref()?;
        let harness = status.harness;
        let name = harness_display_name(harness);
        let theme = Theme::of(cx).clone();
        let version_copy = match (&status.installed_version, &status.latest_version) {
            (Some(installed), Some(latest)) => {
                format!("Version {installed} is installed; version {latest} is available.")
            }
            _ => "A newer version is available.".to_string(),
        };
        let card = popover::dialog_card(&theme)
            .child(popover::dialog_title(
                &theme,
                &format!("{name} update available"),
            ))
            .child(div().mt(px(8.0)).child(popover::dialog_body(
                &theme,
                format!("{version_copy} New models often need the latest version."),
            )))
            .child(
                div()
                    .mt(px(16.0))
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        popover::btn_ghost(&theme, "Later", "cli-update-later", cx.entity_id())
                            .id("cli-update-later")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cli_update_prompt = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        popover::btn_primary(&theme, "Update")
                            .id("cli-update-now")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cli_update_prompt = None;
                                this.manage_cli(harness, cx);
                            })),
                    ),
            )
            .into_any_element();
        Some(popover::modal("harness-cli-update-dialog", viewport, card))
    }

    /// Flip one harness on the target device. The reply carries the device's
    /// fresh catalog, so the cards repaint from the authoritative state in one
    /// round trip; refusals (engine guards) land in the error strip.
    fn toggle(&mut self, harness: HarnessId, enabled: bool, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine is not running — wait for it to connect, then retry.".into());
            cx.notify();
            return;
        };
        // First-run onboarding: enabling an agent that needs a login reveals
        // its account section right away — the user sees they CAN add an
        // account, nothing is started for them.
        if enabled && self.embedded && requires_login(harness) {
            self.expanded.insert(harness);
            self.load_card_cli_status(harness, cx);
            cx.notify();
        }
        let params = self.with_target(
            serde_json::json!({
                "harness": harness,
                "enabled": enabled,
            }),
            cx,
        );
        self.error = None;
        self.toggle_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::SET_HARNESS_ENABLED, params)
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(value) => {
                        if let Ok(list) = serde_json::from_value::<Vec<HarnessDescriptor>>(value) {
                            page.harnesses = Loadable::Ready(list);
                        }
                        // The composer caches its catalog per space — poke
                        // every Pickers to re-fetch, or the rail keeps the
                        // old set until restart.
                        crate::pickers::bump_harness_catalog(cx);
                    }
                    Err(err) => page.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn manage_cli(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let params = self.with_target(serde_json::json!({ "harness": harness }), cx);
        let generation = self.target_generation;
        self.error = None;
        self.managing_cli = Some(harness);
        self.manage_cli_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::MANAGE_HARNESS_CLI, params)
                .await;
            this.update(cx, |page, cx| {
                if page.target_generation != generation {
                    return;
                }
                page.managing_cli = None;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<HarnessDescriptor>>(value) {
                        Ok(list) => {
                            page.harnesses = Loadable::Ready(list);
                            // Only the harness whose CLI just changed needs a
                            // new probe — not every installed CLI.
                            page.cli_status.remove(&harness);
                            page.load_card_cli_status(harness, cx);
                            crate::pickers::bump_harness_catalog(cx);
                        }
                        Err(err) => page.error = Some(err.to_string().into()),
                    },
                    Err(err) => page.error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// `ListAgentAccounts` supplies the account rows and their cached quota
    /// windows, probing on a cache miss so usage badges are available on first
    /// visit. A failed read keeps the last good snapshot on screen and reports
    /// itself separately from the harness list.
    fn load_accounts(&mut self, cx: &mut Context<Self>) {
        self.load_generation = self.load_generation.wrapping_add(1);
        let generation = self.load_generation;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.accounts_loading = false;
            if matches!(self.accounts, Loadable::Ready(_)) {
                self.accounts_error = Some("Refresh failed: engine not connected".into());
            } else {
                self.accounts = Loadable::Error("Engine not connected".into());
            }
            cx.notify();
            return;
        };
        // Only the first load has nothing to show yet; afterwards the previous
        // snapshot stays rendered while the new one is in flight.
        if matches!(self.accounts, Loadable::Idle) {
            self.accounts = Loadable::Loading;
        }
        self.accounts_loading = true;
        let params = self.with_target(serde_json::json!({ "usageMode": "cached" }), cx);
        self.accounts_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_AGENT_ACCOUNTS, params)
                .await;
            this.update(cx, |page, cx| {
                if page.load_generation != generation {
                    return;
                }
                page.accounts_loading = false;
                let previous = page.accounts.ready().cloned();
                let parsed = result.map_err(|err| err.to_string()).and_then(|value| {
                    serde_json::from_value::<AgentAccountsSnapshot>(value)
                        .map_err(|err| err.to_string())
                });
                let login_account_visible = parsed.as_ref().is_ok_and(|snapshot| {
                    completed_browser_login_has_account(page.login.as_ref(), snapshot)
                });
                let duplicate_copilot_login = parsed.as_ref().is_ok_and(|snapshot| {
                    completed_copilot_login_is_duplicate(page.login.as_ref(), snapshot)
                });
                page.accounts = match parsed {
                    Ok(snapshot) => {
                        page.accounts_error = None;
                        Loadable::Ready(snapshot)
                    }
                    Err(message) if previous.is_some() => {
                        // Keep the last successful account snapshot visible
                        // when a background refresh fails transiently.
                        page.accounts_error = Some(format!("Refresh failed: {message}").into());
                        Loadable::Ready(previous.expect("checked above"))
                    }
                    Err(message) => {
                        page.accounts_error = Some(message.clone().into());
                        Loadable::Error(message)
                    }
                };
                if login_account_visible || duplicate_copilot_login {
                    if duplicate_copilot_login {
                        page.error = Some(
                            "This GitHub account is already connected. Sign in with a different GitHub account to add another."
                                .into(),
                        );
                    }
                    page.login = None;
                    page.poll_task = None;
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Switch / Forget an account.
    /// One row per agent, in `ListHarnesses` order. Enabled agents are grouped
    /// first; disabled agents remain available under "Other providers".
    /// The collapsed row carries identity and connection state; expanded
    /// details carry its controls, accounts, and any CLI sign-in hand-off.
    fn cards(
        &self,
        descriptors: &[HarnessDescriptor],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> (Vec<AnyElement>, Vec<AnyElement>) {
        use crate::settings::widgets;
        let enabled_count = descriptors
            .iter()
            .filter(|descriptor| descriptor_enabled(descriptor))
            .count();
        let rows: Vec<(bool, AnyElement)> = descriptors
            .iter()
            .enumerate()
            .filter_map(|(ix, descriptor)| {
                let harness = descriptor.id;
                let name = harness_display_name(harness);
                let installed = descriptor.installed;
                let enabled = descriptor_enabled(descriptor);
                let interactive = toggle_interactive(installed, enabled, enabled_count);
                let cli_status = self.cli_status.get(&harness);
                let update_available = cli_status.is_some_and(|status| status.update_available);
                let show_manage_button = cli_status.is_some_and(|status| {
                    status.managed
                        && (!installed
                            || status.update_available
                            || status.latest_version.is_none())
                });
                let managing = self.managing_cli == Some(harness);
                let (icon_path, tint) = crate::pickers::harness_brand_icon(harness);

                let snapshot = self.accounts.ready();
                let accounts: Vec<&AgentAccount> = snapshot
                    .map(|snapshot| provider_accounts(snapshot, harness))
                    .unwrap_or_default();
                let identity = snapshot.and_then(|snapshot| identity_report(snapshot, harness));
                let identity_error = matches!(
                    identity.map(|report| &report.status),
                    Some(AgentIdentityStatus::Error { .. })
                );
                let accounts_known = matches!(self.accounts, Loadable::Ready(_));
                let (summary, summary_warning) = snapshot
                    .map(|snapshot| identity_summary(snapshot, harness, &accounts))
                    .unwrap_or_default();
                let subtitle: SharedString = if let Some(account) = accounts.first() {
                    account
                        .email
                        .as_deref()
                        .or(account.display_name.as_deref())
                        .unwrap_or("Connected")
                        .into()
                } else {
                    match identity.map(|report| &report.status) {
                        Some(AgentIdentityStatus::Detected { identity, .. }) => identity
                            .clone()
                            .unwrap_or_else(|| "Connected".to_string())
                            .into(),
                        Some(AgentIdentityStatus::NotConnected) => "Not connected".into(),
                        Some(AgentIdentityStatus::NotExposed { .. }) => "Verification".into(),
                        Some(AgentIdentityStatus::Error { .. }) => "Verification failed".into(),
                        None if !accounts_known => {
                            if self.accounts_error.is_some()
                                || matches!(self.accounts, Loadable::Error(_))
                            {
                                "Status unavailable".into()
                            } else {
                                "Verification".into()
                            }
                        }
                        None if !installed => "Not downloaded".into(),
                        None if cli_login_command(harness).is_some() => "Sign in via CLI".into(),
                        None => "Not connected".into(),
                    }
                };
                let search_text = format!(
                    "{} {} {} {} {}",
                    descriptor.name,
                    name,
                    subtitle,
                    blurb(harness),
                    cli_name(harness)
                )
                .to_lowercase();
                if !self.search_query.is_empty()
                    && !search_text.contains(self.search_query.as_str())
                {
                    return None;
                }

                let mut meta: Vec<AnyElement> = vec![
                    div()
                        .child(SharedString::from(blurb(harness)))
                        .into_any_element(),
                ];
                if !installed {
                    meta.push(
                        div()
                            .text_color(theme.warning_muted.opacity(0.9))
                            .child(SharedString::from(format!(
                                "Install the {} CLI to enable",
                                cli_name(harness)
                            )))
                            .into_any_element(),
                    );
                } else if !matches!(self.harnesses, Loadable::Ready(_)) {
                    meta.push(
                        div()
                            .text_color(theme.text_muted.opacity(0.65))
                            .child(SharedString::from(
                                "Checking this device\u{2019}s install state\u{2026}",
                            ))
                            .into_any_element(),
                    );
                }
                if let Some(status) = cli_status {
                    if installed && status.installed_version.is_none() {
                        meta.push(
                            div()
                                .text_color(theme.warning_muted.opacity(0.9))
                                .child(SharedString::from(
                                    "The installed CLI version could not be read",
                                ))
                                .into_any_element(),
                        );
                    }
                    if let Some(installed_version) = &status.installed_version {
                        let version_text = if status.update_available {
                            format!(
                                "v{installed_version} → v{} available",
                                status.latest_version.as_deref().unwrap_or_default()
                            )
                        } else {
                            format!("Version {installed_version}")
                        };
                        meta.push(
                            div()
                                .text_color(if status.update_available {
                                    theme.warning_muted
                                } else {
                                    theme.text_muted.opacity(0.75)
                                })
                                .child(SharedString::from(version_text))
                                .into_any_element(),
                        );
                    } else if let Some(latest_version) = &status.latest_version {
                        meta.push(
                            div()
                                .text_color(theme.text_muted.opacity(0.75))
                                .child(SharedString::from(format!(
                                    "Latest version {latest_version}"
                                )))
                                .into_any_element(),
                        );
                    }
                    if status.managed && status.check_error.is_some() {
                        meta.push(
                            div()
                                .text_color(theme.warning_muted.opacity(0.9))
                                .child(SharedString::from(format!(
                                    "Update check failed: {}",
                                    status.check_error.as_deref().unwrap_or_default()
                                )))
                                .into_any_element(),
                        );
                    } else if status.managed
                        && installed
                        && status.latest_version.is_none()
                        && status.installed_version.is_some()
                    {
                        meta.push(
                            div()
                                .text_color(theme.text_muted.opacity(0.65))
                                .child(SharedString::from(
                                    "Automatic update checks aren't available for this CLI",
                                ))
                                .into_any_element(),
                        );
                    }
                }
                if !summary.is_empty() {
                    meta.push(
                        div()
                            .text_color(if summary_warning {
                                theme.warning_muted.opacity(0.9)
                            } else {
                                theme.text_muted.opacity(0.75)
                            })
                            .child(summary)
                            .into_any_element(),
                    );
                }
                if let Some(note) = mono_account_note(harness, !accounts.is_empty()) {
                    meta.push(
                        div()
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(SharedString::from(note))
                            .into_any_element(),
                    );
                }

                let tile = div()
                    .flex_none()
                    .size(px(20.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        crate::icons::icon(icon_path)
                            .size(px(18.0))
                            .text_color(tint.unwrap_or(theme.text_muted)),
                    );

                let mut actions = div().flex().flex_row().items_center().gap(px(8.0));
                if show_manage_button {
                    let label = if managing {
                        "Working…"
                    } else if installed {
                        "Update"
                    } else {
                        "Install"
                    };
                    let action_icon = if installed && update_available {
                        crate::icons::REFRESH
                    } else {
                        crate::icons::ADD_CIRCLE
                    };
                    actions = actions.child(
                        widgets::ghost_action(theme)
                            .id(("provider-manage-cli", ix))
                            .hover(|s| widgets::ghost_hover(theme, s))
                            .when(!managing, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.manage_cli(harness, cx);
                                }))
                            })
                            .child(
                                crate::icons::icon(action_icon)
                                    .size(px(14.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(SharedString::from(label)),
                    );
                }

                let activation = widgets::toggle_switch(theme, enabled)
                    .id(("provider-toggle", ix))
                    .when(interactive, |el| {
                        el.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle(harness, !enabled, cx);
                            }))
                    });

                // Body: this provider's warnings, then its accounts, then the
                // auth entry point. A failed accounts read is never painted as
                // "not connected" — the page-level strip explains it instead.
                let mut body = div().flex().flex_col().w_full().min_w_0();
                if show_manage_button {
                    body = body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(16.0))
                            .py(px(8.0))
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(actions),
                    );
                }
                body = body.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(px(16.0))
                        .py(px(8.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .text_size(px(11.5))
                        .text_color(theme.text_muted.opacity(0.7))
                        .children(meta),
                );
                if let Loadable::Ready(snapshot) = &self.accounts {
                    for warning in snapshot
                        .warnings
                        .iter()
                        .filter(|warning| warning.harness == harness)
                    {
                        body = body.child(widgets::warning_strip(theme, warning.message.clone()));
                    }
                }
                if accounts_known && accounts.is_empty() && !identity_error {
                    let copy = if cli_login_command(harness).is_some() {
                        format!("{name} sign-in is managed by its own CLI.")
                    } else if supports_in_app_login(harness) {
                        format!("No {name} login detected on this device.")
                    } else {
                        String::new()
                    };
                    if !copy.is_empty() {
                        body = body.child(
                            div()
                                .px(px(20.0))
                                .py(px(18.0))
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(8.0))
                                .text_center()
                                .text_size(px(13.0))
                                .text_color(theme.text_muted.opacity(0.75))
                                .child(SharedString::from(copy)),
                        );
                    }
                }
                if accounts_known {
                    body = body.children(
                        accounts
                            .iter()
                            .enumerate()
                            .map(|(row, account)| {
                                self.render_account_row(account, row == 0, theme, cx)
                            })
                            .collect::<Vec<AnyElement>>(),
                    );
                } else if !matches!(self.accounts, Loadable::Error(_)) {
                    body = body.child(
                        div()
                            .px(px(20.0))
                            .py(px(14.0))
                            .text_size(px(12.0))
                            .text_color(theme.text_muted.opacity(0.65))
                            .child(SharedString::from("Loading accounts…")),
                    );
                }

                if supports_in_app_login(harness) {
                    body = body.child(
                        div()
                            .px(px(20.0))
                            .py(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .when(!accounts.is_empty(), |el| {
                                el.border_t_1().border_color(theme.border)
                            })
                            .child(
                                widgets::ghost_action(theme)
                                    .id(("provider-add-account", ix))
                                    .hover(|s| widgets::ghost_hover(theme, s))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.request_login(harness, cx);
                                    }))
                                    .child(
                                        crate::icons::icon(crate::icons::ADD_CIRCLE)
                                            .size(px(16.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(SharedString::from(add_account_label(
                                        harness,
                                        !accounts.is_empty(),
                                    ))),
                            ),
                    );
                } else if let Some(command) = cli_login_command(harness) {
                    body = body.child(
                        div()
                            .px(px(20.0))
                            .py(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .when(!accounts.is_empty(), |el| {
                                el.border_t_1().border_color(theme.border)
                            })
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(login_instructions(harness))),
                            )
                            .child(
                                widgets::ghost_action(theme)
                                    .id(("provider-copy-login-command", ix))
                                    .hover(|s| widgets::ghost_hover(theme, s))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.copy_login_command(harness, cx);
                                    }))
                                    .child(
                                        crate::icons::icon(crate::icons::DOCUMENT)
                                            .size(px(14.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(SharedString::from(
                                        if self.copied_login_command == Some(harness) {
                                            "Command copied"
                                        } else {
                                            "Copy sign-in command"
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_muted.opacity(0.5))
                                    .child(SharedString::from(command)),
                            ),
                    );
                }

                Some((
                    enabled,
                    div()
                        .id(("provider-card", ix))
                        .w_full()
                        .min_w_0()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.card_glass_bg())
                        .overflow_hidden()
                        .child(
                            div()
                                .id(("provider-card-header", ix))
                                .w_full()
                                .px(px(16.0))
                                .py(px(11.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(16.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(crate::theme::ink(0.025)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    toggle_expanded(&mut this.expanded, harness);
                                    if is_expanded(&this.expanded, harness) {
                                        this.load_card_cli_status(harness, cx);
                                    }
                                    cx.notify();
                                }))
                                .child(tile)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_size(px(14.5))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(SharedString::from(name)),
                                        )
                                        .child(
                                            div()
                                                .mt(px(3.0))
                                                .text_size(px(12.5))
                                                .text_color(theme.text_muted.opacity(0.8))
                                                .child(subtitle),
                                        ),
                                )
                                .child(activation)
                                .child(
                                    crate::icons::icon(if is_expanded(&self.expanded, harness) {
                                        crate::icons::ALT_ARROW_DOWN
                                    } else {
                                        crate::icons::ALT_ARROW_RIGHT
                                    })
                                    .flex_none()
                                    .size(px(16.0))
                                    .text_color(theme.text_muted.opacity(0.6)),
                                ),
                        )
                        .when(is_expanded(&self.expanded, harness), |row| row.child(body))
                        .into_any_element(),
                ))
            })
            .collect();
        let mut active_rows = Vec::new();
        let mut other_rows = Vec::new();
        for (active, row) in rows {
            let group = if active {
                &mut active_rows
            } else {
                &mut other_rows
            };
            group.push(row);
        }
        (active_rows, other_rows)
    }

    fn account_action(
        &mut self,
        method: &'static str,
        account: &AgentAccount,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            // Surface a dead engine handle instead of silently no-oping; the
            // headed log default is `warn`, so this stays visible there too.
            tracing::warn!(method, account = %account.id, "account_action dropped: no engine handle");
            self.error = Some("Engine is not running — wait for it to connect, then retry.".into());
            cx.notify();
            return;
        };
        self.busy_account = Some(account.id.clone());
        self.error = None;
        // Tolerant param shape: both `id` and `accountId` plus the harness.
        let params = self.with_target(
            serde_json::json!({
                "id": account.id,
                "accountId": account.id,
                "harness": account.harness,
            }),
            cx,
        );
        let account_id = account.id.clone();
        let account_harness = account.harness;
        let is_switch = method == methods::ACTIVATE_AGENT_ACCOUNT;
        tracing::debug!(method, account = %account.id, "account_action dispatching");
        self.action_task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            if let Err(err) = &result {
                // A failed switch/forget must be diagnosable under the headed
                // default filter (`warn`), not only with RUST_LOG=debug.
                tracing::warn!(method, error = %err, "account_action failed");
            }
            this.update(cx, |page, cx| {
                page.busy_account = None;
                match result {
                    Ok(_) => {
                        if is_switch && let Loadable::Ready(snapshot) = &mut page.accounts {
                            select_active_account(snapshot, account_harness, &account_id);
                        }
                        page.load_accounts(cx);
                    }
                    Err(err) => page.error = Some(format!("{err}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    // ---- add-account flows ----

    /// Entry point for every "add account" affordance: on a replace-only
    /// provider (accounts exist and none is switchable) a new login
    /// overwrites the current one, so confirm first (issue #77).
    fn request_login(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        let mut has_account = false;
        let mut all_replace_only = true;
        for account in self
            .accounts
            .ready()
            .into_iter()
            .flat_map(|snapshot| snapshot.accounts.iter())
            .filter(|account| account.harness == harness)
        {
            has_account = true;
            all_replace_only &= !account.switchable;
        }
        if has_account && all_replace_only {
            self.confirm_replace = Some(harness);
            cx.notify();
            return;
        }
        self.start_login(harness, cx);
    }

    fn start_login(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine is not running — wait for it to connect, then retry.".into());
            cx.notify();
            return;
        };
        let prior_accounts: HashMap<String, Option<i64>> = self
            .accounts
            .ready()
            .into_iter()
            .flat_map(|snapshot| snapshot.accounts.iter())
            .filter(|account| account.harness == harness)
            .map(|account| (account.id.clone(), account.saved_at))
            .collect();
        self.login = Some(LoginFlow::Starting { harness });
        self.error = None;
        // Preflight hint only (never blocking): the page may target a REMOTE
        // device (`targetDeviceId` passthrough) while this check runs on the
        // local daemon — a missing local `codex` says nothing about the remote.
        if harness == HarnessId::Codex && !codex_on_path() {
            self.error = Some(
                "Local `codex` CLI not found on this device's PATH — if the target device lacks it too, run `codex login` there manually, then Refresh."
                    .into(),
            );
            // Fall through: the relayed RPC is the ground truth.
        }
        let params = self.with_target(serde_json::json!({ "harness": harness }), cx);
        self.action_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::START_AGENT_LOGIN, params)
                .await;
            this.update(cx, |page, cx| {
                match result.and_then(|value| {
                    serde_json::from_value::<AgentLoginStart>(value)
                        .map_err(|e| komet_rpc::RpcError::Failed(e.to_string()))
                }) {
                    Ok(start) => {
                        if !start.url.is_empty() {
                            cx.open_url(&start.url);
                        }
                        match start.mode {
                            AgentLoginMode::PasteCode => {
                                page.code_input
                                    .update(cx, |input, cx| input.set_text("", cx));
                                page.login = Some(LoginFlow::PasteCode {
                                    harness,
                                    start,
                                    submitting: false,
                                    error: None,
                                });
                            }
                            AgentLoginMode::Browser => {
                                // One-time codes are pasted into the provider's
                                // page: copy it up front so the user only has to
                                // switch windows (issue #77).
                                if let Some(code) = start.user_code.clone() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(code));
                                }
                                page.login = Some(LoginFlow::Browser {
                                    harness,
                                    start,
                                    message: None,
                                    error: None,
                                    completed: false,
                                    prior_accounts,
                                    expired: false,
                                });
                                page.spawn_poll(cx);
                            }
                        }
                    }
                    Err(err) => {
                        page.login = None;
                        let mut message = format!("Login failed to start: {err}");
                        if harness == HarnessId::Codex {
                            message.push_str(
                                " — fallback: run `codex login` in a terminal, then Refresh.",
                            );
                        }
                        page.error = Some(message.into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn submit_code(&mut self, cx: &mut Context<Self>) {
        let Some(LoginFlow::PasteCode {
            start, submitting, ..
        }) = &mut self.login
        else {
            return;
        };
        if *submitting {
            return;
        }
        let code = self.code_input.read(cx).text().trim().to_string();
        if code.is_empty() {
            return;
        }
        let login_id = start.login_id.clone();
        *submitting = true;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let params = self.with_target(serde_json::json!({ "loginId": login_id, "code": code }), cx);
        self.action_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::COMPLETE_AGENT_LOGIN, params)
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(_) => {
                        page.login = None;
                        page.load_accounts(cx);
                    }
                    Err(err) => {
                        if let Some(LoginFlow::PasteCode {
                            submitting, error, ..
                        }) = &mut page.login
                        {
                            *submitting = false;
                            *error = Some(format!("{err}").into());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// The browser-wait poll loop: PollAgentLogin every ~1.5s (doubling to 8s
    /// across consecutive transport failures) until Done/Error. A transient
    /// RPC or malformed-reply failure retries with backoff instead of killing
    /// the flow (issue #77); only [`MAX_POLL_FAILURES`] in a row ends it.
    /// After `Done`, the account list is polled for at most
    /// [`POST_DONE_WAIT`] — on expiry the dialog offers an explicit retry
    /// instead of refreshing forever.
    fn spawn_poll(&mut self, cx: &mut Context<Self>) {
        let Some(LoginFlow::Browser {
            start,
            completed,
            expired: false,
            ..
        }) = &self.login
        else {
            return;
        };
        let login_id = start.login_id.clone();
        let resume_completed = *completed;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let params = self.with_target(serde_json::json!({ "loginId": login_id }), cx);
        let accounts_params = self.with_target(serde_json::json!({ "usageMode": "none" }), cx);
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            let mut login_completed = resume_completed;
            // The post-Done wait is bounded from when the wait STARTS — a
            // resumed poll (retry after expiry) gets a fresh window.
            let mut done_at = resume_completed.then(Instant::now);
            let mut poll_failures = 0u32;
            let mut delay = Duration::from_millis(1500);
            loop {
                cx.background_executor().timer(delay).await;
                delay = Duration::from_millis(1500);
                let outcome = if login_completed {
                    if done_at.is_some_and(|at| at.elapsed() > POST_DONE_WAIT) {
                        this.update(cx, |page, cx| {
                            if let Some(LoginFlow::Browser {
                                expired,
                                message,
                                ..
                            }) = &mut page.login
                            {
                                *expired = true;
                                *message = Some(
                                    "Signed in, but the new account hasn't shown up yet — \
                                     it may still be saving. Check again or close."
                                        .into(),
                                );
                                page.poll_task = None;
                            }
                            cx.notify();
                            true
                        })
                    } else {
                        let result = engine
                            .client()
                            .call(methods::LIST_AGENT_ACCOUNTS, accounts_params.clone())
                            .await;
                        this.update(cx, |page, cx| {
                            if !matches!(
                                page.login.as_ref(),
                                Some(LoginFlow::Browser {
                                    completed: true,
                                    expired: false,
                                    ..
                                })
                            ) {
                                return true;
                            }
                            page.accounts_loading = false;
                            let previous = page.accounts.ready().cloned();
                            let parsed = result.map_err(|err| err.to_string()).and_then(|value| {
                                serde_json::from_value::<AgentAccountsSnapshot>(value)
                                    .map_err(|err| err.to_string())
                            });
                            let account_visible = parsed.as_ref().is_ok_and(|snapshot| {
                                completed_browser_login_has_account(page.login.as_ref(), snapshot)
                            });
                            let duplicate_copilot_login = parsed.as_ref().is_ok_and(|snapshot| {
                                completed_copilot_login_is_duplicate(
                                    page.login.as_ref(),
                                    snapshot,
                                )
                            });
                            page.accounts = match parsed {
                                Ok(snapshot) => {
                                    page.accounts_error = None;
                                    Loadable::Ready(snapshot)
                                }
                                Err(message) if previous.is_some() => {
                                    page.accounts_error =
                                        Some(format!("Refresh failed: {message}").into());
                                    Loadable::Ready(previous.expect("checked above"))
                                }
                                Err(message) => {
                                    page.accounts_error = Some(message.clone().into());
                                    Loadable::Error(message)
                                }
                            };
                            if account_visible || duplicate_copilot_login {
                                if duplicate_copilot_login {
                                    page.error = Some(
                                        "This GitHub account is already connected. Sign in with a different GitHub account to add another."
                                            .into(),
                                    );
                                }
                                page.login = None;
                                page.poll_task = None;
                                cx.notify();
                                return true;
                            }
                            if let Some(LoginFlow::Browser { message, .. }) = &mut page.login {
                                *message = Some("Signed in; waiting for the saved account…".into());
                            }
                            cx.notify();
                            false
                        })
                    }
                } else {
                    let result = engine
                        .client()
                        .call(methods::POLL_AGENT_LOGIN, params.clone())
                        .await;
                    let poll = result.as_ref().ok().and_then(|value| {
                        serde_json::from_value::<AgentLoginPoll>(value.clone()).ok()
                    });
                    // A transport error or a malformed reply is transient
                    // until proven persistent: back off and keep polling.
                    if poll.is_none() {
                        poll_failures += 1;
                        delay = (delay * 2).min(Duration::from_millis(8000));
                    } else {
                        poll_failures = 0;
                    }
                    if poll
                        .as_ref()
                        .is_some_and(|poll| poll.status == AgentLoginStatus::Done)
                    {
                        login_completed = true;
                        done_at = Some(Instant::now());
                    }
                    this.update(cx, |page, cx| {
                        let Some(LoginFlow::Browser {
                            message,
                            error,
                            completed,
                            ..
                        }) = &mut page.login
                        else {
                            return true; // dialog dismissed — stop polling
                        };
                        match poll {
                            Some(poll) => match poll.status {
                                AgentLoginStatus::Done => {
                                    *completed = true;
                                    *message = Some("Signed in; refreshing saved accounts…".into());
                                    cx.notify();
                                    false
                                }
                                AgentLoginStatus::Error => {
                                    *error = Some(
                                        poll.message
                                            .unwrap_or_else(|| "Login failed".to_string())
                                            .into(),
                                    );
                                    cx.notify();
                                    true
                                }
                                AgentLoginStatus::Pending => {
                                    if let Some(text) = poll.message {
                                        *message = Some(text.into());
                                    }
                                    cx.notify();
                                    false
                                }
                            },
                            None => {
                                if poll_failures >= MAX_POLL_FAILURES {
                                    *error = Some(
                                        "Lost contact with the engine while waiting for \
                                         sign-in — check the connection and try again."
                                            .into(),
                                    );
                                    cx.notify();
                                    return true;
                                }
                                *message = Some("Connection lost — retrying…".into());
                                cx.notify();
                                false
                            }
                        }
                    })
                };
                match outcome {
                    Ok(true) | Err(_) => break,
                    Ok(false) => {}
                }
            }
        }));
    }

    /// The post-`Done` wait expired: reopen the account-list poll with a
    /// fresh bounded window instead of leaving the dialog spinning forever.
    fn retry_login_wait(&mut self, cx: &mut Context<Self>) {
        if let Some(LoginFlow::Browser {
            expired, message, ..
        }) = &mut self.login
        {
            *expired = false;
            *message = Some("Signed in; refreshing saved accounts…".into());
        }
        self.spawn_poll(cx);
        cx.notify();
    }

    fn cancel_login(&mut self, cx: &mut Context<Self>) {
        let login_id = match &self.login {
            Some(LoginFlow::PasteCode { start, .. }) | Some(LoginFlow::Browser { start, .. }) => {
                Some(start.login_id.clone())
            }
            _ => None,
        };
        self.login = None;
        self.poll_task = None;
        if let (Some(login_id), Some(engine)) = (login_id, self.state.read(cx).engine().cloned()) {
            let params = self.with_target(serde_json::json!({ "loginId": login_id }), cx);
            self.action_task = Some(cx.spawn(async move |_, _| {
                if let Err(err) = engine
                    .client()
                    .call(methods::CANCEL_AGENT_LOGIN, params)
                    .await
                {
                    tracing::debug!(error = %err, "CancelAgentLogin failed (best-effort)");
                }
            }));
        }
        cx.notify();
    }

    // ---- render pieces ----

    /// One account row (komet settings.agents.tsx `AccountRow`): initial
    /// avatar and email left; badges over the Switch/Forget actions
    /// right-anchored.
    ///
    /// The Switch/Forget element ids embed the account id, not the row index:
    /// gpui keys interactive element state by the id path, and row indices
    /// restart at zero per provider section — two buttons sharing
    /// `("account-switch", 0)` share one `pending_mouse_down` cell, and the
    /// first-painted one's capture-phase mouse-up clears it before the
    /// other's handler runs, silently eating every click on later sections.
    fn render_account_row(
        &self,
        account: &AgentAccount,
        first: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::settings::widgets;
        let is_busy = self.busy_account.as_deref() == Some(account.id.as_str());
        let email: SharedString = account
            .email
            .clone()
            .or_else(|| account.display_name.clone())
            .unwrap_or_else(|| "Unknown account".into())
            .into();
        let initial: SharedString = email
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".into())
            .into();
        let switch_account = account.clone();
        let forget_account = account.clone();
        // Globally-unique interactive ids — see render_account_row doc.
        let forget_id: SharedString = format!("account-forget-{}", account.id).into();
        let switch_id: SharedString = format!("account-switch-{}", account.id).into();

        let badges = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .when(account.active, |el| {
                el.child(widgets::badge_active(theme, "Active"))
            })
            .when_some(account.plan_label.clone(), |el, plan| {
                el.child(widgets::badge(theme, plan))
            })
            .when_some(account_usage_badge(account), |el, (label, remaining)| {
                let color = match remaining {
                    Some(percent) if percent <= 10 => theme.danger,
                    Some(percent) if percent <= 30 => theme.warning,
                    Some(_) => theme.success_muted,
                    None => theme.text_muted,
                };
                el.child(
                    div()
                        .flex_none()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded_full()
                        .bg(color.opacity(0.12))
                        .text_size(px(10.5))
                        .text_color(color)
                        .child(SharedString::from(label)),
                )
            });

        // Actions only on INACTIVE accounts (komet `{!account.active && …}`):
        // an icon-only Forget (trash, hover → foreground) then Switch, which
        // reads "Switching…" while the activate round-trips.
        let actions: Option<gpui::Div> = (!account.active).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .id(forget_id)
                        .rounded(px(6.0))
                        .px(px(6.0))
                        .py(px(4.0))
                        .text_color(theme.text_muted)
                        .cursor_pointer()
                        .when(is_busy, |el| el.opacity(0.5))
                        .hover(|s| s.bg(crate::theme::ink(0.06)).text_color(theme.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.account_action(methods::FORGET_AGENT_ACCOUNT, &forget_account, cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        ),
                )
                .when(account.switchable, |el| {
                    el.child(
                        crate::popover::btn_primary(
                            theme,
                            if is_busy { "Switching…" } else { "Switch" },
                        )
                        .id(switch_id)
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .text_size(px(11.5))
                        .when(is_busy, |el| el.opacity(0.5))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.account_action(
                                methods::ACTIVATE_AGENT_ACCOUNT,
                                &switch_account,
                                cx,
                            );
                        })),
                    )
                })
        });

        div()
            .px(px(20.0))
            .py(px(8.0))
            .when(!first, |el| el.border_t_1().border_color(theme.border))
            .flex()
            .flex_row()
            .items_stretch()
            .gap(px(12.0))
            .child(
                // Initial avatar: size-8 rounded-full border bg-white/[0.03].
                div()
                    .flex_none()
                    .self_center()
                    .size(px(32.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(crate::theme::ink(0.03))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child(initial),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(widgets::row_title(theme, email)),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_end()
                    .justify_between()
                    .gap(px(8.0))
                    .child(badges)
                    .children(actions),
            )
            .into_any_element()
    }

    fn render_login_dialog(
        &mut self,
        viewport: gpui::Size<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        let red_text = theme.danger_muted.opacity(0.9); // red-300
        let login = self.login.as_ref()?;
        let title = login.title();
        let url_link =
            |id: &'static str, label: &'static str, url: &str, cx: &mut Context<Self>| {
                let open_url = url.to_string();
                // "Reopen the …" text link (komet: `text-[12px]
                // text-muted-foreground/60 hover:underline`).
                div()
                    .id(id)
                    .mt(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted.opacity(0.6))
                    .truncate()
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme.text))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.open_url(&open_url);
                    }))
                    .child(SharedString::from(label))
            };
        let body: AnyElement = match login {
            LoginFlow::Starting { .. } => div()
                .mt(px(8.0))
                .child(popover::skeleton_rows(
                    "login-starting",
                    &theme,
                    2,
                    cx.entity_id(),
                    window,
                    cx,
                ))
                .into_any_element(),
            LoginFlow::PasteCode {
                harness,
                start,
                submitting,
                error,
                ..
            } => {
                let submitting = *submitting;
                let copy = match harness {
                    HarnessId::Antigravity => {
                        "A terminal-based Google sign-in has started. Approve access in \
                         the browser, then paste the authorization code Google shows \
                         you below. Your current login is untouched until you switch."
                    }
                    HarnessId::Devin => {
                        "The Devin CLI started a manual sign-in. Approve access in the \
                         browser, then paste the token Devin shows you below."
                    }
                    _ => {
                        "A browser window opened. Sign in to the account you want to add, \
                         approve access, then paste the code Anthropic shows you below. Your \
                         current login is untouched until you switch."
                    }
                };
                div()
                    .flex()
                    .flex_col()
                    .child(div().mt(px(8.0)).child(popover::dialog_body(&theme, copy)))
                    .child(url_link(
                        "login-open-url",
                        "Reopen the authorization page",
                        &start.url,
                        cx,
                    ))
                    .child(
                        div().mt(px(12.0)).child(
                            popover::dialog_field(self.code_input.clone().into_any_element())
                                .font_family(theme.font_mono.clone())
                                .text_size(px(13.0)),
                        ),
                    )
                    .when_some(error.clone(), |el, message| {
                        el.child(
                            div()
                                .mt(px(8.0))
                                .text_size(px(12.0))
                                .text_color(red_text)
                                .child(message),
                        )
                    })
                    .child(
                        div()
                            .mt(px(16.0))
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                popover::btn_ghost(
                                    &theme,
                                    "Cancel",
                                    "login-cancel",
                                    cx.entity_id(),
                                )
                                .id("login-cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_login(cx))),
                            )
                            .child(
                                popover::btn_primary(
                                    &theme,
                                    if submitting {
                                        "Verifying…"
                                    } else {
                                        add_account_label(
                                            *harness,
                                            self.accounts.ready().is_some_and(|snapshot| {
                                                !provider_accounts(snapshot, *harness).is_empty()
                                            }),
                                        )
                                    },
                                )
                                .id("login-submit-code")
                                .when(submitting, |el| el.opacity(0.5))
                                .on_click(cx.listener(|this, _, _, cx| this.submit_code(cx))),
                            ),
                    )
                    .into_any_element()
            }
            LoginFlow::Browser {
                harness,
                start,
                message,
                error,
                completed,
                expired,
                ..
            } => {
                let has_error = error.is_some();
                let instructions = match harness {
                    HarnessId::Copilot => {
                        "Authorize GitHub in the browser to connect your Copilot account. Copilot keeps a single account — the new login replaces the current one."
                    }
                    HarnessId::Codex => {
                        "Finish signing in to OpenAI in your browser. The new login is captured in an isolated profile — your current session is untouched until you switch."
                    }
                    HarnessId::Cursor => {
                        "Finish signing in to Cursor in your browser. Your current session is untouched until you switch."
                    }
                    HarnessId::Grok => {
                        "Finish signing in to Grok in your browser. The CLI writes the new login to its own store once you approve the code."
                    }
                    HarnessId::Muse => {
                        "Approve the Meta account code in your browser. Komet waits for the Muse CLI to finish the sign-in."
                    }
                    HarnessId::Cline => {
                        "Finish signing in to Cline in your browser. The Cline CLI stores the account and Komet picks it up automatically."
                    }
                    HarnessId::Qoder => {
                        "Finish signing in to Qoder in your browser. Komet waits for the Qoder CLI to store the new account."
                    }
                    _ => "Finish signing in to the provider in your browser.",
                };
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .mt(px(8.0))
                            .child(popover::dialog_body(&theme, instructions)),
                    )
                    .when_some(start.user_code.clone(), |el, code| {
                        let copy_code = code.clone();
                        el.child(
                            div()
                                .mt(px(12.0))
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.text_muted)
                                        .child(SharedString::from(match *harness {
                                            HarnessId::Copilot => {
                                                "Enter this one-time code on GitHub"
                                            }
                                            _ => "Enter this one-time code in your browser",
                                        })),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(px(20.0))
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(theme.text)
                                                .child(code),
                                        )
                                        .child(
                                            // The code is auto-copied when the
                                            // dialog opens; this is the manual
                                            // fallback (issue #77).
                                            popover::btn_ghost(
                                                &theme,
                                                "Copy",
                                                "login-copy-code",
                                                cx.entity_id(),
                                            )
                                            .id("login-copy-code")
                                            .on_click(
                                                cx.listener(move |_, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_code.clone(),
                                                        ),
                                                    );
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    })
                    .child(url_link(
                        "login-open-url-browser",
                        "Reopen the sign-in page",
                        &start.url,
                        cx,
                    ))
                    .when(!has_error && !completed, |el| {
                        el.child(
                            div()
                                .mt(px(16.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    crate::thinking_orbs::ThinkingOrb::new(
                                        crate::thinking_orbs::OrbState::Connecting,
                                        24.0,
                                    )
                                    .speed(1.25)
                                    .driven(
                                        cx.entity_id(),
                                        window,
                                        cx,
                                    ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_muted.opacity(0.7))
                                        .child(message.clone().unwrap_or_else(|| {
                                            SharedString::from("Waiting for the browser…")
                                        })),
                                ),
                        )
                    })
                    .when(*completed && !*expired, |el| {
                        el.child(
                            div()
                                .mt(px(16.0))
                                .text_size(px(12.5))
                                .text_color(theme.success)
                                .child(message.clone().unwrap_or_else(|| {
                                    SharedString::from("Signed in; refreshing saved accounts…")
                                })),
                        )
                    })
                    .when(*expired, |el| {
                        el.child(
                            div()
                                .mt(px(16.0))
                                .text_size(px(12.5))
                                .text_color(theme.warning)
                                .child(message.clone().unwrap_or_else(|| {
                                    SharedString::from(
                                        "Signed in, but the new account hasn't shown up yet.",
                                    )
                                })),
                        )
                    })
                    .when_some(error.clone(), |el, message| {
                        el.child(
                            div()
                                .mt(px(12.0))
                                .text_size(px(12.0))
                                .text_color(red_text)
                                .child(message),
                        )
                    })
                    .child(
                        div()
                            .mt(px(16.0))
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .when(*expired, |el| {
                                el.child(
                                    popover::btn_primary(&theme, "Check again")
                                        .id("login-retry-wait")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.retry_login_wait(cx)),
                                        ),
                                )
                            })
                            .child(
                                popover::btn_ghost(
                                    &theme,
                                    if has_error || *completed {
                                        "Close"
                                    } else {
                                        "Cancel"
                                    },
                                    "login-cancel",
                                    cx.entity_id(),
                                )
                                .id("login-cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_login(cx))),
                            ),
                    )
                    .into_any_element()
            }
        };
        let card = popover::dialog_card(&theme)
            .child(popover::dialog_title(&theme, title))
            .child(body)
            .into_any_element();
        Some(popover::modal("add-account-dialog", viewport, card))
    }

    /// Replace-only providers (Copilot): confirm that the new login
    /// overwrites the current account before the flow starts.
    fn render_replace_dialog(
        &self,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let harness = self.confirm_replace?;
        let theme = Theme::of(cx).clone();
        let name = PROVIDERS
            .iter()
            .find(|(id, _, _)| *id == harness)
            .map(|(_, name, _)| *name)
            .unwrap_or("this provider");
        let title = format!("Replace {name} account?");
        let body = format!(
            "{name} keeps a single account. Signing in again replaces the \
             current one — the old login is removed."
        );
        let card = popover::dialog_card(&theme)
            .child(popover::dialog_title(&theme, &title))
            .child(popover::dialog_body(&theme, body))
            .child(
                div()
                    .mt(px(16.0))
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        popover::btn_ghost(&theme, "Cancel", "replace-cancel", cx.entity_id())
                            .id("replace-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_replace = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        popover::btn_primary(&theme, "Replace account")
                            .id("replace-confirm")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_replace = None;
                                this.start_login(harness, cx);
                            })),
                    ),
            )
            .into_any_element();
        Some(popover::modal("replace-account-dialog", viewport, card))
    }

    /// The page-header controls (Check updates / Refresh / device switcher).
    /// Onboarding embeds the page without them.
    fn render_toolbar(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        use crate::settings::widgets;
        // Driven by the load flags, not the `Loadable` states: a reload keeps
        // the previous cards on screen, so `Loading` no longer means in flight.
        let refreshing = self.harnesses_loading || self.accounts_loading;
        let has_query = !self.search_query.is_empty();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .min_w_0()
            .items_center()
            .gap(px(10.0))
            .child(
                widgets::ghost_action(theme)
                    .id("providers-check-updates")
                    .flex_none()
                    .text_size(px(12.5))
                    .hover(|s| widgets::ghost_hover(theme, s))
                    .when(!self.checking_updates, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| this.check_updates(cx)))
                    })
                    .child(crate::icons::icon(crate::icons::REFRESH).size(px(14.0)))
                    .child(SharedString::from(if self.checking_updates {
                        "Checking for updates…"
                    } else {
                        "Check for updates"
                    })),
            )
            .child(
                widgets::ghost_action(theme)
                    .id("providers-refresh")
                    .flex_none()
                    .text_size(px(12.5))
                    .hover(|s| widgets::ghost_hover(theme, s))
                    .when(refreshing, |el| el.opacity(0.5))
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                    .child(
                        crate::icons::icon(crate::icons::REFRESH)
                            .size(px(16.0))
                            .text_color(theme.text_muted),
                    )
                    .child(SharedString::from("Refresh")),
            )
            .child(self.render_device_switcher(theme, cx))
            .child(
                crate::search_layout::field("providers-search", 190.0, 120.0, 190.0)
                    .h(px(30.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(crate::theme::ink(0.04))
                    .px(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        crate::icons::icon(crate::icons::SEARCH)
                            .size(px(14.0))
                            .text_color(theme.text_muted.opacity(0.75)),
                    )
                    .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                    .when(has_query, |el| {
                        el.child(
                            div()
                                .id("providers-search-clear")
                                .size(px(18.0))
                                .rounded(px(4.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|style| style.bg(crate::theme::ink(0.08)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.search_input.update(cx, |input, cx| {
                                        input.set_text("", cx);
                                    });
                                }))
                                .child(
                                    crate::icons::icon(crate::icons::CLOSE)
                                        .size(px(11.0))
                                        .text_color(theme.text_muted),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for ProvidersPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::settings::widgets;
        let theme = Theme::of(cx).clone();
        let dialog = self.render_login_dialog(window.viewport_size(), window, cx);
        let update_dialog = self.render_cli_update_dialog(window.viewport_size(), cx);
        let replace_dialog = self.render_replace_dialog(window.viewport_size(), cx);
        let toolbar = self.render_toolbar(&theme, cx);
        let custom_agent_query = self.search_query.clone();
        let custom_agents_for_render: Vec<_> = self
            .custom_agents
            .iter()
            .filter(|agent| {
                custom_agent_query.is_empty()
                    || agent.name.to_lowercase().contains(&custom_agent_query)
                    || agent.command.to_lowercase().contains(&custom_agent_query)
            })
            .cloned()
            .collect();
        let custom_agent_section = div()
            .mt(px(24.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Custom ACP agents"),
                    )
                    .when(!self.adding_custom_agent, |el| {
                        el.child(
                            div()
                                .id("custom-agent-add")
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .cursor_pointer()
                                .text_color(theme.text)
                                .child("+ Add an agent")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_custom_agent_form(None, cx);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("Add any local agent that speaks ACP. Komet saves its command and starts it directly, without a shell."),
            )
            .when_some(self.custom_agents_error.clone(), |el, message| {
                el.child(widgets::error_strip(&theme, message))
            })
            .when(self.custom_agents_loading && self.custom_agents.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child("Loading custom agents…"),
                )
            })
            .when(
                !self.custom_agents_loading
                    && self
                        .custom_agents
                        .iter()
                        .all(|agent| !agent.name.to_lowercase().contains(&self.search_query)
                            && !agent.command.to_lowercase().contains(&self.search_query))
                    && self.custom_agent_feedback.is_none(),
                |el| {
                    el.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(if self.custom_agents.is_empty() {
                                "No custom agents yet. Add one to use any local ACP-compatible agent."
                            } else {
                                "No custom agents match this search."
                            }),
                    )
                },
            )
            .children(
                custom_agents_for_render
                    .iter()
                    .map(|agent| self.render_custom_agent_card(agent, &theme, cx)),
            )
            .when_some(self.custom_agent_feedback.clone(), |el, (success, message)| {
                el.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(if success { theme.accent } else { theme.warning })
                        .child(message),
                )
            })
            .when(self.adding_custom_agent, |el| {
                let editing = self.editing_custom_agent_id.is_some();
                let saving_or_checking = self.custom_agent_saving || self.custom_agent_checking;
                el.child(
                    div()
                        .mt(px(4.0))
                        .p(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(if editing { "Edit agent" } else { "Add a custom agent" }),
                        )
                        .when(!editing, |form| {
                            form.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child("Start from a preset:"),
                                    )
                                    .children(CUSTOM_ACP_PRESETS.iter().enumerate().map(
                                        |(index, (_, name, _, _))| {
                                            div()
                                                .id(("custom-agent-preset", index))
                                                .px(px(8.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .border_1()
                                                .border_color(theme.border)
                                                .cursor_pointer()
                                                .text_size(px(11.5))
                                                .text_color(theme.text)
                                                .child(*name)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.apply_custom_agent_preset(index, cx);
                                                }))
                                        },
                                    )),
                            )
                        })
                        .child(crate::popover::dialog_field(
                            self.custom_name_input.clone().into_any_element(),
                        ))
                        .when(editing, |form| {
                            form.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.text_muted)
                                    .child(format!(
                                        "Agent ID: {}",
                                        self.editing_custom_agent_id.as_deref().unwrap_or_default()
                                    )),
                            )
                        })
                        .when(!editing, |form| {
                            form.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(crate::popover::dialog_field(
                                                self.custom_id_input.clone().into_any_element(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("custom-agent-suggest-id")
                                            .px(px(8.0))
                                            .py(px(5.0))
                                            .rounded(px(5.0))
                                            .border_1()
                                            .border_color(theme.border)
                                            .cursor_pointer()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child("Suggest ID")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let id = suggested_custom_agent_id(
                                                    this.custom_name_input.read(cx).text(),
                                                );
                                                this.custom_id_input.update(cx, |input, cx| {
                                                    input.set_text(id, cx);
                                                });
                                            })),
                                    ),
                            )
                        })
                        .child(crate::popover::dialog_field(
                            self.custom_command_input.clone().into_any_element(),
                        ))
                        .child(crate::popover::dialog_field(
                            self.custom_args_input.clone().into_any_element(),
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("Enter one argument per line. Presets cover Goose, Qwen Code, and Oh My Pi."),
                        )
                        .child(crate::popover::dialog_field(
                            self.custom_env_input.clone().into_any_element(),
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("One environment variable name per line. Values come from Komet's environment and are never saved here."),
                        )
                        .child(crate::popover::dialog_field(
                            self.custom_account_list_input.clone().into_any_element(),
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("The list command must print JSON: [{\"id\":\"...\",\"name\":\"...\",\"active\":true}]. IDs are non-secret. Commands run without a shell."),
                        )
                        .child(crate::popover::dialog_field(
                            self.custom_account_login_input.clone().into_any_element(),
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("The login command should open a browser-based sign-in flow and exit when complete; it cannot prompt for terminal input. Output is not saved or shown."),
                        )
                        .when_some(self.custom_agent_form_error.clone(), |form, message| {
                            form.child(widgets::error_strip(&theme, message))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .mt(px(4.0))
                                .child(
                                    div()
                                        .id("custom-agent-check")
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .border_1()
                                        .border_color(theme.border)
                                        .cursor_pointer()
                                        .text_color(theme.text)
                                        .when(saving_or_checking, |el| {
                                            el.opacity(0.5).cursor_default()
                                        })
                                        .child(if self.custom_agent_checking {
                                            "Checking…"
                                        } else {
                                            "Check agent"
                                        })
                                        .when(!saving_or_checking, |el| {
                                            el.on_click(cx.listener(|this, _, _, cx| {
                                                this.check_custom_agent(cx);
                                            }))
                                        }),
                                )
                                .child(
                                    div()
                                        .id("custom-agent-save")
                                        .px(px(12.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .bg(theme.accent_strong)
                                        .text_color(theme.on_accent)
                                        .cursor_pointer()
                                        .when(saving_or_checking, |el| {
                                            el.opacity(0.5).cursor_default()
                                        })
                                        .child(if self.custom_agent_saving {
                                            "Saving…"
                                        } else if editing {
                                            "Save changes"
                                        } else {
                                            "Add agent"
                                        })
                                        .when(!saving_or_checking, |el| {
                                            el.on_click(cx.listener(|this, _, _, cx| {
                                                this.save_custom_agent(cx);
                                            }))
                                        }),
                                )
                                .child(
                                    div()
                                        .id("custom-agent-cancel")
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .text_color(theme.text_muted)
                                        .child("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adding_custom_agent = false;
                                            this.editing_custom_agent_id = None;
                                            this.custom_agent_form_error = None;
                                            this.custom_agent_feedback = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            });

        // Cards paint from the static agent table first and reconcile with the
        // engine's catalog when it lands, so Providers is usable — names,
        // toggles, Connect — during a slow engine boot or after a failed read.
        let list_error = match &self.harnesses {
            Loadable::Error(message) => Some(message.clone()),
            _ => None,
        };
        let descriptors = match &self.harnesses {
            Loadable::Ready(list) => visible_harnesses(list)
                .into_iter()
                .filter(|descriptor| descriptor.id != HarnessId::CustomAcp)
                .collect(),
            _ => placeholder_descriptors(),
        };
        let (active_rows, other_rows) = self.cards(&descriptors, &theme, cx);
        let has_active = !active_rows.is_empty();
        let has_custom = self.adding_custom_agent
            || self.custom_agents_loading
            || self.custom_agents_error.is_some()
            || self.custom_agents.iter().any(|agent| {
                self.search_query.is_empty()
                    || agent.name.to_lowercase().contains(&self.search_query)
                    || agent.command.to_lowercase().contains(&self.search_query)
            });
        let has_other = !other_rows.is_empty() || has_custom;
        let no_results = !has_active && !has_other;
        let active_group = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .children(active_rows)
            .into_any_element();
        let other_group = div()
            .mt(px(22.0))
            .child(
                div()
                    .mb(px(10.0))
                    .text_size(px(14.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from("Active providers")),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .children(other_rows)
                    .when(has_custom, |el| el.child(custom_agent_section)),
            )
            .into_any_element();
        let body: AnyElement = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child(SharedString::from(
                        "Expand an agent card to check install/update options and manage sign-in.",
                    )),
            )
            .when_some(list_error, |el, message| {
                el.child(
                    div().child(widgets::error_strip(&theme, message)).child(
                        widgets::ghost_action(&theme)
                            .id("providers-retry")
                            .mt(px(8.0))
                            .hover(|s| widgets::ghost_hover(&theme, s))
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                            .child(SharedString::from("Retry")),
                    ),
                )
            })
            .when(has_active, |el| el.child(active_group))
            .when(!has_active && has_other, |el| {
                el.child(
                    div()
                        .py(px(8.0))
                        .text_size(px(12.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from("No active providers")),
                )
            })
            .when(has_other, |el| el.child(other_group))
            .when(no_results, |el| {
                el.child(
                    div()
                        .py(px(16.0))
                        .text_size(px(13.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from("No providers found")),
                )
            })
            .into_any_element();

        if self.embedded {
            return div()
                .id("providers-page-embedded")
                .w_full()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .when_some(self.error.clone(), |el, message| {
                    el.child(
                        widgets::error_strip(&theme, message)
                            .id("providers-error")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    )
                })
                .when_some(self.accounts_error.clone(), |el, message| {
                    el.child(
                        widgets::error_strip(&theme, message)
                            .id("providers-accounts-error")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.accounts_error = None;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    div()
                        .mb(px(10.0))
                        .text_size(px(14.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(SharedString::from("Other providers")),
                )
                .child(body)
                .when_some(dialog, |el, dialog| el.child(dialog))
                .when_some(update_dialog, |el, dialog| el.child(dialog))
                .when_some(replace_dialog, |el, dialog| el.child(dialog));
        }

        div()
            .id("providers-page")
            .size_full()
            .overflow_y_scroll()
            .w_full()
            .max_w(px(680.0))
            .mx_auto()
            .px(px(16.0))
            .pt(px(16.0))
            .pb(px(64.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(SharedString::from("Active providers")),
                    )
                    .child(div().flex_1())
                    .child(toolbar),
            )
            .when_some(self.error.clone(), |el, message| {
                el.child(
                    widgets::error_strip(&theme, message)
                        .id("providers-error")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        })),
                )
            })
            .when_some(self.accounts_error.clone(), |el, message| {
                el.child(
                    widgets::error_strip(&theme, message)
                        .id("providers-accounts-error")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.accounts_error = None;
                            cx.notify();
                        })),
                )
            })
            .child(body)
            // Footer note (komet: `mt-6 text-[12px] leading-relaxed
            // text-muted-foreground/60`).
            .child(
                div()
                    .mt(px(24.0))
                    .text_size(px(12.0))
                    .line_height(px(19.0))
                    .text_color(theme.text_muted.opacity(0.6))
                    .child(SharedString::from(
                        "Switching rewrites the CLI\u{2019}s stored login, so new \
                         agent sessions use the selected account immediately. On \
                         macOS, an already-running Claude Code can hold the previous \
                         login for up to ~30 seconds (Keychain cache).",
                    )),
            )
            .when_some(dialog, |el, dialog| el.child(dialog))
            .when_some(update_dialog, |el, dialog| el.child(dialog))
            .when_some(replace_dialog, |el, dialog| el.child(dialog))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_agent_id_suggestions_are_normalized_and_bounded() {
        assert_eq!(suggested_custom_agent_id("Goose"), "goose");
        assert_eq!(suggested_custom_agent_id("Qwen Code"), "qwen-code");
        assert_eq!(suggested_custom_agent_id("Oh My Pi"), "oh-my-pi");
        assert_eq!(suggested_custom_agent_id("  !!!  "), "");
        assert_eq!(suggested_custom_agent_id(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn custom_agent_presets_use_the_expected_acp_commands() {
        assert_eq!(CUSTOM_ACP_PRESETS.len(), 3);
        assert_eq!(
            CUSTOM_ACP_PRESETS[0],
            ("goose", "Goose", "goose", &["acp"][..])
        );
        assert_eq!(
            CUSTOM_ACP_PRESETS[1],
            ("qwen", "Qwen Code", "qwen", &["--acp"][..])
        );
        assert_eq!(
            CUSTOM_ACP_PRESETS[2],
            ("omp", "Oh My Pi", "omp", &["acp"][..])
        );
    }

    fn usage_window(
        label: &str,
        used_fraction: f32,
        window_seconds: Option<u32>,
    ) -> AgentUsageWindow {
        AgentUsageWindow {
            label: label.into(),
            used_fraction,
            resets_at: None,
            display_value: None,
            window_seconds,
        }
    }

    fn account_with_usage(
        harness: HarnessId,
        usage_windows: Vec<AgentUsageWindow>,
    ) -> AgentAccount {
        AgentAccount {
            id: "account-1".into(),
            harness,
            email: Some("user@example.com".into()),
            plan_label: None,
            active: true,
            usage_windows,
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        }
    }

    #[test]
    fn usage_badge_shows_remaining_on_the_tightest_quota_window() {
        let account = account_with_usage(
            HarnessId::Codex,
            vec![
                usage_window("7-day", 0.5, None),
                usage_window("monthly", 0.95, None),
            ],
        );

        assert_eq!(
            usage_period_label(&account.usage_windows[0]),
            "Hebdomadaire"
        );
        assert_eq!(
            account_usage_badge(&account),
            Some(("5 % left · Mensuelle · reset unavailable".into(), Some(5)))
        );
    }

    #[test]
    fn usage_reset_countdown_formats_missing_future_and_expired_times() {
        let now = Utc::now();
        assert_eq!(reset_countdown(None, now), "reset unavailable");
        assert_eq!(
            reset_countdown(Some(now + chrono::Duration::minutes(135)), now),
            "resets in 2 h 15 min"
        );
        assert_eq!(
            reset_countdown(Some(now - chrono::Duration::seconds(1)), now),
            "reset due"
        );
    }

    #[test]
    fn usage_badge_is_absent_without_reported_usage_or_for_retired_antigravity_windows() {
        let mut grok = account_with_usage(HarnessId::Grok, vec![]);
        grok.active = false;
        let antigravity = account_with_usage(
            HarnessId::Antigravity,
            vec![usage_window("Claude model", 0.9, Some(7 * 24 * 60 * 60))],
        );

        assert_eq!(account_usage_badge(&grok), None);
        assert_eq!(account_usage_badge(&antigravity), None);
    }

    #[test]
    fn active_codex_and_grok_show_unavailable_when_usage_cannot_be_read() {
        for harness in [HarnessId::Codex, HarnessId::Grok] {
            let account = account_with_usage(harness, vec![]);
            assert_eq!(
                account_usage_badge(&account),
                Some(("Usage unavailable".into(), None))
            );
        }
    }

    #[test]
    fn every_login_required_agent_is_a_provider_card() {
        let agents = [
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Cursor,
            HarnessId::Devin,
            HarnessId::Grok,
            HarnessId::Hermes,
            HarnessId::Opencode,
            HarnessId::Pi,
            HarnessId::Antigravity,
            HarnessId::Muse,
            HarnessId::Copilot,
            HarnessId::Cline,
            HarnessId::Qoder,
        ];
        for agent in agents {
            assert!(
                requires_login(agent),
                "{} should be listed in Providers",
                agent.display_name()
            );
            assert!(PROVIDERS.iter().any(|(provider, _, _)| *provider == agent));
        }
        assert!(
            !PROVIDERS
                .iter()
                .any(|(provider, _, _)| *provider == HarnessId::Perch)
        );
        assert!(!requires_login(HarnessId::Perch));
        assert!(!requires_login(HarnessId::Mock));
    }

    #[test]
    fn perch_has_no_fabricated_account_flow() {
        assert!(!supports_in_app_login(HarnessId::Perch));
        assert_eq!(cli_login_command(HarnessId::Perch), None);
        assert!(blurb(HarnessId::Perch).contains("Custom ACP"));
    }

    #[test]
    fn completed_browser_login_closes_when_its_account_is_visible() {
        let account = AgentAccount {
            id: "copilot-1".into(),
            harness: HarnessId::Copilot,
            email: Some("octocat".into()),
            plan_label: None,
            active: false,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        };
        let copilot_login = |completed, prior_accounts| LoginFlow::Browser {
            harness: HarnessId::Copilot,
            start: AgentLoginStart {
                login_id: "login-1".into(),
                url: "https://github.com/login/device".into(),
                mode: AgentLoginMode::Browser,
                user_code: None,
            },
            message: None,
            error: None,
            completed,
            prior_accounts,
            expired: false,
        };
        let empty = AgentAccountsSnapshot {
            accounts: vec![],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(!completed_browser_login_has_account(
            Some(&copilot_login(true, HashMap::new())),
            &empty
        ));
        let saved = AgentAccountsSnapshot {
            accounts: vec![account.clone()],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(!completed_browser_login_has_account(
            Some(&copilot_login(false, HashMap::new())),
            &saved
        ));
        let prior = HashMap::from([("copilot-1".to_string(), None)]);
        let with_new_account = AgentAccountsSnapshot {
            accounts: vec![
                account,
                AgentAccount {
                    id: "copilot-2".into(),
                    ..saved.accounts[0].clone()
                },
            ],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(completed_browser_login_has_account(
            Some(&copilot_login(true, prior)),
            &with_new_account
        ));
    }

    /// Copilot rows are also imported from the user's own `gh` config, so an
    /// account that predates the flow says nothing about the login being added.
    /// Dismissing on it closed the dialog on the OLD account while the finished
    /// one was never saved — the "added but never shows up" bug. The duplicate
    /// must still end the flow, with a message instead of silence.
    #[test]
    fn duplicate_copilot_login_is_reported_not_mistaken_for_success() {
        let existing = AgentAccount {
            id: "copilot-1".into(),
            harness: HarnessId::Copilot,
            email: Some("octocat".into()),
            plan_label: None,
            active: true,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        };
        let snapshot = AgentAccountsSnapshot {
            accounts: vec![existing],
            warnings: vec![],
            statuses: vec![],
        };
        let login = LoginFlow::Browser {
            harness: HarnessId::Copilot,
            start: AgentLoginStart {
                login_id: "login-1".into(),
                url: "https://github.com/login/device".into(),
                mode: AgentLoginMode::Browser,
                user_code: None,
            },
            message: None,
            error: None,
            completed: true,
            prior_accounts: HashMap::from([("copilot-1".to_string(), None)]),
            expired: false,
        };
        assert!(!completed_browser_login_has_account(
            Some(&login),
            &snapshot
        ));
        assert!(completed_copilot_login_is_duplicate(
            Some(&login),
            &snapshot
        ));
    }

    /// Issue #77: completion is a NEW id or an UPDATED `saved_at` — a
    /// pre-existing untouched account for the same provider must never
    /// satisfy the wait, and a same-account re-login that bumps `saved_at`
    /// counts as success rather than a duplicate.
    #[test]
    fn browser_login_requires_new_or_updated_account() {
        let codex_account = |id: &str, saved_at: Option<i64>| AgentAccount {
            id: id.into(),
            harness: HarnessId::Codex,
            email: Some("octocat@example.com".into()),
            plan_label: None,
            active: true,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at,
        };
        let login = |prior: HashMap<String, Option<i64>>| LoginFlow::Browser {
            harness: HarnessId::Codex,
            start: AgentLoginStart {
                login_id: "login-2".into(),
                url: "https://chatgpt.com".into(),
                mode: AgentLoginMode::Browser,
                user_code: None,
            },
            message: None,
            error: None,
            completed: true,
            prior_accounts: prior,
            expired: false,
        };
        // The account that predates the flow, untouched: NOT a completion.
        let pre_existing = AgentAccountsSnapshot {
            accounts: vec![codex_account("codex-1", Some(1000))],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(!completed_browser_login_has_account(
            Some(&login(HashMap::from([("codex-1".to_string(), Some(1000))]))),
            &pre_existing
        ));
        // Same id, bumped saved_at (same-account re-login / token refresh):
        // an update — success.
        let updated = AgentAccountsSnapshot {
            accounts: vec![codex_account("codex-1", Some(2000))],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(completed_browser_login_has_account(
            Some(&login(HashMap::from([("codex-1".to_string(), Some(1000))]))),
            &updated
        ));
        // A brand-new id: success.
        let added = AgentAccountsSnapshot {
            accounts: vec![
                codex_account("codex-1", Some(1000)),
                codex_account("codex-2", Some(3000)),
            ],
            warnings: vec![],
            statuses: vec![],
        };
        assert!(completed_browser_login_has_account(
            Some(&login(HashMap::from([("codex-1".to_string(), Some(1000))]))),
            &added
        ));
    }

    /// The page must paint every card before the engine answers `ListHarnesses`
    /// (a cold assembly takes tens of seconds) and after a failed read.
    #[test]
    fn placeholders_list_every_agent_with_an_optimistic_toggle() {
        let placeholders = placeholder_descriptors();
        assert_eq!(placeholders.len(), PROVIDERS.len());
        for ((id, name, _), descriptor) in PROVIDERS.iter().zip(&placeholders) {
            assert_eq!(descriptor.id, *id);
            assert_eq!(&descriptor.name, name);
            // Unknown yet: the toggle stays clickable and the engine's reply
            // (or refusal) reconciles it.
            assert!(descriptor.installed);
            assert_eq!(descriptor.enabled, None);
        }
        assert!(!placeholders.iter().any(|d| d.id == HarnessId::Mock));
    }

    #[test]
    fn provider_grouping_puts_active_first() {
        let account = |id: &str, harness: HarnessId, active: bool| AgentAccount {
            id: id.into(),
            harness,
            email: None,
            plan_label: None,
            active,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        };
        let snapshot = AgentAccountsSnapshot {
            accounts: vec![
                account("c1", HarnessId::ClaudeCode, false),
                account("x1", HarnessId::Codex, false),
                account("c2", HarnessId::ClaudeCode, true),
            ],
            warnings: vec![],
            statuses: vec![],
        };
        let claude = provider_accounts(&snapshot, HarnessId::ClaudeCode);
        let ids: Vec<&str> = claude.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["c2", "c1"], "active account leads");
        assert_eq!(provider_accounts(&snapshot, HarnessId::Codex).len(), 1);
        assert!(provider_accounts(&snapshot, HarnessId::Cursor).is_empty());
    }

    #[test]
    fn account_summary_names_the_active_account() {
        let account = |id: &str, email: &str, active: bool| AgentAccount {
            id: id.into(),
            harness: HarnessId::ClaudeCode,
            email: Some(email.into()),
            plan_label: None,
            active,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        };
        let active = account("a", "me@x.dev", true);
        let other = account("b", "other@x.dev", false);
        assert_eq!(
            account_summary(&[&active, &other]).to_string(),
            "2 accounts · Active: me@x.dev"
        );
        assert_eq!(
            account_summary(&[&other]).to_string(),
            "1 account · Not connected"
        );
        assert_eq!(account_summary(&[]).to_string(), "");
    }

    #[test]
    fn the_last_enabled_agent_cannot_be_switched_off() {
        assert!(!toggle_interactive(true, true, 1));
        assert!(toggle_interactive(true, true, 2));
        assert!(toggle_interactive(true, false, 1));
        assert!(!toggle_interactive(false, false, 3));
        // An enabled agent whose CLI disappeared can still be turned off.
        assert!(toggle_interactive(false, true, 2));
        assert!(!toggle_interactive(false, true, 1));
    }

    #[test]
    fn newly_available_cli_updates_are_prompted_once_per_version() {
        let status = HarnessCliStatus {
            harness: HarnessId::ClaudeCode,
            installed_version: Some("2.1.320".into()),
            latest_version: Some("2.2.209".into()),
            managed: true,
            update_available: true,
            check_error: None,
        };

        let enabled = HashSet::from([HarnessId::ClaudeCode]);
        assert_eq!(
            newly_available_cli_update(std::slice::from_ref(&status), &HashSet::new(), &enabled)
                .map(|status| status.harness),
            Some(HarnessId::ClaudeCode)
        );
        let announced = HashSet::from([(HarnessId::ClaudeCode, "2.2.209".to_string())]);
        assert!(
            newly_available_cli_update(std::slice::from_ref(&status), &announced, &enabled)
                .is_none()
        );
        // A disabled harness never prompts, even with a newer release.
        assert!(newly_available_cli_update(&[status], &HashSet::new(), &HashSet::new()).is_none());
    }

    #[test]
    fn expanding_one_card_leaves_the_others_alone() {
        let mut expanded = HashSet::new();
        toggle_expanded(&mut expanded, HarnessId::ClaudeCode);
        toggle_expanded(&mut expanded, HarnessId::Codex);
        assert!(is_expanded(&expanded, HarnessId::ClaudeCode));
        assert!(is_expanded(&expanded, HarnessId::Codex));
        toggle_expanded(&mut expanded, HarnessId::ClaudeCode);
        assert!(!is_expanded(&expanded, HarnessId::ClaudeCode));
        assert!(is_expanded(&expanded, HarnessId::Codex));
    }

    #[test]
    fn switching_moves_the_antigravity_active_account() {
        let account = |id: &str, active: bool| AgentAccount {
            id: id.into(),
            harness: HarnessId::Antigravity,
            email: None,
            plan_label: None,
            active,
            usage_windows: vec![],
            display_name: None,
            organization: None,
            auth_kind: None,
            switchable: true,
            saved_at: None,
        };
        let baseline = AgentAccountsSnapshot {
            accounts: vec![account("old", true), account("selected", false)],
            warnings: vec![],
            statuses: vec![],
        };
        let flags = |s: &AgentAccountsSnapshot| -> Vec<bool> {
            s.accounts.iter().map(|a| a.active).collect()
        };

        let mut snapshot = baseline.clone();
        select_active_account(&mut snapshot, HarnessId::Antigravity, "selected");
        assert_eq!(
            flags(&snapshot),
            [false, true],
            "selected activated, previous released"
        );

        // Unknown id: the function early-returns, no flags move.
        let mut snapshot = baseline.clone();
        select_active_account(&mut snapshot, HarnessId::Antigravity, "missing");
        assert_eq!(flags(&snapshot), flags(&baseline));

        // Foreign harness: matches no account either, flags stay put.
        select_active_account(&mut snapshot, HarnessId::Codex, "selected");
        assert_eq!(flags(&snapshot), flags(&baseline));
    }

    fn status_snapshot(harness: HarnessId, status: AgentIdentityStatus) -> AgentAccountsSnapshot {
        AgentAccountsSnapshot {
            accounts: Vec::new(),
            warnings: Vec::new(),
            statuses: vec![AgentIdentityReport { harness, status }],
        }
    }

    #[test]
    fn identity_error_is_never_rendered_as_not_connected() {
        let snapshot = status_snapshot(
            HarnessId::ClaudeCode,
            AgentIdentityStatus::Error {
                message: "Keychain is locked".into(),
                retryable: true,
            },
        );
        let (summary, warning) = identity_summary(&snapshot, HarnessId::ClaudeCode, &[]);
        assert!(summary.contains("Keychain is locked"), "{summary}");
        assert!(summary.contains("unavailable"), "{summary}");
        assert!(
            !summary.to_lowercase().contains("not connected"),
            "{summary}"
        );
        assert!(warning);
    }

    #[test]
    fn not_exposed_identity_explains_what_the_cli_reports() {
        let snapshot = status_snapshot(
            HarnessId::Pi,
            AgentIdentityStatus::NotExposed {
                message: "Pi exposes only the provider".into(),
            },
        );
        let (summary, warning) = identity_summary(&snapshot, HarnessId::Pi, &[]);
        assert_eq!(summary.as_ref(), "Pi exposes only the provider");
        assert!(!warning);
    }

    #[test]
    fn perch_account_status_explains_the_missing_integration() {
        let snapshot = status_snapshot(
            HarnessId::Perch,
            AgentIdentityStatus::NotExposed {
                message: "Komet does not manage Perch accounts or provide a Perch sign-in flow"
                    .into(),
            },
        );
        let (summary, warning) = identity_summary(&snapshot, HarnessId::Perch, &[]);
        assert!(summary.contains("does not manage Perch accounts"));
        assert!(!warning);
    }

    #[test]
    fn mono_provider_labels_the_action_as_replace() {
        assert_eq!(
            add_account_label(HarnessId::Copilot, true),
            "Replace account"
        );
        assert_eq!(add_account_label(HarnessId::Copilot, false), "Add account");
        assert_eq!(
            add_account_label(HarnessId::ClaudeCode, true),
            "Add account"
        );
        assert!(mono_account_note(HarnessId::Opencode, true).is_some());
        assert!(mono_account_note(HarnessId::Opencode, false).is_none());
        assert!(mono_account_note(HarnessId::ClaudeCode, true).is_none());
    }
}
