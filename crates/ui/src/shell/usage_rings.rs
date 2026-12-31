//! Compact per-agent quota rings shown directly above the sidebar's workspace
//! switcher (`fedora` / paired host), ordered to match `Settings → Usage`.
//!
//! Each agent icon sits inside concentric circular quota rings:
//! - Full green (`theme.success`) when unused (`used_fraction == 0.0`)
//! - Shrinks clockwise as quota is consumed (`remaining = 1.0 - used_fraction`)
//! - Transitions to yellow (`theme.warning` at >= 70% used) and red
//!   (`theme.danger` at >= 90% used)

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Context, Hsla, Render, SharedString, Task, Window, canvas, div, prelude::*, px,
};
use komet_proto::{AgentUsageReport, AgentUsageStatus, AgentUsageWindow, HarnessId, UsageReport};
use komet_rpc::methods;

use super::{Route, SettingsSection, Shell};
use crate::context_usage::{paint_arc, paint_circle, paint_ring_track};
use crate::icons::icon;
use crate::motion;
use crate::pickers::harness_brand_icon;
use crate::settings::providers::harness_display_name;
use crate::settings::usage;
use crate::state::GatePhase;
use crate::theme::Theme;

const RING_SIZE: f32 = 36.0;
const OUTER_RADIUS: f32 = 15.4;
const OUTER_STROKE: f32 = 2.2;
const INNER_RADIUS: f32 = 10.8;
const INNER_STROKE: f32 = 2.2;
const SINGLE_RADIUS: f32 = 14.4;
const SINGLE_STROKE: f32 = 2.3;
const NO_QUOTA_STROKE: f32 = 1.6;
const ARC_SEGMENTS: u32 = 96;
const AUTO_REFRESH_AFTER: Duration = Duration::from_secs(120);
const DONE_REFRESH_COOLDOWN: Duration = Duration::from_secs(15);
/// One lap of the live-run comet around a ring.
const ORBIT_PERIOD_SECS: f32 = 1.6;
/// Tail of the comet as a fraction of the circle, drawn in fading slices.
const ORBIT_TAIL: f32 = 0.28;
const ORBIT_SLICES: u32 = 7;
const TOOLTIP_DELAY: Duration = Duration::from_millis(350);
const RING_ANIM_DURATION: Duration = Duration::from_millis(550);

#[derive(Debug, Clone, Copy)]
struct AnimatedRing {
    from: f32,
    to: f32,
    started_at: Instant,
}

impl AnimatedRing {
    fn new(from: f32, to: f32, started_at: Instant) -> Self {
        Self {
            from,
            to,
            started_at,
        }
    }

    fn value_at(&self, now: Instant, reduced_motion: bool) -> (f32, bool) {
        if reduced_motion || (self.from - self.to).abs() < 0.001 {
            return (self.to, false);
        }
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= RING_ANIM_DURATION {
            return (self.to, false);
        }
        let raw_t = elapsed.as_secs_f32() / RING_ANIM_DURATION.as_secs_f32();
        let eased = motion::EASE_OUT_EXPO.eval(raw_t);
        (motion::lerp(self.from, self.to, eased), true)
    }
}

/// Parse the ordered agent list from `UiSettings::usage_agents`, preserving
/// order and dropping unknown or duplicate slugs.
pub(crate) fn parse_ordered_ring_harnesses(slugs: &[String]) -> Vec<HarnessId> {
    let mut out = Vec::with_capacity(slugs.len());
    for slug in slugs {
        if let Some(harness) = HarnessId::from_slug(slug)
            && !out.contains(&harness)
        {
            out.push(harness);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RingTone {
    Green,
    Yellow,
    Red,
}

impl RingTone {
    fn color(self, theme: &Theme) -> Hsla {
        match self {
            Self::Green => theme.success,
            Self::Yellow => theme.warning,
            Self::Red => theme.danger,
        }
    }
}

/// Remaining quota fraction in `[0.0, 1.0]`: `1.0` when fresh, shrinking to
/// `0.0` as `used_fraction` approaches `1.0`.
pub(crate) fn ring_remaining(used_fraction: f32) -> f32 {
    if !used_fraction.is_finite() {
        return 0.0;
    }
    (1.0 - used_fraction).clamp(0.0, 1.0)
}

/// Threshold colors matching `Settings → Usage` and `context_usage`:
/// green (<70% used) -> yellow (70–89% used) -> red (>=90% used).
pub(crate) fn ring_tone(used_fraction: f32) -> RingTone {
    if !used_fraction.is_finite() || used_fraction >= 0.90 {
        RingTone::Red
    } else if used_fraction >= 0.70 {
        RingTone::Yellow
    } else {
        RingTone::Green
    }
}

/// Up to two quota windows for the concentric rings. When an agent exposes more
/// than two buckets (e.g. per-model Antigravity quotas), pick the two tightest
/// windows so yellow/red pressure is always visible.
pub(crate) fn select_ring_windows(windows: &[AgentUsageWindow]) -> Vec<&AgentUsageWindow> {
    if windows.len() <= 2 {
        return windows.iter().collect();
    }
    let mut indexed: Vec<(usize, &AgentUsageWindow)> = windows.iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        b.used_fraction
            .total_cmp(&a.used_fraction)
            .then_with(|| ia.cmp(ib))
    });
    indexed.truncate(2);
    indexed.sort_by_key(|(ix, _)| *ix);
    indexed.into_iter().map(|(_, w)| w).collect()
}

fn has_exposed_quota(windows: &[AgentUsageWindow]) -> bool {
    !windows.is_empty()
}

#[derive(Default)]
pub(super) struct SidebarUsageState {
    reports: HashMap<HarnessId, AgentUsageReport>,
    animated: HashMap<HarnessId, Vec<AnimatedRing>>,
    target_key: Option<String>,
    last_loaded_at: Option<Instant>,
    generation: u64,
    task: Option<Task<()>>,
}

impl SidebarUsageState {
    fn apply_report(&mut self, report: UsageReport, now: Instant) {
        for agent in report.agents {
            let targets: Vec<f32> = agent
                .account
                .as_ref()
                .map(|account| {
                    select_ring_windows(&account.usage_windows)
                        .into_iter()
                        .map(|w| ring_remaining(w.used_fraction))
                        .collect()
                })
                .unwrap_or_default();
            let prev = self.animated.get(&agent.harness);
            let next: Vec<AnimatedRing> = targets
                .into_iter()
                .enumerate()
                .map(|(idx, target)| {
                    let from = prev
                        .and_then(|rings| rings.get(idx))
                        .map(|ring| ring.value_at(now, false).0)
                        .unwrap_or(1.0);
                    if (from - target).abs() > 0.002 {
                        AnimatedRing::new(from, target, now)
                    } else {
                        AnimatedRing::new(target, target, now)
                    }
                })
                .collect();
            self.animated.insert(agent.harness, next);
            self.reports.insert(agent.harness, agent);
        }
    }
}

impl Shell {
    /// Apply a freshly fetched report from `UsagePage` straight into the
    /// sidebar rings, cancelling any older in-flight probe so the two views
    /// never race or drift out of sync.
    pub(super) fn apply_sidebar_usage_report(&mut self, report: UsageReport, cx: &mut Context<Self>) {
        self.sidebar_usage.generation += 1;
        self.sidebar_usage.task = None;
        self.sidebar_usage.last_loaded_at = Some(Instant::now());
        self.sidebar_usage.apply_report(report, Instant::now());
        cx.notify();
    }

    /// Keep the footer's Codex & Antigravity rings aligned with the active
    /// workspace/device, refreshing silently on boot, workspace switch, and
    /// stale intervals.
    pub(super) fn sync_sidebar_usage(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        let ready = matches!(self.state.read(cx).gate(), GatePhase::Ready);
        let harnesses = parse_ordered_ring_harnesses(&self.settings.usage_agents);
        if harnesses.is_empty() {
            return;
        }
        let agents_key = harnesses
            .iter()
            .map(|h| h.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let (engine, target, key) = {
            let state = self.state.read(cx);
            let engine = state.engine().cloned();
            let target = state.harness_target_device();
            let key = engine.as_ref().map(|_| {
                format!(
                    "{}|{}|{}",
                    state.active_workspace,
                    target.as_deref().unwrap_or(""),
                    agents_key
                )
            });
            (engine, target, key)
        };
        let Some(engine) = engine else {
            return;
        };
        if !ready {
            return;
        }
        let target_changed = self.sidebar_usage.target_key != key;
        if target_changed {
            self.sidebar_usage.reports.clear();
            self.sidebar_usage.animated.clear();
            self.sidebar_usage.target_key = key;
            self.sidebar_usage.last_loaded_at = None;
        }
        let due = if force_refresh {
            self.sidebar_usage
                .last_loaded_at
                .is_none_or(|at| at.elapsed() >= DONE_REFRESH_COOLDOWN)
        } else {
            target_changed
                || self
                    .sidebar_usage
                    .last_loaded_at
                    .is_none_or(|at| at.elapsed() >= AUTO_REFRESH_AFTER)
        };
        if !due {
            return;
        }
        self.sidebar_usage.last_loaded_at = Some(Instant::now());
        self.sidebar_usage.generation += 1;
        let generation = self.sidebar_usage.generation;
        let mode = if force_refresh && !target_changed {
            "fresh"
        } else {
            "cached"
        };
        let build_params = |usage_mode: &str| {
            let mut value = serde_json::json!({
                "agents": harnesses,
                "usageMode": usage_mode,
            });
            if let (Some(target), Some(object)) = (target.clone(), value.as_object_mut()) {
                object.insert("targetDeviceId".into(), serde_json::json!(target));
            }
            value
        };
        // On boot / workspace switch, paint persisted samples immediately before
        // running the cached live probe.
        let persisted = target_changed.then(|| build_params("none"));
        let live_params = build_params(mode);
        self.sidebar_usage.task = Some(cx.spawn(async move |this, cx| {
            if let Some(persisted) = persisted
                && let Ok(value) = engine
                    .client()
                    .call(methods::GET_USAGE_REPORT, persisted)
                    .await
                && let Ok(report) = serde_json::from_value::<UsageReport>(value)
            {
                let _ = this.update(cx, |shell, cx| {
                    if shell.sidebar_usage.generation != generation {
                        return;
                    }
                    shell.sidebar_usage.apply_report(report, Instant::now());
                    cx.notify();
                });
            }
            if let Ok(value) = engine
                .client()
                .call(methods::GET_USAGE_REPORT, live_params)
                .await
                && let Ok(report) = serde_json::from_value::<UsageReport>(value)
            {
                let _ = this.update(cx, |shell, cx| {
                    if shell.sidebar_usage.generation != generation {
                        return;
                    }
                    shell.sidebar_usage.apply_report(report, Instant::now());
                    cx.notify();
                });
            }
        }));
    }

    pub(super) fn render_sidebar_usage_rings(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let harnesses: Vec<_> = parse_ordered_ring_harnesses(&self.settings.usage_agents)
            .into_iter()
            .filter(|harness| {
                self.sidebar_usage
                    .reports
                    .get(harness)
                    .and_then(|report| report.account.as_ref())
                    .is_some_and(|account| has_exposed_quota(&account.usage_windows))
            })
            .collect();
        if harnesses.is_empty() {
            return div().into_any_element();
        }
        let now = Utc::now();
        let gap = if harnesses.len() > 6 { 4.0 } else { 6.0 };
        let working = self.state.read(cx).working_harnesses(now);
        let mut items = Vec::with_capacity(harnesses.len());
        for harness in harnesses {
            let live = working.contains(&harness);
            items.push(self.render_agent_usage_ring(harness, live, now, theme, cx));
        }
        div()
            .w_full()
            .px(px(Theme::SPACE_SM))
            .pt(px(2.0))
            .pb(px(Theme::SPACE_XS))
            .flex_none()
            .child(
                div()
                    .id("sidebar-usage-ring-list")
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(gap))
                    .px(px(4.0))
                    .overflow_x_scroll()
                    .track_scroll(&self.usage_rings_scroll)
                    .children(items),
            )
            .into_any_element()
    }

    fn render_agent_usage_ring(
        &self,
        harness: HarnessId,
        live: bool,
        now: DateTime<Utc>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let report = self.sidebar_usage.reports.get(&harness);
        let windows: Vec<AgentUsageWindow> = report
            .and_then(|r| r.account.as_ref())
            .map(|account| account.usage_windows.clone())
            .unwrap_or_default();
        let ring_specs: Vec<(Option<AnimatedRing>, f32, RingTone)> = select_ring_windows(&windows)
            .into_iter()
            .enumerate()
            .map(|(idx, window)| {
                let anim = self
                    .sidebar_usage
                    .animated
                    .get(&harness)
                    .and_then(|rings| rings.get(idx))
                    .copied();
                (
                    anim,
                    ring_remaining(window.used_fraction),
                    ring_tone(window.used_fraction),
                )
            })
            .collect();
        let has_quota = !ring_specs.is_empty();
        let shell_id = cx.entity_id();
        let (mark, _) = harness_brand_icon(harness);
        let icon_size = if ring_specs.len() >= 2 { 11.0 } else { 13.5 };
        let icon_color = if has_quota {
            theme.text
        } else {
            theme.text_muted.opacity(0.7)
        };
        let active_usage = matches!(self.route, Route::Settings(SettingsSection::Usage));
        let hover_key = SharedString::from(format!("sidebar-usage-ring-{}", harness.as_str()));

        let ring_canvas = canvas(
            |_bounds, _window, _cx| (),
            move |bounds, _, window, cx| {
                let reduced = motion::reduced_motion(cx);
                let anim_now = Instant::now();
                let mut still_animating = false;
                let resolved: Vec<(f32, RingTone)> = ring_specs
                    .iter()
                    .map(|(anim, fallback, tone)| {
                        let (rem, active) = match anim {
                            Some(ring) => ring.value_at(anim_now, reduced),
                            None => (*fallback, false),
                        };
                        still_animating |= active;
                        (rem, *tone)
                    })
                    .collect();
                if still_animating {
                    motion::pulse_lease(shell_id, window, cx);
                }
                // A run is in flight on this agent: a comet orbits the ring so
                // the quota reads as "being spent right now".
                let orbit = (live && !reduced).then(|| {
                    motion::pulse_lease(shell_id, window, cx);
                    (motion::pulse_time(cx) / ORBIT_PERIOD_SECS).fract()
                });
                let theme = Theme::of(cx);

                let center_x =
                    (f32::from(bounds.origin.x) + f32::from(bounds.size.width) / 2.0).round();
                let center_y =
                    (f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0).round();
                let track_color = crate::theme::ink(0.16);

                match resolved.as_slice() {
                    [(outer_rem, outer_tone), (inner_rem, inner_tone), ..] => {
                        if let Ok(built) =
                            paint_circle(center_x, center_y, OUTER_RADIUS - 1.0, 48).build()
                        {
                            window.paint_path(built, crate::theme::ink(0.05));
                        }
                        paint_quota_ring(
                            window,
                            center_x,
                            center_y,
                            OUTER_RADIUS,
                            OUTER_STROKE,
                            *outer_rem,
                            *outer_tone,
                            track_color,
                            theme,
                        );
                        paint_quota_ring(
                            window,
                            center_x,
                            center_y,
                            INNER_RADIUS,
                            INNER_STROKE,
                            *inner_rem,
                            *inner_tone,
                            track_color,
                            theme,
                        );
                    }
                    [(rem, tone)] => {
                        if let Ok(built) =
                            paint_circle(center_x, center_y, SINGLE_RADIUS - 1.0, 48).build()
                        {
                            window.paint_path(built, crate::theme::ink(0.05));
                        }
                        paint_quota_ring(
                            window,
                            center_x,
                            center_y,
                            SINGLE_RADIUS,
                            SINGLE_STROKE,
                            *rem,
                            *tone,
                            track_color,
                            theme,
                        );
                    }
                    [] => {
                        if let Ok(built) =
                            paint_circle(center_x, center_y, SINGLE_RADIUS - 0.75, 48).build()
                        {
                            window.paint_path(built, crate::theme::ink(0.03));
                        }
                        if let Ok(built) = paint_ring_track(
                            center_x,
                            center_y,
                            SINGLE_RADIUS,
                            NO_QUOTA_STROKE,
                            ARC_SEGMENTS,
                        )
                        .build()
                        {
                            window.paint_path(built, crate::theme::ink(0.14));
                        }
                    }
                }
                if let Some(phase) = orbit {
                    let radius = if resolved.len() >= 2 {
                        OUTER_RADIUS
                    } else {
                        SINGLE_RADIUS
                    };
                    paint_live_orbit(window, center_x, center_y, radius, phase, theme.busy);
                }
            },
        )
        .size(px(RING_SIZE));

        let tooltip_data = build_tooltip_data(harness, report, &windows, live, now);

        div()
            .id(hover_key.clone())
            .relative()
            .size(px(RING_SIZE))
            .rounded_full()
            .cursor_pointer()
            .bg(motion::hover_blend(
                &hover_key,
                theme.element_hover,
                theme.glass_hover(),
            ))
            .when(active_usage, |el| el.bg(theme.glass_hover()))
            .on_hover(motion::hover_listener(hover_key, cx.entity_id()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_settings(SettingsSection::Usage, cx);
            }))
            .tooltip(move |_, cx| {
                let data = tooltip_data.clone();
                cx.new(|_| UsageRingTooltip { data }).into()
            })
            .tooltip_show_delay(TOOLTIP_DELAY)
            .child(ring_canvas)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(mark).size(px(icon_size)).text_color(icon_color)),
            )
            .into_any_element()
    }
}

/// Live-run comet: a bright head at `phase` (0 = 12 o'clock, clockwise) with
/// a tail fading out behind it, drawn over the ring.
fn paint_live_orbit(
    window: &mut Window,
    center_x: f32,
    center_y: f32,
    radius: f32,
    phase: f32,
    color: Hsla,
) {
    let tau = std::f32::consts::TAU;
    let head = -std::f32::consts::FRAC_PI_2 + phase * tau;
    let slice = ORBIT_TAIL * tau / ORBIT_SLICES as f32;
    for i in 0..ORBIT_SLICES {
        let end = head - slice * i as f32;
        let start = end - slice;
        let alpha = 0.95 * (1.0 - i as f32 / ORBIT_SLICES as f32);
        if let Ok(built) = paint_arc(center_x, center_y, radius, start, end, 2.4, 6).build() {
            window.paint_path(built, color.opacity(alpha));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_quota_ring(
    window: &mut Window,
    center_x: f32,
    center_y: f32,
    radius: f32,
    stroke: f32,
    remaining: f32,
    tone: RingTone,
    track_color: Hsla,
    theme: &Theme,
) {
    let color = tone.color(theme);
    let exhausted_red = tone == RingTone::Red && remaining <= 0.001;
    if exhausted_red
        && let Ok(built) = paint_circle(center_x, center_y, radius - stroke * 0.5, 48).build()
    {
        window.paint_path(built, color.opacity(0.12));
    }
    let track = if exhausted_red {
        color.opacity(0.55)
    } else {
        track_color
    };
    if let Ok(built) = paint_ring_track(center_x, center_y, radius, stroke, ARC_SEGMENTS).build() {
        window.paint_path(built, track);
    }
    if remaining >= 0.999 {
        if let Ok(built) =
            paint_ring_track(center_x, center_y, radius, stroke, ARC_SEGMENTS).build()
        {
            window.paint_path(built, color);
        }
    } else if remaining > 0.001 {
        let start = -std::f32::consts::PI / 2.0;
        let end = start + remaining * std::f32::consts::PI * 2.0;
        let segs = ((ARC_SEGMENTS as f32 * remaining).ceil() as u32).clamp(2, ARC_SEGMENTS);
        if let Ok(built) = paint_arc(center_x, center_y, radius, start, end, stroke, segs).build() {
            window.paint_path(built, color);
        }
    }
}

#[derive(Clone)]
struct TooltipWindowRow {
    label: SharedString,
    value: SharedString,
    tone: RingTone,
    /// Pace + outlook, e.g. "12% in deficit · Runs out in 3h 10m".
    detail: Option<SharedString>,
}

#[derive(Clone)]
struct UsageTooltipData {
    title: SharedString,
    rows: Vec<TooltipWindowRow>,
    status: Option<SharedString>,
    live: bool,
}

fn build_tooltip_data(
    harness: HarnessId,
    report: Option<&AgentUsageReport>,
    windows: &[AgentUsageWindow],
    live: bool,
    now: DateTime<Utc>,
) -> UsageTooltipData {
    let title: SharedString = match harness {
        HarnessId::Antigravity => "Antigravity (agy)".into(),
        other => harness_display_name(other).into(),
    };
    let previous = report.and_then(|r| r.previous_quota.as_ref());
    let rows: Vec<TooltipWindowRow> = windows
        .iter()
        .map(|window| {
            let pct_left = (ring_remaining(window.used_fraction) * 100.0).round() as i64;
            let reset = format_reset_countdown(window.resets_at, now)
                .map(|r| format!(" · {r}"))
                .unwrap_or_default();
            let pace = usage::pace(window, now);
            let sampled = usage::time_to_exhaustion(
                window,
                usage::previous_sample_for(window, previous),
                now,
            );
            let detail = [
                pace.as_ref()
                    .filter(|_| window.used_fraction < 1.0)
                    .map(usage::pace_phrase),
                usage::outlook_phrase(window, pace.as_ref(), sampled),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            TooltipWindowRow {
                label: SharedString::from(window.label.clone()),
                value: SharedString::from(format!("{pct_left}% left{reset}")),
                tone: ring_tone(window.used_fraction),
                detail: (!detail.is_empty()).then(|| SharedString::from(detail)),
            }
        })
        .collect();
    let status = if !rows.is_empty() {
        None
    } else {
        Some(SharedString::from(match report.map(|r| &r.usage_status) {
            Some(AgentUsageStatus::NotReported { message, .. }) => message.clone(),
            Some(AgentUsageStatus::RetrievalError { message, .. }) => message.clone(),
            Some(AgentUsageStatus::Available { .. }) => "No quota windows reported".into(),
            None => "Loading usage…".into(),
        }))
    };
    UsageTooltipData {
        title,
        rows,
        status,
        live,
    }
}

fn format_reset_countdown(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<String> {
    let resets_at = resets_at?;
    let secs = (resets_at - now).num_seconds();
    if secs <= 0 {
        return Some("resetting".into());
    }
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;
    if days > 0 {
        Some(format!("resets in {days}d {}h", hours % 24))
    } else if hours > 0 {
        Some(format!("resets in {hours}h {}m", mins % 60))
    } else {
        Some(format!("resets in {}m", mins.max(1)))
    }
}

struct UsageRingTooltip {
    data: UsageTooltipData,
}

impl Render for UsageRingTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        let mut card = div()
            .min_w(px(190.0))
            .max_w(px(260.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(theme.surface_raised)
            .border_1()
            .border_color(theme.border)
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(self.data.title.clone()),
            );
        for row in &self.data.rows {
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.0))
                    .child(
                        div()
                            .size(px(6.0))
                            .flex_none()
                            .rounded_full()
                            .bg(row.tone.color(theme)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text_muted)
                            .child(row.label.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(theme.font_mono.clone())
                            .text_color(theme.text)
                            .child(row.value.clone()),
                    ),
            );
            if let Some(detail) = &row.detail {
                card = card.child(
                    div()
                        .pl(px(12.0))
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(detail.clone()),
                );
            }
        }
        if self.data.live {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.busy)
                    .child("Running now — quota is moving"),
            );
        }
        if let Some(status) = &self.data.status {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child(status.clone()),
            );
        }
        card.child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_faint)
                .child("Click to open Usage"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(label: &str, used: f32) -> AgentUsageWindow {
        AgentUsageWindow {
            label: label.into(),
            used_fraction: used,
            resets_at: None,
            display_value: None,
            window_seconds: None,
        }
    }

    #[test]
    fn ring_remaining_shrinks_from_full_to_empty() {
        assert!((ring_remaining(0.0) - 1.0).abs() < 1e-6);
        assert!((ring_remaining(0.35) - 0.65).abs() < 1e-6);
        assert!((ring_remaining(1.0) - 0.0).abs() < 1e-6);
        assert!((ring_remaining(1.5) - 0.0).abs() < 1e-6);
        assert!((ring_remaining(-0.2) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn ring_tone_transitions_green_yellow_red() {
        assert_eq!(ring_tone(0.0), RingTone::Green);
        assert_eq!(ring_tone(0.69), RingTone::Green);
        assert_eq!(ring_tone(0.70), RingTone::Yellow);
        assert_eq!(ring_tone(0.89), RingTone::Yellow);
        assert_eq!(ring_tone(0.90), RingTone::Red);
        assert_eq!(ring_tone(1.0), RingTone::Red);
    }

    #[test]
    fn select_ring_windows_keeps_up_to_two_tightest_in_order() {
        let two = vec![win("Session", 0.2), win("Week", 0.5)];
        let picked = select_ring_windows(&two);
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].label, "Session");
        assert_eq!(picked[1].label, "Week");

        let many = vec![win("A", 0.1), win("B", 0.92), win("C", 0.3), win("D", 0.75)];
        let picked = select_ring_windows(&many);
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].label, "B");
        assert_eq!(picked[1].label, "D");
    }

    #[test]
    fn sidebar_quota_widget_requires_exposed_windows() {
        assert!(!has_exposed_quota(&[]));
        assert!(has_exposed_quota(&[win("Session", 0.0)]));
    }

    #[test]
    fn parse_ordered_ring_harnesses_preserves_usage_order_and_dedups() {
        let slugs = vec![
            "claude-code".into(),
            "codex".into(),
            "antigravity".into(),
            "codex".into(),
            "unknown-agent".into(),
            "devin".into(),
            "grok".into(),
        ];
        assert_eq!(
            parse_ordered_ring_harnesses(&slugs),
            vec![
                HarnessId::ClaudeCode,
                HarnessId::Codex,
                HarnessId::Antigravity,
                HarnessId::Devin,
                HarnessId::Grok,
            ]
        );
    }

    #[test]
    fn animated_ring_decreases_smoothly_and_settles() {
        let t0 = Instant::now();
        let ring = AnimatedRing::new(1.0, 0.4, t0);
        let (start, active0) = ring.value_at(t0, false);
        assert!(active0);
        assert!((start - 1.0).abs() < 1e-6);

        let (mid, active_mid) = ring.value_at(t0 + Duration::from_millis(180), false);
        assert!(active_mid);
        assert!(mid < 1.0 && mid > 0.4);

        let (end, active_end) = ring.value_at(t0 + RING_ANIM_DURATION, false);
        assert!(!active_end);
        assert!((end - 0.4).abs() < 1e-6);

        let (snapped, active_reduced) = ring.value_at(t0, true);
        assert!(!active_reduced);
        assert!((snapped - 0.4).abs() < 1e-6);
    }
}
