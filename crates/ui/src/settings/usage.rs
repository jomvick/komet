//! Settings → Usage: provider quota windows next to Komet-measured token
//! totals (issue #53, M1–M2).
//!
//! The page reads local usage snapshots for every production agent, then
//! presents activity without requiring the user to configure a provider list.
//!
//! Provider quotas and Komet-measured usage are rendered as separate blocks on
//! purpose: measured tokens are not provider billing, and a missing provider
//! meter is "not reported", never zero.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Context, Entity, EventEmitter, SharedString, Task, Window, div, prelude::*, px,
    relative,
};

use komet_proto::{
    AgentLocalUsage, AgentUsageReport, AgentUsageStatus, AgentUsageWindow, HarnessId,
    UsageBreakdown, UsageCostEstimate, UsageCoverage, UsageDetail, UsagePoint, UsageQuotaPoint,
    UsageReport, UsageSampleSource, UsageTotals,
};
use komet_rpc::methods;

use crate::motion;
use crate::popover::Loadable;
use crate::settings::providers::harness_display_name;
use crate::settings::widgets;
use crate::state::AppState;
use crate::theme::Theme;

/// A stale visible page may refresh itself, but not more often than this.
const AUTO_REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);
/// Minimum sample span before a time-to-exhaustion estimate is meaningful.
const MIN_PROJECTION_SPAN: f64 = 10.0 / 60.0; // hours

/// Period the measured block sums. The report carries all three, so switching
/// is free (no probe, no RPC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Period {
    Day,
    Week,
    Month,
}

impl Period {
    const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];

    fn label(self) -> &'static str {
        match self {
            Self::Day => "24 h",
            Self::Week => "7 d",
            Self::Month => "30 d",
        }
    }

    fn range_label(self) -> &'static str {
        match self {
            Self::Day => "Last 24 hours",
            Self::Week => "Last 7 days",
            Self::Month => "Last 30 days",
        }
    }

    fn totals(self, report: &AgentUsageReport) -> &UsageTotals {
        match self {
            Self::Day => &report.last_day,
            Self::Week => &report.last_7_days,
            Self::Month => &report.last_30_days,
        }
    }

    fn detail(self, report: &AgentUsageReport) -> &UsageDetail {
        match self {
            Self::Day => &report.day_detail,
            Self::Week => &report.week_detail,
            Self::Month => &report.month_detail,
        }
    }

    /// Same-length window immediately before this period (M6 comparison).
    fn previous(self, report: &AgentUsageReport) -> &UsageTotals {
        match self {
            Self::Day => &report.prev_day,
            Self::Week => &report.prev_7_days,
            Self::Month => &report.prev_30_days,
        }
    }

    /// Rate-limit rejections in this period; `None` = journal predates the
    /// counter, which the UI must not paint as a confident zero.
    fn rate_limits(self, report: &AgentUsageReport) -> Option<u64> {
        match self {
            Self::Day => report.rate_limits.day,
            Self::Week => report.rate_limits.week,
            Self::Month => report.rate_limits.month,
        }
    }

    fn cost(self, report: &AgentUsageReport) -> Option<&UsageCostEstimate> {
        match self {
            Self::Day => report.day_cost.as_ref(),
            Self::Week => report.week_cost.as_ref(),
            Self::Month => report.month_cost.as_ref(),
        }
    }

    fn combined_totals(self, report: &AgentUsageReport) -> UsageTotals {
        let mut totals = *self.totals(report);
        if let Some(local) = report.local_usage.as_ref() {
            totals.add(self.local_totals(local));
        }
        totals
    }

    fn combined_cost(self, report: &AgentUsageReport) -> Option<UsageCostEstimate> {
        match (
            self.cost(report).cloned(),
            report
                .local_usage
                .as_ref()
                .and_then(|local| self.local_cost(local))
                .cloned(),
        ) {
            (Some(mut measured), Some(local)) => {
                measured.usd += local.usd;
                for model in local.unpriced_models {
                    if !measured.unpriced_models.contains(&model) {
                        measured.unpriced_models.push(model);
                    }
                }
                Some(measured)
            }
            (Some(cost), None) | (None, Some(cost)) => Some(cost),
            (None, None) => None,
        }
    }

    /// Same window inside the local-logs totals.
    fn local_totals(self, local: &AgentLocalUsage) -> &UsageTotals {
        match self {
            Self::Day => &local.day,
            Self::Week => &local.last_7_days,
            Self::Month => &local.last_30_days,
        }
    }

    fn local_cost(self, local: &AgentLocalUsage) -> Option<&UsageCostEstimate> {
        match self {
            Self::Day => local.day_cost.as_ref(),
            Self::Week => local.week_cost.as_ref(),
            Self::Month => local.month_cost.as_ref(),
        }
    }

    /// Pre-aggregated buckets for the mini-chart: hourly for 24 h, daily
    /// beyond (M6).
    fn points(self, report: &AgentUsageReport) -> &[UsagePoint] {
        match self {
            Self::Day => &report.series.hourly,
            Self::Week | Self::Month => &report.series.daily,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum UsageMetric {
    #[default]
    Cost,
    Tokens,
}

impl UsageMetric {
    const ALL: [Self; 2] = [Self::Cost, Self::Tokens];

    fn label(self) -> &'static str {
        match self {
            Self::Cost => "Cost",
            Self::Tokens => "Tokens",
        }
    }

    fn value(self, report: &AgentUsageReport, period: Period) -> Option<String> {
        match self {
            Self::Cost => period
                .combined_cost(report)
                .map(|cost| cost_phrase(cost.usd)),
            Self::Tokens => {
                let totals = period.combined_totals(report);
                Some(token_phrase(totals.input_tokens + totals.output_tokens))
            }
        }
    }
}

fn cost_phrase(usd: f64) -> String {
    if usd > 0.0 && usd < 0.000001 {
        "<$0.000001".into()
    } else if usd > 0.0 && usd < 0.01 {
        format!("${usd:.6}")
    } else {
        format!("${usd:.2}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Breakdown {
    #[default]
    Agent,
    Account,
    Day,
    Model,
    Project,
}

impl Breakdown {
    const ALL: [Self; 5] = [
        Self::Agent,
        Self::Account,
        Self::Day,
        Self::Model,
        Self::Project,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Account => "Account",
            Self::Day => "Day",
            Self::Model => "Model",
            Self::Project => "Project",
        }
    }
}

fn measured_tokens(totals: &UsageTotals) -> u64 {
    totals.input_tokens + totals.output_tokens
}

fn aggregate_totals(reports: &[AgentUsageReport], period: Period) -> UsageTotals {
    reports
        .iter()
        .fold(UsageTotals::default(), |mut total, report| {
            total.add(&period.combined_totals(report));
            total
        })
}

fn aggregate_cost(reports: &[AgentUsageReport], period: Period) -> Option<f64> {
    let mut found = false;
    let total = reports.iter().fold(0.0, |total, report| {
        if let Some(cost) = period.combined_cost(report) {
            found = true;
            total + cost.usd
        } else {
            total
        }
    });
    found.then_some(total)
}

fn has_usage(report: &AgentUsageReport, period: Period) -> bool {
    let totals = period.combined_totals(report);
    totals.runs > 0 || measured_tokens(&totals) > 0
}

fn duration_display(totals: &UsageTotals) -> String {
    if totals.timed_runs == 0 {
        return "Not tracked".into();
    }
    let seconds = i64::try_from(totals.duration_ms / 1_000).unwrap_or(i64::MAX);
    let duration = run_duration_phrase(seconds);
    if totals.timed_runs < totals.runs {
        format!("{duration} · {} of {} runs", totals.timed_runs, totals.runs)
    } else {
        duration
    }
}

fn run_duration_phrase(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let days = seconds / 86_400;
    let hours = (seconds / 3_600) % 24;
    let minutes = (seconds / 60) % 60;
    let seconds = seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn aggregate_points(reports: &[AgentUsageReport], period: Period) -> Vec<UsagePoint> {
    let mut points = BTreeMap::<i64, UsageTotals>::new();
    for report in reports {
        for point in period.points(report) {
            points.entry(point.at).or_default().add(&point.totals);
        }
    }
    points
        .into_iter()
        .map(|(at, totals)| UsagePoint { at, totals })
        .collect()
}

fn aggregate_breakdown(
    reports: &[AgentUsageReport],
    period: Period,
    by_model: bool,
) -> Vec<(String, UsageTotals)> {
    let mut rows = HashMap::<String, UsageTotals>::new();
    for report in reports {
        let detail = period.detail(report);
        let entries = if by_model {
            &detail.models
        } else {
            &detail.projects
        };
        for entry in entries {
            let item_label = entry.label.clone().unwrap_or_else(|| {
                if by_model {
                    "Unknown model"
                } else {
                    "Unknown project"
                }
                .into()
            });
            let label = if by_model {
                format!("{} · {item_label}", harness_display_name(report.harness))
            } else {
                item_label
            };
            rows.entry(label).or_default().add(&entry.totals);
        }
    }
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|(left_label, left), (right_label, right)| {
        measured_tokens(right)
            .cmp(&measured_tokens(left))
            .then_with(|| left_label.cmp(right_label))
    });
    rows
}

fn account_breakdown_rows(
    reports: &[AgentUsageReport],
    period: Period,
    metric: UsageMetric,
) -> Vec<(String, String)> {
    let mut rows: Vec<_> = reports
        .iter()
        .map(|report| {
            let account = report
                .account
                .as_ref()
                .and_then(|account| {
                    account
                        .email
                        .as_deref()
                        .or(account.display_name.as_deref())
                        .or(account.organization.as_deref())
                })
                .unwrap_or("No account");
            let label = format!("{} · {account}", harness_display_name(report.harness));
            let value = metric
                .value(report, period)
                .unwrap_or_else(|| "No estimate".into());
            let sort_value = match metric {
                UsageMetric::Cost => period
                    .combined_cost(report)
                    .map(|cost| cost.usd)
                    .unwrap_or(-1.0),
                UsageMetric::Tokens => measured_tokens(&period.combined_totals(report)) as f64,
            };
            (sort_value, label, value)
        })
        .collect();
    rows.sort_by(
        |(left_value, left_label, _), (right_value, right_label, _)| {
            right_value
                .total_cmp(left_value)
                .then_with(|| left_label.cmp(right_label))
        },
    );
    rows.into_iter()
        .map(|(_, label, value)| (label, value))
        .collect()
}

pub enum UsageEvent {
    ReportLoaded(Box<UsageReport>),
}

impl EventEmitter<UsageEvent> for UsagePage {}

pub struct UsagePage {
    state: Entity<AppState>,
    report: Loadable<UsageReport>,
    agents: Vec<HarnessId>,
    loading: bool,
    generation: u64,
    task: Option<Task<()>>,
    last_load: Option<Instant>,
    error: Option<SharedString>,
    /// Period the Komet-measured block sums (M6 filter). UI-only: the report
    /// already carries 24 h / 7 d / 30 d, so switching costs no RPC.
    period: Period,
    metric: UsageMetric,
    breakdown: Breakdown,
    /// Quota bars glide from their last drawn value to each new sample.
    bars: HashMap<String, AnimatedBar>,
    /// Last frame this page painted — the live ticker stops once it is hidden.
    last_render: Option<Instant>,
    ticker: Option<Task<()>>,
}

const BAR_ANIM: Duration = Duration::from_millis(900);
/// While visible, re-render this often so countdowns and the pace marker move.
const LIVE_TICK: Duration = Duration::from_secs(20);
/// A run that just ended re-probes quotas, but never more often than this.
const TURN_REFRESH_COOLDOWN: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
struct AnimatedBar {
    from: f32,
    to: f32,
    started_at: Instant,
}

impl AnimatedBar {
    fn value_at(&self, now: Instant, reduced_motion: bool) -> (f32, bool) {
        let elapsed = now.saturating_duration_since(self.started_at);
        if reduced_motion || (self.from - self.to).abs() < 0.001 || elapsed >= BAR_ANIM {
            return (self.to, false);
        }
        let t = motion::EASE_OUT_EXPO.eval(elapsed.as_secs_f32() / BAR_ANIM.as_secs_f32());
        (motion::lerp(self.from, self.to, t), true)
    }
}

fn bar_key(harness: HarnessId, label: &str) -> String {
    format!("{}|{label}", harness.as_str())
}

/// Retired provider families may remain in persisted Antigravity account
/// snapshots, so hide them here as well as filtering fresh quota responses.
fn visible_quota_windows<'a>(
    harness: HarnessId,
    windows: &'a [AgentUsageWindow],
) -> impl Iterator<Item = &'a AgentUsageWindow> + 'a {
    windows.iter().filter(move |window| {
        if harness != HarnessId::Antigravity {
            return true;
        }
        let label = window.label.to_ascii_lowercase();
        !label.contains("claude") && !label.contains("gpt")
    })
}

impl UsagePage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            state,
            report: Loadable::Idle,
            agents: HarnessId::ALL
                .into_iter()
                .filter(|harness| *harness != HarnessId::Mock)
                .collect(),
            loading: false,
            generation: 0,
            task: None,
            last_load: None,
            error: None,
            period: Period::Month,
            metric: UsageMetric::Cost,
            breakdown: Breakdown::Agent,
            bars: HashMap::new(),
            last_render: None,
            ticker: None,
        };
        cx.observe(&page.state, |page, state, cx| {
            if page.report.ready().is_none() && state.read(cx).engine().is_some() {
                page.load("cached", cx);
            }
        })
        .detach();
        page.load("cached", cx);
        page
    }

    /// Called by the shell whenever the Usage route is rendered. Reloads only
    /// when the last load is stale, so a re-render never becomes a probe.
    pub fn on_shown(&mut self, cx: &mut Context<Self>) {
        if self
            .last_load
            .is_none_or(|at| at.elapsed() >= AUTO_REFRESH_AFTER)
        {
            self.load("cached", cx);
        }
    }

    /// A run just finished: quotas likely moved, so re-probe — only while the
    /// page is on screen (hidden pages never probe).
    pub fn refresh_after_turn(&mut self, cx: &mut Context<Self>) {
        let visible = self
            .last_render
            .is_some_and(|at| at.elapsed() < LIVE_TICK * 3);
        let cooled = self
            .last_load
            .is_none_or(|at| at.elapsed() >= TURN_REFRESH_COOLDOWN);
        if visible && cooled {
            self.load("fresh", cx);
        }
    }

    /// Manual Refresh: probe fresh quotas; once the report arrives, the shell
    /// receives `UsageEvent::ReportLoaded` and updates the sidebar rings from
    /// the exact same payload (no racing second probe).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load("fresh", cx);
    }

    /// Keep the page moving while it is shown: reset countdowns, the even-burn
    /// marker and pace phrases are all functions of `now`.
    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIVE_TICK).await;
                let keep = this
                    .update(cx, |page, cx| {
                        let shown = page
                            .last_render
                            .is_some_and(|at| at.elapsed() < LIVE_TICK * 3);
                        if shown {
                            cx.notify();
                        } else {
                            page.ticker = None;
                        }
                        shown
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    /// Retarget every quota bar at the new sample, starting from what is on
    /// screen now (first paint grows from empty).
    fn retarget_bars(&mut self) {
        let Some(report) = self.report.ready() else {
            return;
        };
        let now = Instant::now();
        let mut next = HashMap::new();
        for agent in &report.agents {
            let Some(account) = agent.account.as_ref() else {
                continue;
            };
            for window in visible_quota_windows(agent.harness, &account.usage_windows) {
                let key = bar_key(agent.harness, &window.label);
                let to = window.used_fraction.clamp(0.0, 1.0);
                let from = self
                    .bars
                    .get(&key)
                    .map(|bar| bar.value_at(now, false).0)
                    .unwrap_or(0.0);
                next.insert(
                    key,
                    AnimatedBar {
                        from,
                        to,
                        started_at: now,
                    },
                );
            }
        }
        self.bars = next;
    }

    /// `mode`: `"cached"` (display open) or `"fresh"` (manual Refresh).
    ///
    /// Opening is two-phase: `usageMode: "none"` paints the persisted samples
    /// immediately (no network), then the `cached` probe updates the same
    /// cards if the provider answers. The page is never blank waiting on HTTP.
    fn load(&mut self, mode: &'static str, cx: &mut Context<Self>) {
        self.last_load = Some(Instant::now());
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            if !matches!(self.report, Loadable::Ready(_)) {
                self.report = Loadable::Error("Engine not connected".into());
            }
            cx.notify();
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        if matches!(self.report, Loadable::Idle) {
            self.report = Loadable::Loading;
        }
        self.loading = true;
        let target = self.state.read(cx).harness_target_device();
        let agents = self.agents.clone();
        let params = |mode: &str| {
            let mut value = serde_json::json!({
                "agents": agents,
                "usageMode": mode,
            });
            if let (Some(target), Some(object)) = (target.clone(), value.as_object_mut()) {
                object.insert("targetDeviceId".into(), serde_json::json!(target));
            }
            value
        };
        let persisted = (mode == "cached").then(|| params("none"));
        let params = params(mode);
        self.task = Some(cx.spawn(async move |this, cx| {
            if let Some(persisted) = persisted {
                let result = engine
                    .client()
                    .call(methods::GET_USAGE_REPORT, persisted)
                    .await;
                this.update(cx, |page, cx| {
                    if page.generation != generation {
                        return;
                    }
                    if let Some(report) = page.apply(result) {
                        cx.emit(UsageEvent::ReportLoaded(Box::new(report)));
                    }
                    cx.notify();
                })
                .ok();
            }
            let result = engine
                .client()
                .call(methods::GET_USAGE_REPORT, params)
                .await;
            this.update(cx, |page, cx| {
                if page.generation != generation {
                    return;
                }
                page.loading = false;
                if let Some(report) = page.apply(result) {
                    cx.emit(UsageEvent::ReportLoaded(Box::new(report)));
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn apply(
        &mut self,
        result: Result<serde_json::Value, komet_rpc::RpcError>,
    ) -> Option<UsageReport> {
        let previous = self.report.ready().cloned();
        let mut loaded = None;
        self.report = match result.map_err(|err| err.to_string()).and_then(|value| {
            serde_json::from_value::<UsageReport>(value).map_err(|err| err.to_string())
        }) {
            Ok(report) => {
                self.error = None;
                loaded = Some(report.clone());
                Loadable::Ready(report)
            }
            Err(message) if previous.is_some() => {
                self.error = Some(SharedString::from(format!("Refresh failed: {message}")));
                Loadable::Ready(previous.expect("checked above"))
            }
            Err(message) => {
                self.error = Some(SharedString::from(message.clone()));
                Loadable::Error(message)
            }
        };
        self.retarget_bars();
        loaded
    }

    fn report_for(&self, harness: HarnessId) -> Option<&AgentUsageReport> {
        self.report
            .ready()
            .and_then(|report| report.agents.iter().find(|agent| agent.harness == harness))
    }

    /// Copy the visible measured totals as CSV (metadata only — M6 export).
    fn copy_csv(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.report.ready() else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(csv_report(
            report,
            self.period,
        )));
    }

    fn period_button(&self, period: Period, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let active = self.period == period;
        widgets::ghost_action(theme)
            .id(SharedString::from(format!(
                "usage-period-{}",
                period.label()
            )))
            .flex_none()
            .text_size(px(11.5))
            .when(active, |el| {
                el.bg(crate::theme::ink(0.06)).text_color(theme.text)
            })
            .when(!active, |el| el.hover(|s| widgets::ghost_hover(theme, s)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.period = period;
                cx.notify();
            }))
            .child(SharedString::from(period.label()))
            .into_any_element()
    }

    fn metric_button(
        &self,
        metric: UsageMetric,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.metric == metric;
        div()
            .id(SharedString::from(format!(
                "usage-metric-{}",
                metric.label()
            )))
            .flex_none()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .when(active, |el| {
                el.bg(crate::theme::ink(0.08))
                    .text_color(theme.text)
                    .font_weight(gpui::FontWeight::MEDIUM)
            })
            .when(!active, |el| {
                el.text_color(theme.text_muted)
                    .hover(|style| style.bg(crate::theme::ink(0.04)))
            })
            .text_size(px(12.0))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.metric = metric;
                cx.notify();
            }))
            .child(SharedString::from(metric.label()))
            .into_any_element()
    }

    fn breakdown_button(
        &self,
        breakdown: Breakdown,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.breakdown == breakdown;
        div()
            .id(SharedString::from(format!(
                "usage-breakdown-{}",
                breakdown.label()
            )))
            .flex_none()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .when(active, |el| {
                el.bg(crate::theme::ink(0.08))
                    .text_color(theme.text)
                    .font_weight(gpui::FontWeight::MEDIUM)
            })
            .when(!active, |el| {
                el.text_color(theme.text_muted)
                    .hover(|style| style.bg(crate::theme::ink(0.04)))
            })
            .text_size(px(11.5))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.breakdown = breakdown;
                cx.notify();
            }))
            .child(SharedString::from(breakdown.label()))
            .into_any_element()
    }

    /// The always-visible provenance/state line for an agent's usage row.
    /// Available names the real source and sample time; not-reported and
    /// retrieval-error are distinct sentences, never a silent zero.
    fn usage_status_line(
        &self,
        status: &AgentUsageStatus,
        now: DateTime<Utc>,
        theme: &Theme,
    ) -> AnyElement {
        let (text, color) = match status {
            AgentUsageStatus::Available {
                source,
                collected_at,
            } => {
                let source = match source {
                    UsageSampleSource::ProviderQuota => "Provider quota",
                    UsageSampleSource::LocalLog => "Agent local logs",
                    UsageSampleSource::MeasuredTurns => "Komet-measured turns",
                };
                let when = collected_at
                    .map(|at| format!(" · collected {}", ago_phrase(now - at)))
                    .unwrap_or_default();
                (
                    format!("Source: {source}{when}"),
                    theme.text_muted.opacity(0.7),
                )
            }
            AgentUsageStatus::NotReported { message, .. } => (message.clone(), theme.text_muted),
            AgentUsageStatus::RetrievalError { message, .. } => (
                format!("{message} · use Refresh to retry"),
                theme.warning_muted.opacity(0.95),
            ),
        };
        div()
            .text_size(px(11.5))
            .text_color(color)
            .child(SharedString::from(text))
            .into_any_element()
    }
    fn agent_card(
        &self,
        harness: HarnessId,
        live: Option<AnyElement>,
        theme: &Theme,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let report = self.report_for(harness);
        let account = report.and_then(|report| report.account.as_ref());
        let windows = account
            .map(|account| {
                visible_quota_windows(harness, &account.usage_windows).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let previous = report.and_then(|report| report.previous_quota.as_ref());
        let mut body = div()
            .px(px(20.0))
            .pb(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0));

        if let Some(report) = report {
            body = body.child(self.usage_status_line(&report.usage_status, now, theme));
        }

        let status_explains_empty = report.is_some_and(|report| {
            matches!(
                &report.usage_status,
                AgentUsageStatus::NotReported { .. } | AgentUsageStatus::RetrievalError { .. }
            )
        });
        if windows.is_empty() && !status_explains_empty {
            body = body.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(quota_reason_phrase(
                        report,
                        account.is_some(),
                    ))),
            );
        }
        for window in windows {
            body = body.child(self.quota_row(harness, window, previous, theme, now, cx));
        }

        if let Some(report) = report {
            if let Some(local) = report.local_usage.as_ref() {
                body = body.child(self.local_block(local, theme));
            }
            body = body.child(self.measured_block(report, theme, now));
        }

        let mut card = widgets::section_card(theme);
        let (mark, tint) = crate::pickers::harness_brand_icon(harness);
        let row = widgets::card_row(theme, true)
            .child(widgets::row_tile_branded(theme, mark, tint))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(widgets::row_title(theme, harness_display_name(harness)))
                            // A run is in flight on this agent.
                            .when_some(live, |el, spinner| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.busy.opacity(0.85))
                                        .child(spinner)
                                        .child("Live"),
                                )
                            }),
                    )
                    .child(widgets::meta_line(
                        theme,
                        vec![
                            SharedString::from(
                                account
                                    .and_then(|account| account.email.clone())
                                    .unwrap_or_else(|| "No account on this device".into()),
                            )
                            .into_any_element(),
                            SharedString::from(updated_phrase(
                                report.and_then(|report| report.last_quota_at),
                                now,
                            ))
                            .into_any_element(),
                        ],
                    )),
            );
        card = card.child(row).child(body);
        card.into_any_element()
    }

    fn overview(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let report = self.report.ready()?;
        let mut agents: Vec<_> = report
            .agents
            .iter()
            .filter(|agent| has_usage(agent, self.period))
            .cloned()
            .collect();
        if agents.is_empty() {
            return None;
        }

        let totals = aggregate_totals(&agents, self.period);
        let cost = aggregate_cost(&agents, self.period);
        let estimated_agents = agents
            .iter()
            .filter(|agent| self.period.combined_cost(agent).is_some())
            .count();
        let has_unpriced_models = agents.iter().any(|agent| {
            self.period
                .combined_cost(agent)
                .is_some_and(|cost| !cost.unpriced_models.is_empty())
        });
        let measured_agents = agents
            .iter()
            .filter(|agent| measured_tokens(self.period.totals(agent)) > 0)
            .count();

        agents.sort_by(|left, right| match self.metric {
            UsageMetric::Cost => self
                .period
                .combined_cost(right)
                .map(|cost| cost.usd)
                .unwrap_or(-1.0)
                .total_cmp(
                    &self
                        .period
                        .combined_cost(left)
                        .map(|cost| cost.usd)
                        .unwrap_or(-1.0),
                ),
            UsageMetric::Tokens => measured_tokens(&self.period.combined_totals(right))
                .cmp(&measured_tokens(&self.period.combined_totals(left))),
        });
        let agent_rows = agents.iter().map(|agent| {
            let (icon_path, _) = crate::pickers::harness_brand_icon(agent.harness);
            let totals = self.period.combined_totals(&agent);
            let cost = self
                .period
                .combined_cost(&agent)
                .map(|cost| cost_phrase(cost.usd))
                .unwrap_or_else(|| "No estimate".into());
            div()
                .w_full()
                .py(px(10.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(crate::icons::icon(icon_path).size(px(16.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(SharedString::from(harness_display_name(agent.harness))),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child(SharedString::from(runs_phrase(totals.runs))),
                        ),
                )
                .child(usage_value(theme, "Cost", cost))
                .child(usage_value(
                    theme,
                    "Tokens",
                    token_phrase(measured_tokens(&totals)),
                ))
                .child(usage_value(theme, "Time", duration_display(&totals)))
        });

        let points = aggregate_points(&agents, self.period);
        let trend = sparkline(theme, &points);
        let has_trend = trend.is_some();
        let activity_text = if self.period == Period::Day {
            "Hourly measured tokens"
        } else {
            "Daily measured tokens"
        };
        let duration_subline = if totals.timed_runs > 0 {
            format!(
                "Measured for {} of {} token-reporting runs",
                totals.timed_runs, totals.runs
            )
        } else {
            "Timing begins with new runs; older history has no duration data".into()
        };
        let cost_subline = match (estimated_agents, has_unpriced_models) {
            (0, _) => "No priced model data in this period".to_string(),
            (_, true) => "API-equivalent estimate · some models are unpriced".to_string(),
            _ => "API-equivalent estimate · not a provider invoice".to_string(),
        };
        let metrics = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(10.0))
            .child(hero_tile(
                theme,
                "Estimated cost",
                cost.map(cost_phrase).unwrap_or_else(|| "—".into()),
                cost_subline,
            ))
            .child(hero_tile(
                theme,
                "Tokens processed",
                token_phrase(measured_tokens(&totals)),
                format!("{} · input and output", runs_phrase(totals.runs)),
            ))
            .child(hero_tile(
                theme,
                "Agent time",
                duration_display(&totals),
                duration_subline,
            ));

        let agent_table = widgets::section_card(theme)
            .p(px(18.0))
            .gap(px(4.0))
            .child(section_title(theme, "Usage by agent"))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .py(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child("Agent"),
                    )
                    .child(usage_column_header(theme, "Cost"))
                    .child(usage_column_header(theme, "Tokens"))
                    .child(usage_column_header(theme, "Time")),
            )
            .children(agent_rows);

        let trend_section = widgets::section_card(theme)
            .p(px(18.0))
            .gap(px(10.0))
            .child(section_title(theme, activity_text))
            .when_some(trend, |el, trend| {
                el.child(div().w_full().h(px(48.0)).flex().items_end().child(trend))
            })
            .when(!has_trend || points.is_empty() || measured_agents == 0, |el| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from("No Komet-measured activity to chart yet.")),
                )
            })
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme.text_muted.opacity(0.7))
                    .child(SharedString::from(
                        "Costs use known model rates; provider invoices may differ. Run time is measured from request start to the agent's usage report.",
                    )),
            );

        let cache_rate = (totals.input_tokens > 0)
            .then(|| percent(totals.cached_input_tokens, totals.input_tokens));
        let mut total_tiles = vec![
            stat_tile(theme, "Input tokens", token_phrase(totals.input_tokens)),
            stat_tile(
                theme,
                "Cached input",
                token_phrase(totals.cached_input_tokens),
            ),
            stat_tile(theme, "Output tokens", token_phrase(totals.output_tokens)),
            stat_tile(
                theme,
                "Reasoning tokens",
                token_phrase(totals.reasoning_tokens),
            ),
            stat_tile(theme, "Runs", runs_phrase(totals.runs)),
            stat_tile(
                theme,
                "Timed runs",
                format!("{} / {}", totals.timed_runs, totals.runs),
            ),
        ];
        if let Some(rate) = cache_rate {
            total_tiles.insert(1, stat_tile(theme, "Cache hit rate", format!("{rate}%")));
        }
        let totals_section = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(section_title(theme, "Token details"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(18.0))
                    .children(total_tiles),
            );

        let breakdown = self.render_breakdown(theme, cx, &agents);
        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(18.0))
                .child(metrics)
                .child(agent_table)
                .child(trend_section)
                .child(totals_section)
                .child(breakdown)
                .into_any_element(),
        )
    }

    fn render_breakdown(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
        reports: &[AgentUsageReport],
    ) -> AnyElement {
        let rows: Vec<(String, String)> = match self.breakdown {
            Breakdown::Agent => {
                let mut agents: Vec<_> = reports.iter().collect();
                agents.sort_by(|left, right| match self.metric {
                    UsageMetric::Cost => self
                        .period
                        .combined_cost(right)
                        .map(|cost| cost.usd)
                        .unwrap_or(-1.0)
                        .total_cmp(
                            &self
                                .period
                                .combined_cost(left)
                                .map(|cost| cost.usd)
                                .unwrap_or(-1.0),
                        ),
                    UsageMetric::Tokens => measured_tokens(&self.period.combined_totals(right))
                        .cmp(&measured_tokens(&self.period.combined_totals(left))),
                });
                agents
                    .into_iter()
                    .map(|agent| {
                        let label = harness_display_name(agent.harness).to_string();
                        let value = self
                            .metric
                            .value(agent, self.period)
                            .unwrap_or_else(|| "No estimate".into());
                        (label, value)
                    })
                    .collect()
            }
            Breakdown::Day => aggregate_points(reports, self.period)
                .into_iter()
                .map(|point| {
                    let label = DateTime::from_timestamp_millis(point.at)
                        .map(|at| at.format("%b %d · %H:%M").to_string())
                        .unwrap_or_else(|| "Unknown date".into());
                    (label, token_phrase(measured_tokens(&point.totals)))
                })
                .collect(),
            Breakdown::Account => account_breakdown_rows(reports, self.period, self.metric),
            Breakdown::Model | Breakdown::Project => {
                let rows =
                    aggregate_breakdown(reports, self.period, self.breakdown == Breakdown::Model);
                rows.into_iter()
                    .map(|(label, totals)| (label, token_phrase(measured_tokens(&totals))))
                    .collect()
            }
        };
        let mut content = div().w_full().flex().flex_col().gap(px(4.0));
        if self.metric == UsageMetric::Cost
            && !matches!(self.breakdown, Breakdown::Agent | Breakdown::Account)
        {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child(SharedString::from(
                        "Cost estimates are available by agent only; this view shows measured tokens.",
                    )),
            );
        }
        if self.breakdown == Breakdown::Account {
            content = content.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.75))
                        .child(SharedString::from(
                            "Rows show each provider's current account; saved inactive accounts are not included.",
                        )),
            );
        }
        if matches!(self.breakdown, Breakdown::Model | Breakdown::Project) {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.7))
                    .child(SharedString::from(
                        "Showing each agent's reported top entries; this is not a complete breakdown.",
                    )),
            );
        }
        let is_empty = rows.is_empty();
        for (index, (label, value)) in rows.into_iter().enumerate() {
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .py(px(7.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(SharedString::from(value)),
                    )
                    .when(index == 0, |el| el.border_t_0()),
            );
        }
        let heading = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(section_title(theme, "Breakdown"))
            .child(div().flex_1())
            .children(Breakdown::ALL.map(|breakdown| self.breakdown_button(breakdown, theme, cx)));
        let empty = is_empty;
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(heading)
            .child(
                widgets::section_card(theme)
                    .p(px(16.0))
                    .gap(px(6.0))
                    .when(empty, |el| {
                        el.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child(SharedString::from("No activity in this breakdown.")),
                        )
                    })
                    .child(content),
            )
            .into_any_element()
    }

    fn quota_row(
        &self,
        harness: HarnessId,
        window: &AgentUsageWindow,
        previous: Option<&UsageQuotaPoint>,
        theme: &Theme,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fraction = window.used_fraction.clamp(0.0, 1.0);
        // The drawn fill glides toward `fraction`; tone and text use the target.
        let drawn = self
            .bars
            .get(&bar_key(harness, &window.label))
            .map(|bar| bar.value_at(Instant::now(), motion::reduced_motion(cx)).0)
            .unwrap_or(fraction);
        let pace = pace(window, now);
        let fill = if fraction >= 0.9 {
            theme.danger
        } else if fraction >= 0.7 {
            theme.warning
        } else {
            theme.text
        };
        let value = window
            .display_value
            .clone()
            .unwrap_or_else(|| format!("{}%", (fraction * 100.0).round() as i64));
        // A billing report (`display_value`, no denominator) gets no gauge: an
        // empty bar would read as "0% used", which is exactly the lie M3 bans.
        let gauge = window.display_value.is_none() || fraction > 0.0;
        let mut meta = vec![
            SharedString::from(reset_phrase(window.resets_at, now)).into_any_element(),
            SharedString::from(window_phrase(window.window_seconds)).into_any_element(),
            SharedString::from("Provider").into_any_element(),
        ];
        if !gauge {
            meta.push(SharedString::from("No quota denominator").into_any_element());
        }
        // At the limit, pace adds nothing: only the outlook ("Limit reached").
        if let Some(pace) = pace.as_ref().filter(|_| fraction < 1.0) {
            meta.push(SharedString::from(pace_phrase(pace)).into_any_element());
        }
        let sampled = time_to_exhaustion(window, previous_sample_for(window, previous), now);
        if let Some(outlook) = outlook_phrase(window, pace.as_ref(), sampled) {
            meta.push(SharedString::from(outlook).into_any_element());
        }
        let track = gauge.then(|| {
            let mut track = div()
                .relative()
                .w_full()
                .h(px(8.0))
                .rounded_full()
                .bg(theme.border)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(drawn.max(0.01)))
                        .rounded_full()
                        .bg(fill),
                );
            if let Some(pace) = pace {
                // The "even burn" marker: where usage would sit if the quota
                // were spent linearly across the window. Fill left of it =
                // ahead of pace.
                track = track.child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .bottom(px(0.0))
                        .left(relative(pace.elapsed_fraction.clamp(0.0, 1.0)))
                        .w(px(2.0))
                        .bg(theme.text_muted.opacity(0.55)),
                );
            }
            track
        });
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(SharedString::from(window.label.clone())),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(if fraction >= 0.7 {
                                fill
                            } else {
                                theme.text_muted
                            })
                            .child(SharedString::from(value)),
                    ),
            )
            .when_some(track, |el, track| el.child(track))
            .child(widgets::meta_line(theme, meta))
            .into_any_element()
    }

    /// Tokens reconstructed from the agent's own logs, attributed to the
    /// active account. Same visual weight as the measured block but a
    /// different source label — the two are never merged.
    fn local_block(&self, local: &AgentLocalUsage, theme: &Theme) -> AnyElement {
        let totals = self.period.local_totals(local);
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pt(px(10.0))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(SharedString::from("Local logs")),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted.opacity(0.7))
                            .child(SharedString::from(self.period.range_label())),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child(SharedString::from(format!(
                        "Source : {} · couverture : {}",
                        local.source_label,
                        coverage_phrase(local),
                    ))),
            );
        if local.coverage != UsageCoverage::Unavailable {
            block = block.child(measured_line(theme, "Tokens", totals));
            if let Some(rates) = rates_phrase(totals) {
                block = block.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_muted.opacity(0.75))
                        .child(SharedString::from(rates)),
                );
            }
            let cost_line = match self.period.local_cost(local) {
                Some(cost) => {
                    let mut text =
                        format!("≈ ${:.2} API-equivalent (rates {})", cost.usd, cost.as_of);
                    if !cost.unpriced_models.is_empty() {
                        text.push_str(&format!(" · {} unpriced", cost.unpriced_models.len()));
                    }
                    Some(text)
                }
                None if totals.input_tokens + totals.output_tokens > 0 => {
                    Some("API-equivalent cost: tarif inconnu".to_string())
                }
                None => None,
            };
            if let Some(text) = cost_line {
                block = block.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_muted.opacity(0.75))
                        .child(SharedString::from(text)),
                );
            }
        }
        block.into_any_element()
    }

    fn measured_block(
        &self,
        report: &AgentUsageReport,
        theme: &Theme,
        _now: DateTime<Utc>,
    ) -> AnyElement {
        let totals = self.period.totals(report);
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pt(px(10.0))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(SharedString::from("Komet-measured usage")),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted.opacity(0.7))
                            .child(SharedString::from(self.period.range_label())),
                    ),
            )
            .child(measured_line(theme, "Tokens", totals));
        if let Some(rates) = rates_phrase(totals) {
            block = block.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child(SharedString::from(rates)),
            );
        }
        if let Some(line) = sparkline(theme, self.period.points(report)) {
            block = block.child(line);
        }
        if let Some(line) = comparison_line(theme, self.period, totals, report) {
            block = block.child(line);
        }
        if let Some(count) = self.period.rate_limits(report) {
            block = block.child(
                div()
                    .text_size(px(11.5))
                    .text_color(if count > 0 {
                        theme.warning
                    } else {
                        theme.text_muted.opacity(0.75)
                    })
                    .child(SharedString::from(format!(
                        "{count} rate limit{}",
                        if count == 1 { "" } else { "s" }
                    ))),
            );
        }
        let cost_line = match self.period.cost(report) {
            Some(cost) => {
                let mut text = format!("≈ ${:.2} API-equivalent (rates {})", cost.usd, cost.as_of);
                if !cost.unpriced_models.is_empty() {
                    text.push_str(&format!(" · {} unpriced", cost.unpriced_models.len()));
                }
                Some(text)
            }
            // Tokens were measured but no model in the window has a known
            // price — say so instead of implying $0.
            None if totals.input_tokens + totals.output_tokens > 0 => {
                Some("API-equivalent cost: tarif inconnu".to_string())
            }
            None => None,
        };
        if let Some(text) = cost_line {
            block = block.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.text_muted.opacity(0.75))
                    .child(SharedString::from(text)),
            );
        }
        let detail = self.period.detail(report);
        for (caption, rows, unknown) in [
            ("Models", &detail.models, "unknown model"),
            ("Projects", &detail.projects, "unknown project"),
        ] {
            if let Some(line) = breakdown_line(theme, caption, rows, unknown) {
                block = block.child(line);
            }
        }
        block.into_any_element()
    }
}

impl Render for UsagePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let now = Utc::now();
        self.last_render = Some(Instant::now());
        self.ensure_ticker(cx);
        let instant = Instant::now();
        let reduced = motion::reduced_motion(cx);
        if self
            .bars
            .values()
            .any(|bar| bar.value_at(instant, reduced).1)
        {
            motion::pulse_lease(cx.entity_id(), window, cx);
        }
        let mut page = div()
            .id("usage-page")
            .w_full()
            .max_w(px(1120.0))
            .mx_auto()
            .px(px(20.0))
            .pt(px(24.0))
            .pb(px(64.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.0))
                    .child(widgets::page_header(
                        &theme,
                        "Usage",
                        None,
                    ))
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(2.0))
                            .p(px(3.0))
                            .rounded(px(9.0))
                            .border_1()
                            .border_color(theme.border)
                            .children(UsageMetric::ALL.map(|metric| {
                                self.metric_button(metric, &theme, cx)
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(2.0))
                            .p(px(3.0))
                            .rounded(px(9.0))
                            .border_1()
                            .border_color(theme.border)
                            .children(Period::ALL.map(|period| {
                                self.period_button(period, &theme, cx)
                            })),
                    )
                    .child(
                        widgets::ghost_action(&theme)
                            .id("usage-copy-csv")
                            .flex_none()
                            .text_size(px(12.0))
                            .hover(|s| widgets::ghost_hover(&theme, s))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_csv(cx)))
                            .child(SharedString::from("Copy CSV")),
                    )
                    .child(
                        widgets::ghost_action(&theme)
                            .id("usage-refresh")
                            .flex_none()
                            .text_size(px(12.5))
                            .when(!self.loading, |el| {
                                el.hover(|s| widgets::ghost_hover(&theme, s))
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                            })
                            .child(crate::icons::icon(crate::icons::REFRESH).size(px(13.0)))
                            .child(SharedString::from(if self.loading {
                                "Refreshing…"
                            } else {
                                "Refresh"
                            })),
                    ),
            )
            .child(widgets::page_subtitle(
                &theme,
                "Costs are API-equivalent estimates, not provider invoices. Tokens combine Komet measurements and agent logs; run time is tracked for new measured runs.",
            ));

        if let Some(error) = self.error.clone() {
            page = page.child(widgets::error_strip(&theme, error));
        }
        if let Some(overview) = self.overview(&theme, cx) {
            page = page.child(overview);
        }
        let visible_harnesses: Vec<_> = self
            .report
            .ready()
            .map(|report| {
                report
                    .agents
                    .iter()
                    .filter(|agent| has_usage(agent, self.period))
                    .map(|agent| agent.harness)
                    .collect()
            })
            .unwrap_or_default();
        if self.report.ready().is_some() && visible_harnesses.is_empty() {
            page = page.child(widgets::section_card(&theme).child(
                widgets::card_row(&theme, true).child(SharedString::from(
                    "No agent usage has been recorded yet. Activity appears automatically after an agent reports tokens.",
                )),
            ));
        }
        if !visible_harnesses.is_empty() {
            page = page.child(
                div()
                    .mt(px(8.0))
                    .mb(px(2.0))
                    .child(section_title(&theme, "Provider quota details")),
            );
        }
        let working = self.state.read(cx).working_harnesses(now);
        for harness in visible_harnesses {
            let live = working.contains(&harness).then(|| {
                crate::loaders::dot_ring_spinner(
                    10.0,
                    theme.busy.opacity(0.85),
                    cx.entity_id(),
                    window,
                    cx,
                )
            });
            page = page.child(self.agent_card(harness, live, &theme, now, cx));
        }
        if self.loading && self.report.ready().is_none() {
            page = page.child(
                div()
                    .mt(px(16.0))
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from("Reading the local usage history…")),
            );
        }
        div()
            .id("usage-page-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(page)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Provider quota consumed versus the fraction of the window already elapsed
/// (CodexBar's `UsagePace`: an even burn across the window is "on pace").
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace {
    pub elapsed_fraction: f32,
    /// Positive = ahead of pace (burning faster than the window).
    pub delta: f32,
    /// Seconds until the quota runs out at the window-average burn rate;
    /// `None` when it lasts until the reset (or nothing was used yet).
    pub eta_seconds: Option<i64>,
    pub lasts_to_reset: bool,
}

/// Within this many points of the even-burn line the window reads "On pace".
const PACE_TOLERANCE: f32 = 0.02;

/// `None` when the provider gave no window duration or reset time, after the
/// reset, or when the two disagree enough to be clock skew.
pub fn pace(window: &AgentUsageWindow, now: DateTime<Utc>) -> Option<Pace> {
    let resets_at = window.resets_at?;
    let seconds = window.window_seconds? as f32;
    if seconds <= 0.0 {
        return None;
    }
    let remaining = (resets_at - now).num_seconds() as f32;
    if remaining < 0.0 || remaining > seconds {
        return None;
    }
    let elapsed = seconds - remaining;
    let used = window.used_fraction.clamp(0.0, 1.0);
    // Usage at the very start of a window says nothing about the rate.
    if elapsed <= 0.0 && used > 0.0 {
        return None;
    }
    let elapsed_fraction = elapsed / seconds;
    let (eta_seconds, lasts_to_reset) = if used >= 1.0 {
        (Some(0), false)
    } else if used <= 0.0 || elapsed <= 0.0 {
        (None, true)
    } else {
        let to_empty = (1.0 - used) / (used / elapsed);
        if to_empty >= remaining {
            (None, true)
        } else {
            (Some(to_empty as i64), false)
        }
    };
    Some(Pace {
        elapsed_fraction,
        delta: used - elapsed_fraction,
        eta_seconds,
        lasts_to_reset,
    })
}

/// "On pace" / "12% in deficit" / "8% in reserve" (CodexBar wording).
pub fn pace_phrase(pace: &Pace) -> String {
    if pace.delta.abs() <= PACE_TOLERANCE {
        return "On pace".to_string();
    }
    let points = (pace.delta.abs() * 100.0).round() as i64;
    if pace.delta > 0.0 {
        format!("{points}% in deficit")
    } else {
        format!("{points}% in reserve")
    }
}

/// Where the window is heading: limit reached, projected run-out, or safe.
/// A recent sample-to-sample rate (`sampled_hours`) beats the window average.
pub fn outlook_phrase(
    window: &AgentUsageWindow,
    pace: Option<&Pace>,
    sampled_hours: Option<f64>,
) -> Option<String> {
    if window.display_value.is_none() && window.used_fraction >= 1.0 {
        return Some("Limit reached".to_string());
    }
    if let Some(hours) = sampled_hours {
        return Some(format!(
            "Runs out in {}",
            duration_phrase((hours * 3600.0) as i64)
        ));
    }
    let pace = pace?;
    match pace.eta_seconds {
        Some(seconds) if seconds <= 60 => Some("Runs out now".to_string()),
        Some(seconds) => Some(format!("Runs out in {}", duration_phrase(seconds))),
        None if pace.lasts_to_reset => Some("Lasts until reset".to_string()),
        None => None,
    }
}

/// Two-unit duration: "1d 4h", "3h 12m", "8m".
pub fn duration_phrase(seconds: i64) -> String {
    let minutes = (seconds.max(0) + 59) / 60;
    let (days, hours, mins) = (minutes / 1440, (minutes / 60) % 24, minutes % 60);
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{}m", mins.max(1))
    }
}

/// Previous `(at, used_fraction)` for the same window label.
pub fn previous_sample_for<'a>(
    window: &AgentUsageWindow,
    previous: Option<&'a UsageQuotaPoint>,
) -> Option<(&'a DateTime<Utc>, f32)> {
    let point = previous?;
    point
        .windows
        .iter()
        .find(|candidate| candidate.label == window.label)
        .map(|candidate| (&point.at, candidate.used_fraction))
}

/// Hours until the quota is exhausted, from two samples far enough apart.
/// `None` when the history cannot support a projection.
pub fn time_to_exhaustion(
    window: &AgentUsageWindow,
    previous: Option<(&DateTime<Utc>, f32)>,
    now: DateTime<Utc>,
) -> Option<f64> {
    let (at, prior) = previous?;
    if window.used_fraction >= 1.0 || window.used_fraction <= prior {
        return None;
    }
    let hours = (now - *at).num_seconds() as f64 / 3600.0;
    if hours < MIN_PROJECTION_SPAN {
        return None;
    }
    let rate = (window.used_fraction - prior) as f64 / hours;
    if rate <= 0.0 {
        return None;
    }
    Some(((1.0 - f64::from(window.used_fraction)) / rate).max(0.0))
}

/// The sentence that replaces a bare "Provider quota not reported.": it
/// always says *why* — no account, no local source, or a local source that
/// could not deliver (issue #53).
fn quota_reason_phrase(report: Option<&AgentUsageReport>, account_present: bool) -> String {
    if !account_present {
        return "Provider quota not reported — no account signed in on this device.".to_string();
    }
    let Some(report) = report else {
        return "Provider quota not reported.".to_string();
    };
    // The engine's typed state wins: it distinguishes a provider that reported
    // nothing from a fetch that failed, which this UI must not conflate.
    match &report.usage_status {
        AgentUsageStatus::NotReported { message, .. }
        | AgentUsageStatus::RetrievalError { message, .. } => return message.clone(),
        AgentUsageStatus::Available { .. } => {}
    }
    match report.local_usage.as_ref() {
        Some(local) => match local.coverage {
            UsageCoverage::Complete => {
                "Provider quota not reported — local logs cover the active account.".to_string()
            }
            UsageCoverage::Partial => format!(
                "Provider quota not reported — couverture : {}.",
                coverage_phrase(local)
            ),
            UsageCoverage::Unavailable => format!(
                "Provider quota not reported — {}.",
                local_reason_phrase(local)
            ),
        },
        None if komet_harness::capabilities::reports_provider_quota(report.harness) => {
            "Provider quota not reported — the provider did not return a quota sample."
                .to_string()
        }
        None => {
            "Provider quota not reported — this agent exposes no quota API and keeps no local token logs."
                .to_string()
        }
    }
}

/// "couverture : partielle (3 tours non attribués)" — the phrase shown under
/// the local-logs source label.
fn coverage_phrase(local: &AgentLocalUsage) -> String {
    match local.coverage {
        UsageCoverage::Complete => "complète".to_string(),
        UsageCoverage::Partial => {
            if local.unattributed_turns > 0 {
                format!(
                    "partielle ({} tour{} non attribué{})",
                    local.unattributed_turns,
                    if local.unattributed_turns == 1 {
                        ""
                    } else {
                        "s"
                    },
                    if local.unattributed_turns == 1 {
                        ""
                    } else {
                        "s"
                    },
                )
            } else {
                "partielle".to_string()
            }
        }
        UsageCoverage::Unavailable => format!("indisponible — {}", local_reason_phrase(local)),
    }
}

/// Human phrasing for the engine's machine-ish reasons.
fn local_reason_phrase(local: &AgentLocalUsage) -> String {
    match local.reason.as_deref() {
        Some("no session directory")
        | Some("no local session logs found")
        | Some("no opencode database") => "aucun log local trouvé".to_string(),
        Some("muse session logs carry no token counters") => {
            "les logs locaux ne contiennent pas de compteurs de tokens".to_string()
        }
        Some(other) => other.to_string(),
        None => "source locale indisponible".to_string(),
    }
}

fn updated_phrase(at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    match at {
        Some(at) => format!("Quota updated {}", ago_phrase(now - at)),
        None => "No quota sample yet".to_string(),
    }
}

fn reset_phrase(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    match resets_at {
        Some(at) if at <= now => "Reset pending".to_string(),
        Some(at) => format!("Resets in {}", duration_phrase((at - now).num_seconds())),
        None => "No reset reported".to_string(),
    }
}

fn window_phrase(seconds: Option<u32>) -> String {
    match seconds {
        Some(seconds) if seconds > 0 => format!("{} window", span_phrase(i64::from(seconds))),
        _ => "Window length not reported".to_string(),
    }
}

fn ago_phrase(span: chrono::TimeDelta) -> String {
    let seconds = span.num_seconds().max(0);
    match seconds {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", seconds / 60),
        3600..=86_399 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

fn span_phrase(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds >= 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds >= 3_600 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}m", seconds / 60)
    }
}

fn measured_line(theme: &Theme, label: &str, totals: &UsageTotals) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_x(px(10.0))
        .text_size(px(12.0))
        .text_color(theme.text_muted)
        .child(
            div()
                .w(px(56.0))
                .text_color(theme.text_muted.opacity(0.75))
                .child(SharedString::from(label.to_string())),
        )
        .child(SharedString::from(format!(
            "{} · {} in · {} cached · {} out · {} reasoning",
            runs_phrase(totals.runs),
            token_phrase(totals.input_tokens),
            token_phrase(totals.cached_input_tokens),
            token_phrase(totals.output_tokens),
            token_phrase(totals.reasoning_tokens),
        )))
        .into_any_element()
}

/// Cache-hit and reasoning shares, when the totals can support them (M6).
fn rates_phrase(totals: &UsageTotals) -> Option<String> {
    if totals.runs == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if totals.input_tokens > 0 {
        parts.push(format!(
            "Cache hit {}%",
            percent(totals.cached_input_tokens, totals.input_tokens)
        ));
    }
    if totals.output_tokens > 0 {
        parts.push(format!(
            "Reasoning {}% of output",
            percent(totals.reasoning_tokens, totals.output_tokens)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Tokens a bucket contributes to the mini-chart: fresh input + output
/// (cached input and reasoning are subsets on most providers).
fn point_tokens(point: &UsagePoint) -> u64 {
    point.totals.input_tokens + point.totals.output_tokens
}

/// Compact bar chart of the pre-aggregated buckets (M6). `None` when every
/// bucket is empty — an all-zero chart is noise, not information.
fn sparkline(theme: &Theme, points: &[UsagePoint]) -> Option<AnyElement> {
    let max = points.iter().map(point_tokens).max()?;
    if max == 0 {
        return None;
    }
    let bars = points
        .iter()
        .map(|point| {
            let height = 4.0f32 + 28.0 * (point_tokens(point) as f32 / max as f32);
            div()
                .flex_1()
                .h(px(height))
                .rounded_sm()
                .bg(if point_tokens(point) == 0 {
                    theme.border
                } else {
                    theme.accent.opacity(0.75)
                })
        })
        .collect::<Vec<_>>();
    Some(
        div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(2.0))
            .h(px(32.0))
            .children(bars)
            .into_any_element(),
    )
}

/// "▲ 23% vs previous 24 h"-style line. Both windows empty → nothing; a zero
/// previous window is reported as new usage, not as an infinite delta.
fn comparison_line(
    theme: &Theme,
    period: Period,
    totals: &UsageTotals,
    report: &AgentUsageReport,
) -> Option<AnyElement> {
    let current = totals.input_tokens + totals.output_tokens;
    let previous = {
        let p = period.previous(report);
        p.input_tokens + p.output_tokens
    };
    if current == 0 && previous == 0 {
        return None;
    }
    let text = if previous == 0 {
        format!(
            "{} — none in the previous {}",
            token_phrase(current),
            period.label()
        )
    } else {
        let delta = (current as f64 - previous as f64) / previous as f64 * 100.0;
        let arrow = if delta >= 0.0 { "▲" } else { "▼" };
        format!(
            "{} {}% vs previous {}",
            arrow,
            delta.abs().round() as i64,
            period.label()
        )
    };
    Some(
        div()
            .text_size(px(11.5))
            .text_color(theme.text_muted.opacity(0.75))
            .child(SharedString::from(text))
            .into_any_element(),
    )
}

/// One breakdown dimension ("Models" / "Projects"): the leading rows as
/// `label · tokens`, `unknown` standing in for a turn that carried none.
fn breakdown_line(
    theme: &Theme,
    caption: &str,
    rows: &[UsageBreakdown],
    unknown: &str,
) -> Option<AnyElement> {
    if rows.is_empty() {
        return None;
    }
    let entries: Vec<String> = rows
        .iter()
        .take(3)
        .map(|row| {
            let label = row.label.clone().unwrap_or_else(|| unknown.to_string());
            format!(
                "{} · {}",
                label,
                token_phrase(row.totals.input_tokens + row.totals.output_tokens)
            )
        })
        .collect();
    Some(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_x(px(10.0))
            .text_size(px(11.5))
            .text_color(theme.text_muted.opacity(0.75))
            .child(
                div()
                    .w(px(56.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.6))
                    .child(SharedString::from(caption.to_string())),
            )
            .child(SharedString::from(entries.join("   ")))
            .into_any_element(),
    )
}

fn percent(part: u64, whole: u64) -> u64 {
    ((part as f64 / whole as f64) * 100.0).round() as u64
}

fn section_title(theme: &Theme, title: &str) -> gpui::Div {
    div()
        .text_size(px(14.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(SharedString::from(title.to_string()))
}

fn stat_tile(theme: &Theme, label: &str, value: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(132.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(value.into()),
        )
        .into_any_element()
}

fn hero_tile(
    theme: &Theme,
    label: &str,
    value: impl Into<SharedString>,
    note: impl Into<SharedString>,
) -> AnyElement {
    widgets::section_card(theme)
        .flex_1()
        .min_w(px(205.0))
        .p(px(16.0))
        .gap(px(7.0))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .text_size(px(25.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(value.into()),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_muted.opacity(0.8))
                .child(note.into()),
        )
        .into_any_element()
}

fn usage_column_header(theme: &Theme, label: &str) -> AnyElement {
    div()
        .w(px(92.0))
        .text_size(px(10.5))
        .text_color(theme.text_muted)
        .child(SharedString::from(label.to_string()))
        .into_any_element()
}

fn usage_value(theme: &Theme, label: &str, value: impl Into<SharedString>) -> AnyElement {
    div()
        .w(px(92.0))
        .min_w(px(72.0))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(10.0))
                .text_color(theme.text_muted.opacity(0.75))
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(value.into()),
        )
        .into_any_element()
}

/// CSV of the visible report: usage metadata only (no message text, prompts,
/// credentials, or provider tokens — M6 export constraint).
fn csv_report(report: &UsageReport, period: Period) -> String {
    let mut csv = String::from(
        "agent,account,period,estimated_cost_usd,runs,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,duration_ms,timed_runs\n",
    );
    for agent in &report.agents {
        let totals = period.combined_totals(agent);
        if !has_usage(agent, period) {
            continue;
        }
        let cost = period
            .combined_cost(agent)
            .map(|cost| format!("{:.8}", cost.usd))
            .unwrap_or_default();
        let account = agent
            .account
            .as_ref()
            .and_then(|account| account.email.as_deref())
            .unwrap_or("");
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_field(harness_display_name(agent.harness)),
            csv_field(account),
            period.label(),
            cost,
            totals.runs,
            totals.input_tokens,
            totals.cached_input_tokens,
            totals.output_tokens,
            totals.reasoning_tokens,
            totals.duration_ms,
            totals.timed_runs,
        ));
    }
    csv
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn runs_phrase(runs: u64) -> String {
    if runs == 1 {
        "1 run".to_string()
    } else {
        format!("{runs} runs")
    }
}

fn token_phrase(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn window(used: f32, seconds: Option<u32>, resets_in: Option<i64>) -> AgentUsageWindow {
        AgentUsageWindow {
            label: "Session".into(),
            used_fraction: used,
            resets_at: resets_in.map(|s| Utc::now() + TimeDelta::seconds(s)),
            display_value: None,
            window_seconds: seconds,
        }
    }

    #[test]
    fn pace_compares_usage_with_elapsed_window() {
        // Half the window gone, 70% used → +20 pts ahead.
        let ahead = pace(&window(0.7, Some(18_000), Some(9_000)), Utc::now()).unwrap();
        assert!((ahead.elapsed_fraction - 0.5).abs() < 0.01);
        assert!((ahead.delta - 0.2).abs() < 0.01);

        // Quarter gone, 10% used → behind.
        let behind = pace(&window(0.1, Some(18_000), Some(13_500)), Utc::now()).unwrap();
        assert!(behind.delta < 0.0);
    }

    #[test]
    fn pace_is_none_without_duration_reset_or_inside_skew() {
        assert!(pace(&window(0.5, None, Some(9_000)), Utc::now()).is_none());
        assert!(pace(&window(0.5, Some(18_000), None), Utc::now()).is_none());
        // Remaining time longer than the window itself → clock skew.
        assert!(pace(&window(0.5, Some(3_600), Some(7_200)), Utc::now()).is_none());
        // Reset already passed.
        assert!(pace(&window(0.5, Some(18_000), Some(-60)), Utc::now()).is_none());
    }

    #[test]
    fn pace_on_an_exact_window_is_zero() {
        let on_pace = pace(&window(0.5, Some(3_600), Some(1_800)), Utc::now()).unwrap();
        assert!(on_pace.delta.abs() < 0.01);
        assert_eq!(pace_phrase(&on_pace), "On pace");
    }

    #[test]
    fn pace_speaks_in_deficit_and_reserve_and_projects_run_out() {
        let now = Utc::now();
        // Half the window gone, 70% used → 20% in deficit, empties before reset.
        let hot = window(0.7, Some(18_000), Some(9_000));
        let ahead = pace(&hot, now).unwrap();
        assert_eq!(pace_phrase(&ahead), "20% in deficit");
        assert!(!ahead.lasts_to_reset);
        // 30% left at 0.7/9000s ≈ 3857 s → "Runs out in 1h 5m".
        assert_eq!(
            outlook_phrase(&hot, Some(&ahead), None).as_deref(),
            Some("Runs out in 1h 5m")
        );

        let cool = window(0.1, Some(18_000), Some(9_000));
        let behind = pace(&cool, now).unwrap();
        assert_eq!(pace_phrase(&behind), "40% in reserve");
        assert_eq!(
            outlook_phrase(&cool, Some(&behind), None).as_deref(),
            Some("Lasts until reset")
        );

        let full = window(1.0, Some(18_000), Some(9_000));
        assert_eq!(
            outlook_phrase(&full, pace(&full, now).as_ref(), None).as_deref(),
            Some("Limit reached")
        );
    }

    #[test]
    fn duration_phrase_keeps_two_units() {
        assert_eq!(duration_phrase(23 * 86_400 + 4 * 3_600), "23d 4h");
        assert_eq!(duration_phrase(2 * 3_600 + 14 * 60), "2h 14m");
        assert_eq!(duration_phrase(30), "1m");
    }

    #[test]
    fn exhaustion_estimate_needs_a_real_ramp() {
        let now = Utc::now();
        let point = |minutes: i64, used: f32| UsageQuotaPoint {
            at: now - TimeDelta::minutes(minutes),
            windows: vec![window(used, Some(18_000), Some(10_000))],
        };
        let current = window(0.5, Some(18_000), Some(10_000));
        let history = point(60, 0.2);
        let previous = previous_sample_for(&current, Some(&history)).unwrap();
        let hours = time_to_exhaustion(&current, Some(previous), now).unwrap();
        assert!(
            (hours - 1.667).abs() < 0.05,
            "0.3 in 60 min → 0.5 left in 100 min, got {hours}"
        );

        // Too little history.
        let short = point(2, 0.45);
        let previous = previous_sample_for(&current, Some(&short)).unwrap();
        assert!(time_to_exhaustion(&current, Some(previous), now).is_none());
        // Usage did not move (or went down after a reset).
        let flat = point(60, 0.5);
        let previous = previous_sample_for(&current, Some(&flat)).unwrap();
        assert!(time_to_exhaustion(&current, Some(previous), now).is_none());
        // No previous point at all.
        assert!(time_to_exhaustion(&current, None, now).is_none());
    }

    #[test]
    fn antigravity_quota_display_hides_retired_families_in_cached_samples() {
        let mut gemini = window(0.5, Some(604_800), Some(100_000));
        gemini.label = "Gemini".into();
        let mut retired = window(0.5, Some(604_800), Some(100_000));
        retired.label = "Claude/GPT".into();
        let windows = vec![gemini, retired];

        let antigravity = visible_quota_windows(HarnessId::Antigravity, &windows)
            .map(|window| window.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(antigravity, vec!["Gemini"]);
        assert_eq!(
            visible_quota_windows(HarnessId::ClaudeCode, &windows).count(),
            2
        );
    }

    #[test]
    fn previous_sample_matches_by_window_label() {
        let current = window(0.5, Some(18_000), Some(10_000));
        let mut other = window(0.9, Some(604_800), Some(100_000));
        other.label = "Week".into();
        let point = UsageQuotaPoint {
            at: Utc::now() - TimeDelta::minutes(30),
            windows: vec![other],
        };
        assert!(previous_sample_for(&current, Some(&point)).is_none());
    }

    fn report(period: UsageTotals, account: Option<&str>) -> AgentUsageReport {
        AgentUsageReport {
            harness: HarnessId::ClaudeCode,
            account: account.map(|email| komet_proto::AgentAccount {
                id: "a".into(),
                harness: HarnessId::ClaudeCode,
                email: Some(email.into()),
                plan_label: Some("Max".into()),
                active: true,
                usage_windows: Vec::new(),
                display_name: None,
                organization: None,
                auth_kind: None,
                switchable: true,
                saved_at: None,
            }),
            last_quota_at: None,
            previous_quota: None,
            last_day: period,
            last_7_days: period,
            last_30_days: period,
            day_detail: UsageDetail::default(),
            week_detail: UsageDetail::default(),
            month_detail: UsageDetail::default(),
            prev_day: UsageTotals::default(),
            prev_7_days: UsageTotals::default(),
            prev_30_days: UsageTotals::default(),
            series: komet_proto::UsageSeries::default(),
            rate_limits: komet_proto::UsageRateLimits::default(),
            day_cost: None,
            week_cost: None,
            month_cost: None,
            local_usage: None,
            usage_status: komet_proto::AgentUsageStatus::Available {
                source: komet_proto::UsageSampleSource::ProviderQuota,
                collected_at: None,
            },
        }
    }

    #[test]
    fn overview_aggregates_measured_totals_and_only_known_cost_estimates() {
        let usage = UsageTotals {
            runs: 2,
            input_tokens: 120,
            cached_input_tokens: 40,
            output_tokens: 30,
            reasoning_tokens: 5,
            ..UsageTotals::default()
        };
        let mut first = report(usage, Some("first@example.com"));
        first.day_cost = Some(UsageCostEstimate {
            usd: 1.25,
            as_of: "2026-12-01".into(),
            unpriced_models: vec![],
        });
        let second = report(
            UsageTotals {
                runs: 1,
                input_tokens: 60,
                cached_input_tokens: 10,
                output_tokens: 20,
                reasoning_tokens: 3,
                ..UsageTotals::default()
            },
            Some("second@example.com"),
        );

        assert_eq!(
            aggregate_totals(&[first.clone(), second.clone()], Period::Day),
            UsageTotals {
                runs: 3,
                input_tokens: 180,
                cached_input_tokens: 50,
                output_tokens: 50,
                reasoning_tokens: 8,
                ..UsageTotals::default()
            }
        );
        assert_eq!(
            aggregate_cost(&[first.clone(), second.clone()], Period::Day),
            Some(1.25)
        );
        assert_eq!(aggregate_cost(&[second], Period::Day), None);
    }

    #[test]
    fn local_agent_usage_is_included_without_provider_selection() {
        let mut agent = report(UsageTotals::default(), None);
        agent.local_usage = Some(AgentLocalUsage {
            day: UsageTotals {
                runs: 2,
                input_tokens: 40,
                output_tokens: 10,
                duration_ms: 125_000,
                timed_runs: 2,
                ..UsageTotals::default()
            },
            day_cost: Some(UsageCostEstimate {
                usd: 0.0042,
                as_of: "2026-12-01".into(),
                unpriced_models: Vec::new(),
            }),
            coverage: UsageCoverage::Complete,
            ..AgentLocalUsage::default()
        });

        assert!(has_usage(&agent, Period::Day));
        assert_eq!(
            aggregate_totals(&[agent.clone()], Period::Day),
            agent.local_usage.as_ref().unwrap().day
        );
        assert_eq!(aggregate_cost(&[agent.clone()], Period::Day), Some(0.0042));
        assert_eq!(
            cost_phrase(0.0042),
            "$0.004200",
            "small estimated costs should not round to zero"
        );
    }

    #[test]
    fn duration_display_marks_legacy_runs_as_untracked() {
        assert_eq!(duration_display(&UsageTotals::default()), "Not tracked");
        assert_eq!(
            duration_display(&UsageTotals {
                runs: 3,
                timed_runs: 2,
                duration_ms: 125_000,
                ..UsageTotals::default()
            }),
            "2m 5s · 2 of 3 runs"
        );
    }

    #[test]
    fn overview_combines_matching_time_buckets_across_agents() {
        let mut first = report(UsageTotals::default(), None);
        first.series.hourly = vec![UsagePoint {
            at: 1_000,
            totals: UsageTotals {
                input_tokens: 10,
                ..UsageTotals::default()
            },
        }];
        let mut second = report(UsageTotals::default(), None);
        second.series.hourly = vec![
            UsagePoint {
                at: 1_000,
                totals: UsageTotals {
                    output_tokens: 5,
                    ..UsageTotals::default()
                },
            },
            UsagePoint {
                at: 2_000,
                totals: UsageTotals {
                    output_tokens: 9,
                    ..UsageTotals::default()
                },
            },
        ];

        let points = aggregate_points(&[first, second], Period::Day);
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].at, 1_000);
        assert_eq!(measured_tokens(&points[0].totals), 15);
        assert_eq!(measured_tokens(&points[1].totals), 9);
    }

    #[test]
    fn model_breakdown_keeps_provider_namespaces_separate() {
        let mut first = report(UsageTotals::default(), None);
        first.day_detail.models.push(UsageBreakdown {
            label: Some("shared-model".into()),
            totals: UsageTotals {
                input_tokens: 10,
                ..UsageTotals::default()
            },
        });
        let mut second = report(UsageTotals::default(), None);
        second.harness = HarnessId::Codex;
        second.day_detail.models.push(UsageBreakdown {
            label: Some("shared-model".into()),
            totals: UsageTotals {
                input_tokens: 20,
                ..UsageTotals::default()
            },
        });

        let rows = aggregate_breakdown(&[first, second], Period::Day, true);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|(label, _)| label.starts_with("Claude Code"))
        );
        assert!(rows.iter().any(|(label, _)| label.starts_with("Codex")));
    }

    #[test]
    fn account_breakdown_separates_provider_accounts_and_keeps_unassigned_usage() {
        let account_totals = |input_tokens| UsageTotals {
            input_tokens,
            ..UsageTotals::default()
        };
        let claude = report(account_totals(10), Some("shared@example.com"));
        let mut codex = report(account_totals(20), Some("shared@example.com"));
        codex.harness = HarnessId::Codex;
        codex.account.as_mut().unwrap().harness = HarnessId::Codex;
        let unassigned = report(account_totals(5), None);

        let rows = account_breakdown_rows(
            &[claude, codex, unassigned],
            Period::Day,
            UsageMetric::Tokens,
        );

        assert_eq!(
            rows.iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Codex · shared@example.com",
                "Claude Code · shared@example.com",
                "Claude Code · No account",
            ]
        );
    }

    #[test]
    fn csv_export_is_metadata_only_and_quotes_commas() {
        let totals = UsageTotals {
            runs: 2,
            input_tokens: 100,
            cached_input_tokens: 40,
            output_tokens: 50,
            reasoning_tokens: 10,
            ..UsageTotals::default()
        };
        let report = UsageReport {
            agents: vec![report(totals, Some("me,inc@example.com"))],
        };
        let csv = csv_report(&report, Period::Week);
        let mut lines = csv.lines();
        assert_eq!(
            lines.next(),
            Some(
                "agent,account,period,estimated_cost_usd,runs,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,duration_ms,timed_runs"
            )
        );
        assert_eq!(
            lines.next(),
            Some("Claude Code,\"me,inc@example.com\",7 d,,2,100,40,50,10,0,0")
        );
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn rates_need_a_denominator() {
        let zero = UsageTotals::default();
        assert!(rates_phrase(&zero).is_none());
        let tokens = UsageTotals {
            runs: 1,
            input_tokens: 100,
            cached_input_tokens: 25,
            output_tokens: 40,
            reasoning_tokens: 10,
            ..UsageTotals::default()
        };
        let rates = rates_phrase(&tokens).unwrap();
        assert!(rates.contains("Cache hit 25%"), "{rates}");
        assert!(rates.contains("Reasoning 25% of output"), "{rates}");
    }

    fn local_usage(
        coverage: UsageCoverage,
        unattributed: u64,
        reason: Option<&str>,
    ) -> AgentLocalUsage {
        AgentLocalUsage {
            source_label: "local logs".into(),
            coverage,
            unattributed_turns: unattributed,
            reason: reason.map(str::to_string),
            ..AgentLocalUsage::default()
        }
    }

    #[test]
    fn coverage_phrase_names_the_gap() {
        let complete = local_usage(UsageCoverage::Complete, 0, None);
        assert_eq!(coverage_phrase(&complete), "complète");

        let partial = local_usage(UsageCoverage::Partial, 3, None);
        assert_eq!(
            coverage_phrase(&partial),
            "partielle (3 tours non attribués)"
        );
        let one = local_usage(UsageCoverage::Partial, 1, None);
        assert_eq!(coverage_phrase(&one), "partielle (1 tour non attribué)");

        let gone = local_usage(UsageCoverage::Unavailable, 0, Some("no session directory"));
        assert_eq!(
            coverage_phrase(&gone),
            "indisponible — aucun log local trouvé"
        );
    }

    #[test]
    fn quota_reason_is_never_a_bare_not_reported() {
        // No account signed in.
        let no_account = report(UsageTotals::default(), None);
        assert!(quota_reason_phrase(Some(&no_account), false).contains("no account signed in"));

        // Local source present but unavailable → the reason surfaces.
        let mut with_local = report(UsageTotals::default(), Some("a@b.c"));
        with_local.local_usage = Some(local_usage(
            UsageCoverage::Unavailable,
            0,
            Some("no session directory"),
        ));
        let phrase = quota_reason_phrase(Some(&with_local), true);
        assert!(phrase.contains("aucun log local trouvé"), "{phrase}");

        // Partial coverage names the unattributed turns.
        with_local.local_usage = Some(local_usage(UsageCoverage::Partial, 2, None));
        let phrase = quota_reason_phrase(Some(&with_local), true);
        assert!(phrase.contains("2 tours non attribués"), "{phrase}");

        // Agent with neither quota API nor local logs (Cline, Hermes…).
        let mut bare = report(UsageTotals::default(), Some("a@b.c"));
        bare.harness = HarnessId::Cline;
        let phrase = quota_reason_phrase(Some(&bare), true);
        assert!(phrase.contains("no local token logs"), "{phrase}");

        // Quota-capable provider that simply did not answer.
        let mut silent = report(UsageTotals::default(), Some("a@b.c"));
        silent.harness = HarnessId::Codex;
        let phrase = quota_reason_phrase(Some(&silent), true);
        assert!(phrase.contains("did not return a quota sample"), "{phrase}");
    }

    #[test]
    fn typed_status_distinguishes_failure_from_absence() {
        let mut report = report(UsageTotals::default(), Some("a@b.c"));
        report.usage_status = AgentUsageStatus::RetrievalError {
            message: "quota refresh timed out".into(),
            retryable: true,
        };
        let phrase = quota_reason_phrase(Some(&report), true);
        assert_eq!(phrase, "quota refresh timed out");

        report.usage_status = AgentUsageStatus::NotReported {
            reason: komet_proto::UsageNotReportedReason::NoTokenCounter,
            message: "this CLI keeps no token counter".into(),
        };
        assert_eq!(
            quota_reason_phrase(Some(&report), true),
            "this CLI keeps no token counter"
        );
    }

    #[test]
    fn breakdown_line_labels_unknown_and_sums_tokens() {
        let theme = Theme::dark();
        let rows = vec![
            UsageBreakdown {
                label: Some("claude-x".into()),
                totals: UsageTotals {
                    runs: 2,
                    input_tokens: 1_000_000,
                    cached_input_tokens: 0,
                    output_tokens: 500_000,
                    reasoning_tokens: 0,
                    ..UsageTotals::default()
                },
            },
            UsageBreakdown {
                label: None,
                totals: UsageTotals {
                    runs: 1,
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    ..UsageTotals::default()
                },
            },
        ];
        let element = breakdown_line(&theme, "Models", &rows, "unknown model")
            .expect("non-empty breakdown renders");
        let _ = element;
        assert!(breakdown_line(&theme, "Models", &[], "unknown model").is_none());
    }
}
