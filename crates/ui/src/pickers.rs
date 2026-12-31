//! Composer pickers (feature-inventory §1.7): RepoPicker (recents + search +
//! in-app folder browser + clone/create), BranchPicker (search + isolated-
//! worktree toggle), HarnessModelPicker (harness rail + model list, harness
//! locked once the chat exists), TraitsPicker (reasoning ladder + advertised
//! model options; trigger shows the non-default summary "High · 1M · Fast").
//!
//! All selections accumulate into a [`DraftConfig`] the composer threads into
//! the Run command and the `Mutate createChat` call on first send.
//!
//! Pure logic (repo ordering, folder-browser navigation, traits summary) lives
//! in free functions with unit tests; RPC results land in [`Loadable`] slots
//! rendered as skeletons / inline errors with Retry.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent, SharedString,
    Subscription, Task, Window, div, prelude::*, px, relative,
};

use komet_engine::registry::HarnessDescriptor;
use komet_proto::{
    ChatConfig, HarnessId, Model, OrchestratorConfig, OrchestratorMode, OrchestratorRoleConfig,
    ReasoningLevel, RepoRef, SandboxLevel, Space,
};
use komet_rpc::methods;

/// Display cap for the ref list (paged UIs show 100 per page with a status
/// footer; a flat cap + "Showing X of Y refs" reads the same without
/// pagination plumbing).
const MAX_REF_ROWS: usize = 300;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::motion;
use crate::popover::{self, Loadable, MenuKey};
use crate::settings::composer::ComposerDefaults;
use crate::state::{AppState, EngineHandle};
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Catalog invalidation (Settings → Providers toggles)
// ---------------------------------------------------------------------------

/// Marker global: [`bump_harness_catalog`] pokes it whenever a Settings →
/// Agents toggle changes some device's enabled set, and every [`Pickers`]
/// observes it to force-refresh its cached harness catalog — without this the
/// composer served the boot-time list until restart (user report).
#[derive(Default)]
pub struct HarnessCatalogChanged;

impl gpui::Global for HarnessCatalogChanged {}

/// Notify all composers that some device's harness catalog changed. The
/// global carries no data — `default_global` pushes the observer effect, and
/// the observers re-fetch from the engine (the source of truth).
pub fn bump_harness_catalog(cx: &mut App) {
    cx.default_global::<HarnessCatalogChanged>();
}

// ---------------------------------------------------------------------------
// Draft config (what the pickers accumulate)
// ---------------------------------------------------------------------------

/// Everything a new chat is configured with before the first send. The folder
/// and device come from the selected SPACE — the draft only carries the git
/// extras (ref + checkout kind) and the run config.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DraftConfig {
    pub harness: Option<HarnessId>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    /// option id → choice id (only non-defaults are meaningful).
    pub model_options: serde_json::Map<String, serde_json::Value>,
    /// The picked ref (base branch in NewWorktree mode; a worktree's branch
    /// when reusing one). `None` = the repo's current branch.
    pub branch: Option<String>,
    /// Where the new session runs.
    pub checkout: CheckoutKind,
    /// Orchestrator pick (planner/executor roles) — the provider-like
    /// "Orchestrator" selection for the new chat; `None` = plain run.
    pub orchestrator: Option<komet_proto::OrchestratorConfig>,
}

/// Where a new session runs (`local | worktree`). "Current
/// worktree" is NOT a third mode — it's `Local` when the picked ref is already
/// materialized as a worktree (the session reuses that checkout's path).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CheckoutKind {
    /// The space's own folder — or the picked ref's existing worktree.
    #[default]
    Local,
    /// A fresh isolated worktree created off the picked base ref on send.
    NewWorktree,
}

/// The resolved on-send checkout action (composer consumes this — see
/// [`Pickers::checkout_plan`]).
#[derive(Debug, Clone, PartialEq)]
pub enum CheckoutPlan {
    /// Run in the space folder as-is. `branch` is the checkout's branch (the
    /// picked or current ref), carried onto `createChat` so the session names
    /// it from the first frame; `None` = refs never loaded.
    CurrentCheckout { branch: Option<String> },
    /// Reuse the picked ref's existing worktree (a cwd override; no git).
    ReuseWorktree { path: String, branch: String },
    /// `CreateWorktree` off `base` on send (komet mints a `komet/<name>`
    /// branch). `base: None` = refs never loaded — send falls back to the
    /// space folder rather than failing.
    NewWorktree { base: Option<String> },
}

/// The fully-resolved run configuration the composer sends: concrete harness,
/// model and reasoning (never a "default" passthrough once the catalog is
/// loaded), plus the explicit non-default option picks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedRunConfig {
    pub harness: Option<HarnessId>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    pub model_options: serde_json::Map<String, serde_json::Value>,
    /// External MCP servers enabled for this session (ids only — never values).
    pub mcp_server_ids: Vec<String>,
    /// Orchestrator selection (planner/executor roles) when this run is an
    /// orchestrated one — mirrors `ChatConfig.orchestrator`.
    pub orchestrator: Option<komet_proto::OrchestratorConfig>,
}

impl ResolvedRunConfig {
    /// The `ChatConfig` recorded on `Mutate createChat` (needs a known harness).
    /// `sandbox` is the level the chat runs at, saved so the chat reopens at
    /// that level on every device.
    pub fn chat_config(&self, sandbox: SandboxLevel) -> Option<ChatConfig> {
        Some(ChatConfig {
            harness: self.harness?,
            model: self.model.clone(),
            reasoning: self.reasoning,
            model_options: self.model_options.clone(),
            sandbox,
            // External MCP stays with the agent; Komet does not assign servers.
            mcp_server_ids: Vec::new(),
            orchestrator: self.orchestrator.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// Pure: default resolution (no "Default" placeholders — a concrete pick always)
// ---------------------------------------------------------------------------

/// The harness's default model: the first catalog row (both curated catalogs
/// lead with the flagship — komet's `pickDefaultModel` Opus preference maps to
/// the same row here).
pub fn default_model(models: &[Model]) -> Option<&Model> {
    models.first()
}

/// A model's default reasoning: X-High when the ladder offers it (komet
/// `DEFAULT_REASONING = "xhigh"`), else High, else the ladder's first entry.
/// `None` only for ladder-less models (e.g. Haiku's thinking toggle instead).
pub fn default_reasoning(ladder: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    // The recommended default is High (user-corrected — not X-High globally);
    // fall to Medium then the ladder's first entry for shorter ladders.
    if ladder.contains(&ReasoningLevel::High) {
        return Some(ReasoningLevel::High);
    }
    if ladder.contains(&ReasoningLevel::Medium) {
        return Some(ReasoningLevel::Medium);
    }
    ladder.first().copied()
}

/// Clamp a picked/remembered level to what the model actually offers: keep it
/// when the ladder lists it, else fall to the model's default (never a stale
/// or foreign level — komet use-run-config.ts's derived-model discipline).
pub fn clamp_reasoning(
    level: Option<ReasoningLevel>,
    ladder: &[ReasoningLevel],
) -> Option<ReasoningLevel> {
    match level {
        Some(level) if ladder.contains(&level) => Some(level),
        _ => default_reasoning(ladder),
    }
}

/// Prefix-driven modes are switches, so they stay out of the effort slider.
fn reasoning_slider_levels(ladder: &[ReasoningLevel]) -> Vec<ReasoningLevel> {
    ladder
        .iter()
        .copied()
        .filter(|level| *level != ReasoningLevel::Ultrathink)
        .collect()
}

// ---------------------------------------------------------------------------
// Pure: send-path sync (models-refresh T5 — zero friction, zero stale ids)
// ---------------------------------------------------------------------------

/// The catalog row whose reasoning-variant wire id equals `id`, if any.
/// Ids saved before the variant collapse (`gemini-3.1-pro-low`) keep
/// resolving to their family row instead of reading as vanished picks.
fn variant_family<'a>(live: &'a [Model], id: &str) -> Option<&'a Model> {
    live.iter().find(|m| {
        m.options.iter().any(|option| {
            option.id == komet_proto::REASONING_MODEL_VARIANTS
                && option.choices.iter().any(|choice| choice.label == id)
        })
    })
}

/// Whether the live catalog knows `id` — as a row id or as a variant wire id.
fn catalog_knows_id(live: &[Model], id: &str) -> bool {
    live.iter().any(|m| m.id == id) || variant_family(live, id).is_some()
}

/// The model id a run may actually carry for a remembered pick against the
/// harness's LIVE catalog: the pick verbatim when still offered, `None` when
/// it vanished (the harness then runs its own agent default). A vanished pick
/// must NEVER fall back to the catalog default — that would silently switch
/// the run to a sibling model. No pick at all keeps the catalog default (the
/// new-chat canvas resolves concrete values from the first frame).
pub fn sync_send_model_id(live: &[Model], remembered: Option<&str>) -> Option<String> {
    match remembered {
        Some(id) if live.iter().any(|m| m.id == id) => Some(id.to_string()),
        // Pre-collapse variant wire id → its family id (reasoning rides
        // separately and re-derives the same suffix at the adapter); a
        // vanished pick maps to `None` so the harness default runs.
        Some(id) => variant_family(live, id).map(|m| m.id.clone()),
        None => default_model(live).map(|m| m.id.clone()),
    }
}

/// Whether the remembered pick vanished from the live catalog: the chip then
/// reads "<remembered label> (unavailable)" — the label survives through the
/// sticky `remember_labels` store — and the send path carries `None` (see
/// [`sync_send_model_id`]). `false` while the catalog isn't loaded or is
/// empty (nothing to judge staleness against).
pub fn sync_model_is_stale(live: &[Model], remembered: Option<&str>) -> bool {
    !live.is_empty() && matches!(remembered, Some(id) if !catalog_knows_id(live, id))
}

/// Pure core of the send-path wiring: the model id a run may carry given the
/// LOADED live catalog (`None` = not loaded yet — nothing may ride the send
/// path) and the remembered pick. [`Pickers::send_model`] — and through it
/// [`Pickers::resolved`] — is a thin lookup delegating here with no
/// branching of its own, so the `resolved_wiring_*` test below executes the
/// exact decision the send path runs, including the not-loaded branch that
/// previously lived only behind `&App`. (A gpui `App` fixture calling
/// `resolved()` itself would be stronger, but needs gpui's `test-support`
/// feature — not enabled, a Cargo-level change out of scope.)
pub fn resolve_send_model(loaded: Option<&[Model]>, remembered: Option<&str>) -> Option<String> {
    sync_send_model_id(loaded?, remembered)
}

// ---------------------------------------------------------------------------
// Pure: labels + traits summary
// ---------------------------------------------------------------------------

pub fn reasoning_label(level: ReasoningLevel) -> &'static str {
    match level {
        ReasoningLevel::Minimal => "Minimal",
        ReasoningLevel::Low => "Low",
        ReasoningLevel::Medium => "Medium",
        ReasoningLevel::High => "High",
        ReasoningLevel::XHigh => "X-High",
        ReasoningLevel::Max => "Max",
        ReasoningLevel::Ultra => "Ultra",
        ReasoningLevel::Ultracode => "Ultracode",
        ReasoningLevel::Ultrathink => "Ultrathink",
    }
}

/// The TraitsPicker trigger summary: the effective reasoning level plus every
/// model option's effective choice — the explicit pick when one is saved and
/// still offered, else the option's default — joined with " · " ("High · 1M ·
/// Fast", Cursor's "Agent · Balance"). Defaults are spelled out rather than
/// hidden so the run's configuration reads without opening the popover; `None`
/// only when the model has nothing to describe (no ladder, no options).
pub fn traits_summary(
    model: Option<&Model>,
    reasoning: Option<ReasoningLevel>,
    selections: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(level) = reasoning {
        parts.push(reasoning_label(level).to_string());
    }
    if let Some(model) = model {
        for option in &model.options {
            if option.id == komet_proto::REASONING_MODEL_VARIANTS {
                continue;
            }
            let choice_id = selections
                .get(&option.id)
                .and_then(|v| v.as_str())
                .filter(|id| option.choices.iter().any(|c| c.id == *id))
                .unwrap_or(&option.default_choice);
            if let Some(choice) = option.choices.iter().find(|c| c.id == choice_id) {
                parts.push(choice.label.clone());
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// Whether any trait departs from its default — the trigger brightens only
/// then, so a customized run still stands out now that the summary always
/// names the effective choices.
pub fn traits_customized(
    model: Option<&Model>,
    reasoning: Option<ReasoningLevel>,
    ladder: &[ReasoningLevel],
    selections: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    if reasoning != default_reasoning(ladder) {
        return true;
    }
    model.is_some_and(|model| {
        model.options.iter().any(|option| {
            if option.id == komet_proto::REASONING_MODEL_VARIANTS {
                return false;
            }
            selections
                .get(&option.id)
                .and_then(|v| v.as_str())
                .is_some_and(|id| {
                    id != option.default_choice && option.choices.iter().any(|c| c.id == id)
                })
        })
    })
}

// ---------------------------------------------------------------------------
// Entity
// ---------------------------------------------------------------------------

/// Sentinel for "no keyboard-highlighted row" (`active`): matches no index,
/// and `usize::MAX as isize == -1` — `menu_step` treats it like `None`, so
/// the first Down lands on row 0.
const NO_ACTIVE_ROW: usize = usize::MAX;

/// Width of the model list popover (t3 ModelPickerContent `max-w-90` — 360px).
const MODEL_POPOVER_WIDTH: f32 = 360.0;
const TRAITS_PANE_WIDTH: f32 = 200.0;

/// Whether a model exposes reasoning levels or model-specific options.
/// Whether a mouse-down outside the picker card dismisses it. The detached
/// traits preview is anchored outside the card's hitbox, so a press there is
/// not an outside click — and dismissing on mousedown would unmount the
/// preview before its slider stops can receive the click.
fn outside_press_dismisses(traits_preview_hovered: bool) -> bool {
    !traits_preview_hovered
}

fn model_has_traits(model: &Model) -> bool {
    !model.reasoning_levels.is_empty() || !model.options.is_empty()
}

/// Which pane the harness/model picker's icon rail is showing.
/// `Harness` means
/// "the effective harness's list" — the rail has no browse-without-commit
/// state; clicking a brand icon picks that harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ModelRail {
    Favorites,
    #[default]
    Harness,
    /// Planner/Executor role configuration, entered from the rail's
    /// orchestrator icon.
    Orchestrator,
}

/// One row of the model list: the model plus the harness it belongs to —
/// search results and the favorites view mix harnesses, and every row's
/// subline names its harness.
#[derive(Debug, Clone)]
struct ModelRowData {
    harness: HarnessId,
    harness_name: SharedString,
    model: Model,
    /// Provider group label (e.g. `"Google Gemini"`, `"Anthropic"`) used for
    /// section-header rendering in `ModelRail::Harness` view.
    provider: &'static str,
}

/// Which picker popover is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Branch,
    /// The checkout-kind dropdown in the composer footer (Current
    /// checkout/worktree | New worktree).
    Checkout,
    HarnessModel,
    /// Real-time context window and token usage telemetry popover.
    ContextUsage,
    /// New-session canvas only: which project the session mints into. A pick
    /// re-keys everything project-derived (refs, harness/model catalogs) via
    /// the state observer.
    Space,
    /// New-session canvas only: the device project-less sessions run on (a
    /// project pick implies its own host and overrides this).
    Device,
}

/// How a model load is allowed to start (see [`Pickers::ensure_models`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelsLoad {
    /// Startup/provider prefetch and picker navigation: fill an absent slot
    /// from the engine's cache-first model catalog.
    Fill,
    /// Rescan / Retry: drop the slot and probe the CLI live.
    Force,
}

pub struct Pickers {
    state: Entity<AppState>,
    config: DraftConfig,
    /// Sticky last-used picks (komet `komet.composer.defaults:v1`): seeds the
    /// new-chat chips and is rewritten on every new-chat pick.
    defaults: ComposerDefaults,
    /// Where [`Self::defaults`] persists (`{data_dir}/composer-defaults.json`);
    /// `None` before bootstrap stamps the state (writes are skipped).
    data_dir: Option<PathBuf>,
    /// Selection the draft picks belong to — switching chats drops them so a
    /// pick made in one chat never leaks into another.
    draft_owner: Option<String>,
    /// Space the branch draft/cache belong to (see the state observer).
    space_owner: Option<String>,
    /// Device target the cached `harnesses`/`models` catalogs came from.
    /// Switching spaces on the same device keeps both catalogs warm.
    catalog_device: Option<String>,
    open: popover::Popup<PickerKind>,
    /// The harness/model picker's rail selection (favorites vs the effective
    /// harness's list). Re-primed on every open.
    model_rail: ModelRail,
    /// Role whose model is being chosen from the Orchestrator rail tab.
    orchestrator_target: Option<crate::settings::orchestrator::RoleSlot>,
    /// Harness whose models the picker is browsing (a rail click); the
    /// committed harness changes only when a model row is picked.
    viewed_harness: Option<HarnessId>,
    harnesses: Loadable<Vec<HarnessDescriptor>>,
    models: HashMap<HarnessId, Loadable<Vec<Model>>>,
    refs: Loadable<Vec<RepoRef>>,
    /// Space id the `refs` slot belongs to (invalidated on space change).
    refs_space: Option<String>,
    /// Filter the project-menu picker to refs already checked out as worktrees.
    worktrees_only: bool,
    /// Highlighted row in the open list (keyboard nav).
    active: usize,
    /// Model whose reasoning/options preview follows pointer hover.
    hovered_model: Option<(HarnessId, String)>,
    /// Pointer is over the detached traits preview (anchored outside the
    /// picker card) — keeps the outside-click dismiss from firing.
    traits_preview_hovered: bool,
    /// Device column selection in the space popover. `None` = the canvas's
    /// effective device; picking another lists that machine's projects without
    /// re-homing the canvas or closing the popover.
    space_device: Option<String>,
    /// Workspace that owns `space_device`; `None` follows the active workspace.
    space_env: Option<String>,
    /// Models-list scroll — keyboard nav keeps the highlighted row in view
    /// (`scroll_to_item`; the add-space palette standard).
    model_scroll: gpui::ScrollHandle,
    pub(crate) pending_workspace_switch: Option<String>,
    /// Reasoning and model options can outgrow their popover's fixed height.
    model_traits_scroll: gpui::ScrollHandle,
    /// Shared search / URL / name input, reused across popovers.
    search: Entity<ComposerInput>,
    /// One-shot mute for the next Edited event's highlight reset — armed by
    /// [`Self::toggle`]'s programmatic clear (see the subscription).
    search_reset_muted: bool,
    focus: FocusHandle,
    /// `KOMET_OPEN_PICKER` boot: keep claiming focus until it sticks, so
    /// keyboard nav drives the data-side-opened popover (headless rigs have
    /// no synthetic pointer, but synthetic keys do arrive).
    boot_focus_pending: bool,
    load_task: Option<Task<()>>,
    /// Own slot: the refs load runs concurrently with the eager
    /// harness/model loads — sharing `load_task` would abort one mid-flight.
    refs_task: Option<Task<()>>,
    /// In-flight mid-session `SwitchRef` (the ref being switched to).
    switching: Option<String>,
    switch_task: Option<Task<()>>,
    /// Last mid-session switch failure (shown in the ref popover).
    switch_error: Option<String>,
    mutate_task: Option<Task<()>>,
    /// Bumped per `setChatConfig` mutation so a stale async failure can't
    /// restore its draft snapshot over a newer pick or another chat's draft.
    mutate_generation: u64,
    _search_events: Subscription,
    _state_observe: Subscription,
    _catalog_observe: Subscription,
}

impl Pickers {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| ComposerInput::new("Search…", cx));
        let search_events = cx.subscribe(&search, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Edited => {
                // Typing in a filter resets the highlight to the top of the
                // fresh results. `set_text` emits Edited on programmatic
                // clears too, and this subscription runs AFTER `toggle`
                // returns — an unmuted reset clobbers the just-anchored
                // selected row back to 0, leaving the top row wearing a
                // second highlight next to the selection (user report;
                // `toggle` arms the mute right before its clear).
                if !std::mem::take(&mut this.search_reset_muted) {
                    match this.open_kind() {
                        Some(PickerKind::Branch) => this.active = 0,
                        Some(PickerKind::HarnessModel) => {
                            this.active = 0;
                            this.model_scroll.set_offset(gpui::Point::default());
                        }
                        // Space/Device share the keyboard-nav highlight and
                        // Enter picks `rows[nth(active)]` — a stale index
                        // after filtering left Enter dead, so reset it with
                        // the row set like the other filterable pickers.
                        Some(PickerKind::Space) | Some(PickerKind::Device) => this.active = 0,
                        _ => {}
                    }
                }
                cx.notify();
            }
            ComposerInputEvent::Submitted => this.on_search_submit(cx),
            // Pasted images/files don't apply to a search box.
            ComposerInputEvent::PastedImages(_)
            | ComposerInputEvent::PastedPaths(_)
            | ComposerInputEvent::CursorMoved
            | ComposerInputEvent::ViewportChanged
            | ComposerInputEvent::MentionNavigate(_)
            | ComposerInputEvent::MentionAccept
            | ComposerInputEvent::MentionDismiss
            | ComposerInputEvent::Cancelled
            | ComposerInputEvent::PopupNavigate(_) => {}
        });
        // Chat selection / config changes must re-render the chips (child views
        // only re-render on their own notify). A selection change also drops
        // the draft picks — they belonged to the previous chat/new-chat canvas.
        let state_observe = cx.observe(&state, |this: &mut Self, state, cx| {
            let selected = state.read(cx).selected_chat.clone();
            if selected != this.draft_owner {
                this.draft_owner = selected;
                this.config.harness = None;
                this.config.model = None;
                this.config.reasoning = None;
                this.config.model_options.clear();
                this.config.orchestrator = None;
                this.switch_error = None;
            }
            // A space switch invalidates the branch draft. Keep refs only when
            // they were already loaded for the target space.
            let space = state.read(cx).selected_space.clone();
            if space != this.space_owner {
                let refs_match = space.is_some() && this.refs_space.as_deref() == space.as_deref();
                this.space_owner = space;
                this.config.branch = None;
                this.config.checkout = CheckoutKind::default();
                if !refs_match {
                    this.refs = Loadable::Idle;
                    this.refs_space = None;
                }
                // Catalogs are per-DEVICE (fetched from the space's host):
                // only clear them when the target device actually changes so
                // switching projects/agents on the same device stays instant.
                let next_device = this.space_target(cx);
                if should_clear_catalogs(&this.catalog_device, &next_device) {
                    this.catalog_device = next_device;
                    this.harnesses = Loadable::Idle;
                    this.models.clear();
                }
            }
            cx.notify();
        });
        // A Settings → Providers toggle changed some device's enabled set:
        // force-refresh the cached catalog so the rail/chips follow without a
        // restart (stale rows stay visible while the reload runs).
        let catalog_observe = cx.observe_global::<HarnessCatalogChanged>(|this: &mut Self, cx| {
            this.ensure_harnesses(true, cx);
            cx.notify();
        });
        // Dev/testing knob: `KOMET_OPEN_PICKER=model|traits|repo|branch` boots
        // with that popover open — synthetic input can't reach the app on
        // headless compositors, so captures need a data-side path.
        let boot_open = match std::env::var("KOMET_OPEN_PICKER").ok().as_deref() {
            Some("model") => Some(PickerKind::HarnessModel),
            Some("traits") => Some(PickerKind::HarnessModel),
            Some("context") | Some("usage") => Some(PickerKind::ContextUsage),
            Some("branch") => Some(PickerKind::Branch),
            Some("checkout") => Some(PickerKind::Checkout),
            Some("project") => Some(PickerKind::Space),
            Some("device") => Some(PickerKind::Device),
            _ => None,
        };
        let mut open = popover::Popup::default();
        if let Some(kind) = boot_open {
            open.open(kind);
        }
        // Sticky last-used picks: loaded synchronously so the very first frame
        // shows the remembered harness/model/reasoning, never a placeholder.
        let data_dir = state.read(cx).data_dir.clone();
        let defaults = data_dir
            .as_deref()
            .map(ComposerDefaults::load)
            .unwrap_or_default();
        // Restore the last device/project picks (the canvas's "defaults to
        // last selected" rule). Vanished rows heal in `apply_spaces`. A
        // remembered "Don't work in a project" opt-out is deliberately NOT
        // restored: the menu row is gone, so a stale saved opt-out would
        // strand the canvas in a state the picker can no longer express.
        {
            let device = defaults.device.clone();
            let project = defaults.project.clone();
            state.update(cx, |s, _| {
                if s.selected_device.is_none() {
                    s.selected_device = device;
                }
                if s.selected_space.is_none() {
                    s.selected_space = project;
                }
            });
        }
        let draft_owner = state.read(cx).selected_chat.clone();
        let space_owner = state.read(cx).selected_space.clone();
        Self {
            state,
            space_owner,
            catalog_device: None,
            config: DraftConfig::default(),
            defaults,
            data_dir,
            draft_owner,
            open,
            model_rail: ModelRail::default(),
            orchestrator_target: None,
            viewed_harness: None,
            harnesses: Loadable::Idle,
            models: HashMap::new(),
            refs: Loadable::Idle,
            refs_space: None,
            worktrees_only: false,
            active: 0,
            hovered_model: None,
            traits_preview_hovered: false,
            space_device: None,
            space_env: None,
            model_scroll: gpui::ScrollHandle::new(),
            pending_workspace_switch: None,
            model_traits_scroll: gpui::ScrollHandle::new(),
            search,
            search_reset_muted: false,
            focus: cx.focus_handle(),
            boot_focus_pending: boot_open.is_some(),
            load_task: None,
            refs_task: None,
            switching: None,
            switch_task: None,
            switch_error: None,
            mutate_task: None,
            mutate_generation: 0,
            _search_events: search_events,
            _state_observe: state_observe,
            _catalog_observe: catalog_observe,
        }
    }

    /// Persist the sticky defaults (best-effort; picks are rare and tiny).
    fn save_defaults(&self) {
        if let Some(dir) = self.data_dir.as_deref()
            && let Err(err) = self.defaults.save(dir)
        {
            tracing::warn!(error = %err, "composer-defaults save failed");
        }
    }

    pub fn draft(&self) -> &DraftConfig {
        &self.config
    }

    /// Catalog label for a model id on `harness` — `None` when the catalog
    /// isn't loaded or doesn't list the id (callers fall back to the id).
    pub(crate) fn model_label(&self, harness: HarnessId, model_id: &str) -> Option<String> {
        self.models
            .get(&harness)?
            .ready()?
            .iter()
            .find(|model| model.id == model_id)
            .map(|model| model.label.clone())
    }

    fn engine(&self, cx: &App) -> Option<EngineHandle> {
        self.state.read(cx).engine().cloned()
    }

    /// The selected space's device when it differs from the connected
    /// engine's own — harness/model catalogs come from the device that RUNS
    /// the agents (the CLIs live there; the viewer may have neither claude
    /// nor codex installed — user report: "can't load codex models/traits
    /// anywhere" from a Mac without codex).
    fn space_target(&self, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        if !state.is_local_workspace() {
            // Every install catalog inside a paired device belongs to that device;
            // naming it is what makes the call forward instead of describing the
            // controller's own machine.
            return state.harness_target_device();
        }
        let device = state.selected_space_row()?.device_id.clone();
        (state.local_device_id.as_deref() != Some(device.as_str())).then_some(device)
    }

    /// Effective harness: picked, or the chat's config, or the first listed.
    fn effective_harness(&self, cx: &App) -> Option<HarnessId> {
        if let Some(harness) = self.config.harness {
            return Some(harness);
        }
        if let Some(config) = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            return Some(config.harness);
        }
        // New-chat canvas: the remembered last-used harness (sticky defaults),
        // when the loaded catalog still offers it (the device may have
        // disabled it in Settings → Providers since).
        if let Some(harness) = self.defaults.harness {
            let offered = match self.harnesses.ready() {
                Some(list) => offered_harnesses(list).iter().any(|d| d.id == harness),
                None => true, // catalog not loaded yet — trust the memory
            };
            if offered {
                return Some(harness);
            }
        }
        // Fall back to the first OFFERED harness: the registry lists the mock
        // harness first, and resolving chips against it would boot the
        // new-chat canvas onto "Mock" instead of Claude Code + its default
        // model (it stays available under `KOMET_HARNESS=mock`).
        self.harnesses
            .ready()
            .and_then(|list| offered_harnesses(list).first().map(|d| d.id))
    }

    /// Effective model id: the draft pick, the selected chat's config, or (on
    /// the new-chat canvas) the remembered last-used model for the harness.
    fn effective_model_id<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        if let Some(id) = self.config.model.as_deref() {
            return Some(id);
        }
        if let Some(chat) = self.state.read(cx).selected_chat_row() {
            return chat.config.as_ref().and_then(|c| c.model.as_deref());
        }
        let harness = self.effective_harness(cx)?;
        self.defaults.model_for(harness).map(|m| m.id.as_str())
    }

    /// Effective reasoning — always concrete once the model is known: the
    /// draft pick / chat config / remembered default, clamped to the selected
    /// model's ladder, falling back to the model's default level.
    /// Display-derivation note (stale case): the ladder comes from
    /// [`Self::selected_model`], which substitutes the catalog default for a
    /// vanished pick — so the reasoning [`Self::resolved`] sends is clamped
    /// to the DEFAULT model's ladder while the sent model id is `None`. The
    /// harness runs its own default with a level valid for the catalog head;
    /// never the stale id's ladder (the vanished row is gone).
    fn effective_reasoning(&self, cx: &App) -> Option<ReasoningLevel> {
        let explicit = self.config.reasoning.or_else(|| {
            match self.state.read(cx).selected_chat_row() {
                Some(chat) => chat.config.as_ref().and_then(|c| c.reasoning),
                // New chat: the remembered last-used level.
                None => self.defaults.reasoning,
            }
        });
        if self.selected_model(cx).is_none() {
            // Catalog not loaded yet: show the explicit value as-is (nothing
            // to clamp against); it resolves to a concrete level on load.
            return explicit;
        }
        if explicit == Some(ReasoningLevel::Ultrathink)
            && self
                .selected_model(cx)
                .is_some_and(|model| model.reasoning_levels.contains(&ReasoningLevel::Ultrathink))
        {
            return explicit;
        }
        clamp_reasoning(explicit, &self.trait_ladder(cx))
    }

    /// The selected model — concrete from the moment the list loads: the
    /// effective id when the list still offers it, else the harness default
    /// (first row). Never `None` with a non-empty catalog. Display-only: the
    /// SEND path goes through [`Self::send_model`], which never substitutes
    /// the default for a vanished pick (see [`sync_send_model_id`]).
    /// Stale-case divergence (documented, not a bug): the substituted default
    /// also lends its ladder/options to [`Self::trait_ladder`] and
    /// [`Self::effective_reasoning`] — the chip summary and the sent
    /// reasoning clamp derive from the DEFAULT model while the sent model id
    /// stays `None` (harness default runs). See those consumers.
    fn selected_model<'a>(&'a self, cx: &'a App) -> Option<&'a Model> {
        let harness = self.effective_harness(cx)?;
        let models = self.models.get(&harness)?.ready()?;
        match self.effective_model_id(cx) {
            Some(id) => models
                .iter()
                .find(|m| m.id == id)
                .or_else(|| default_model(models)),
            None => default_model(models),
        }
    }

    /// Send-path staleness: the effective pick is set but the live catalog no
    /// longer offers it. The chip then reads "<remembered> (unavailable)" and
    /// [`Self::resolved`] carries `None` (harness default) — never a silent
    /// substitution.
    fn model_is_stale(&self, cx: &App) -> bool {
        let (Some(id), Some(harness)) = (self.effective_model_id(cx), self.effective_harness(cx))
        else {
            return false;
        };
        self.models
            .get(&harness)
            .and_then(|slot| slot.ready())
            .is_some_and(|models| sync_model_is_stale(models, Some(id)))
    }

    /// The model id the run may carry: the effective pick when the live
    /// catalog still offers it, the catalog default when nothing was ever
    /// picked, `None` when the pick vanished (harness default) or the catalog
    /// isn't loaded yet (same harness-default passthrough as before).
    /// Thin lookup over [`resolve_send_model`] — all branching lives there.
    fn send_model(&self, cx: &App) -> Option<String> {
        let harness = self.effective_harness(cx)?;
        let models = self.models.get(&harness)?.ready();
        resolve_send_model(models.map(Vec::as_slice), self.effective_model_id(cx))
    }

    /// The explicit (non-default) option picks: the chat's persisted
    /// selections for existing chats, the draft's for the new-chat canvas.
    fn explicit_options(&self, cx: &App) -> serde_json::Map<String, serde_json::Value> {
        match self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            Some(config) => config.model_options.clone(),
            None => self.config.model_options.clone(),
        }
    }

    /// The fully-resolved config the composer threads into the Run request and
    /// `Mutate createChat`: concrete model + reasoning whenever the catalog is
    /// loaded (no "engine picks a default" passthrough).
    /// The resolved harness's steering mode, from the loaded descriptor list.
    /// `None` while the catalog is loading (callers should assume the common
    /// StepBoundary case and show nothing).
    pub fn resolved_steering_mode(&self, cx: &App) -> Option<komet_proto::SteeringMode> {
        let harness = self.effective_harness(cx)?;
        self.harnesses
            .ready()
            .and_then(|list| list.iter().find(|d| d.id == harness))
            .map(|d| d.steering_mode)
    }

    pub fn resolved(&self, cx: &App) -> ResolvedRunConfig {
        let reasoning = self.effective_reasoning(cx);
        // The catalog id rides the request verbatim — reasoning-variant
        // families (Antigravity) keep their FAMILY id here; the harness
        // adapter resolves the suffixed wire id after engine validation.
        let model = self.send_model(cx);
        ResolvedRunConfig {
            harness: self.effective_harness(cx),
            // Only send a model id the harness catalog
            // actually offers. While the catalog isn't loaded (offline /
            // slow discovery like Cline's 300+ model fetch), send None so
            // the harness runs its agent default instead of a stale id
            // remembered from another harness ("model not found"). A pick
            // the live catalog no longer offers sends None too — never a
            // silent substitution of the catalog default (see
            // `send_model`); the chip reads "(unavailable)" and the engine
            // rejects any such id it still receives with a Rescan message.
            model,
            reasoning,
            model_options: self.explicit_options(cx),
            mcp_server_ids: Vec::new(),
            orchestrator: self.effective_orchestrator(cx),
        }
    }

    // ---- open/close ----

    /// The picker that's open AND interactive — `None` while one animates out.
    fn open_kind(&self) -> Option<PickerKind> {
        self.open.as_open().copied()
    }

    /// The picker to render: open or mid-exit.
    fn mounted_kind(&self) -> Option<PickerKind> {
        self.open.get().copied()
    }

    /// Begin the exit animation (shared by every close path).
    fn animate_close(&mut self, cx: &mut Context<Self>) {
        if self.open.begin_close() {
            popover::reap_popup(cx, |pickers: &mut Self| &mut pickers.open);
        }
    }

    /// Dismiss the mounted picker. Crate-visible: the shell's « See in thread »
    /// action closes the Context popover before jumping.
    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.animate_close(cx);
        cx.notify();
    }

    /// Capture knob (`KOMET_OPEN_DIALOG=model`): open the combined
    /// harness/model menu programmatically.
    pub fn open_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_kind() != Some(PickerKind::HarnessModel) {
            self.toggle(PickerKind::HarnessModel, window, cx);
        }
    }

    pub fn open_worktree_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle(PickerKind::Branch, window, cx);
        self.worktrees_only = true;
        self.active = self.selected_ref_index(cx);
        cx.notify();
    }

    /// Open the searchable project switcher from the global titlebar.
    pub fn open_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle(PickerKind::Space, window, cx);
    }

    fn toggle(&mut self, kind: PickerKind, window: &mut Window, cx: &mut Context<Self>) {
        self.worktrees_only = false;
        // A press that found this picker open used to close it — but the
        // trigger chip must stay clickable even while its popover is
        // mounted. Clicking the active chip is now a no-op; the picker
        // stays open and the user dismisses it by clicking outside or
        // pressing Escape. A press while a DIFFERENT picker is open still
        // switches (see note_trigger_press_matching).
        let pressed_open = self.open.take_press_was_open();
        if self.open_kind() == Some(kind) && !pressed_open {
            self.animate_close(cx);
            cx.notify();
            return;
        }
        self.open.open(kind);
        if kind == PickerKind::Space {
            self.space_device = None;
            self.space_env = None;
        }
        // Clearing stale text emits Edited AFTER this function returns —
        // mute that one event so its reset can't clobber the highlight
        // anchored below (the no-op clear is also skipped for the same
        // reason).
        self.search_reset_muted = !self.search.read(cx).text().is_empty();
        self.search.update(cx, |input, cx| {
            input.set_placeholder("Search…", cx);
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
        });
        // Prime the model picker's rail BEFORE anchoring the highlight (the
        // visible rows depend on it): always the effective harness's list —
        // opening on Favorites hid the current agent's models behind starred
        // rows of OTHER harnesses (user report: "on opencode I see no models,
        // I have to click the opencode logo"). Favorites stay one click away
        // on the star tab, and starred rows still float to the top of the
        // harness list itself.
        if kind == PickerKind::HarnessModel {
            self.model_rail = ModelRail::Harness;
            self.orchestrator_target = None;
            self.viewed_harness = None;
            self.hovered_model = None;
            self.traits_preview_hovered = false;
        }
        // The keyboard-nav highlight starts ON the selected row — row 0
        // otherwise reads as a second active row (user report).
        self.active = match kind {
            PickerKind::Checkout => match self.config.checkout {
                CheckoutKind::Local => 0,
                CheckoutKind::NewWorktree => 1,
            },
            PickerKind::Branch => self.selected_ref_index(cx),
            PickerKind::HarnessModel => self.selected_model_index(cx),
            PickerKind::ContextUsage => 0,
            PickerKind::Space => self.selected_space_index(cx),
            PickerKind::Device => self.selected_device_index(cx),
        };
        if kind == PickerKind::HarnessModel {
            self.model_scroll.set_offset(gpui::Point::default());
            self.model_scroll.scroll_to_item(self.active);
        }
        // Searchable pickers focus the filter input (it sits inside the frame,
        // so the frame's key handler still sees arrows/Enter); the rest focus
        // the frame itself for pure keyboard nav.
        match kind {
            PickerKind::Branch => {
                self.switch_error = None; // stale mid-session failures don't linger
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder("Search refs…", cx);
                });
                window.focus(&handle, cx);
            }
            PickerKind::Space => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder("Search projects…", cx);
                });
                window.focus(&handle, cx);
            }
            PickerKind::Device => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder("Search devices…", cx);
                });
                window.focus(&handle, cx);
            }
            PickerKind::HarnessModel => {
                let handle = self.search.read(cx).focus_handle(cx);
                self.search.update(cx, |input, cx| {
                    input.set_placeholder("Search models…", cx);
                });
                window.focus(&handle, cx);
            }
            _ => window.focus(&self.focus, cx),
        }
        match kind {
            // Force: the checkout state moves under us (a send mints a
            // worktree+branch, terminals switch refs) — every open
            // revalidates, keeping stale rows visible until fresh ones land.
            PickerKind::Branch | PickerKind::Checkout => self.ensure_refs(true, cx),
            PickerKind::HarnessModel => {
                // Force: the enabled set may have changed in Settings →
                // Providers, so every open revalidates the agent list.
                self.ensure_harnesses(true, cx);
                // Model catalogs are prefetched with the harness list and
                // served cache-first; opening the selector must not start a
                // second live probe or replace ready rows with a loader.
                self.prefetch_models(cx);
            }
            // Projects, devices, context, and traits are already loaded state.
            PickerKind::Space | PickerKind::Device | PickerKind::ContextUsage => {}
        }
        cx.notify();
    }

    // ---- loads ----

    fn ensure_harnesses(&mut self, force: bool, cx: &mut Context<Self>) {
        // Non-forced (the render loop's eager kick) only loads from Idle: an
        // Error that could re-trigger a load would flip back to Loading
        // before the retry row ever painted (and spam the engine); Retry
        // resets to Idle. FORCED refreshes (a Settings → Providers toggle, a
        // picker open) reload through Ready/Error too — the enabled set just
        // changed under the cache, which otherwise served the boot-time
        // catalog until restart (user report). Stale-while-revalidate: loaded
        // rows stay on screen while the fresh catalog lands.
        let reload = match self.harnesses {
            Loadable::Idle => true,
            Loadable::Loading => false,
            Loadable::Ready(_) | Loadable::Error(_) => force,
        };
        if !reload {
            return;
        }
        let Some(engine) = self.engine(cx) else {
            return;
        };
        let target = self.space_target(cx);
        if should_clear_catalogs(&self.catalog_device, &target) {
            self.catalog_device = target.clone();
            // The catalog device changed: rows cached for the previous device
            // must not stay selectable (a projectless→projectless device hop
            // never reaches the space observer's invalidation).
            self.models.clear();
        }
        if !matches!(self.harnesses, Loadable::Ready(_)) {
            self.harnesses = Loadable::Loading;
        }
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            if let Some(target) = &target {
                params.insert(
                    "targetDeviceId".into(),
                    serde_json::Value::String(target.clone()),
                );
            }
            let result = engine
                .client()
                .call(methods::LIST_HARNESSES, serde_json::Value::Object(params))
                .await;
            this.update(cx, |pickers, cx| {
                pickers.harnesses = match result {
                    Ok(value) => match serde_json::from_value::<Vec<HarnessDescriptor>>(value) {
                        Ok(list) => Loadable::Ready(list),
                        Err(err) => Loadable::Error(err.to_string()),
                    },
                    Err(err) => Loadable::Error(err.to_string()),
                };
                pickers.prefetch_models(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Kick a model load for the effective harness AND every offered one, in
    /// parallel — by the time the user opens the picker (or switches rail
    /// tabs) the lists are already there, instead of a per-selection
    /// "Loading models…" round-trip. Each `ensure_models` call is guarded by
    /// its slot state, so re-running this every catalog load/render is free.
    fn prefetch_models(&mut self, cx: &mut Context<Self>) {
        let mut targets: Vec<HarnessId> = match self.harnesses.ready() {
            Some(list) => offered_harnesses(list).iter().map(|d| d.id).collect(),
            None => Vec::new(),
        };
        // The committed chat's harness may be outside the offered set (e.g.
        // disabled after the chat was created) — its models still matter.
        if let Some(effective) = self.effective_harness(cx)
            && !targets.contains(&effective)
        {
            targets.push(effective);
        }
        let prefs = &self.state.read(cx).orchestrator_prefs.config;
        for role in [&prefs.planner, &prefs.executor] {
            if !targets.contains(&role.harness) {
                targets.push(role.harness);
            }
        }
        for harness in targets {
            // Cache-first only: a startup live refresh would duplicate the
            // engine's own background boot probe and compete with window
            // init. Opening the picker (or switching rail) still forces a
            // live probe, so the list cannot stay stale once it is seen.
            self.ensure_models(harness, ModelsLoad::Fill, cx);
        }
    }

    /// Loads `harness`'s model list according to `load` (see [`ModelsLoad`]).
    /// Normal prefetch and picker navigation use the engine's cache-first
    /// catalog; only an explicit Rescan / Retry bypasses it.
    fn ensure_models(&mut self, harness: HarnessId, load: ModelsLoad, cx: &mut Context<Self>) {
        if load == ModelsLoad::Force {
            // Reset to Idle so the guard below always triggers a fresh probe —
            // Rescan / Retry.
            self.models.insert(harness, Loadable::Idle);
        } else if self.models.contains_key(&harness) {
            // Prefetch/navigation only fills an absent slot. An Error waits
            // for the explicit Retry instead of starting a render loop of RPCs.
            return;
        }
        let force = load == ModelsLoad::Force;
        // Engine check BEFORE the Loading insert: the picker renders (and
        // prefetches) while the engine is still bootstrapping — marking the
        // slot Loading here without firing the RPC would wedge it forever,
        // since every later Fill early-returns on `contains_key` (eternal
        // skeleton, user report). An absent slot simply retries next render.
        let Some(engine) = self.engine(cx) else {
            if force {
                self.models
                    .insert(harness, Loadable::Error("Engine not connected".to_owned()));
                cx.notify();
            }
            return;
        };
        if force || !matches!(self.models.get(&harness), Some(Loadable::Ready(_))) {
            self.models.insert(harness, Loadable::Loading);
        }
        let target = self.space_target(cx);
        let started = std::time::Instant::now();
        cx.spawn(async move |this, cx| {
            let mut params = serde_json::json!({ "harness": harness, "force": force });
            if let (Some(target), Some(object)) = (&target, params.as_object_mut()) {
                object.insert(
                    "targetDeviceId".into(),
                    serde_json::Value::String(target.clone()),
                );
            }
            let result = engine.client().call(methods::LIST_MODELS, params).await;
            tracing::debug!(
                harness = harness.as_str(),
                force,
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                ok = result.is_ok(),
                "picker model catalog loaded"
            );
            this.update(cx, |pickers, cx| {
                let loaded = match result {
                    Ok(value) => match serde_json::from_value::<Vec<Model>>(value) {
                        // Display hygiene for catalogs from older engines
                        // (`default` alias rows, orphan `[1m]` variants,
                        // version-less alias labels).
                        Ok(models) => Loadable::Ready(normalize_model_rows(harness, models)),
                        Err(err) => Loadable::Error(err.to_string()),
                    },
                    Err(err) => Loadable::Error(err.to_string()),
                };
                if let Loadable::Ready(models) = &loaded {
                    let fresh = pickers
                        .defaults
                        .remember_labels(models.iter().map(|m| (m.id.as_str(), m.label.as_str())));
                    if fresh {
                        pickers.save_defaults();
                    }
                }
                pickers.models.insert(harness, loaded);
                // A list that landed while its popover is open re-anchors the
                // keyboard highlight onto the selected row (it sat at 0 while
                // loading).
                if pickers.open_kind() == Some(PickerKind::HarnessModel)
                    && pickers.viewed_harness(cx) == Some(harness)
                {
                    pickers.active = pickers.selected_model_index(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// ListRefs for the selected SPACE's folder — targeted at the space's
    /// device (relay-forwarded when remote), keyed/invalidated by space id.
    /// Rows carry checkout state (`current`, `worktreePath`) so the picker can
    /// tag refs and the checkout-kind selector can offer worktree reuse.
    fn ensure_refs(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(space) = self.state.read(cx).selected_space_row().cloned() else {
            return;
        };
        self.ensure_refs_for_space(space, force, cx);
    }

    fn ensure_refs_for_space(&mut self, space: Space, force: bool, cx: &mut Context<Self>) {
        if !space.git_detected {
            return;
        }
        let fresh = self.refs_space.as_deref() == Some(space.id.as_str());
        if fresh && matches!(self.refs, Loadable::Loading) {
            return; // a load is already in flight
        }
        // Non-forced (the footer's eager kick, re-run every render) only loads
        // from Idle: an Error must WAIT for an explicit retry/reopen (force),
        // or re-render would flip Error back to Loading before the retry row
        // ever paints — an eternal skeleton plus an RPC storm (user report:
        // "the ref dropdown never loads anything").
        if !force && fresh && !matches!(self.refs, Loadable::Idle) {
            return;
        }
        let Some(engine) = self.engine(cx) else {
            return;
        };
        let target = self.state.read(cx).rpc_target_for_device(&space.device_id);
        // Stale-while-revalidate: a forced refresh of an already-loaded space
        // keeps the current rows on screen while the reload runs — a send that
        // just minted a worktree (or a terminal-side branch) appears on the
        // popover's next open without the list ever flashing to a skeleton.
        if !(force && fresh && matches!(self.refs, Loadable::Ready(_))) {
            self.refs = Loadable::Loading;
        }
        self.refs_space = Some(space.id.clone());
        self.refs_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert(
                "repoPath".into(),
                serde_json::Value::String(space.path.clone()),
            );
            if let Some(target) = target {
                params.insert("targetDeviceId".into(), serde_json::Value::String(target));
            }
            let result = engine
                .client()
                .call(methods::LIST_REFS, serde_json::Value::Object(params))
                .await;
            this.update(cx, |pickers, cx| {
                pickers.refs = match result {
                    Ok(value) => match serde_json::from_value::<Vec<RepoRef>>(value) {
                        Ok(refs) => Loadable::Ready(refs),
                        Err(err) => Loadable::Error(err.to_string()),
                    },
                    Err(err) => Loadable::Error(err.to_string()),
                };
                // Rows landed under an open, un-searched popover: re-home the
                // nav highlight to the selected row.
                if pickers.open_kind() == Some(PickerKind::Branch)
                    && pickers.search.read(cx).text().is_empty()
                {
                    pickers.active = pickers.selected_ref_index(cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn prepare_worktree_menu(&mut self, space: Space, cx: &mut Context<Self>) {
        self.worktrees_only = true;
        self.ensure_refs_for_space(space, true, cx);
    }

    pub fn retry_worktree_menu(&mut self, space: Space, cx: &mut Context<Self>) {
        self.worktrees_only = true;
        self.ensure_refs_for_space(space, true, cx);
    }

    pub fn worktree_menu_refs(&self, space_id: &str) -> Loadable<Vec<RepoRef>> {
        if self.refs_space.as_deref() != Some(space_id) {
            return Loadable::Loading;
        }
        match &self.refs {
            Loadable::Idle | Loadable::Loading => Loadable::Loading,
            Loadable::Error(message) => Loadable::Error(message.clone()),
            Loadable::Ready(refs) => Loadable::Ready(
                refs.iter()
                    .filter(|row| row.worktree_path.is_some())
                    .cloned()
                    .collect(),
            ),
        }
    }

    pub fn select_worktree_from_menu(&mut self, branch: &str, cx: &mut Context<Self>) {
        let Some(row) = self.refs.ready().and_then(|refs| {
            refs.iter()
                .find(|row| row.name == branch && row.worktree_path.is_some())
        }) else {
            return;
        };
        self.pick_ref(row.clone(), cx);
        self.worktrees_only = false;
    }

    // ---- selections ----

    fn pick_ref(&mut self, row: RepoRef, cx: &mut Context<Self>) {
        // Refs are fixed at creation: an existing session can never move
        // (wing's rule — the footer renders read-only labels there, so this
        // is a belt-and-braces guard).
        if self.state.read(cx).selected_chat_row().is_some() {
            return;
        }
        if row.worktree_path.is_some() {
            // Reuse the ref's existing worktree ("Current worktree").
            self.config.branch = Some(row.name.clone());
            self.config.checkout = CheckoutKind::Local;
        } else if self.config.checkout == CheckoutKind::NewWorktree || row.current {
            // Base pick for a new worktree, or the already-current ref.
            self.config.branch = Some(row.name.clone());
        } else {
            // Local mode + a plain non-current ref: CHECK OUT the space
            // folder (picking `main` means "put my
            // local checkout on main", it must never flip the mode).
            self.switch_draft_ref(row, cx);
            return;
        }
        self.animate_close(cx);
        cx.notify();
    }

    /// Draft-mode checkout switch: `git checkout` in the SPACE's folder
    /// (relay-forwarded for remote spaces). Success records the pick and
    /// refreshes tags; failure keeps the popover open with git's message.
    fn switch_draft_ref(&mut self, row: RepoRef, cx: &mut Context<Self>) {
        if self.switching.is_some() {
            return; // one switch at a time
        }
        let Some(space) = self.state.read(cx).selected_space_row().cloned() else {
            return;
        };
        let Some(engine) = self.engine(cx) else {
            return;
        };
        let target = self.state.read(cx).rpc_target_for_device(&space.device_id);
        self.switch_error = None;
        self.switching = Some(row.name.clone());
        let ref_name = row.name.clone();
        self.switch_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert(
                "repoPath".into(),
                serde_json::Value::String(space.path.clone()),
            );
            params.insert(
                "refName".into(),
                serde_json::Value::String(ref_name.clone()),
            );
            if let Some(target) = target {
                params.insert("targetDeviceId".into(), serde_json::Value::String(target));
            }
            let result = engine
                .client()
                .call(methods::SWITCH_REF, serde_json::Value::Object(params))
                .await;
            this.update(cx, |pickers, cx| {
                pickers.switching = None;
                match result {
                    Ok(_) => {
                        pickers.config.branch = Some(ref_name);
                        pickers.animate_close(cx);
                        pickers.ensure_refs(true, cx);
                    }
                    Err(err) => pickers.switch_error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn pick_checkout(&mut self, kind: CheckoutKind, cx: &mut Context<Self>) {
        if kind == CheckoutKind::Local
            && self.config.checkout == CheckoutKind::NewWorktree
            && self.selected_ref_worktree().is_none()
            && self.selected_ref().is_some_and(|r| !r.current)
        {
            // Back to "Current checkout" with a non-current plain ref picked:
            // drop the pick (we don't checkout the main folder) — the current
            // branch takes over.
            self.config.branch = None;
        }
        self.config.checkout = kind;
        self.animate_close(cx);
        cx.notify();
    }

    /// Set the agent/model for the next new session without changing an
    /// existing chat's persisted configuration.
    pub fn set_new_chat_model(
        &mut self,
        harness: HarnessId,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.state.read(cx).selected_chat.is_some() {
            return;
        }
        self.config.harness = Some(harness);
        self.config.model = model;
        self.config.reasoning = None;
        self.config.model_options.clear();
        self.config.orchestrator = None;
        self.defaults.orchestrator = None;
        self.ensure_models(harness, ModelsLoad::Fill, cx);
        cx.notify();
    }

    fn view_harness(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        let started = std::time::Instant::now();
        let cache_hit = matches!(self.models.get(&harness), Some(Loadable::Ready(_)));
        if self.model_rail != ModelRail::Orchestrator || self.orchestrator_target.is_none() {
            self.model_rail = ModelRail::Harness;
        }
        self.viewed_harness = Some(harness);
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        self.model_scroll.set_offset(gpui::Point::default());
        self.ensure_models(harness, ModelsLoad::Fill, cx);
        self.active = self.selected_model_index(cx);
        self.model_scroll.scroll_to_item(self.active);
        tracing::debug!(
            harness = harness.as_str(),
            cache_hit,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "agent rail switch completed"
        );
        cx.notify();
    }

    /// The harness the model list is browsing (a rail click) unless a pick
    /// committed a different one.
    fn viewed_harness(&self, cx: &App) -> Option<HarnessId> {
        self.viewed_harness.or_else(|| self.effective_harness(cx))
    }

    /// The orchestrator config in effect for the current selection: the
    /// selected chat's stored pick, else the new-chat draft, else the sticky
    /// default. `None` = plain provider run.
    fn effective_orchestrator(&self, cx: &App) -> Option<komet_proto::OrchestratorConfig> {
        let state = self.state.read(cx);
        if let Some(chat) = state.selected_chat_row() {
            return chat.config.as_ref().and_then(|c| c.orchestrator.clone());
        }
        self.config
            .orchestrator
            .clone()
            .or_else(|| self.defaults.orchestrator.clone())
    }

    /// The config the Orchestrator pane edits: an orchestrated chat's own
    /// roles, else the device-local prefs (which also seed new chats).
    fn orchestrator_config(&self, cx: &App) -> komet_proto::OrchestratorConfig {
        let state = self.state.read(cx);
        state
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
            .and_then(|c| c.orchestrator.clone())
            .unwrap_or_else(|| state.orchestrator_prefs.config.clone())
    }

    fn orchestrator_role(
        &self,
        slot: &crate::settings::orchestrator::RoleSlot,
        cx: &App,
    ) -> OrchestratorRoleConfig {
        let config = self.orchestrator_config(cx);
        match slot {
            crate::settings::orchestrator::RoleSlot::Planner => config.planner,
            crate::settings::orchestrator::RoleSlot::Executor => config.executor,
        }
    }

    /// Enter the role's model-choice mode: the search row grows the role
    /// badge and the list shows that role's harness models.
    fn enter_orchestrator_role(
        &mut self,
        slot: crate::settings::orchestrator::RoleSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let role = self.orchestrator_role(&slot, cx);
        self.orchestrator_target = Some(slot);
        self.model_rail = ModelRail::Orchestrator;
        self.viewed_harness = Some(role.harness);
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        self.search_reset_muted = !self.search.read(cx).text().is_empty();
        self.search.update(cx, |input, cx| {
            input.set_placeholder("Search models…", cx);
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
        });
        self.ensure_models(role.harness, ModelsLoad::Fill, cx);
        self.active = self.selected_model_index(cx);
        self.model_scroll.set_offset(gpui::Point::default());
        self.model_scroll.scroll_to_item(self.active);
        let handle = self.search.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Rail click on the Orchestrator icon. Like a provider/model pick, a
    /// remembered complete setup selects directly — one click turns the
    /// orchestrator on for the current chat (or the new-chat draft). The
    /// role pane only opens to finish a partial config or to edit a chat
    /// that already runs orchestrated.
    fn click_orchestrator_rail(&mut self, cx: &mut Context<Self>) {
        if self.effective_orchestrator(cx).is_none() {
            let mut config = self.orchestrator_config(cx);
            let ready = !config.planner.model.is_empty() && !config.executor.model.is_empty();
            if ready {
                config.mode = if config.planner.harness == config.executor.harness {
                    OrchestratorMode::SameProvider
                } else {
                    OrchestratorMode::CrossProvider
                };
                self.activate_orchestrator(config, cx);
                self.animate_close(cx);
                return;
            }
        }
        self.model_rail = ModelRail::Orchestrator;
        self.orchestrator_target = None;
        self.viewed_harness = None;
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        self.search_reset_muted = !self.search.read(cx).text().is_empty();
        self.search.update(cx, |input, cx| {
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
        });
        let config = self.orchestrator_config(cx);
        self.ensure_models(config.planner.harness, ModelsLoad::Fill, cx);
        self.ensure_models(config.executor.harness, ModelsLoad::Fill, cx);
        self.active = 0;
        cx.notify();
    }

    fn back_to_orchestrator_pane(&mut self, cx: &mut Context<Self>) {
        self.orchestrator_target = None;
        self.viewed_harness = None;
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        self.search_reset_muted = !self.search.read(cx).text().is_empty();
        self.search.update(cx, |input, cx| {
            if !input.text().is_empty() {
                input.set_text("", cx);
            }
        });
        self.active = 0;
        cx.notify();
    }

    /// Record one role's pick. Orchestrator selection is per-chat, like a
    /// provider/model pick: a chat already running orchestrated rewrites its
    /// own roles; otherwise the device prefs are updated (they seed new
    /// chats) and the orchestrator activates on the current selection once
    /// both roles name a model.
    fn commit_orchestrator_role(
        &mut self,
        slot: crate::settings::orchestrator::RoleSlot,
        harness: HarnessId,
        model: &Model,
        cx: &mut Context<Self>,
    ) {
        let role = OrchestratorRoleConfig {
            harness,
            model: model.id.clone(),
            account_id: None,
            reasoning: default_reasoning(&model.reasoning_levels),
        };
        let mut config = self.orchestrator_config(cx);
        match slot {
            crate::settings::orchestrator::RoleSlot::Planner => config.planner = role,
            crate::settings::orchestrator::RoleSlot::Executor => config.executor = role,
        }
        // Mode derives from the FINAL harness pair — computing it before the
        // assignment above would keep a stale SameProvider when a role pick
        // just moved one side to another provider (engine refuses that).
        config.mode = if config.planner.harness == config.executor.harness {
            OrchestratorMode::SameProvider
        } else {
            OrchestratorMode::CrossProvider
        };
        let ready = !config.planner.model.is_empty() && !config.executor.model.is_empty();

        let chat_orchestrated = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|chat| chat.config.as_ref())
            .is_some_and(|config| config.orchestrator.is_some());
        if chat_orchestrated {
            self.apply_orchestrator_pick(config, cx);
        } else {
            self.state.update(cx, |state, cx| {
                state.orchestrator_prefs.config = config.clone();
                cx.notify();
            });
            if ready {
                self.activate_orchestrator(config, cx);
            }
        }
        self.back_to_orchestrator_pane(cx);
    }

    /// Turn the orchestrator on for the current selection once both roles
    /// name a model: an existing chat rewrites its own config, the new-chat
    /// canvas mirrors the executor into the draft fields and remembers the
    /// pick as the sticky default.
    fn activate_orchestrator(&mut self, config: OrchestratorConfig, cx: &mut Context<Self>) {
        if self.state.read(cx).selected_chat.is_some() {
            self.apply_orchestrator_pick(config, cx);
        } else {
            // Mirror the executor into the concrete draft fields, the same
            // shape `apply_orchestrator_pick` writes on a chat.
            self.config.harness = Some(config.executor.harness);
            self.config.model = Some(config.executor.model.clone());
            self.config.reasoning = config.executor.reasoning;
            self.config.orchestrator = Some(config.clone());
            self.defaults.orchestrator = Some(config);
            self.save_defaults();
        }
    }

    /// Activate (or re-role) the orchestrator on the selected chat: the
    /// concrete harness/model/reasoning mirror the executor role, and the
    /// roles live in `ChatConfig.orchestrator`.
    fn apply_orchestrator_pick(
        &mut self,
        orchestrator: OrchestratorConfig,
        cx: &mut Context<Self>,
    ) {
        // Seed the draft harness from the executor when nothing else names
        // one (fresh chat row, catalog still loading): `update_chat_config`
        // builds its ChatConfig from `resolved()`, which returns early on a
        // missing harness — the pick would silently do nothing.
        if self.effective_harness(cx).is_none() {
            self.config.harness = Some(orchestrator.executor.harness);
        }
        let prev_draft = self.config.clone();
        self.update_chat_config(
            cx,
            |config| {
                config.orchestrator = Some(orchestrator.clone());
                config.harness = orchestrator.executor.harness;
                config.model = (!orchestrator.executor.model.is_empty())
                    .then(|| orchestrator.executor.model.clone());
                config.reasoning = orchestrator.executor.reasoning;
            },
            false,
            prev_draft,
        );
    }

    fn pick_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        self.viewed_harness = None;
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        self.animate_close(cx);
        self.commit_model_pick(model_id, cx);
    }

    fn ensure_trait_target(&mut self, harness: HarnessId, model_id: &str, cx: &mut Context<Self>) {
        let current = self.effective_harness(cx) == Some(harness)
            && self
                .selected_model(cx)
                .is_some_and(|model| model.id == model_id);
        if current {
            return;
        }
        // Rollback snapshot for the config write below — taken before any
        // draft mutation so a failed mutate restores the prior selection.
        let prev_draft = self.config.clone();
        let switched_harness = self.effective_harness(cx) != Some(harness);
        self.viewed_harness = None;
        if switched_harness {
            self.config.harness = Some(harness);
            self.config.reasoning = None;
            self.config.model_options.clear();
            self.defaults.harness = Some(harness);
            self.ensure_models(harness, ModelsLoad::Fill, cx);
        }
        let existing_chat = self.state.read(cx).selected_chat.is_some();
        if existing_chat {
            let model = model_id.to_string();
            // Keep the retained draft on the trait target: `effective_model_id`
            // prefers the draft, so leaving the old pick would keep sending a
            // model the saved config no longer names.
            self.config.model = Some(model.clone());
            self.update_chat_config(
                cx,
                |config| {
                    config.orchestrator = None;
                    if switched_harness {
                        config.harness = harness;
                        config.reasoning = None;
                        config.model_options.clear();
                    }
                    config.model = Some(model);
                },
                false,
                prev_draft,
            );
            if switched_harness {
                self.save_defaults();
            }
            cx.notify();
        } else {
            self.commit_model_pick(model_id.to_string(), cx);
        }
    }

    /// [`Self::pick_model`] without dismissing the popover; kept for callers
    /// that commit a model while configuring its traits.
    fn commit_model_pick(&mut self, model_id: String, cx: &mut Context<Self>) {
        self.viewed_harness = None;
        let prev_draft = self.config.clone();
        self.config.model = Some(model_id.clone());
        let existing_chat = self.state.read(cx).selected_chat.is_some();
        if existing_chat {
            // Existing chat: persist to the chat row (Mutate setChatConfig) —
            // survives restarts and syncs; next runs in this chat use it. A
            // real change also gets the permanent "Model switched" divider:
            // the engine writes a `System` switch marker into the chat doc
            // (zcode's line, visible from the switch — not a fading toast).
            self.update_chat_config(
                cx,
                |config| {
                    config.orchestrator = None;
                    config.model = Some(model_id.clone());
                },
                false,
                prev_draft,
            );
        } else {
            // New chat: draft pick + sticky last-used memory for this harness.
            self.config.orchestrator = None;
            self.defaults.orchestrator = None;
            if let Some(harness) = self.effective_harness(cx) {
                let label = self
                    .models
                    .get(&harness)
                    .and_then(|l| l.ready())
                    .and_then(|models| models.iter().find(|m| m.id == model_id))
                    .map(|m| m.label.clone())
                    .unwrap_or_else(|| model_id.clone());
                self.defaults.remember_model(harness, model_id, label);
                self.save_defaults();
            }
        }
        cx.notify();
    }

    /// Select a model from a Komet command without opening the popover.  The
    /// lookup is deliberately limited to the live catalog; an arbitrary model
    /// id must never be injected into a run.
    pub fn select_model_query(&mut self, query: &str, cx: &mut Context<Self>) -> bool {
        let query = query.trim();
        let Some(harness) = self.effective_harness(cx) else {
            return false;
        };
        let Some(models) = self.models.get(&harness).and_then(|models| models.ready()) else {
            return false;
        };
        let Some(model) = models.iter().find(|model| {
            model.id.eq_ignore_ascii_case(query) || model.label.eq_ignore_ascii_case(query)
        }) else {
            return false;
        };
        self.pick_model(model.id.clone(), cx);
        true
    }

    /// `/worktree` chooses the isolated checkout mode on the new-chat canvas.
    /// The branch picker remains the source of the base ref when one is
    /// available, so this command never invents a branch name.
    pub fn select_new_worktree(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).selected_chat.is_none() {
            self.config.checkout = CheckoutKind::NewWorktree;
            cx.notify();
        }
    }

    fn pick_reasoning(&mut self, level: ReasoningLevel, cx: &mut Context<Self>) {
        // Always a concrete selection (no toggle-back-to-default).
        if self.state.read(cx).selected_chat.is_some() {
            self.update_chat_config(
                cx,
                move |config| {
                    config.reasoning = Some(level);
                    // On an orchestrated chat the top-level reasoning mirrors
                    // the executor role — keep them from drifting apart.
                    if let Some(orchestrator) = &mut config.orchestrator {
                        orchestrator.executor.reasoning = Some(level);
                    }
                },
                true,
                self.config.clone(),
            );
        } else {
            self.config.reasoning = Some(level);
            self.defaults.reasoning = Some(level);
            if let Some(orchestrator) = &mut self.config.orchestrator {
                orchestrator.executor.reasoning = Some(level);
            }
            if let Some(orchestrator) = &mut self.defaults.orchestrator {
                orchestrator.executor.reasoning = Some(level);
            }
            self.save_defaults();
        }
        cx.notify();
    }

    fn pick_option(
        &mut self,
        option_id: String,
        choice_id: String,
        default: bool,
        cx: &mut Context<Self>,
    ) {
        if self.state.read(cx).selected_chat.is_some() {
            self.update_chat_config(
                cx,
                move |config| {
                    if default {
                        config.model_options.remove(&option_id);
                    } else {
                        config
                            .model_options
                            .insert(option_id, serde_json::Value::String(choice_id));
                    }
                },
                true,
                self.config.clone(),
            );
        } else if default {
            self.config.model_options.remove(&option_id);
        } else {
            self.config
                .model_options
                .insert(option_id, serde_json::Value::String(choice_id));
        }
        cx.notify();
    }

    /// Save `level` as the selected chat's sandbox level. Uses the same save
    /// path as the model pickers, so the chat reopens at this level on every
    /// device.
    pub fn set_chat_sandbox(&mut self, level: SandboxLevel, cx: &mut Context<Self>) {
        self.update_chat_config(
            cx,
            |config| config.sandbox = level,
            true,
            self.config.clone(),
        );
    }

    /// Apply `change` to the selected chat's effective config and persist it:
    /// optimistic row stamp (chips update on click) + `Mutate setChatConfig`
    /// (LWW workspace write — restarts and other devices see it). The written
    /// row always carries the CONCRETE resolved model/reasoning, with the
    /// reasoning re-clamped to the (possibly just-changed) model's ladder.
    /// `preserve_model` keeps the row's stored model on changes that don't
    /// pick one (reasoning/options/sandbox): the resolved concrete id would
    /// otherwise rewrite `None` → `Some(default)` and fire a phantom
    /// "Model switched" marker engine-side.
    /// `prev_draft` is the draft snapshot to restore if the mutate fails —
    /// callers that change `self.config` BEFORE calling must pass the
    /// pre-change clone, or the rollback would reinstate the failed pick.
    fn update_chat_config(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ChatConfig),
        preserve_model: bool,
        prev_draft: DraftConfig,
    ) {
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        self.mutate_generation += 1;
        let generation = self.mutate_generation;
        self.switch_error = None;
        let resolved = self.resolved(cx);
        // A chat without a saved configuration records its current level.
        let current_access = self.state.read(cx).access_mode;
        let Some(mut config) = resolved.chat_config(current_access) else {
            return; // harness unknown (catalog + chat row both missing) — nothing safe to write
        };
        // Preserve fields the pickers don't own.
        let mut stored_model = None;
        if let Some(existing) = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.config.as_ref())
        {
            config.sandbox = existing.sandbox;
            config.mcp_server_ids = existing.mcp_server_ids.clone();
            stored_model = Some(existing.model.clone());
        }
        change(&mut config);
        if preserve_model && let Some(model) = stored_model {
            config.model = model;
        }
        // Reasoning must stay concrete for whatever model the row now names.
        // A catalog model's ladder is authoritative even when empty (Haiku,
        // Antigravity Claude — those models reject `--effort`). The harness
        // ladder is only used for a stale id the catalog no longer lists.
        if let Some(models) = self.models.get(&config.harness).and_then(|l| l.ready()) {
            let found = config
                .model
                .as_deref()
                .and_then(|id| models.iter().find(|m| m.id == id));
            let ladder = match found {
                Some(model) => model.reasoning_levels.clone(),
                None => self
                    .harnesses
                    .ready()
                    .and_then(|list| list.iter().find(|d| d.id == config.harness))
                    .map(|d| d.reasoning_levels.clone())
                    .unwrap_or_default(),
            };
            config.reasoning = clamp_reasoning(config.reasoning, &ladder);
        }
        self.state.update(cx, |state, cx| {
            state.apply_chat_config(&chat_id, config.clone());
            cx.notify();
        });
        let Some(engine) = self.engine(cx) else {
            return;
        };
        let owner_chat = chat_id.clone();
        self.mutate_task = Some(cx.spawn(async move |this, cx| {
            let params = serde_json::json!({
                "op": "setChatConfig",
                "chatId": chat_id,
                "config": config,
            });
            if let Err(err) = engine.client().call(methods::MUTATE, params).await {
                tracing::warn!(error = %err, "setChatConfig mutate failed");
                this.update(cx, |pickers, cx| {
                    // Restore only while this mutation still owns the draft:
                    // a chat switch or a newer pick retires the snapshot, and
                    // writing it back would leak the old chat's harness/model
                    // into the current selection.
                    if pickers.mutate_generation == generation
                        && pickers.draft_owner.as_deref() == Some(owner_chat.as_str())
                    {
                        pickers.config = prev_draft;
                        pickers.switch_error = Some(format!("Failed to switch agent/model: {err}"));
                        pickers.state.update(cx, |state, cx| {
                            state.discard_pending_chat_config();
                            cx.notify();
                        });
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    // ---- keyboard ----

    /// The committed model's reasoning ladder (clamping source for
    /// [`Self::effective_reasoning`] and the send path). A catalog model's
    /// levels are
    /// authoritative even when empty — falling back to the harness ladder is
    /// what sent `--effort` to Haiku / Antigravity Claude.
    /// Display-derivation note (stale case): sourced from
    /// [`Self::selected_model`], so a vanished pick yields the catalog
    /// DEFAULT's ladder here (and in [`Self::effective_reasoning`]) while
    /// the sent model id is `None` — see [`Self::selected_model`].
    fn trait_ladder(&self, cx: &App) -> Vec<ReasoningLevel> {
        self.selected_model(cx)
            .map(|m| reasoning_slider_levels(&m.reasoning_levels))
            .unwrap_or_default()
    }

    /// The harness descriptors the picker rail offers, with the committed
    /// harness force-included even when it's outside the offered set (a
    /// dev session's mock harness, or one disabled after the chat existed).
    fn rail_descriptors(&self, cx: &App) -> Vec<HarnessDescriptor> {
        let Some(list) = self.harnesses.ready() else {
            return Vec::new();
        };
        let mut descriptors = offered_harnesses(list);
        if let Some(effective) = self.effective_harness(cx)
            && !descriptors.iter().any(|d| d.id == effective)
            && let Some(descriptor) = list.iter().find(|d| d.id == effective)
        {
            descriptors.insert(0, descriptor.clone());
        }
        descriptors
    }

    /// The model rows the picker currently shows, flat and in render order —
    /// keyboard nav, ⌘N jumps, Enter and the render walk THE SAME list.
    ///
    /// A live search is scoped to the effective harness (user report: picking
    /// opencode then searching surfaced Cline's 300+ catalog); with no harness
    /// resolved it spans every ready one. Otherwise the rail selection decides
    /// — favorites across harnesses, or the effective harness's list with its
    /// starred rows floated to the top.
    fn visible_model_rows(&self, cx: &App) -> Vec<ModelRowData> {
        if self.model_rail == ModelRail::Orchestrator && self.orchestrator_target.is_none() {
            return Vec::new();
        }
        let effective = self.viewed_harness(cx);
        let mut descriptors = self.rail_descriptors(cx);
        let row = |descriptor: &HarnessDescriptor, model: &Model| ModelRowData {
            harness: descriptor.id,
            harness_name: SharedString::from(descriptor.name.clone()),
            provider: model_provider(descriptor.id, &model.id),
            model: model.clone(),
        };
        let query = self.search.read(cx).text().trim().to_string();
        if !query.is_empty() {
            // Scope the query to the harness the picker is actually on —
            // searching opencode's models must not surface Cline rows.
            if let Some(effective) = effective {
                descriptors.retain(|d| d.id == effective);
            }
            // Rank: label prefix < label substring < harness-name hit;
            // stars, then input order, break ties (t3 modelPickerSearch's
            // field ladder + favorite boost, collapsed to our ranks).
            let mut ranked: Vec<(usize, usize, usize, ModelRowData)> = Vec::new();
            let mut input_ix = 0usize;
            for descriptor in &descriptors {
                let Some(models) = self.models.get(&descriptor.id).and_then(|l| l.ready()) else {
                    continue;
                };
                for model in models {
                    let by_label = popover::match_rank(&query, &model.label);
                    let by_harness = popover::match_rank(
                        &query,
                        &format!("{} {}", descriptor.name, model.label),
                    )
                    .map(|rank| rank + 2);
                    if let Some(rank) = by_label.into_iter().chain(by_harness).min() {
                        let starred = !self.defaults.is_favorite(descriptor.id, &model.id);
                        ranked.push((rank, starred as usize, input_ix, row(descriptor, model)));
                    }
                    input_ix += 1;
                }
            }
            ranked.sort_by_key(|(rank, unstarred, ix, _)| (*rank, *unstarred, *ix));
            return ranked.into_iter().map(|(_, _, _, row)| row).collect();
        }
        match self.model_rail {
            ModelRail::Favorites => {
                let mut rows = Vec::new();
                for descriptor in &descriptors {
                    let Some(models) = self.models.get(&descriptor.id).and_then(|l| l.ready())
                    else {
                        continue;
                    };
                    for model in models {
                        if self.defaults.is_favorite(descriptor.id, &model.id) {
                            rows.push(row(descriptor, model));
                        }
                    }
                }
                rows
            }
            ModelRail::Harness | ModelRail::Orchestrator => {
                let Some(descriptor) = descriptors.iter().find(|d| Some(d.id) == effective) else {
                    return Vec::new();
                };
                let Some(models) = self.models.get(&descriptor.id).and_then(|l| l.ready()) else {
                    return Vec::new();
                };
                let (starred, rest): (Vec<&Model>, Vec<&Model>) = models
                    .iter()
                    .partition(|m| self.defaults.is_favorite(descriptor.id, &m.id));
                // Starred rows float to the top (no provider grouping for
                // favorites); the rest is sorted by (provider, label) so the
                // section headers in the render step are contiguous.
                let mut rest_rows: Vec<ModelRowData> =
                    rest.into_iter().map(|m| row(descriptor, m)).collect();
                rest_rows.sort_by(|a, b| {
                    a.provider
                        .cmp(b.provider)
                        .then_with(|| a.model.label.cmp(&b.model.label))
                });
                starred
                    .into_iter()
                    .map(|model| {
                        // Favorites float above the grouped block and are not
                        // provider-sorted — no heading of their own (empty
                        // provider) so the first grouped row still gets one.
                        let mut r = row(descriptor, model);
                        r.provider = "";
                        r
                    })
                    .chain(rest_rows)
                    .collect()
            }
        }
    }

    /// The row the keyboard-nav highlight starts on: the resolved selected
    /// model's index in the VISIBLE rows (the favorites/search views may not
    /// contain it — then 0), 0 while the list is loading.
    fn selected_model_index(&self, cx: &App) -> usize {
        let (selected, harness) = if let Some(slot) = &self.orchestrator_target {
            let role = self.orchestrator_role(slot, cx);
            (Some(role.model), Some(role.harness))
        } else {
            (
                self.selected_model(cx).map(|m| m.id.clone()),
                self.effective_harness(cx),
            )
        };
        self.visible_model_rows(cx)
            .iter()
            .position(|row| {
                Some(row.harness) == harness && selected.as_deref() == Some(row.model.id.as_str())
            })
            .unwrap_or(0)
    }

    /// The picker's visible row count (keyboard nav bounds).
    fn model_rows_len(&self, cx: &App) -> usize {
        self.visible_model_rows(cx).len()
    }

    /// Enter on the harness/model popover: pick the highlighted model.
    fn activate_model_row(&mut self, cx: &mut Context<Self>) {
        self.activate_model_index(self.active, cx);
    }

    /// Pick the visible row at `ix` — a foreign-harness row (favorites /
    /// search) commits harness and model atomically in one `setChatConfig`
    /// write so the UI never flashes or sends an intermediate old model.
    fn activate_model_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.visible_model_rows(cx).into_iter().nth(ix) else {
            return;
        };
        if let Some(slot) = self.orchestrator_target.clone() {
            self.commit_orchestrator_role(slot, row.harness, &row.model, cx);
            return;
        }
        let started = std::time::Instant::now();
        let cache_hit = matches!(self.models.get(&row.harness), Some(Loadable::Ready(_)));
        let switched_harness = self.effective_harness(cx) != Some(row.harness);
        self.viewed_harness = None;
        self.hovered_model = None;
        self.traits_preview_hovered = false;
        // Rollback snapshot BEFORE the draft mutations below — the mutate
        // failure path restores this, not the just-picked selection.
        let prev_draft = self.config.clone();
        self.config.harness = Some(row.harness);
        self.config.model = Some(row.model.id.clone());
        self.config.orchestrator = None;
        self.defaults.orchestrator = None;
        if switched_harness {
            self.config.reasoning = None;
            self.config.model_options.clear();
            self.defaults.harness = Some(row.harness);
            self.ensure_models(row.harness, ModelsLoad::Fill, cx);
        }
        self.animate_close(cx);
        let existing_chat = self.state.read(cx).selected_chat.is_some();
        if existing_chat {
            let harness = row.harness;
            let model_id = row.model.id.clone();
            self.update_chat_config(
                cx,
                |config| {
                    config.orchestrator = None;
                    if switched_harness {
                        config.harness = harness;
                        config.reasoning = None;
                        config.model_options.clear();
                    }
                    config.model = Some(model_id);
                },
                false,
                prev_draft,
            );
            if switched_harness {
                self.save_defaults();
            }
        } else {
            self.defaults.remember_model(
                row.harness,
                row.model.id.clone(),
                row.model.label.clone(),
            );
            self.save_defaults();
        }
        tracing::debug!(
            harness = row.harness.as_str(),
            model = %row.model.id,
            switched_harness,
            existing_chat,
            cache_hit,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "atomic agent/model switch completed"
        );
        cx.notify();
    }

    /// Star/unstar a model and persist it with the sticky defaults.
    fn toggle_model_favorite(&mut self, harness: HarnessId, model: &str, cx: &mut Context<Self>) {
        self.defaults.toggle_favorite(harness, model);
        self.save_defaults();
        // Starring REORDERS the list (stars float to the top / leave the
        // favorites view) — re-home the keyboard highlight onto the SELECTED
        // row so exactly one row reads highlighted afterwards. Following the
        // starred row instead left its cursor wash next to the selected
        // row's ring: "two highlighted rows" (user report, twice).
        self.active = self.selected_model_index(cx);
        cx.notify();
    }

    fn filtered_ref_rows(&self, cx: &App) -> Vec<RepoRef> {
        let Some(refs) = self.refs.ready() else {
            return Vec::new();
        };
        let refs: Vec<&RepoRef> = refs
            .iter()
            .filter(|row| !self.worktrees_only || row.worktree_path.is_some())
            .collect();
        let names: Vec<String> = refs.iter().map(|r| r.name.clone()).collect();
        let query = self.search.read(cx).text().to_string();
        popover::filter_indices(&query, &names)
            .into_iter()
            .map(|ix| refs[ix].to_owned())
            .collect()
    }

    // ---- checkout resolution ----

    /// Index of the highlighted-by-default row in the (filtered) ref list:
    /// the session's branch on an existing chat, the draft pick on a new one,
    /// else the current branch. Capped to the displayed window.
    fn selected_ref_index(&self, cx: &App) -> usize {
        let rows = self.filtered_ref_rows(cx);
        let selected = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.branch.clone())
            .or_else(|| self.config.branch.clone());
        let index = match selected {
            Some(name) => rows.iter().position(|r| r.name == name).unwrap_or(0),
            None => rows.iter().position(|r| r.current).unwrap_or(0),
        };
        index.min(MAX_REF_ROWS.saturating_sub(1))
    }

    /// The picked ref's row, else the repo's current branch's row.
    fn selected_ref(&self) -> Option<&RepoRef> {
        let refs = self.refs.ready()?;
        match self.config.branch.as_deref() {
            Some(name) => refs.iter().find(|r| r.name == name),
            None => refs.iter().find(|r| r.current),
        }
    }

    /// The picked (or current) ref's name.
    fn effective_ref_name(&self) -> Option<String> {
        self.config
            .branch
            .clone()
            .or_else(|| self.selected_ref().map(|r| r.name.clone()))
    }

    /// The existing worktree the picked ref is materialized in, if any.
    fn selected_ref_worktree(&self) -> Option<String> {
        self.selected_ref().and_then(|r| r.worktree_path.clone())
    }

    /// The resolved on-send checkout action for a new session.
    pub fn checkout_plan(&self) -> CheckoutPlan {
        match self.config.checkout {
            CheckoutKind::NewWorktree => CheckoutPlan::NewWorktree {
                base: self.effective_ref_name(),
            },
            CheckoutKind::Local => match self.selected_ref_worktree() {
                Some(path) => CheckoutPlan::ReuseWorktree {
                    path,
                    branch: self.effective_ref_name().unwrap_or_default(),
                },
                None => CheckoutPlan::CurrentCheckout {
                    branch: self.effective_ref_name(),
                },
            },
        }
    }

    /// Label of the checkout-kind trigger.
    fn checkout_label(&self) -> &'static str {
        match self.config.checkout {
            CheckoutKind::NewWorktree => "New worktree",
            CheckoutKind::Local => {
                if self.selected_ref_worktree().is_some() {
                    "Current worktree"
                } else {
                    "Current checkout"
                }
            }
        }
    }

    /// Label of the ref trigger: `From <ref>` only when a NEW worktree will be
    /// created off it; the bare name otherwise.
    fn ref_label(&self) -> SharedString {
        match (self.config.checkout, self.effective_ref_name()) {
            (_, None) => SharedString::from("Select ref"),
            (CheckoutKind::NewWorktree, Some(name)) => SharedString::from(format!("From {name}")),
            (CheckoutKind::Local, Some(name)) => SharedString::from(name),
        }
    }

    // ---- the space picker (new-session canvas) ----

    /// The picker's project rows: scoped to the device picked in the panel's
    /// right column, or the canvas's device when nothing was picked. The local
    /// workspace rows and paired-workspace caches keep this a local filter.
    fn scoped_space_rows(&self, cx: &App) -> Vec<Space> {
        let state = self.state.read(cx);
        let workspace_id = self
            .space_env
            .clone()
            .unwrap_or_else(|| state.active_workspace.clone());
        let device = self.space_device.clone().or_else(|| {
            (workspace_id == state.active_workspace)
                .then(|| state.effective_device_id())
                .flatten()
        });
        state
            .project_picker_spaces(&workspace_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|space| device.as_deref().is_none_or(|id| space.device_id == id))
            .collect()
    }

    /// [`Self::scoped_space_rows`] matching the search query, ranked
    /// (`popover::filter_indices`).
    fn filtered_space_rows(&self, cx: &App) -> Vec<Space> {
        let query = self.search.read(cx).text().to_string();
        let spaces = self.scoped_space_rows(cx);
        let names: Vec<String> = spaces
            .iter()
            .map(|s| s.display_name().to_string())
            .collect();
        popover::filter_indices(&query, &names)
            .into_iter()
            .map(|ix| spaces[ix].clone())
            .collect()
    }

    /// Row index of the current selection in the picker: Chat is row 0 and
    /// projects follow it. [`NO_ACTIVE_ROW`] means there is no current choice.
    fn selected_space_index(&self, cx: &App) -> usize {
        let (no_project, selected) = {
            let state = self.state.read(cx);
            (
                state.no_project,
                state.selected_space_row().map(|space| space.id.clone()),
            )
        };
        if no_project {
            return 0;
        }
        selected
            .as_deref()
            .and_then(|id| self.scoped_space_rows(cx).iter().position(|s| s.id == id))
            .map(|index| index + 1)
            .unwrap_or(NO_ACTIVE_ROW)
    }

    /// Re-home the canvas onto another project. The state observer does the
    /// heavy lifting: branch draft, ref cache, and the per-device
    /// harness/model catalogs all invalidate on the project change.
    fn pick_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        let source_workspace = self
            .space_env
            .clone()
            .unwrap_or_else(|| self.state.read(cx).active_workspace.clone());
        if source_workspace != self.state.read(cx).active_workspace {
            self.active = self
                .filtered_space_rows(cx)
                .iter()
                .position(|space| space.id == space_id)
                .map(|index| index + 1)
                .unwrap_or(NO_ACTIVE_ROW);
            cx.notify();
            return;
        }
        self.state
            .update(cx, |s, cx| s.select_space(Some(space_id), cx));
        self.remember_target(cx);
        self.close(cx);
    }

    fn pick_thread(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.select_space(None, cx);
        });
        self.remember_target(cx);
        self.close(cx);
    }

    fn pick_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.state
            .update(cx, |s, cx| s.select_device(device_id, cx));
        self.remember_target(cx);
        self.close(cx);
    }

    /// Retarget the space popover's list to a machine without closing it or
    /// touching the canvas. The workspace and device ids are retained so the
    /// footer action can route an import from the selected source.
    fn pick_project_source_device(
        &mut self,
        workspace_id: String,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        self.space_env = Some(workspace_id);
        self.space_device = Some(device_id);
        self.active = self.selected_space_index(cx);
        cx.notify();
    }

    /// The popover's bottom row (and Ctrl O): add on the workspace's own
    /// machine, import from any other machine's project.
    fn space_primary_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (device, source_env, destination_device, active_env) = {
            let state = self.state.read(cx);
            let device = self
                .space_device
                .clone()
                .or_else(|| state.effective_device_id());
            let source_env = self
                .space_env
                .clone()
                .unwrap_or_else(|| state.active_workspace.clone());
            let destination_device = state.workspace_device_for(&state.active_workspace);
            (
                device,
                source_env,
                destination_device,
                state.active_workspace.clone(),
            )
        };
        self.close(cx);
        if source_env == active_env && device == destination_device {
            window.dispatch_action(Box::new(crate::shell::PickProjectFolder), cx);
            return;
        }
        let seed = self
            .filtered_space_rows(cx)
            .get(self.active)
            .map(|space| space.path.clone())
            .unwrap_or_default();
        let device = match device {
            Some(device) => device,
            None => return,
        };
        self.state.update(cx, |state, _| {
            state.pending_import = Some((source_env, seed, device));
        });
        window.dispatch_action(Box::new(crate::shell::ImportProject), cx);
    }

    /// Persist the device/project picks — the "last selected" defaults the
    /// next boot's canvas restores.
    fn remember_target(&mut self, cx: &App) {
        {
            let state = self.state.read(cx);
            self.defaults.device = state
                .selected_device
                .clone()
                .or_else(|| state.local_device_id.clone());
            self.defaults.project = state.selected_space.clone();
            self.defaults.no_project = state.no_project;
        }
        if let Some(dir) = &self.data_dir
            && let Err(err) = self.defaults.save(dir)
        {
            tracing::warn!(error = %err, "composer-defaults save failed");
        }
    }

    /// Devices in picker order: this device first, then by name.
    fn device_rows(&self, cx: &App) -> Vec<komet_proto::Device> {
        let state = self.state.read(cx);
        let local = state.local_device_id.clone();
        let mut devices: Vec<komet_proto::Device> = state.devices.clone();
        devices.sort_by_key(|d| {
            (
                local.as_deref() != Some(d.id.as_str()),
                d.name.to_lowercase(),
                d.id.clone(),
            )
        });
        devices
    }

    /// [`Self::device_rows`] filtered by the search box (same ranked
    /// substring match as the project rows).
    fn filtered_device_rows(&self, cx: &App) -> Vec<komet_proto::Device> {
        let query = self.search.read(cx).text().to_string();
        let rows = self.device_rows(cx);
        let names: Vec<String> = rows.iter().map(|d| d.name.clone()).collect();
        popover::filter_indices(&query, &names)
            .into_iter()
            .map(|ix| rows[ix].clone())
            .collect()
    }

    fn selected_device_index(&self, cx: &App) -> usize {
        let effective = self.state.read(cx).effective_device_id();
        self.device_rows(cx)
            .iter()
            .position(|d| Some(d.id.as_str()) == effective.as_deref())
            .unwrap_or(0)
    }

    /// The machine/workspace popover: search + one row per machine (This Computer
    /// plus any paired/VM workspaces), and `+ Add machine…` at the bottom.
    fn render_device_popover(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let query = self.search.read(cx).text().to_string().to_lowercase();
        let (workspaces, active_workspace, env_devices) = {
            let state = self.state.read(cx);
            (
                state.workspace_switcher(),
                state.active_workspace.clone(),
                state.env_devices.clone(),
            )
        };
        let filtered: Vec<_> = workspaces
            .into_iter()
            .filter(|w| {
                if query.is_empty() {
                    return true;
                }
                let device_name = env_devices
                    .get(&w.id)
                    .and_then(|devs| devs.first())
                    .map(|d| d.name.as_str())
                    .unwrap_or("");
                let display = if w.id == komet_engine::environments::LOCAL_ENV_ID {
                    format!("this computer {}", w.label)
                } else {
                    format!("{} {}", w.label, device_name)
                };
                display.to_lowercase().contains(&query)
            })
            .collect();
        let active = self.active;
        let body: AnyElement = if filtered.is_empty() {
            div()
                .p(px(Theme::SPACE_SM))
                .text_size(px(12.0))
                .text_color(theme.text_faint)
                .child(SharedString::from("No machines match."))
                .into_any_element()
        } else {
            div()
                .id("device-list")
                .flex()
                .flex_col()
                .gap(px(2.0))
                .max_h(px(224.0))
                .overflow_y_scroll()
                .children(filtered.into_iter().enumerate().map(|(ix, ws)| {
                    let is_local = ws.id == komet_engine::environments::LOCAL_ENV_ID;
                    let is_selected = ws.id == active_workspace;
                    let device_name = env_devices
                        .get(&ws.id)
                        .and_then(|devs| devs.first())
                        .map(|d| d.name.clone());
                    let label: SharedString = if is_local {
                        SharedString::from("This Computer")
                    } else if !ws.label.trim().is_empty() {
                        ws.label.clone().into()
                    } else {
                        device_name
                            .clone()
                            .unwrap_or_else(|| "Remote machine".to_string())
                            .into()
                    };
                    let secondary: Option<SharedString> = if is_local {
                        Some(SharedString::from(ws.label.clone()))
                    } else {
                        device_name
                            .filter(|name| name != label.as_ref())
                            .map(SharedString::from)
                    };
                    let env_id = ws.id.clone();
                    popover::menu_row_nav(
                        &theme,
                        is_selected,
                        ix == active,
                        format!("device-row-{ix}"),
                        cx.entity_id(),
                    )
                    .id(("device-row", ix))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pending_workspace_switch = Some(env_id.clone());
                        this.close(cx);
                        cx.notify();
                    }))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when_some(secondary, |el, text| {
                        el.child(
                            div()
                                .flex_none()
                                .max_w(px(90.0))
                                .truncate()
                                .text_size(px(10.0))
                                .text_color(theme.text_muted.opacity(0.45))
                                .child(text),
                        )
                    })
                }))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .child(self.search_box(&theme))
            .child(body)
            .child(popover::menu_separator())
            .child(
                popover::menu_row(&theme, false, "device-add-machine", cx.entity_id())
                    .id("device-add-machine")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close(cx);
                        window.dispatch_action(Box::new(crate::shell::OpenAddMachine), cx);
                    }))
                    .child(
                        crate::icons::icon(crate::icons::PLUS)
                            .size(px(13.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(SharedString::from("Add machine…")),
            )
            .into_any_element()
    }

    /// The project popover: a project-independent Chat action, followed by
    /// projects on the picked device and a "New project…" action row.
    /// The new-session canvas's project selector: a wide panel with the
    /// project list on the left and the machines of this workspace on the
    /// right. A machine click retargets the list; the bottom row adds on the
    /// workspace's own machine and imports from any other one.
    fn render_space_popover(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let rows = self.filtered_space_rows(cx);
        let (selected, chat_selected) = {
            let state = self.state.read(cx);
            (
                state.selected_space_row().map(|space| space.id.clone()),
                state.no_project,
            )
        };
        let active = self.active;
        let source_workspace = self
            .space_env
            .clone()
            .unwrap_or_else(|| self.state.read(cx).active_workspace.clone());
        let spaces_loaded = self
            .state
            .read(cx)
            .project_picker_spaces(&source_workspace)
            .is_some();
        let projects: AnyElement = if rows.is_empty() {
            let empty = if !spaces_loaded {
                "Loading projects…"
            } else if self.search.read(cx).text().is_empty() {
                "No projects on this device."
            } else {
                "No projects match."
            };
            div()
                .p(px(Theme::SPACE_SM))
                .text_size(px(12.0))
                .text_color(theme.text_faint)
                .child(SharedString::from(empty.to_string()))
                .into_any_element()
        } else {
            div()
                .id("space-list")
                .flex()
                .flex_col()
                .gap(px(2.0))
                .max_h(px(264.0))
                .overflow_y_scroll()
                .children(rows.into_iter().enumerate().map(|(ix, space)| {
                    let label: SharedString = space.display_name().to_string().into();
                    let path: SharedString = space.path.clone().into();
                    let is_selected = selected.as_deref() == Some(space.id.as_str());
                    let pick_id = space.id.clone();
                    popover::menu_row_nav(
                        &theme,
                        is_selected,
                        ix + 1 == active,
                        format!("space-row-{ix}"),
                        cx.entity_id(),
                    )
                    .id(("space-row", ix))
                    .border_b_1()
                    .border_color(crate::theme::hairline(0.12))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_space(pick_id.clone(), cx);
                    }))
                    .child(
                        div()
                            .size(px(18.0))
                            .flex_none()
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(
                                label
                                    .chars()
                                    .next()
                                    .map(|c| c.to_uppercase().to_string())
                                    .unwrap_or_default(),
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(div().truncate().child(label))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted.opacity(0.7))
                                    .truncate()
                                    .child(path),
                            ),
                    )
                    .child(
                        crate::icons::icon(crate::icons::ALT_ARROW_RIGHT)
                            .size(px(13.0))
                            .flex_none()
                            .text_color(theme.text_muted.opacity(0.4)),
                    )
                }))
                .into_any_element()
        };
        let chat = div()
            .flex()
            .flex_col()
            .child(popover::menu_heading(&theme, "Chat"))
            .child(
                popover::menu_row_nav(
                    &theme,
                    chat_selected,
                    active == 0,
                    "space-chat-row",
                    cx.entity_id(),
                )
                .id("space-chat-row")
                .on_click(cx.listener(|this, _, _, cx| this.pick_thread(cx)))
                .child(
                    crate::icons::icon(crate::icons::CHAT_ROUND_LINE)
                        .size(px(15.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(SharedString::from("Start a thread"))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted.opacity(0.7))
                                .child(SharedString::from("Without a project")),
                        ),
                ),
            )
            .child(popover::menu_separator())
            .child(popover::menu_heading(&theme, "Projects"))
            .child(projects)
            .into_any_element();

        let (selected_device, active_workspace, destination_device, home, devices) = {
            let state = self.state.read(cx);
            let selected_device = self.space_device.clone().or_else(|| {
                (source_workspace == state.active_workspace)
                    .then(|| state.effective_device_id())
                    .flatten()
            });
            let devices = state.project_source_devices();
            (
                selected_device,
                state.active_workspace.clone(),
                state.workspace_device_for(&state.active_workspace),
                state.home_device_id.clone(),
                devices,
            )
        };
        let same_machine =
            source_workspace == active_workspace && selected_device == destination_device;
        let (action_label, action_icon) = if same_machine {
            ("Add a project", crate::icons::PLUS)
        } else {
            ("Import a project", crate::icons::ARCHIVE_MINIMALISTIC)
        };
        let action = popover::menu_row(&theme, false, "space-primary", cx.entity_id())
            .id("space-primary")
            .on_click(cx.listener(|this, _, window, cx| this.space_primary_action(window, cx)))
            .child(
                crate::icons::icon(action_icon)
                    .size(px(15.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .child(div().flex_1().min_w_0().truncate().child(action_label))
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(theme.text_muted.opacity(0.55))
                    .child("CTRL O"),
            );

        let device_rows: Vec<AnyElement> = devices
            .into_iter()
            .map(|row| {
                let is_selected = source_workspace == row.workspace_id
                    && selected_device.as_deref() == Some(row.device.id.as_str());
                let workspace_id = row.workspace_id.clone();
                let device_id = row.device.id.clone();
                let is_home = home.as_deref() == Some(device_id.as_str());
                let glyph = if is_home {
                    crate::icons::MONITOR
                } else {
                    crate::icons::CLOUD
                };
                let dot_color = match row.status {
                    crate::state::WorkspaceStatus::Online => theme.success,
                    crate::state::WorkspaceStatus::Connecting => theme.warning,
                    crate::state::WorkspaceStatus::Offline => theme.text_faint,
                };
                popover::menu_row_nav(
                    &theme,
                    is_selected,
                    false,
                    format!("space-device-{}", row.device.id),
                    cx.entity_id(),
                )
                .id(SharedString::from(format!(
                    "space-device-{}",
                    row.device.id
                )))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pick_project_source_device(workspace_id.clone(), device_id.clone(), cx);
                }))
                .child(
                    crate::icons::icon(glyph)
                        .size(px(14.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .min_h_0()
                        .child(div().truncate().child(row.device.name))
                        .when(row.workspace_id != active_workspace, |el| {
                            el.child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_muted.opacity(0.7))
                                    .truncate()
                                    .child(row.workspace_label),
                            )
                        }),
                )
                .when(is_home, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted.opacity(0.5))
                            .child("You"),
                    )
                })
                .child(div().size(px(7.0)).flex_none().rounded_full().bg(dot_color))
                .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_row()
            .items_stretch()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(self.search_box(&theme))
                    .child(chat)
                    .child(popover::menu_separator())
                    .child(action),
            )
            .child(
                div()
                    .w(px(176.0))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .border_l_1()
                    .border_color(crate::theme::hairline(0.2))
                    .child(popover::menu_heading(&theme, "Devices"))
                    .children(device_rows),
            )
            .into_any_element()
    }

    fn on_search_submit(&mut self, cx: &mut Context<Self>) {
        if self.open_kind() == Some(PickerKind::Branch)
            && let Some(row) = self.filtered_ref_rows(cx).into_iter().nth(self.active)
        {
            self.pick_ref(row, cx);
        }
        if self.open_kind() == Some(PickerKind::Space) {
            if self.active == 0 {
                self.pick_thread(cx);
            } else if let Some(space) = self
                .filtered_space_rows(cx)
                .into_iter()
                .nth(self.active.saturating_sub(1))
            {
                self.pick_space(space.id, cx);
            }
        }
        if self.open_kind() == Some(PickerKind::Device)
            && let Some(device) = self.filtered_device_rows(cx).into_iter().nth(self.active)
        {
            self.pick_device(device.id, cx);
        }
        // The model search box submits the highlighted row (Enter reaches
        // here via the input's Submitted event while it holds focus).
        if self.open_kind() == Some(PickerKind::HarnessModel) {
            self.activate_model_row(cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The frame stays mounted (and possibly focused) through the exit
        // animation — keys must not drive a dying popover.
        if !self.open.is_open() {
            return;
        }
        // Ctrl O: the project panel's bottom row (add / import).
        if self.open_kind() == Some(PickerKind::Space)
            && event.keystroke.key.eq_ignore_ascii_case("o")
            && event.keystroke.modifiers.control
        {
            self.space_primary_action(window, cx);
            return;
        }
        // ⌘1…⌘9 jump-picks the Nth visible model row (t3 modelPickerKeys;
        // the chips on the rows advertise these).
        if self.open_kind() == Some(PickerKind::HarnessModel)
            && event.keystroke.modifiers.platform
            && let Ok(n) = event.keystroke.key.parse::<usize>()
            && (1..=9).contains(&n)
        {
            self.activate_model_index(n - 1, cx);
            cx.notify();
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        match key {
            MenuKey::Escape => {
                if self.orchestrator_target.is_some() {
                    self.back_to_orchestrator_pane(cx);
                } else {
                    self.animate_close(cx);
                    cx.notify();
                }
            }
            MenuKey::Up | MenuKey::Down => {
                let delta = if key == MenuKey::Up { -1 } else { 1 };
                let count = match self.open_kind() {
                    Some(PickerKind::Branch) => self.filtered_ref_rows(cx).len().min(MAX_REF_ROWS),
                    Some(PickerKind::Checkout) => 2,
                    // Keyboard nav walks the model list; trait controls are
                    // mouse-only.
                    Some(PickerKind::HarnessModel) => self.model_rows_len(cx),
                    Some(PickerKind::ContextUsage) => 0,
                    Some(PickerKind::Space) => self.filtered_space_rows(cx).len() + 1,
                    Some(PickerKind::Device) => self.filtered_device_rows(cx).len(),
                    None => 0,
                };
                let current = (self.active != NO_ACTIVE_ROW).then_some(self.active);
                self.active = popover::menu_step(current, count, delta).unwrap_or(0);
                // Keep the highlighted MODEL row in view (the rows are the
                // scroll container's direct children, so indices map 1:1);
                // the traits pane scrolls independently and needs no
                // per-key handling.
                if self.open_kind() == Some(PickerKind::HarnessModel)
                    && self.active < self.model_rows_len(cx)
                {
                    self.model_scroll.scroll_to_item(self.active);
                }
                cx.notify();
            }
            MenuKey::Enter if !search_focused => {
                if self.open_kind() == Some(PickerKind::HarnessModel) {
                    self.activate_model_row(cx);
                } else if self.open_kind() == Some(PickerKind::Checkout) {
                    let kind = if self.active == 0 {
                        CheckoutKind::Local
                    } else {
                        CheckoutKind::NewWorktree
                    };
                    self.pick_checkout(kind, cx);
                } else {
                    self.on_search_submit(cx);
                }
            }
            _ => {}
        }
    }

    // ---- render ----

    /// One row trigger chip (model / traits / branch / checkout …): `kind`
    /// selects the popover it opens, `label`+`chip_icon` the face, `set`
    /// whether an active selection exists (brightens the chip), `suffix` the
    /// secondary run-length badge on the right edge.
    #[allow(clippy::too_many_arguments)] // one chip builder for all picker rows
    fn trigger_chip(
        &self,
        kind: PickerKind,
        label: SharedString,
        set: bool,
        chip_icon: Option<(&'static str, Option<gpui::Hsla>)>,
        suffix: Option<(SharedString, Option<gpui::Hsla>)>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id: &'static str = match kind {
            PickerKind::Branch => "picker-branch",
            PickerKind::Checkout => "picker-checkout",
            PickerKind::HarnessModel => "picker-model",
            PickerKind::ContextUsage => "picker-context-usage",
            PickerKind::Space => "picker-space",
            PickerKind::Device => "picker-device",
        };
        let open = self.open_kind() == Some(kind);
        // Ghost pill (komet composer/styles.tsx `pill`): `h-8 rounded-lg px-2.5
        // gap-1.5 text-[12px] font-medium text-muted-foreground`, icons size-4,
        // hover/open wash — no border, no caret; the actions row stays quiet.
        div()
            .id(id)
            .h(px(26.0))
            .max_w(px(208.0))
            // Shrinkable under row pressure — four footer chips share one
            // line; without min_w_0 they overflowed and painted overlapped.
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .px(px(8.0))
            .rounded(px(7.0))
            .text_size(px(12.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            // komet composer/styles.tsx `pill`: `transition-colors` — the wash
            // and text brighten fade over 150ms.
            .text_color(motion::hover_blend(
                id,
                if set {
                    theme.text.opacity(0.9)
                } else {
                    theme.text_muted
                },
                theme.text,
            ))
            .bg(if open {
                theme.element_hover
            } else {
                motion::hover_blend(id, gpui::transparent_black(), theme.element_hover)
            })
            .on_hover(motion::hover_listener(id, cx.entity_id()))
            .cursor_pointer()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _, _, _| {
                    this.open.note_trigger_press_matching(|open| *open == kind)
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.toggle(kind, window, cx)))
            .when_some(chip_icon, |el, (path, tint)| {
                el.child(
                    crate::icons::icon(path)
                        .size(px(13.0))
                        .text_color(tint.unwrap_or(theme.text_muted)),
                )
            })
            .child(div().min_w_0().truncate().child(label))
            // The effort half of the combined model+effort chip (and the space
            // chip's "@ device" tag): muted, no icon — one button, two tones.
            // `tint` overrides the muted tone (the offline warning).
            .when_some(suffix, |el, (suffix, tint)| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(tint.unwrap_or(theme.text_muted.opacity(0.7)))
                        .child(suffix),
                )
            })
    }

    /// A footer-row trigger: leading icon,
    /// truncating label, trailing chevron — smaller and quieter than the
    /// in-pill chips.
    fn footer_chip(
        &self,
        kind: PickerKind,
        id: &'static str,
        icon_path: &'static str,
        label: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let open = self.open_kind() == Some(kind);
        div()
            .id(id)
            .h(px(20.0))
            .max_w(px(280.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .text_size(px(11.5))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(motion::hover_blend(
                id,
                theme.text_muted.opacity(0.7),
                theme.text.opacity(0.85),
            ))
            .bg(if open {
                theme.element_hover
            } else {
                motion::hover_blend(id, gpui::transparent_black(), theme.element_hover)
            })
            .on_hover(motion::hover_listener(id, cx.entity_id()))
            .cursor_pointer()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _, _, _| {
                    this.open.note_trigger_press_matching(|open| *open == kind)
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.toggle(kind, window, cx)))
            .child(
                crate::icons::icon(icon_path)
                    .size(px(11.5))
                    .text_color(theme.text_muted.opacity(0.7)),
            )
            .child(div().min_w_0().truncate().child(label))
            .child(
                crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                    .size(px(10.0))
                    .text_color(theme.text_muted.opacity(0.5)),
            )
    }

    /// A read-only footer label (locked sessions).
    fn footer_label(icon_path: &'static str, label: SharedString, theme: &Theme) -> gpui::Div {
        div()
            .h(px(20.0))
            // Four of these share one row now (device, project, checkout,
            // ref): cap each early and let them SHRINK (`min_w_0`) — without
            // it the clusters overflowed into each other and the labels
            // painted overlapped (user report).
            .max_w(px(160.0))
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .px(px(6.0))
            .text_size(px(11.5))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.text_muted.opacity(0.6))
            .child(
                crate::icons::icon(icon_path)
                    .size(px(11.5))
                    .text_color(theme.text_muted.opacity(0.6)),
            )
            .child(div().min_w_0().truncate().child(label))
    }

    /// The new-session canvas's project selector. Its popover opens centered
    /// in the window (OpenCode command-palette placement);
    /// device selection lives in the sidebar above Settings.
    pub fn render_target_selectors(
        &mut self,
        window: &Window,
        sidebar_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let closing = self.open.closing_since();
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            Some(PickerKind::Space) => {
                let content = self.render_space_popover(cx);
                Some((PickerKind::Space, self.popover_frame(544.0, content, cx)))
            }
            _ => None,
        };
        let (project_label, project_icon): (SharedString, &'static str) = {
            let state = self.state.read(cx);
            if state.no_project {
                (SharedString::from("Chat"), crate::icons::CHAT_ROUND_LINE)
            } else {
                (
                    state
                        .selected_space_row()
                        .map(|s| s.display_name().to_string())
                        .unwrap_or_else(|| "No project".to_string())
                        .into(),
                    crate::icons::FOLDER,
                )
            }
        };
        let viewport = window.viewport_size();
        let panel = if overlay
            .as_ref()
            .is_some_and(|(kind, _)| *kind == PickerKind::Space)
        {
            overlay.take().map(|(_, content)| {
                popover::centered_menu(
                    "project-popover",
                    content,
                    closing,
                    viewport,
                    px(sidebar_width / 2.0),
                )
            })
        } else {
            None
        };
        let project_chip = self.footer_chip(
            PickerKind::Space,
            "picker-project",
            project_icon,
            project_label,
            &theme,
            cx,
        );
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .child(project_chip)
            .when_some(panel, |el, panel| el.child(panel))
            .into_any_element()
    }

    /// Device selector placed in the sidebar above Settings.
    pub fn render_device_selector(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let closing = self.open.closing_since();
        let mut overlay = if self.mounted_kind() == Some(PickerKind::Device) {
            let content = self.render_device_popover(cx);
            Some((PickerKind::Device, self.popover_frame(224.0, content, cx)))
        } else {
            None
        };
        let (device_label, offline) = {
            let state = self.state.read(cx);
            let device_id = state.effective_device_id();
            let label = device_id
                .as_deref()
                .and_then(|id| state.device_name(id))
                .unwrap_or("This device");
            let offline = device_id
                .as_deref()
                .is_some_and(|id| !state.device_online(id, chrono::Utc::now()));
            (SharedString::from(label), offline)
        };
        let chip = self
            .footer_chip(
                PickerKind::Device,
                "picker-device",
                crate::icons::MONITOR,
                device_label,
                &theme,
                cx,
            )
            .when(offline, |el| el.text_color(theme.warning.opacity(0.8)));
        div()
            .w_full()
            .child(attach_overlay(
                chip,
                &mut overlay,
                PickerKind::Device,
                "device-popover",
                closing,
            ))
            .into_any_element()
    }

    /// The checkout-kind + ref toolbar, only when the picked (or session's)
    /// project has git. Draft controls sit above the new-session prompt;
    /// existing sessions keep their read-only toolbar below the composer.
    /// Antigravity-inspired top bar above the composer input box for new
    /// sessions (`[Device ⌄] [Project ⌄] [Branch ⌄]`). Open sessions omit the
    /// top bar and render only the context sphere below the composer.
    pub fn render_top_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        let (space, has_session) = {
            let state = self.state.read(cx);
            let space = state.selected_space_row().cloned();
            let has_session = state
                .selected_chat
                .as_ref()
                .and_then(|_| state.selected_chat_row())
                .is_some();
            (space, has_session)
        };
        if has_session {
            return None;
        }
        let closing = self.open.closing_since();

        // New-session draft: interactive Device, Project, and (when git) Branch/Checkout pickers.
        let git = space.as_ref().is_some_and(|s| s.git_detected);
        if git {
            self.ensure_refs(false, cx);
        }
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            Some(PickerKind::Device) => {
                let content = self.render_device_popover(cx);
                Some((PickerKind::Device, self.popover_frame(224.0, content, cx)))
            }
            Some(PickerKind::Space) => {
                let content = self.render_space_popover(cx);
                Some((PickerKind::Space, self.popover_frame(480.0, content, cx)))
            }
            Some(PickerKind::Branch) if git => {
                let content = self.render_branch_popover(window, cx);
                Some((PickerKind::Branch, self.popover_frame(320.0, content, cx)))
            }
            Some(PickerKind::Checkout) if git => {
                let content = self.render_checkout_popover(cx);
                Some((PickerKind::Checkout, self.popover_frame(224.0, content, cx)))
            }
            _ => None,
        };

        let (device_label, offline) = {
            let state = self.state.read(cx);
            let label = if state.is_local_workspace() {
                "This Computer".to_string()
            } else {
                state.active_workspace_label()
            };
            let offline = !state.is_local_workspace()
                && state
                    .workspace_row(&state.active_workspace)
                    .is_some_and(|w| w.status != crate::state::WorkspaceStatus::Online);
            (SharedString::from(label), offline)
        };
        let device_chip = self
            .footer_chip(
                PickerKind::Device,
                "picker-device-top",
                crate::icons::MONITOR,
                device_label,
                &theme,
                cx,
            )
            .when(offline, |el| el.text_color(theme.warning.opacity(0.8)));

        let (project_label, project_icon): (SharedString, &'static str) = {
            let state = self.state.read(cx);
            if state.no_project {
                (SharedString::from("Chat"), crate::icons::CHAT_ROUND_LINE)
            } else {
                (
                    state
                        .selected_space_row()
                        .map(|s| s.display_name().to_string())
                        .unwrap_or_else(|| "No project".to_string())
                        .into(),
                    crate::icons::FOLDER,
                )
            }
        };
        let project_chip = self.footer_chip(
            PickerKind::Space,
            "picker-project-top",
            project_icon,
            project_label,
            &theme,
            cx,
        );

        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .gap(px(6.0))
            .child(attach_overlay(
                device_chip,
                &mut overlay,
                PickerKind::Device,
                "device-popover",
                closing,
            ))
            .child(attach_overlay(
                project_chip,
                &mut overlay,
                PickerKind::Space,
                "project-popover",
                closing,
            ));

        if git {
            let ref_chip = self.footer_chip(
                PickerKind::Branch,
                "picker-branch-top",
                crate::icons::GIT_BRANCH,
                self.ref_label(),
                &theme,
                cx,
            );
            left = left.child(attach_overlay(
                ref_chip,
                &mut overlay,
                PickerKind::Branch,
                "branch-popover",
                closing,
            ));
        }

        Some(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(8.0))
                .pt(px(2.0))
                .pb(px(5.0))
                .child(left)
                .into_any_element(),
        )
    }

    /// Context-usage sphere rendered below the composer in an open session.
    pub fn render_session_context_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        let (chat_harness, chat_model, context_stats) = {
            let state = self.state.read(cx);
            let session = state
                .selected_chat
                .as_ref()
                .and_then(|_| state.selected_chat_row())?;
            (
                session.config.as_ref().map(|c| c.harness),
                session
                    .config
                    .as_ref()
                    .and_then(|c| c.model.as_deref())
                    .map(str::to_string),
                state.current_context_usage(),
            )
        };
        let closing = self.open.closing_since();
        let is_context_open = self.open_kind() == Some(PickerKind::ContextUsage);
        let context_chip = div()
            .id("context-usage-ring")
            .flex()
            .items_center()
            .justify_center()
            .px(px(6.0))
            .py(px(2.0))
            .rounded_lg()
            .cursor_pointer()
            .hover(|s| s.bg(theme.element_hover))
            .when(is_context_open, |s| s.bg(theme.element_active))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.toggle(PickerKind::ContextUsage, window, cx);
                }),
            )
            .child(crate::context_usage::render_context_ring(
                &context_stats,
                &theme,
            ));
        let mut overlay: Option<(PickerKind, AnyElement)> = if is_context_open {
            let popover_theme = Theme::of(cx).clone();
            let content = crate::context_usage::render_context_popover(
                &context_stats,
                &self.state.read(cx).thread_compactions(),
                chat_harness,
                chat_model.as_deref(),
                &popover_theme,
            );
            Some((
                PickerKind::ContextUsage,
                self.popover_frame(280.0, content, cx),
            ))
        } else {
            None
        };
        Some(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .px(px(10.0))
                .mb(px(-8.0))
                .child(attach_overlay_end(
                    context_chip,
                    &mut overlay,
                    PickerKind::ContextUsage,
                    "context-popover",
                    closing,
                ))
                .into_any_element(),
        )
    }

    pub fn render_footer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        // A selected chat whose workspace row hasn't synced yet (the moment
        // right after send mints it) still renders the DRAFT footer — the
        // values are identical, so the toolbar never blinks through a
        // half-empty locked state.
        let (space, session) = {
            let state = self.state.read(cx);
            let space = state.selected_space_row().cloned();
            let session = state
                .selected_chat
                .as_ref()
                .and_then(|_| state.selected_chat_row().cloned());
            (space, session)
        };
        let row = |docked: bool| {
            // `w_full` is load-bearing: without it the canvas layout sizes
            // the row to CONTENT, and the left cluster's flex_1 (basis 0)
            // collapsed to zero width — both clusters painted from the same
            // origin, chips overlapping (user report).
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(10.0))
                .when(docked, |el| el.mb(px(-8.0)))
        };

        if let Some(chat) = &session {
            // Session checkout/ref labels are read-only and only apply to git
            // projects. Context usage belongs to every launched session.
            let git_space = space.as_ref().filter(|s| s.git_detected);
            let checkout = git_space.map(|space| {
                let is_worktree = chat.cwd.as_deref().is_some_and(|cwd| cwd != space.path);
                let (icon_path, label) = if is_worktree {
                    (crate::icons::FOLDER_WITH_FILES, "Worktree")
                } else {
                    (crate::icons::FOLDER, "Local checkout")
                };
                Self::footer_label(icon_path, SharedString::from(label), &theme)
            });
            let left = div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .when_some(checkout, |el, checkout| el.child(checkout));

            // Show context usage only for an existing session. The new-session
            // canvas stays clear until its first prompt creates a chat.
            let closing = self.open.closing_since();
            let context_stats = self.state.read(cx).current_context_usage();
            let chat_harness = chat.config.as_ref().map(|c| c.harness);
            let chat_model = chat.config.as_ref().and_then(|c| c.model.as_deref());
            let is_context_open = self.open_kind() == Some(PickerKind::ContextUsage);
            let context_chip = div()
                .id("context-usage-ring")
                .flex()
                .items_center()
                .justify_center()
                .px(px(6.0))
                .py(px(2.0))
                .rounded_lg()
                .cursor_pointer()
                .hover(|s| s.bg(theme.element_hover))
                .when(is_context_open, |s| s.bg(theme.element_active))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.toggle(PickerKind::ContextUsage, window, cx);
                    }),
                )
                .child(crate::context_usage::render_context_ring(
                    &context_stats,
                    &theme,
                ));
            let mut overlay: Option<(PickerKind, AnyElement)> = if is_context_open {
                let popover_theme = Theme::of(cx).clone();
                let content = crate::context_usage::render_context_popover(
                    &context_stats,
                    &self.state.read(cx).thread_compactions(),
                    chat_harness,
                    chat_model,
                    &popover_theme,
                );
                Some((
                    PickerKind::ContextUsage,
                    self.popover_frame(280.0, content, cx),
                ))
            } else {
                None
            };

            let right = div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .gap(px(4.0))
                .child(attach_overlay_end(
                    context_chip,
                    &mut overlay,
                    PickerKind::ContextUsage,
                    "context-popover",
                    closing,
                ))
                .when(git_space.is_some(), |el| {
                    el.child(Self::footer_label(
                        crate::icons::GIT_BRANCH,
                        chat.branch
                            .clone()
                            .map(SharedString::from)
                            .unwrap_or_else(|| SharedString::from("No ref")),
                        &theme,
                    ))
                });
            return Some(row(true).child(left).child(right).into_any_element());
        }

        // New-session canvas: checkout + ref only, LEFT-aligned (device +
        // project and harness/model controls render alongside this toolbar).
        let git = space.as_ref().is_some_and(|s| s.git_detected);
        if !git {
            return None;
        }
        // Refs feed the draft labels — eager + idempotent.
        self.ensure_refs(false, cx);
        let closing = self.open.closing_since();
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            Some(PickerKind::Branch) => {
                let content = self.render_branch_popover(window, cx);
                Some((PickerKind::Branch, self.popover_frame(320.0, content, cx)))
            }
            Some(PickerKind::Checkout) => {
                let content = self.render_checkout_popover(cx);
                Some((PickerKind::Checkout, self.popover_frame(224.0, content, cx)))
            }
            // Space/Device popovers mount on the canvas selectors
            // (`render_target_selectors`), not here.
            _ => None,
        };

        let ref_label = self.ref_label();
        let ref_chip = self.footer_chip(
            PickerKind::Branch,
            "picker-branch",
            crate::icons::GIT_BRANCH,
            ref_label,
            &theme,
            cx,
        );
        let kind_icon = match (self.config.checkout, self.selected_ref_worktree().is_some()) {
            (CheckoutKind::Local, false) => crate::icons::FOLDER,
            _ => crate::icons::FOLDER_WITH_FILES,
        };
        let kind_chip = self.footer_chip(
            PickerKind::Checkout,
            "picker-checkout",
            kind_icon,
            SharedString::from(self.checkout_label()),
            &theme,
            cx,
        );
        // Checkout on the left edge, ref on the right — the row's
        // justify_between splits them (user request).
        let left = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .child(attach_overlay(
                kind_chip,
                &mut overlay,
                PickerKind::Checkout,
                "checkout-popover",
                closing,
            ));
        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .child(attach_overlay_end(
                ref_chip,
                &mut overlay,
                PickerKind::Branch,
                "branch-popover",
                closing,
            ));
        Some(row(false).child(left).child(right).into_any_element())
    }

    fn popover_frame(&self, width: f32, content: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        popover::popover_card(&theme)
            .w(px(width))
            // komet caps its tallest picker at min(640px, 75vh).
            .max_h(px(640.0))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close(cx)))
            .flex()
            .flex_col()
            .child(content)
            .into_any_element()
    }

    /// [`Self::popover_frame`] without the p-1 inset — the harness/model
    /// picker's rail + list panes bleed to the card edge (komet
    /// harness-model-picker.tsx `className="w-80 p-0"`).
    fn popover_frame_flush(
        &self,
        width: f32,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        popover::popover_card_flush(&theme)
            .w(px(width))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if outside_press_dismisses(this.traits_preview_hovered) {
                    this.close(cx);
                }
            }))
            .flex()
            .flex_col()
            .child(content)
            .into_any_element()
    }

    fn search_box(&self, theme: &Theme) -> AnyElement {
        popover::search_input_frame(theme, self.search.clone().into_any_element())
            .into_any_element()
    }

    fn retry_row(
        &self,
        id: &'static str,
        message: &str,
        kind: PickerKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        popover::error_row(theme, message)
            .child(
                div()
                    .id(id)
                    .px(px(Theme::SPACE_SM))
                    .py(px(3.0))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme.border)
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| match kind {
                        PickerKind::Branch | PickerKind::Checkout => this.ensure_refs(true, cx),
                        PickerKind::HarnessModel => {
                            this.harnesses = Loadable::Idle;
                            this.models.clear();
                            this.ensure_harnesses(false, cx);
                            // Rescan: force the effective harness to re-probe
                            // its CLI at once (the render loop's prefetch would
                            // also reload, but only later).
                            if let Some(effective) = this.effective_harness(cx) {
                                this.ensure_models(effective, ModelsLoad::Force, cx);
                            }
                        }
                        // Projects/devices/context/traits load nothing; no
                        // retry surface exists.
                        PickerKind::Space | PickerKind::Device | PickerKind::ContextUsage => {}
                    }))
                    .child(SharedString::from("Retry")),
            )
            .into_any_element()
    }

    /// The ref picker: search on top,
    /// rows with right-aligned muted `current`/`worktree` tags, and a
    /// "Showing X of Y refs" footer when the list is capped.
    fn render_branch_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        if self.state.read(cx).selected_space_row().is_none() {
            return div()
                .p(px(Theme::SPACE_SM))
                .text_size(px(12.0))
                .text_color(theme.text_faint)
                .child(SharedString::from("No project selected"))
                .into_any_element();
        }
        let rows = self.filtered_ref_rows(cx);
        let total = rows.len();
        let shown = total.min(MAX_REF_ROWS);
        // Existing session: the highlighted row is the SESSION's branch and a
        // pick switches the checkout (see `pick_ref`); a new chat highlights
        // the draft pick.
        let session_branch = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.branch.clone());
        let switching = self.switching.clone();
        let body: AnyElement =
            match &self.refs {
                Loadable::Loading | Loadable::Idle => {
                    popover::skeleton_rows("branch-skeleton", &theme, 4, cx.entity_id(), window, cx)
                }
                Loadable::Error(message) => {
                    let message = message.clone();
                    self.retry_row("branch-retry", &message, PickerKind::Branch, &theme, cx)
                }
                Loadable::Ready(_) if rows.is_empty() => div()
                    .p(px(Theme::SPACE_SM))
                    .text_size(px(12.0))
                    .text_color(theme.text_faint)
                    .child(SharedString::from(if self.worktrees_only {
                        "No worktrees found."
                    } else {
                        "No refs found."
                    }))
                    .into_any_element(),
                Loadable::Ready(_) => {
                    let active = self.active;
                    let selected = session_branch.or_else(|| self.config.branch.clone());
                    div()
                        .id("branch-list")
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .max_h(px(224.0))
                        .overflow_y_scroll()
                        .children(rows.into_iter().take(MAX_REF_ROWS).enumerate().map(
                            |(ix, row)| {
                                let label: SharedString = row.name.clone().into();
                                let is_selected = selected.as_deref() == Some(row.name.as_str());
                                // Right-aligned muted tag (10px, 45% muted): current beats worktree.
                                let tag: Option<&'static str> = if row.current {
                                    Some("current")
                                } else if row.worktree_path.is_some() {
                                    Some("worktree")
                                } else {
                                    None
                                };
                                let is_switching = switching.as_deref() == Some(row.name.as_str());
                                popover::menu_row_nav(
                                    &theme,
                                    is_selected,
                                    ix == active,
                                    format!("branch-row-{ix}"),
                                    cx.entity_id(),
                                )
                                .id(("branch-row", ix))
                                .when(switching.is_some(), |el| el.opacity(0.55))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick_ref(row.clone(), cx);
                                }))
                                .child(div().flex_1().min_w_0().truncate().child(label))
                                .when(is_switching, |el| {
                                    el.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(10.0))
                                            .text_color(theme.text_muted.opacity(0.6))
                                            .child(SharedString::from("switching…")),
                                    )
                                })
                                .when_some(tag, |el, tag| {
                                    el.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(10.0))
                                            .text_color(theme.text_muted.opacity(0.45))
                                            .child(SharedString::from(tag)),
                                    )
                                })
                            },
                        ))
                        .into_any_element()
                }
            };
        let mut popover = div()
            .flex()
            .flex_col()
            .child(self.search_box(&theme))
            .child(body);
        // Mid-session switch failure (dirty tree, ref checked out elsewhere):
        // git's own message, under a hairline.
        if let Some(error) = &self.switch_error {
            popover = popover.child(
                popover::menu_section().child(
                    div()
                        .px(px(Theme::SPACE_SM))
                        .py(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme.danger.opacity(0.9))
                        .child(SharedString::from(error.clone())),
                ),
            );
        }
        if total > shown {
            popover = popover.child(
                popover::menu_section().child(
                    div()
                        .px(px(Theme::SPACE_SM))
                        .py(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(format!(
                            "Showing {shown} of {total} refs"
                        ))),
                ),
            );
        }
        popover.into_any_element()
    }

    /// The checkout-kind dropdown: two
    /// rows — "Current checkout"/"Current worktree" (local) and "New worktree".
    fn render_checkout_popover(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let has_worktree = self.selected_ref_worktree().is_some();
        let local_label: &'static str = if has_worktree {
            "Current worktree"
        } else {
            "Current checkout"
        };
        let local_icon = if has_worktree {
            crate::icons::FOLDER_WITH_FILES
        } else {
            crate::icons::FOLDER
        };
        let options: [(CheckoutKind, &'static str, &'static str); 2] = [
            (CheckoutKind::Local, local_label, local_icon),
            (
                CheckoutKind::NewWorktree,
                "New worktree",
                crate::icons::FOLDER_WITH_FILES,
            ),
        ];
        let active = self.active;
        let current = self.config.checkout;
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(
                options
                    .into_iter()
                    .enumerate()
                    .map(|(ix, (kind, label, icon_path))| {
                        let is_selected = current == kind;
                        popover::menu_row_nav(
                            &theme,
                            is_selected,
                            ix == active,
                            format!("checkout-row-{ix}"),
                            cx.entity_id(),
                        )
                        .id(("checkout-row", ix))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_checkout(kind, cx);
                        }))
                        .child(
                            crate::icons::icon(icon_path)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(label)),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The combined harness + model switcher (komet harness-model-picker.tsx):
    /// a vertical harness rail of square brand-icon tabs on the left, the
    /// viewed harness's models on the right. On an existing chat the other
    /// tabs stay visible but disabled — the lock reads as a rule.
    /// The harness/model picker: an icons-only
    /// harness rail on the left (favorites star on top), a search box over
    /// the model list on the right. Rows are two lines — model name over the
    /// harness icon + name (replacing the description) —
    /// with a ⌘N jump chip and a star toggle trailing. Searching stays scoped
    /// to the viewed harness (the rail stays up and re-scopes on a click).
    fn render_harness_model_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const HEIGHT: f32 = 346.0; // t3 max-h-86.5

        let theme = Theme::of(cx).clone();

        // Catalog-level loading/error take over the whole card.
        match &self.harnesses {
            Loadable::Loading | Loadable::Idle => {
                return div()
                    .h(px(HEIGHT))
                    .p(px(8.0))
                    .child(popover::skeleton_rows(
                        "harness-skeleton",
                        &theme,
                        4,
                        cx.entity_id(),
                        window,
                        cx,
                    ))
                    .into_any_element();
            }
            Loadable::Error(message) => {
                let message = message.clone();
                return div()
                    .h(px(HEIGHT))
                    .p(px(8.0))
                    .child(self.retry_row(
                        "harness-retry",
                        &message,
                        PickerKind::HarnessModel,
                        &theme,
                        cx,
                    ))
                    .into_any_element();
            }
            Loadable::Ready(_) => {}
        }

        let effective = self.effective_harness(cx);
        let viewed = self.viewed_harness(cx);
        let orchestrator_view = self.model_rail == ModelRail::Orchestrator;
        // The orchestrator is a mode, not a provider tab: its rail icon wears
        // the same selected bar a committed provider does while the current
        // chat/draft runs orchestrated.
        let orchestrator_active = self.effective_orchestrator(cx).is_some();
        let orchestrator_pane = orchestrator_view && self.orchestrator_target.is_none();
        let model_scroll = self.model_scroll.clone();
        let query = self.search.read(cx).text().trim().to_string();
        let searching = !query.is_empty();
        let favorites_view = !searching && self.model_rail == ModelRail::Favorites;
        let descriptors = self.rail_descriptors(cx);
        let rows = self.visible_model_rows(cx);
        let active = self.active;
        let (selected_harness, selected_id) = if let Some(slot) = &self.orchestrator_target {
            let role = self.orchestrator_role(slot, cx);
            (
                Some(role.harness),
                (!role.model.is_empty()).then_some(role.model),
            )
        } else {
            (effective, self.selected_model(cx).map(|m| m.id.clone()))
        };
        let hovered_row = self.hovered_model.as_ref().and_then(|(harness, model_id)| {
            rows.iter().enumerate().find_map(|(ix, row)| {
                (row.harness == *harness && row.model.id == *model_id).then(|| (ix, row.clone()))
            })
        });
        let mut traits_preview = hovered_row
            .filter(|(_, row)| model_has_traits(&row.model))
            .map(|(ix, row)| {
                let preview =
                    self.render_model_traits_preview(row.harness, row.harness_name, &row.model, cx);
                (ix, preview)
            });

        // ── rail: icons only (t3 ModelPickerSidebar) — the favorites star,
        //    a divider, one brand icon per harness. The selected tab wears a
        //    3px accent bar hugging the rail's right edge. Stays visible
        //    while a search is live — the query is scoped to the viewed
        //    harness, and clicking another icon re-scopes it.
        let rail: Option<AnyElement> = Some({
            let mut column = div()
                .w(px(44.0))
                .h(px(HEIGHT))
                .flex_none()
                .p(px(4.0))
                .flex()
                .flex_col()
                .gap(px(4.0));
            column = column.child(
                div()
                    .id("model-rail-favorites")
                    .relative()
                    .w(px(36.0))
                    .h(px(36.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(!favorites_view, |el| {
                        el.hover(|s| s.bg(crate::theme::ink(0.06)))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model_rail = ModelRail::Favorites;
                        // Anchor on the selected row when it's starred, else
                        // the top — never a stray second highlight.
                        this.active = this.selected_model_index(cx);
                        this.model_scroll.set_offset(gpui::Point::default());
                        this.model_scroll.scroll_to_item(this.active);
                        cx.notify();
                    }))
                    .child(
                        crate::icons::icon(crate::icons::STAR_BOLD)
                            .size(px(17.0))
                            .text_color(if favorites_view {
                                theme.text
                            } else {
                                theme.text_muted.opacity(0.75)
                            }),
                    )
                    .when(favorites_view, |el| {
                        el.child(rail_indicator(picker_purple(&theme)))
                    }),
            );
            column = column.child(
                div()
                    .id("model-rail-orchestrator")
                    .relative()
                    .w(px(36.0))
                    .h(px(36.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(!orchestrator_view, |el| {
                        el.hover(|s| s.bg(crate::theme::ink(0.06)))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.click_orchestrator_rail(cx);
                    }))
                    .child(
                        crate::icons::icon(crate::icons::ORCHESTRATOR)
                            .size(px(17.0))
                            .text_color(if orchestrator_view || orchestrator_active {
                                theme.text
                            } else {
                                theme.text_muted.opacity(0.75)
                            }),
                    )
                    .when(orchestrator_view || orchestrator_active, |el| {
                        el.child(rail_indicator(picker_purple(&theme)))
                    }),
            );
            // Full-bleed divider, aligned with the search row's bottom
            // hairline (see the height math there) — one line across.
            column = column.child(
                div()
                    .h(px(1.0))
                    .mx(px(-4.0))
                    .my(px(1.0))
                    .bg(crate::theme::hairline(0.08)),
            );
            for (ix, descriptor) in descriptors.iter().enumerate() {
                let harness = descriptor.id;
                let is_viewed = !favorites_view
                    && viewed == Some(harness)
                    && (!orchestrator_view || self.orchestrator_target.is_some());
                let (icon_path, tint) = harness_brand_icon(harness);
                column = column.child(
                    div()
                        .id(("harness-tab", ix))
                        .relative()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(!is_viewed, |el| el.hover(|s| s.bg(crate::theme::ink(0.06))))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.view_harness(harness, cx);
                        }))
                        .child(crate::icons::icon(icon_path).size(px(18.0)).text_color(
                            tint.unwrap_or(if is_viewed {
                                theme.text
                            } else {
                                theme.text_muted
                            }),
                        ))
                        .when(is_viewed, |el| {
                            el.child(rail_indicator(picker_purple(&theme)))
                        }),
                );
            }
            column.into_any_element()
        });

        // ── search row: icon + borderless input over a FULL-BLEED hairline
        //    (it meets the rail's divider at the same y, one line across the
        //    card — user request; no accent tint). Height matches the rail's
        //    star tab band exactly: 4px pad + 36px tab + 4px gap + 1px
        //    divider margin = the hairline at y 45–46, same as this row's
        //    inside-drawn bottom border at h 46.
        let search_row = if orchestrator_pane {
            div()
                .flex_none()
                .h(px(46.0))
                .px(px(10.0))
                .border_b_1()
                .border_color(crate::theme::hairline(0.08))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    crate::icons::icon(crate::icons::ORCHESTRATOR)
                        .size(px(15.0))
                        .flex_none()
                        .text_color(theme.text_muted.opacity(0.8)),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("Orchestrator"),
                )
                .child(
                    div()
                        .ml_auto()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.7))
                        .child("Planner & Executor"),
                )
        } else {
            let mut row = div()
                .flex_none()
                .h(px(46.0))
                .px(px(10.0))
                .border_b_1()
                .border_color(crate::theme::hairline(0.08))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    crate::icons::icon(crate::icons::MAGNIFER)
                        .size(px(14.0))
                        .flex_none()
                        .text_color(theme.text_muted.opacity(0.7)),
                );
            if let Some(slot) = &self.orchestrator_target {
                row = row.child(
                    div()
                        .flex_none()
                        .h(px(22.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .bg(picker_purple(&theme).opacity(0.16))
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(
                            crate::icons::icon(slot.icon())
                                .size(px(12.0))
                                .text_color(picker_purple(&theme)),
                        )
                        .child(SharedString::from(slot.label())),
                );
            }
            row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.0))
                    .child(self.search.clone()),
            )
        };

        // ── model rows, flat — the scroll container's direct children so
        //    keyboard `scroll_to_item(active)` maps 1:1.
        let effective_models = viewed.and_then(|h| self.models.get(&h));
        let list_children: Vec<AnyElement> = if orchestrator_pane {
            let mut children: Vec<AnyElement> = vec![
                div()
                    .px(px(6.0))
                    .pt(px(4.0))
                    .pb(px(2.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child("Pick both roles — the chat then runs orchestrated")
                    .into_any_element(),
            ];
            for (ix, slot) in [
                crate::settings::orchestrator::RoleSlot::Planner,
                crate::settings::orchestrator::RoleSlot::Executor,
            ]
            .into_iter()
            .enumerate()
            {
                let role = self.orchestrator_role(&slot, cx);
                let provider = descriptors
                    .iter()
                    .find(|d| d.id == role.harness)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "Unavailable provider".to_string());
                let model = if role.model.is_empty() {
                    "Choose model".to_string()
                } else {
                    self.models
                        .get(&role.harness)
                        .and_then(|l| l.ready())
                        .and_then(|ms| ms.iter().find(|m| m.id == role.model))
                        .map(|m| m.label.clone())
                        .unwrap_or_else(|| role.model.clone())
                };
                let meta = format!("{provider} · {model}");
                let slot_click = slot.clone();
                children.push(
                    div()
                        .id(("orchestrator-role", ix))
                        .mx(px(6.0))
                        .mb(px(6.0))
                        .px(px(12.0))
                        .py(px(12.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(crate::theme::hairline(0.10))
                        .bg(crate::theme::ink(0.03))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(crate::theme::ink(0.06)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.enter_orchestrator_role(slot_click.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .size(px(30.0))
                                .flex_none()
                                .rounded(px(8.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(picker_purple(&theme).opacity(0.14))
                                .child(
                                    crate::icons::icon(slot.icon())
                                        .size(px(15.0))
                                        .text_color(picker_purple(&theme)),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(slot.label()),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted.opacity(0.8))
                                        .child(meta),
                                ),
                        )
                        .child(
                            crate::icons::icon(crate::icons::ALT_ARROW_RIGHT)
                                .size(px(13.0))
                                .flex_none()
                                .text_color(theme.text_muted.opacity(0.6)),
                        )
                        .into_any_element(),
                );
            }
            children
        } else if !rows.is_empty() {
            rows.iter()
                .enumerate()
                .map(|(ix, row)| {
                    let is_selected = Some(row.harness) == selected_harness
                        && selected_id.as_deref() == Some(row.model.id.as_str());
                    let is_active = ix == active;
                    let is_fav = self.defaults.is_favorite(row.harness, &row.model.id);
                    let (icon_path, tint) = harness_brand_icon(row.harness);
                    let label: SharedString = row.model.label.clone().into();
                    let harness_name = row.harness_name.clone();
                    let harness = row.harness;
                    let hovered_model = (row.harness, row.model.id.clone());
                    let has_traits = model_has_traits(&row.model);
                    let star_model = row.model.id.clone();
                    let mut el = div()
                        .id(("model-row", ix))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer();
                    // ONE moving highlight (t3/Base-UI combobox): hovering
                    // moves the keyboard cursor instead of painting its own
                    // wash, so hover + arrow cursor can never wear two
                    // washes at once. Selection is the distinct stronger
                    // treatment (wash + ring).
                    if is_selected {
                        el = el
                            .bg(crate::theme::card_selected_bg())
                            .shadow(crate::theme::card_selected_shadows());
                    } else if is_active {
                        el = el.bg(crate::theme::ink(0.05));
                    }
                    el = el.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            let next_preview = has_traits.then(|| hovered_model.clone());
                            let changed = this.hovered_model != next_preview;
                            this.hovered_model = next_preview;
                            this.traits_preview_hovered = false;
                            if this.active != ix || changed {
                                this.active = ix;
                                cx.notify();
                            }
                        }
                    }));
                    if let Some(model_icon) = model_provider_icon(row.provider) {
                        el = el.child(
                            crate::icons::icon(model_icon)
                                .size(px(15.0))
                                .flex_none()
                                .text_color(theme.text_muted.opacity(0.8)),
                        );
                    }
                    el = el
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.activate_model_index(ix, cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(label),
                                )
                                .child(
                                    // Harness identity subline (t3
                                    // `showProvider`) — replaces the model
                                    // description.
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            crate::icons::icon(icon_path)
                                                .size(px(11.0))
                                                .flex_none()
                                                .text_color(
                                                    tint.unwrap_or(theme.text_muted.opacity(0.7)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.0))
                                                .text_color(theme.text_muted.opacity(0.7))
                                                .child(harness_name),
                                        ),
                                ),
                        );
                    if ix < 9 {
                        el = el.child(popover::kbd_hint(&theme, &format!("⌘{}", ix + 1)));
                    }
                    // Provider section heading on the first row of each group
                    // (rails where rows are provider-sorted). Kept INSIDE this
                    // row's wrapper so the list stays one child per row and
                    // `scroll_to_item(active)` keeps its 1:1 index mapping.
                    let group_start = !searching
                        && !favorites_view
                        && !row.provider.is_empty()
                        && rows
                            .get(ix.wrapping_sub(1))
                            .is_none_or(|prev| prev.provider != row.provider);
                    el = el.child(
                        div()
                            .id(("model-star", ix))
                            .flex_none()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(crate::theme::ink(0.08)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_model_favorite(harness, &star_model, cx);
                            }))
                            .child(
                                crate::icons::icon(if is_fav {
                                    crate::icons::STAR_BOLD
                                } else {
                                    crate::icons::STAR
                                })
                                .size(px(13.0))
                                .text_color(if is_fav {
                                    theme.warning
                                } else {
                                    theme.text_muted.opacity(0.45)
                                }),
                            ),
                    );
                    if traits_preview
                        .as_ref()
                        .is_some_and(|(preview_ix, _)| *preview_ix == ix)
                    {
                        let (_, preview) = traits_preview.take().expect("preview index matched");
                        el = attach_model_traits_preview(el, preview);
                    }
                    if group_start {
                        div()
                            .flex()
                            .flex_col()
                            .child(popover::menu_heading(&theme, row.provider))
                            .child(el)
                            .into_any_element()
                    } else {
                        el.into_any_element()
                    }
                })
                .collect()
        } else if searching {
            vec![empty_list_note(&theme, "No models found")]
        } else if favorites_view {
            vec![empty_list_note(
                &theme,
                "No starred models yet — hit a row's star",
            )]
        } else {
            match effective_models {
                Some(Loadable::Error(message)) => {
                    let message = message.clone();
                    vec![self.retry_row(
                        "model-retry",
                        &message,
                        PickerKind::HarnessModel,
                        &theme,
                        cx,
                    )]
                }
                // A list that LOADED but is empty (wire-only harnesses like
                // opencode after a successful probe, or a stale catalog) is
                // a real empty state — an eternal loading skeleton made the
                // picker look frozen (user report: "opencode doesn't show
                // models, the picker seems stuck").
                Some(Loadable::Ready(models)) if models.is_empty() => {
                    vec![empty_list_note(
                        &theme,
                        "No models available for this agent",
                    )]
                }
                _ => vec![popover::skeleton_rows(
                    "model-skeleton",
                    &theme,
                    4,
                    cx.entity_id(),
                    window,
                    cx,
                )],
            }
        };

        let pane = div()
            .h(px(HEIGHT))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            // A whisper of wash lifts the pane off the rail (t3
            // `bg-muted/40` + `border-l border-border/70`).
            .bg(crate::theme::ink(0.02))
            .when(rail.is_some(), |el| {
                el.border_l_1().border_color(crate::theme::hairline(0.07))
            })
            .child(search_row)
            .child(
                div().flex_1().min_h_0().py(px(6.0)).child(
                    div()
                        .id("model-menu-scroll")
                        .size_full()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .px(px(6.0))
                        .overflow_y_scroll()
                        .track_scroll(&model_scroll)
                        .children(list_children),
                ),
            );

        div()
            .h(px(HEIGHT))
            .flex()
            .flex_row()
            .items_start()
            .children(rail)
            .child(pane)
            .into_any_element()
    }

    fn render_model_traits_preview(
        &mut self,
        harness: HarnessId,
        harness_name: SharedString,
        model: &Model,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let scroll = self.model_traits_scroll.clone();
        let content = self.render_model_traits_content(harness, harness_name, model, cx);
        let content = div()
            .id("model-traits-scroll")
            .w_full()
            .max_h(px(260.0))
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .child(content)
            .into_any_element();
        popover::popover_card(&theme)
            .id("model-traits-preview")
            .w(px(TRAITS_PANE_WIDTH + 12.0))
            .on_hover(cx.listener(|this, hovered: &bool, _, _cx| {
                this.traits_preview_hovered = *hovered;
            }))
            .child(content)
            .into_any_element()
    }

    /// The separate traits popover body: `model`'s reasoning ladder plus every
    /// advertised option as headed sections of menu ROWS — label, a
    /// "Default" badge on the section's default choice, and the trailing
    /// check on the selected row. Sections split by hairline separators.
    /// Selecting keeps the menu open for multi-adjust.
    fn render_model_traits_content(
        &mut self,
        harness: HarnessId,
        harness_name: SharedString,
        model: &Model,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let model_id = model.id.clone();
        let model_label = SharedString::from(model.label.clone());
        let levels = reasoning_slider_levels(&model.reasoning_levels);
        // Clamp the effective selection to this model's available levels.
        let current = clamp_reasoning(self.effective_reasoning(cx), &levels);
        let prefix_enabled = model.reasoning_levels.contains(&ReasoningLevel::Ultrathink)
            && self.effective_reasoning(cx) == Some(ReasoningLevel::Ultrathink);
        let selections = self.explicit_options(cx);

        let mut sections: Vec<AnyElement> = Vec::new();
        // Header names the hovered model these controls apply to.
        sections.push(
            div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .px(px(10.0))
                .pt(px(6.0))
                .pb(px(4.0))
                .border_b_1()
                .border_color(crate::theme::hairline(0.07))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(model_label),
                )
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(10.0))
                        .text_color(theme.text_muted.opacity(0.7))
                        .child(harness_name),
                )
                .into_any_element(),
        );
        if !levels.is_empty() {
            let default_level = default_reasoning(&levels);
            let current_index = current
                .or(default_level)
                .and_then(|current| levels.iter().position(|level| *level == current))
                .unwrap_or(0);
            let position = reasoning_slider_position(current_index, levels.len());
            let current_label = SharedString::from(reasoning_label(levels[current_index]));
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .pt(px(4.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .child(div().text_color(theme.text_muted).child("Reasoning"))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_color(theme.text)
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(current_label)
                                    .when(current.is_none() || current == default_level, |el| {
                                        el.child(default_badge(&theme))
                                    }),
                            ),
                    )
                    .child(
                        div().px(px(8.0)).pb(px(2.0)).child(
                            div()
                                .relative()
                                .h(px(20.0))
                                .flex()
                                .flex_row()
                                .items_stretch()
                                .child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .right_0()
                                        .top(px(7.0))
                                        .h(px(6.0))
                                        .rounded_full()
                                        .bg(theme.text_muted.opacity(0.28)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .left(relative(position))
                                        .ml(px(-7.0))
                                        .top(px(3.0))
                                        .w(px(14.0))
                                        .h(px(14.0))
                                        .rounded(px(4.0))
                                        .bg(theme.text)
                                        .border_1()
                                        .border_color(theme.text.opacity(0.12))
                                        .shadow_sm(),
                                )
                                .children(levels.iter().enumerate().map(|(ix, level)| {
                                    let level = *level;
                                    let target_model = model_id.clone();
                                    div()
                                        .id(("reasoning-stop", ix))
                                        .relative()
                                        .flex_1()
                                        .h_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.ensure_trait_target(harness, &target_model, cx);
                                            this.pick_reasoning(level, cx);
                                        }))
                                        .child(
                                            div()
                                                .w(px(1.0))
                                                .h(px(if ix == current_index { 6.0 } else { 8.0 }))
                                                .rounded_full()
                                                .bg(if ix == current_index {
                                                    theme.text.opacity(0.45)
                                                } else {
                                                    theme.text_muted.opacity(0.45)
                                                }),
                                        )
                                })),
                        ),
                    )
                    .into_any_element(),
            );
        }

        if model.reasoning_levels.contains(&ReasoningLevel::Ultrathink) {
            if !sections.is_empty() {
                sections.push(
                    div()
                        .h(px(1.0))
                        .my(px(4.0))
                        .bg(crate::theme::hairline(0.07))
                        .into_any_element(),
                );
            }
            let target_model = model_id.clone();
            let off_level = default_reasoning(&levels).unwrap_or(ReasoningLevel::High);
            sections.push(
                div()
                    .id("reasoning-ultrathink")
                    .px(px(8.0))
                    .py(px(5.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ensure_trait_target(harness, &target_model, cx);
                        this.pick_reasoning(
                            if prefix_enabled {
                                off_level
                            } else {
                                ReasoningLevel::Ultrathink
                            },
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text)
                            .child("Ultrathink"),
                    )
                    .child(crate::settings::widgets::toggle_switch(
                        &theme,
                        prefix_enabled,
                    ))
                    .into_any_element(),
            );
        }

        for (opt_ix, option) in model.options.iter().enumerate() {
            if option.id == komet_proto::REASONING_MODEL_VARIANTS {
                continue;
            }
            if sections.len() > 1 {
                // Hairline between content sections — plain (no negative
                // margins): the pane has no p-1 inset to cancel, so
                // `popover::menu_separator`'s mx(-4) would bleed past the
                // card edge.
                sections.push(
                    div()
                        .h(px(1.0))
                        .my(px(4.0))
                        .bg(crate::theme::hairline(0.07))
                        .into_any_element(),
                );
            }
            let selected_choice = selections
                .get(&option.id)
                .and_then(|v| v.as_str())
                .unwrap_or(&option.default_choice)
                .to_string();
            let option_id = option.id.clone();
            let default_choice = option.default_choice.clone();
            if let (Some(off), Some(on)) = (
                option.choices.iter().find(|choice| choice.id == "off"),
                option.choices.iter().find(|choice| choice.id == "on"),
            ) {
                let enabled = selected_choice == on.id;
                let next = if enabled {
                    off.id.clone()
                } else {
                    on.id.clone()
                };
                let is_default = next == default_choice;
                let option_id = option_id.clone();
                let target_model = model_id.clone();
                sections.push(
                    div()
                        .id(SharedString::from(format!(
                            "trait-toggle-{model_id}-{opt_ix}"
                        )))
                        .px(px(8.0))
                        .py(px(5.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ensure_trait_target(harness, &target_model, cx);
                            this.pick_option(option_id.clone(), next.clone(), is_default, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text)
                                .child(option.label.clone()),
                        )
                        .child(crate::settings::widgets::toggle_switch(&theme, enabled))
                        .into_any_element(),
                );
                continue;
            }
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0)) // same rhythm as the Reasoning section above
                    .child(popover::menu_heading(&theme, &option.label))
                    .children(
                        option
                            .choices
                            .iter()
                            .enumerate()
                            .map(|(choice_ix, choice)| {
                                let is_active = selected_choice == choice.id;
                                let choice_id = choice.id.clone();
                                let option_id = option_id.clone();
                                let target_model = model_id.clone();
                                let is_default = choice.id == default_choice;
                                let mut row = popover::menu_row(
                                    &theme,
                                    is_active,
                                    format!("trait-choice-{model_id}-{opt_ix}-{choice_ix}"),
                                    cx.entity_id(),
                                )
                                .id(SharedString::from(format!(
                                    "trait-choice-{model_id}-{opt_ix}-{choice_ix}"
                                )))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ensure_trait_target(harness, &target_model, cx);
                                    this.pick_option(
                                        option_id.clone(),
                                        choice_id.clone(),
                                        is_default,
                                        cx,
                                    );
                                }))
                                .child(SharedString::from(choice.label.clone()));
                                row = row.child(div().flex_1());
                                if is_default {
                                    row = row.child(default_badge(&theme));
                                }
                                row
                            }),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .pb(px(2.0))
            .children(sections)
            .into_any_element()
    }
}

/// Position discrete reasoning choices at the center of their equal-width
/// slider stops. A single available level stays centered.
fn reasoning_slider_position(index: usize, count: usize) -> f32 {
    if count <= 1 {
        0.5
    } else {
        (index as f32 + 0.5) / count as f32
    }
}

/// The "Default" marker beside a section's default choice: a ghost badge —
/// bare muted text, no border or fill (user request).
fn default_badge(theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .text_size(px(10.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_muted.opacity(0.6))
        .child(SharedString::from("Default"))
}

/// Brand mark + optional tint for a harness (the Claude mark keeps its brand
/// orange even on the monochrome surface; the mock harness scripts
/// Claude-flavoured runs, so it wears the Claude mark).
/// The 3px bar marking the selected rail tab (t3 ModelPickerSidebar
/// `SELECTED_INDICATOR_CLASS`, `rounded-l-full`): LEFT half-capsule only —
/// the flat right edge presses against the rail/pane border it hugs.
fn rail_indicator(tint: gpui::Hsla) -> gpui::Div {
    div()
        .absolute()
        .right(px(-4.0))
        .top(px(8.0))
        .w(px(3.0))
        .h(px(20.0))
        .rounded_tl(px(3.0))
        .rounded_bl(px(3.0))
        .bg(tint)
}

/// The picker's selection purple is separate from the indigo file-reference
/// tint. It replaces a selected rail bar that read too blue against the glass.
/// violet-400 on dark, violet-600 on light (AA against white).
fn picker_purple(theme: &Theme) -> gpui::Hsla {
    match theme.appearance {
        crate::theme::Appearance::Dark => crate::theme::oklch(0.702, 0.183, 293.541),
        crate::theme::Appearance::Light => crate::theme::oklch(0.541, 0.281, 293.009),
    }
}

/// Centered muted note filling an empty model list ("No models found").
fn empty_list_note(theme: &Theme, copy: &str) -> AnyElement {
    div()
        .px(px(8.0))
        .py(px(24.0))
        .text_size(px(12.0))
        .text_color(theme.text_muted.opacity(0.6))
        .text_center()
        .child(SharedString::from(copy.to_string()))
        .into_any_element()
}

/// Classify a model into a display provider group used for section headers in
/// the model picker.  Returns a short human-readable provider name, e.g.
/// `"Google Gemini"`, `"Anthropic"`, `"OpenAI"`.
///
/// Display labels ONLY — never served as a model list (Global Constraint:
/// no hardcoded list as success). First match wins:
/// - For Antigravity: substring on model id — `gemini` → Google Gemini,
///   `claude` → Anthropic, `gpt*`/`o1*`/`o3*` → OpenAI, else Other.
/// - For ClaudeCode / Cline / Hermes / ACP harnesses with slash ids
///   (`anthropic/claude-…`, `meta-llama/…`): the vendor slug table below.
/// - Known prefix aliases: `nous:` → Nous Research,
///   `cline-free/` or `:free` suffix → Free Models.
/// - Aggregator alias: `openrouter/…` derives the REAL vendor behind the
///   prefix (`openrouter/deepseek-v3` → DeepSeek,
///   `openrouter/anthropic/claude` → Anthropic, unknown → OpenRouter).
/// - Bare (slash-less) ids fall back to family prefixes (`gpt*` → OpenAI,
///   `gemini` → Google Gemini, `claude` → Anthropic).
/// - Codex → OpenAI, Cursor → Cursor Curated.
/// - Fallback → "Other".
pub(crate) fn model_provider(harness: HarnessId, model_id: &str) -> &'static str {
    /// Vendor slug → display label. `None` = unknown slug (caller decides
    /// between the aggregator label and "Other"). `&'static str` only.
    fn vendor_label(slug: &str) -> Option<&'static str> {
        match slug {
            "anthropic" => Some("Anthropic"),
            "openai" => Some("OpenAI"),
            "meta-llama" | "meta" => Some("Meta"),
            "google" | "gemini" => Some("Google Gemini"),
            "mistralai" | "mistral" => Some("Mistral"),
            "qwen" => Some("Qwen / Alibaba"),
            "deepseek" => Some("DeepSeek"),
            "nousresearch" | "nous" => Some("Nous Research"),
            "x-ai" | "xai" => Some("xAI"),
            "cohere" => Some("Cohere"),
            "microsoft" => Some("Microsoft"),
            "nvidia" => Some("NVIDIA"),
            "perplexity" => Some("Perplexity"),
            _ => None,
        }
    }
    let id = model_id;
    match harness {
        HarnessId::Antigravity => {
            if id.contains("gemini") {
                "Google Gemini"
            } else if id.contains("claude") {
                "Anthropic"
            } else if id.starts_with("gpt") || id.starts_with("o1") || id.starts_with("o3") {
                "OpenAI"
            } else {
                "Other"
            }
        }
        HarnessId::ClaudeCode => "Anthropic",
        HarnessId::Codex => "OpenAI",
        HarnessId::Cursor => "Cursor Curated",
        // ACP harnesses (Cline / Hermes / OpenCode): provider prefix before `/`
        _ => {
            // Free-tier shortcut
            if id.starts_with("cline-free/") || id.ends_with(":free") {
                return "Free Models";
            }
            if id.starts_with("nous:") {
                return "Nous Research";
            }
            let mut parts = id.split('/');
            let vendor = parts.next().unwrap_or("");
            // Aggregator alias — derive the real vendor behind the prefix.
            // The segment after `openrouter/` is the real vendor, but it is
            // often fused with the model name (`openrouter/deepseek-v3`):
            // try the whole slug, then its leading `-`-delimited token
            // (`deepseek-v3` → `deepseek` → DeepSeek), else stay OpenRouter.
            if vendor == "openrouter" {
                let slug = parts.next().unwrap_or("");
                if let Some(label) =
                    vendor_label(slug).or_else(|| slug.split('-').next().and_then(vendor_label))
                {
                    return label;
                }
                return "OpenRouter";
            }
            // Slash-separated `vendor/model` ids.
            if vendor != id {
                if let Some(label) = vendor_label(vendor) {
                    return label;
                }
                return "Other";
            }
            // Bare ids (no vendor prefix): well-known model-family prefixes.
            if id.starts_with("gpt")
                || id.starts_with("o1")
                || id.starts_with("o3")
                || id.starts_with("openai")
            {
                return "OpenAI";
            }
            if id.contains("gemini") {
                return "Google Gemini";
            }
            if id.contains("claude") {
                return "Anthropic";
            }
            "Other"
        }
    }
}

fn model_provider_icon(provider: &str) -> Option<&'static str> {
    match provider {
        "Anthropic" => Some(crate::icons::ANTHROPIC_MARK),
        "OpenAI" => Some(crate::icons::OPENAI_MARK),
        "Meta" => Some(crate::icons::META_MARK),
        "Google Gemini" => Some(crate::icons::GEMINI_MARK),
        "Mistral" => Some(crate::icons::MISTRAL_MARK),
        "Qwen / Alibaba" => Some(crate::icons::QWEN_MARK),
        "DeepSeek" => Some(crate::icons::DEEPSEEK_MARK),
        "Nous Research" => Some(crate::icons::HERMES_MARK),
        "xAI" => Some(crate::icons::XAI_MARK),
        "Cohere" => Some(crate::icons::COHERE_MARK),
        "Microsoft" => Some(crate::icons::MICROSOFT_AI_MARK),
        "NVIDIA" => Some(crate::icons::NVIDIA_MARK),
        "Perplexity" => Some(crate::icons::PERPLEXITY_MARK),
        "OpenRouter" => Some(crate::icons::OPENROUTER_MARK),
        "Cursor Curated" => Some(crate::icons::CURSOR_MARK),
        _ => None,
    }
}

/// Display-side model-list hygiene, mirroring the engine's discovery-side
/// fold (`models_from_session`) for catalogs served by OLDER engines (the
/// space's device may run any version): the `default` alias row drops when a
/// real row exists, an orphan `<model>[1m]` variant presents as its base id
/// with the Context Window trait pinned to 1M, and Claude rows adopt the
/// curated catalog's labels so the version number always shows ("Opus 5",
/// not the wire's terse "Opus" alias — user request). Duplicate ids and
/// duplicate visible rows with identical capabilities are collapsed.
/// Idempotent over already-clean lists. The send path recomposes the
/// advertised id from the base + trait (`pick_model_value`), so a folded pick
/// still runs.
pub(crate) fn normalize_model_rows(harness: HarnessId, models: Vec<Model>) -> Vec<Model> {
    fn strip_1m(id: &str) -> Option<&str> {
        id.strip_suffix("[1m]").or_else(|| id.strip_suffix("-1m"))
    }
    fn norm(id: &str) -> String {
        id.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
    }
    let catalog = match harness {
        HarnessId::ClaudeCode => komet_harness::claude::catalog::static_models(),
        _ => Vec::new(),
    };
    // Curated label for an id: exact normalized match, else — for bare
    // alphabetic aliases like `opus` — the first (flagship-ordered) family
    // row. Versioned foreign ids never fuzzy-match.
    let curated_label = |id: &str| -> Option<String> {
        let id_norm = norm(id);
        if let Some(row) = catalog.iter().find(|m| norm(&m.id) == id_norm) {
            return Some(row.label.clone());
        }
        (!id_norm.is_empty() && id_norm.chars().all(|c| c.is_ascii_alphabetic()))
            .then(|| catalog.iter().find(|m| norm(&m.id).contains(&id_norm)))
            .flatten()
            .map(|m| m.label.clone())
    };
    let ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
    let has_real = ids.iter().any(|id| !id.eq_ignore_ascii_case("default"));
    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_rows: Vec<Model> = Vec::new();
    models
        .into_iter()
        .filter_map(|mut model| {
            if has_real && model.id.eq_ignore_ascii_case("default") {
                return None;
            }
            if let Some(base) = strip_1m(&model.id.clone()) {
                if ids.iter().any(|other| other == base) {
                    // The bare base is listed too — the engine already gave
                    // it the Context Window trait; the variant row is noise.
                    return None;
                }
                model.id = base.to_string();
                // "Opus (1M context)" → "Opus".
                if let Some(at) = model.label.rfind(" (")
                    && model.label.ends_with(')')
                {
                    model.label.truncate(at);
                    while model.label.ends_with(' ') {
                        model.label.pop();
                    }
                }
                if !model.options.iter().any(|o| o.id == "contextWindow") {
                    model.options.push(komet_proto::ModelOption {
                        id: "contextWindow".into(),
                        label: "Context Window".into(),
                        choices: vec![
                            komet_proto::ModelOptionChoice {
                                id: "200k".into(),
                                label: "200K".into(),
                            },
                            komet_proto::ModelOptionChoice {
                                id: "1m".into(),
                                label: "1M".into(),
                            },
                        ],
                        default_choice: "1m".into(),
                    });
                }
            }
            if let Some(label) = curated_label(&model.id) {
                model.label = label;
            }
            if !seen_ids.insert(model.id.to_ascii_lowercase())
                || seen_rows.iter().any(|seen| {
                    seen.label.eq_ignore_ascii_case(&model.label)
                        && seen.reasoning_levels == model.reasoning_levels
                        && seen.options == model.options
                })
            {
                return None;
            }
            seen_rows.push(model.clone());
            Some(model)
        })
        .collect()
}

pub(crate) fn harness_brand_icon(harness: HarnessId) -> (&'static str, Option<gpui::Hsla>) {
    match harness {
        HarnessId::ClaudeCode | HarnessId::Mock => (
            crate::icons::CLAUDE_MARK,
            Some(crate::icons::claude_brand()),
        ),
        HarnessId::Codex => (crate::icons::OPENAI_MARK, None),
        HarnessId::Cursor => (crate::icons::CURSOR_MARK, None),
        // Monochrome mark, tinted by the surface like OpenAI's.
        HarnessId::Grok => (crate::icons::GROK_MARK, None),
        // Nous Research's mark (the Hermes product icon), monochrome.
        HarnessId::Hermes => (crate::icons::HERMES_MARK, None),
        // opencode's mark, monochrome like OpenAI's.
        HarnessId::Opencode => (crate::icons::OPENCODE_MARK, None),
        HarnessId::Pi => (crate::icons::PI_MARK, None),
        // Google Antigravity's mark, sourced from the LobeHub icons set
        // (lobehub.com/icons, `@lobehub/icons-static-svg`), monochrome.
        HarnessId::Antigravity => (crate::icons::ANTIGRAVITY_MARK, None),
        HarnessId::Devin => (crate::icons::DEVIN_MARK, None),
        HarnessId::Muse => (crate::icons::MUSE_MARK, Some(crate::icons::muse_brand())),
        HarnessId::Copilot => (crate::icons::COPILOT_MARK, None),
        // Cline's official brand mark (same LobeHub set), monochrome.
        HarnessId::Cline => (crate::icons::CLINE_MARK, None),
        HarnessId::Qoder => (crate::icons::QODER_MARK, None),
        HarnessId::Perch => (crate::icons::PLUG, None),
        HarnessId::CustomAcp => (crate::icons::PLUG, None),
    }
}

/// `KOMET_HARNESS=mock` (the e2e/dev rig) opts the mock harness into the UI;
/// production launches never set it, so the mock never surfaces there.
fn mock_harness_enabled() -> bool {
    std::env::var("KOMET_HARNESS")
        .ok()
        .as_deref()
        .map(str::trim)
        == Some("mock")
}

/// Production pickers AND chip resolution hide the mock harness — the
/// registry always lists it, but it must never surface in real UI (neither in
/// the picker rail nor as the eager default the chips resolve against).
/// `KOMET_HARNESS=mock` shows it; otherwise it only remains when it's
/// literally all there is (a dev build with no real harness registered).
pub fn visible_harnesses(list: &[HarnessDescriptor]) -> Vec<HarnessDescriptor> {
    visible_harnesses_impl(list, mock_harness_enabled())
}

fn visible_harnesses_impl(list: &[HarnessDescriptor], allow_mock: bool) -> Vec<HarnessDescriptor> {
    if allow_mock {
        return list.to_vec();
    }
    let real: Vec<HarnessDescriptor> = list
        .iter()
        .filter(|d| d.id != HarnessId::Mock)
        .cloned()
        .collect();
    if real.is_empty() { list.to_vec() } else { real }
}

/// What the composer actually offers: [`visible_harnesses`] narrowed to the
/// catalog device's enabled set (Settings → Providers — per-device state, so a
/// space on another device follows THAT device's toggles). The dev-rig mock
/// opt-in survives the filter, and a catalog where nothing is enabled (or
/// that predates the flag entirely and defaults empty) falls back to
/// everything visible rather than an empty rail.
pub fn offered_harnesses(list: &[HarnessDescriptor]) -> Vec<HarnessDescriptor> {
    offered_harnesses_impl(list, mock_harness_enabled())
}

fn offered_harnesses_impl(list: &[HarnessDescriptor], allow_mock: bool) -> Vec<HarnessDescriptor> {
    let visible = visible_harnesses_impl(list, allow_mock);
    let offered: Vec<HarnessDescriptor> = visible
        .iter()
        .filter(|d| {
            komet_engine::registry::descriptor_enabled(d) || (allow_mock && d.id == HarnessId::Mock)
        })
        .cloned()
        .collect();
    if offered.is_empty() { visible } else { offered }
}

/// Attach the (single) open popover overlay to its trigger chip.
fn attach_overlay(
    chip: gpui::Stateful<gpui::Div>,
    overlay: &mut Option<(PickerKind, AnyElement)>,
    kind: PickerKind,
    id: &'static str,
    closing: Option<std::time::Instant>,
) -> gpui::Stateful<gpui::Div> {
    if overlay.as_ref().is_some_and(|(k, _)| *k == kind)
        && let Some((_, element)) = overlay.take()
    {
        return chip.child(popover::anchored_menu_above(id, element, closing));
    }
    chip
}

/// [`attach_overlay`] opening DOWNWARD — the canvas target selectors sit
/// mid-screen, so their menus drop below the chips.
/// [`attach_overlay`] with the menu RIGHT-ALIGNED to the trigger —
/// right-edge triggers like the ref picker open leftward.
fn attach_overlay_end(
    chip: gpui::Stateful<gpui::Div>,
    overlay: &mut Option<(PickerKind, AnyElement)>,
    kind: PickerKind,
    id: &'static str,
    closing: Option<std::time::Instant>,
) -> gpui::Stateful<gpui::Div> {
    if overlay.as_ref().is_some_and(|(k, _)| *k == kind)
        && let Some((_, element)) = overlay.take()
    {
        return chip
            .relative()
            .child(popover::anchored_menu_above_end(id, element, closing));
    }
    chip
}

fn attach_model_traits_preview(
    row: gpui::Stateful<gpui::Div>,
    content: AnyElement,
) -> gpui::Stateful<gpui::Div> {
    row.relative().child(
        div()
            .absolute()
            .left(relative(1.0))
            .top_0()
            .size_0()
            .ml(px(8.0))
            .child(
                gpui::deferred(
                    gpui::anchored()
                        .anchor(gpui::Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.0))
                        .child(div().occlude().child(content)),
                )
                .priority(2)
                .into_any_element(),
            )
            .into_any_element(),
    )
}

impl Render for Pickers {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        // A KOMET_OPEN_PICKER popover never went through `toggle`, so claim
        // its keyboard focus here (re-claim until it sticks — the shell's
        // first-paint fallback focuses the composer after our first render).
        if self.boot_focus_pending {
            match self.open_kind() {
                Some(PickerKind::Branch) => {
                    self.search.update(cx, |input, cx| {
                        input.set_placeholder("Search refs…", cx);
                    });
                    let handle = self.search.read(cx).focus_handle(cx);
                    if handle.is_focused(window) {
                        self.boot_focus_pending = false;
                    } else {
                        window.focus(&handle, cx);
                    }
                }
                Some(_) => {
                    if self.focus.is_focused(window) {
                        self.boot_focus_pending = false;
                    } else {
                        window.focus(&self.focus, cx);
                    }
                }
                None => self.boot_focus_pending = false,
            }
        }

        // Eager-load the harness catalog + every offered harness's models so
        // the chip reads "Fable 5" (a concrete pick) before any popover
        // opens, and rail switches inside the picker are instant.
        self.ensure_harnesses(false, cx);
        self.prefetch_models(cx);
        // A popover opened data-side (KOMET_OPEN_PICKER) never went through
        // `toggle`, so kick its loads here (all ensure_* are idempotent).
        if matches!(
            self.open_kind(),
            Some(PickerKind::Branch) | Some(PickerKind::Checkout)
        ) && matches!(self.refs, Loadable::Idle)
        {
            self.ensure_refs(false, cx);
        }
        // Chip shows the model's display name alone (komet `modelText`); the
        // harness reads from the brand mark beside it. Never "Default model":
        // before the catalog lands the remembered label (or the configured id)
        // names the pick; the loaded list then resolves it to a concrete row.
        // An orchestrator pick wears the provider slot like a plain model
        // pick: the chip names the mode and its glyph, not the executor's
        // underlying model.
        let orchestrated = self.effective_orchestrator(cx).is_some();
        let model_label: SharedString = if orchestrated {
            SharedString::from("Orchestrator")
        } else {
            let loaded = self.selected_model(cx).map(|m| m.label.clone());
            let label = loaded.or_else(|| {
                let remembered = self
                    .effective_harness(cx)
                    .and_then(|h| self.defaults.model_for(h));
                match self.effective_model_id(cx) {
                    Some(id) => Some(
                        remembered
                            .filter(|m| m.id == id)
                            .map(|m| m.label.clone())
                            .or_else(|| self.defaults.label_for(id).map(str::to_string))
                            .unwrap_or_else(|| id.to_string()),
                    ),
                    None => remembered.map(|m| m.label.clone()),
                }
            });
            let label = label.map(SharedString::from).unwrap_or_default();
            // Send-path sync: the pick vanished from the live catalog — the
            // chip names it "(unavailable)" (the label survives via the
            // remembered-labels store) instead of wearing the substituted
            // default's name; the run itself carries None (harness default).
            if self.model_is_stale(cx) && !label.is_empty() {
                SharedString::from(format!("{label} (unavailable)"))
            } else {
                label
            }
        };
        let harness_icon: (&'static str, Option<gpui::Hsla>) = if orchestrated {
            (crate::icons::ORCHESTRATOR, None)
        } else {
            self.effective_harness(cx)
                .map(harness_brand_icon)
                .unwrap_or((
                    crate::icons::CLAUDE_MARK,
                    Some(crate::icons::claude_brand()),
                ))
        };
        // Render the open popover's body first (mutable borrow), then the
        // chips. Branch/Checkout render in the composer FOOTER row (see
        // `render_footer`), not here.
        let closing = self.open.closing_since();
        let mut overlay: Option<(PickerKind, AnyElement)> = match self.mounted_kind() {
            // Footer-row pickers — their popovers mount down there.
            Some(PickerKind::Branch)
            | Some(PickerKind::Checkout)
            | Some(PickerKind::Space)
            | Some(PickerKind::Device)
            | Some(PickerKind::ContextUsage) => None,
            Some(PickerKind::HarnessModel) => {
                let content = self.render_harness_model_popover(window, cx);
                Some((
                    PickerKind::HarnessModel,
                    self.popover_frame_flush(MODEL_POPOVER_WIDTH, content, cx),
                ))
            }
            // ContextUsage popover mounts on the footer's context chip.
            None => None,
        };

        let model_chip = self.trigger_chip(
            PickerKind::HarnessModel,
            model_label,
            true,
            Some(harness_icon),
            None,
            &theme,
            cx,
        );
        let left = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .gap(px(4.0))
            .child(attach_overlay(
                model_chip,
                &mut overlay,
                PickerKind::HarnessModel,
                "model-popover",
                closing,
            ));
        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(4.0));
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(Theme::SPACE_SM))
            .child(left)
            .child(right)
    }
}

/// Catalogs are scoped per device, not per space: clearing them only when the
/// target device changes avoids reloading every agent/model list on same-device
/// project switches.
fn should_clear_catalogs(loaded_device: &Option<String>, target_device: &Option<String>) -> bool {
    loaded_device != target_device
}

#[cfg(test)]
mod tests {
    use super::*;
    use komet_proto::{Model, ModelOption, ModelOptionChoice};

    #[test]
    fn catalogs_stay_warm_across_same_device_switches() {
        assert!(!should_clear_catalogs(&None, &None));
        assert!(!should_clear_catalogs(
            &Some("dev-a".into()),
            &Some("dev-a".into())
        ));
        assert!(should_clear_catalogs(&None, &Some("dev-a".into())));
        assert!(should_clear_catalogs(
            &Some("dev-a".into()),
            &Some("dev-b".into())
        ));
    }

    fn bare_model(id: &str, label: &str) -> Model {
        Model {
            id: id.into(),
            label: label.into(),
            description: None,
            reasoning_levels: Vec::new(),
            options: Vec::new(),
        }
    }

    #[test]
    fn detached_traits_preview_clicks_do_not_dismiss_the_picker() {
        // Preview stops and option rows live in a deferred overlay outside the
        // picker card's hitbox; treat presses there as inside.
        assert!(!outside_press_dismisses(true));
        assert!(outside_press_dismisses(false));
    }

    #[test]
    fn reasoning_slider_positions_follow_discrete_levels() {
        assert!((reasoning_slider_position(0, 5) - 0.1).abs() < 1e-6);
        assert!((reasoning_slider_position(2, 5) - 0.5).abs() < 1e-6);
        assert!((reasoning_slider_position(4, 5) - 0.9).abs() < 1e-6);
        assert!((reasoning_slider_position(0, 1) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn ultrathink_is_a_prefix_switch_outside_the_effort_slider() {
        let ladder = [
            ReasoningLevel::Low,
            ReasoningLevel::High,
            ReasoningLevel::Ultrathink,
        ];
        let slider = reasoning_slider_levels(&ladder);
        assert_eq!(slider, [ReasoningLevel::Low, ReasoningLevel::High]);
        assert_eq!(default_reasoning(&slider), Some(ReasoningLevel::High));
        assert!(!slider.contains(&ReasoningLevel::Ultrathink));
    }

    #[test]
    fn normalize_drops_default_alias_and_folds_orphan_1m_rows() {
        // The shape an OLDER engine serves: a `default` alias row plus
        // 1M-pinned variants with no bare base. A non-claude harness keeps
        // wire labels (no curated catalog to borrow from).
        let models = normalize_model_rows(
            HarnessId::Codex,
            vec![
                bare_model("default", "Default (recommended)"),
                bare_model("titan[1m]", "Titan (1M context)"),
                bare_model("gpt-x-9[1m]", "GPT X-9"),
                bare_model("nano", "Nano"),
            ],
        );
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["titan", "gpt-x-9", "nano"]
        );
        assert_eq!(models[0].label, "Titan");
        assert_eq!(models[1].label, "GPT X-9");
        // Folded rows pin the Context Window trait to 1M.
        assert!(
            models[0]
                .options
                .iter()
                .any(|o| o.id == "contextWindow" && o.default_choice == "1m")
        );
        assert!(models[2].options.is_empty());

        // A `default`-only list survives (nothing real to prefer).
        let only_default =
            normalize_model_rows(HarnessId::Codex, vec![bare_model("default", "Default")]);
        assert_eq!(only_default.len(), 1);

        // A base-plus-variant pair (already folded by a NEWER engine — the
        // variant never reaches us; belt-and-braces if it does): variant
        // drops, base is untouched.
        let paired = normalize_model_rows(
            HarnessId::Codex,
            vec![
                bare_model("titan-5", "Titan 5"),
                bare_model("titan-5[1m]", "Titan 5 (1M)"),
            ],
        );
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].id, "titan-5");

        // Idempotent over a clean list.
        let clean = vec![bare_model("titan-5", "Titan 5")];
        assert_eq!(normalize_model_rows(HarnessId::Codex, clean.clone()), clean);
    }

    #[test]
    fn normalize_keeps_each_devin_model_available_to_the_picker() {
        let models = normalize_model_rows(
            HarnessId::Devin,
            vec![
                bare_model("swe-1-7-medium", "SWE-1.7 Medium"),
                bare_model("adaptive", "Adaptive"),
            ],
        );
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["swe-1-7-medium", "adaptive"]
        );
        assert_eq!(
            models
                .iter()
                .map(|model| model.label.as_str())
                .collect::<Vec<_>>(),
            ["SWE-1.7 Medium", "Adaptive"]
        );
    }

    #[test]
    fn normalize_collapses_duplicate_visible_rows_with_identical_capabilities() {
        let mut distinct_model = bare_model("auto-balanced", "Auto");
        distinct_model.reasoning_levels = vec![ReasoningLevel::High];
        let models = normalize_model_rows(
            HarnessId::Copilot,
            vec![
                bare_model("auto", "Auto"),
                bare_model("AUTO", "Auto"),
                distinct_model,
            ],
        );

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["auto", "auto-balanced"]
        );
    }

    #[test]
    fn normalize_gives_claude_rows_their_versioned_catalog_labels() {
        // The real prod shape: alias values with terse names. Claude rows
        // adopt the curated labels so the version number always shows
        // (user request), exact ids included; foreign ids pass through.
        let models = normalize_model_rows(
            HarnessId::ClaudeCode,
            vec![
                bare_model("default", "Default (recommended)"),
                bare_model("opus[1m]", "Opus (1M context)"),
                bare_model("claude-fable-5[1m]", "Fable"),
                bare_model("sonnet", "Sonnet"),
                bare_model("haiku", "Haiku"),
                bare_model("claude-nova-1", "Nova 1"),
            ],
        );
        assert_eq!(
            models.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            vec!["Opus 5", "Fable 5", "Sonnet 5", "Haiku 4.5", "Nova 1"]
        );
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "claude-fable-5", "sonnet", "haiku", "claude-nova-1"]
        );
    }

    #[test]
    fn traits_summary_formats_non_defaults() {
        let model = Model {
            id: "opus".into(),
            label: "Opus".into(),
            description: None,
            reasoning_levels: vec![ReasoningLevel::Medium, ReasoningLevel::High],
            options: vec![
                ModelOption {
                    id: "context".into(),
                    label: "Context window".into(),
                    choices: vec![
                        ModelOptionChoice {
                            id: "standard".into(),
                            label: "Standard".into(),
                        },
                        ModelOptionChoice {
                            id: "1m".into(),
                            label: "1M".into(),
                        },
                    ],
                    default_choice: "standard".into(),
                },
                ModelOption {
                    id: "speed".into(),
                    label: "Speed".into(),
                    choices: vec![
                        ModelOptionChoice {
                            id: "normal".into(),
                            label: "Normal".into(),
                        },
                        ModelOptionChoice {
                            id: "fast".into(),
                            label: "Fast".into(),
                        },
                    ],
                    default_choice: "normal".into(),
                },
            ],
        };
        let mut selections = serde_json::Map::new();
        selections.insert("context".into(), serde_json::Value::String("1m".into()));
        selections.insert("speed".into(), serde_json::Value::String("fast".into()));
        assert_eq!(
            traits_summary(Some(&model), Some(ReasoningLevel::High), &selections),
            Some("High · 1M · Fast".to_string())
        );
        // All defaults: the effective choices still read on the trigger.
        assert_eq!(
            traits_summary(Some(&model), None, &serde_json::Map::new()),
            Some("Standard · Normal".to_string())
        );
        // A saved choice the option no longer offers falls back to the default
        // label rather than vanishing or echoing a stale id.
        let mut stale = serde_json::Map::new();
        stale.insert(
            "speed".into(),
            serde_json::Value::String("ludicrous".into()),
        );
        assert_eq!(
            traits_summary(Some(&model), None, &stale),
            Some("Standard · Normal".to_string())
        );
        // Reasoning shows without a model too.
        assert_eq!(
            traits_summary(
                None,
                Some(ReasoningLevel::Ultrathink),
                &serde_json::Map::new()
            ),
            Some("Ultrathink".to_string())
        );
        // Nothing to describe → "Traits" fallback upstream.
        assert_eq!(traits_summary(None, None, &serde_json::Map::new()), None);

        // Customized (bright trigger) only when something departs from its
        // default: default-choice selections and the default reasoning level
        // don't count; stale ids don't either.
        let ladder = model.reasoning_levels.clone();
        assert!(traits_customized(
            Some(&model),
            Some(ReasoningLevel::High),
            &ladder,
            &selections
        ));
        assert!(!traits_customized(
            Some(&model),
            default_reasoning(&ladder),
            &ladder,
            &serde_json::Map::new()
        ));
        let mut defaults = serde_json::Map::new();
        defaults.insert("speed".into(), serde_json::Value::String("normal".into()));
        assert!(!traits_customized(
            Some(&model),
            default_reasoning(&ladder),
            &ladder,
            &defaults
        ));
        assert!(!traits_customized(
            Some(&model),
            default_reasoning(&ladder),
            &ladder,
            &stale
        ));
        assert!(traits_customized(
            Some(&model),
            Some(ReasoningLevel::Medium),
            &ladder,
            &serde_json::Map::new()
        ));
    }

    #[test]
    fn resolved_never_sends_stale_model_id() {
        // Live catalog offers one model; the remembered pick vanished.
        let live = vec![bare_model("gemini-3.8-flash-high", "Gemini 3.8 Flash High")];
        // A vanished pick must NEVER ride the send path (not even as the
        // catalog default — that would silently switch the run to a sibling
        // model): the harness runs its own agent default instead.
        assert_eq!(sync_send_model_id(&live, Some("gemini-2.5-flash")), None);
        assert!(sync_model_is_stale(&live, Some("gemini-2.5-flash")));
        // An offered pick still sends verbatim; no pick → catalog default.
        assert_eq!(
            sync_send_model_id(&live, Some("gemini-3.8-flash-high")),
            Some("gemini-3.8-flash-high".to_string())
        );
        assert!(!sync_model_is_stale(&live, Some("gemini-3.8-flash-high")));
        assert_eq!(
            sync_send_model_id(&live, None),
            Some("gemini-3.8-flash-high".to_string())
        );
        assert!(!sync_model_is_stale(&live, None));
        // Empty catalog: nothing to send, nothing to call stale.
        assert_eq!(sync_send_model_id(&[], Some("gemini-2.5-flash")), None);
        assert!(!sync_model_is_stale(&[], Some("gemini-2.5-flash")));
    }

    #[test]
    fn resolved_wiring_never_sends_stale_model_id() {
        // Executes the exact decision `Pickers::resolved` runs for its
        // `model` field: `resolved` → `send_model` → `resolve_send_model`,
        // where both App-land steps are branch-free delegations (lookup +
        // forward). A vanished pick must NEVER ride the send path — not as
        // the stale id, not even as the catalog default (that would silently
        // switch the run to a sibling model): the harness runs its own
        // agent default instead.
        let live = vec![bare_model("gemini-3.8-flash-high", "Gemini 3.8 Flash High")];
        let loaded = Some(live.as_slice());
        assert_eq!(resolve_send_model(loaded, Some("gemini-2.5-flash")), None);
        // An offered pick still sends verbatim; no pick → catalog default.
        assert_eq!(
            resolve_send_model(loaded, Some("gemini-3.8-flash-high")),
            Some("gemini-3.8-flash-high".to_string())
        );
        assert_eq!(
            resolve_send_model(loaded, None),
            Some("gemini-3.8-flash-high".to_string())
        );
        // Catalog not loaded yet → None (harness default), never stale.
        assert_eq!(resolve_send_model(None, Some("gemini-2.5-flash")), None);
        assert_eq!(resolve_send_model(None, None), None);
        // Empty catalog → None, not stale.
        let empty: &[Model] = &[];
        assert_eq!(
            resolve_send_model(Some(empty), Some("gemini-2.5-flash")),
            None
        );
        assert_eq!(resolve_send_model(Some(empty), None), None);
    }

    #[test]
    fn resolved_chat_config_requires_harness() {
        let mut resolved = ResolvedRunConfig::default();
        assert!(resolved.chat_config(SandboxLevel::ReadOnly).is_none());
        resolved.harness = Some(HarnessId::ClaudeCode);
        resolved.model = Some("opus".into());
        resolved.reasoning = Some(ReasoningLevel::High);
        let config = resolved
            .chat_config(SandboxLevel::ReadOnly)
            .expect("harness set");
        assert_eq!(config.harness, HarnessId::ClaudeCode);
        assert_eq!(config.model.as_deref(), Some("opus"));
        // The chosen level is saved as given, not replaced by WorkspaceWrite.
        assert_eq!(config.sandbox, SandboxLevel::ReadOnly);
        assert!(config.mcp_server_ids.is_empty());
    }

    #[test]
    fn default_model_is_first_catalog_row() {
        let models = vec![
            Model {
                id: "flagship".into(),
                label: "Flagship".into(),
                description: None,
                reasoning_levels: vec![],
                options: vec![],
            },
            Model {
                id: "fast".into(),
                label: "Fast".into(),
                description: None,
                reasoning_levels: vec![],
                options: vec![],
            },
        ];
        assert_eq!(default_model(&models).map(|m| &*m.id), Some("flagship"));
        assert!(default_model(&[]).is_none());
    }

    #[test]
    fn default_reasoning_prefers_high_then_medium() {
        use ReasoningLevel::*;
        // Recommended default is High (user-corrected), even on full ladders.
        assert_eq!(
            default_reasoning(&[Low, Medium, High, XHigh, Max, Ultracode, Ultrathink]),
            Some(High)
        );
        assert_eq!(default_reasoning(&[Low, Medium, High, Max]), Some(High));
        // No High: Medium.
        assert_eq!(default_reasoning(&[Minimal, Low, Medium]), Some(Medium));
        // Neither offered: first entry.
        assert_eq!(default_reasoning(&[Minimal, Low]), Some(Minimal));
        // Ladder-less model (Haiku): no reasoning at all — and a leftover
        // High from another model must not survive (that became --effort).
        assert_eq!(default_reasoning(&[]), None);
        assert_eq!(clamp_reasoning(Some(High), &[]), None);
    }

    #[test]
    fn clamp_reasoning_keeps_offered_levels_and_heals_foreign_ones() {
        use ReasoningLevel::*;
        let ladder = [Low, Medium, High, Max];
        // A pick the ladder offers survives.
        assert_eq!(clamp_reasoning(Some(Max), &ladder), Some(Max));
        // A remembered level the new model doesn't offer heals to its default.
        assert_eq!(clamp_reasoning(Some(XHigh), &ladder), Some(High));
        // No pick at all resolves to the concrete default too.
        assert_eq!(clamp_reasoning(None, &ladder), Some(High));
        assert_eq!(clamp_reasoning(Some(High), &[]), None);
    }

    #[test]
    fn mock_harness_hidden_unless_alone() {
        let descriptor = |id: HarnessId, name: &str| HarnessDescriptor {
            id,
            name: name.into(),
            supports_steering: true,
            steering_mode: komet_proto::SteeringMode::StepBoundary,
            reasoning_levels: vec![],
            installed: true,
            enabled: None,
            surface: komet_proto::HarnessInteractionSurface::default(),
            capabilities: Default::default(),
        };
        let mixed = vec![
            descriptor(HarnessId::Mock, "Mock"),
            descriptor(HarnessId::ClaudeCode, "Claude Code"),
        ];
        // Env-independent core: mock hidden in production…
        let visible = visible_harnesses_impl(&mixed, false);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, HarnessId::ClaudeCode);
        let only_mock = vec![descriptor(HarnessId::Mock, "Mock")];
        assert_eq!(visible_harnesses_impl(&only_mock, false).len(), 1);
        // …and opted back in by KOMET_HARNESS=mock (the e2e rig).
        assert_eq!(visible_harnesses_impl(&mixed, true).len(), 2);
        assert_eq!(visible_harnesses_impl(&mixed, true)[0].id, HarnessId::Mock);
    }

    #[test]
    fn offered_harnesses_follow_the_catalog_enabled_flags() {
        let descriptor = |id: HarnessId, name: &str, enabled: Option<bool>| HarnessDescriptor {
            id,
            name: name.into(),
            supports_steering: true,
            steering_mode: komet_proto::SteeringMode::StepBoundary,
            reasoning_levels: vec![],
            installed: true,
            enabled,
            surface: komet_proto::HarnessInteractionSurface::default(),
            capabilities: Default::default(),
        };
        let catalog = |claude: Option<bool>, codex: Option<bool>, grok: Option<bool>| {
            vec![
                descriptor(HarnessId::Mock, "Mock", Some(false)),
                descriptor(HarnessId::ClaudeCode, "Claude Code", claude),
                descriptor(HarnessId::Codex, "Codex", codex),
                descriptor(HarnessId::Grok, "Grok", grok),
            ]
        };
        // A catalog from an engine predating the flag (all None) falls back
        // to default-set membership: Claude Code + Codex only.
        let offered = offered_harnesses_impl(&catalog(None, None, None), false);
        assert_eq!(
            offered.iter().map(|d| d.id).collect::<Vec<_>>(),
            vec![HarnessId::ClaudeCode, HarnessId::Codex]
        );
        // The device's flags win: Grok on, Codex off; catalog order holds.
        let offered = offered_harnesses_impl(&catalog(Some(true), Some(false), Some(true)), false);
        assert_eq!(
            offered.iter().map(|d| d.id).collect::<Vec<_>>(),
            vec![HarnessId::ClaudeCode, HarnessId::Grok]
        );
        // The dev-rig mock opt-in survives the enabled filter.
        let offered = offered_harnesses_impl(&catalog(Some(true), Some(false), None), true);
        assert_eq!(
            offered.iter().map(|d| d.id).collect::<Vec<_>>(),
            vec![HarnessId::Mock, HarnessId::ClaudeCode]
        );
        // Nothing enabled falls back to the visible list, not an empty rail.
        let offered =
            offered_harnesses_impl(&catalog(Some(false), Some(false), Some(false)), false);
        assert_eq!(offered.len(), 3);
    }

    #[test]
    fn model_provider_groups_antigravity_hermes_cline_opencode() {
        assert_eq!(
            model_provider(HarnessId::Antigravity, "gemini-3.8-flash-high"),
            "Google Gemini"
        );
        assert_eq!(
            model_provider(HarnessId::Antigravity, "claude-sonnet-4-6"),
            "Anthropic"
        );
        assert_eq!(
            model_provider(HarnessId::Antigravity, "gpt-oss-120b-medium"),
            "OpenAI"
        );
        assert_eq!(
            model_provider(HarnessId::Hermes, "nous:hermes-4-405b"),
            "Nous Research"
        );
        assert_eq!(
            model_provider(HarnessId::Opencode, "openrouter/deepseek-v3"),
            "DeepSeek"
        );
        assert_eq!(
            model_provider(HarnessId::Cline, "cline-free/deepseek-v3:free"),
            "Free Models"
        );
    }

    #[test]
    fn model_provider_icons_cover_supported_brands_without_guessing_unknowns() {
        for provider in [
            "Anthropic",
            "OpenAI",
            "Meta",
            "Google Gemini",
            "Mistral",
            "Qwen / Alibaba",
            "DeepSeek",
            "Nous Research",
            "xAI",
            "Cohere",
            "Microsoft",
            "NVIDIA",
            "Perplexity",
            "OpenRouter",
            "Cursor Curated",
        ] {
            assert!(
                model_provider_icon(provider).is_some(),
                "missing icon for {provider}"
            );
        }
        assert_eq!(model_provider_icon("Free Models"), None);
        assert_eq!(model_provider_icon("Other"), None);
    }

    #[test]
    fn model_provider_derives_vendor_behind_openrouter_and_acp_aliases() {
        // Aggregator alias derives the real vendor; unknown stays OpenRouter.
        assert_eq!(
            model_provider(HarnessId::Opencode, "openrouter/anthropic/claude"),
            "Anthropic"
        );
        assert_eq!(
            model_provider(HarnessId::Opencode, "openrouter/unknown-vendor-x"),
            "OpenRouter"
        );
        // ACP vendor aliases.
        assert_eq!(
            model_provider(HarnessId::Hermes, "nousresearch/hermes-4"),
            "Nous Research"
        );
        assert_eq!(model_provider(HarnessId::Cline, "xai/grok-4"), "xAI");
        assert_eq!(model_provider(HarnessId::Cline, "x-ai/grok-4"), "xAI");
        assert_eq!(
            model_provider(HarnessId::Opencode, "google/gemini-3-flash"),
            "Google Gemini"
        );
        assert_eq!(
            model_provider(HarnessId::Opencode, "gemini/gemini-3-flash"),
            "Google Gemini"
        );
        // Bare (slash-less) family prefixes.
        assert_eq!(model_provider(HarnessId::Opencode, "gpt-4o"), "OpenAI");
        assert_eq!(model_provider(HarnessId::Opencode, "o3-mini"), "OpenAI");
        assert_eq!(
            model_provider(HarnessId::Opencode, "gemini-2.5-flash"),
            "Google Gemini"
        );
        assert_eq!(
            model_provider(HarnessId::Opencode, "claude-sonnet-4"),
            "Anthropic"
        );
        // Unknown stays Other — never a fabricated vendor label.
        assert_eq!(
            model_provider(HarnessId::Opencode, "some-vendor/model-x"),
            "Other"
        );
    }
}
