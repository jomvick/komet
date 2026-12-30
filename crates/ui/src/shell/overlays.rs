use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use gpui::{AnyElement, Context, IntoElement, MouseButton, Pixels, SharedString, Window, div, px};
use gpui_tokio::Tokio;
use komet_engine::harness_cli::HarnessCliStatus;
use komet_engine::registry::{HarnessDescriptor, descriptor_enabled};
use komet_proto::HarnessId;
use komet_rpc::methods;

use super::*;
use crate::motion::{self, AnimationExt};
use crate::popover;
use crate::state::{ConnectionStatus, EngineHandle, EngineMode};
use crate::theme::Theme;

#[derive(Clone, Copy)]
enum GlobalSearchDestination {
    Chat(usize),
    Settings(SettingsSection),
    General(GeneralAnchor),
}

fn settings_search_terms(section: SettingsSection) -> &'static str {
    match section {
        SettingsSection::General => "devices security files accessibility",
        SettingsSection::Providers => "agents accounts login providers",
        SettingsSection::Usage => "quota limits tokens",
        SettingsSection::Appearance => "theme font color density",
        SettingsSection::Browser => "search history zoom browser",
        SettingsSection::Notifications => "alerts sounds notifications",
        SettingsSection::Voice => "microphone dictation speech",
        SettingsSection::Shortcuts => "keyboard bindings shortcuts",
        SettingsSection::Archived => "archive sessions",
        SettingsSection::Memory => "project memory",
        SettingsSection::Sync => "cloud synchronization",
        SettingsSection::Integrations => "composio tools",
    }
}

/// In-app update lifecycle for managed Linux and macOS bundle installs.
pub enum UpdateFlow {
    Idle,
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Applying,
    /// Staged bundle ready to swap in — one click restarts into it.
    Ready(PathBuf),
    Failed(SharedString),
}

enum UpdateDownloadEvent {
    Progress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Finished(Result<PathBuf, String>),
}

fn download_label(version: &str, downloaded: u64, total: Option<u64>) -> SharedString {
    let downloaded_mb = downloaded as f64 / (1024.0 * 1024.0);
    match total.filter(|total| *total > 0) {
        Some(total) => {
            let total_mb = total as f64 / (1024.0 * 1024.0);
            let percent = downloaded as f64 / total as f64 * 100.0;
            format!("Downloading v{version} · {downloaded_mb:.1}/{total_mb:.1} MB ({percent:.0}%)")
                .into()
        }
        None => format!("Downloading v{version} · {downloaded_mb:.1} MB").into(),
    }
}

fn restart_halo(color: gpui::Hsla, progress: f32) -> Vec<gpui::BoxShadow> {
    vec![gpui::BoxShadow {
        color: color.opacity(0.55 * (1.0 - progress)),
        offset: gpui::point(px(0.0), px(0.0)),
        blur_radius: px(10.0 + 26.0 * progress),
        spread_radius: px(5.0 * progress),
        inset: false,
    }]
}
pub fn newly_detected_update(
    observed_version: Option<&str>,
    status: &komet_update::UpdateStatus,
) -> Option<String> {
    status
        .update_available
        .then_some(status.latest_version.as_deref())
        .flatten()
        .filter(|version| Some(*version) != observed_version)
        .map(str::to_owned)
}

pub fn update_notification_allowed(
    enabled: bool,
    background_only: bool,
    app_focused: bool,
) -> bool {
    enabled && !(background_only && app_focused)
}

pub fn update_modal_should_show(
    version: &str,
    dismissed_version: Option<&str>,
    status: &komet_update::UpdateStatus,
) -> bool {
    status.update_available
        && status.latest_version.as_deref() == Some(version)
        && dismissed_version != Some(version)
}

/// Launch-check results → the rows the home card shows. A CLI that is already
/// current, disabled on this device, or unmanaged never gets a row (the card
/// is an upsell, not a status report).
pub fn harness_updates(
    statuses: Vec<HarnessCliStatus>,
    enabled: Option<&HashSet<HarnessId>>,
) -> Vec<HarnessCliStatus> {
    statuses
        .into_iter()
        .filter(|status| {
            status.managed
                && status.update_available
                && enabled.is_none_or(|enabled| enabled.contains(&status.harness))
        })
        .collect()
}

/// A failed version lookup yields no update row; the engine retries it on its
/// own cadence, and the shell must poll again for that later result to show.
pub fn harness_check_needs_retry(statuses: &[HarnessCliStatus]) -> bool {
    statuses.iter().any(|status| status.check_error.is_some())
}

/// Shell-side poll cadence while a lookup is failing: 2 min doubling to 10 min.
pub const HARNESS_RETRY_FIRST: Duration = Duration::from_secs(2 * 60);
pub const HARNESS_RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// Per-row lifecycle in the home card. A finished row stays visible until the
/// user dismisses the card or a later check drops its harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliUpdateRow {
    Idle,
    Updating,
    Updated(Option<String>),
    Failed(SharedString),
}

/// Whether the row still waits for an update: never started, or failed and
/// retryable. An unseen harness is idle.
pub fn cli_row_pending(rows: &HashMap<HarnessId, CliUpdateRow>, harness: HarnessId) -> bool {
    !matches!(
        rows.get(&harness),
        Some(CliUpdateRow::Updating | CliUpdateRow::Updated(_))
    )
}

/// Whether an update is in flight. The stack keeps rendering the live card
/// state, but disables the other cards' actions (and "Update all") while one
/// runs so installers never fight over the same global CLI lock.
pub fn cli_updates_busy(
    rows: &HashMap<HarnessId, CliUpdateRow>,
    statuses: &[HarnessCliStatus],
) -> bool {
    statuses
        .iter()
        .any(|status| matches!(rows.get(&status.harness), Some(CliUpdateRow::Updating)))
}

/// Update cards the user has not dismissed yet, front first.
pub fn visible_harness_updates(
    statuses: &[HarnessCliStatus],
    dismissed: &HashSet<HarnessId>,
) -> Vec<HarnessCliStatus> {
    statuses
        .iter()
        .filter(|status| !dismissed.contains(&status.harness))
        .cloned()
        .collect()
}

/// Merge a poll result into the existing update rows: surviving harnesses keep
/// their order and refresh their version data; newly discovered updates go to
/// the front so the stack's front card is always the newest arrival.
pub fn merge_harness_updates(
    existing: Vec<HarnessCliStatus>,
    incoming: Vec<HarnessCliStatus>,
) -> Vec<HarnessCliStatus> {
    let existing_ids: HashSet<HarnessId> = existing.iter().map(|status| status.harness).collect();
    let mut incoming_by_harness: HashMap<HarnessId, HarnessCliStatus> = incoming
        .iter()
        .map(|status| (status.harness, status.clone()))
        .collect();
    let mut merged: Vec<HarnessCliStatus> = incoming
        .into_iter()
        .filter(|status| !existing_ids.contains(&status.harness))
        .collect();
    for old in existing {
        if let Some(status) = incoming_by_harness.remove(&old.harness) {
            merged.push(status);
        }
    }
    merged
}

/// Card geometry for the agent-update toast stack (Bencho ToastStack pattern
/// adapted to gpui, which has no div scale transform: tucked layers shrink via
/// inset width instead of `scale()`).
pub const HARNESS_UPDATE_CARD_WIDTH: f32 = 356.0;
pub const HARNESS_UPDATE_CARD_HEIGHT: f32 = 56.0;
pub const HARNESS_UPDATE_FAILED_HEIGHT: f32 = 72.0;
pub const HARNESS_UPDATE_STACK_PEEK: f32 = 7.0;
pub const HARNESS_UPDATE_STACK_GAP: f32 = 8.0;
pub const HARNESS_UPDATE_STACK_INSET: f32 = 12.0;
pub const HARNESS_UPDATE_STACK_MAX_TUCKED: usize = 2;
pub const HARNESS_UPDATE_FOOTER_HEIGHT: f32 = 32.0;

/// Height of one update card; failed rows carry an extra error line.
pub fn cli_update_card_height(row: Option<&CliUpdateRow>) -> f32 {
    if matches!(row, Some(CliUpdateRow::Failed(_))) {
        HARNESS_UPDATE_FAILED_HEIGHT
    } else {
        HARNESS_UPDATE_CARD_HEIGHT
    }
}

/// Stack geometry for a hover-open fraction `0..=1` (0 collapsed: front card
/// plus up to two tucked slivers; 1 expanded: every card fanned out into a
/// column with the footer). Pure so the tucked/fanned math is testable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateStackLayout {
    pub tops: Vec<f32>,
    pub insets: Vec<f32>,
    pub footer_top: f32,
    pub height: f32,
}

pub fn update_stack_layout(heights: &[f32], open: f32) -> UpdateStackLayout {
    let open = open.clamp(0.0, 1.0);
    let Some(&first) = heights.first() else {
        return UpdateStackLayout::default();
    };
    let n = heights.len();
    let collapsed_layers = n.min(1 + HARNESS_UPDATE_STACK_MAX_TUCKED);
    let mut collapsed_tops = vec![0.0; n];
    let mut collapsed_bottom = first;
    for i in 1..collapsed_layers {
        let top = (collapsed_bottom + HARNESS_UPDATE_STACK_PEEK - heights[i]).max(0.0);
        collapsed_tops[i] = top;
        collapsed_bottom = collapsed_bottom.max(top + heights[i]);
    }
    let last_collapsed = collapsed_tops[collapsed_layers - 1];
    for top in &mut collapsed_tops[collapsed_layers..] {
        *top = last_collapsed;
    }

    let mut expanded_tops = vec![0.0; n];
    let mut expanded_bottom = 0.0;
    for (i, &height) in heights.iter().enumerate() {
        expanded_tops[i] = if i == 0 {
            0.0
        } else {
            expanded_bottom + HARNESS_UPDATE_STACK_GAP
        };
        expanded_bottom = expanded_tops[i] + height;
    }

    let tops: Vec<f32> = collapsed_tops
        .iter()
        .zip(&expanded_tops)
        .map(|(&collapsed, &expanded)| motion::lerp(collapsed, expanded, open))
        .collect();
    let insets: Vec<f32> = (0..n)
        .map(|i| {
            if i == 0 {
                0.0
            } else {
                let depth = i.min(HARNESS_UPDATE_STACK_MAX_TUCKED) as f32;
                depth * HARNESS_UPDATE_STACK_INSET * (1.0 - open)
            }
        })
        .collect();
    let cards_bottom = tops
        .iter()
        .zip(heights)
        .take(if open <= 0.0 { collapsed_layers } else { n })
        .map(|(&top, &height)| top + height)
        .fold(0.0_f32, f32::max);
    let footer_top = cards_bottom + HARNESS_UPDATE_STACK_GAP * open;
    let height = cards_bottom + (HARNESS_UPDATE_STACK_GAP + HARNESS_UPDATE_FOOTER_HEIGHT) * open;
    UpdateStackLayout {
        tops,
        insets,
        footer_top,
        height,
    }
}

/// Enabled harnesses on this device. `None` (registry unavailable) means
/// "don't filter" rather than hiding every row.
pub async fn enabled_harness_ids(
    engine: &EngineHandle,
    target: Option<&str>,
) -> Option<HashSet<HarnessId>> {
    let mut params = serde_json::json!({});
    if let (Some(target), Some(object)) = (target, params.as_object_mut()) {
        object.insert("targetDeviceId".into(), serde_json::json!(target));
    }
    let value = engine
        .client()
        .call(methods::LIST_HARNESSES, params)
        .await
        .ok()?;
    let descriptors = serde_json::from_value::<Vec<HarnessDescriptor>>(value).ok()?;
    Some(
        descriptors
            .into_iter()
            .filter(descriptor_enabled)
            .map(|descriptor| descriptor.id)
            .collect(),
    )
}

/// Update one CLI, then re-read the engine's just-refreshed status. A clean
/// updater exit is not success: the version must actually have moved.
pub async fn run_harness_update(
    engine: &EngineHandle,
    harness: HarnessId,
    target: Option<&str>,
) -> Result<Option<String>, String> {
    let mut params = serde_json::json!({ "harness": harness });
    if let (Some(target), Some(object)) = (target, params.as_object_mut()) {
        object.insert("targetDeviceId".into(), serde_json::json!(target));
    }
    engine
        .client()
        .call(methods::MANAGE_HARNESS_CLI, params)
        .await
        .map_err(|error| format!("Could not update: {error}"))?;
    let mut params = serde_json::json!({ "checkLatest": false });
    if let (Some(target), Some(object)) = (target, params.as_object_mut()) {
        object.insert("targetDeviceId".into(), serde_json::json!(target));
    }
    let value = engine
        .client()
        .call(methods::GET_HARNESS_CLI_STATUS, params)
        .await
        .map_err(|error| format!("Could not verify the update: {error}"))?;
    let statuses: Vec<HarnessCliStatus> = serde_json::from_value(value)
        .map_err(|error| format!("Could not read the update result: {error}"))?;
    let status = statuses
        .into_iter()
        .find(|status| status.harness == harness)
        .ok_or_else(|| "The update finished but the CLI status is unavailable.".to_string())?;
    if status.update_available {
        return Err(format!(
            "Still on {} after updating to {}.",
            status
                .installed_version
                .as_deref()
                .map(version_token)
                .unwrap_or("an unknown version"),
            status
                .latest_version
                .as_deref()
                .unwrap_or("the latest version"),
        ));
    }
    Ok(status.installed_version)
}

/// Row copy: `2.1.309 → 2.1.310`, or only the target when the installed
/// version could not be read. Only the token the check actually compared is
/// shown: `claude --version` answers `2.1.309 (Claude Code)`.
pub fn cli_update_versions(status: &HarnessCliStatus) -> String {
    match (&status.installed_version, &status.latest_version) {
        (Some(installed), Some(latest)) => {
            format!("{} → {}", version_token(installed), latest)
        }
        (_, Some(latest)) => format!("→ {latest}"),
        _ => String::new(),
    }
}

/// The first whitespace-separated part that starts with a digit — same rule the
/// engine's `is_newer` compares with.
pub fn version_token(version: &str) -> &str {
    version
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
        .unwrap_or(version)
}

/// Cadence of the banner countdown — the retry it counts down to is never
/// sooner than the first schedule step (500 ms), so a quarter-second is finer
/// than the thing it measures and cheap enough to run only while reconnecting.
pub const RECONNECT_TICK: Duration = Duration::from_millis(250);

/// The reconnect banner's label: `None` draws nothing. The countdown comes
/// from `deadline`, never from the frame's `retry_in_ms` — that number was
/// snapshotted when the attempt was scheduled, so printing it would freeze the
/// strip at the schedule delay while the retry was actually closer (or overdue).
/// Pure so the wording is testable without a window.
pub fn reconnect_banner(
    status: &ConnectionStatus,
    now: chrono::DateTime<Utc>,
    deadline: Option<chrono::DateTime<Utc>>,
) -> Option<(String, bool)> {
    match status {
        ConnectionStatus::Reconnecting {
            attempt, reason, ..
        } => {
            let remaining = deadline
                .map(|due| due.signed_duration_since(now).num_milliseconds().max(0) as u64)
                .unwrap_or(0);
            let mut label = format!(
                "Reconnecting to the engine — attempt {attempt}/{RECONNECT_MAX_ATTEMPTS}, retrying in {}",
                format_ms(remaining)
            );
            if !reason.is_empty() {
                label.push_str(" · ");
                label.push_str(reason);
            }
            Some((label, true))
        }
        // Degraded: the link carries the app fine, the run it holds does not —
        // nothing is queued and no retry is pending, so just say what.
        ConnectionStatus::Degraded { reason } => Some((reason.clone(), false)),
        _ => None,
    }
}

/// Visual/interaction flags for one [`cli_update_card`].
struct CliUpdateCardStyle {
    fill: gpui::Hsla,
    content_opacity: f32,
    interactive: bool,
    can_update: bool,
}

/// One glossy update card: brand mark, harness name, versions/result line,
/// in-place action, and per-card dismiss ×. Non-front cards fade their content
/// in while the stack fans out; their controls only become interactive once
/// fanned (the caller gates that via `interactive`). `can_update` is false
/// while another installer runs, so the action dims instead of fighting the
/// global CLI lock.
fn cli_update_card(
    theme: &Theme,
    status: &HarnessCliStatus,
    state: &CliUpdateRow,
    style: CliUpdateCardStyle,
    cx: &mut Context<Shell>,
) -> gpui::Div {
    let CliUpdateCardStyle {
        fill,
        content_opacity,
        interactive,
        can_update,
    } = style;
    let harness = status.harness;
    let (brand, tint) = crate::pickers::harness_brand_icon(harness);
    let subline: AnyElement = match state {
        CliUpdateRow::Updated(version) => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .text_size(px(11.5))
            .line_height(px(15.0))
            .text_color(theme.success)
            .child(icon(icons::CHECK).size(px(11.0)).text_color(theme.success))
            .child(SharedString::from(match version {
                Some(version) => format!("Updated to {version}"),
                None => "Updated".to_string(),
            }))
            .into_any_element(),
        _ => div()
            .min_w_0()
            .truncate()
            .text_size(px(11.5))
            .line_height(px(15.0))
            .text_color(theme.text_muted)
            .child(SharedString::from(cli_update_versions(status)))
            .into_any_element(),
    };
    let mut middle = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(1.0))
        .child(
            div()
                .truncate()
                .text_size(px(13.0))
                .line_height(px(17.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(SharedString::from(harness.display_name())),
        )
        .child(subline);
    if let CliUpdateRow::Failed(error) = state {
        middle = middle.child(
            div()
                .truncate()
                .text_size(px(11.0))
                .line_height(px(14.0))
                .text_color(theme.danger)
                .child(error.clone()),
        );
    }

    let action_label = match state {
        CliUpdateRow::Idle => Some("Update"),
        CliUpdateRow::Failed(_) => Some("Retry"),
        CliUpdateRow::Updating | CliUpdateRow::Updated(_) => None,
    };
    let action: Option<AnyElement> = match (state, action_label) {
        (CliUpdateRow::Updating, _) => Some(
            div()
                .flex_none()
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(SharedString::from("Updating…"))
                .into_any_element(),
        ),
        (_, Some(label)) => {
            let btn = div()
                .flex_none()
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .bg(theme.text)
                .text_size(px(12.0))
                .line_height(px(15.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.on_solid)
                .child(SharedString::from(label));
            Some(if interactive && can_update {
                btn.id(format!("harness-update-{}", harness.display_name()))
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.9))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.update_harness_cli(harness, cx)),
                    )
                    .into_any_element()
            } else {
                btn.when(!can_update, |el| el.opacity(0.45))
                    .into_any_element()
            })
        }
        _ => None,
    };

    let close_btn = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.0))
        .rounded(px(6.0))
        .child(
            icon(icons::CLOSE)
                .size(px(12.0))
                .text_color(theme.text_muted),
        );
    let close = if interactive {
        close_btn
            .id(format!("harness-update-dismiss-{}", harness.display_name()))
            .cursor_pointer()
            .hover(|style| style.opacity(0.7))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.cli_updates_dismissed.insert(harness);
                cx.notify();
            }))
            .into_any_element()
    } else {
        close_btn.into_any_element()
    };

    let row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .w_full()
        .h_full()
        .px(px(12.0))
        .opacity(content_opacity)
        .child(
            icon(brand)
                .size(px(18.0))
                .text_color(tint.unwrap_or(theme.text_muted)),
        )
        .child(middle)
        .when_some(action, |el, action| el.child(action))
        .child(close);
    popover::popover_card_flush(theme)
        .size_full()
        .bg(theme.glossy_bg(fill))
        .child(row)
}

impl Shell {
    /// Run the CLI's own updater, then verify the version the binary reports.
    /// Failures stay on the row instead of a modal. One installer at a time:
    /// concurrent npm installs fight over the same global lock.
    pub(super) fn update_harness_cli(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if cli_updates_busy(&self.cli_update_rows, &self.cli_updates) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.cli_update_rows.insert(harness, CliUpdateRow::Updating);
        cx.notify();
        let target = self.state.read(cx).harness_target_device();
        cx.spawn(async move |this, cx| {
            let outcome = run_harness_update(&engine, harness, target.as_deref()).await;
            this.update(cx, |shell, cx| {
                shell.finish_harness_update(harness, outcome, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Sequential on purpose: concurrent npm installs fight over the same
    /// global lock. Only cards still on screen are updated — a dismissed
    /// update is a decision, not a queue entry.
    pub(super) fn update_all_harness_clis(&mut self, cx: &mut Context<Self>) {
        if cli_updates_busy(&self.cli_update_rows, &self.cli_updates) {
            return;
        }
        let targets: Vec<HarnessId> = self
            .cli_updates
            .iter()
            .filter(|status| !self.cli_updates_dismissed.contains(&status.harness))
            .map(|status| status.harness)
            .filter(|harness| cli_row_pending(&self.cli_update_rows, *harness))
            .collect();
        if targets.len() < 2 {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = self.state.read(cx).harness_target_device();
        // Mark every target before spawning so none can be started again from
        // its row while the queue is still working through earlier harnesses.
        for harness in &targets {
            self.cli_update_rows
                .insert(*harness, CliUpdateRow::Updating);
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            for harness in targets {
                let outcome = run_harness_update(&engine, harness, target.as_deref()).await;
                let done = this.update(cx, |shell, cx| {
                    shell.finish_harness_update(harness, outcome, cx);
                    cx.notify();
                });
                if done.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    pub(super) fn finish_harness_update(
        &mut self,
        harness: HarnessId,
        outcome: Result<Option<String>, String>,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            Ok(version) => {
                self.cli_update_rows
                    .insert(harness, CliUpdateRow::Updated(version));
                // The new version may ship new models; every picker refetches.
                crate::pickers::bump_harness_catalog(cx);
            }
            Err(error) => {
                self.cli_update_rows
                    .insert(harness, CliUpdateRow::Failed(error.into()));
            }
        }
    }

    /// Floating stack of agent-CLI update cards (Bencho ToastStack pattern):
    /// collapsed it shows the newest card with slivers of up to two updates
    /// tucked behind; hovering fans every card into a column with the shared
    /// footer, and leaving tucks them back. It stays visible across routes and
    /// active sessions; each card dismisses itself for this run and
    /// updates/retries in place.
    pub(super) fn render_harness_updates_card(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let visible = visible_harness_updates(&self.cli_updates, &self.cli_updates_dismissed);
        if visible.is_empty() {
            return None;
        }
        let theme = Theme::of(cx).clone();
        let open = motion::hover_t("harness-updates-stack");
        // Busy spans every row, including dismissed ones still installing:
        // the global CLI lock does not care whether its card is visible.
        let busy = cli_updates_busy(&self.cli_update_rows, &self.cli_updates);
        let pending = visible
            .iter()
            .filter(|status| cli_row_pending(&self.cli_update_rows, status.harness))
            .count();
        let any_updated = visible.iter().any(|status| {
            matches!(
                self.cli_update_rows.get(&status.harness),
                Some(CliUpdateRow::Updated(_))
            )
        });
        let heights: Vec<f32> = visible
            .iter()
            .map(|status| cli_update_card_height(self.cli_update_rows.get(&status.harness)))
            .collect();
        let layout = update_stack_layout(&heights, open);
        let overlay_base = if theme.is_frost() {
            theme.glass_overlay()
        } else {
            theme.surface_overlay
        };
        let hint = if any_updated {
            "Model picker refreshed with the new version’s models."
        } else {
            "New models often need the latest version."
        };

        let mut stack = div()
            .id("harness-updates-stack")
            .relative()
            .w(px(HARNESS_UPDATE_CARD_WIDTH))
            .h(px(layout.height))
            .on_hover(motion::hover_listener(
                "harness-updates-stack",
                cx.entity_id(),
            ))
            .occlude();

        // Paint deepest first so the front card stays topmost while tucked
        // cards slide out from behind it on hover.
        for index in (0..visible.len()).rev() {
            let tucked_beyond = index > HARNESS_UPDATE_STACK_MAX_TUCKED;
            if tucked_beyond && open <= 0.0 {
                continue;
            }
            let status = &visible[index];
            let state = self
                .cli_update_rows
                .get(&status.harness)
                .cloned()
                .unwrap_or(CliUpdateRow::Idle);
            let depth = index.min(HARNESS_UPDATE_STACK_MAX_TUCKED) as f32;
            let tint = ((1.0 - open) * 0.30 * depth).clamp(0.0, 0.6);
            let fill = crate::theme::mix(overlay_base, theme.surface_raised, tint);
            // Only the front card and fully fanned cards take clicks: tucked
            // buttons behind the front card must never intercept a press.
            let interactive = index == 0 || open >= 0.999;
            let content_opacity = if index == 0 { 1.0 } else { open };
            let card_opacity = if tucked_beyond { open } else { 1.0 };
            let card = cli_update_card(
                &theme,
                status,
                &state,
                CliUpdateCardStyle {
                    fill,
                    content_opacity,
                    interactive,
                    can_update: !busy,
                },
                cx,
            );
            let card = crate::frost::frosted(popover::CARD_RADIUS, crate::frost::MENU_BLUR, card)
                .into_any_element();
            let inset = layout.insets[index];
            stack = stack.child(
                div()
                    .absolute()
                    .top(px(layout.tops[index]))
                    .left(px(inset))
                    .w(px(HARNESS_UPDATE_CARD_WIDTH - 2.0 * inset))
                    .h(px(heights[index]))
                    .opacity(card_opacity)
                    .child(card),
            );
        }

        if open > 0.0 {
            let mut footer_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .h(px(HARNESS_UPDATE_FOOTER_HEIGHT))
                .px(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.0))
                        .line_height(px(14.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(hint)),
                );
            if pending > 1 && !busy && open >= 0.999 {
                footer_row = footer_row.child(
                    div()
                        .id("harness-updates-update-all")
                        .flex_none()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .text_size(px(11.5))
                        .line_height(px(15.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.7))
                        .child(SharedString::from("Update all"))
                        .on_click(cx.listener(|this, _, _, cx| this.update_all_harness_clis(cx))),
                );
            }
            let footer = popover::popover_card_flush(&theme)
                .size_full()
                .bg(theme.glossy_bg(overlay_base))
                .child(footer_row);
            let footer =
                crate::frost::frosted(popover::CARD_RADIUS, crate::frost::MENU_BLUR, footer);
            stack = stack.child(
                div()
                    .absolute()
                    .top(px(layout.footer_top))
                    .left(px(0.0))
                    .w(px(HARNESS_UPDATE_CARD_WIDTH))
                    .h(px(HARNESS_UPDATE_FOOTER_HEIGHT * open))
                    .overflow_hidden()
                    .opacity(open)
                    .child(footer),
            );
        }

        Some(
            div()
                .absolute()
                .top_0()
                .right_0()
                .size_0()
                .child(
                    gpui::deferred(
                        gpui::anchored()
                            .anchor(gpui::Anchor::TopRight)
                            .snap_to_window_with_margin(px(12.0))
                            .child(
                                // Only the stack occludes: the padding that
                                // pushes it below the titlebar must not swallow
                                // clicks on the window controls up there.
                                div().pt(px(Theme::TITLEBAR_HEIGHT + 4.0)).child(stack),
                            ),
                    )
                    .priority(1)
                    .into_any_element(),
                )
                .into_any_element(),
        )
    }

    /// Update strip: shown above the user menu whenever the engine's
    /// UpdateStatus stream reports a newer release. Managed Linux and macOS
    /// bundle installs can download in-app and apply on explicit restart.
    pub(super) fn render_update_strip(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let status = self.state.read(cx).update.clone()?;
        if !status.update_available {
            return None;
        }
        let latest = status.latest_version.clone()?;
        if self.update_dismissed.as_deref() == Some(latest.as_str()) {
            return None;
        }
        let mac_app = matches!(self.install, komet_update::InstallKind::MacApp { .. });
        let managed_linux = cfg!(target_os = "linux")
            && matches!(self.install, komet_update::InstallKind::Managed { .. });

        let (label, clickable): (SharedString, bool) = if mac_app || managed_linux {
            match &self.update_flow {
                UpdateFlow::Idle => (format!("Update available — v{latest}").into(), true),
                UpdateFlow::Downloading {
                    downloaded_bytes,
                    total_bytes,
                } => (
                    download_label(&latest, *downloaded_bytes, *total_bytes),
                    false,
                ),
                UpdateFlow::Applying => ("Restarting into update…".into(), false),
                UpdateFlow::Ready(_) => ("Update ready — restart to apply".into(), true),
                UpdateFlow::Failed(message) => (format!("Update failed: {message}").into(), true),
            }
        } else {
            (
                format!("Update available — v{latest} · run `komet update`").into(),
                true,
            )
        };
        let failed = matches!(self.update_flow, UpdateFlow::Failed(_));
        let tone = if failed { theme.danger } else { theme.accent };
        // Dark-purple GLASS tint (user request), not the 400-level accent as
        // a fill: deep pigment at partial alpha tints the blur showing
        // through instead of compositing into the slab that a bright indigo
        // fill produced (earlier user report). Light chrome gets a lavender
        // accent wash instead — dark purple under indigo-600 text goes muddy.
        let (chip_bg, chip_bg_hover) = if failed {
            (theme.danger.opacity(0.14), theme.danger.opacity(0.22))
        } else {
            match theme.appearance {
                crate::theme::Appearance::Dark => {
                    let purple = crate::theme::oklch(0.35, 0.12, 277.0);
                    (purple.opacity(0.45), purple.opacity(0.60))
                }
                crate::theme::Appearance::Light => {
                    (theme.accent.opacity(0.10), theme.accent.opacity(0.16))
                }
            }
        };

        let mut strip = div()
            .id("update-strip")
            .mx(px(Theme::SPACE_SM))
            // No bottom margin: the user-menu block below carries its own
            // SPACE_SM padding — doubling it read as a hole (user report).
            .px(px(Theme::SPACE_SM))
            .py(px(6.0))
            .rounded(px(Theme::CONTROL_RADIUS))
            .bg(chip_bg)
            .flex()
            .flex_row()
            .items_center()
            .text_size(px(11.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(tone)
            .child(div().flex_1().min_w_0().child(label));
        if clickable {
            strip = strip
                .cursor_pointer()
                .hover(move |s| s.bg(chip_bg_hover))
                .on_click(cx.listener(move |this, _, _, cx| this.on_update_strip_click(cx)));
        }
        if matches!(self.update_flow, UpdateFlow::Applying) && !motion::reduced_motion(cx) {
            let epoch = self.update_halo_epoch;
            let color = theme.accent;
            Some(
                div()
                    .child(strip)
                    .with_animation(
                        ("update-strip-restart-halo", epoch),
                        gpui::Animation::new(Duration::from_millis(650)),
                        move |el, progress| el.shadow(restart_halo(color, progress)),
                    )
                    .into_any_element(),
            )
        } else {
            Some(strip.into_any_element())
        }
    }

    /// Reconnect banner (transparency plan Task 10): a thin in-flow strip above
    /// the workspace while the link is `Reconnecting` or `Degraded`. It never
    /// hides or replaces the frame — the transcript and composer stay exactly
    /// where they are, the strip just takes its own row — because a lost link
    /// that blanks the screen is indistinguishable from a crashed app.
    /// `link_status()` (not `connection`) is what it speaks, so a paired
    /// environment that went offline reads the same way with no second path.
    pub(super) fn render_reconnect_banner(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        let (status, deadline) = {
            let state = self.state.read(cx);
            (state.link_status(), state.reconnect_deadline)
        };
        let reconnecting = matches!(status, ConnectionStatus::Reconnecting { .. });
        let (label, show_retry) = reconnect_banner(&status, Utc::now(), deadline)?;
        let tone = if reconnecting {
            theme.text_muted
        } else {
            theme.warning
        };
        let mut strip = div()
            .id("reconnect-banner")
            .flex_none()
            .w_full()
            .px(px(Theme::SPACE_MD))
            .py(px(4.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::SPACE_SM))
            .bg(tone.opacity(0.08))
            .border_b_1()
            .border_color(tone.opacity(0.20))
            .text_size(px(11.0))
            .text_color(tone)
            .child(div().flex_1().min_w_0().child(SharedString::from(label)));
        if show_retry {
            // Manual retry: `AppState::bootstrap` zeroes the attempt counter and
            // the deadline, so this skips the rest of the backoff chain.
            strip = strip.child(
                div()
                    .id("reconnect-retry-now")
                    .flex_none()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme.border)
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.glass_hover()))
                    .on_click(cx.listener(|this, _, _, cx| this.retry_engine(cx)))
                    .child(SharedString::from("Retry now")),
            );
        }
        Some(strip.into_any_element())
    }

    pub(super) fn render_update_modal(
        &mut self,
        viewport: gpui::Size<Pixels>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let version = self.update_modal_version.clone()?;
        let status = self.state.read(cx).update.clone()?;
        if status.latest_version.as_deref() != Some(version.as_str()) || !status.update_available {
            return None;
        }
        let expected_asset = match &self.install {
            komet_update::InstallKind::MacApp { .. } => {
                Some(komet_update::mac_app_artifact(&version))
            }
            komet_update::InstallKind::Managed { .. } => {
                Some(komet_update::headless_artifact(&version))
            }
            komet_update::InstallKind::Unmanaged => None,
        };
        let asset_missing = expected_asset.as_ref().is_some_and(|asset| {
            !status.available_assets.is_empty() && !status.available_assets.contains(asset)
        });
        let kind = self.install.clone();
        let release_url = komet_update::release_url(&version);
        let mut card = popover::dialog_card(theme)
            .child(popover::dialog_title(theme, "Komet update available"))
            .child(div().mt(px(8.0)).child(popover::dialog_body(
                theme,
                format!(
                    "You are running v{}. Version v{} is available.",
                    status.current_version, version
                ),
            )));
        let install_hint = match &self.install {
            komet_update::InstallKind::MacApp { .. } => None,
            komet_update::InstallKind::Managed { .. } if cfg!(target_os = "linux") => None,
            komet_update::InstallKind::Managed { .. } => {
                Some("This install is managed; run `komet update` to update it.")
            }
            komet_update::InstallKind::Unmanaged => {
                Some("This install is unmanaged; download a release manually.")
            }
        };
        if let Some(hint) = install_hint {
            card = card.child(div().mt(px(8.0)).text_color(theme.text_muted).child(hint));
        }
        if asset_missing {
            card = card.child(div().mt(px(8.0)).text_color(theme.danger).child(format!(
                "No compatible {} asset was published.",
                expected_asset.as_deref().unwrap_or("platform")
            )));
        } else if let Some(expected_asset) = expected_asset.as_deref()
            && !status.available_assets.is_empty()
        {
            card = card.child(
                div()
                    .mt(px(8.0))
                    .text_color(theme.text_muted)
                    .child(format!("Platform asset: {expected_asset}")),
            );
        }
        let action = match kind {
            komet_update::InstallKind::MacApp { .. } if !asset_missing => {
                self.update_action(theme, cx)
            }
            komet_update::InstallKind::Managed { .. }
                if cfg!(target_os = "linux") && !asset_missing =>
            {
                self.update_action(theme, cx)
            }
            _ => popover::btn_primary(theme, "View release notes")
                .id("update-modal-release")
                .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&release_url)))
                .into_any_element(),
        };
        card = card.child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(theme, "Later", "update-modal-later", cx.entity_id())
                        .id("update-modal-later")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_modal_version = None;
                            cx.notify();
                        })),
                )
                .child(action),
        );
        Some(popover::modal(
            "update-modal",
            viewport,
            card.into_any_element(),
        ))
    }

    fn update_action(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let label = match &self.update_flow {
            UpdateFlow::Downloading { .. } => "Downloading…",
            UpdateFlow::Applying => "Restarting…",
            UpdateFlow::Ready(_) => "Restart to apply",
            _ => "Download update",
        };
        let enabled = !matches!(
            self.update_flow,
            UpdateFlow::Downloading { .. } | UpdateFlow::Applying
        );
        let mut button = popover::btn_primary(theme, label).id("update-modal-action");
        if enabled {
            button = button.on_click(cx.listener(|this, _, _, cx| {
                this.on_update_strip_click(cx);
            }));
        }
        let applying = matches!(self.update_flow, UpdateFlow::Applying);
        if applying && !motion::reduced_motion(cx) {
            let epoch = self.update_halo_epoch;
            let color = theme.accent;
            div()
                .child(button)
                .with_animation(
                    ("update-restart-halo", epoch),
                    gpui::Animation::new(Duration::from_millis(650)),
                    move |el, progress| el.shadow(restart_halo(color, progress)),
                )
                .into_any_element()
        } else {
            button.into_any_element()
        }
    }

    /// Idle → download; Ready → apply; Failed → retry; advisory installs →
    /// dismiss for this version.
    pub(super) fn on_update_strip_click(&mut self, cx: &mut Context<Self>) {
        let in_app_update = matches!(self.install, komet_update::InstallKind::MacApp { .. })
            || (cfg!(target_os = "linux")
                && matches!(self.install, komet_update::InstallKind::Managed { .. }));
        if !in_app_update {
            self.update_dismissed = self
                .state
                .read(cx)
                .update
                .as_ref()
                .and_then(|s| s.latest_version.clone());
            cx.notify();
            return;
        }
        match std::mem::replace(&mut self.update_flow, UpdateFlow::Idle) {
            UpdateFlow::Idle | UpdateFlow::Failed(_) => self.begin_update_download(cx),
            downloading @ UpdateFlow::Downloading { .. } => self.update_flow = downloading,
            applying @ UpdateFlow::Applying => self.update_flow = applying,
            UpdateFlow::Ready(staged) => match &self.install {
                komet_update::InstallKind::Managed { .. } if cfg!(target_os = "linux") => {
                    self.begin_managed_update_apply(staged, cx)
                }
                _ => self.apply_staged_update(staged, cx),
            },
        }
    }

    /// Fetch the manifest and stage the new Komet desktop bundle under the data dir
    /// (tokio — reqwest); the strip flips to "restart to apply" when done.
    pub(super) fn begin_update_download(&mut self, cx: &mut Context<Self>) {
        let data_dir = self.data_dir.clone();
        let install = self.install.clone();
        self.update_flow = UpdateFlow::Downloading {
            downloaded_bytes: 0,
            total_bytes: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let download = Tokio::spawn(cx, async move {
            let progress_tx = tx.clone();
            let result = async {
                let manifest = komet_update::fetch_latest().await?;
                match install {
                    komet_update::InstallKind::Managed { app_root }
                        if cfg!(target_os = "linux") =>
                    {
                        komet_update::stage_headless_with_progress(
                            &manifest,
                            &app_root,
                            move |downloaded_bytes, total_bytes| {
                                let _ = progress_tx.send(UpdateDownloadEvent::Progress {
                                    downloaded_bytes,
                                    total_bytes,
                                });
                            },
                        )
                        .await
                    }
                    komet_update::InstallKind::MacApp { .. } => {
                        komet_update::stage_mac_app(&manifest, &data_dir).await
                    }
                    _ => anyhow::bail!("this installation cannot be updated in the app"),
                }
            }
            .await
            .map_err(|err: anyhow::Error| format!("{err:#}"));
            let _ = tx.send(UpdateDownloadEvent::Finished(result));
        });
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let mut outcome = None;
            while let Some(event) = rx.recv().await {
                match event {
                    UpdateDownloadEvent::Progress {
                        downloaded_bytes,
                        total_bytes,
                    } => {
                        this.update(cx, |shell, cx| {
                            shell.update_flow = UpdateFlow::Downloading {
                                downloaded_bytes,
                                total_bytes,
                            };
                            cx.notify();
                        })
                        .ok();
                    }
                    UpdateDownloadEvent::Finished(result) => {
                        outcome = Some(result);
                        break;
                    }
                }
            }
            let outcome = match (outcome, download.await) {
                (Some(result), Ok(())) => result,
                (_, Err(err)) => Err(err.to_string()),
                (None, Ok(())) => Err("update download ended without a result".into()),
            };
            this.update(cx, |shell, cx| {
                shell.update_flow = match outcome {
                    Ok(staged) => UpdateFlow::Ready(staged),
                    Err(message) => {
                        tracing::warn!(%message, "update download failed");
                        UpdateFlow::Failed(message.into())
                    }
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn begin_managed_update_apply(&mut self, staged: PathBuf, cx: &mut Context<Self>) {
        let staged_version = staged
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let latest_version = self
            .state
            .read(cx)
            .update
            .as_ref()
            .and_then(|status| status.latest_version.as_deref())
            .unwrap_or("");
        if staged_version != latest_version {
            self.begin_update_download(cx);
            return;
        }
        let Some(engine) = self.state.read(cx).local_engine().cloned() else {
            self.update_flow = UpdateFlow::Failed("The local engine is unavailable.".into());
            cx.notify();
            return;
        };
        let relaunch_executable = match &self.install {
            komet_update::InstallKind::Managed { app_root } => {
                Some(app_root.join("current").join("komet"))
            }
            _ => None,
        };
        let mode = engine.mode();
        let delay = if motion::reduced_motion(cx) {
            Duration::ZERO
        } else {
            Duration::from_millis(650)
        };
        self.update_halo_epoch = self.update_halo_epoch.wrapping_add(1);
        self.update_flow = UpdateFlow::Applying;
        self.update_task = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let apply = Tokio::spawn(cx, async move {
                let service_installed =
                    tokio::task::spawn_blocking(komet_update::user_service_installed)
                        .await
                        .map_err(|err| err.to_string())?
                        .map_err(|err| format!("{err:#}"))?;
                engine
                    .client()
                    .call(methods::APPLY_UPDATE, serde_json::json!({}))
                    .await
                    .map_err(|err| err.to_string())?;
                if matches!(mode, EngineMode::Remote { .. }) && !service_installed {
                    engine
                        .client()
                        .call(methods::STOP_ENGINE, serde_json::json!({}))
                        .await
                        .map_err(|err| {
                            format!("update applied, but the local engine could not stop: {err}")
                        })?;
                }
                Ok::<(), String>(())
            });
            let outcome = match apply.await {
                Ok(result) => result,
                Err(err) => Err(err.to_string()),
            };
            this.update(cx, |shell, cx| match outcome {
                Ok(()) => {
                    if let Some(executable) = relaunch_executable {
                        komet_update::relaunch_executable_after_exit(&executable);
                        cx.quit();
                    } else {
                        shell.update_flow = UpdateFlow::Failed(
                            "Could not locate the running Komet executable.".into(),
                        );
                        cx.notify();
                    }
                }
                Err(message) => {
                    tracing::warn!(%message, "managed update apply failed");
                    shell.update_flow = UpdateFlow::Failed(message.into());
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Swap the staged bundle over the installed one, arm the detached
    /// relauncher, and quit — the relauncher `open`s the new bundle once this
    /// process (and its engine lock / IPC port) is gone.
    pub(super) fn apply_staged_update(&mut self, staged: PathBuf, cx: &mut Context<Self>) {
        let komet_update::InstallKind::MacApp { bundle } = self.install.clone() else {
            return;
        };
        match komet_update::apply_mac_app(&staged, &bundle) {
            Ok(()) => {
                komet_update::relaunch_app_after_exit(&bundle);
                cx.quit();
            }
            Err(err) => {
                tracing::error!(error = %err, "update apply failed");
                self.update_flow = UpdateFlow::Failed(format!("{err:#}").into());
                cx.notify();
            }
        }
    }

    /// Scope-aware sidebar identity and account menu. Local runtimes advertise
    /// their storage boundary and offer sync; synced runtimes offer sign-out.
    pub(super) fn render_user_menu(
        &mut self,
        user_line: SharedString,
        trigger_subline: Option<SharedString>,
        menu_identity: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.user_menu.is_open();
        let action = account_menu_action(self.state.read(cx).workspace_scope, self.sync_flow);
        // Bottom-of-sidebar identity: avatar circle + scope/account label and
        // its secondary status line.
        let initial: SharedString = user_line
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".into())
            .into();
        let mut trigger = div()
            .id("user-menu")
            .flex_none()
            .rounded(px(8.0))
            .px(px(Theme::SPACE_SM))
            .py(px(Theme::SPACE_SM))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            // user-menu.tsx trigger: hover `bg-white/[0.04]`, open state
            // (`data-[state=open]`) the slightly stronger `bg-white/[0.06]`;
            // the hover wash fades over `transition-colors`.
            .bg(if open {
                theme.glass_hover()
            } else {
                motion::hover_blend(
                    "user-menu-trigger",
                    theme.glass_hover().opacity(0.0),
                    theme.glass_hover().opacity(0.8),
                )
            })
            .on_hover(motion::hover_listener("user-menu-trigger", cx.entity_id()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.user_menu.note_trigger_press()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                // A press that found the menu open closes it (the card's
                // mouse-down-out already began the close) — never reopen.
                if this.user_menu.take_press_was_open() {
                    this.close_user_menu(cx);
                } else {
                    this.user_menu.open(());
                }
                cx.notify();
            }))
            .child(
                // Avatar: white circle, initial in near-black (komet user-menu.tsx).
                div()
                    .size(px(28.0))
                    .flex_none()
                    .rounded_full()
                    .bg(theme.text)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.bg)
                    .child(initial),
            )
            .child(
                // Name with an optional status line underneath — no chip on the right.
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .line_height(px(17.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .truncate()
                            .child(user_line.clone()),
                    )
                    .when_some(trigger_subline, |identity, subline| {
                        identity.child(
                            div()
                                .text_size(px(11.0))
                                .line_height(px(15.0))
                                .text_color(theme.text_muted)
                                .child(subline),
                        )
                    }),
            );
        if self.user_menu.get().is_some() {
            let closing = self.user_menu.closing_since();
            // user-menu.tsx content: `w-[--radix-dropdown-menu-trigger-width]`
            // (exactly as wide as the trigger row — sidebar minus its p-2
            // gutters), `flex-col gap-0.5`, then: one small muted email line
            // (`px-2 pb-1 pt-1.5 text-[11px] text-muted-foreground/70`),
            // the action selected by the runtime scope, then "Settings".
            let menu = popover::popover_card(theme)
                .w(px(self.settings.sidebar_width - 2.0 * Theme::SPACE_SM))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.close_user_menu(cx);
                }))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .px(px(8.0))
                        .pt(px(6.0))
                        .pb(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.7))
                        .truncate()
                        .child(menu_identity),
                )
                .when_some(action, |menu, action| {
                    let row = match action {
                        AccountMenuAction::SyncInProgress => popover::menu_row(
                            theme,
                            false,
                            "user-menu-sync-progress",
                            cx.entity_id(),
                        )
                        .id("user-menu-sync-progress")
                        .opacity(0.6)
                        .child(
                            icon(icons::GLOBAL)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Sync setup in progress"))
                        .into_any_element(),
                        AccountMenuAction::RestartPending => popover::menu_row(
                            theme,
                            false,
                            "user-menu-sync-restart",
                            cx.entity_id(),
                        )
                        .id("user-menu-sync-restart")
                        .on_click(cx.listener(|this, _, _, cx| this.reopen_sync_notice(cx)))
                        .child(
                            icon(icons::RESTART)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Finish sync setup"))
                        .into_any_element(),
                    };
                    menu.child(row).child(popover::menu_separator())
                })
                .child(
                    popover::menu_row(theme, false, "user-menu-settings", cx.entity_id())
                        .id("user-menu-settings")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_settings(SettingsSection::General, cx)
                        }))
                        .child(
                            icon(icons::SETTINGS_MINIMALISTIC)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Settings")),
                )
                .into_any_element();
            trigger = trigger.child(popover::anchored_menu_above(
                "user-menu-popover",
                menu,
                closing,
            ));
        }
        trigger.into_any_element()
    }

    /// Floating layers owned by the shell: context menus, edit dialogs, and
    /// the local-to-synced account lifecycle.
    pub(super) fn render_overlays(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::of(cx).clone();
        let mut overlays: Vec<AnyElement> = Vec::new();

        if self.global_search_open {
            if std::mem::take(&mut self.global_search_focus_pending) {
                window.focus(&self.global_search_input.focus_handle(cx), cx);
            }
            let query = self
                .global_search_input
                .read(cx)
                .text()
                .trim()
                .to_lowercase();
            let chats: Vec<_> = self
                .state
                .read(cx)
                .chats
                .iter()
                .filter(|chat| !chat.archived)
                .filter(|chat| {
                    query.is_empty()
                        || chat
                            .title
                            .as_deref()
                            .unwrap_or("New chat")
                            .to_lowercase()
                            .contains(&query)
                })
                .take(6)
                .map(|chat| {
                    (
                        chat.id.clone(),
                        chat.title.clone().unwrap_or_else(|| "New chat".into()),
                    )
                })
                .collect();
            let chat_count = chats.len();
            let sections: Vec<_> = SettingsSection::ALL
                .iter()
                .copied()
                .filter(|section| {
                    query.is_empty()
                        || format!("{} {}", section.label(), settings_search_terms(*section))
                            .to_lowercase()
                            .contains(&query)
                })
                .collect();
            let anchors: Vec<_> = GeneralAnchor::ALL
                .into_iter()
                .filter(|anchor| query.is_empty() || anchor.label().to_lowercase().contains(&query))
                .collect();
            let mut destinations: Vec<_> = (0..chats.len())
                .map(GlobalSearchDestination::Chat)
                .collect();
            destinations.extend(
                sections
                    .iter()
                    .copied()
                    .map(GlobalSearchDestination::Settings),
            );
            destinations.extend(
                anchors
                    .iter()
                    .copied()
                    .map(GlobalSearchDestination::General),
            );
            let active = self
                .global_search_active
                .min(destinations.len().saturating_sub(1));
            let key_destinations = destinations.clone();
            let key_query = query.clone();
            let input = self.global_search_input.clone();
            let mut card = div()
                .w(px(760.0))
                .max_h(px(620.0))
                .flex()
                .flex_col()
                .overflow_hidden()
                .rounded(px(16.0))
                .border_1()
                .border_color(if theme.is_frost() {
                    crate::theme::hairline(0.14)
                } else {
                    theme.border
                })
                .bg(if theme.is_frost() {
                    theme.glass_overlay()
                } else {
                    theme.surface_raised
                })
                .shadow_lg()
                .occlude()
                .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, _, cx| {
                    match ev.keystroke.key.as_str() {
                        "escape" => this.global_search_open = false,
                        "down" if !key_destinations.is_empty() => {
                            this.global_search_active =
                                (this.global_search_active + 1) % key_destinations.len();
                        }
                        "up" if !key_destinations.is_empty() => {
                            this.global_search_active = this
                                .global_search_active
                                .checked_sub(1)
                                .unwrap_or(key_destinations.len() - 1);
                        }
                        "enter" if !key_destinations.is_empty() => {
                            this.global_search_open = false;
                            match key_destinations[active] {
                                GlobalSearchDestination::Chat(index) => {
                                    let id = this
                                        .state
                                        .read(cx)
                                        .chats
                                        .iter()
                                        .filter(|chat| !chat.archived)
                                        .filter(|chat| {
                                            key_query.is_empty()
                                                || chat
                                                    .title
                                                    .as_deref()
                                                    .unwrap_or("New chat")
                                                    .to_lowercase()
                                                    .contains(&key_query)
                                        })
                                        .nth(index)
                                        .map(|chat| chat.id.clone());
                                    if let Some(id) = id {
                                        this.open_chat(id, cx);
                                    }
                                }
                                GlobalSearchDestination::Settings(section) => {
                                    this.open_settings(section, cx)
                                }
                                GlobalSearchDestination::General(anchor) => {
                                    this.open_general(anchor, cx)
                                }
                            }
                        }
                        _ => return,
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .px(px(16.0))
                        .py(px(13.0))
                        .border_b_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            icon(icons::SEARCH)
                                .size(px(17.0))
                                .text_color(theme.text_muted),
                        )
                        .child(div().flex_1().child(input.into_any_element()))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_faint)
                                .child("ESC"),
                        ),
                )
                .child(
                    div()
                        .id("global-search-results")
                        .flex_1()
                        .overflow_y_scroll()
                        .px(px(8.0))
                        .py(px(10.0))
                        .child(popover::menu_heading(&theme, "Quick actions"))
                        .child(
                            popover::menu_row(&theme, false, "global-search-new", cx.entity_id())
                                .id("global-search-new")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.global_search_open = false;
                                    this.open_new_session(cx);
                                }))
                                .child(
                                    icon(icons::PLUS)
                                        .size(px(15.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(div().flex_1().child("New session"))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_faint)
                                        .child("Ctrl+N"),
                                ),
                        )
                        .child(
                            popover::menu_row(
                                &theme,
                                false,
                                "global-search-folder",
                                cx.entity_id(),
                            )
                            .id("global-search-folder")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.global_search_open = false;
                                this.open_project_folder_picker(cx);
                            }))
                            .child(
                                icon(icons::FOLDER)
                                    .size(px(15.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(div().flex_1().child("Open folder"))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_faint)
                                    .child("Ctrl+O"),
                            ),
                        )
                        .child(
                            div()
                                .px(px(8.0))
                                .pt(px(12.0))
                                .pb(px(5.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_faint)
                                .child("Chats"),
                        )
                        .children(chats.into_iter().enumerate().map(|(ix, (id, title))| {
                            let row_id = id.clone();
                            popover::menu_row(
                                &theme,
                                active == ix,
                                format!("global-search-chat-{id}"),
                                cx.entity_id(),
                            )
                            .id(SharedString::from(format!("global-search-chat-{id}")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.global_search_open = false;
                                this.open_chat(row_id.clone(), cx);
                            }))
                            .child(
                                icon(icons::CHAT_ROUND_LINE)
                                    .size(px(15.0))
                                    .text_color(theme.text_muted),
                            )
                            .child(div().flex_1().truncate().child(title))
                            .into_any_element()
                        })),
                );
            let settings_count = sections.len();
            if !sections.is_empty() {
                card = card.child(
                    div()
                        .px(px(8.0))
                        .pt(px(12.0))
                        .pb(px(5.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child("Settings"),
                );
                for (index, section) in sections.into_iter().enumerate() {
                    let active_index = chat_count + index;
                    card = card.child(
                        popover::menu_row(
                            &theme,
                            active == active_index,
                            format!("global-search-setting-{}", section.label()),
                            cx.entity_id(),
                        )
                        .id(SharedString::from(format!(
                            "global-search-setting-{}",
                            section.label()
                        )))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.global_search_open = false;
                            this.open_settings(section, cx);
                        }))
                        .child(
                            icon(section.nav_icon())
                                .size(px(15.0))
                                .text_color(theme.text_muted),
                        )
                        .child(div().flex_1().truncate().child(section.label())),
                    );
                }
            }
            if !anchors.is_empty() {
                card = card.child(
                    div()
                        .px(px(8.0))
                        .pt(px(12.0))
                        .pb(px(5.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child("General settings"),
                );
                for (index, anchor) in anchors.into_iter().enumerate() {
                    let active_index = chat_count + settings_count + index;
                    card = card.child(
                        popover::menu_row(
                            &theme,
                            active == active_index,
                            format!("global-search-anchor-{}", anchor.label()),
                            cx.entity_id(),
                        )
                        .id(SharedString::from(format!(
                            "global-search-anchor-{}",
                            anchor.label()
                        )))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.global_search_open = false;
                            this.open_general(anchor, cx);
                        }))
                        .child(
                            icon(SettingsSection::General.nav_icon())
                                .size(px(15.0))
                                .text_color(theme.text_muted),
                        )
                        .child(div().flex_1().truncate().child(anchor.label())),
                    );
                }
            }
            if !query.is_empty() && destinations.is_empty() {
                card = card.child(
                    div()
                        .px(px(16.0))
                        .py(px(18.0))
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child("No matching sessions or settings."),
                );
            }
            let backdrop = div()
                .absolute()
                .inset_0()
                .bg(popover::scrim_alpha(0.5))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.global_search_open = false;
                        cx.notify();
                    }),
                );
            overlays.push(
                gpui::deferred(
                    gpui::anchored()
                        .position(gpui::point(px(0.0), px(0.0)))
                        .child(
                            div()
                                .relative()
                                .occlude()
                                .w(viewport.width)
                                .h(viewport.height)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(backdrop)
                                .child(
                                    crate::frost::frosted(
                                        16.0,
                                        crate::frost::MENU_BLUR,
                                        card.into_any_element(),
                                    )
                                    .into_any_element(),
                                ),
                        ),
                )
                .priority(1)
                .into_any_element(),
            );
        }

        if let Some((chat_id, position)) = self.chat_menu.get().cloned() {
            let chat_menu_closing = self.chat_menu.closing_since();
            let rename_id = chat_id.clone();
            let archive_id = chat_id.clone();
            let pin_id = chat_id.clone();
            let delete_id = chat_id.clone();
            let pin_label = {
                let pinned = self
                    .state
                    .read(cx)
                    .chats
                    .iter()
                    .find(|c| c.id == chat_id)
                    .is_some_and(|c| c.pinned);
                if pinned { "Unpin" } else { "Pin" }
            };
            let menu =
                popover::popover_card(&theme)
                    .w(px(170.0))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.close_chat_menu(cx);
                    }))
                    .flex()
                    .flex_col()
                    .child(
                        popover::menu_row(
                            &theme,
                            false,
                            format!("chat-menu-rename-{chat_id}"),
                            cx.entity_id(),
                        )
                        .id("chat-menu-rename")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_rename_chat(rename_id.clone(), cx)
                        }))
                        .child(icon(icons::PEN).size(px(16.0)).text_color(theme.text_muted))
                        .child(SharedString::from("Rename…")),
                    )
                    .child(
                        popover::menu_row(
                            &theme,
                            false,
                            format!("chat-menu-pin-{chat_id}"),
                            cx.entity_id(),
                        )
                        .id("chat-menu-pin")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_chat_pinned(pin_id.clone(), cx)
                        }))
                        .child(icon(icons::PIN).size(px(16.0)).text_color(theme.text_muted))
                        .child(SharedString::from(pin_label)),
                    )
                    .child(
                        popover::menu_row(
                            &theme,
                            false,
                            format!("chat-menu-archive-{chat_id}"),
                            cx.entity_id(),
                        )
                        .id("chat-menu-archive")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.archive_chat(archive_id.clone(), cx)
                        }))
                        .child(
                            icon(icons::ARCHIVE_MINIMALISTIC)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Archive")),
                    )
                    .child(popover::menu_separator())
                    .child(
                        popover::menu_row(
                            &theme,
                            false,
                            format!("chat-menu-delete-{chat_id}"),
                            cx.entity_id(),
                        )
                        .id("chat-menu-delete")
                        .text_color(theme.danger)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_chat_menu(cx);
                            this.delete_confirm = Some(delete_id.clone());
                            this.delete_focus_pending = true;
                            cx.notify();
                        }))
                        .child(
                            icon(icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(16.0))
                                .text_color(theme.danger),
                        )
                        .child(SharedString::from("Delete…")),
                    )
                    .into_any_element();
            overlays.push(popover::menu_at(
                "chat-context-menu",
                position,
                menu,
                chat_menu_closing,
            ));
        }

        if let Some(dialog) = &mut self.rename_dialog {
            if std::mem::take(&mut dialog.focus_pending) {
                window.focus(&dialog.input.focus_handle(cx), cx);
            }
            let input = dialog.input.clone();
            let card = popover::dialog_card(&theme)
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        this.rename_dialog = None;
                        cx.notify();
                    }
                }))
                .child(popover::dialog_title(&theme, "Rename session"))
                .child(
                    div()
                        .mt(px(12.0))
                        .child(popover::dialog_field(input.into_any_element())),
                )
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
                                "rename-chat-cancel",
                                cx.entity_id(),
                            )
                            .id("rename-chat-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rename_dialog = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_primary(&theme, "Rename")
                                .id("rename-chat-save")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.submit_rename_chat(cx)),
                                ),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("rename-chat-dialog", viewport, card));
        }

        overlays.extend(self.render_space_overlays(viewport, window, cx));
        if let Some(import) = self.render_import_overlay(viewport, window, cx) {
            overlays.push(import);
        }
        if let Some(browser) = self.render_remote_folder_browser(viewport, window, cx) {
            overlays.push(browser);
        }

        if let Some(chat_id) = self.delete_confirm.clone() {
            if std::mem::take(&mut self.delete_focus_pending) {
                window.focus(&self.delete_focus, cx);
            }
            let title = transcript::single_line(
                &self
                    .state
                    .read(cx)
                    .chats
                    .iter()
                    .find(|c| c.id == chat_id)
                    .and_then(|c| c.title.clone())
                    .unwrap_or_else(|| "New session".into()),
            );
            let card = popover::dialog_card(&theme)
                .track_focus(&self.delete_focus)
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        this.delete_confirm = None;
                        cx.notify();
                    }
                }))
                .child(popover::dialog_title(&theme, "Delete session?"))
                .child(div().mt(px(6.0)).child(popover::dialog_body(
                    &theme,
                    format!("\u{201C}{title}\u{201D} will be permanently deleted. This can\u{2019}t be undone."),
                )))
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(&theme, "Cancel", "delete-chat-cancel", cx.entity_id())
                                .id("delete-chat-cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.delete_confirm = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            popover::btn_danger(&theme, "Delete")
                                .id("delete-chat-confirm")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_chat(chat_id.clone(), cx)
                                })),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("delete-chat-dialog", viewport, card));
        }

        if let Some(sync) = self.render_sync_overlay(viewport, window, cx) {
            overlays.push(sync);
        }
        if let Some(update) = self.render_update_modal(viewport, &theme, cx) {
            overlays.push(update);
        }
        if let Some(card) = self.render_harness_updates_card(cx) {
            overlays.push(card);
        }

        overlays
    }
}
