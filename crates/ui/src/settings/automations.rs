//! Local-engine Automations: create manual automations and dispatch runs to local projects.

use gpui::{
    Context, Entity, EventEmitter, Focusable, Render, SharedString, Subscription, Task, Window,
    div, prelude::*, px,
};
use komet_proto::automation::{
    Automation, AutomationMode, AutomationRun, AutomationRunStatus, AutomationTarget,
    AutomationTrigger,
};
use komet_proto::{HarnessId, Model, Space};
use komet_rpc::methods;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::popover;
use crate::state::AppState;
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutomationTemplate {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub instructions: &'static str,
}

pub enum AutomationsEvent {
    OpenSession(String),
}

pub const AUTOMATION_TEMPLATES: [AutomationTemplate; 3] = [
    AutomationTemplate {
        id: "project-summary",
        name: "Project overview",
        description: "Summarize recent changes and call out the most important next steps.",
        instructions: "Review this project and summarize recent changes, current risks, and the three most useful next steps. Do not modify files.",
    },
    AutomationTemplate {
        id: "issue-triage",
        name: "Issue triage",
        description: "Review the project’s open work and suggest a useful order of attack.",
        instructions: "Inspect the project context and identify the most important outstanding work. Group findings by priority, explain the evidence, and suggest a practical order of attack. Do not modify files.",
    },
    AutomationTemplate {
        id: "bug-sweep",
        name: "Bug sweep",
        description: "Look for concrete, reproducible bugs and explain how to verify them.",
        instructions: "Inspect the codebase for concrete, reproducible bugs. Report each finding with its location, why it is a bug, and a minimal reproduction or verification step. Do not modify files.",
    },
];

fn template_icon(id: &str) -> &'static str {
    match id {
        "issue-triage" => crate::icons::CHECKLIST,
        "bug-sweep" => crate::icons::DANGER_TRIANGLE,
        _ => crate::icons::DOCUMENT,
    }
}

fn automation_dropdown_height(item_count: usize) -> f32 {
    (item_count.max(1) as f32 * 34.0).min(238.0)
}

fn automation_dropdown_surface(theme: &Theme) -> gpui::Hsla {
    let mut surface = theme.surface_overlay;
    surface.a = 1.0;
    surface
}

pub fn automation_form_valid(name: &str, instructions: &str, targets: &[String]) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= komet_proto::automation::AUTOMATION_NAME_MAX_CHARS
        && !instructions.trim().is_empty()
        && instructions.chars().count()
            <= komet_proto::automation::AUTOMATION_INSTRUCTIONS_MAX_CHARS
        && targets.len() == 1
        && !targets[0].trim().is_empty()
}

fn select_automation_project(selected: &mut Vec<String>, project_id: String) {
    selected.clear();
    selected.push(project_id);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerChoice {
    Manual,
    Once,
    Recurring,
    SessionCompleted,
    ProjectFilesChanged,
}

fn build_trigger(
    choice: TriggerChoice,
    once_at_utc: &str,
    timezone: &str,
    cadence: komet_proto::automation::RecurrenceCadence,
    debounce_seconds: &str,
) -> Result<AutomationTrigger, &'static str> {
    use chrono::{NaiveDateTime, TimeZone, Utc};
    use komet_proto::automation::AutomationEventKind;

    let trigger = match choice {
        TriggerChoice::Manual => AutomationTrigger::Manual,
        TriggerChoice::Once => {
            let local = NaiveDateTime::parse_from_str(once_at_utc.trim(), "%Y-%m-%d %H:%M")
                .map_err(|_| "Enter a valid date and time as YYYY-MM-DD HH:MM (UTC).")?;
            AutomationTrigger::Once {
                at: Utc.from_utc_datetime(&local),
            }
        }
        TriggerChoice::Recurring => AutomationTrigger::Recurring {
            cadence,
            timezone: timezone.trim().to_string(),
        },
        TriggerChoice::SessionCompleted | TriggerChoice::ProjectFilesChanged => {
            let seconds = debounce_seconds
                .trim()
                .parse::<u32>()
                .map_err(|_| "Debounce must be a number between 0 and 86400 seconds.")?;
            AutomationTrigger::Event {
                kind: if choice == TriggerChoice::SessionCompleted {
                    AutomationEventKind::SessionCompleted
                } else {
                    AutomationEventKind::ProjectFilesChanged
                },
                debounce_seconds: seconds,
                space_ids: Vec::new(),
            }
        }
    };
    trigger.validate().map_err(
        |_| "The trigger settings are invalid. Check the timezone, cadence, and debounce.",
    )?;
    Ok(trigger)
}

pub fn mode_label(mode: AutomationMode) -> &'static str {
    match mode {
        AutomationMode::ReadOnly => "Read-only",
        AutomationMode::Edit => "Can edit",
    }
}

fn cadence_label(cadence: komet_proto::automation::RecurrenceCadence) -> &'static str {
    match cadence {
        komet_proto::automation::RecurrenceCadence::EveryHours(1) => "Every hour",
        komet_proto::automation::RecurrenceCadence::EveryHours(6) => "Every 6 hours",
        komet_proto::automation::RecurrenceCadence::EveryHours(12) => "Every 12 hours",
        komet_proto::automation::RecurrenceCadence::EveryHours(_) => "Every 24 hours",
        komet_proto::automation::RecurrenceCadence::Daily { .. } => "Daily",
        komet_proto::automation::RecurrenceCadence::Weekly { .. } => "Weekly",
    }
}

fn next_model_id(models: &[Model], current: Option<&str>) -> Option<String> {
    if models.is_empty() {
        return None;
    }
    let current_index = current
        .and_then(|selected| models.iter().position(|model| model.id == selected))
        .map(|index| index + 1)
        .unwrap_or(0);
    let next_index = (current_index + 1) % (models.len() + 1);
    next_index
        .checked_sub(1)
        .and_then(|index| models.get(index))
        .map(|model| model.id.clone())
}

fn trigger_summary(trigger: &AutomationTrigger) -> String {
    match trigger {
        AutomationTrigger::Manual => "Manual · on demand".into(),
        AutomationTrigger::Once { at } => format!("Once · {} UTC", at.format("%Y-%m-%d %H:%M")),
        AutomationTrigger::Recurring { cadence, timezone } => {
            format!("Recurring · {} · {timezone}", cadence_label(*cadence))
        }
        AutomationTrigger::Event {
            kind,
            debounce_seconds,
            ..
        } => {
            let event = match kind {
                komet_proto::automation::AutomationEventKind::SessionCompleted => {
                    "session completed"
                }
                komet_proto::automation::AutomationEventKind::ProjectFilesChanged => {
                    "project files change"
                }
            };
            format!("On {event} · coalesce {debounce_seconds}s")
        }
    }
}

fn trigger_label(choice: TriggerChoice) -> &'static str {
    match choice {
        TriggerChoice::Manual => "Manual · on demand",
        TriggerChoice::Once => "Once · at a specific time",
        TriggerChoice::Recurring => "Recurring · every few hours",
        TriggerChoice::SessionCompleted => "When a session completes",
        TriggerChoice::ProjectFilesChanged => "When project files change",
    }
}

fn mode_description(mode: AutomationMode) -> &'static str {
    match mode {
        AutomationMode::ReadOnly => "Runs unattended · no file changes",
        AutomationMode::Edit => "Runs unattended · edits land in a new worktree branch",
    }
}

fn target_status_label(status: komet_proto::automation::AutomationTargetRunStatus) -> &'static str {
    use komet_proto::automation::AutomationTargetRunStatus as Status;
    match status {
        Status::Scheduled => "Queued",
        Status::Running => "Running",
        Status::Waiting => "Waiting for environment",
        Status::NeedsAttention => "Needs your input",
        Status::Succeeded => "Succeeded",
        Status::Failed => "Failed",
        Status::Interrupted => "Interrupted",
        Status::Missed => "Missed",
        Status::Unavailable => "Unavailable",
        Status::Cancelled => "Cancelled",
    }
}

pub fn run_status_label(status: AutomationRunStatus) -> &'static str {
    match status {
        AutomationRunStatus::Scheduled => "Queued",
        AutomationRunStatus::Running => "Running",
        AutomationRunStatus::Waiting => "Waiting for environment",
        AutomationRunStatus::NeedsAttention => "Needs your input",
        AutomationRunStatus::Succeeded => "Succeeded",
        AutomationRunStatus::Failed => "Failed",
        AutomationRunStatus::Interrupted => "Interrupted",
        AutomationRunStatus::Missed => "Missed",
        AutomationRunStatus::Paused => "Paused",
    }
}

fn run_summary(run: &AutomationRun) -> String {
    let mut summary = format!("Last run · {}", run_status_label(run.status));
    // Surface the first failure reason so the card explains itself.
    if !matches!(
        run.status,
        AutomationRunStatus::Succeeded | AutomationRunStatus::Running
    ) && let Some(detail) = run.targets.iter().find_map(|t| t.detail.as_deref())
    {
        summary.push_str(" — ");
        summary.extend(detail.chars().take(120));
    }
    summary
}

pub struct AutomationsPage {
    state: Entity<AppState>,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
    loading: bool,
    error: Option<SharedString>,
    task: Option<Task<()>>,
    name_input: Entity<ComposerInput>,
    instructions_input: Entity<ComposerInput>,
    once_input: Entity<ComposerInput>,
    timezone_input: Entity<ComposerInput>,
    debounce_input: Entity<ComposerInput>,
    prompt_input: Entity<ComposerInput>,
    _prompt_events: Subscription,
    projects: Vec<Space>,
    selected_targets: Vec<String>,
    project_menu_open: bool,
    agent_menu_open: bool,
    harnesses: Vec<HarnessId>,
    harness: Option<HarnessId>,
    models: Vec<Model>,
    model: Option<String>,
    form_open: bool,
    mode: AutomationMode,
    trigger_choice: TriggerChoice,
    cadence: komet_proto::automation::RecurrenceCadence,
    editing_id: Option<String>,
    runs_watch: Option<Task<()>>,
    selected_automation: Option<String>,
}

impl EventEmitter<AutomationsEvent> for AutomationsPage {}

impl AutomationsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| ComposerInput::new("e.g. Morning project review", cx));
        let instructions_input =
            cx.new(|cx| ComposerInput::new("Describe what you want the agent to do", cx));
        let once_input = cx.new(|cx| ComposerInput::new("YYYY-MM-DD HH:MM (UTC)", cx));
        let timezone_input = cx.new(|cx| ComposerInput::new("IANA timezone", cx));
        let debounce_input = cx.new(|cx| ComposerInput::new("Seconds", cx));
        let prompt_input = cx.new(|cx| {
            let mut input = ComposerInput::new("Or type what you want your automation to do", cx);
            input.set_single_line(true, cx);
            input
        });
        let prompt_events = cx.subscribe(
            &prompt_input,
            |this: &mut Self, _, event: &ComposerInputEvent, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.submit_prompt(cx);
                }
            },
        );
        Self {
            state,
            automations: Vec::new(),
            runs: Vec::new(),
            loading: false,
            error: None,
            task: None,
            name_input,
            instructions_input,
            once_input,
            timezone_input,
            debounce_input,
            prompt_input,
            _prompt_events: prompt_events,
            projects: Vec::new(),
            selected_targets: Vec::new(),
            project_menu_open: false,
            agent_menu_open: false,
            harnesses: Vec::new(),
            harness: None,
            models: Vec::new(),
            model: None,
            form_open: false,
            mode: AutomationMode::ReadOnly,
            trigger_choice: TriggerChoice::Manual,
            cadence: komet_proto::automation::RecurrenceCadence::EveryHours(24),
            editing_id: None,
            runs_watch: None,
            selected_automation: None,
        }
    }

    fn use_template(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if let Some(template) = AUTOMATION_TEMPLATES
            .iter()
            .find(|template| template.id == id)
        {
            self.name_input
                .update(cx, |input, cx| input.set_text(template.name, cx));
            self.instructions_input
                .update(cx, |input, cx| input.set_text(template.instructions, cx));
            self.selected_targets.clear();
            self.mode = AutomationMode::ReadOnly;
            self.trigger_choice = TriggerChoice::Manual;
        }
        self.editing_id = None;
        self.form_open = true;
        self.error = None;
        cx.notify();
    }

    fn open_edit(&mut self, automation_id: &str, cx: &mut Context<Self>) {
        let Some(automation) = self
            .automations
            .iter()
            .find(|automation| automation.id == automation_id)
            .cloned()
        else {
            self.error = Some("This automation is no longer available.".into());
            cx.notify();
            return;
        };
        self.name_input
            .update(cx, |input, cx| input.set_text(automation.name.clone(), cx));
        self.instructions_input.update(cx, |input, cx| {
            input.set_text(automation.instructions.clone(), cx)
        });
        self.harness = Some(automation.harness);
        self.model = automation.model.clone();
        self.load_models(cx);
        self.selected_targets = automation
            .targets
            .iter()
            .filter(|target| target.environment_id == "local")
            .map(|target| target.space_id.clone())
            .take(1)
            .collect();
        self.mode = automation.mode;
        match &automation.trigger {
            AutomationTrigger::Manual => self.trigger_choice = TriggerChoice::Manual,
            AutomationTrigger::Once { at } => {
                self.trigger_choice = TriggerChoice::Once;
                self.once_input.update(cx, |input, cx| {
                    input.set_text(at.format("%Y-%m-%d %H:%M").to_string(), cx)
                });
            }
            AutomationTrigger::Recurring { cadence, timezone } => {
                self.trigger_choice = TriggerChoice::Recurring;
                self.cadence = *cadence;
                self.timezone_input
                    .update(cx, |input, cx| input.set_text(timezone.clone(), cx));
            }
            AutomationTrigger::Event {
                kind,
                debounce_seconds,
                ..
            } => {
                self.trigger_choice = match kind {
                    komet_proto::automation::AutomationEventKind::SessionCompleted => {
                        TriggerChoice::SessionCompleted
                    }
                    komet_proto::automation::AutomationEventKind::ProjectFilesChanged => {
                        TriggerChoice::ProjectFilesChanged
                    }
                };
                self.debounce_input.update(cx, |input, cx| {
                    input.set_text(debounce_seconds.to_string(), cx)
                });
            }
        }
        self.editing_id = Some(automation.id);
        self.form_open = true;
        self.error = None;
        cx.notify();
    }

    fn open_create(&mut self, cx: &mut Context<Self>) {
        self.name_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.instructions_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.selected_targets.clear();
        self.project_menu_open = false;
        self.agent_menu_open = false;
        self.model = None;
        self.mode = AutomationMode::ReadOnly;
        self.trigger_choice = TriggerChoice::Manual;
        self.editing_id = None;
        self.cadence = komet_proto::automation::RecurrenceCadence::EveryHours(24);
        let tomorrow = (chrono::Utc::now() + chrono::Duration::days(1))
            .format("%Y-%m-%d %H:%M")
            .to_string();
        self.once_input
            .update(cx, |input, cx| input.set_text(tomorrow, cx));
        self.timezone_input
            .update(cx, |input, cx| input.set_text("UTC", cx));
        self.debounce_input
            .update(cx, |input, cx| input.set_text("5", cx));
        self.form_open = true;
        self.error = None;
        cx.notify();
    }

    /// Bottom composer: the typed description becomes the automation
    /// instructions and the create form opens for the remaining choices.
    fn submit_prompt(&mut self, cx: &mut Context<Self>) {
        let text = self.prompt_input.read(cx).text().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.open_create(cx);
        let name = text
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(48)
            .collect::<String>();
        self.name_input.update(cx, |input, cx| {
            input.set_text(if name.is_empty() { "Automation" } else { &name }, cx)
        });
        self.instructions_input
            .update(cx, |input, cx| input.set_text(text, cx));
        self.prompt_input
            .update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
    }

    fn save_new(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let name = self.name_input.read(cx).text().trim().to_string();
        let instructions = self.instructions_input.read(cx).text().trim().to_string();
        if !automation_form_valid(&name, &instructions, &self.selected_targets) {
            self.error =
                Some("Enter a name and instructions, then choose one local project.".into());
            cx.notify();
            return;
        }
        let Some(harness) = self.harness else {
            self.error =
                Some("No installed and enabled agent harness is available on this engine.".into());
            cx.notify();
            return;
        };
        if let Some(model) = self.model.as_ref()
            && !self.models.iter().any(|available| &available.id == model)
        {
            self.error = Some(
                "The selected model is no longer available. Choose another model or Default."
                    .into(),
            );
            cx.notify();
            return;
        }
        let trigger = match build_trigger(
            self.trigger_choice,
            self.once_input.read(cx).text(),
            self.timezone_input.read(cx).text(),
            self.cadence,
            self.debounce_input.read(cx).text(),
        ) {
            Ok(trigger) => trigger,
            Err(message) => {
                self.error = Some(message.into());
                cx.notify();
                return;
            }
        };
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        let existing = self.editing_id.as_deref().and_then(|id| {
            self.automations
                .iter()
                .find(|automation| automation.id == id)
        });
        let automation = Automation {
            id: existing
                .map(|automation| automation.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            version: existing.map(|automation| automation.version).unwrap_or(1),
            name,
            instructions,
            owner_environment_id: "local".to_string(),
            harness,
            model: self.model.clone(),
            targets: self
                .selected_targets
                .iter()
                .map(|space_id| AutomationTarget {
                    environment_id: "local".to_string(),
                    space_id: space_id.clone(),
                })
                .collect(),
            trigger,
            mode: self.mode,
            enabled: existing
                .map(|automation| automation.enabled)
                .unwrap_or(true),
            schedule_start_at: existing.and_then(|automation| automation.schedule_start_at),
        };
        self.error = None;
        self.loading = true;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<Automation>(
                    methods::SAVE_AUTOMATION,
                    serde_json::json!({"automation": automation}),
                )
                .await;
            this.update(cx, |page, cx| {
                page.loading = false;
                match result {
                    Ok(saved) => {
                        if let Some(existing) =
                            page.automations.iter_mut().find(|item| item.id == saved.id)
                        {
                            *existing = saved;
                        } else {
                            page.automations.insert(0, saved);
                        }
                        page.form_open = false;
                        page.editing_id = None;
                        page.name_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        page.instructions_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        page.selected_targets.clear();
                    }
                    Err(error) => {
                        page.error = Some(format!("Could not save automation: {error}").into())
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn set_enabled(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        self.loading = true;
        self.error = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<Automation>(
                    methods::SET_AUTOMATION_ENABLED,
                    serde_json::json!({"id": id, "enabled": enabled}),
                )
                .await;
            this.update(cx, |page, cx| {
                page.loading = false;
                match result {
                    Ok(updated) => {
                        if let Some(current) = page
                            .automations
                            .iter_mut()
                            .find(|item| item.id == updated.id)
                        {
                            *current = updated;
                        }
                    }
                    Err(error) => {
                        page.error = Some(format!("Could not update automation: {error}").into())
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn run_now(&mut self, id: String, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        self.error = None;
        self.loading = true;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<AutomationRun>(
                    methods::RUN_AUTOMATION_NOW,
                    serde_json::json!({"id": id}),
                )
                .await;
            this.update(cx, |page, cx| {
                page.loading = false;
                match result {
                    Ok(run) => {
                        page.runs.retain(|existing| existing.id != run.id);
                        page.runs.insert(0, run);
                    }
                    Err(error) => {
                        page.error = Some(format!("Could not start automation: {error}").into())
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_models(&mut self, cx: &mut Context<Self>) {
        let (Some(harness), Some(engine)) =
            (self.harness, self.state.read(cx).local_engine().cloned())
        else {
            self.models.clear();
            return;
        };
        self.models.clear();
        let selected_model = self.model.clone();
        cx.spawn(async move |this, cx| {
            let models: Result<Vec<Model>, _> = engine
                .client()
                .call_as(
                    methods::LIST_MODELS,
                    serde_json::json!({ "harness": harness }),
                )
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.harness == Some(harness)
                    && let Ok(models) = models
                {
                    page.models = models;
                    page.model = selected_model;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        let spaces: Vec<Space> = {
            let state = self.state.read(cx);
            let local_device_id = state.local_device_id.clone();
            state
                .spaces
                .iter()
                .filter(|space| local_device_id.as_deref() == Some(space.device_id.as_str()))
                .cloned()
                .collect()
        };
        self.loading = true;
        self.error = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let automations: Vec<Automation> = engine
                    .client()
                    .call_as(methods::LIST_AUTOMATIONS, serde_json::Value::Null)
                    .await?;
                let runs: Vec<AutomationRun> = engine
                    .client()
                    .call_as(
                        methods::LIST_AUTOMATION_RUNS,
                        serde_json::json!({"limit": 100}),
                    )
                    .await?;
                let descriptors: Vec<serde_json::Value> = engine
                    .client()
                    .call_as(methods::LIST_HARNESSES, serde_json::Value::Null)
                    .await?;
                Ok::<_, komet_rpc::RpcError>((automations, runs, descriptors))
            }
            .await;
            this.update(cx, |page, cx| {
                page.loading = false;
                match result {
                    Ok((automations, runs, descriptors)) => {
                        page.automations = automations;
                        page.runs = runs;
                        page.projects = spaces;
                        page.harnesses = descriptors
                            .iter()
                            .filter_map(|entry| {
                                let id =
                                    entry.get("id")?.as_str().and_then(HarnessId::from_slug)?;
                                let installed = entry
                                    .get("installed")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(true);
                                let enabled = entry
                                    .get("enabled")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(matches!(
                                        id,
                                        HarnessId::ClaudeCode | HarnessId::Codex
                                    ));
                                (installed && enabled).then_some(id)
                            })
                            .collect();
                        if page
                            .harness
                            .is_none_or(|harness| !page.harnesses.contains(&harness))
                        {
                            page.harness = page.harnesses.first().copied();
                        }
                        page.load_models(cx);
                    }
                    Err(err) => {
                        page.error = Some(format!("Could not load automations: {err}").into())
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub fn on_shown(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
        self.watch_runs(cx);
    }

    /// Live run status: the engine re-sends every run on each transition.
    fn watch_runs(&mut self, cx: &mut Context<Self>) {
        if self.runs_watch.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            return;
        };
        self.runs_watch = Some(cx.spawn(async move |this, cx| {
            const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
            loop {
                if let Ok(mut rx) = engine
                    .client()
                    .subscribe(methods::WATCH_AUTOMATION_RUNS, serde_json::json!({}))
                    .await
                {
                    while let Some(value) = rx.recv().await {
                        let Ok(mut runs) = serde_json::from_value::<Vec<AutomationRun>>(value)
                        else {
                            continue;
                        };
                        runs.truncate(100);
                        if this
                            .update(cx, |page, cx| {
                                page.runs = runs;
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                if this.update(cx, |_, _| {}).is_err() {
                    return;
                }
                cx.background_executor().timer(RETRY_DELAY).await;
            }
        }));
    }

    fn render_form(
        &mut self,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.form_open {
            return None;
        }
        let theme = Theme::of(cx).clone();
        let name = self.name_input.clone();
        let instructions = self.instructions_input.clone();
        let mut card = popover::dialog_card(&theme)
            .w(px(620.0))
            .child(popover::dialog_title(
                &theme,
                if self.editing_id.is_some() {
                    "Edit automation"
                } else {
                    "New automation"
                },
            ))
            .child(
                div()
                    .mt(px(12.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("Name"),
            )
            .child(
                div()
                    .mt(px(5.0))
                    .child(popover::dialog_field(name.into_any_element())),
            );
        let harness_name = self
            .harness
            .map(|harness| harness.display_name())
            .unwrap_or("No agent available");
        let selected_project_name = self
            .selected_targets
            .first()
            .and_then(|selected| self.projects.iter().find(|space| &space.id == selected))
            .map(|space| space.display_name().to_string())
            .unwrap_or_else(|| {
                if self.selected_targets.is_empty() {
                    "Choose a project".to_string()
                } else {
                    "Project unavailable".to_string()
                }
            });
        let mut project_menu = div()
            .id("automation-project-menu")
            .w(px(260.0))
            .h(px(automation_dropdown_height(self.projects.len())))
            .overflow_y_scroll()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(&theme))
            .shadow_lg()
            .p(px(4.0))
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.project_menu_open = false;
                cx.notify();
            }));
        if self.projects.is_empty() {
            project_menu = project_menu.child(
                div()
                    .px(px(10.0))
                    .py(px(9.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("No local projects are available."),
            );
        }
        for space in &self.projects {
            let id = space.id.clone();
            let selected = self.selected_targets.first() == Some(&space.id);
            project_menu = project_menu.child(
                popover::menu_row(
                    &theme,
                    selected,
                    format!("automation-project-option-{}", space.id),
                    cx.entity_id(),
                )
                .id(SharedString::from(format!(
                    "automation-project-option-{}",
                    space.id
                )))
                .role(gpui::Role::Button)
                .on_click(cx.listener(move |this, _, _, cx| {
                    select_automation_project(&mut this.selected_targets, id.clone());
                    this.project_menu_open = false;
                    cx.notify();
                }))
                .child(
                    crate::icons::icon(crate::icons::FOLDER)
                        .size(px(14.0))
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(space.display_name().to_string())),
                )
                .when(selected, |row| {
                    row.child(div().text_color(theme.accent).child("✓"))
                }),
            );
        }
        let mut agent_menu = div()
            .id("automation-agent-menu")
            .w(px(220.0))
            .h(px(automation_dropdown_height(self.harnesses.len())))
            .overflow_y_scroll()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(&theme))
            .shadow_lg()
            .p(px(4.0))
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.agent_menu_open = false;
                cx.notify();
            }));
        for harness in &self.harnesses {
            let selected = self.harness == Some(*harness);
            let harness_id = *harness;
            agent_menu = agent_menu.child(
                popover::menu_row(
                    &theme,
                    selected,
                    format!("automation-agent-option-{harness:?}"),
                    cx.entity_id(),
                )
                .id(SharedString::from(format!(
                    "automation-agent-option-{harness:?}"
                )))
                .role(gpui::Role::Button)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.harness = Some(harness_id);
                    this.model = None;
                    this.agent_menu_open = false;
                    this.load_models(cx);
                    cx.notify();
                }))
                .child(
                    crate::icons::icon(crate::pickers::harness_brand_icon(*harness).0)
                        .size(px(15.0))
                        .text_color(theme.text_muted),
                )
                .child(div().flex_1().child(harness.display_name()))
                .when(selected, |row| {
                    row.child(div().text_color(theme.accent).child("✓"))
                }),
            );
        }
        if self.harnesses.is_empty() {
            agent_menu = agent_menu.child(
                div()
                    .px(px(10.0))
                    .py(px(9.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("No enabled agents are available."),
            );
        }
        card = card.child(
            div()
                .mt(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .id("automation-project-select")
                                .aria_label("Select one local project")
                                .role(gpui::Role::Button)
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .cursor_pointer()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.input_bg)
                                .px(px(10.0))
                                .py(px(8.0))
                                .text_size(px(12.5))
                                .text_color(if self.selected_targets.is_empty() { theme.text_muted } else { theme.text })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.agent_menu_open = false;
                                    this.project_menu_open = !this.project_menu_open;
                                    cx.notify();
                                }))
                                .child(crate::icons::icon(crate::icons::FOLDER).size(px(14.0)).text_color(theme.text_muted))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(SharedString::from(selected_project_name.clone())),
                                )
                                .child(div().text_size(px(10.0)).text_color(theme.text_muted).child("▾")),
                        )
                        .when(self.project_menu_open, |trigger| {
                            trigger.child(popover::anchored_menu_below_opaque_with_priority(
                                "automation-project-dropdown",
                                project_menu.into_any_element(),
                                None,
                                3,
                            ))
                        }),
                )
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .id("automation-agent-select")
                                .aria_label("Select agent")
                                .role(gpui::Role::Button)
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .cursor_pointer()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.input_bg)
                                .px(px(10.0))
                                .py(px(8.0))
                                .text_size(px(12.5))
                                .text_color(theme.text)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.project_menu_open = false;
                                    this.agent_menu_open = !this.agent_menu_open;
                                    cx.notify();
                                }))
                                .child(crate::icons::icon(crate::pickers::harness_brand_icon(self.harness.unwrap_or(HarnessId::Mock)).0).size(px(15.0)).text_color(theme.text_muted))
                                .child(div().flex_1().min_w_0().truncate().child(harness_name))
                                .child(div().text_size(px(10.0)).text_color(theme.text_muted).child("▾")),
                        )
                        .when(self.agent_menu_open, |trigger| {
                            trigger.child(popover::anchored_menu_below_opaque_with_priority(
                                "automation-agent-dropdown",
                                agent_menu.into_any_element(),
                                None,
                                3,
                            ))
                        }),
                ),
        )
            .child(
                div()
                    .mt(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("Model"),
                    )
                    .child(
                        div()
                            .id("automation-model-cycle")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .rounded(px(6.0))
                            .bg(theme.surface)
                            .px(px(8.0))
                            .py(px(5.0))
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model = next_model_id(
                                    &this.models,
                                    this.model.as_deref(),
                                );
                                cx.notify();
                            }))
                            .child({
                                let label = self
                                    .model
                                    .as_ref()
                                    .and_then(|id| self.models.iter().find(|item| &item.id == id))
                                    .map(|model| model.label.as_str())
                                    .unwrap_or_else(|| {
                                        if self.model.is_some() {
                                            "Unavailable model"
                                        } else {
                                            "Default model"
                                        }
                                    });
                                format!("{label}  ▾")
                            }),
                    ),
            )
            .child(
                div()
                    .mt(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("Access"),
                    )
                    .children(
                        [AutomationMode::ReadOnly, AutomationMode::Edit].map(|mode| {
                            let selected = self.mode == mode;
                            div()
                                .id(SharedString::from(format!("automation-mode-{mode:?}")))
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(if selected {
                                    theme.accent.opacity(0.5)
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    theme.accent.opacity(0.12)
                                } else {
                                    theme.surface
                                })
                                .px(px(8.0))
                                .py(px(5.0))
                                .text_size(px(12.0))
                                .text_color(if selected { theme.accent } else { theme.text })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.mode = mode;
                                    cx.notify();
                                }))
                                .child(mode_label(mode))
                        }),
                    ),
            )
            .child(
                div()
                    .mt(px(10.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("Instructions")
                    .child(
                        div()
                            .mt(px(5.0))
                            .rounded(px(9.0))
                            .border_1()
                            .border_color(theme.border)
                            .p(px(10.0))
                            .h(px(170.0))
                            .child(instructions.into_any_element()),
                    ),
            )
            .child({
                let choices = [
                    TriggerChoice::Manual,
                    TriggerChoice::Once,
                    TriggerChoice::Recurring,
                    TriggerChoice::SessionCompleted,
                    TriggerChoice::ProjectFilesChanged,
                ];
                let next = choices
                    .iter()
                    .position(|choice| *choice == self.trigger_choice)
                    .map(|index| (index + 1) % choices.len())
                    .unwrap_or(0);
                let mut trigger_settings = div().mt(px(12.0)).flex().flex_col().gap(px(7.0)).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(46.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("Trigger"),
                        )
                        .child(
                            div()
                                .id("automation-trigger-cycle")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .rounded(px(6.0))
                                .bg(theme.surface)
                                .px(px(9.0))
                                .py(px(6.0))
                                .text_size(px(11.0))
                                .text_color(theme.text)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_choice = choices[next];
                                    cx.notify();
                                }))
                                .child(format!("{}  ▾", trigger_label(self.trigger_choice))),
                        )
                        .child(
                            div()
                                .ml(px(10.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_faint)
                                .child("Time"),
                        ),
                );
                match self.trigger_choice {
                    TriggerChoice::Once => {
                        trigger_settings = trigger_settings.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().w(px(46.0)))
                                .child(popover::dialog_field(
                                    self.once_input.clone().into_any_element(),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(theme.text_faint)
                                        .child("UTC"),
                                ),
                        );
                    }
                    TriggerChoice::Recurring => {
                        trigger_settings = trigger_settings.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().w(px(46.0)))
                                .child(
                                    div()
                                        .id("automation-cadence-cycle")
                                        .role(gpui::Role::Button)
                                        .cursor_pointer()
                                        .rounded(px(6.0))
                                        .bg(theme.surface)
                                        .px(px(8.0))
                                        .py(px(5.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.text)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cadence = match this.cadence {
                                                komet_proto::automation::RecurrenceCadence::EveryHours(1) => komet_proto::automation::RecurrenceCadence::EveryHours(6),
                                                komet_proto::automation::RecurrenceCadence::EveryHours(6) => komet_proto::automation::RecurrenceCadence::EveryHours(12),
                                                komet_proto::automation::RecurrenceCadence::EveryHours(12) => komet_proto::automation::RecurrenceCadence::EveryHours(24),
                                                _ => komet_proto::automation::RecurrenceCadence::EveryHours(1),
                                            };
                                            cx.notify();
                                        }))
                                        .child(cadence_label(self.cadence)),
                                )
                                .child(popover::dialog_field(
                                    self.timezone_input.clone().into_any_element(),
                                )),
                        );
                    }
                    TriggerChoice::SessionCompleted | TriggerChoice::ProjectFilesChanged => {
                        trigger_settings = trigger_settings.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().w(px(46.0)))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(theme.text_muted)
                                        .child("Coalesce bursts for"),
                                )
                                .child(popover::dialog_field(
                                    self.debounce_input.clone().into_any_element(),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(theme.text_faint)
                                        .child("seconds"),
                                ),
                        );
                    }
                    TriggerChoice::Manual => {
                        trigger_settings = trigger_settings.child(
                            div().flex().gap(px(8.0)).child(div().w(px(46.0))).child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_faint)
                                    .child("Run only when requested"),
                            ),
                        );
                    }
                }
                trigger_settings.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme.text_faint)
                        .child(mode_description(self.mode)),
                )
            });
        if let Some(error) = &self.error {
            card = card.child(
                div()
                    .mt(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger_muted)
                    .child(error.clone()),
            );
        }
        card = card.child(
            div()
                .mt(px(18.0))
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(&theme, "Cancel", "automation-cancel", cx.entity_id())
                        .id("automation-cancel")
                        .role(gpui::Role::Button)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form_open = false;
                            this.error = None;
                            cx.notify();
                        })),
                )
                .child(
                    popover::btn_primary(
                        &theme,
                        if self.loading {
                            if self.editing_id.is_some() {
                                "Saving…"
                            } else {
                                "Creating…"
                            }
                        } else if self.editing_id.is_some() {
                            "Save changes"
                        } else {
                            "Create"
                        },
                    )
                    .id("automation-create-submit")
                    .when(
                        self.loading
                            || self.harness.is_none()
                            || self.projects.is_empty()
                            || self.selected_targets.len() != 1,
                        |el| el.opacity(0.45),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.save_new(cx))),
                ),
        );
        Some(popover::modal(
            "automation-create-dialog",
            viewport,
            card.into_any_element(),
        ))
    }
}

impl Render for AutomationsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let viewport = window.bounds().size;
        let mut root = div()
            .id("automations-page")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .max_w(px(920.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(20.0))
                    .pb(px(48.0))
                    .flex()
                    .flex_col()
                    .gap(px(18.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(
                                div().flex_1().child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(9.0))
                                        .child(
                                            crate::icons::icon(crate::icons::AUTOMATION)
                                                .size(px(16.0))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(17.0))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .child("Automations"),
                                        ),
                                ),
                            )
                            .child(
                                div()
                                    .id("automation-refresh")
                                    .cursor_pointer()
                                    .rounded(px(7.0))
                                    .p(px(6.0))
                                    .hover(|style| style.bg(theme.element_hover))
                                    .child(
                                        crate::icons::icon(crate::icons::REFRESH)
                                            .size(px(14.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                            ),
                    )
                    .child(div().h(px(1.0)).bg(theme.border.opacity(0.55))),
            );

        if let Some(error) = &self.error {
            root = root.child(
                div()
                    .mx_auto()
                    .max_w(px(860.0))
                    .w_full()
                    .px(px(28.0))
                    .child(
                        div()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.danger.opacity(0.28))
                            .bg(theme.danger.opacity(0.06))
                            .p(px(10.0))
                            .text_size(px(12.0))
                            .text_color(theme.danger_muted)
                            .child(error.clone()),
                    ),
            );
        }

        if self.loading && self.automations.is_empty() {
            root = root.child(
                div()
                    .w_full()
                    .max_w(px(720.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(120.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .text_color(theme.text)
                            .child("Loading automations…"),
                    ),
            );
        } else if self.automations.is_empty() {
            root = root.child(div().w_full().max_w(px(720.0)).mx_auto().px(px(28.0)).pt(px(120.0)).flex().flex_col().items_center()
                .child(div().text_size(px(26.0)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme.text).child("Automate anything with Komet"))
                .child(div().mt(px(10.0)).max_w(px(520.0)).text_center().text_size(px(13.0)).line_height(px(19.0)).text_color(theme.text_muted).child("Run workflows on a schedule or when specific conditions are met, and get results delivered automatically."))
                .child(div().id("automation-create-hero").mt(px(24.0)).cursor_pointer().flex().items_center().gap(px(7.0)).rounded_full().bg(theme.solid).px(px(18.0)).py(px(8.0)).text_size(px(13.0)).font_weight(gpui::FontWeight::MEDIUM).text_color(theme.on_solid).hover(|style| style.opacity(0.88))
                    .on_click(cx.listener(|this, _, _, cx| this.open_create(cx)))
                    .child(crate::icons::icon(crate::icons::PLUS).size(px(13.0)).text_color(theme.on_solid))
                    .child("Create")));
        } else {
            root = root.child(
                div()
                    .w_full()
                    .max_w(px(860.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(26.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Your automations"),
                    ),
            );
            for automation in &self.automations {
                let latest = self
                    .runs
                    .iter()
                    .find(|run| run.automation_id == automation.id);
                let latest_summary = latest
                    .map(run_summary)
                    .unwrap_or_else(|| "Not run yet".into());
                let automation_id = automation.id.clone();
                let enabled_next = !automation.enabled;
                let show_history = self.selected_automation.as_deref() == Some(&automation.id);
                root = root.child(
                    div()
                        .w_full()
                        .max_w(px(860.0))
                        .mx_auto()
                        .px(px(28.0))
                        .child(
                            div()
                                .rounded(px(9.0))
                                .border_1()
                                .border_color(theme.border)
                                .p(px(14.0))
                                .flex()
                                .items_center()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.0))
                                                .child(
                                                    div()
                                                        .text_size(px(14.0))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text)
                                                        .child(automation.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .rounded(px(10.0))
                                                        .bg(if automation.enabled {
                                                            theme.success.opacity(0.12)
                                                        } else {
                                                            theme.surface
                                                        })
                                                        .px(px(7.0))
                                                        .py(px(3.0))
                                                        .text_size(px(10.0))
                                                        .text_color(if automation.enabled {
                                                            theme.success_muted
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .child(if automation.enabled {
                                                            "Enabled"
                                                        } else {
                                                            "Paused"
                                                        }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .mt(px(5.0))
                                                .text_size(px(12.0))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "{} · {} · {} project(s) · {latest_summary}",
                                                    trigger_summary(&automation.trigger),
                                                    mode_label(automation.mode),
                                                    automation.targets.len()
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "automation-edit-{}",
                                            automation.id
                                        )))
                                        .cursor_pointer()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .on_click(cx.listener({
                                            let id = automation.id.clone();
                                            move |this, _, _, cx| this.open_edit(&id, cx)
                                        }))
                                        .child("Edit"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "automation-run-{}",
                                            automation.id
                                        )))
                                        .cursor_pointer()
                                        .when(self.loading || !automation.enabled, |el| {
                                            el.opacity(0.45)
                                        })
                                        .rounded(px(6.0))
                                        .bg(theme.accent.opacity(0.12))
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.accent)
                                        .on_click(cx.listener({
                                            let id = automation.id.clone();
                                            move |this, _, _, cx| this.run_now(id.clone(), cx)
                                        }))
                                        .child("Run now"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "automation-toggle-{}",
                                            automation.id
                                        )))
                                        .cursor_pointer()
                                        .when(self.loading, |el| el.opacity(0.45))
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_enabled(
                                                automation_id.clone(),
                                                enabled_next,
                                                cx,
                                            )
                                        }))
                                        .child(if automation.enabled {
                                            "Pause"
                                        } else {
                                            "Resume"
                                        }),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "automation-history-toggle-{}",
                                            automation.id
                                        )))
                                        .cursor_pointer()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .on_click(cx.listener({
                                            let id = automation.id.clone();
                                            move |this, _, _, cx| {
                                                this.selected_automation =
                                                    if this.selected_automation.as_deref()
                                                        == Some(&id)
                                                    {
                                                        None
                                                    } else {
                                                        Some(id.clone())
                                                    };
                                                cx.notify();
                                            }
                                        }))
                                        .child(if show_history {
                                            "Hide history"
                                        } else {
                                            "History"
                                        }),
                                ),
                        ),
                );
                if show_history {
                    let history = self
                        .runs
                        .iter()
                        .filter(|run| run.automation_id == automation.id)
                        .cloned()
                        .collect::<Vec<_>>();
                    if history.is_empty() {
                        root = root.child(
                            div()
                                .mx_auto()
                                .max_w(px(860.0))
                                .px(px(28.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_faint)
                                .child("No runs yet."),
                        );
                    }
                    for run in history {
                        let mut run_row = div()
                            .w_full()
                            .max_w(px(860.0))
                            .mx_auto()
                            .px(px(28.0))
                            .child(
                                div()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.surface.opacity(0.45))
                                    .p(px(12.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(format!(
                                                "{} · {}",
                                                run.started_at.format("%Y-%m-%d %H:%M UTC"),
                                                run_status_label(run.status)
                                            )),
                                    ),
                            );
                        for target in run.targets {
                            let mut target_row = div()
                                .mt(px(7.0))
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child(format!(
                                    "{} · {}",
                                    target.target.space_id,
                                    target_status_label(target.status)
                                ));
                            if let Some(detail) = target.detail {
                                target_row = target_row.child(format!(" · {detail}"));
                            }
                            if let Some(chat_id) = target.chat_id {
                                target_row = target_row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "automation-open-session-{}-{}",
                                            run.id, chat_id
                                        )))
                                        .cursor_pointer()
                                        .text_color(theme.accent)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(AutomationsEvent::OpenSession(chat_id.clone()));
                                        }))
                                        .child("Open session"),
                                );
                            }
                            run_row = run_row.child(target_row);
                        }
                        root = root.child(run_row);
                    }
                }
            }
        }

        root = root.child(
            div()
                .w_full()
                .max_w(px(720.0))
                .mx_auto()
                .px(px(28.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("Suggested for you"),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.0))
                        .children(AUTOMATION_TEMPLATES.iter().map(|template| {
                            let id = template.id;
                            div()
                                .id(SharedString::from(format!("automation-template-{id}")))
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .rounded(px(12.0))
                                .p(px(10.0))
                                .flex()
                                .flex_col()
                                .hover(|style| style.bg(theme.surface))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.use_template(id, cx)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            crate::icons::icon(template_icon(id))
                                                .size(px(14.0))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(template.name),
                                        ),
                                )
                                .child(
                                    div()
                                        .mt(px(6.0))
                                        .text_size(px(12.0))
                                        .line_height(px(17.0))
                                        .text_color(theme.text_muted)
                                        .child(template.description),
                                )
                        })),
                ),
        );

        let prompt_has_text = !self.prompt_input.read(cx).text().trim().is_empty();
        let detail_chip = |id: &'static str, icon: &'static str, label: &'static str| {
            div()
                .id(id)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(5.0))
                .rounded(px(6.0))
                .px(px(8.0))
                .py(px(4.0))
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .hover(|style| style.bg(theme.element_hover).text_color(theme.text))
                .child(crate::icons::icon(icon).size(px(12.0)))
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| this.open_create(cx)))
        };
        root = root.child(
            div()
                .w_full()
                .max_w(px(720.0))
                .mx_auto()
                .px(px(28.0))
                .child(
                    div()
                        .rounded(px(16.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.surface_card)
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                let handle = this.prompt_input.read(cx).focus_handle(cx);
                                window.focus(&handle, cx);
                            }),
                        )
                        .child(
                            div()
                                .px(px(14.0))
                                .pt(px(12.0))
                                .pb(px(10.0))
                                .child(self.prompt_input.clone().into_any_element()),
                        )
                        .child(div().mx(px(10.0)).h(px(1.0)).bg(theme.border.opacity(0.6)))
                        .child(
                            div()
                                .bg(theme.bg)
                                .px(px(10.0))
                                .py(px(8.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(detail_chip(
                                    "automation-chip-project",
                                    crate::icons::FOLDER,
                                    "Project",
                                ))
                                .child(detail_chip(
                                    "automation-chip-agent",
                                    crate::icons::WIDGET,
                                    "Agent",
                                ))
                                .child(detail_chip(
                                    "automation-chip-schedule",
                                    crate::icons::CLOCK,
                                    "Schedule",
                                ))
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .id("automation-prompt-send")
                                        .size(px(26.0))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .bg(if prompt_has_text {
                                            theme.accent_strong
                                        } else {
                                            theme.element_hover
                                        })
                                        .when(!prompt_has_text, |el| el.opacity(0.6))
                                        .child(
                                            crate::icons::icon(crate::icons::ARROW_UP)
                                                .size(px(13.0))
                                                .text_color(if prompt_has_text {
                                                    theme.on_accent
                                                } else {
                                                    theme.text_faint
                                                }),
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.submit_prompt(cx)),
                                        ),
                                ),
                        ),
                ),
        );

        if let Some(modal) = self.render_form(viewport, cx) {
            root = root.child(modal);
        }
        root.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use crate::theme::Theme;

    use super::{
        AUTOMATION_TEMPLATES, TriggerChoice, automation_dropdown_height,
        automation_dropdown_surface, automation_form_valid, build_trigger, next_model_id,
        select_automation_project,
    };

    #[test]
    fn form_requires_name_instructions_and_at_least_one_target() {
        assert!(!automation_form_valid(" ", "do work", &["space".into()]));
        assert!(!automation_form_valid("name", "\n", &["space".into()]));
        assert!(!automation_form_valid("name", "do work", &[]));
        assert!(automation_form_valid(
            "Revue quotidienne 🗓️",
            "Vérifie les tâches.",
            &["space".into()]
        ));
    }

    #[test]
    fn model_cycle_includes_default_and_returns_to_it() {
        let models = ["model-a", "model-b"].map(|id| komet_proto::Model {
            id: id.into(),
            label: id.into(),
            description: None,
            reasoning_levels: Vec::new(),
            options: Vec::new(),
        });
        assert_eq!(next_model_id(&models, None), Some("model-a".into()));
        assert_eq!(
            next_model_id(&models, Some("model-a")),
            Some("model-b".into())
        );
        assert_eq!(next_model_id(&models, Some("model-b")), None);
        assert_eq!(next_model_id(&[], None), None);
    }

    #[test]
    fn automation_form_rejects_multiple_targets() {
        assert!(!automation_form_valid(
            "Daily review",
            "Review each project.",
            &["space-1".into(), "space-2".into()]
        ));
    }

    #[test]
    fn project_selection_replaces_the_previous_project() {
        let mut selected = vec!["space-1".to_string()];
        select_automation_project(&mut selected, "space-2".into());
        assert_eq!(selected, ["space-2"]);
    }

    #[test]
    fn automation_dropdown_height_caps_long_lists_and_handles_empty_lists() {
        assert_eq!(automation_dropdown_height(0), 34.0);
        assert_eq!(automation_dropdown_height(2), 68.0);
        assert_eq!(automation_dropdown_height(100), 238.0);
    }

    #[test]
    fn automation_dropdown_surface_is_opaque_even_with_wallpaper_theming() {
        let mut theme = Theme::dark();
        theme.surface_overlay = theme.surface_overlay.opacity(0.34);
        assert_eq!(automation_dropdown_surface(&theme).a, 1.0);
    }

    #[test]
    fn trigger_builder_validates_once_recurring_and_event_settings() {
        use komet_proto::automation::{AutomationEventKind, RecurrenceCadence};

        assert!(matches!(
            build_trigger(
                TriggerChoice::Manual,
                "",
                "",
                RecurrenceCadence::EveryHours(1),
                "5",
            ),
            Ok(komet_proto::automation::AutomationTrigger::Manual)
        ));
        assert!(matches!(
            build_trigger(
                TriggerChoice::Once,
                "2026-12-03 09:15",
                "",
                RecurrenceCadence::EveryHours(1),
                "5",
            ),
            Ok(komet_proto::automation::AutomationTrigger::Once { .. })
        ));
        assert!(
            build_trigger(
                TriggerChoice::Once,
                "not a time",
                "",
                RecurrenceCadence::EveryHours(1),
                "5",
            )
            .is_err()
        );
        assert!(matches!(
            build_trigger(
                TriggerChoice::Recurring,
                "",
                "Europe/Paris",
                RecurrenceCadence::EveryHours(6),
                "5",
            ),
            Ok(komet_proto::automation::AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::EveryHours(6),
                ..
            })
        ));
        assert!(
            build_trigger(
                TriggerChoice::Recurring,
                "",
                "not/a-zone",
                RecurrenceCadence::EveryHours(0),
                "5",
            )
            .is_err()
        );
        assert!(matches!(
            build_trigger(
                TriggerChoice::SessionCompleted,
                "",
                "",
                RecurrenceCadence::EveryHours(1),
                "10",
            ),
            Ok(komet_proto::automation::AutomationTrigger::Event {
                kind: AutomationEventKind::SessionCompleted,
                debounce_seconds: 10,
                ..
            })
        ));
        assert!(matches!(
            build_trigger(
                TriggerChoice::ProjectFilesChanged,
                "",
                "",
                RecurrenceCadence::EveryHours(1),
                "10",
            ),
            Ok(komet_proto::automation::AutomationTrigger::Event {
                kind: AutomationEventKind::ProjectFilesChanged,
                ..
            })
        ));
        assert!(
            build_trigger(
                TriggerChoice::ProjectFilesChanged,
                "",
                "",
                RecurrenceCadence::EveryHours(1),
                "86401",
            )
            .is_err()
        );
    }

    #[test]
    fn built_in_templates_are_manual_run_prompts_not_schedules() {
        assert_eq!(AUTOMATION_TEMPLATES.len(), 3);
        assert!(AUTOMATION_TEMPLATES.iter().all(|template| {
            !template.id.is_empty()
                && !template.name.is_empty()
                && !template.description.is_empty()
                && template.instructions.contains("Do not modify files.")
        }));
    }
}
