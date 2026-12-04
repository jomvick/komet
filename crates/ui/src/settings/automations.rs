//! Local-engine Automations: create manual automations and dispatch runs to local projects.

use gpui::{Context, Entity, Render, SharedString, Task, Window, div, prelude::*, px};
use komet_proto::automation::{Automation, AutomationRun, AutomationTarget, AutomationTrigger};
use komet_proto::{HarnessId, Model, Space};
use komet_rpc::methods;

use crate::composer::ComposerInput;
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

const DEFAULT_AUTOMATION_INSTRUCTIONS: &str = "Review this project and summarize its current state, key risks, and next steps. Do not modify files.";

pub fn automation_project_rows_height(project_count: usize) -> f32 {
    (project_count as f32 * 34.0).min(170.0)
}

pub fn automation_form_valid(name: &str, instructions: &str, targets: &[String]) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= komet_proto::automation::AUTOMATION_NAME_MAX_CHARS
        && instructions.chars().count()
            <= komet_proto::automation::AUTOMATION_INSTRUCTIONS_MAX_CHARS
        && !targets.is_empty()
}

fn automation_instructions(mission: &str) -> String {
    let mission = mission.trim();
    if mission.is_empty() {
        DEFAULT_AUTOMATION_INSTRUCTIONS.to_string()
    } else {
        mission.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AUTOMATION_TEMPLATES, DEFAULT_AUTOMATION_INSTRUCTIONS, automation_form_valid,
        automation_instructions, automation_project_rows_height,
    };

    #[test]
    fn form_requires_a_name_and_at_least_one_target_but_mission_is_optional() {
        assert!(!automation_form_valid(" ", "do work", &["space".into()]));
        assert!(!automation_form_valid("name", "do work", &[]));
        assert!(automation_form_valid("name", "", &["space".into()]));
        assert!(automation_form_valid(
            "Revue quotidienne 🗓️",
            "Vérifie les tâches.",
            &["space".into()]
        ));
    }

    #[test]
    fn empty_mission_uses_a_safe_default() {
        assert_eq!(
            automation_instructions(" \n "),
            DEFAULT_AUTOMATION_INSTRUCTIONS
        );
        assert_eq!(
            automation_instructions("  Check the build.  "),
            "Check the build."
        );
    }

    #[test]
    fn project_picker_height_tracks_content_and_caps_long_lists() {
        assert_eq!(automation_project_rows_height(0), 0.0);
        assert_eq!(automation_project_rows_height(1), 34.0);
        assert_eq!(automation_project_rows_height(100), 170.0);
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

pub struct AutomationsPage {
    state: Entity<AppState>,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
    loading: bool,
    error: Option<SharedString>,
    task: Option<Task<()>>,
    name_input: Entity<ComposerInput>,
    instructions_input: Entity<ComposerInput>,
    projects: Vec<Space>,
    selected_targets: Vec<String>,
    harnesses: Vec<HarnessId>,
    harness: Option<HarnessId>,
    models: Vec<Model>,
    model: Option<String>,
    form_open: bool,
}

impl AutomationsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| ComposerInput::new("e.g. Morning project review", cx));
        let instructions_input =
            cx.new(|cx| ComposerInput::new("Describe what you want the agent to do", cx));
        Self {
            state,
            automations: Vec::new(),
            runs: Vec::new(),
            loading: false,
            error: None,
            task: None,
            name_input,
            instructions_input,
            projects: Vec::new(),
            selected_targets: Vec::new(),
            harnesses: Vec::new(),
            harness: None,
            models: Vec::new(),
            model: None,
            form_open: false,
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
        }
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
        self.form_open = true;
        self.error = None;
        cx.notify();
    }

    fn save_new(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let name = self.name_input.read(cx).text().trim().to_string();
        let mission = self.instructions_input.read(cx).text();
        let instructions = automation_instructions(&mission);
        if !automation_form_valid(&name, &instructions, &self.selected_targets) {
            self.error = Some(
                "Enter a name and instructions, then select at least one local project.".into(),
            );
            cx.notify();
            return;
        }
        let Some(harness) = self.harness else {
            self.error =
                Some("No installed and enabled agent harness is available on this engine.".into());
            cx.notify();
            return;
        };
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.error = Some("The local engine is not available.".into());
            cx.notify();
            return;
        };
        let automation = Automation {
            id: uuid::Uuid::new_v4().to_string(),
            version: 1,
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
            trigger: AutomationTrigger::Manual,
            enabled: true,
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
                        page.automations.insert(0, saved);
                        page.form_open = false;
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
    }

    fn load_models(&mut self, cx: &mut Context<Self>) {
        let Some(harness) = self.harness else {
            self.models.clear();
            self.model = None;
            return;
        };
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.models.clear();
            self.model = None;
            return;
        };
        self.models.clear();
        self.model = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let models: Result<Vec<Model>, _> = engine
                .client()
                .call_as(
                    methods::LIST_MODELS,
                    serde_json::json!({"harness": harness}),
                )
                .await;
            this.update(cx, |page, cx| {
                if page.harness == Some(harness) {
                    if let Ok(models) = models {
                        page.model = models.first().map(|model| model.id.clone());
                        page.models = models;
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn cycle_harness(&mut self, cx: &mut Context<Self>) {
        if self.harnesses.is_empty() {
            return;
        }
        let next = self
            .harnesses
            .iter()
            .position(|harness| Some(*harness) == self.harness)
            .map(|index| (index + 1) % self.harnesses.len())
            .unwrap_or(0);
        self.harness = Some(self.harnesses[next]);
        self.load_models(cx);
        cx.notify();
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
        let dialog_width = (f32::from(viewport.width) - 32.0).clamp(180.0, 520.0);
        let dialog_height = (f32::from(viewport.height) - 32.0).max(180.0);
        let mut card = popover::dialog_card(&theme)
            .w(px(dialog_width))
            .max_h(px(dialog_height))
            .overflow_y_scroll()
            .child(popover::dialog_title(&theme, "New automation"))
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
            )
            .child(
                div()
                    .mt(px(10.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("Mission (optional)"),
            );
        card = card.child(
            div()
                .child(
                    div()
                        .mt(px(5.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(theme.border)
                        .p(px(10.0))
                        .h(px(110.0))
                        .child(instructions.into_any_element()),
                )
                .child(
                    div()
                        .mt(px(4.0))
                        .text_size(px(10.0))
                        .text_color(theme.text_faint)
                        .child("Leave blank for a safe project summary."),
                ),
        );
        let harness_name = self
            .harness
            .map(|harness| harness.display_name())
            .unwrap_or("No agent available");
        let model_name = self
            .models
            .iter()
            .find(|model| self.model.as_deref() == Some(model.id.as_str()))
            .map(|model| model.label.as_str())
            .unwrap_or("Agent default");
        card = card.child(
            div()
                .mt(px(14.0))
                .flex()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .mb(px(5.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("Agent"),
                        )
                        .child(
                            div()
                                .id("automation-agent-cycle")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .rounded(px(7.0))
                                .bg(theme.surface)
                                .px(px(9.0))
                                .py(px(8.0))
                                .text_size(px(12.0))
                                .text_color(theme.text)
                                .on_click(cx.listener(|this, _, _, cx| this.cycle_harness(cx)))
                                .child(format!("{harness_name}  ▾")),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .mb(px(5.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("Model"),
                        )
                        .child(
                            div()
                                .id("automation-model-cycle")
                                .role(gpui::Role::Button)
                                .cursor_pointer()
                                .rounded(px(7.0))
                                .bg(theme.surface)
                                .px(px(9.0))
                                .py(px(8.0))
                                .text_size(px(12.0))
                                .text_color(theme.text)
                                .when(self.models.len() < 2, |el| el.opacity(0.65))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if !this.models.is_empty() {
                                        let next = this
                                            .models
                                            .iter()
                                            .position(|model| {
                                                Some(model.id.as_str()) == this.model.as_deref()
                                            })
                                            .map(|index| (index + 1) % this.models.len())
                                            .unwrap_or(0);
                                        this.model = Some(this.models[next].id.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(format!("{model_name}  ▾")),
                        ),
                ),
        );
        card = card.child(
            div()
                .mt(px(14.0))
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child("Projects on this device"),
        );
        if self.projects.is_empty() {
            card = card.child(
                div()
                    .mt(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_faint)
                    .child("No local projects are available."),
            );
        }
        let mut project_rows = div()
            .id("automation-project-list")
            .h(px(automation_project_rows_height(self.projects.len())))
            .overflow_y_scroll()
            .flex()
            .flex_col();
        for space in &self.projects {
            let selected = self.selected_targets.contains(&space.id);
            let id = space.id.clone();
            project_rows = project_rows.child(
                div()
                    .id(SharedString::from(format!(
                        "automation-project-{}",
                        space.id
                    )))
                    .role(gpui::Role::Button)
                    .mt(px(4.0))
                    .cursor_pointer()
                    .rounded(px(6.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .bg(if selected {
                        theme.accent.opacity(0.12)
                    } else {
                        theme.bg
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.selected_targets.iter().any(|target| target == &id) {
                            this.selected_targets.retain(|target| target != &id);
                        } else {
                            this.selected_targets.push(id.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .child(format!(
                                "{}  {}",
                                if selected { "✓" } else { "○" },
                                space.display_name()
                            )),
                    ),
            );
        }
        card = card.child(project_rows);
        card = card.child(
            div()
                .mt(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child("Manual · Run on demand"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child("Local engine · approval required"),
                ),
        );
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
                            "Creating…"
                        } else {
                            "Create"
                        },
                    )
                    .id("automation-create-submit")
                    .when(
                        self.loading
                            || self.harness.is_none()
                            || self.projects.is_empty()
                            || self.selected_targets.is_empty(),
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
        let mut root = div().id("automations-page").size_full().overflow_y_scroll().child(
            div().w_full().max_w(px(920.0)).mx_auto().px(px(28.0)).pt(px(18.0)).pb(px(48.0)).flex().flex_col().gap(px(18.0))
                .child(div().flex().items_start().gap(px(10.0)).child(div().flex_1().child(div().text_size(px(19.0)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme.text).child("Automations")).child(div().mt(px(4.0)).text_size(px(12.0)).text_color(theme.text_muted).child("Create agent sessions manually for projects on this device.")))
                    .child(div().flex().items_center().gap(px(8.0))
                        .child(div().id("automation-refresh").cursor_pointer().rounded(px(7.0)).border_1().border_color(theme.border).px(px(10.0)).py(px(6.0)).text_size(px(12.0)).text_color(theme.text_muted).on_click(cx.listener(|this, _, _, cx| this.load(cx))).child("Refresh"))
                        .child(div().id("automation-create-top").cursor_pointer().rounded(px(7.0)).bg(theme.accent).px(px(10.0)).py(px(6.0)).text_size(px(12.0)).text_color(theme.text).on_click(cx.listener(|this, _, _, cx| this.open_create(cx))).child("Create automation"))))
                .child(div().h(px(1.0)).bg(theme.border.opacity(0.55)))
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
                    .max_w(px(860.0))
                    .mx_auto()
                    .px(px(28.0))
                    .pt(px(48.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .text_color(theme.text)
                            .child("Loading automations…"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("Create a new automation while your existing ones load."),
                    )
                    .child(
                        div()
                            .id("automation-create-loading")
                            .mt(px(4.0))
                            .cursor_pointer()
                            .rounded(px(7.0))
                            .bg(theme.accent)
                            .px(px(22.0))
                            .py(px(8.0))
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .on_click(cx.listener(|this, _, _, cx| this.open_create(cx)))
                            .child("Create Automation"),
                    ),
            );
        } else if self.automations.is_empty() {
            root = root.child(div().w_full().max_w(px(860.0)).mx_auto().px(px(28.0)).pt(px(48.0)).flex().flex_col().items_center().gap(px(10.0))
                .child(div().text_size(px(16.0)).font_weight(gpui::FontWeight::MEDIUM).text_color(theme.text).child("No automations yet"))
                .child(div().text_size(px(12.0)).text_color(theme.text_muted).child("Create an automation to start an agent session in a local project."))
                .child(div().id("automation-create-empty").mt(px(4.0)).cursor_pointer().rounded(px(7.0)).bg(theme.accent).px(px(22.0)).py(px(8.0)).text_size(px(12.0)).text_color(theme.text).on_click(cx.listener(|this, _, _, cx| this.open_create(cx))).child("Create Automation")));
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
                    .map(|run| format!("Last run · {:?}", run.status))
                    .unwrap_or_else(|| "Not run yet".into());
                let automation_id = automation.id.clone();
                let enabled_next = !automation.enabled;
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
                                                    "Manual · {} project(s) · {latest_summary}",
                                                    automation.targets.len()
                                                )),
                                        ),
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
                                ),
                        ),
                );
            }
        }

        root = root.child(div().w_full().max_w(px(860.0)).mx_auto().px(px(28.0)).pt(px(42.0)).flex().flex_col().gap(px(10.0))
            .child(div().flex().items_center().gap(px(8.0)).child(crate::icons::icon(crate::icons::ALT_ARROW_RIGHT).size(px(12.0)).text_color(theme.text_muted)).child(div().text_size(px(13.0)).font_weight(gpui::FontWeight::MEDIUM).text_color(theme.text).child("Built-in templates")).child(div().text_size(px(11.0)).text_color(theme.text_faint).child("3")))
            .child(div().text_size(px(12.0)).text_color(theme.text_muted).child("Choose a starting point, then review the instructions before creating."))
            .child(div().flex().gap(px(10.0)).children(AUTOMATION_TEMPLATES.iter().map(|template| {
                let id = template.id;
                div().id(SharedString::from(format!("automation-template-{id}"))).flex_1().min_w_0().cursor_pointer().rounded(px(8.0)).border_1().border_color(theme.border).p(px(13.0)).hover(|style| style.bg(theme.surface))
                    .on_click(cx.listener(move |this, _, _, cx| this.use_template(id, cx)))
                    .child(div().flex().justify_between().gap(px(8.0)).child(div().text_size(px(12.0)).font_weight(gpui::FontWeight::MEDIUM).text_color(theme.text).child(template.name)).child(div().text_size(px(10.0)).text_color(theme.text_faint).child("Template")))
                    .child(div().mt(px(7.0)).text_size(px(11.0)).line_height(px(16.0)).text_color(theme.text_muted).child(template.description))
                    .child(div().mt(px(10.0)).text_size(px(10.0)).text_color(theme.text_faint).child("Manual · Local project"))
            }))));

        if let Some(modal) = self.render_form(viewport, cx) {
            root = root.child(modal);
        }
        root.into_any_element()
    }
}
