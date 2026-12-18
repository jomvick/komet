//! First-run onboarding: Welcome → Agents → Appearance → Devices → Permissions → Done.
//!
//! The tour mounts instead of the ready page for as long as it is alive, then
//! persists `UiSettings::onboarding_completed` and hands the window back to the
//! shell. Device pairing is optional; Komet stays local-first and never asks
//! for an account.
//!
//! `KOMET_ONBOARDING=<step>` replays the tour from that step regardless of the
//! saved flag (`welcome|agents|appearance|devices|permissions|done`) — the demo
//! script and styling passes use it.

use gpui::{
    AnyElement, App, Context, Empty, Entity, EventEmitter, ImageFormat, IntoElement, Render,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use komet_engine::registry::HarnessDescriptor;
use komet_proto::{HarnessId, SandboxLevel};
use std::{sync::Arc, time::Duration};

use crate::appearance;
use crate::settings::appearance::AppearancePage;
use crate::settings::providers::ProvidersPage;
use crate::settings::security::{SecurityDefaults, SecurityEvent, SecurityPage, level_title};
use crate::settings::sync::SyncPage;
use crate::settings::widgets;
use crate::state::AppState;
use crate::theme::Theme;

static KOMET_MARK: std::sync::LazyLock<Arc<gpui::Image>> = std::sync::LazyLock::new(|| {
    Arc::new(gpui::Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../assets/komet-mark.png").to_vec(),
    ))
});

static ONBOARDING_LIGHT: std::sync::LazyLock<Arc<gpui::Image>> = std::sync::LazyLock::new(|| {
    Arc::new(gpui::Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../assets/onboarding-light.png").to_vec(),
    ))
});

/// One page of the tour. Transitions are pure so the order is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Agents,
    Appearance,
    Devices,
    Permissions,
    Done,
}

impl Step {
    /// Total pages, for the progress indicator.
    pub fn total(self) -> usize {
        6
    }

    /// 1-based position in the tour.
    pub fn number(self) -> usize {
        match self {
            Step::Welcome => 1,
            Step::Agents => 2,
            Step::Appearance => 3,
            Step::Devices => 4,
            Step::Permissions => 5,
            Step::Done => 6,
        }
    }

    /// Next page; `None` on the last one.
    pub fn next(self) -> Option<Step> {
        match self {
            Step::Welcome => Some(Step::Agents),
            Step::Agents => Some(Step::Appearance),
            Step::Appearance => Some(Step::Devices),
            Step::Devices => Some(Step::Permissions),
            Step::Permissions => Some(Step::Done),
            Step::Done => None,
        }
    }

    /// Previous page; `None` on the first one.
    pub fn previous(self) -> Option<Step> {
        match self {
            Step::Welcome => None,
            Step::Agents => Some(Step::Welcome),
            Step::Appearance => Some(Step::Agents),
            Step::Devices => Some(Step::Appearance),
            Step::Permissions => Some(Step::Devices),
            Step::Done => Some(Step::Permissions),
        }
    }

    /// `KOMET_ONBOARDING` value → step. Accepts the page name and its number.
    pub fn parse(value: &str) -> Option<Step> {
        match value.trim().to_ascii_lowercase().as_str() {
            "welcome" | "1" => Some(Step::Welcome),
            "agents" | "2" => Some(Step::Agents),
            "appearance" | "3" => Some(Step::Appearance),
            "devices" | "4" => Some(Step::Devices),
            "permissions" | "security" | "5" => Some(Step::Permissions),
            "done" | "6" => Some(Step::Done),
            _ => None,
        }
    }
}

/// What the Agents step reports from the REAL catalog (never the placeholder
/// rows, which all claim `installed: true`). Mock is not an agent a user can
/// connect to, so it never counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentsSummary {
    pub installed: usize,
    pub total: usize,
}

pub fn agents_summary(descriptors: &[HarnessDescriptor]) -> AgentsSummary {
    let mut summary = AgentsSummary::default();
    for descriptor in descriptors
        .iter()
        .filter(|descriptor| descriptor.id != HarnessId::Mock)
    {
        summary.total += 1;
        summary.installed += usize::from(descriptor.installed);
    }
    summary
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingEvent {
    /// The tour is over. `add_project` opens the folder picker on the chat
    /// canvas the shell returns to.
    Finish { add_project: bool },
}

pub struct Onboarding {
    state: Entity<AppState>,
    data_dir: std::path::PathBuf,
    step: Step,
    /// Created eagerly: the engine takes up to ~37s to answer ListHarnesses on
    /// a cold boot, so detection starts while the user reads the Welcome page.
    /// Held for the whole tour — recreating it would kill an in-flight login
    /// poll (the browser-wait lives on this entity).
    agents_page: Option<Entity<ProvidersPage>>,
    _agents_observe: Subscription,
    appearance_page: Option<Entity<AppearancePage>>,
    devices_page: Option<Entity<SyncPage>>,
    permissions_page: Option<Entity<SecurityPage>>,
    _security_sub: Option<Subscription>,
    /// The sandbox level chosen during the tour, mirrored for the Done summary.
    sandbox: SandboxLevel,
    /// 0→0.67 draws the comet; 0.67→1.0 moves it into the welcome layout.
    intro_progress: f32,
    _intro_task: Option<Task<()>>,
}

impl EventEmitter<OnboardingEvent> for Onboarding {}

impl Onboarding {
    pub fn new(
        state: Entity<AppState>,
        data_dir: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let agents_page = cx.new(|cx| ProvidersPage::new_embedded(state.clone(), cx));
        let agents_observe = cx.observe(&agents_page, |_, _, cx| cx.notify());
        let sandbox = SecurityDefaults::load(&data_dir).default_sandbox;
        let step = std::env::var("KOMET_ONBOARDING")
            .ok()
            .and_then(|value| Step::parse(&value))
            .unwrap_or(Step::Welcome);
        let mut onboarding = Self {
            state,
            data_dir,
            step,
            agents_page: Some(agents_page),
            _agents_observe: agents_observe,
            appearance_page: None,
            devices_page: None,
            permissions_page: None,
            _security_sub: None,
            sandbox,
            intro_progress: if step == Step::Welcome { 0.0 } else { 1.0 },
            _intro_task: None,
        };
        if step == Step::Welcome {
            onboarding._intro_task = Some(cx.spawn(async move |this, cx| {
                // 36 ticks draw the mark (~900 ms), then 18 ticks bring in the
                // welcome copy and move the logo to its final position (~450 ms).
                for frame in 1..=54 {
                    cx.background_executor()
                        .timer(Duration::from_millis(25))
                        .await;
                    let progress = frame as f32 / 54.0;
                    if this
                        .update(cx, |onboarding, cx| {
                            onboarding.intro_progress = progress;
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        onboarding
    }

    fn advance(&mut self, cx: &mut Context<Self>) {
        let Some(next) = self.step.next() else {
            self.finish(false, cx);
            return;
        };
        self.step = next;
        cx.notify();
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        if let Some(previous) = self.step.previous() {
            self.step = previous;
            cx.notify();
        }
    }

    fn finish(&mut self, add_project: bool, cx: &mut Context<Self>) {
        cx.emit(OnboardingEvent::Finish { add_project });
    }

    /// Whether the current page lets the user continue. Agents is the only
    /// page that can block: with no agent installed there is nothing to talk
    /// to, so "Continue" is off and a "Later" escape hatch appears instead.
    fn can_advance(&self, cx: &App) -> bool {
        if self.step != Step::Agents {
            return true;
        }
        let Some(page) = self.agents_page.as_ref() else {
            return false;
        };
        page.read(cx)
            .harnesses()
            .ready()
            .is_some_and(|list| agents_summary(list).installed > 0)
    }

    /// The one-line status under the Agents heading. The engine attaches in
    /// the background on a cold boot, so "Looking" and "Starting" are normal,
    /// not failures.
    fn agents_note(&self, cx: &App) -> (SharedString, bool) {
        let loadable = self
            .agents_page
            .as_ref()
            .map(|page| page.read(cx).harnesses());
        match loadable {
            Some(crate::popover::Loadable::Ready(list)) => {
                let summary = agents_summary(list);
                if summary.installed > 0 {
                    (
                        format!(
                            "{} of {} agent CLIs installed — open one to sign in or update it.",
                            summary.installed, summary.total
                        )
                        .into(),
                        false,
                    )
                } else {
                    (
                        "No agent CLI found. Open an agent card below to check installation options, or continue later."
                            .into(),
                        false,
                    )
                }
            }
            Some(crate::popover::Loadable::Error(_)) if self.state.read(cx).engine().is_none() => {
                ("Starting the engine…".into(), false)
            }
            Some(crate::popover::Loadable::Error(message)) => (message.clone().into(), true),
            _ => ("Looking for agents…".into(), false),
        }
    }

    fn render_body(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match self.step {
            Step::Welcome => self.render_welcome(theme),
            Step::Agents => {
                if self.agents_page.is_none() {
                    self.agents_page =
                        Some(cx.new(|cx| ProvidersPage::new_embedded(self.state.clone(), cx)));
                }
                let (note, failed) = self.agents_note(cx);
                let page = self.agents_page.clone();
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .mt(px(10.0))
                            .text_size(px(12.5))
                            .line_height(px(18.0))
                            .text_color(if failed {
                                theme.danger_muted
                            } else {
                                theme.text_muted
                            })
                            .child(note),
                    )
                    .child(div().mt(px(20.0)).children(page))
                    .into_any_element()
            }
            Step::Appearance => {
                if self.appearance_page.is_none() {
                    self.appearance_page = Some(cx.new(AppearancePage::new_embedded));
                }
                div()
                    .flex()
                    .flex_col()
                    .child(div().mt(px(20.0)).children(self.appearance_page.clone()))
                    .into_any_element()
            }
            Step::Devices => {
                if self.devices_page.is_none() {
                    self.devices_page =
                        Some(cx.new(|cx| SyncPage::new_embedded(self.state.clone(), cx)));
                }
                div()
                    .flex()
                    .flex_col()
                    .child(div().mt(px(20.0)).children(self.devices_page.clone()))
                    .into_any_element()
            }
            Step::Permissions => {
                if self.permissions_page.is_none() {
                    let level = self.sandbox;
                    let page = cx.new(|cx| SecurityPage::new_embedded(level, cx));
                    self._security_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Onboarding, _, event: &SecurityEvent, cx| {
                            let SecurityEvent::DefaultSandboxChanged(level) = *event;
                            this.sandbox = level;
                            if let Err(err) = (SecurityDefaults {
                                default_sandbox: level,
                            })
                            .save(&this.data_dir)
                            {
                                tracing::warn!(error = %err, "security-defaults save failed");
                            }
                            this.state
                                .update(cx, |state, _| state.set_new_chat_access(level));
                            cx.notify();
                        },
                    ));
                    self.permissions_page = Some(page);
                }
                div()
                    .flex()
                    .flex_col()
                    .child(div().mt(px(20.0)).children(self.permissions_page.clone()))
                    .into_any_element()
            }
            Step::Done => {
                let agents = self.agents_page.as_ref().and_then(|page| {
                    page.read(cx)
                        .harnesses()
                        .ready()
                        .map(|list| agents_summary(list))
                });
                let agents_label: SharedString = match agents {
                    Some(summary) if summary.installed > 0 => {
                        format!("{} installed", summary.installed).into()
                    }
                    Some(_) => "None detected".into(),
                    None => "Not detected".into(),
                };
                let appearance = appearance::mode(cx).label().to_string();
                let devices_label: SharedString = match self.state.read(cx).paired_envs.len() {
                    0 => "Not configured".into(),
                    1 => "1 paired".into(),
                    count => format!("{count} paired").into(),
                };
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(24.0))
                    .child(
                        gpui::img(KOMET_MARK.clone())
                            .size(px(96.0))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .mt(px(20.0))
                            .text_size(px(22.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(SharedString::from("You're all set")),
                    )
                    .child(
                        div()
                            .mt(px(8.0))
                            .text_size(px(13.0))
                            .line_height(px(20.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(
                                "Everything here can be changed later from Settings.",
                            )),
                    )
                    .child(
                        div()
                            .mt(px(28.0))
                            .w_full()
                            .max_w(px(420.0))
                            .flex()
                            .flex_col()
                            .child(summary_row(theme, "Agents", agents_label))
                            .child(summary_row(
                                theme,
                                "Appearance",
                                SharedString::from(appearance),
                            ))
                            .child(summary_row(theme, "VPS", devices_label))
                            .child(summary_row(
                                theme,
                                "Permissions",
                                SharedString::from(level_title(self.sandbox)),
                            )),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_welcome(&self, theme: &Theme) -> AnyElement {
        let progress = self.intro_progress.clamp(0.0, 1.0);
        let reveal = (progress / 0.67).clamp(0.0, 1.0);
        let transition = ((progress - 0.67) / 0.33).clamp(0.0, 1.0);
        let logo_size = 236.0 - 54.0 * transition;
        let logo_left = 326.0 - 246.0 * transition;
        let logo_top = 48.0 - 4.0 * transition;
        let visible_width = logo_size * reveal;

        div()
            .relative()
            .w_full()
            .max_w(px(860.0))
            .h(px(320.0))
            .mx_auto()
            .child(
                div()
                    .absolute()
                    .left(px(logo_left))
                    .top(px(logo_top))
                    .size(px(logo_size))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .w(px(visible_width))
                            .h(px(logo_size))
                            .overflow_hidden()
                            .child(
                                gpui::img(KOMET_MARK.clone())
                                    .size(px(logo_size))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .left(px(530.0 - 140.0 * transition))
                    .top(px(76.0))
                    .w(px(420.0))
                    .opacity(transition)
                    .flex()
                    .flex_col()
                    .text_left()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .child("LOCAL-FIRST BY DESIGN"),
                    )
                    .child(
                        div()
                            .mt(px(14.0))
                            .text_size(px(34.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child("Welcome to Komet"),
                    )
                    .child(
                        div()
                            .mt(px(12.0))
                            .text_size(px(15.0))
                            .line_height(px(24.0))
                            .text_color(theme.text_muted)
                            .child("One workspace for every coding agent on this machine. Your projects and conversations stay here; connect another device only when you choose."),
                    )
                    .child(
                        div()
                            .mt(px(22.0))
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("No account required. You stay in control."),
                    ),
            )
            .into_any_element()
    }

    fn render_footer(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let step = self.step;
        let can_advance = self.can_advance(cx);
        let mut actions = div().flex().flex_row().items_center().gap(px(10.0));
        if step == Step::Agents && !can_advance {
            actions = actions.child(
                widgets::ghost_action(theme)
                    .id("onboarding-later")
                    .text_size(px(13.0))
                    .hover(|s| widgets::ghost_hover(theme, s))
                    .on_click(cx.listener(|this, _, _, cx| this.advance(cx)))
                    .child(SharedString::from("Later")),
            );
        }
        let primary = if step == Step::Done {
            primary_button(theme, "onboarding-start", "Start using Komet")
                .on_click(cx.listener(|this, _, _, cx| this.finish(false, cx)))
        } else {
            let button = primary_button(
                theme,
                "onboarding-continue",
                if step == Step::Welcome {
                    "Get started"
                } else {
                    "Continue"
                },
            );
            if can_advance {
                button.on_click(cx.listener(|this, _, _, cx| this.advance(cx)))
            } else {
                button.opacity(0.4)
            }
        };
        actions = actions.child(primary);

        let back = match step.previous() {
            Some(_) => widgets::ghost_action(theme)
                .id("onboarding-back")
                .text_size(px(13.0))
                .hover(|s| widgets::ghost_hover(theme, s))
                .on_click(cx.listener(|this, _, _, cx| this.back(cx)))
                .child(SharedString::from("Back"))
                .into_any_element(),
            None => Empty.into_any_element(),
        };
        let close = widgets::ghost_action(theme)
            .id("onboarding-close")
            .text_size(px(13.0))
            .hover(|s| widgets::ghost_hover(theme, s))
            .on_click(cx.listener(|this, _, _, cx| this.finish(false, cx)))
            .child(SharedString::from("Close"));

        let left_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(close)
            .when(step != Step::Done, |el| el.child(back))
            .child(progress(theme, step));

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .when(step == Step::Done, |el| {
                el.child(
                    widgets::ghost_action(theme)
                        .id("onboarding-add-project")
                        .text_size(px(13.0))
                        .hover(|s| widgets::ghost_hover(theme, s))
                        .on_click(cx.listener(|this, _, _, cx| this.finish(true, cx)))
                        .child(SharedString::from("Add a project")),
                )
            })
            .child(left_controls)
            .child(actions)
            .into_any_element()
    }
}

impl Render for Onboarding {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let content = self.render_body(&theme, cx);
        let body = if matches!(self.step, Step::Welcome | Step::Done) {
            div()
                .id("onboarding-body")
                .flex_1()
                .min_h_0()
                .w_full()
                .max_w(px(1080.0))
                .px(px(28.0))
                .py(px(28.0))
                .overflow_y_scroll()
                .when(self.step == Step::Welcome, |body| {
                    body.flex().items_center().justify_center()
                })
                .child(content)
                .into_any_element()
        } else {
            let (eyebrow, title, description) = match self.step {
                Step::Agents => (
                    "MODEL",
                    "Bring your agents",
                    "Connect the tools you already use. You can add more at any time.",
                ),
                Step::Appearance => (
                    "APPEARANCE",
                    "Make it yours",
                    "Choose a comfortable look for this device.",
                ),
                Step::Devices => (
                    "DEVICES",
                    "Connect another device",
                    "Pair an optional VPS or leave this workspace on this machine.",
                ),
                Step::Permissions => (
                    "SECURITY",
                    "Set your defaults",
                    "Choose the starting access level for new agent sessions.",
                ),
                _ => ("SETUP", "Komet", ""),
            };
            let sidebar = div()
                .w(px(300.0))
                .flex_none()
                .flex()
                .flex_col()
                .justify_center()
                .child(
                    gpui::img(KOMET_MARK.clone())
                        .size(px(88.0))
                        .object_fit(gpui::ObjectFit::Contain),
                )
                .child(
                    div()
                        .mt(px(24.0))
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child("SETUP  /  01—05"),
                )
                .child(
                    div()
                        .mt(px(24.0))
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(eyebrow),
                )
                .child(
                    div()
                        .mt(px(16.0))
                        .text_size(px(32.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(title),
                )
                .child(
                    div()
                        .mt(px(12.0))
                        .text_size(px(14.0))
                        .line_height(px(22.0))
                        .text_color(theme.text_muted)
                        .child(description),
                );
            div()
                .id("onboarding-body")
                .flex_1()
                .min_h_0()
                .w_full()
                .max_w(px(1080.0))
                .px(px(28.0))
                .py(px(28.0))
                .flex()
                .items_stretch()
                .gap(px(56.0))
                .child(sidebar)
                .child(
                    div()
                        .id("onboarding-content-scroll")
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(content),
                )
                .into_any_element()
        };
        let footer = self.render_footer(&theme, cx);
        let chrome_visible = self.step != Step::Welcome || self.intro_progress >= 0.67;
        div()
            .id("onboarding")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui::rgb(0x111213))
            .text_color(gpui::rgb(0xf4f3f7))
            .child(
                div().absolute().inset_0().child(
                    gpui::img(ONBOARDING_LIGHT.clone())
                        .size_full()
                        .object_fit(gpui::ObjectFit::Fill),
                ),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .when(chrome_visible, |root| {
                        root.child(
                            div()
                                .w_full()
                                .max_w(px(1080.0))
                                .px(px(28.0))
                                .pt(px(28.0))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child("KOMET  /  SETUP"),
                                ),
                        )
                    })
                    .child(body)
                    .when(chrome_visible, |root| {
                        root.child(
                            div()
                                .w_full()
                                .max_w(px(1080.0))
                                .px(px(28.0))
                                .pb(px(28.0))
                                .pt(px(12.0))
                                .child(footer),
                        )
                    }),
            )
    }
}

/// Progress bars + "n / total" — the footer indicator stays in place as the
/// right-hand page content scrolls.
fn progress(theme: &Theme, step: Step) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .children((1..=step.total()).map(|n| {
            div()
                .h(px(3.0))
                .w(px(28.0))
                .rounded(px(2.0))
                .bg(if n <= step.number() {
                    theme.text
                } else {
                    theme.border
                })
        }))
        .child(
            div()
                .ml(px(10.0))
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{} / {}",
                    step.number(),
                    step.total()
                ))),
        )
}

fn summary_row(theme: &Theme, label: &str, value: SharedString) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .py(px(10.0))
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme.text)
                .child(value),
        )
}

/// Solid action button shared by first-run setup surfaces.
fn primary_button(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(36.0))
        .px(px(18.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .bg(theme.text)
        .text_size(px(13.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.on_solid)
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(SharedString::from(label))
                .child(
                    div()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme.on_solid.opacity(0.28))
                        .bg(theme.on_solid.opacity(0.08))
                        .px(px(6.0))
                        .py(px(2.0))
                        .text_size(px(10.0))
                        .child("Tab"),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use komet_proto::SteeringMode;

    fn descriptor(id: HarnessId, installed: bool) -> HarnessDescriptor {
        HarnessDescriptor {
            id,
            name: format!("{id:?}"),
            supports_steering: true,
            steering_mode: SteeringMode::StepBoundary,
            reasoning_levels: Vec::new(),
            installed,
            enabled: None,
            surface: Default::default(),
            capabilities: Default::default(),
        }
    }

    #[test]
    fn step_walks_forward_and_back() {
        let mut step = Step::Welcome;
        let mut forward = Vec::new();
        while let Some(next) = step.next() {
            forward.push(next);
            step = next;
        }
        assert_eq!(
            forward,
            vec![
                Step::Agents,
                Step::Appearance,
                Step::Devices,
                Step::Permissions,
                Step::Done
            ]
        );
        assert!(Step::Welcome.previous().is_none());
        assert!(Step::Done.next().is_none());
        // And back down the same chain.
        let mut step = Step::Done;
        while let Some(previous) = step.previous() {
            step = previous;
        }
        assert_eq!(step, Step::Welcome);
    }

    #[test]
    fn step_numbers_are_one_based_and_match_the_order() {
        for (ix, step) in [
            Step::Welcome,
            Step::Agents,
            Step::Appearance,
            Step::Devices,
            Step::Permissions,
            Step::Done,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(step.number(), ix + 1);
            assert_eq!(step.total(), 6);
        }
    }

    #[test]
    fn step_parses_names_and_numbers() {
        assert_eq!(Step::parse("welcome"), Some(Step::Welcome));
        assert_eq!(Step::parse(" 2 "), Some(Step::Agents));
        assert_eq!(Step::parse("4"), Some(Step::Devices));
        assert_eq!(Step::parse("permissions"), Some(Step::Permissions));
        assert_eq!(Step::parse("security"), Some(Step::Permissions));
        assert_eq!(Step::parse("devices"), Some(Step::Devices));
        assert_eq!(Step::parse("done"), Some(Step::Done));
        assert_eq!(Step::parse("nope"), None);
    }

    #[test]
    fn agents_summary_ignores_mock_and_counts_installed() {
        let summary = agents_summary(&[
            descriptor(HarnessId::ClaudeCode, true),
            descriptor(HarnessId::Codex, false),
            descriptor(HarnessId::Mock, true),
        ]);
        assert_eq!(
            summary,
            AgentsSummary {
                installed: 1,
                total: 2
            }
        );
    }

    #[test]
    fn agents_summary_is_empty_without_real_agents() {
        assert_eq!(
            agents_summary(&[descriptor(HarnessId::Mock, true)]),
            AgentsSummary::default()
        );
    }
}
