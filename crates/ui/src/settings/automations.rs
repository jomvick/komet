//! Local-engine Automations: create scheduled event-driven, or manual
//! automations and dispatch/monitor runs on local projects.

use chrono::{DateTime, Utc};
use gpui::{
    Anchor, AnyElement, Context, Entity, EventEmitter, FontWeight, Hsla, MouseButton, Render,
    SharedString, Task, Window, div, prelude::*, px,
};
use komet_proto::automation::{
    AUTOMATION_INSTRUCTIONS_MAX_CHARS, AUTOMATION_NAME_MAX_CHARS, Automation, AutomationEventKind,
    AutomationRun, AutomationRunStatus, AutomationTarget, AutomationTargetRunStatus,
    AutomationTrigger, RecurrenceCadence,
};
use komet_proto::{HarnessId, Model, Space};
use komet_rpc::methods;

use crate::composer::ComposerInput;
use crate::popover;
use crate::state::AppState;
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Public API & Templates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutomationTemplate {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub instructions: &'static str,
}

pub enum AutomationsEvent {
    OpenSession {
        chat_id: String,
        automation_id: String,
    },
}

pub const AUTOMATION_TEMPLATES: [AutomationTemplate; 4] = [
    AutomationTemplate {
        id: "project-summary",
        name: "Project overview",
        description: "Summarize recent changes, current risks, and the next useful steps.",
        instructions: "Review this project and summarize recent changes, current risks, and the three most useful next steps. Do not modify files.",
    },
    AutomationTemplate {
        id: "issue-triage",
        name: "Project work triage",
        description: "Turn TODOs and task files into a clear, evidence-backed action plan.",
        instructions: "Review TODO and FIXME markers, project task files, and the current project context. Group outstanding work by impact, cite the evidence, and recommend a practical order. Do not modify files.",
    },
    AutomationTemplate {
        id: "bug-sweep",
        name: "Bug sweep",
        description: "Find concrete bugs and give a minimal way to reproduce each one.",
        instructions: "Inspect the codebase for concrete, reproducible bugs. Report each finding with its location, why it is a bug, and a minimal reproduction or verification step. Do not modify files.",
    },
    AutomationTemplate {
        id: "changelog-draft",
        name: "Release notes draft",
        description: "Draft crisp release notes from recent commits and open changes.",
        instructions: "Inspect recent commits and summarize notable features, fixes, and breaking changes into concise release notes grouped by category. Do not modify files.",
    },
];

const TIMEZONE_PRESETS: [&str; 6] = [
    "UTC",
    "Europe/Paris",
    "Europe/London",
    "America/New_York",
    "America/Los_Angeles",
    "Asia/Tokyo",
];

const HOUR_INTERVALS: [u16; 4] = [1, 6, 12, 24];

// ---------------------------------------------------------------------------
// Pure helpers & formatting (unit-tested)
// ---------------------------------------------------------------------------

fn automation_suggestions(offset: usize) -> [AutomationTemplate; 3] {
    let mut rotated = AUTOMATION_TEMPLATES;
    let count = rotated.len();
    rotated.rotate_left(offset % count);
    [rotated[0], rotated[1], rotated[2]]
}

fn automation_dropdown_height(item_count: usize) -> f32 {
    (item_count.max(1) as f32 * 36.0).min(252.0)
}

fn automation_dropdown_surface(theme: &Theme) -> Hsla {
    let mut surface = theme.surface_overlay;
    surface.a = 1.0;
    surface
}

fn automation_card_surface(theme: &Theme) -> Hsla {
    let mut surface = theme.surface_card;
    surface.a = 1.0;
    surface
}

fn automation_field_surface(theme: &Theme) -> Hsla {
    let mut surface = theme.bg;
    surface.a = 1.0;
    surface
}

fn automation_dialog_surface(theme: &Theme) -> Hsla {
    let mut surface = theme.surface_dialog;
    surface.a = 1.0;
    surface
}

fn automation_theme(mut theme: Theme) -> Theme {
    theme.accent = theme.solid;
    theme.accent_strong = theme.solid;
    theme.on_accent = theme.on_solid;
    theme
}

fn automation_field(theme: &Theme, input: AnyElement) -> gpui::Div {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .bg(automation_field_surface(theme))
        .text_size(px(13.0))
        .text_color(theme.text)
        .child(input)
}

fn anchored_above_end_opaque(id: impl Into<SharedString>, content: AnyElement) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .right_0()
        .size_0()
        .child(
            gpui::deferred(
                gpui::anchored()
                    .anchor(Anchor::BottomRight)
                    .snap_to_window_with_margin(px(8.0))
                    .child(div().id(id.into()).occlude().pb(px(6.0)).child(content)),
            )
            .priority(2)
            .into_any_element(),
        )
        .into_any_element()
}

fn anchored_below_end_opaque(
    id: impl Into<SharedString>,
    content: AnyElement,
    priority: usize,
) -> AnyElement {
    div()
        .absolute()
        .bottom_0()
        .right_0()
        .size_0()
        .child(
            gpui::deferred(
                gpui::anchored()
                    .anchor(Anchor::TopRight)
                    .snap_to_window_with_margin(px(8.0))
                    .child(div().id(id.into()).occlude().pt(px(6.0)).child(content)),
            )
            .priority(priority)
            .into_any_element(),
        )
        .into_any_element()
}

pub fn automation_form_valid(name: &str, instructions: &str, targets: &[String]) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= AUTOMATION_NAME_MAX_CHARS
        && !instructions.trim().is_empty()
        && instructions.chars().count() <= AUTOMATION_INSTRUCTIONS_MAX_CHARS
        && targets.len() == 1
        && !targets[0].trim().is_empty()
}

fn automation_name_from_prompt(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let title = first_line
        .split(['.', '?', '!'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(|character: char| matches!(character, ':' | ';' | ',' | '-'));
    let title = if title.is_empty() {
        "New automation"
    } else {
        title
    };
    title.chars().take(60).collect()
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
    cadence: RecurrenceCadence,
    debounce_seconds: &str,
) -> Result<AutomationTrigger, &'static str> {
    use chrono::{NaiveDateTime, TimeZone};

    let trigger = match choice {
        TriggerChoice::Manual => AutomationTrigger::Manual,
        TriggerChoice::Once => {
            let local = NaiveDateTime::parse_from_str(once_at_utc.trim(), "%Y-%m-%d %H:%M")
                .map_err(|_| "Enter a valid date and time as YYYY-MM-DD HH:MM (UTC).")?;
            AutomationTrigger::Once {
                at: Utc.from_utc_datetime(&local),
            }
        }
        TriggerChoice::Recurring => {
            let tz = timezone.trim();
            if tz.is_empty() {
                return Err("Enter a valid IANA timezone (for example, UTC or Europe/Paris).");
            }
            AutomationTrigger::Recurring {
                cadence,
                timezone: tz.to_string(),
            }
        }
        TriggerChoice::SessionCompleted | TriggerChoice::ProjectFilesChanged => {
            let seconds = debounce_seconds
                .trim()
                .parse::<u32>()
                .map_err(|_| "Debounce must be a whole number between 0 and 86400 seconds.")?;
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
    trigger.validate().map_err(|err| match err {
        komet_proto::automation::AutomationValidationError::InvalidTimezone => {
            "Invalid timezone. Use an IANA name like UTC, Europe/Paris, or America/New_York."
        }
        komet_proto::automation::AutomationValidationError::InvalidDebounce => {
            "Debounce must be between 0 and 86400 seconds."
        }
        _ => "Invalid trigger settings. Check the cadence and time.",
    })?;
    Ok(trigger)
}

fn connected_tools_label(tools: &[String]) -> String {
    match tools.len() {
        0 => "No connected tools".to_string(),
        1 => "1 connected tool".to_string(),
        count => format!("{count} connected tools"),
    }
}

fn cadence_label(cadence: RecurrenceCadence) -> String {
    match cadence {
        RecurrenceCadence::EveryHours(1) => "Every hour".into(),
        RecurrenceCadence::EveryHours(hours) => format!("Every {hours} hours"),
        RecurrenceCadence::Daily { .. } => "Daily".into(),
        RecurrenceCadence::Weekly { .. } => "Weekly".into(),
    }
}

fn trigger_pill_label(trigger: &AutomationTrigger) -> String {
    match trigger {
        AutomationTrigger::Manual => "Manual".into(),
        AutomationTrigger::Once { at } => format!("Once {}", at.format("%b %-d, %H:%M UTC")),
        AutomationTrigger::Recurring { cadence, timezone } => {
            let short_tz = if timezone == "UTC" {
                "UTC".to_string()
            } else {
                timezone
                    .rsplit('/')
                    .next()
                    .unwrap_or(timezone)
                    .replace('_', " ")
            };
            match *cadence {
                RecurrenceCadence::EveryHours(1) => "Every hour".into(),
                RecurrenceCadence::EveryHours(h) => format!("Every {h}h"),
                RecurrenceCadence::Daily { hour, minute } => {
                    format!("Daily {} {short_tz}", time_label(hour, minute))
                }
                RecurrenceCadence::Weekly {
                    weekday,
                    hour,
                    minute,
                } => format!(
                    "{} {} {short_tz}",
                    weekday_short(weekday),
                    time_label(hour, minute)
                ),
            }
        }
        AutomationTrigger::Event { kind, .. } => match kind {
            AutomationEventKind::SessionCompleted => "On session done".into(),
            AutomationEventKind::ProjectFilesChanged => "On file change".into(),
        },
    }
}

fn trigger_label(choice: TriggerChoice) -> &'static str {
    match choice {
        TriggerChoice::Manual => "Manual",
        TriggerChoice::Once => "One-time",
        TriggerChoice::Recurring => "Scheduled",
        TriggerChoice::SessionCompleted => "When a session completes",
        TriggerChoice::ProjectFilesChanged => "When project files change",
    }
}

fn cadence_time(cadence: RecurrenceCadence) -> (u8, u8) {
    match cadence {
        RecurrenceCadence::Daily { hour, minute }
        | RecurrenceCadence::Weekly { hour, minute, .. } => (hour, minute),
        RecurrenceCadence::EveryHours(_) => (9, 0),
    }
}

fn cadence_with_time(cadence: RecurrenceCadence, hour: u8, minute: u8) -> RecurrenceCadence {
    match cadence {
        RecurrenceCadence::Daily { .. } => RecurrenceCadence::Daily { hour, minute },
        RecurrenceCadence::Weekly { weekday, .. } => RecurrenceCadence::Weekly {
            weekday,
            hour,
            minute,
        },
        other => other,
    }
}

fn cadence_weekday(cadence: RecurrenceCadence) -> u8 {
    match cadence {
        RecurrenceCadence::Weekly { weekday, .. } => weekday,
        _ => 0,
    }
}

fn weekday_label(weekday: u8) -> &'static str {
    match weekday {
        0 => "Monday",
        1 => "Tuesday",
        2 => "Wednesday",
        3 => "Thursday",
        4 => "Friday",
        5 => "Saturday",
        _ => "Sunday",
    }
}

fn weekday_short(weekday: u8) -> &'static str {
    match weekday {
        0 => "Mon",
        1 => "Tue",
        2 => "Wed",
        3 => "Thu",
        4 => "Fri",
        5 => "Sat",
        _ => "Sun",
    }
}

fn time_label(hour: u8, minute: u8) -> String {
    let period = if hour < 12 { "AM" } else { "PM" };
    let h = match hour % 12 {
        0 => 12,
        other => other,
    };
    format!("{h}:{minute:02} {period}")
}

fn target_status_label(status: AutomationTargetRunStatus) -> &'static str {
    match status {
        AutomationTargetRunStatus::Scheduled => "Queued",
        AutomationTargetRunStatus::Running => "Running",
        AutomationTargetRunStatus::Waiting => "Waiting for environment",
        AutomationTargetRunStatus::NeedsAttention => "Needs attention",
        AutomationTargetRunStatus::Succeeded => "Succeeded",
        AutomationTargetRunStatus::Failed => "Failed",
        AutomationTargetRunStatus::Interrupted => "Interrupted",
        AutomationTargetRunStatus::Missed => "Missed",
        AutomationTargetRunStatus::Unavailable => "Unavailable",
        AutomationTargetRunStatus::Cancelled => "Cancelled",
    }
}

pub fn run_status_label(status: AutomationRunStatus) -> &'static str {
    match status {
        AutomationRunStatus::Scheduled => "Queued",
        AutomationRunStatus::Running => "Running",
        AutomationRunStatus::Waiting => "Waiting",
        AutomationRunStatus::NeedsAttention => "Needs input",
        AutomationRunStatus::Succeeded => "Succeeded",
        AutomationRunStatus::Failed => "Failed",
        AutomationRunStatus::Interrupted => "Interrupted",
        AutomationRunStatus::Missed => "Missed",
        AutomationRunStatus::Paused => "Paused",
    }
}

fn run_status_color(status: AutomationRunStatus, theme: &Theme) -> Hsla {
    match status {
        AutomationRunStatus::Succeeded => theme.success_muted,
        AutomationRunStatus::Running | AutomationRunStatus::Scheduled => theme.accent,
        AutomationRunStatus::Waiting | AutomationRunStatus::NeedsAttention => theme.warning_muted,
        AutomationRunStatus::Failed
        | AutomationRunStatus::Interrupted
        | AutomationRunStatus::Missed => theme.danger_muted,
        AutomationRunStatus::Paused => theme.text_muted,
    }
}

fn automation_matches_query(automation: &Automation, query: &str, projects: &[Space]) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    if automation.name.to_lowercase().contains(&q)
        || automation.instructions.to_lowercase().contains(&q)
    {
        return true;
    }
    automation.targets.iter().any(|t| {
        t.space_id.to_lowercase().contains(&q)
            || projects
                .iter()
                .find(|p| p.id == t.space_id)
                .is_some_and(|p| p.display_name().to_lowercase().contains(&q))
    })
}

fn format_relative_time(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = now.signed_duration_since(at);
    let secs = delta.num_seconds();
    if secs < 0 {
        let abs = -secs;
        if abs < 60 {
            return "in <1m".into();
        }
        let mins = abs / 60;
        if mins < 60 {
            return format!("in {mins}m");
        }
        let hours = mins / 60;
        if hours < 24 {
            return format!("in {hours}h");
        }
        return format!("in {}d", hours / 24);
    }
    if secs < 45 {
        return "just now".into();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days == 1 {
        return "Yesterday".into();
    }
    if days < 7 {
        return format!("{days}d ago");
    }
    at.format("%b %-d").to_string()
}

fn format_duration(started: DateTime<Utc>, finished: Option<DateTime<Utc>>) -> Option<String> {
    let end = finished?;
    let secs = end.signed_duration_since(started).num_seconds().max(0);
    if secs < 60 {
        Some(format!("{secs}s"))
    } else if secs < 3600 {
        Some(format!("{}m {}s", secs / 60, secs % 60))
    } else {
        Some(format!("{}h {}m", secs / 3600, (secs % 3600) / 60))
    }
}

fn run_date_bucket(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let date = at.date_naive();
    let today = now.date_naive();
    if date == today {
        "Today".into()
    } else if today.pred_opt() == Some(date) {
        "Yesterday".into()
    } else {
        at.format("%B %-d, %Y").to_string()
    }
}

fn group_runs_by_date<'a>(
    runs: &'a [&'a AutomationRun],
    now: DateTime<Utc>,
) -> Vec<(String, Vec<&'a AutomationRun>)> {
    let mut groups: Vec<(String, Vec<&'a AutomationRun>)> = Vec::new();
    for &run in runs {
        let label = run_date_bucket(run.started_at, now);
        if let Some((last_label, items)) = groups.last_mut()
            && *last_label == label
        {
            items.push(run);
        } else {
            groups.push((label, vec![run]));
        }
    }
    groups
}

fn automation_run_chat_id(run: &AutomationRun) -> Option<&str> {
    run.targets
        .iter()
        .find_map(|target| target.chat_id.as_deref())
}

// ---------------------------------------------------------------------------
// Small reusable UI primitives
// ---------------------------------------------------------------------------

fn render_toggle_switch(
    id: impl Into<SharedString>,
    enabled: bool,
    disabled: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
        .role(gpui::Role::Switch)
        .w(px(34.0))
        .h(px(20.0))
        .flex_none()
        .rounded_full()
        .p(px(2.0))
        .flex()
        .items_center()
        .when(enabled, |el| el.justify_end().bg(theme.accent))
        .when(!enabled, |el| {
            el.justify_start()
                .bg(theme.surface_raised)
                .border_1()
                .border_color(theme.border)
        })
        .when(!disabled, |el| el.cursor_pointer())
        .when(disabled, |el| el.opacity(0.45))
        .child(div().size(px(14.0)).rounded_full().bg(if enabled {
            theme.on_solid
        } else {
            theme.text_muted
        }))
}

fn render_status_pill(label: impl Into<SharedString>, color: Hsla, filled: bool) -> gpui::Div {
    div()
        .rounded_full()
        .border_1()
        .border_color(color.opacity(if filled { 0.35 } else { 0.28 }))
        .bg(color.opacity(if filled { 0.14 } else { 0.08 }))
        .px(px(8.0))
        .py(px(2.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(div().size(px(6.0)).rounded_full().bg(color))
        .child(label.into())
}

// ---------------------------------------------------------------------------
// AutomationsPage State
// ---------------------------------------------------------------------------

pub struct AutomationsPage {
    state: Entity<AppState>,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
    loading: bool,
    saving: bool,
    error: Option<SharedString>,
    form_error: Option<SharedString>,
    task: Option<Task<()>>,
    name_input: Entity<ComposerInput>,
    instructions_input: Entity<ComposerInput>,
    once_input: Entity<ComposerInput>,
    timezone_input: Entity<ComposerInput>,
    debounce_input: Entity<ComposerInput>,
    model_search_input: Entity<ComposerInput>,
    search_input: Entity<ComposerInput>,
    tools_search_input: Entity<ComposerInput>,
    projects: Vec<Space>,
    selected_targets: Vec<String>,
    // Dropdown visibility flags (centralized via `close_all_menus`)
    project_menu_open: bool,
    model_menu_open: bool,
    trigger_menu_open: bool,
    cadence_menu_open: bool,
    interval_menu_open: bool,
    time_menu_open: bool,
    weekday_menu_open: bool,
    timezone_menu_open: bool,
    detail_actions_open: bool,
    context_menu_automation: Option<String>,
    // Agent / model state
    harnesses: Vec<HarnessId>,
    harness: Option<HarnessId>,
    models: Vec<Model>,
    models_loading: bool,
    models_error: Option<SharedString>,
    model: Option<String>,
    composio_tools: Vec<(String, String)>,
    composio_tools_loading: bool,
    composio_tools_error: Option<SharedString>,
    composio_tools_task: Option<Task<()>>,
    selected_composio_tools: Vec<String>,
    // Form / modal state
    form_open: bool,
    editing_id: Option<String>,
    tools_menu_open: bool,
    trigger_choice: TriggerChoice,
    cadence: RecurrenceCadence,
    delete_confirm: Option<(String, String)>,
    // View & filter state
    detail_automation: Option<String>,
    suggestion_offset: usize,
    // Live subscriptions
    runs_watch: Option<Task<()>>,
    pending_open_run: Option<(String, String)>,
}

impl EventEmitter<AutomationsEvent> for AutomationsPage {}

impl AutomationsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| ComposerInput::new("e.g. Morning project review", cx));
        let instructions_input =
            cx.new(|cx| ComposerInput::new("Describe what Komet should automate…", cx));
        let once_input = cx.new(|cx| ComposerInput::new("YYYY-MM-DD HH:MM (UTC)", cx));
        let timezone_input = cx.new(|cx| ComposerInput::new("IANA timezone (e.g. UTC)", cx));
        let debounce_input = cx.new(|cx| ComposerInput::new("Seconds (0–86400)", cx));
        let model_search_input = cx.new(|cx| ComposerInput::new("Search models…", cx));
        let search_input = cx.new(|cx| ComposerInput::new("Search automations…", cx));
        Self {
            state,
            automations: Vec::new(),
            runs: Vec::new(),
            loading: false,
            saving: false,
            error: None,
            form_error: None,
            task: None,
            name_input,
            instructions_input,
            once_input,
            timezone_input,
            debounce_input,
            model_search_input,
            search_input,
            tools_search_input: cx.new(|cx| ComposerInput::new("Search connected tools…", cx)),
            projects: Vec::new(),
            selected_targets: Vec::new(),
            project_menu_open: false,
            model_menu_open: false,
            trigger_menu_open: false,
            cadence_menu_open: false,
            interval_menu_open: false,
            time_menu_open: false,
            weekday_menu_open: false,
            timezone_menu_open: false,
            detail_actions_open: false,
            context_menu_automation: None,
            harnesses: Vec::new(),
            harness: None,
            models: Vec::new(),
            models_loading: false,
            models_error: None,
            model: None,
            composio_tools: Vec::new(),
            composio_tools_loading: false,
            composio_tools_error: None,
            composio_tools_task: None,
            selected_composio_tools: Vec::new(),
            form_open: false,
            editing_id: None,
            tools_menu_open: false,
            trigger_choice: TriggerChoice::Recurring,
            cadence: RecurrenceCadence::Daily { hour: 9, minute: 0 },
            delete_confirm: None,
            detail_automation: None,
            suggestion_offset: 0,
            runs_watch: None,
            pending_open_run: None,
        }
    }

    fn close_all_menus(&mut self) {
        self.project_menu_open = false;
        self.model_menu_open = false;
        self.tools_menu_open = false;
        self.trigger_menu_open = false;
        self.cadence_menu_open = false;
        self.interval_menu_open = false;
        self.time_menu_open = false;
        self.weekday_menu_open = false;
        self.timezone_menu_open = false;
        self.detail_actions_open = false;
        self.context_menu_automation = None;
    }

    pub fn on_shown(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
        self.load_composio_tools(cx);
        self.watch_runs(cx);
    }

    pub fn show_detail(&mut self, automation_id: String, cx: &mut Context<Self>) {
        self.close_all_menus();
        self.detail_automation = Some(automation_id);
        self.error = None;
        cx.notify();
    }

    fn show_overview(&mut self, cx: &mut Context<Self>) {
        self.close_all_menus();
        self.detail_automation = None;
        self.error = None;
        cx.notify();
    }

    fn project_display_name(&self, space_id: &str) -> String {
        self.projects
            .iter()
            .find(|space| space.id == space_id)
            .map(|space| space.display_name().to_string())
            .unwrap_or_else(|| space_id.to_string())
    }

    fn open_create(&mut self, cx: &mut Context<Self>) {
        self.close_all_menus();
        self.name_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.instructions_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.model = None;
        self.selected_composio_tools.clear();
        self.load_composio_tools(cx);
        self.trigger_choice = TriggerChoice::Recurring;
        self.editing_id = None;
        self.cadence = RecurrenceCadence::Daily { hour: 9, minute: 0 };
        let tomorrow = (Utc::now() + chrono::Duration::days(1))
            .format("%Y-%m-%d %H:%M")
            .to_string();
        self.once_input
            .update(cx, |input, cx| input.set_text(tomorrow, cx));
        self.timezone_input
            .update(cx, |input, cx| input.set_text("UTC", cx));
        self.debounce_input
            .update(cx, |input, cx| input.set_text("5", cx));
        if self.selected_targets.is_empty() && self.projects.len() == 1 {
            self.selected_targets.push(self.projects[0].id.clone());
        }
        self.form_open = true;
        self.form_error = None;
        self.error = None;
        cx.notify();
    }

    fn use_template(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.open_create(cx);
        if let Some(template) = AUTOMATION_TEMPLATES.iter().find(|t| t.id == id) {
            self.name_input
                .update(cx, |input, cx| input.set_text(template.name, cx));
            self.instructions_input
                .update(cx, |input, cx| input.set_text(template.instructions, cx));
            self.trigger_choice = TriggerChoice::Recurring;
            self.cadence = RecurrenceCadence::Daily { hour: 9, minute: 0 };
            self.timezone_input
                .update(cx, |input, cx| input.set_text("UTC", cx));
        }
        self.form_error = None;
        cx.notify();
    }

    fn open_edit(&mut self, automation_id: &str, cx: &mut Context<Self>) {
        let Some(automation) = self
            .automations
            .iter()
            .find(|item| item.id == automation_id)
            .cloned()
        else {
            self.error = Some("This automation is no longer available.".into());
            cx.notify();
            return;
        };
        self.close_all_menus();
        self.populate_form_from(&automation, Some(automation.id.clone()), cx);
    }

    fn duplicate_automation(&mut self, automation_id: &str, cx: &mut Context<Self>) {
        let Some(mut automation) = self
            .automations
            .iter()
            .find(|item| item.id == automation_id)
            .cloned()
        else {
            return;
        };
        self.close_all_menus();
        let copy_suffix = " (copy)";
        let max_base = AUTOMATION_NAME_MAX_CHARS.saturating_sub(copy_suffix.len());
        let base: String = automation.name.chars().take(max_base).collect();
        automation.name = format!("{base}{copy_suffix}");
        self.populate_form_from(&automation, None, cx);
    }

    fn populate_form_from(
        &mut self,
        automation: &Automation,
        editing_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.name_input
            .update(cx, |input, cx| input.set_text(automation.name.clone(), cx));
        self.instructions_input.update(cx, |input, cx| {
            input.set_text(automation.instructions.clone(), cx)
        });
        let harness_changed = self.harness != Some(automation.harness);
        self.harness = Some(automation.harness);
        self.model = automation.model.clone();
        if harness_changed || self.models.is_empty() {
            self.load_models(cx);
        }
        self.selected_targets = automation
            .targets
            .iter()
            .filter(|t| t.environment_id == "local")
            .map(|t| t.space_id.clone())
            .take(1)
            .collect();
        self.selected_composio_tools = automation.allowed_composio_tools.clone();
        self.load_composio_tools(cx);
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
                    AutomationEventKind::SessionCompleted => TriggerChoice::SessionCompleted,
                    AutomationEventKind::ProjectFilesChanged => TriggerChoice::ProjectFilesChanged,
                };
                self.debounce_input.update(cx, |input, cx| {
                    input.set_text(debounce_seconds.to_string(), cx)
                });
            }
        }
        self.editing_id = editing_id;
        self.form_open = true;
        self.form_error = None;
        self.error = None;
        cx.notify();
    }

    fn close_form(&mut self, cx: &mut Context<Self>) {
        self.close_all_menus();
        self.form_open = false;
        self.editing_id = None;
        self.form_error = None;
        cx.notify();
    }

    fn request_delete(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        self.close_all_menus();
        self.delete_confirm = Some((id, name));
        cx.notify();
    }

    fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some((id, _)) = self.delete_confirm.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            self.delete_confirm = None;
            cx.notify();
            return;
        };
        self.saving = true;
        self.error = None;
        self.form_error = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<serde_json::Value>(
                    methods::DELETE_AUTOMATION,
                    serde_json::json!({ "id": id }),
                )
                .await;
            this.update(cx, |page, cx| {
                page.saving = false;
                page.delete_confirm = None;
                match result {
                    Ok(_) => {
                        page.automations.retain(|a| a.id != id);
                        page.runs.retain(|r| r.automation_id != id);
                        if page.detail_automation.as_deref() == Some(id.as_str()) {
                            page.detail_automation = None;
                        }
                        if page.editing_id.as_deref() == Some(id.as_str()) {
                            page.form_open = false;
                            page.editing_id = None;
                        }
                    }
                    Err(err) => {
                        page.error = Some(format!("Could not delete automation: {err}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn create_from_prompt(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.close_all_menus();
        let instructions = self.instructions_input.read(cx).text().trim().to_string();
        if instructions.is_empty() {
            self.error = Some("Describe what this automation should do first.".into());
            cx.notify();
            return;
        }
        if self.selected_targets.len() != 1 {
            self.error = Some("Choose a local project above the prompt first.".into());
            cx.notify();
            return;
        }
        let name = automation_name_from_prompt(&instructions);
        self.name_input
            .update(cx, |input, cx| input.set_text(name, cx));
        self.editing_id = None;
        self.save_automation(false, cx);
    }

    fn save_automation(&mut self, from_modal: bool, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let set_err = |page: &mut Self, msg: String| {
            if from_modal {
                page.form_error = Some(msg.into());
            } else {
                page.error = Some(msg.into());
            }
        };
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            set_err(
                self,
                "The local engine is not available. Retry after it reconnects.".into(),
            );
            cx.notify();
            return;
        };
        let name = self.name_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            set_err(self, "Enter a name for this automation.".into());
            cx.notify();
            return;
        }
        if name.chars().count() > AUTOMATION_NAME_MAX_CHARS {
            set_err(
                self,
                format!("Name must be {AUTOMATION_NAME_MAX_CHARS} characters or fewer."),
            );
            cx.notify();
            return;
        }
        let instructions = self.instructions_input.read(cx).text().trim().to_string();
        if instructions.is_empty() {
            set_err(
                self,
                "Enter instructions describing what the agent should do.".into(),
            );
            cx.notify();
            return;
        }
        if instructions.chars().count() > AUTOMATION_INSTRUCTIONS_MAX_CHARS {
            set_err(
                self,
                format!(
                    "Instructions must be {AUTOMATION_INSTRUCTIONS_MAX_CHARS} characters or fewer."
                ),
            );
            cx.notify();
            return;
        }
        if self.selected_targets.len() != 1 || self.selected_targets[0].trim().is_empty() {
            set_err(self, "Choose one local project target.".into());
            cx.notify();
            return;
        }
        if !self
            .projects
            .iter()
            .any(|p| p.id == self.selected_targets[0])
        {
            set_err(
                self,
                "The selected project is no longer available. Choose another.".into(),
            );
            cx.notify();
            return;
        }
        let Some(harness) = self.harness else {
            set_err(
                self,
                "No installed and enabled agent harness is available on this engine.".into(),
            );
            cx.notify();
            return;
        };
        if !self.selected_composio_tools.is_empty()
            && !komet_harness::capabilities::supports_dynamic_mcp_bool(harness)
        {
            set_err(
                self,
                "The selected agent does not support connected tools in automations.".into(),
            );
            cx.notify();
            return;
        }
        // Only validate the model against the list once models have finished loading,
        // so saving an edit right after opening doesn't falsely reject a valid model.
        if let Some(model) = self.model.as_ref()
            && !self.models_loading
            && self.models_error.is_none()
            && !self.models.is_empty()
            && !self.models.iter().any(|available| &available.id == model)
        {
            set_err(
                self,
                "The selected model is no longer available. Choose another model or Default."
                    .into(),
            );
            cx.notify();
            return;
        }
        if !self.selected_composio_tools.is_empty() {
            if self.composio_tools_loading {
                set_err(
                    self,
                    "Wait for the connected tools list to finish loading.".into(),
                );
                cx.notify();
                return;
            }
            if let Some(error) = &self.composio_tools_error {
                set_err(self, format!("Cannot verify the selected tools: {error}"));
                cx.notify();
                return;
            }
            if self
                .selected_composio_tools
                .iter()
                .any(|selected| !self.composio_tools.iter().any(|(slug, _)| slug == selected))
            {
                set_err(
                    self,
                    "A selected connected tool is no longer available. Update the selection."
                        .into(),
                );
                cx.notify();
                return;
            }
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
                set_err(self, message.into());
                cx.notify();
                return;
            }
        };
        let existing = self
            .editing_id
            .as_deref()
            .and_then(|id| self.automations.iter().find(|a| a.id == id));
        let automation = Automation {
            id: existing
                .map(|a| a.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            version: existing.map(|a| a.version).unwrap_or(1),
            name,
            instructions,
            owner_environment_id: "local".to_string(),
            harness,
            model: self.model.clone(),
            allowed_composio_tools: self.selected_composio_tools.clone(),
            targets: self
                .selected_targets
                .iter()
                .map(|space_id| AutomationTarget {
                    environment_id: "local".to_string(),
                    space_id: space_id.clone(),
                })
                .collect(),
            trigger,
            mode: existing.map(|a| a.mode).unwrap_or_default(),
            enabled: existing.map(|a| a.enabled).unwrap_or(true),
            schedule_start_at: existing.and_then(|a| a.schedule_start_at),
        };
        self.error = None;
        self.form_error = None;
        self.saving = true;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<Automation>(
                    methods::SAVE_AUTOMATION,
                    serde_json::json!({ "automation": automation }),
                )
                .await;
            this.update(cx, |page, cx| {
                page.saving = false;
                match result {
                    Ok(saved) => {
                        let saved_id = saved.id.clone();
                        if let Some(existing) =
                            page.automations.iter_mut().find(|item| item.id == saved_id)
                        {
                            *existing = saved;
                        } else {
                            page.automations.insert(0, saved);
                        }
                        page.close_all_menus();
                        page.form_open = false;
                        page.editing_id = None;
                        page.name_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        page.instructions_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        if !from_modal {
                            page.detail_automation = Some(saved_id);
                        }
                    }
                    Err(error) => {
                        let msg = format!("Could not save automation: {error}");
                        if from_modal {
                            page.form_error = Some(msg.into());
                        } else {
                            page.error = Some(msg.into());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn set_enabled(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        self.saving = true;
        self.error = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<Automation>(
                    methods::SET_AUTOMATION_ENABLED,
                    serde_json::json!({ "id": id, "enabled": enabled }),
                )
                .await;
            this.update(cx, |page, cx| {
                page.saving = false;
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
                        page.error = Some(format!("Could not update automation: {error}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn open_run_session(
        &mut self,
        run_id: String,
        automation_id: String,
        chat_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(chat_id) = chat_id {
            self.pending_open_run = None;
            cx.emit(AutomationsEvent::OpenSession {
                chat_id,
                automation_id,
            });
        } else {
            self.pending_open_run = Some((run_id, automation_id));
        }
    }

    fn start_run(&mut self, id: String, open_session: bool, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self
            .automations
            .iter()
            .find(|a| a.id == id)
            .is_some_and(|a| !a.enabled)
        {
            self.error = Some("Enable this automation before running it.".into());
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        self.error = None;
        self.saving = true;
        let automation_id = id.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call_as::<AutomationRun>(
                    methods::RUN_AUTOMATION_NOW,
                    serde_json::json!({ "id": id }),
                )
                .await;
            this.update(cx, |page, cx| {
                page.saving = false;
                match result {
                    Ok(run) => {
                        let run_id = run.id.clone();
                        let chat_id = automation_run_chat_id(&run).map(str::to_string);
                        page.runs.retain(|existing| existing.id != run.id);
                        page.runs.insert(0, run);
                        page.runs.sort_by_key(|a| std::cmp::Reverse(a.started_at));
                        if open_session {
                            page.open_run_session(run_id, automation_id.clone(), chat_id, cx);
                        }
                    }
                    Err(error) => {
                        page.error = Some(format!("Could not start automation: {error}").into());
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
            self.models_loading = false;
            self.models_error = None;
            return;
        };
        self.models.clear();
        self.models_loading = true;
        self.models_error = None;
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
                if page.harness == Some(harness) {
                    page.models_loading = false;
                    match models {
                        Ok(models) => {
                            page.models = models;
                            page.model = selected_model;
                        }
                        Err(error) => {
                            page.models_error =
                                Some(format!("Could not load models: {error}").into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_composio_tools(&mut self, cx: &mut Context<Self>) {
        if self.composio_tools_loading {
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.composio_tools_error = Some("The local engine is unavailable.".into());
            return;
        };
        self.composio_tools_loading = true;
        self.composio_tools_error = None;
        self.composio_tools_task = Some(cx.spawn(async move |this, cx| {
            let result: Result<Vec<(String, String)>, String> = match engine
                .client()
                .call(methods::LIST_COMPOSIO_TOOLS, serde_json::json!({}))
                .await
            {
                Ok(value) => {
                    let parsed = value
                        .get("tools")
                        .and_then(serde_json::Value::as_array)
                        .ok_or_else(|| "Missing tools in Composio response".to_string())
                        .and_then(|tools| {
                            tools
                                .iter()
                                .map(|tool| {
                                    let slug = tool
                                        .get("slug")
                                        .and_then(serde_json::Value::as_str)
                                        .filter(|slug| !slug.trim().is_empty())
                                        .ok_or_else(|| {
                                            "Composio returned a tool without a name".to_string()
                                        })?
                                        .to_string();
                                    let description = tool
                                        .get("description")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string();
                                    Ok((slug, description))
                                })
                                .collect()
                        });
                    parsed
                }
                Err(error) => Err(format!("Could not load connected tools: {error}")),
            };
            let _ = this.update(cx, |page, cx| {
                page.composio_tools_loading = false;
                match result {
                    Ok(tools) => {
                        page.composio_tools = tools;
                        page.composio_tools_error = None;
                    }
                    Err(error) => {
                        page.composio_tools.clear();
                        page.composio_tools_error = Some(error.into());
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle_composio_tool(&mut self, slug: String, cx: &mut Context<Self>) {
        if self
            .selected_composio_tools
            .iter()
            .any(|selected| selected == &slug)
        {
            self.selected_composio_tools
                .retain(|selected| selected != &slug);
        } else {
            self.selected_composio_tools.push(slug);
            self.selected_composio_tools.sort();
        }
        cx.notify();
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
                let mut runs: Vec<AutomationRun> = engine
                    .client()
                    .call_as(
                        methods::LIST_AUTOMATION_RUNS,
                        serde_json::json!({ "limit": 100 }),
                    )
                    .await?;
                runs.sort_by_key(|a| std::cmp::Reverse(a.started_at));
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
                        if let Some(detail_id) = page.detail_automation.as_deref()
                            && !page.automations.iter().any(|a| a.id == detail_id)
                        {
                            page.detail_automation = None;
                        }
                        if page.selected_targets.is_empty() && page.projects.len() == 1 {
                            page.selected_targets.push(page.projects[0].id.clone());
                        }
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
                        page.error = Some(format!("Could not load automations: {err}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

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
                        runs.sort_by_key(|a| std::cmp::Reverse(a.started_at));
                        runs.truncate(100);
                        if this
                            .update(cx, |page, cx| {
                                let pending_chat = page.pending_open_run.as_ref().and_then(
                                    |(run_id, automation_id)| {
                                        runs.iter()
                                            .find(|run| &run.id == run_id)
                                            .and_then(automation_run_chat_id)
                                            .map(str::to_string)
                                            .map(|chat_id| (chat_id, automation_id.clone()))
                                    },
                                );
                                page.runs = runs;
                                if let Some((chat_id, automation_id)) = pending_chat {
                                    page.pending_open_run = None;
                                    cx.emit(AutomationsEvent::OpenSession {
                                        chat_id,
                                        automation_id,
                                    });
                                }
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

    // -----------------------------------------------------------------------
    // Shared Picker Builders (used by both Empty State Composer & Modal Form)
    // -----------------------------------------------------------------------

    fn build_project_menu(
        &self,
        id_prefix: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let mut menu = div()
            .id(SharedString::from(format!("{id_prefix}-menu")))
            .w(px(260.0))
            .h(px(automation_dropdown_height(self.projects.len())))
            .overflow_y_scroll()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(theme))
            .shadow_lg()
            .p(px(4.0))
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.project_menu_open = false;
                cx.notify();
            }));
        if self.projects.is_empty() {
            menu = menu.child(
                div()
                    .px(px(10.0))
                    .py(px(10.0))
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child("No local projects are available."),
            );
        }
        for space in &self.projects {
            let id = space.id.clone();
            let selected = self.selected_targets.first() == Some(&space.id);
            let row_id = format!("{id_prefix}-option-{}", space.id);
            menu = menu.child(
                popover::menu_row(theme, selected, row_id.clone(), cx.entity_id())
                    .id(SharedString::from(row_id))
                    .role(gpui::Role::Button)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        select_automation_project(&mut this.selected_targets, id.clone());
                        this.project_menu_open = false;
                        this.error = None;
                        this.form_error = None;
                        cx.notify();
                    }))
                    .child(
                        crate::icons::icon(crate::icons::FOLDER)
                            .size(px(14.0))
                            .text_color(if selected {
                                theme.accent
                            } else {
                                theme.text_muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(space.display_name().to_string())),
                    )
                    .when(selected, |row| {
                        row.child(
                            crate::icons::icon(crate::icons::CHECK)
                                .size(px(13.0))
                                .text_color(theme.accent),
                        )
                    }),
            );
        }
        menu
    }

    fn build_model_menu(
        &self,
        id_prefix: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let harness_name = self
            .harness
            .map(|h| h.display_name())
            .unwrap_or("No agent available");
        let query = self
            .model_search_input
            .read(cx)
            .text()
            .trim()
            .to_lowercase();
        let mut provider_rail = div()
            .w(px(46.0))
            .h(px(320.0))
            .flex_none()
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(4.0));
        for harness in &self.harnesses {
            let harness_id = *harness;
            let selected = self.harness == Some(harness_id);
            provider_rail = provider_rail.child(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-provider-{harness_id:?}"
                    )))
                    .relative()
                    .size(px(36.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(selected, |el| el.bg(theme.accent.opacity(0.12)))
                    .when(!selected, |el| {
                        el.hover(|style| style.bg(theme.surface_raised))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.harness != Some(harness_id) {
                            this.harness = Some(harness_id);
                            this.model = None;
                            this.load_models(cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        crate::icons::icon(crate::pickers::harness_brand_icon(harness_id).0)
                            .size(px(18.0))
                            .text_color(if selected {
                                theme.accent
                            } else {
                                theme.text_muted
                            }),
                    )
                    .when(selected, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(0.0))
                                .top(px(8.0))
                                .bottom(px(8.0))
                                .w(px(2.0))
                                .rounded(px(1.0))
                                .bg(theme.accent),
                        )
                    }),
            );
        }
        let default_id = format!("{id_prefix}-model-default");
        let is_default = self.model.is_none();
        div()
            .id(SharedString::from(format!("{id_prefix}-model-menu")))
            .w(px(360.0))
            .h(px(320.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(theme))
            .shadow_lg()
            .flex()
            .flex_row()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.model_menu_open = false;
                cx.notify();
            }))
            .child(provider_rail)
            .child(
                div()
                    .h(px(320.0))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .border_l_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .h(px(40.0))
                            .flex_none()
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                crate::icons::icon(crate::icons::MAGNIFER)
                                    .size(px(14.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.0))
                                    .child(self.model_search_input.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-model-list")))
                            .overflow_y_scroll()
                            .flex_1()
                            .min_h_0()
                            .p(px(6.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                popover::menu_row(
                                    theme,
                                    is_default,
                                    default_id.clone(),
                                    cx.entity_id(),
                                )
                                .id(SharedString::from(default_id))
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.model = None;
                                    this.model_menu_open = false;
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.0))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child("Default"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(theme.text_muted)
                                                .child(format!("Use {harness_name} default")),
                                        ),
                                )
                                .when(is_default, |row| {
                                    row.child(
                                        crate::icons::icon(crate::icons::CHECK)
                                            .size(px(13.0))
                                            .text_color(theme.accent),
                                    )
                                }),
                            )
                            .when(self.models_loading, |list| {
                                list.child(
                                    div()
                                        .p(px(10.0))
                                        .text_size(px(11.5))
                                        .text_color(theme.text_muted)
                                        .child("Loading models…"),
                                )
                            })
                            .when(self.models_error.is_some(), |list| {
                                list.child(
                                    div()
                                        .p(px(10.0))
                                        .text_size(px(11.5))
                                        .text_color(theme.danger_muted)
                                        .child(self.models_error.clone().unwrap_or_default()),
                                )
                            })
                            .children(
                                self.models
                                    .iter()
                                    .filter(|m| {
                                        query.is_empty()
                                            || m.label.to_lowercase().contains(&query)
                                            || m.id.to_lowercase().contains(&query)
                                    })
                                    .cloned()
                                    .map(|model| {
                                        let is_selected = self.model.as_deref() == Some(&model.id);
                                        let id = model.id.clone();
                                        let row_id = format!("{id_prefix}-model-opt-{id}");
                                        popover::menu_row(
                                            theme,
                                            is_selected,
                                            row_id.clone(),
                                            cx.entity_id(),
                                        )
                                        .id(SharedString::from(row_id))
                                        .role(gpui::Role::Button)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.model = Some(id.clone());
                                            this.model_menu_open = false;
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap(px(1.0))
                                                .child(
                                                    div()
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme.text)
                                                        .truncate()
                                                        .child(SharedString::from(model.label)),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_muted)
                                                        .child(harness_name),
                                                ),
                                        )
                                        .when(
                                            is_selected,
                                            |row| {
                                                row.child(
                                                    crate::icons::icon(crate::icons::CHECK)
                                                        .size(px(13.0))
                                                        .text_color(theme.accent),
                                                )
                                            },
                                        )
                                    }),
                            )
                            .when(
                                !self.models_loading
                                    && self.models_error.is_none()
                                    && self.models.is_empty(),
                                |list| {
                                    list.child(
                                        div()
                                            .p(px(10.0))
                                            .text_size(px(11.5))
                                            .text_color(theme.text_muted)
                                            .child("No models reported for this agent."),
                                    )
                                },
                            ),
                    ),
            )
    }

    fn toggle_tools_menu(&mut self, cx: &mut Context<Self>) {
        let open = !self.tools_menu_open;
        self.close_all_menus();
        self.tools_menu_open = open;
        if open {
            self.tools_search_input
                .update(cx, |input, cx| input.set_text("", cx));
            if self.composio_tools.is_empty() && !self.composio_tools_loading {
                self.load_composio_tools(cx);
            }
        }
        cx.notify();
    }

    fn build_composio_tools_menu(
        &self,
        id_prefix: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let query = self
            .tools_search_input
            .read(cx)
            .text()
            .trim()
            .to_lowercase();
        div()
            .id(SharedString::from(format!("{id_prefix}-menu")))
            .w(px(340.0))
            .h(px(300.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(theme))
            .shadow_lg()
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.tools_menu_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .h(px(40.0))
                    .flex_none()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        crate::icons::icon(crate::icons::MAGNIFER)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.0))
                            .child(self.tools_search_input.clone()),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-list")))
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .p(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(self.composio_tools_loading, |list| {
                        list.child(
                            div()
                                .p(px(10.0))
                                .text_size(px(11.5))
                                .text_color(theme.text_muted)
                                .child("Loading connected tools…"),
                        )
                    })
                    .when_some(self.composio_tools_error.clone(), |list, error| {
                        list.child(
                            div()
                                .p(px(10.0))
                                .text_size(px(11.5))
                                .text_color(theme.danger_muted)
                                .child(error),
                        )
                    })
                    .children(
                        self.composio_tools
                            .iter()
                            .filter(|(slug, description)| {
                                query.is_empty()
                                    || slug.to_lowercase().contains(&query)
                                    || description.to_lowercase().contains(&query)
                            })
                            .cloned()
                            .map(|(slug, description)| {
                                let selected = self
                                    .selected_composio_tools
                                    .iter()
                                    .any(|tool| tool == &slug);
                                let row_id = format!("{id_prefix}-tool-{slug}");
                                let selected_slug = slug.clone();
                                popover::menu_row(theme, selected, row_id.clone(), cx.entity_id())
                                    .id(SharedString::from(row_id))
                                    .role(gpui::Role::Button)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_composio_tool(selected_slug.clone(), cx);
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(slug),
                                            )
                                            .when(!description.is_empty(), |row| {
                                                row.child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_muted)
                                                        .truncate()
                                                        .child(description),
                                                )
                                            }),
                                    )
                                    .when(selected, |row| {
                                        row.child(
                                            crate::icons::icon(crate::icons::CHECK)
                                                .size(px(13.0))
                                                .text_color(theme.accent),
                                        )
                                    })
                            }),
                    )
                    .when(
                        !self.composio_tools_loading
                            && self.composio_tools_error.is_none()
                            && self.composio_tools.is_empty(),
                        |list| {
                            list.child(
                                div()
                                    .p(px(10.0))
                                    .text_size(px(11.5))
                                    .text_color(theme.text_muted)
                                    .child("No connected tools are available."),
                            )
                        },
                    ),
            )
            .child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "{} selected · only these connected tools can run",
                        self.selected_composio_tools.len()
                    ))
                    .when(!self.selected_composio_tools.is_empty(), |footer| {
                        footer.child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-clear")))
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .text_color(theme.text)
                                .hover(|style| style.text_color(theme.danger_muted))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_composio_tools.clear();
                                    cx.notify();
                                }))
                                .child("Clear"),
                        )
                    }),
            )
    }

    fn selected_project_label(&self) -> String {
        self.selected_targets
            .first()
            .and_then(|selected| self.projects.iter().find(|space| &space.id == selected))
            .map(|space| space.display_name().to_string())
            .unwrap_or_else(|| {
                if self.selected_targets.is_empty() {
                    "Choose a project".to_string()
                } else {
                    "Project unavailable".to_string()
                }
            })
    }

    fn selected_model_label(&self, local_engine_available: bool) -> String {
        if !local_engine_available {
            return "Engine unavailable".into();
        }
        if self.harness.is_none() {
            return "No agent available".into();
        }
        self.model
            .as_ref()
            .and_then(|id| self.models.iter().find(|m| &m.id == id))
            .map(|m| m.label.clone())
            .unwrap_or_else(|| {
                if let Some(id) = self.model.as_ref() {
                    id.clone()
                } else {
                    "Default model".to_string()
                }
            })
    }

    // -----------------------------------------------------------------------
    // Detail View (Screenshots 2, 3, 5)
    // -----------------------------------------------------------------------

    fn render_detail(
        &self,
        automation: &Automation,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = Utc::now();
        let all_runs: Vec<&AutomationRun> = self
            .runs
            .iter()
            .filter(|run| run.automation_id == automation.id)
            .collect();
        let visible_runs: Vec<&AutomationRun> = all_runs.iter().copied().take(50).collect();
        let grouped = group_runs_by_date(&visible_runs, now);

        let id_for_toggle = automation.id.clone();
        let enabled_next = !automation.enabled;

        let mut runs_list = div().flex().flex_col().gap(px(14.0));
        if visible_runs.is_empty() {
            runs_list = runs_list.child(
                div()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_card_surface(theme))
                    .px(px(12.0))
                    .py(px(9.0))
                    .flex()
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("No completed or running automation runs yet."),
            );
        } else {
            for (date_label, items) in grouped {
                let mut group_card = div()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_card_surface(theme))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(8.0))
                            .border_b_1()
                            .border_color(theme.border.opacity(0.6))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(date_label),
                    );
                for (row_idx, run) in items.into_iter().enumerate() {
                    let status_color = run_status_color(run.status, theme);
                    let rel_time = format_relative_time(run.started_at, now);
                    let duration = format_duration(run.started_at, run.finished_at);
                    let run_id_for_open = run.id.clone();
                    let automation_id_for_open = automation.id.clone();
                    let chat_id_for_open = automation_run_chat_id(run).map(str::to_string);
                    let mut entry = div()
                        .id(SharedString::from(format!(
                            "automation-detail-run-{}",
                            run.id
                        )))
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.surface_raised.opacity(0.55)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_run_session(
                                run_id_for_open.clone(),
                                automation_id_for_open.clone(),
                                chat_id_for_open.clone(),
                                cx,
                            );
                        }))
                        .px(px(14.0))
                        .py(px(12.0))
                        .when(row_idx > 0, |el| {
                            el.border_t_1().border_color(theme.border.opacity(0.5))
                        })
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .size(px(8.0))
                                                .flex_none()
                                                .rounded_full()
                                                .bg(status_color),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(automation.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "· {}",
                                                    connected_tools_label(
                                                        &automation.allowed_composio_tools,
                                                    )
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .flex_none()
                                        .child(render_status_pill(
                                            run_status_label(run.status),
                                            status_color,
                                            false,
                                        ))
                                        .when_some(duration, |el, dur| {
                                            el.child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(theme.text_faint)
                                                    .child(dur),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme.text_muted)
                                                .child(rel_time),
                                        ),
                                ),
                        );
                    for (t_idx, target) in run.targets.iter().enumerate() {
                        let project_name = self.project_display_name(&target.target.space_id);
                        let mut target_row = div()
                            .pl(px(18.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(
                                        crate::icons::icon(crate::icons::FOLDER)
                                            .size(px(12.0))
                                            .flex_none(),
                                    )
                                    .child(project_name)
                                    .child("·")
                                    .child(target_status_label(target.status))
                                    .when_some(target.detail.as_ref(), |el, detail| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(theme.text_faint)
                                                .child(format!("— {detail}")),
                                        )
                                    }),
                            );
                        if let Some(chat_id) = target.chat_id.as_ref() {
                            let chat_id = chat_id.clone();
                            let automation_id = automation.id.clone();
                            target_row = target_row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "automation-detail-open-session-{}-{t_idx}",
                                        run.id
                                    )))
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .flex_none()
                                    .rounded(px(6.0))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .hover(|style| style.bg(theme.surface_raised))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(AutomationsEvent::OpenSession {
                                            chat_id: chat_id.clone(),
                                            automation_id: automation_id.clone(),
                                        });
                                    }))
                                    .child("Open session"),
                            );
                        }
                        entry = entry.child(target_row);
                    }
                    group_card = group_card.child(entry);
                }
                runs_list = runs_list.child(group_card);
            }
        }

        div()
            .id("automation-detail-page")
            .w_full()
            .flex_1()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .max_w(px(860.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(28.0))
                    .pb(px(40.0))
                    .flex()
                    .flex_col()
                    .gap(px(24.0))
                    // Summary
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(21.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .line_clamp(2)
                                    .child(automation.name.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        render_toggle_switch(
                                            "automation-detail-toggle",
                                            automation.enabled,
                                            self.saving,
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_enabled(
                                                id_for_toggle.clone(),
                                                enabled_next,
                                                cx,
                                            );
                                        })),
                                    )
                            )
                            .child(
                                div()
                                    .self_start()
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_card_surface(theme))
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child(
                                        crate::icons::icon(crate::icons::CLOCK)
                                            .size(px(12.0)),
                                    )
                                    .child(trigger_pill_label(&automation.trigger)),
                            ),
                    )
                    // Instructions section
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("Instructions"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_muted)
                                            .child("The guidance this automation follows when it runs."),
                                    ),
                            )
                            .child(
                                div()
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_card_surface(theme))
                                    .px(px(12.0))
                                    .py(px(10.0))
                                    .text_size(px(13.0))
                                    .line_height(px(20.0))
                                    .text_color(theme.text)
                                    .child(automation.instructions.clone()),
                            ),
                    )
                    // Runs section
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("Runs"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_muted)
                                            .child("Recent activity and outcomes for this automation."),
                                    ),
                            )
                            .child(runs_list),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Overview / List View (Screenshot 1)
    // -----------------------------------------------------------------------

    fn render_overview(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let now = Utc::now();
        let search_query = self.search_input.read(cx).text().to_string();

        let visible: Vec<&Automation> = self
            .automations
            .iter()
            .filter(|a| automation_matches_query(a, &search_query, &self.projects))
            .collect();

        // Recent runs across visible/all automations
        let recent_runs: Vec<&AutomationRun> = self.runs.iter().take(20).collect();
        let grouped_runs = group_runs_by_date(&recent_runs, now);

        let mut list = div().flex().flex_col().gap(px(10.0));
        if visible.is_empty() {
            list = list.child(
                div()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_card_surface(theme))
                    .p(px(22.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("No automations match your search"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Try another search."),
                            ),
                    )
                    .child(
                        div()
                            .id("automation-clear-filters")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(theme.border)
                            .px(px(10.0))
                            .py(px(6.0))
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .hover(|style| style.bg(theme.surface_raised))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.search_input
                                    .update(cx, |input, cx| input.set_text("", cx));
                                cx.notify();
                            }))
                            .child("Clear search"),
                    ),
            );
        } else {
            for automation in visible {
                let latest = self.runs.iter().find(|r| r.automation_id == automation.id);
                let id_for_detail = automation.id.clone();
                let id_for_context_menu = automation.id.clone();
                let id_for_context_open = automation.id.clone();
                let context_menu_open =
                    self.context_menu_automation.as_deref() == Some(automation.id.as_str());
                let target_names = automation
                    .targets
                    .iter()
                    .map(|t| self.project_display_name(&t.space_id))
                    .collect::<Vec<_>>()
                    .join(", ");
                let (state_label, state_color) = if let Some(run) = latest {
                    (
                        format!(
                            "{} · {}",
                            run_status_label(run.status),
                            format_relative_time(run.started_at, now)
                        ),
                        run_status_color(run.status, theme),
                    )
                } else if automation.enabled {
                    ("Idle".to_string(), theme.text_muted)
                } else {
                    ("Paused".to_string(), theme.text_faint)
                };

                let context_menu = div()
                    .id(SharedString::from(format!(
                        "automation-context-menu-{}",
                        automation.id
                    )))
                    .w(px(184.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_dropdown_surface(theme))
                    .shadow_lg()
                    .p(px(4.0))
                    .flex()
                    .flex_col()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.context_menu_automation = None;
                        cx.notify();
                    }))
                    .child(
                        popover::menu_row(
                            theme,
                            false,
                            format!("automation-context-edit-{}", automation.id),
                            cx.entity_id(),
                        )
                        .id(SharedString::from(format!(
                            "automation-context-edit-{}",
                            automation.id
                        )))
                        .role(gpui::Role::Button)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_edit(&id_for_context_menu, cx);
                        }))
                        .child(crate::icons::icon(crate::icons::PEN_NEW_SQUARE).size(px(14.0)))
                        .child("Edit"),
                    )
                    .child(
                        popover::menu_row(
                            theme,
                            false,
                            format!("automation-context-delete-{}", automation.id),
                            cx.entity_id(),
                        )
                        .id(SharedString::from(format!(
                            "automation-context-delete-{}",
                            automation.id
                        )))
                        .role(gpui::Role::Button)
                        .text_color(theme.danger_muted)
                        .on_click(cx.listener({
                            let id = automation.id.clone();
                            let name = automation.name.clone();
                            move |this, _, _, cx| this.request_delete(id.clone(), name.clone(), cx)
                        }))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(14.0))
                                .text_color(theme.danger_muted),
                        )
                        .child("Delete"),
                    );

                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "automation-card-{}",
                            automation.id
                        )))
                        .relative()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(automation_card_surface(theme))
                        .p(px(14.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(14.0))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu_automation = Some(id_for_context_open.clone());
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "automation-open-detail-{}",
                                    automation.id
                                )))
                                .aria_label(format!(
                                    "Open automation details for {}",
                                    automation.name
                                ))
                                .role(gpui::Role::Button)
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .rounded(px(7.0))
                                .p(px(4.0))
                                .hover(|style| style.bg(theme.surface_raised.opacity(0.65)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_detail(id_for_detail.clone(), cx);
                                }))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                // Top row: name + trigger pill
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if automation.enabled {
                                                    theme.text
                                                } else {
                                                    theme.text_muted
                                                })
                                                .truncate()
                                                .child(automation.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(theme.accent.opacity(0.32))
                                                .bg(theme.accent.opacity(0.10))
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.accent)
                                                .child(trigger_pill_label(&automation.trigger)),
                                        ),
                                )
                                // Bottom row: connected tools · project · agent + latest status
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .min_w_0()
                                                .text_size(px(12.0))
                                                .text_color(theme.text_muted)
                                                .child(connected_tools_label(
                                                    &automation.allowed_composio_tools,
                                                ))
                                                .child("·")
                                                .child(div().truncate().child(target_names))
                                                .child("·")
                                                .child(automation.harness.display_name()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .flex()
                                                .items_center()
                                                .gap(px(5.0))
                                                .text_size(px(11.5))
                                                .text_color(state_color)
                                                .child(
                                                    div()
                                                        .size(px(6.0))
                                                        .rounded_full()
                                                        .bg(state_color),
                                                )
                                                .child(state_label),
                                        ),
                                ),
                        )
                        .when(context_menu_open, |el| {
                            el.child(anchored_below_end_opaque(
                                format!("automation-context-menu-layer-{}", automation.id),
                                context_menu.into_any_element(),
                                4,
                            ))
                        }),
                );
            }
        }

        // Global Recent Runs section
        let mut runs_section = div().flex().flex_col().gap(px(10.0));
        if grouped_runs.is_empty() {
            runs_section = runs_section.child(
                div()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_card_surface(theme))
                    .px(px(16.0))
                    .py(px(14.0))
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child("No runs yet."),
            );
        } else {
            for (date_label, items) in grouped_runs {
                let mut group = div()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_card_surface(theme))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(7.0))
                            .border_b_1()
                            .border_color(theme.border.opacity(0.6))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(date_label),
                    );
                for (idx, run) in items.into_iter().enumerate() {
                    let auto_name = self
                        .automations
                        .iter()
                        .find(|a| a.id == run.automation_id)
                        .map(|a| a.name.clone())
                        .unwrap_or_else(|| "Deleted automation".to_string());
                    let run_id_for_open = run.id.clone();
                    let automation_id_for_open = run.automation_id.clone();
                    let status_color = run_status_color(run.status, theme);
                    let rel = format_relative_time(run.started_at, now);
                    let chat_id_for_open = automation_run_chat_id(run).map(str::to_string);
                    group = group.child(
                        div()
                            .id(SharedString::from(format!(
                                "automation-recent-run-{}",
                                run.id
                            )))
                            .px(px(14.0))
                            .py(px(10.0))
                            .when(idx > 0, |el| {
                                el.border_t_1().border_color(theme.border.opacity(0.5))
                            })
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.surface_raised.opacity(0.55)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_run_session(
                                    run_id_for_open.clone(),
                                    automation_id_for_open.clone(),
                                    chat_id_for_open.clone(),
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(9.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .flex_none()
                                            .rounded_full()
                                            .bg(status_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .truncate()
                                            .child(auto_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_muted)
                                            .child(run_status_label(run.status)),
                                    ),
                            )
                            .child(
                                div().flex().items_center().gap(px(10.0)).flex_none().child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.text_faint)
                                        .child(rel),
                                ),
                            ),
                    );
                }
                runs_section = runs_section.child(group);
            }
        }

        div()
            .id("automations-overview-scroll")
            .w_full()
            .flex_1()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .max_w(px(860.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(22.0))
                    .pb(px(40.0))
                    .flex()
                    .flex_col()
                    .gap(px(24.0))
                    // Search
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .w(px(260.0))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(theme))
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        crate::icons::icon(crate::icons::MAGNIFER)
                                            .size(px(13.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .child(self.search_input.clone()),
                                    ),
                            ),
                    )
                    // Automations list
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("Automations"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.text_muted)
                                            .child("Agents that run on a schedule or when events happen."),
                                    ),
                            )
                            .child(list),
                    )
                    // Global Runs section
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("Runs"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.text_muted)
                                            .child("Recent activity from your automations."),
                                    ),
                            )
                            .child(runs_section),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Empty State / Prompt Creation Hub (Screenshot 6)
    // -----------------------------------------------------------------------

    fn render_empty_state(
        &self,
        local_engine_available: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let can_pick_model = local_engine_available && self.harness.is_some();
        let has_prompt = !self.instructions_input.read(cx).text().trim().is_empty();
        let has_project = self.selected_targets.len() == 1;
        let can_submit = has_prompt && has_project && local_engine_available && !self.saving;
        let suggestions = automation_suggestions(self.suggestion_offset);
        let selected_project_name = self.selected_project_label();
        let selected_model_label = self.selected_model_label(local_engine_available);
        let project_menu = self.build_project_menu("automation-prompt-project", theme, cx);
        let model_menu = self.build_model_menu("automation-prompt", theme, cx);

        div()
            .w_full()
            .flex_1()
            .px(px(28.0))
            .pb(px(22.0))
            .flex()
            .flex_col()
            .justify_between()
            .items_center()
            // Hero
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(12.0))
                            .mb(px(18.0))
                            .child(
                                div()
                                    .size(px(40.0))
                                    .rounded(px(11.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_card_surface(theme))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        crate::icons::icon(crate::icons::CLOCK)
                                            .size(px(18.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .child(
                                div()
                                    .mb(px(14.0))
                                    .size(px(44.0))
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(theme.accent.opacity(0.4))
                                    .bg(theme.accent.opacity(0.10))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        crate::icons::icon(crate::icons::CHECKLIST)
                                            .size(px(20.0))
                                            .text_color(theme.accent),
                                    ),
                            )
                            .child(
                                div()
                                    .size(px(40.0))
                                    .rounded(px(11.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_card_surface(theme))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        crate::icons::icon(crate::icons::AUTOMATION)
                                            .size(px(18.0))
                                            .text_color(theme.text_muted),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(22.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Automate anything with Komet"),
                    )
                    .child(
                        div()
                            .mt(px(7.0))
                            .max_w(px(450.0))
                            .text_align(gpui::TextAlign::Center)
                            .text_size(px(13.0))
                            .line_height(px(19.0))
                            .text_color(theme.text_muted)
                            .child("Run workflows on a custom schedule or when specific events happen and inspect every run directly in Komet."),
                    )
                    .child(
                        div()
                            .id("automation-create-empty")
                            .aria_label("Create an automation")
                            .role(gpui::Role::Button)
                            .mt(px(20.0))
                            .cursor_pointer()
                            .rounded(px(9.0))
                            .bg(theme.accent)
                            .px(px(18.0))
                            .py(px(9.0))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.on_solid)
                            .hover(|style| style.opacity(0.9))
                            .on_click(cx.listener(|this, _, _, cx| this.open_create(cx)))
                            .child(
                                crate::icons::icon(crate::icons::PLUS)
                                    .size(px(14.0))
                                    .text_color(theme.on_solid),
                            )
                            .child("Create"),
                    ),
            )
            // Suggestions + prompt composer
            .child(
                div()
                    .w_full()
                    .max_w(px(740.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("Suggested for you"),
                            )
                            .child(
                                div()
                                    .id("automation-suggestions-shuffle")
                                    .aria_label("Show different automation suggestions")
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .rounded(px(6.0))
                                    .p(px(5.0))
                                    .text_color(theme.text_muted)
                                    .hover(|style| {
                                        style.bg(theme.surface_raised).text_color(theme.text)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.suggestion_offset = (this.suggestion_offset + 1)
                                            % AUTOMATION_TEMPLATES.len();
                                        cx.notify();
                                    }))
                                    .child(
                                        crate::icons::icon(crate::icons::SWITCH).size(px(13.0)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .grid()
                            .grid_cols(3)
                            .gap(px(9.0))
                            .children(suggestions.into_iter().map(|template| {
                                let id = template.id;
                                let icon = match id {
                                    "project-summary" => crate::icons::FOLDER_WITH_FILES,
                                    "issue-triage" => crate::icons::PULL_REQUEST,
                                    "changelog-draft" => crate::icons::DOCUMENT,
                                    _ => crate::icons::LIST,
                                };
                                div()
                                    .id(SharedString::from(format!("automation-template-{id}")))
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_dashed()
                                    .border_color(theme.border)
                                    .bg(automation_card_surface(theme))
                                    .p(px(12.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .hover(|style| {
                                        style
                                            .bg(theme.surface_raised)
                                            .border_color(theme.accent.opacity(0.5))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.use_template(id, cx);
                                    }))
                                    .child(
                                        div()
                                            .size(px(28.0))
                                            .rounded(px(7.0))
                                            .bg(theme.accent.opacity(0.12))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                crate::icons::icon(icon)
                                                    .size(px(15.0))
                                                    .text_color(theme.accent),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .truncate()
                                            .child(template.name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .line_height(px(16.0))
                                            .text_color(theme.text_muted)
                                            .line_clamp(2)
                                            .child(template.description),
                                    )
                            })),
                    )
                    // Prompt composer
                    .child(
                        div()
                            .mt(px(4.0))
                            .w_full()
                            .rounded(px(18.0))
                            .bg(theme.glossy_bg(theme.input_glass_bg()))
                            .border_1()
                            .border_color(theme.border)
                            .shadow(if theme.is_frost() {
                                theme.glossy_rim_shadow()
                            } else {
                                theme.glossy_shadow()
                            })
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            // Input area
                            .child(
                                div()
                                    .min_h(px(70.0))
                                    .px(px(14.0))
                                    .pt(px(14.0))
                                    .pb(px(4.0))
                                    .text_size(px(14.0))
                                    .child(self.instructions_input.clone()),
                            )
                            // Bottom toolbar
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(4.0))
                                    .pl(px(10.0))
                                    .pr(px(10.0))
                                    .pt(px(2.0))
                                    .pb(px(6.0))
                                    // Left control: project
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            // Project selector
                                            .child(
                                                div()
                                                    .relative()
                                                    .child(
                                                        div()
                                                            .id("automation-prompt-project")
                                                            .role(gpui::Role::Button)
                                                            .cursor_pointer()
                                                            .rounded(px(7.0))
                                                            .px(px(8.0))
                                                            .py(px(5.0))
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(5.0))
                                                            .text_size(px(11.5))
                                                            .text_color(if has_project {
                                                                theme.text_muted
                                                            } else {
                                                                theme.text
                                                            })
                                                            .hover(|s| {
                                                                s.bg(theme.surface_raised)
                                                                    .text_color(theme.text)
                                                            })
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    let open =
                                                                        !this.project_menu_open;
                                                                    this.close_all_menus();
                                                                    this.project_menu_open = open;
                                                                    cx.notify();
                                                                },
                                                            ))
                                                            .child(
                                                                crate::icons::icon(
                                                                    crate::icons::FOLDER,
                                                                )
                                                                .size(px(12.0)),
                                                            )
                                                            .child(selected_project_name)
                                                            .child(
                                                                crate::icons::icon(
                                                                    crate::icons::ALT_ARROW_DOWN,
                                                                )
                                                                .size(px(10.0)),
                                                            ),
                                                    )
                                                    .when(self.project_menu_open, |trigger| {
                                                        trigger.child(
                                                            popover::anchored_menu_above_unfrosted(
                                                                "automation-prompt-project-popover",
                                                                project_menu.into_any_element(),
                                                                None,
                                                            ),
                                                        )
                                                    }),
                                            )
                                            ,
                                    )
                                    // Right: model picker + submit button
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .relative()
                                                    .child(
                                                        div()
                                                            .id("automation-prompt-model")
                                                            .role(gpui::Role::Button)
                                                            .when(can_pick_model, |el| {
                                                                el.cursor_pointer().hover(|s| {
                                                                    s.bg(theme.surface_raised)
                                                                })
                                                            })
                                                            .when(!can_pick_model, |el| {
                                                                el.opacity(0.5)
                                                            })
                                                            .rounded(px(7.0))
                                                            .px(px(8.0))
                                                            .py(px(5.0))
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(5.0))
                                                            .text_size(px(11.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(theme.text)
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if can_pick_model {
                                                                        let open =
                                                                            !this.model_menu_open;
                                                                        this.close_all_menus();
                                                                        this.model_menu_open = open;
                                                                        this.model_search_input
                                                                            .update(
                                                                                cx,
                                                                                |input, cx| {
                                                                                    input.set_text(
                                                                                        "", cx,
                                                                                    )
                                                                                },
                                                                            );
                                                                        if this.models.is_empty() {
                                                                            this.load_models(cx);
                                                                        }
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                            .when_some(
                                                                self.harness,
                                                                |el, harness| {
                                                                    el.child(
                                                                        crate::icons::icon(
                                                                            crate::pickers::harness_brand_icon(
                                                                                harness,
                                                                            )
                                                                            .0,
                                                                        )
                                                                        .size(px(13.0))
                                                                        .text_color(theme.accent),
                                                                    )
                                                                },
                                                            )
                                                            .child(selected_model_label)
                                                            .when(can_pick_model, |el| {
                                                                el.child(
                                                                    crate::icons::icon(
                                                                        crate::icons::ALT_ARROW_DOWN,
                                                                    )
                                                                    .size(px(10.0))
                                                                    .text_color(theme.text_muted),
                                                                )
                                                            }),
                                                    )
                                                    .when(
                                                        self.model_menu_open && can_pick_model,
                                                        |trigger| {
                                                            trigger.child(
                                                                anchored_above_end_opaque(
                                                                    "automation-prompt-model-popover",
                                                                    model_menu.into_any_element(),
                                                                ),
                                                            )
                                                        },
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("automation-prompt-submit")
                                                    .aria_label("Create automation from prompt")
                                                    .role(gpui::Role::Button)
                                                    .size(px(28.0))
                                                    .flex_none()
                                                    .rounded_full()
                                                    .bg(theme.text)
                                                    .when(can_submit, |el| {
                                                        el.cursor_pointer()
                                                            .hover(|s| s.opacity(0.88))
                                                    })
                                                    .when(!can_submit, |el| el.opacity(0.4))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.create_from_prompt(cx);
                                                    }))
                                                    .child(
                                                        crate::icons::icon(crate::icons::ARROW_UP)
                                                            .size(px(14.0))
                                                            .text_color(theme.bg),
                                                    ),
                                            ),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Create / Edit Modal (Screenshot 4) — crisp opaque dialog, zero blur haze
    // -----------------------------------------------------------------------

    fn render_form(
        &mut self,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.form_open {
            return None;
        }
        let theme = automation_theme(Theme::of(cx).clone());
        let local_engine_available = self.state.read(cx).local_engine().is_some();
        let is_editing = self.editing_id.is_some();
        let editing_name = self
            .editing_id
            .as_deref()
            .and_then(|id| self.automations.iter().find(|a| a.id == id))
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let editing_id = self.editing_id.clone();

        let instructions_len = self.instructions_input.read(cx).text().chars().count();
        let selected_project_name = self.selected_project_label();
        let selected_model_label = self.selected_model_label(local_engine_available);
        let project_menu = self.build_project_menu("automation-form-project", &theme, cx);
        let model_menu = self.build_model_menu("automation-form", &theme, cx);
        let tools_menu = self.build_composio_tools_menu("automation-form-tools", &theme, cx);
        let selected_tools_verified = self.selected_composio_tools.is_empty()
            || (!self.composio_tools_loading
                && self.composio_tools_error.is_none()
                && self
                    .selected_composio_tools
                    .iter()
                    .all(|selected| self.composio_tools.iter().any(|(slug, _)| slug == selected)));

        let can_submit = !self.saving
            && local_engine_available
            && self.harness.is_some()
            && selected_tools_verified
            && !self.projects.is_empty()
            && self.selected_targets.len() == 1
            && !self.name_input.read(cx).text().trim().is_empty()
            && !self.instructions_input.read(cx).text().trim().is_empty();

        let trigger_preview = build_trigger(
            self.trigger_choice,
            self.once_input.read(cx).text(),
            self.timezone_input.read(cx).text(),
            self.cadence,
            self.debounce_input.read(cx).text(),
        )
        .ok()
        .and_then(|t| {
            let now = Utc::now();
            t.next_occurrence(now).map(|next| {
                format!(
                    "Next run: {} ({})",
                    next.format("%b %-d, %H:%M UTC"),
                    format_relative_time(next, now)
                )
            })
        });

        // Trigger kind menu
        let trigger_choices = [
            TriggerChoice::Recurring,
            TriggerChoice::Once,
            TriggerChoice::Manual,
            TriggerChoice::SessionCompleted,
            TriggerChoice::ProjectFilesChanged,
        ];
        let trigger_menu = div()
            .id("automation-trigger-menu")
            .w(px(236.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_dropdown_surface(&theme))
            .shadow_lg()
            .p(px(4.0))
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.trigger_menu_open = false;
                cx.notify();
            }))
            .children(trigger_choices.into_iter().map(|choice| {
                let selected = self.trigger_choice == choice;
                let row_id = format!("automation-trigger-opt-{choice:?}");
                popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                    .id(SharedString::from(row_id))
                    .role(gpui::Role::Button)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.trigger_choice = choice;
                        this.close_all_menus();
                        this.form_error = None;
                        cx.notify();
                    }))
                    .child(trigger_label(choice))
                    .when(selected, |row| {
                        row.child(
                            crate::icons::icon(crate::icons::CHECK)
                                .size(px(13.0))
                                .text_color(theme.accent),
                        )
                    })
            }));

        // Build trigger settings panel
        let mut trigger_section = div()
            .mt(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(automation_card_surface(&theme))
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("Trigger"),
                            )
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        div()
                                            .id("automation-trigger-select")
                                            .role(gpui::Role::Button)
                                            .cursor_pointer()
                                            .rounded(px(7.0))
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(automation_field_surface(&theme))
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .hover(|s| s.bg(theme.surface_raised))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let open = !this.trigger_menu_open;
                                                this.close_all_menus();
                                                this.trigger_menu_open = open;
                                                cx.notify();
                                            }))
                                            .child(
                                                crate::icons::icon(crate::icons::CLOCK)
                                                    .size(px(12.5))
                                                    .text_color(theme.accent),
                                            )
                                            .child(trigger_label(self.trigger_choice))
                                            .child(
                                                crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                                    .size(px(10.0))
                                                    .text_color(theme.text_muted),
                                            ),
                                    )
                                    .when(self.trigger_menu_open, |el| {
                                        el.child(popover::anchored_menu_below_opaque_with_priority(
                                            "automation-trigger-dropdown",
                                            trigger_menu.into_any_element(),
                                            None,
                                            4,
                                        ))
                                    }),
                            ),
                    )
                    .when_some(trigger_preview, |el, preview| {
                        el.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.accent)
                                .child(preview),
                        )
                    }),
            );

        match self.trigger_choice {
            TriggerChoice::Recurring => {
                let (hour, minute) = cadence_time(self.cadence);
                let weekday = cadence_weekday(self.cadence);
                let current_tz = self.timezone_input.read(cx).text().trim().to_string();

                let cadence_menu = div()
                    .id("automation-cadence-menu")
                    .w(px(160.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_dropdown_surface(&theme))
                    .shadow_lg()
                    .p(px(4.0))
                    .flex()
                    .flex_col()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.cadence_menu_open = false;
                        cx.notify();
                    }))
                    .children(
                        [
                            ("hourly", "Every N hours"),
                            ("daily", "Daily"),
                            ("weekly", "Weekly"),
                        ]
                        .into_iter()
                        .map(|(key, label)| {
                            let selected = match key {
                                "hourly" => {
                                    matches!(self.cadence, RecurrenceCadence::EveryHours(_))
                                }
                                "daily" => matches!(self.cadence, RecurrenceCadence::Daily { .. }),
                                _ => matches!(self.cadence, RecurrenceCadence::Weekly { .. }),
                            };
                            let row_id = format!("automation-cadence-{key}");
                            popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                                .id(SharedString::from(row_id))
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cadence = match key {
                                        "hourly" => RecurrenceCadence::EveryHours(1),
                                        "daily" => {
                                            let (h, m) = cadence_time(this.cadence);
                                            RecurrenceCadence::Daily { hour: h, minute: m }
                                        }
                                        _ => {
                                            let (h, m) = cadence_time(this.cadence);
                                            RecurrenceCadence::Weekly {
                                                weekday: cadence_weekday(this.cadence),
                                                hour: h,
                                                minute: m,
                                            }
                                        }
                                    };
                                    this.cadence_menu_open = false;
                                    cx.notify();
                                }))
                                .child(label)
                                .when(selected, |row| {
                                    row.child(
                                        crate::icons::icon(crate::icons::CHECK)
                                            .size(px(13.0))
                                            .text_color(theme.accent),
                                    )
                                })
                        }),
                    );

                let mut row = div().flex().flex_wrap().items_center().gap(px(8.0)).child(
                    div()
                        .relative()
                        .child(
                            div()
                                .id("automation-cadence-select")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .rounded(px(7.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(automation_field_surface(&theme))
                                .px(px(10.0))
                                .py(px(6.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(theme.text)
                                .hover(|s| s.bg(theme.surface_raised))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let open = !this.cadence_menu_open;
                                    this.close_all_menus();
                                    this.cadence_menu_open = open;
                                    cx.notify();
                                }))
                                .child(cadence_label(self.cadence))
                                .child(
                                    crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                        .size(px(10.0))
                                        .text_color(theme.text_muted),
                                ),
                        )
                        .when(self.cadence_menu_open, |el| {
                            el.child(popover::anchored_menu_below_opaque_with_priority(
                                "automation-cadence-dropdown",
                                cadence_menu.into_any_element(),
                                None,
                                4,
                            ))
                        }),
                );

                if let RecurrenceCadence::EveryHours(current_hours) = self.cadence {
                    let interval_menu = div()
                        .id("automation-interval-menu")
                        .w(px(140.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(automation_dropdown_surface(&theme))
                        .shadow_lg()
                        .p(px(4.0))
                        .flex()
                        .flex_col()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.interval_menu_open = false;
                            cx.notify();
                        }))
                        .children(HOUR_INTERVALS.into_iter().map(|hours| {
                            let selected = current_hours == hours;
                            let row_id = format!("automation-interval-{hours}");
                            let label = if hours == 1 {
                                "Every hour".to_string()
                            } else {
                                format!("Every {hours} hours")
                            };
                            popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                                .id(SharedString::from(row_id))
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cadence = RecurrenceCadence::EveryHours(hours);
                                    this.interval_menu_open = false;
                                    cx.notify();
                                }))
                                .child(label)
                                .when(selected, |r| {
                                    r.child(
                                        crate::icons::icon(crate::icons::CHECK)
                                            .size(px(13.0))
                                            .text_color(theme.accent),
                                    )
                                })
                        }));
                    row = row.child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("automation-interval-select")
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(&theme))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .text_size(px(12.0))
                                    .text_color(theme.text)
                                    .hover(|s| s.bg(theme.surface_raised))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let open = !this.interval_menu_open;
                                        this.close_all_menus();
                                        this.interval_menu_open = open;
                                        cx.notify();
                                    }))
                                    .child(format!("{current_hours}h"))
                                    .child(
                                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                            .size(px(10.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .when(self.interval_menu_open, |el| {
                                el.child(popover::anchored_menu_below_opaque_with_priority(
                                    "automation-interval-dropdown",
                                    interval_menu.into_any_element(),
                                    None,
                                    4,
                                ))
                            }),
                    );
                }

                if matches!(self.cadence, RecurrenceCadence::Weekly { .. }) {
                    let weekday_menu = div()
                        .id("automation-weekday-menu")
                        .w(px(140.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(automation_dropdown_surface(&theme))
                        .shadow_lg()
                        .p(px(4.0))
                        .flex()
                        .flex_col()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.weekday_menu_open = false;
                            cx.notify();
                        }))
                        .children((0_u8..7).map(|opt| {
                            let selected = weekday == opt;
                            let row_id = format!("automation-weekday-{opt}");
                            popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                                .id(SharedString::from(row_id))
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let RecurrenceCadence::Weekly { hour, minute, .. } =
                                        this.cadence
                                    {
                                        this.cadence = RecurrenceCadence::Weekly {
                                            weekday: opt,
                                            hour,
                                            minute,
                                        };
                                    }
                                    this.weekday_menu_open = false;
                                    cx.notify();
                                }))
                                .child(weekday_label(opt))
                                .when(selected, |r| {
                                    r.child(
                                        crate::icons::icon(crate::icons::CHECK)
                                            .size(px(13.0))
                                            .text_color(theme.accent),
                                    )
                                })
                        }));
                    row = row.child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("automation-weekday-select")
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(&theme))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .text_size(px(12.0))
                                    .text_color(theme.text)
                                    .hover(|s| s.bg(theme.surface_raised))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let open = !this.weekday_menu_open;
                                        this.close_all_menus();
                                        this.weekday_menu_open = open;
                                        cx.notify();
                                    }))
                                    .child(weekday_label(weekday))
                                    .child(
                                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                            .size(px(10.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .when(self.weekday_menu_open, |el| {
                                el.child(popover::anchored_menu_below_opaque_with_priority(
                                    "automation-weekday-dropdown",
                                    weekday_menu.into_any_element(),
                                    None,
                                    4,
                                ))
                            }),
                    );
                }

                if !matches!(self.cadence, RecurrenceCadence::EveryHours(_)) {
                    let time_menu = div()
                        .id("automation-time-menu")
                        .w(px(124.0))
                        .h(px(238.0))
                        .overflow_y_scroll()
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(automation_dropdown_surface(&theme))
                        .shadow_lg()
                        .p(px(4.0))
                        .flex()
                        .flex_col()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.time_menu_open = false;
                            cx.notify();
                        }))
                        .children((0_u8..48).map(|slot| {
                            let h = slot / 2;
                            let m = (slot % 2) * 30;
                            let selected = hour == h && minute == m;
                            let row_id = format!("automation-time-{slot}");
                            popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                                .id(SharedString::from(row_id))
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cadence = cadence_with_time(this.cadence, h, m);
                                    this.time_menu_open = false;
                                    cx.notify();
                                }))
                                .child(time_label(h, m))
                                .when(selected, |r| {
                                    r.child(
                                        crate::icons::icon(crate::icons::CHECK)
                                            .size(px(13.0))
                                            .text_color(theme.accent),
                                    )
                                })
                        }));
                    row = row
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child("at"),
                        )
                        .child(
                            div()
                                .relative()
                                .child(
                                    div()
                                        .id("automation-time-select")
                                        .role(gpui::Role::Button)
                                        .cursor_pointer()
                                        .rounded(px(7.0))
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(automation_field_surface(&theme))
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(12.0))
                                        .text_color(theme.text)
                                        .hover(|s| s.bg(theme.surface_raised))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let open = !this.time_menu_open;
                                            this.close_all_menus();
                                            this.time_menu_open = open;
                                            cx.notify();
                                        }))
                                        .child(time_label(hour, minute))
                                        .child(
                                            crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                                .size(px(10.0))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                .when(self.time_menu_open, |el| {
                                    el.child(popover::anchored_menu_below_opaque_with_priority(
                                        "automation-time-dropdown",
                                        time_menu.into_any_element(),
                                        None,
                                        4,
                                    ))
                                }),
                        );
                }

                // Timezone presets + editable input
                let tz_menu = div()
                    .id("automation-tz-menu")
                    .w(px(190.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_dropdown_surface(&theme))
                    .shadow_lg()
                    .p(px(4.0))
                    .flex()
                    .flex_col()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.timezone_menu_open = false;
                        cx.notify();
                    }))
                    .children(TIMEZONE_PRESETS.into_iter().map(|tz| {
                        let selected = current_tz == tz;
                        let row_id = format!("automation-tz-opt-{tz}");
                        popover::menu_row(&theme, selected, row_id.clone(), cx.entity_id())
                            .id(SharedString::from(row_id))
                            .role(gpui::Role::Button)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.timezone_input
                                    .update(cx, |input, cx| input.set_text(tz, cx));
                                this.timezone_menu_open = false;
                                this.form_error = None;
                                cx.notify();
                            }))
                            .child(tz)
                            .when(selected, |r| {
                                r.child(
                                    crate::icons::icon(crate::icons::CHECK)
                                        .size(px(13.0))
                                        .text_color(theme.accent),
                                )
                            })
                    }));

                trigger_section = trigger_section.child(row).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text_muted)
                                .child("Timezone"),
                        )
                        .child(div().w(px(170.0)).child(automation_field(
                            &theme,
                            self.timezone_input.clone().into_any_element(),
                        )))
                        .child(
                            div()
                                .relative()
                                .child(
                                    div()
                                        .id("automation-tz-preset")
                                        .role(gpui::Role::Button)
                                        .cursor_pointer()
                                        .rounded(px(7.0))
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(automation_field_surface(&theme))
                                        .px(px(9.0))
                                        .py(px(6.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(11.5))
                                        .text_color(theme.text_muted)
                                        .hover(|s| {
                                            s.bg(theme.surface_raised).text_color(theme.text)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let open = !this.timezone_menu_open;
                                            this.close_all_menus();
                                            this.timezone_menu_open = open;
                                            cx.notify();
                                        }))
                                        .child("Presets")
                                        .child(
                                            crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                                .size(px(10.0)),
                                        ),
                                )
                                .when(self.timezone_menu_open, |el| {
                                    el.child(popover::anchored_menu_below_opaque_with_priority(
                                        "automation-tz-dropdown",
                                        tz_menu.into_any_element(),
                                        None,
                                        4,
                                    ))
                                }),
                        ),
                );
            }
            TriggerChoice::Once => {
                trigger_section = trigger_section.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child("Run at"),
                        )
                        .child(div().w(px(210.0)).child(automation_field(
                            &theme,
                            self.once_input.clone().into_any_element(),
                        )))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text_faint)
                                .child("UTC (YYYY-MM-DD HH:MM)"),
                        ),
                );
            }
            TriggerChoice::SessionCompleted | TriggerChoice::ProjectFilesChanged => {
                trigger_section = trigger_section.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child("Debounce burst for"),
                        )
                        .child(div().w(px(90.0)).child(automation_field(
                            &theme,
                            self.debounce_input.clone().into_any_element(),
                        )))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text_faint)
                                .child("seconds (0–86400)"),
                        ),
                );
            }
            TriggerChoice::Manual => {
                trigger_section = trigger_section.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child("Runs only when you click \"Run automation\"."),
                );
            }
        }

        let tools_row = div()
            .mt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("Connected tools"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_faint)
                                    .child("Only selected tools are available to this automation."),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("automation-form-tools-toggle")
                                    .aria_label("Choose connected tools")
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(&theme))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(11.5))
                                    .text_color(theme.text)
                                    .hover(|style| style.bg(theme.surface_raised))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_tools_menu(cx);
                                    }))
                                    .child(format!(
                                        "{} ({})",
                                        if self.selected_composio_tools.is_empty() {
                                            "No tools"
                                        } else {
                                            "Tools"
                                        },
                                        self.selected_composio_tools.len()
                                    ))
                                    .child(
                                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                            .size(px(10.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .when(self.tools_menu_open, |trigger| {
                                trigger.child(anchored_below_end_opaque(
                                    "automation-form-tools-popover",
                                    tools_menu.into_any_element(),
                                    4,
                                ))
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme.text_faint)
                    .child("Unselected and unavailable tools are denied without a prompt."),
            );

        // Project & Agent selectors
        let target_row = div()
            .mt(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("Project"),
                    )
                    .child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("automation-project-select")
                                    .aria_label("Select local project")
                                    .role(gpui::Role::Button)
                                    .w_full()
                                    .cursor_pointer()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(&theme))
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .text_size(px(12.5))
                                    .text_color(if self.selected_targets.is_empty() {
                                        theme.text_muted
                                    } else {
                                        theme.text
                                    })
                                    .hover(|s| s.bg(theme.surface_raised))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let open = !this.project_menu_open;
                                        this.close_all_menus();
                                        this.project_menu_open = open;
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
                                            .child(selected_project_name),
                                    )
                                    .child(
                                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                            .size(px(10.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .when(self.project_menu_open, |el| {
                                el.child(popover::anchored_menu_below_opaque_with_priority(
                                    "automation-form-project-dropdown",
                                    project_menu.into_any_element(),
                                    None,
                                    4,
                                ))
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("Agent & model"),
                    )
                    .child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("automation-agent-select")
                                    .aria_label("Select agent and model")
                                    .role(gpui::Role::Button)
                                    .w_full()
                                    .cursor_pointer()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(automation_field_surface(&theme))
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .text_size(px(12.5))
                                    .text_color(theme.text)
                                    .hover(|s| s.bg(theme.surface_raised))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let open = !this.model_menu_open;
                                        this.close_all_menus();
                                        this.model_menu_open = open;
                                        this.model_search_input
                                            .update(cx, |input, cx| input.set_text("", cx));
                                        cx.notify();
                                    }))
                                    .when_some(self.harness, |el, h| {
                                        el.child(
                                            crate::icons::icon(
                                                crate::pickers::harness_brand_icon(h).0,
                                            )
                                            .size(px(14.0))
                                            .text_color(theme.accent),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(selected_model_label),
                                    )
                                    .child(
                                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                                            .size(px(10.0))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .when(self.model_menu_open, |el| {
                                el.child(anchored_below_end_opaque(
                                    "automation-form-model-dropdown",
                                    model_menu.into_any_element(),
                                    4,
                                ))
                            }),
                    ),
            );

        let mut card = popover::dialog_card(&theme)
            .w(px(640.0))
            .bg(automation_dialog_surface(&theme))
            .border_color(theme.border)
            .shadow_lg()
            // Header
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(popover::dialog_title(
                        &theme,
                        if is_editing {
                            "Edit automation"
                        } else {
                            "New automation"
                        },
                    ))
                    .child(
                        div()
                            .id("automation-form-close")
                            .aria_label("Close automation form")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .rounded(px(7.0))
                            .p(px(5.0))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.surface_raised).text_color(theme.text))
                            .on_click(cx.listener(|this, _, _, cx| this.close_form(cx)))
                            .child(crate::icons::icon(crate::icons::CLOSE).size(px(14.0))),
                    ),
            )
            // Name
            .child(
                div()
                    .mt(px(14.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child("Name"),
            )
            .child(div().mt(px(5.0)).child(automation_field(
                &theme,
                self.name_input.clone().into_any_element(),
            )))
            // Trigger
            .child(trigger_section)
            // Per-automation connected-tool allowlist
            .child(tools_row)
            // Instructions
            .child(
                div()
                    .mt(px(12.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("Prompt / instructions"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if instructions_len > AUTOMATION_INSTRUCTIONS_MAX_CHARS {
                                theme.danger_muted
                            } else {
                                theme.text_faint
                            })
                            .child(format!(
                                "{instructions_len} / {AUTOMATION_INSTRUCTIONS_MAX_CHARS}"
                            )),
                    ),
            )
            .child(
                div()
                    .mt(px(5.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(automation_field_surface(&theme))
                    .p(px(10.0))
                    .h(px(112.0))
                    .child(self.instructions_input.clone().into_any_element()),
            )
            // Project & Agent
            .child(target_row);

        if let Some(err) = &self.form_error {
            card = card.child(
                div()
                    .mt(px(12.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.danger.opacity(0.35))
                    .bg(theme.danger.opacity(0.08))
                    .px(px(10.0))
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger_muted)
                    .child(crate::icons::icon(crate::icons::DANGER_TRIANGLE).size(px(14.0)))
                    .child(err.clone()),
            );
        }

        // Footer
        card = card.child(
            div()
                .mt(px(16.0))
                .pt(px(12.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(if let Some(id) = editing_id {
                    div()
                        .id("automation-form-delete")
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(theme.danger.opacity(0.4))
                        .bg(theme.danger.opacity(0.06))
                        .px(px(12.0))
                        .py(px(7.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.danger_muted)
                        .hover(|s| s.bg(theme.danger.opacity(0.14)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_delete(id.clone(), editing_name.clone(), cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC).size(px(13.0)),
                        )
                        .child("Delete")
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(11.5))
                        .text_color(theme.text_faint)
                        .child(crate::icons::icon(crate::icons::MONITOR).size(px(13.0)))
                        .child("Runs on this computer")
                        .into_any_element()
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                "Cancel",
                                "automation-cancel",
                                cx.entity_id(),
                            )
                            .id("automation-cancel")
                            .role(gpui::Role::Button)
                            .on_click(cx.listener(|this, _, _, cx| this.close_form(cx))),
                        )
                        .child(
                            popover::btn_primary(
                                &theme,
                                if self.saving {
                                    "Saving…"
                                } else if is_editing {
                                    "Save automation"
                                } else {
                                    "Create automation"
                                },
                            )
                            .id("automation-create-submit")
                            .role(gpui::Role::Button)
                            .when(!can_submit, |el| el.opacity(0.45))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_automation(true, cx);
                            })),
                        ),
                ),
        );

        Some(popover::modal(
            "automation-create-dialog",
            viewport,
            card.into_any_element(),
        ))
    }

    fn render_delete_confirm(
        &self,
        viewport: gpui::Size<gpui::Pixels>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (_, name) = self.delete_confirm.as_ref()?;
        let card = popover::dialog_card(theme)
            .w(px(400.0))
            .bg(automation_dialog_surface(theme))
            .border_color(theme.border)
            .shadow_lg()
            .gap(px(12.0))
            .child(popover::dialog_title(theme, "Delete automation?"))
            .child(popover::dialog_body(
                theme,
                format!(
                    "\"{name}\" will be permanently deleted and will no longer run on schedule or events."
                ),
            ))
            .child(
                div()
                    .mt(px(4.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        popover::btn_ghost(
                            theme,
                            "Cancel",
                            "automation-delete-cancel",
                            cx.entity_id(),
                        )
                        .id("automation-delete-cancel")
                        .role(gpui::Role::Button)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.delete_confirm = None;
                            cx.notify();
                        })),
                    )
                    .child(
                        popover::btn_danger(theme, if self.saving { "Deleting…" } else { "Delete" })
                            .id("automation-delete-confirm")
                            .role(gpui::Role::Button)
                            .when(self.saving, |el| el.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_delete(cx);
                            })),
                    ),
            );
        Some(popover::modal(
            "automation-delete-dialog",
            viewport,
            card.into_any_element(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Render
// ---------------------------------------------------------------------------

impl Render for AutomationsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = automation_theme(Theme::of(cx).clone());
        let viewport = window.bounds().size;
        let local_engine_available = self.state.read(cx).local_engine().is_some();
        let detail_automation = self
            .detail_automation
            .as_ref()
            .and_then(|id| self.automations.iter().find(|item| &item.id == id))
            .cloned();

        // Header title / breadcrumb
        let header_title: AnyElement = if let Some(automation) = &detail_automation {
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .id("automation-detail-back")
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .text_size(px(13.0))
                        .text_color(theme.text_muted)
                        .hover(|style| style.text_color(theme.text))
                        .on_click(cx.listener(|this, _, _, cx| this.show_overview(cx)))
                        .child("Automations"),
                )
                .child(
                    crate::icons::icon(crate::icons::ALT_ARROW_RIGHT)
                        .size(px(11.0))
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(automation.name.clone()),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("Automations"),
                )
                .when(!self.automations.is_empty(), |el| {
                    el.child(
                        div()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(automation_card_surface(&theme))
                            .px(px(8.0))
                            .py(px(1.0))
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(format!("{}", self.automations.len())),
                    )
                })
                .into_any_element()
        };

        // Header actions
        let header_actions: AnyElement = if let Some(automation) = &detail_automation {
            let id_for_edit = automation.id.clone();
            let id_for_dup = automation.id.clone();
            let id_for_toggle = automation.id.clone();
            let enabled_next = !automation.enabled;
            let id_for_delete = automation.id.clone();
            let name_for_delete = automation.name.clone();
            let id_for_run = automation.id.clone();
            let can_run = !self.saving && automation.enabled && local_engine_available;

            let actions_menu = div()
                .id("automation-detail-actions-menu")
                .w(px(200.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(theme.border)
                .bg(automation_dropdown_surface(&theme))
                .shadow_lg()
                .p(px(4.0))
                .flex()
                .flex_col()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.detail_actions_open = false;
                    cx.notify();
                }))
                .child(
                    popover::menu_row(&theme, false, "automation-action-duplicate", cx.entity_id())
                        .id("automation-action-duplicate")
                        .role(gpui::Role::Button)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.duplicate_automation(&id_for_dup, cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::COPY)
                                .size(px(14.0))
                                .flex_none()
                                .text_color(theme.text_muted),
                        )
                        .child("Duplicate"),
                )
                .child(
                    popover::menu_row(&theme, false, "automation-action-toggle", cx.entity_id())
                        .id("automation-action-toggle")
                        .role(gpui::Role::Button)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.detail_actions_open = false;
                            this.set_enabled(id_for_toggle.clone(), enabled_next, cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::CLOCK)
                                .size(px(14.0))
                                .flex_none()
                                .text_color(theme.text_muted),
                        )
                        .child(if automation.enabled {
                            "Disable automation"
                        } else {
                            "Enable automation"
                        }),
                )
                .child(popover::menu_separator())
                .child(
                    popover::menu_row(&theme, false, "automation-action-delete", cx.entity_id())
                        .id("automation-action-delete")
                        .role(gpui::Role::Button)
                        .text_color(theme.danger_muted)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_delete(id_for_delete.clone(), name_for_delete.clone(), cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(13.0))
                                .text_color(theme.danger_muted),
                        )
                        .child("Delete automation"),
                );

            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                // Split button: Edit | v
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(automation_card_surface(&theme))
                        .child(
                            div()
                                .id("automation-detail-edit")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .px(px(11.0))
                                .py(px(6.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .hover(|s| s.bg(theme.surface_raised))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_edit(&id_for_edit, cx);
                                }))
                                .child(
                                    crate::icons::icon(crate::icons::PEN_NEW_SQUARE)
                                        .size(px(14.0))
                                        .text_color(theme.text),
                                )
                                .child("Edit"),
                        )
                        .child(div().w(px(1.0)).h(px(18.0)).bg(theme.border))
                        .child(
                            div()
                                .id("automation-detail-more")
                                .aria_label("More automation actions")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .px(px(8.0))
                                .py(px(6.0))
                                .text_color(theme.text_muted)
                                .hover(|s| s.bg(theme.surface_raised).text_color(theme.text))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let open = !this.detail_actions_open;
                                    this.close_all_menus();
                                    this.detail_actions_open = open;
                                    cx.notify();
                                }))
                                .child(
                                    crate::icons::icon(crate::icons::ALT_ARROW_DOWN).size(px(11.0)),
                                ),
                        )
                        .when(self.detail_actions_open, |el| {
                            el.child(anchored_below_end_opaque(
                                "automation-detail-actions-dropdown",
                                actions_menu.into_any_element(),
                                3,
                            ))
                        }),
                )
                .child(
                    div()
                        .id("automation-detail-run")
                        .role(gpui::Role::Button)
                        .when(can_run, |el| el.cursor_pointer().hover(|s| s.opacity(0.9)))
                        .when(!can_run, |el| el.opacity(0.45))
                        .rounded(px(8.0))
                        .bg(theme.accent)
                        .px(px(13.0))
                        .py(px(6.5))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.on_solid)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_run(id_for_run.clone(), true, cx);
                        }))
                        .child(if self.saving {
                            "Starting…"
                        } else {
                            "Run automation"
                        }),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .child(
                    div()
                        .id("automation-create-top")
                        .aria_label("Create a new automation")
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .rounded(px(8.0))
                        .bg(theme.accent)
                        .px(px(12.0))
                        .py(px(6.5))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.on_solid)
                        .hover(|s| s.opacity(0.9))
                        .on_click(cx.listener(|this, _, _, cx| this.open_create(cx)))
                        .child(
                            crate::icons::icon(crate::icons::PLUS)
                                .size(px(13.0))
                                .text_color(theme.on_solid),
                        )
                        .child("New automation"),
                )
                .into_any_element()
        };

        let header = div()
            .w_full()
            .h(px(54.0))
            .flex_none()
            .px(px(20.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(header_title)
            .child(header_actions);

        let mut root = div()
            .id("automations-page")
            .size_full()
            .flex()
            .flex_col()
            .child(header);

        // Show page-level error banner only when the modal is NOT open
        if !self.form_open
            && let Some(error) = &self.error
        {
            let retry_engine = error
                .as_ref()
                .starts_with("The local engine is not available.");
            root = root.child(
                div()
                    .mx_auto()
                    .max_w(px(860.0))
                    .w_full()
                    .px(px(28.0))
                    .pt(px(12.0))
                    .child(
                        div()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.danger.opacity(0.35))
                            .bg(theme.danger.opacity(0.08))
                            .px(px(12.0))
                            .py(px(9.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .flex_1()
                                    .text_size(px(12.5))
                                    .text_color(theme.danger_muted)
                                    .child(
                                        crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                                            .size(px(14.0)),
                                    )
                                    .child(error.clone()),
                            )
                            .child(if retry_engine {
                                popover::btn_ghost(
                                    &theme,
                                    "Retry",
                                    "automation-engine-retry",
                                    cx.entity_id(),
                                )
                                .id("automation-engine-retry")
                                .role(gpui::Role::Button)
                                .on_click(cx.listener(|this, _, _, cx| this.load(cx)))
                                .into_any_element()
                            } else {
                                div()
                                    .id("automation-error-dismiss")
                                    .role(gpui::Role::Button)
                                    .cursor_pointer()
                                    .text_color(theme.text_muted)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.error = None;
                                        cx.notify();
                                    }))
                                    .child(crate::icons::icon(crate::icons::CLOSE).size(px(13.0)))
                                    .into_any_element()
                            }),
                    ),
            );
        }

        if let Some(automation) = detail_automation.as_ref() {
            root = root.child(self.render_detail(automation, &theme, cx));
        } else if self.automations.is_empty() {
            root = root.child(self.render_empty_state(local_engine_available, &theme, cx));
        } else {
            root = root.child(self.render_overview(&theme, cx));
        }

        if let Some(modal) = self.render_form(viewport, cx) {
            root = root.child(modal);
        }
        if let Some(confirm) = self.render_delete_confirm(viewport, &theme, cx) {
            root = root.child(confirm);
        }

        root.into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use komet_proto::automation::AutomationMode;

    use super::*;
    use crate::theme::Theme;

    fn sample_automation(id: &str, name: &str, enabled: bool) -> Automation {
        Automation {
            id: id.into(),
            version: 1,
            name: name.into(),
            instructions: "Inspect changes and report findings.".into(),
            owner_environment_id: "local".into(),
            harness: HarnessId::Codex,
            model: None,
            allowed_composio_tools: vec![],
            targets: vec![AutomationTarget {
                environment_id: "local".into(),
                space_id: "space-komet".into(),
            }],
            trigger: AutomationTrigger::Manual,
            enabled,
            mode: AutomationMode::ReadOnly,
            schedule_start_at: None,
        }
    }

    #[test]
    fn suggestions_rotate_and_wrap_in_stable_order() {
        let first = automation_suggestions(0).map(|t| t.id);
        let second = automation_suggestions(1).map(|t| t.id);
        assert_ne!(first, second);
        assert_eq!(
            automation_suggestions(AUTOMATION_TEMPLATES.len()).map(|t| t.id),
            first
        );
    }

    #[test]
    fn schedule_time_choices_format_and_preserve_weekday() {
        assert_eq!(time_label(0, 0), "12:00 AM");
        assert_eq!(time_label(9, 30), "9:30 AM");
        assert_eq!(time_label(21, 0), "9:00 PM");
        assert_eq!(
            cadence_with_time(
                RecurrenceCadence::Weekly {
                    weekday: 4,
                    hour: 9,
                    minute: 0,
                },
                18,
                30,
            ),
            RecurrenceCadence::Weekly {
                weekday: 4,
                hour: 18,
                minute: 30,
            }
        );
    }

    #[test]
    fn form_requires_name_instructions_and_single_target() {
        assert!(!automation_form_valid(" ", "do work", &["space".into()]));
        assert!(!automation_form_valid("name", "\n", &["space".into()]));
        assert!(!automation_form_valid("name", "do work", &[]));
        assert!(!automation_form_valid(
            "name",
            "do work",
            &["a".into(), "b".into()]
        ));
        assert!(automation_form_valid(
            "Revue quotidienne",
            "Summarize changes.",
            &["space".into()]
        ));
    }

    #[test]
    fn prompt_creates_bounded_name_from_first_sentence() {
        assert_eq!(
            automation_name_from_prompt("Summarize open bugs. Then list priorities."),
            "Summarize open bugs"
        );
        assert_eq!(automation_name_from_prompt("   "), "New automation");
        assert!(
            automation_name_from_prompt(&"a".repeat(200))
                .chars()
                .count()
                <= 60
        );
    }

    #[test]
    fn project_selection_replaces_previous_project() {
        let mut selected = vec!["old".to_string()];
        select_automation_project(&mut selected, "new".to_string());
        assert_eq!(selected, vec!["new"]);
    }

    #[test]
    fn dropdown_height_caps_and_surface_is_opaque() {
        assert_eq!(automation_dropdown_height(0), 36.0);
        assert_eq!(automation_dropdown_height(2), 72.0);
        assert_eq!(automation_dropdown_height(20), 252.0);
        let theme = Theme::dark();
        assert_eq!(automation_dropdown_surface(&theme).a, 1.0);
        assert_eq!(automation_card_surface(&theme).a, 1.0);
        assert_eq!(automation_dialog_surface(&theme).a, 1.0);
    }

    #[test]
    fn trigger_builder_validates_all_modes() {
        assert!(matches!(
            build_trigger(
                TriggerChoice::Manual,
                "",
                "UTC",
                RecurrenceCadence::EveryHours(1),
                "5"
            ),
            Ok(AutomationTrigger::Manual)
        ));
        assert!(
            build_trigger(
                TriggerChoice::Once,
                "invalid",
                "UTC",
                RecurrenceCadence::EveryHours(1),
                "5"
            )
            .is_err()
        );
        assert!(
            build_trigger(
                TriggerChoice::Recurring,
                "",
                "Mars/Olympus",
                RecurrenceCadence::Daily { hour: 9, minute: 0 },
                "5"
            )
            .is_err()
        );
        assert!(
            build_trigger(
                TriggerChoice::ProjectFilesChanged,
                "",
                "UTC",
                RecurrenceCadence::EveryHours(1),
                "99999"
            )
            .is_err()
        );
        assert!(matches!(
            build_trigger(
                TriggerChoice::SessionCompleted,
                "",
                "UTC",
                RecurrenceCadence::EveryHours(1),
                "10"
            ),
            Ok(AutomationTrigger::Event {
                kind: AutomationEventKind::SessionCompleted,
                debounce_seconds: 10,
                ..
            })
        ));
    }

    #[test]
    fn relative_time_and_date_buckets_are_readable() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        assert_eq!(
            format_relative_time(Utc.with_ymd_and_hms(2026, 12, 20, 11, 59, 40).unwrap(), now),
            "just now"
        );
        assert_eq!(
            format_relative_time(Utc.with_ymd_and_hms(2026, 12, 20, 11, 50, 0).unwrap(), now),
            "10m ago"
        );
        assert_eq!(
            format_relative_time(Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap(), now),
            "3h ago"
        );
        assert_eq!(
            run_date_bucket(Utc.with_ymd_and_hms(2026, 12, 20, 8, 0, 0).unwrap(), now),
            "Today"
        );
        assert_eq!(
            run_date_bucket(Utc.with_ymd_and_hms(2026, 12, 19, 22, 0, 0).unwrap(), now),
            "Yesterday"
        );
    }

    #[test]
    fn search_matches_automation_name_instructions_and_project() {
        let enabled = sample_automation("1", "Issue triage", true);
        assert!(automation_matches_query(&enabled, "triage", &[]));
        assert!(automation_matches_query(&enabled, "inspect changes", &[]));
        assert!(automation_matches_query(&enabled, "komet", &[]));
        assert!(!automation_matches_query(&enabled, "not found", &[]));
    }

    #[test]
    fn duration_formats_seconds_minutes_and_hours() {
        let start = Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        assert_eq!(
            format_duration(start, Some(start + chrono::Duration::seconds(42))),
            Some("42s".into())
        );
        assert_eq!(
            format_duration(start, Some(start + chrono::Duration::seconds(125))),
            Some("2m 5s".into())
        );
        assert_eq!(
            format_duration(start, Some(start + chrono::Duration::seconds(3720))),
            Some("1h 2m".into())
        );
        assert_eq!(format_duration(start, None), None);
    }
}
