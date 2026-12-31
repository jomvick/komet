//! The composer: a hand-rolled multiline text input (adapted from gpui's
//! `examples/input.rs`), the compact↔expanded flip, the Send/Steer/Stop morph,
//! optimistic send with failure recovery, per-chat drafts, and the question
//! wizard that replaces the composer while a run awaits input.
//!
//! Pure decision logic (flip, auto-grow math, button morph, wizard reducer,
//! pending-input detection) lives in free functions/structs with unit tests;
//! the gpui element only feeds them measurements.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyTooltip, App, BorderStyle, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle,
    DispatchPhase, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, InteractiveElement, KeyBinding, KeyDownEvent, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, PaintQuad,
    PathPromptOptions, Pixels, Point, Role, ScrollWheelEvent, SharedString, Style,
    StyledImage as _, Subscription, Task, TextRun, TextStyle, UTF16Selection, UnderlineStyle,
    Window, WrappedLine, actions, div, fill, img, point, prelude::*, px, quad, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use komet_doc::{MessagePart, MessageRole, SessionCommandPayload, SessionMessageEntry};
use komet_proto::{
    CommandSource, FileSearchMatch, HarnessId, RunRequest, SlashCommand, UserInputAnswer,
    UserInputQuestion,
};
use komet_rpc::{RpcError, methods};

use crate::attachments::{self, StagedAttachment};
use crate::browser::ElementContext;
use crate::icons::{self, icon};
use crate::motion::{self, AnimationExt as _};
use crate::pickers::Pickers;
use crate::state::{AppState, Indicator, QueuedSend};
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Constants + pure decision logic
// ---------------------------------------------------------------------------

/// Expanded-mode textarea vertical padding used by intrinsic-height math.
pub const TEXTAREA_PAD_V: f32 = 14.0;
pub const TEXTAREA_MIN: f32 = 54.0;
pub const TEXTAREA_MAX: f32 = 240.0;
pub const ACTIONS_ROW_HEIGHT: f32 = 40.0;
pub const PILL_BORDER_V: f32 = 2.0;
pub const COMPOSER_MIN_HEIGHT: f32 = TEXTAREA_MIN + ACTIONS_ROW_HEIGHT + PILL_BORDER_V;
pub const COMPOSER_MAX_HEIGHT: f32 = TEXTAREA_MAX + ACTIONS_ROW_HEIGHT + PILL_BORDER_V;
pub const COMPACT_TOTAL_HEIGHT: f32 = 45.0;
/// Below this pill input width the composer always expands.
pub const MIN_COMPACT_INPUT_WIDTH: f32 = 200.0;
/// Input text metrics: `text-[13.5px] leading-relaxed`.
pub const INPUT_LINE_HEIGHT: f32 = 21.0;
pub const INPUT_TEXT_SIZE: f32 = 13.5;
/// Single-select questions auto-advance after this long.
pub const AUTO_ADVANCE_MS: u64 = 220;
/// Drag-selection autoscroll runs at the display-friendly 60fps cadence.
pub const DRAG_SCROLL_FRAME_MS: u64 = 16;

/// Hysteresis slack for the expanded→compact flip: once expanded, the composer
/// only collapses when the text is comfortably narrower than the compact
/// capacity — expanding and collapsing share no boundary, so a width right at
/// the flip threshold can't oscillate between the two layouts.
pub const COLLAPSE_HYSTERESIS: f32 = 32.0;
/// During an interactive window resize the current mode is frozen until the
/// measured widths have been stable this long.
pub const RESIZE_SETTLE_MS: u64 = 150;

/// Compact↔expanded flip with hysteresis. `capacity` is the *compact-mode*
/// input capacity (a layout-stable width: measured while compact, tracked by
/// container-width deltas while expanded — never the post-flip measured width,
/// which differs per mode and would feed back into the decision):
/// - a newline always expands;
/// - while `resizing`, the current mode is kept (no flip until sizes settle);
/// - a too-narrow pill (`capacity < MIN_COMPACT_INPUT_WIDTH`) always expands;
/// - compact expands only when `text_width > capacity`; expanded collapses
///   only when `text_width < capacity - COLLAPSE_HYSTERESIS`.
pub fn composer_flip(
    expanded: bool,
    text_width: f32,
    capacity: f32,
    has_newline: bool,
    resizing: bool,
) -> bool {
    if has_newline {
        return true;
    }
    if resizing {
        return expanded;
    }
    if capacity < MIN_COMPACT_INPUT_WIDTH {
        return true;
    }
    if expanded {
        text_width >= capacity - COLLAPSE_HYSTERESIS
    } else {
        text_width > capacity
    }
}

/// Caret blink half-period (standard textarea cadence: ~500ms on / 500ms off).
pub const CARET_BLINK_MS: u64 = 500;

/// Caret blink phase for a time since the last keystroke/caret move: solid
/// through the first half-period (typing bursts never blink — each keystroke
/// resets the phase), then alternating.
pub fn caret_visible(ms_since_activity: u64) -> bool {
    (ms_since_activity / CARET_BLINK_MS).is_multiple_of(2)
}

fn insert_dictation_text(text: &str, cursor: usize, recognized: &str) -> String {
    let recognized = recognized.trim();
    if recognized.is_empty() {
        return text.to_owned();
    }

    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let (before, after) = text.split_at(cursor);
    let needs_prefix_space = before
        .chars()
        .next_back()
        .is_some_and(|ch| !ch.is_whitespace());
    let needs_suffix_space = after.chars().next().is_some_and(|ch| !ch.is_whitespace());
    format!(
        "{before}{}{recognized}{}{after}",
        if needs_prefix_space { " " } else { "" },
        if needs_suffix_space { " " } else { "" },
    )
}

/// Auto-grow: content height for a wrapped-line count.
pub fn input_content_height(wrapped_lines: usize) -> f32 {
    wrapped_lines.max(1) as f32 * INPUT_LINE_HEIGHT
}

/// Total expanded composer height (border-box) for a content height: the
/// textarea box clamps to 54–240px, then the 40px actions row and 2px border
/// ride on top. Range 96–282.
pub fn composer_total_height(content_height: f32) -> f32 {
    (content_height + TEXTAREA_PAD_V).clamp(TEXTAREA_MIN, TEXTAREA_MAX)
        + ACTIONS_ROW_HEIGHT
        + PILL_BORDER_V
}

fn input_max_scroll(content_height: f32, viewport_height: f32) -> f32 {
    (content_height - viewport_height).max(0.0)
}

/// Apply GPUI's wheel delta to a top-origin input offset. Positive deltas mean
/// scrolling toward the start, matching gpui's built-in list/div behavior.
fn input_scroll_offset(
    current: f32,
    delta_y: f32,
    content_height: f32,
    viewport_height: f32,
) -> f32 {
    (current - delta_y).clamp(0.0, input_max_scroll(content_height, viewport_height))
}

/// Minimally adjust the viewport so the caret row is fully visible.
fn input_scroll_offset_for_cursor(
    current: f32,
    cursor_top: f32,
    cursor_height: f32,
    content_height: f32,
    viewport_height: f32,
) -> f32 {
    let mut next = current;
    if cursor_top < next {
        next = cursor_top;
    } else if cursor_top + cursor_height > next + viewport_height {
        next = cursor_top + cursor_height - viewport_height;
    }
    next.clamp(0.0, input_max_scroll(content_height, viewport_height))
}

/// Per-frame drag-selection scroll. Distance increases speed, capped at one
/// text row per frame so crossing the input boundary never causes a jump.
fn input_drag_scroll_delta(
    pointer_y: f32,
    viewport_top: f32,
    viewport_bottom: f32,
    line_height: f32,
) -> f32 {
    let distance = if pointer_y < viewport_top {
        pointer_y - viewport_top
    } else if pointer_y > viewport_bottom {
        pointer_y - viewport_bottom
    } else {
        return 0.0;
    };
    distance.signum() * (distance.abs() * 0.2).clamp(1.0, line_height)
}

/// Staged-attachment strip metrics (komet attachment-ui.tsx AttachmentStrip:
/// `flex flex-wrap gap-2 px-4 pt-3`, `size-14` thumbs).
pub const STRIP_THUMB: f32 = 56.0;
pub const STRIP_GAP: f32 = 8.0;
pub const STRIP_PAD_TOP: f32 = 12.0;
pub const STRIP_PAD_X: f32 = 16.0;

/// Pastilles « Add element » : plus petites que les vignettes de fichiers.
const ELEMENT_CHIP_H: f32 = 26.0;
const ELEMENT_CHIP_GAP: f32 = 6.0;
const ELEMENT_CHIP_MAX_W: f32 = 280.0;

/// Libellé de la pastille : `tag · sélecteur|texte|titre` (tronqué à 48 car.).
fn element_chip_label(element: &ElementContext) -> String {
    let tag = if element.tag.is_empty() {
        "element"
    } else {
        element.tag.as_str()
    };
    let detail = if !element.selector.is_empty() {
        element.selector.clone()
    } else if !element.text.is_empty() {
        element.text.clone()
    } else {
        element.title.clone()
    };
    let detail: String = detail.chars().take(48).collect();
    if detail.is_empty() {
        tag.to_string()
    } else {
        format!("{tag} · {detail}")
    }
}

/// Largeur estimée d'une pastille (car. × ~7 px + icône/×/insets) — sert
/// uniquement au calcul de hauteur du strip, jamais au layout réel.
fn element_chip_width(element: &ElementContext) -> f32 {
    (element_chip_label(element).chars().count() as f32 * 7.0 + 52.0)
        .clamp(96.0, ELEMENT_CHIP_MAX_W)
}

/// Hauteur ajoutée par le strip de pastilles d'éléments (0 si vide) — même
/// recette wrap que [`attachment_strip_height`] mais sur des pastilles de
/// largeur variable estimée.
pub fn element_strip_height(elements: &[ElementContext], inner_width: f32) -> f32 {
    if elements.is_empty() {
        return 0.0;
    }
    let usable = (inner_width - 2.0 * STRIP_PAD_X).max(ELEMENT_CHIP_MAX_W);
    let mut rows = 1usize;
    let mut row_width = 0.0f32;
    for element in elements {
        let width = element_chip_width(element);
        if row_width > 0.0 && row_width + ELEMENT_CHIP_GAP + width > usable {
            rows += 1;
            row_width = width;
        } else {
            row_width += if row_width > 0.0 {
                ELEMENT_CHIP_GAP
            } else {
                0.0
            } + width;
        }
    }
    STRIP_PAD_TOP + rows as f32 * ELEMENT_CHIP_H + (rows - 1) as f32 * ELEMENT_CHIP_GAP
}

/// Height the wrap strip adds to the pill for `count` staged thumbnails at an
/// `inner_width` pill content width (0 when empty). Mirrors flex-wrap: as many
/// 56px thumbs per row as fit with 8px gaps inside the 16px side insets.
pub fn attachment_strip_height(count: usize, inner_width: f32) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let usable = (inner_width - 2.0 * STRIP_PAD_X).max(STRIP_THUMB);
    let per_row = (((usable + STRIP_GAP) / (STRIP_THUMB + STRIP_GAP)).floor() as usize).max(1);
    let rows = count.div_ceil(per_row);
    STRIP_PAD_TOP + rows as f32 * STRIP_THUMB + (rows - 1) as f32 * STRIP_GAP
}

/// Compact↔expanded flip morph (round 9): the flip used to snap between the
/// two pill layouts. The original has no height transition (its shell carries
/// only `transition-colors`), so this is a native nicety: ONE committed flip
/// starts exactly one 180ms ease-out morph ([`motion::COLLAPSE`], the same
/// manual-drive pattern as shell.rs `WidthTween` — never `with_animation`,
/// whose element-id keying replays tweens on remount, round-6 §1–3).
///
/// The morph animates the pill's COMMITTED height: the flip commits its final
/// layout immediately (the input entity never remounts — the caret survives,
/// exactly as before) while the pill clips toward the live target. The pill's
/// bottom edge is stationary on screen, so the controls stay pinned to it
/// (constant screen-y; see the anchoring helpers below) and only the text
/// glides with the sweeping top edge. [`composer_flip`]'s hysteresis already
/// guarantees no oscillation at the boundary, and [`flip_morph_step`] never
/// restarts a morph while the committed mode holds. Reduced motion snaps: no
/// morph is ever created.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlipMorph {
    /// Rendered height when the flip committed — the animation's start point.
    pub from: f32,
    /// Commit time in ms on the caller's monotonic clock.
    pub start_ms: f32,
}

impl FlipMorph {
    /// Raw timeline position 0..1 over [`motion::COLLAPSE`]'s 180ms.
    fn raw(&self, now_ms: f32) -> f32 {
        let total = motion::COLLAPSE.total().as_secs_f32() * 1000.0;
        ((now_ms - self.start_ms) / total).clamp(0.0, 1.0)
    }

    /// Eased progress 0..1 (ease-out) — also drives the actions fade.
    pub fn progress(&self, now_ms: f32) -> f32 {
        motion::COLLAPSE.progress(self.raw(now_ms))
    }

    pub fn done(&self, now_ms: f32) -> bool {
        self.raw(now_ms) >= 1.0
    }

    /// Committed-height evaluation: eased lerp from the flip-time height to
    /// the LIVE target (auto-grow may move the target mid-morph — the morph
    /// tracks it instead of finishing on a stale height).
    pub fn height(&self, target: f32, now_ms: f32) -> f32 {
        motion::lerp(self.from, target, self.progress(now_ms))
    }
}

// -- morph anchoring (round-9 follow-up) ------------------------------------
// The pill sits at the BOTTOM of the shell column: growing it moves its TOP
// edge; the bottom edge is stationary on screen. The first morph cut anchored
// the pill's inner content to the top, so the actions/cluster (laid out at
// the inner bottom) rode the animating height up and down. The controls are
// therefore pinned to the stationary bottom edge (absolute bottom row when
// expanded, a bottom-justified row when compact) and only the TEXT glides
// with the sweeping top edge. The helpers below are the pure math.

/// Send/attach center sits 27px above the pill's outer bottom in expanded
/// mode (`pb-2.5` 10 + half the 32px content zone + 1px hairline) but 24.5px
/// in compact (centered in the 47px row) — an inherent 2.5px delta between
/// the two SOURCE geometries. The morph glides it instead of snapping.
pub const CLUSTER_Y_DELTA: f32 = 2.5;

/// The cluster's INTERNAL spacing is mode-independent in the source — it is
/// ONE element (`clusterRef`: `gap-1` chips + `ml-1` attach) reused by both
/// layouts, so inter-button distances never change across the flip (round 9:
/// branch-specific gaps read as a horizontal compression pulse mid-morph).
/// Only the wrapper's right inset differs: `pr-2` (8) compact vs `px-3` (12)
/// expanded — a whole-cluster 4px shift that glides with the morph.
pub const CLUSTER_X_DELTA: f32 = 4.0;

/// The right inset for the in-flight morph: eases from the OLD mode's resting
/// inset to the committed mode's (compact 8 ↔ expanded 12) — pairwise button
/// distances stay constant; the cluster glides as one.
pub fn morph_cluster_inset(expanded: bool, progress: f32) -> f32 {
    let (from, to) = if expanded {
        (8.0, 8.0 + CLUSTER_X_DELTA)
    } else {
        (8.0 + CLUSTER_X_DELTA, 8.0)
    };
    motion::lerp(from, to, progress)
}

/// Expanded text top padding across the morph: starts at the compact resting
/// inset (12 ≈ `py-3`) and eases to `pt-4` (16) — the first line glides with
/// the rising top edge instead of jumping at the commit.
pub fn morph_text_pad(progress: f32) -> f32 {
    motion::lerp(9.0, 11.0, progress)
}

/// Collapse-morph text glide: the committed compact row is bottom-anchored
/// (text resting top = 36px above the pill's outer bottom: 49 − 1 hairline −
/// 12 centering inset), while at the commit instant the text sat 17px below
/// the expanded pill's top (1 hairline + 16 `pt-4`) — i.e. `from − 17` above
/// the bottom. The decaying relative offset walks it down smoothly.
pub fn collapse_text_glide(from: f32, progress: f32) -> f32 {
    (from - 53.0).max(0.0) * (1.0 - progress)
}

/// The decaying [`CLUSTER_Y_DELTA`] offset for the in-flight morph.
/// The whole control cluster — chips AND attach/send — rides the stationary
/// bottom anchor at FULL alpha throughout (round-9 follow-up: any fade on the
/// picker chips read as flicker; their screen position is near-stationary
/// across the flip, so nothing needs to be hidden).
pub fn morph_cluster_dy(progress: f32) -> f32 {
    CLUSTER_Y_DELTA * (1.0 - progress)
}

/// Session/route changes SNAP the composer (same rule as the header inset
/// tween, round 6: route swaps remount in the original — zero motion). The
/// nav-driven flip doesn't commit on the first render after a switch (the
/// draft swap has to be laid out and re-measured first), so a plain reset at
/// the nav instant leaks: `last_rendered_height` is repopulated before the
/// flip lands and the session change morphs 49↔124. Instead, every flip
/// committed within this wall-clock window of a navigation snaps. User-driven
/// flips need typing and can't land this fast after a switch.
pub const ROUTE_SNAP_MS: u64 = 250;

/// Advance the flip morph across one render pass. While the committed mode
/// holds, the morph is kept (a finished one clears) — same-mode renders can
/// NEVER restart the animation. A committed mode change starts one morph from
/// the last rendered height, which mid-flight is the CURRENT animated height,
/// so a reverse flip hands off seamlessly instead of popping to an endpoint.
/// Reduced motion (or a first paint with no measured height yet) snaps, and
/// `route_snap` (a session/route change within [`ROUTE_SNAP_MS`]) both blocks
/// arming AND kills anything in flight — navigation never animates the pill.
pub fn flip_morph_step(
    morph: Option<FlipMorph>,
    mode_changed: bool,
    last_height: f32,
    now_ms: f32,
    reduced_motion: bool,
    route_snap: bool,
) -> Option<FlipMorph> {
    if route_snap {
        return None;
    }
    if !mode_changed {
        return morph.filter(|m| !m.done(now_ms));
    }
    if reduced_motion || last_height <= 0.0 {
        return None;
    }
    Some(FlipMorph {
        from: last_height,
        start_ms: now_ms,
    })
}

/// Manual-drive tween for the dictation button → recording-bar morph
/// (openbot `.voice-morph`: 600ms elastic open on `--voice-morph-ease`,
/// 360ms `--openbot-ease-out` close). `from` is the progress at flip time so
/// mid-flight reversals hand off without a jump; reduced motion never arms
/// (the flip helpers snap `voice_bar_t` instead).
#[derive(Debug, Clone, Copy, PartialEq)]
struct VoiceMorph {
    from: f32,
    start: Instant,
    opening: bool,
}

impl VoiceMorph {
    /// Progress 0..1 toward the target (1 = open, 0 = closed); may overshoot
    /// past 1.0 while opening (the elastic settle). `None` once finished.
    fn progress(&self, now: Instant) -> Option<f32> {
        let (duration, ease): (Duration, fn(f32) -> f32) = if self.opening {
            (
                Duration::from_millis(motion::VOICE_MORPH_MS),
                motion::voice_morph_ease,
            )
        } else {
            (Duration::from_millis(motion::VOICE_MORPH_EXIT_MS), |x| {
                motion::EASE_OPENBOT.eval(x)
            })
        };
        let raw = (now.saturating_duration_since(self.start).as_secs_f32()
            / duration.as_secs_f32())
        .clamp(0.0, 1.0);
        if raw >= 1.0 {
            return None;
        }
        let eased = ease(raw);
        Some(if self.opening {
            self.from + (1.0 - self.from) * eased
        } else {
            self.from * (1.0 - eased)
        })
    }

    fn value(&self, now: Instant) -> f32 {
        self.progress(now)
            .unwrap_or(if self.opening { 1.0 } else { 0.0 })
    }

    fn done(&self, now: Instant) -> bool {
        self.progress(now).is_none()
    }
}

/// What the send button is right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendButtonMode {
    /// No live run: plain send.
    Send,
    /// Live steerable run with text typed: "Send (steers the current run)".
    Steer,
    /// Live run, nothing typed: red stop square.
    Stop,
    /// Live non-steerable run with text typed: prompt goes into the local queue.
    Queue,
}

pub fn send_button_mode(run_live: bool, has_text: bool, can_steer: bool) -> SendButtonMode {
    match (run_live, has_text, can_steer) {
        (false, _, _) => SendButtonMode::Send,
        (true, true, true) => SendButtonMode::Steer,
        (true, true, false) => SendButtonMode::Queue,
        (true, false, _) => SendButtonMode::Stop,
    }
}

fn append_action_prompt(current: &str, prompt: String) -> String {
    if current.trim().is_empty() {
        prompt
    } else {
        format!("{}\n\n{prompt}", current.trim_end())
    }
}

fn append_transcript_quote(current: &str, quoted: &str) -> String {
    let quote = quoted
        .split('\n')
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    append_action_prompt(current, format!("Shared from transcript:\n{quote}\n\n"))
}

/// Start a state reason with a capital: the block reasons are lowercase status
/// vocabulary (`reconnecting (2, 2.5s)`), the notice that quotes one is prose.
fn capitalized(reason: &str) -> String {
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Notices that report a link you can wait out rather than an action that
/// failed — those wash amber, not red. The strings come from
/// `AppState::send_block_reason` plus the composer's held-send lines.
fn is_link_hold_notice(message: &str) -> bool {
    if message == "Engine not connected" {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    [
        "connecting",
        "reconnecting",
        "engine unreachable",
        "link degraded",
        "queued",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// The tinted `Notice` row (komet composer.tsx): `flex items-start gap-2
/// rounded-xl border px-3 py-2 text-[12px] leading-snug` with a 14px
/// DangerTriangle — a subtle tinted wash, not a bare red stroke. Shared by the
/// dismissible failure line and the (non-dismissible) outbox hint.
fn notice_row(message: SharedString, offline: bool, theme: &Theme) -> gpui::Div {
    let accent = if offline { theme.warning } else { theme.danger };
    let text_c = if offline {
        theme.warning_muted
    } else {
        theme.danger_muted
    };
    let text_c = text_c.opacity(0.9);
    div()
        .mx(px(4.0))
        .mt(px(6.0))
        .flex()
        .items_start()
        .gap(px(8.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(accent.opacity(0.16))
        .bg(accent.opacity(0.05))
        .px(px(12.0))
        .py(px(8.0))
        .text_size(px(12.0))
        .line_height(px(16.0))
        .text_color(text_c)
        .child(
            icon(icons::DANGER_TRIANGLE)
                .size(px(14.0))
                .mt(px(2.0))
                .text_color(text_c),
        )
        .child(div().min_w_0().child(message))
}

/// The outbox line: how many messages are parked, plus why the newest one is
/// waiting — the reason stored with the entry, so the hint tracks the link.
/// Pure, so the composer's contract is testable without a window.
fn queued_sends_notice<'a>(
    queued: impl IntoIterator<Item = &'a QueuedSend>,
) -> Option<SharedString> {
    let mut count = 0;
    let mut last = None;
    for entry in queued {
        count += 1;
        last = Some(entry);
    }
    let last = last?;
    let reason = if last.reason.trim().is_empty() {
        "engine unreachable"
    } else {
        last.reason.as_str()
    };
    Some(SharedString::from(format!("Queued {count} — {reason}")))
}

/// Whether the composer can still act on a request left on `status` in the
/// assistant entry at `entry_order`. A streaming entry is live; a turn that
/// finished with the request unanswered is history. A run reaped under its
/// request (aborted, or no stamped status at all) stays answerable — the
/// engine delivers the answer as a resumed turn — unless a newer assistant
/// entry already moved on, exactly as the last-entry read did before.
fn request_actionable(
    status: Option<komet_doc::MessageStatus>,
    entry_order: usize,
    last_assistant: Option<usize>,
) -> bool {
    match status {
        Some(komet_doc::MessageStatus::Streaming) => true,
        Some(komet_doc::MessageStatus::Complete) => false,
        _ => Some(entry_order) == last_assistant,
    }
}

/// Every unanswered input, in document order.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingInputRequest {
    pub entry_id: String,
    pub order: usize,
    pub request_id: String,
    pub questions: Vec<UserInputQuestion>,
    pub actionable: bool,
}

pub fn pending_input_requests(transcript: &[SessionMessageEntry]) -> Vec<PendingInputRequest> {
    let last_assistant = transcript
        .iter()
        .rposition(|entry| entry.role == MessageRole::Assistant);
    transcript
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.role == MessageRole::Assistant)
        .flat_map(move |(entry_order, entry)| {
            entry
                .parts
                .iter()
                .enumerate()
                .filter_map(move |(part_order, part)| match part {
                    MessagePart::Input {
                        request_id,
                        questions,
                        resolved: false,
                        ..
                    } => Some(PendingInputRequest {
                        entry_id: entry.id.clone(),
                        order: entry_order.saturating_mul(1_000_000) + part_order,
                        request_id: request_id.clone(),
                        questions: questions.clone(),
                        actionable: request_actionable(entry.status, entry_order, last_assistant),
                    }),
                    _ => None,
                })
        })
        .collect()
}

/// The oldest currently actionable question gets the composer dock. Later
/// questions remain queued and become active after this one is answered.
pub fn pending_input_request(
    transcript: &[SessionMessageEntry],
) -> Option<(String, Vec<UserInputQuestion>)> {
    pending_input_request_excluding(transcript, &HashSet::new())
}

/// Like [`pending_input_request`], but skips requests already answered on this
/// device: an optimistic answer must not hold the queue behind it while the
/// doc frame catches up. Once the frame marks it resolved the request drops out
/// of [`pending_input_requests`] on its own.
pub fn pending_input_request_excluding(
    transcript: &[SessionMessageEntry],
    answered: &HashSet<String>,
) -> Option<(String, Vec<UserInputQuestion>)> {
    pending_input_requests(transcript)
        .into_iter()
        .find(|request| request.actionable && !answered.contains(&request.request_id))
        .map(|request| (request.request_id, request.questions))
}

/// An unanswered permission, with its owning entry and deterministic doc order.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingPermissionRequest {
    pub entry_id: String,
    pub order: usize,
    pub request_id: String,
    pub kind: komet_proto::PermissionKind,
    pub summary: String,
    pub choices: Vec<komet_proto::PermissionChoice>,
    pub actions: Vec<komet_proto::AgentPermissionAction>,
    /// Epoch-ms deadline of the engine watchdog that auto-denies this request
    /// when unanswered; `None` when no watchdog is armed (or the doc predates
    /// the field).
    pub expires_at: Option<i64>,
    pub actionable: bool,
}

pub fn pending_permission_requests(
    transcript: &[SessionMessageEntry],
) -> Vec<PendingPermissionRequest> {
    let last_assistant = transcript
        .iter()
        .rposition(|entry| entry.role == MessageRole::Assistant);
    transcript
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.role == MessageRole::Assistant)
        .flat_map(move |(entry_order, entry)| {
            entry
                .parts
                .iter()
                .enumerate()
                .filter_map(move |(part_order, part)| match part {
                    MessagePart::Permission {
                        request_id,
                        permission_kind,
                        summary,
                        choices,
                        actions,
                        resolved: false,
                        expires_at,
                        ..
                    } => Some(PendingPermissionRequest {
                        entry_id: entry.id.clone(),
                        order: entry_order.saturating_mul(1_000_000) + part_order,
                        request_id: request_id.clone(),
                        kind: permission_kind.clone(),
                        summary: summary.clone(),
                        choices: choices.clone(),
                        actions: actions.clone(),
                        expires_at: *expires_at,
                        actionable: request_actionable(entry.status, entry_order, last_assistant),
                    }),
                    _ => None,
                })
        })
        .collect()
}

/// The oldest currently actionable permission is served by the composer gate.
pub fn pending_permission_request(
    transcript: &[SessionMessageEntry],
) -> Option<PendingPermissionRequest> {
    pending_permission_requests(transcript)
        .into_iter()
        .find(|request| request.actionable)
}

/// Which control a global "jump to the next request" should focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTarget {
    Question,
    Permission,
}

/// The oldest actionable request across questions and permissions, in doc
/// order. `mod-shift-q` targets this: the keyboard must reach a pending
/// question or approval without hunting for it, and answered-on-this-device
/// requests must not hold the jump.
pub fn next_actionable_request(
    transcript: &[SessionMessageEntry],
    answered: &HashSet<String>,
) -> Option<(String, RequestTarget)> {
    let questions = pending_input_requests(transcript)
        .into_iter()
        .filter(|request| request.actionable && !answered.contains(&request.request_id))
        .map(|request| (request.order, request.entry_id, RequestTarget::Question));
    let permissions = pending_permission_requests(transcript)
        .into_iter()
        .filter(|request| request.actionable && !answered.contains(&request.request_id))
        .map(|request| (request.order, request.entry_id, RequestTarget::Permission));
    questions
        .chain(permissions)
        .min_by_key(|(order, _, _)| *order)
        .map(|(_, entry_id, target)| (entry_id, target))
}

/// What a keypress means on the approval card. Pure so the contract is
/// testable: Escape never decides, and Enter never implies an always-allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKey {
    /// 1-9, index into the rendered actions.
    Choose(usize),
    /// Tab / Shift-Tab move the highlighted action.
    Next,
    Prev,
    /// Enter: the plain Allow (or the highlighted action), never an
    /// `AllowAlways` the user did not pick.
    Primary,
    /// Escape hands the keyboard back to the stop window; it never decides.
    ArmStop,
    Ignore,
}

pub fn permission_key(key: &str) -> PermissionKey {
    if let Ok(digit) = key.parse::<usize>() {
        return if (1..=9).contains(&digit) {
            PermissionKey::Choose(digit - 1)
        } else {
            PermissionKey::Ignore
        };
    }
    match key {
        "enter" => PermissionKey::Primary,
        "tab" => PermissionKey::Next,
        "shift-tab" | "backtab" => PermissionKey::Prev,
        "escape" => PermissionKey::ArmStop,
        _ => PermissionKey::Ignore,
    }
}

/// Index of the plain `Allow` among the card's actions. `None` when the only
/// allow is `AllowAlways`: Enter must not widen a permission, so that choice
/// stays an explicit click or digit.
pub fn primary_permission_index(choices: &[komet_proto::PermissionChoice]) -> Option<usize> {
    choices
        .iter()
        .position(|choice| matches!(choice, komet_proto::PermissionChoice::Allow))
}

/// Remove one queued prompt. `false` when the index is gone (the queue drained
/// between paint and click), so a stale click never drops someone else's prompt.
fn cancel_queued<T>(queue: &mut VecDeque<T>, index: usize) -> bool {
    if index >= queue.len() {
        return false;
    }
    queue.remove(index);
    true
}

/// The queue banner's label. `None` (no banner) when nothing is queued.
fn prompt_queue_summary(len: usize) -> Option<SharedString> {
    match len {
        0 => None,
        1 => Some(SharedString::from("1 prompt queued")),
        n => Some(SharedString::from(format!("{n} prompts queued"))),
    }
}

/// How many command / path lines the permission card keeps visible. A
/// `gh issue create` body (or any multi-line argv) used to paint past the
/// card — GPUI `max_h` + `overflow_hidden` does not clip unbounded text.
const PERMISSION_DETAIL_MAX_LINES: usize = 6;

fn permission_detail_lines(detail: &str) -> (Vec<SharedString>, usize) {
    let mut lines: Vec<SharedString> = detail
        .lines()
        .map(|line| SharedString::from(line.to_string()))
        .collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() && !detail.is_empty() {
        lines.push(SharedString::from(detail.to_string()));
    }
    let truncated_by = lines.len().saturating_sub(PERMISSION_DETAIL_MAX_LINES);
    lines.truncate(PERMISSION_DETAIL_MAX_LINES);
    (lines, truncated_by)
}

/// Human countdown to the host watchdog's auto-deny, e.g. `Auto-denies in
/// 9:58`. `None` when no watchdog is armed for this request; once the
/// deadline has passed it says `Auto-denying…` while the engine's Deny is
/// already in flight — the card must never look like it will wait forever.
pub fn permission_countdown_label(now_ms: i64, expires_at: Option<i64>) -> Option<SharedString> {
    let remaining_ms = expires_at?.saturating_sub(now_ms);
    if remaining_ms <= 0 {
        return Some(SharedString::from("Auto-denying…"));
    }
    let seconds = (remaining_ms + 999) / 1_000;
    Some(SharedString::from(format!(
        "Auto-denies in {}:{:02}",
        seconds / 60,
        seconds % 60
    )))
}

pub fn permission_request_resolved(transcript: &[SessionMessageEntry], request_id: &str) -> bool {
    transcript.iter().any(|entry| {
        entry.parts.iter().any(|part| {
            matches!(part, MessagePart::Permission { request_id: rid, resolved: true, .. } if rid == request_id)
        })
    })
}

/// Whether the transcript shows `request_id` explicitly resolved (here or on
/// another device) — the wizard latch's release condition.
pub fn input_request_resolved(transcript: &[SessionMessageEntry], request_id: &str) -> bool {
    transcript.iter().any(|entry| {
        entry.parts.iter().any(|part| {
            matches!(
                part,
                MessagePart::Input {
                    request_id: rid,
                    resolved: true,
                    ..
                } if rid == request_id
            )
        })
    })
}

// ---------------------------------------------------------------------------
// Question wizard (pure reducer)
// ---------------------------------------------------------------------------

/// Reducer outcome of a wizard interaction.
#[derive(Debug, Clone, PartialEq)]
pub enum WizardStep {
    Stay,
    /// Single-select landed — advance after [`AUTO_ADVANCE_MS`].
    AutoAdvance,
    /// All pages answered — submit these answers.
    Done(Vec<UserInputAnswer>),
}

/// Paged question state ("1/3"): single-select auto-advances, multi-select and
/// typed answers advance explicitly, number keys 1-9 select, Back pages back.
#[derive(Debug, Clone)]
pub struct Wizard {
    pub request_id: String,
    pub questions: Vec<UserInputQuestion>,
    pub page: usize,
    picked: Vec<Vec<usize>>,
    typed: Vec<String>,
}

impl Wizard {
    pub fn new(request_id: String, questions: Vec<UserInputQuestion>) -> Self {
        let n = questions.len();
        Self {
            request_id,
            questions,
            page: 0,
            picked: vec![Vec::new(); n],
            typed: vec![String::new(); n],
        }
    }

    pub fn counter(&self) -> String {
        format!("{}/{}", self.page + 1, self.questions.len().max(1))
    }

    pub fn current(&self) -> Option<&UserInputQuestion> {
        self.questions.get(self.page)
    }

    pub fn is_picked(&self, option_ix: usize) -> bool {
        self.picked
            .get(self.page)
            .is_some_and(|p| p.contains(&option_ix))
    }

    /// Whether the current page has any picked option.
    pub fn page_has_pick(&self) -> bool {
        self.picked.get(self.page).is_some_and(|p| !p.is_empty())
    }

    /// Click/tap an option.
    pub fn select(&mut self, option_ix: usize) -> WizardStep {
        let Some(question) = self.questions.get(self.page) else {
            return WizardStep::Stay;
        };
        if option_ix >= question.options.len() {
            return WizardStep::Stay;
        }
        let multi = question.multi_select;
        let Some(picked) = self.picked.get_mut(self.page) else {
            return WizardStep::Stay;
        };
        if multi {
            match picked.iter().position(|&p| p == option_ix) {
                Some(at) => {
                    picked.remove(at);
                }
                None => picked.push(option_ix),
            }
            WizardStep::Stay
        } else {
            *picked = vec![option_ix];
            WizardStep::AutoAdvance
        }
    }

    /// Number key 1-9.
    pub fn press_number(&mut self, number: usize) -> WizardStep {
        if number == 0 {
            return WizardStep::Stay;
        }
        self.select(number - 1)
    }

    pub fn set_typed(&mut self, text: String) {
        if let Some(slot) = self.typed.get_mut(self.page) {
            *slot = text;
        }
    }

    /// Explicit submit / auto-advance landing.
    pub fn advance(&mut self) -> WizardStep {
        if self.page + 1 < self.questions.len() {
            self.page += 1;
            WizardStep::Stay
        } else {
            WizardStep::Done(self.answers())
        }
    }

    /// Page back; false when already on the first page.
    pub fn back(&mut self) -> bool {
        if self.page > 0 {
            self.page -= 1;
            true
        } else {
            false
        }
    }

    /// The typed override held for the visible page — the dock's free-text
    /// field is re-bound to it whenever the page changes.
    pub fn typed(&self) -> &str {
        self.typed.get(self.page).map(String::as_str).unwrap_or("")
    }

    /// Whether the visible question takes an answer the host did not offer
    /// (the "Other" field). A question that only allows its own options never
    /// shows — nor accepts — free text.
    pub fn allows_free_text(&self) -> bool {
        self.current().is_some_and(|q| q.allow_free_text)
    }

    /// Answers per question: free text overrides picked labels, but only where
    /// the host allows free text in the first place.
    pub fn answers(&self) -> Vec<UserInputAnswer> {
        self.questions
            .iter()
            .enumerate()
            .map(|(ix, q)| {
                let typed = if q.allow_free_text {
                    self.typed.get(ix).map(|s| s.trim()).unwrap_or("")
                } else {
                    ""
                };
                let labels = if !typed.is_empty() {
                    vec![typed.to_string()]
                } else {
                    self.picked
                        .get(ix)
                        .map(|picked| {
                            picked
                                .iter()
                                .filter_map(|&p| q.options.get(p).cloned())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                UserInputAnswer {
                    question_id: q.id.clone(),
                    labels,
                    free_text: (!typed.is_empty()).then(|| typed.to_string()),
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Multiline text input (adapted from gpui examples/input.rs)
// ---------------------------------------------------------------------------

actions!(
    composer,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        Copy,
        Cut,
        Paste,
        Newline,
        Submit,
        Undo,
        Redo,
        MentionTab,
        MentionEscape,
    ]
);

/// How long a run of single-character edits keeps merging into one undo step.
/// A pause longer than this starts a fresh step, so undo rewinds in the
/// bursts the user actually typed rather than one character at a time.
const UNDO_COALESCE: Duration = Duration::from_millis(700);

/// Cap on retained undo steps — a long-lived composer must not grow forever.
const UNDO_LIMIT: usize = 200;

/// The literal `@` a chip displays before its file name. Projected as TEXT so
/// it shapes, wraps, and hit-tests with the label — the earlier SVG icons
/// painted into a reserved whitespace slot never sat right at text size
/// (user report). Chips read as inline code: `@name` in the mono font over
/// the code wash.
const MENTION_PREFIX: char = '@';
const MENTION_TOOLTIP_DELAY: Duration = Duration::from_millis(420);
const MENTION_TOOLTIP_HEIGHT: f32 = 24.0;
const MENTION_SIDE_PAD: &str = "\u{00A0}";
/// A private URI scheme keeps file mentions distinguishable from ordinary
/// Markdown links pasted into the composer.
const FILE_MENTION_SCHEME: &str = "komet-file:";

/// A restorable point in the input's history: text plus where the caret and
/// selection sat when the edit landed.
#[derive(Clone)]
struct EditSnapshot {
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

/// A strict, local-only Markdown representation of a file mention. The
/// underlying prompt always contains this form; the editor projects it to a
/// chip for display without leaking a second data model into submission.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileMentionLink {
    range: Range<usize>,
    basename: String,
    path: String,
    is_dir: bool,
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn percent_decode_path(encoded: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(encoded.len());
    let raw = encoded.as_bytes();
    let mut at = 0;
    while at < raw.len() {
        if raw[at] == b'%' {
            let hex = std::str::from_utf8(raw.get(at + 1..at + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            bytes.push(raw[at]);
            at += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

fn escape_mention_label(label: &str) -> String {
    label
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn local_file_link(path: &str, is_dir: bool) -> String {
    let path = path.trim_end_matches('/');
    let basename = path
        .rsplit('/')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(path);
    format!(
        "[{}]({}{})",
        escape_mention_label(basename),
        FILE_MENTION_SCHEME,
        percent_encode_path(&format!("{path}{}", if is_dir { "/" } else { "" }))
    )
}

fn local_path_is_safe(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn dropped_file_mention(
    content: &str,
    range: Range<usize>,
    path: &str,
    is_dir: bool,
) -> Option<(String, usize)> {
    if range.start > range.end
        || !local_path_is_safe(path)
        || !content.is_char_boundary(range.start)
    {
        return None;
    }
    let suffix = content.get(range.end..)?;
    let prefix = if range.start > 0
        && content[..range.start]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace())
    {
        " "
    } else {
        ""
    };
    let existing_separator = suffix
        .chars()
        .next()
        .filter(|ch| ch.is_whitespace() && *ch != '\n' && *ch != '\r');
    let trailing = if existing_separator.is_some() {
        ""
    } else {
        " "
    };
    let inserted = format!("{prefix}{}{trailing}", local_file_link(path, is_dir));
    let cursor_advance = inserted.len() + existing_separator.map(char::len_utf8).unwrap_or(0);
    Some((inserted, cursor_advance))
}

fn label_close(text: &str, start: usize) -> Option<usize> {
    let mut escaped = false;
    for (at, ch) in text[start..].char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == ']' && text[start + at + 1..].starts_with('(') {
            return Some(start + at);
        }
    }
    None
}

fn file_mention_links(text: &str) -> Vec<FileMentionLink> {
    let mut links = Vec::new();
    let mut search = 0;
    while let Some(relative_start) = text[search..].find('[') {
        let start = search + relative_start;
        let Some(label_end) = label_close(text, start + 1) else {
            search = start + 1;
            continue;
        };
        let target_start = label_end + 2;
        let Some(relative_end) = text[target_start..].find(')') else {
            search = start + 1;
            continue;
        };
        let end = target_start + relative_end + 1;
        let label = &text[start + 1..label_end];
        let Some(encoded) = text[target_start..end - 1].strip_prefix(FILE_MENTION_SCHEME) else {
            search = end;
            continue;
        };
        let parsed = percent_decode_path(encoded).and_then(|target| {
            let is_dir = target.ends_with('/');
            let path = target.strip_suffix('/').unwrap_or(&target);
            (local_path_is_safe(path)
                && percent_encode_path(&target) == encoded
                && path
                    .rsplit('/')
                    .next()
                    .is_some_and(|basename| escape_mention_label(basename) == label))
            .then(|| (path.to_string(), is_dir))
        });
        if let Some((path, is_dir)) = parsed {
            let basename = path.rsplit('/').next().unwrap_or_default().to_string();
            links.push(FileMentionLink {
                range: start..end,
                basename,
                path,
                is_dir,
            });
        }
        search = end;
    }
    links
}

#[derive(Debug, Clone, Default)]
struct TextProjection {
    display: String,
    mentions: Vec<(FileMentionLink, Range<usize>)>,
}

/// A path alone is not enough: two identical relative paths can appear in a
/// draft, so the raw range remains part of the hover identity.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MentionTooltipTarget {
    range: Range<usize>,
    path: SharedString,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MentionTooltipPhase {
    Hidden,
    Waiting {
        target: MentionTooltipTarget,
        generation: u64,
    },
    Visible {
        target: MentionTooltipTarget,
        generation: u64,
    },
}

impl MentionTooltipPhase {
    fn target(&self) -> Option<&MentionTooltipTarget> {
        match self {
            Self::Hidden => None,
            Self::Waiting { target, .. } | Self::Visible { target, .. } => Some(target),
        }
    }
}

/// Pure tooltip lifecycle reducer. Motion within the same chip preserves both
/// waiting and visible phases, so normal pointer jitter cannot starve the
/// delay or flicker an already-visible tooltip.
fn mention_tooltip_reduce(
    phase: MentionTooltipPhase,
    pointer_target: Option<MentionTooltipTarget>,
    pointer_in_popup: bool,
    generation: u64,
) -> MentionTooltipPhase {
    match pointer_target {
        Some(target) if phase.target() == Some(&target) => phase,
        Some(target) => MentionTooltipPhase::Waiting { target, generation },
        None if pointer_in_popup && matches!(phase, MentionTooltipPhase::Visible { .. }) => phase,
        None => MentionTooltipPhase::Hidden,
    }
}

fn mention_tooltip_promote(
    phase: MentionTooltipPhase,
    generation: u64,
    target_is_live: bool,
) -> MentionTooltipPhase {
    match phase {
        MentionTooltipPhase::Waiting {
            target,
            generation: current,
        } if current == generation && target_is_live => MentionTooltipPhase::Visible {
            target,
            generation: current,
        },
        MentionTooltipPhase::Waiting {
            generation: current,
            ..
        } if current == generation => MentionTooltipPhase::Hidden,
        phase => phase,
    }
}

fn mention_tooltip_contains(in_chip: bool, in_popup: bool) -> bool {
    in_chip || in_popup
}

fn display_row_segments(
    range: Range<usize>,
    row_ends: impl IntoIterator<Item = usize>,
) -> Vec<(usize, usize, Range<usize>)> {
    let mut segments = Vec::new();
    let mut row_start = 0usize;
    for (row_ix, row_end) in row_ends.into_iter().enumerate() {
        let start = range.start.max(row_start);
        let end = range.end.min(row_end);
        if start < end {
            segments.push((row_ix, row_start, start..end));
        }
        row_start = row_end;
        if row_start >= range.end {
            break;
        }
    }
    segments
}

#[derive(Debug, Clone)]
struct MentionHit {
    target: MentionTooltipTarget,
    bounds: Bounds<Pixels>,
    anchor: Point<Pixels>,
}

impl TextProjection {
    fn new(raw: &str) -> Self {
        let links = file_mention_links(raw);
        let labels = mention_display_labels(&links);
        let mut projection = Self::default();
        let mut raw_at = 0;
        for (link, label) in links.into_iter().zip(labels) {
            projection.display.push_str(&raw[raw_at..link.range.start]);
            let display_start = projection.display.len();
            // The chip is plain projected text — `@` plus the label between
            // non-breaking side bearings; the rounded code wash beneath it is
            // painted by `ComposerTextElement::paint`. Every character here
            // must exist in Geist (no exotic whitespace — U+2003/U+202F shape
            // at fallback width and collapsed the chip once already).
            projection.display.push_str(MENTION_SIDE_PAD);
            projection.display.push(MENTION_PREFIX);
            for ch in label.chars() {
                projection
                    .display
                    .push(if ch == ' ' { '\u{00A0}' } else { ch });
            }
            projection.display.push('\u{00A0}');
            let display_end = projection.display.len();
            projection
                .mentions
                .push((link.clone(), display_start..display_end));
            raw_at = link.range.end;
        }
        projection.display.push_str(&raw[raw_at..]);
        projection
    }

    fn raw_to_display(&self, raw: usize) -> usize {
        let mut raw_at = 0;
        let mut display_at = 0;
        for (link, display) in &self.mentions {
            if raw <= link.range.start {
                return display_at + raw.saturating_sub(raw_at);
            }
            if raw < link.range.end {
                return display.start;
            }
            raw_at = link.range.end;
            display_at = display.end;
        }
        display_at + raw.saturating_sub(raw_at)
    }

    fn display_to_raw(&self, display_offset: usize) -> usize {
        let mut raw_at = 0;
        let mut display_at = 0;
        for (link, display) in &self.mentions {
            if display_offset <= display.start {
                return raw_at + display_offset.saturating_sub(display_at);
            }
            if display_offset < display.end {
                return if display_offset - display.start < display.len() / 2 {
                    link.range.start
                } else {
                    link.range.end
                };
            }
            raw_at = link.range.end;
            display_at = display.end;
        }
        raw_at + display_offset.saturating_sub(display_at)
    }

    fn normalize_range(&self, range: Range<usize>) -> Range<usize> {
        if range.is_empty() {
            for (link, _) in &self.mentions {
                if link.range.start < range.start && range.start < link.range.end {
                    let midpoint = link.range.start + link.range.len() / 2;
                    let at = if range.start < midpoint {
                        link.range.start
                    } else {
                        link.range.end
                    };
                    return at..at;
                }
            }
            return range;
        }
        let mut normalized = range;
        for (link, _) in &self.mentions {
            if normalized.start < link.range.end && normalized.end > link.range.start {
                normalized.start = normalized.start.min(link.range.start);
                normalized.end = normalized.end.max(link.range.end);
            }
        }
        normalized
    }

    fn previous_boundary(&self, raw: usize) -> Option<usize> {
        self.mentions
            .iter()
            .find_map(|(link, _)| (raw == link.range.end).then_some(link.range.start))
    }

    fn next_boundary(&self, raw: usize) -> Option<usize> {
        self.mentions
            .iter()
            .find_map(|(link, _)| (raw == link.range.start).then_some(link.range.end))
    }
}

/// Basenames are compact in the common case. When the same basename appears
/// more than once, use the shortest unique path suffix so chips remain
/// distinguishable without always expanding to full paths.
fn mention_display_labels(links: &[FileMentionLink]) -> Vec<String> {
    links
        .iter()
        .enumerate()
        .map(|(ix, link)| {
            if links
                .iter()
                .filter(|other| other.basename == link.basename)
                .count()
                == 1
            {
                return link.basename.clone();
            }
            let parts: Vec<_> = link.path.split('/').collect();
            (1..=parts.len())
                .map(|count| parts[parts.len() - count..].join("/"))
                .find(|suffix| {
                    let suffix: Vec<_> = suffix.split('/').collect();
                    links.iter().enumerate().all(|(other_ix, other)| {
                        other_ix == ix
                            || !other
                                .path
                                .split('/')
                                .rev()
                                .take(suffix.len())
                                .eq(suffix.iter().rev().copied())
                    })
                })
                .unwrap_or_else(|| link.path.clone())
        })
        .collect()
}

/// One chip in a *sent* message: its byte range over the projected display
/// string (`@label` between side bearings). The transcript renders these
/// read-only — no editing state, no tooltip machinery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMentionSpan {
    pub range: Range<usize>,
    /// Full workspace-relative path (labels can be shortened to basenames).
    pub path: SharedString,
    pub is_dir: bool,
}

/// Project a sent message's raw Markdown for transcript display: mention links
/// collapse to the same chip labels the composer shows, everything else passes
/// through untouched. `None` when the text has no valid mention — the
/// substring probe keeps ordinary prompts on the zero-allocation path, so this
/// is safe to call for every user row.
pub fn sent_mention_display(raw: &str) -> Option<(String, Vec<SentMentionSpan>)> {
    if !raw.contains(FILE_MENTION_SCHEME) {
        return None;
    }
    let projection = TextProjection::new(raw);
    if projection.mentions.is_empty() {
        return None;
    }
    let spans = projection
        .mentions
        .iter()
        .map(|(link, display)| SentMentionSpan {
            range: display.clone(),
            path: SharedString::from(format!(
                "{}{}",
                link.path,
                if link.is_dir { "/" } else { "" }
            )),
            is_dir: link.is_dir,
        })
        .collect();
    Some((projection.display, spans))
}

/// Direction of the last edit — a run only merges with edits of its own kind.
#[derive(Clone, Copy, PartialEq)]
enum EditKind {
    Insert,
    Delete,
}

/// Bind the composer keymap. Call once at app boot.
pub fn init(cx: &mut App) {
    let ctx = Some("Composer");
    let mut bindings = vec![
        KeyBinding::new("enter", Submit, ctx),
        KeyBinding::new("tab", MentionTab, ctx),
        KeyBinding::new("escape", MentionEscape, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        // macOS line/document motion — a laptop keyboard has no home/end keys,
        // so Cmd+arrow is the only way users reach either edge.
        KeyBinding::new("cmd-left", Home, ctx),
        KeyBinding::new("cmd-right", End, ctx),
        KeyBinding::new("cmd-up", DocStart, ctx),
        KeyBinding::new("cmd-down", DocEnd, ctx),
        KeyBinding::new("shift-cmd-left", SelectHome, ctx),
        KeyBinding::new("shift-cmd-right", SelectEnd, ctx),
        KeyBinding::new("shift-cmd-up", SelectDocStart, ctx),
        KeyBinding::new("shift-cmd-down", SelectDocEnd, ctx),
        // Line-edge deletion (Cmd+Delete on macOS).
        KeyBinding::new("cmd-backspace", DeleteToLineStart, ctx),
        KeyBinding::new("cmd-delete", DeleteToLineEnd, ctx),
    ];
    for prefix in ["cmd", "ctrl"] {
        bindings.push(KeyBinding::new(&format!("{prefix}-z"), Undo, ctx));
        bindings.push(KeyBinding::new(&format!("shift-{prefix}-z"), Redo, ctx));
    }
    // Word-level editing: Option on macOS, Ctrl on Windows/Linux.
    let word_edit_prefix = if cfg!(target_os = "macos") {
        "alt"
    } else {
        "ctrl"
    };
    bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-backspace"),
        DeleteWordLeft,
        ctx,
    ));
    bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-delete"),
        DeleteWordRight,
        ctx,
    ));
    bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-left"),
        WordLeft,
        ctx,
    ));
    bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-right"),
        WordRight,
        ctx,
    ));
    bindings.push(KeyBinding::new(
        &format!("shift-{word_edit_prefix}-left"),
        SelectWordLeft,
        ctx,
    ));
    bindings.push(KeyBinding::new(
        &format!("shift-{word_edit_prefix}-right"),
        SelectWordRight,
        ctx,
    ));
    for prefix in ["cmd", "ctrl"] {
        bindings.push(KeyBinding::new(&format!("{prefix}-a"), SelectAll, ctx));
        bindings.push(KeyBinding::new(&format!("{prefix}-c"), Copy, ctx));
        bindings.push(KeyBinding::new(&format!("{prefix}-x"), Cut, ctx));
        bindings.push(KeyBinding::new(&format!("{prefix}-v"), Paste, ctx));
    }
    // Palette-search context: TEXT-EDITING keys only. gpui dispatches matched
    // keybindings BEFORE raw key listeners (window.rs `dispatch_key_event`),
    // so anything bound here can never reach a palette's `on_key_down` —
    // navigation keys (up/down/left/right/enter) are deliberately unbound and
    // bubble to the palette frame instead.
    let palette = Some("PaletteSearch");
    let mut palette_bindings = vec![
        KeyBinding::new("backspace", Backspace, palette),
        KeyBinding::new("delete", Delete, palette),
        KeyBinding::new("home", Home, palette),
        KeyBinding::new("end", End, palette),
        KeyBinding::new("shift-left", SelectLeft, palette),
        KeyBinding::new("shift-right", SelectRight, palette),
        // Modifier-qualified motion is safe here: the palette's own navigation
        // uses BARE arrows/enter, which stay unbound and bubble to its frame.
        KeyBinding::new("cmd-left", Home, palette),
        KeyBinding::new("cmd-right", End, palette),
        KeyBinding::new("shift-cmd-left", SelectHome, palette),
        KeyBinding::new("shift-cmd-right", SelectEnd, palette),
        KeyBinding::new("cmd-backspace", DeleteToLineStart, palette),
    ];
    palette_bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-backspace"),
        DeleteWordLeft,
        palette,
    ));
    palette_bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-delete"),
        DeleteWordRight,
        palette,
    ));
    palette_bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-left"),
        WordLeft,
        palette,
    ));
    palette_bindings.push(KeyBinding::new(
        &format!("{word_edit_prefix}-right"),
        WordRight,
        palette,
    ));
    palette_bindings.push(KeyBinding::new(
        &format!("shift-{word_edit_prefix}-left"),
        SelectWordLeft,
        palette,
    ));
    palette_bindings.push(KeyBinding::new(
        &format!("shift-{word_edit_prefix}-right"),
        SelectWordRight,
        palette,
    ));
    for prefix in ["cmd", "ctrl"] {
        palette_bindings.push(KeyBinding::new(&format!("{prefix}-a"), SelectAll, palette));
        palette_bindings.push(KeyBinding::new(&format!("{prefix}-c"), Copy, palette));
        palette_bindings.push(KeyBinding::new(&format!("{prefix}-x"), Cut, palette));
        palette_bindings.push(KeyBinding::new(&format!("{prefix}-v"), Paste, palette));
        palette_bindings.push(KeyBinding::new(&format!("{prefix}-z"), Undo, palette));
        palette_bindings.push(KeyBinding::new(&format!("shift-{prefix}-z"), Redo, palette));
    }
    cx.bind_keys(palette_bindings);
    cx.bind_keys(bindings);
}

/// Events the composer wrapper listens for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerInputEvent {
    Submitted,
    Edited,
    CursorMoved,
    ViewportChanged,
    MentionNavigate(isize),
    MentionAccept,
    MentionDismiss,
    /// ↑/↓ pendant qu'une popup « candidate » (suggestions de la barre
    /// d'adresse, historique…) est ouverte — le wrapper gère la sélection.
    PopupNavigate(isize),
    /// Escape with no mention popup — used by in-place prompt edit.
    Cancelled,
    /// Images pasted from the clipboard (screenshots / copied image data) —
    /// the wrapper stages them as attachments (use-attachments.ts onPaste).
    PastedImages(Vec<gpui::Image>),
    /// File paths pasted from the clipboard (a file manager "Copy").
    PastedPaths(Vec<PathBuf>),
}

/// Multiline input entity: content + selection + IME marked text + measured
/// layout (wrapped lines) for mouse mapping and auto-grow.
pub struct ComposerInput {
    /// Key context for the binding map ("Composer", or "PaletteSearch" for
    /// palette filters whose navigation keys must bubble).
    key_context: &'static str,
    accessibility_role: Role,
    focus_handle: FocusHandle,
    content: String,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    drag_position: Option<Point<Pixels>>,
    drag_generation: u64,
    drag_autoscroll_active: bool,
    /// Vertical scroll inside the input once content exceeds the max height.
    scroll_top: f32,
    /// Horizontal scroll inside a single-line input when content exceeds width.
    scroll_left: f32,
    /// When true, the input never wraps lines or inserts newlines and scrolls
    /// horizontally instead (used for URL/address bars).
    single_line: bool,
    /// Normally keeps the caret visible through edits and rewraps. Manual
    /// wheel scrolling pauses it until the next caret move or edit.
    follow_cursor: bool,
    text_size: f32,
    configured_line_height: f32,
    // -- measured state (written during layout/paint) --
    last_lines: Vec<WrappedLine>,
    line_starts: Vec<usize>,
    last_bounds: Option<Bounds<Pixels>>,
    line_height: Pixels,
    content_height: f32,
    max_line_width: f32,
    last_width: f32,
    /// Raw Markdown → chip display projection from the last layout pass.
    projection: TextProjection,
    /// Inline completion preview: painted in faint ink after the text while
    /// the caret sits at the end (palette tab-completion). Owned by the
    /// wrapper — it recomputes and re-sets this on every render pass, so the
    /// input never has to know what the completion means.
    ghost: Option<SharedString>,
    /// File mentions are a composer feature, not a behavior of generic inputs
    /// (picker searches and rename fields also use this type).
    mentions_enabled: bool,
    /// Escape with no mention popup emits [`ComposerInputEvent::Cancelled`]
    /// instead of propagating (in-place prompt edit).
    cancel_on_escape: bool,
    /// ↑/↓ émettent [`ComposerInputEvent::PopupNavigate`] au lieu de déplacer
    /// le curseur — pour les popups de suggestions hors mentions (barre
    /// d'adresse du navigateur). Activé par `set_popup_nav`.
    popup_nav: bool,
    /// Bumped once per `layout_text` pass — the flip logic uses it to apply at
    /// most one compact↔expanded flip per layout (a flip is only re-evaluated
    /// after the input has been measured in the new mode).
    layout_epoch: u64,
    display_is_placeholder: bool,
    /// Caret blink anchor: reset on every keystroke/caret move so the caret is
    /// solid while typing and blinks at [`CARET_BLINK_MS`] when idle.
    blink_anchor: Instant,
    /// Half-period repaint driver, alive only while the input is focused.
    blink_task: Option<Task<()>>,
    // -- undo history --
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    /// Kind, trailing offset, and time of the last edit — the merge test that
    /// decides whether the next edit extends the current undo step.
    last_edit: Option<(EditKind, usize, Instant)>,
    /// The wrapper owns mention state; this only redirects bound keys while a
    /// mention token is active, keeping input focus and native text editing.
    mention_open: bool,
    mention_has_selection: bool,
    /// Last prepainted chip bounds; the paint-phase pointer listener uses
    /// these instead of attempting to infer text geometry from the cursor.
    mention_hits: Vec<MentionHit>,
    mention_tooltip: MentionTooltipPhase,
    mention_tooltip_generation: u64,
    mention_tooltip_popup: Option<Bounds<Pixels>>,
    mention_tooltip_task: Option<Task<()>>,
    /// Created once when Waiting promotes; retaining this entity preserves
    /// GPUI's global animation state across prepaint frames.
    mention_tooltip_view: Option<Entity<MentionPathTooltip>>,
    /// Tree-sitter highlight document for the file editor surface (`None`
    /// for the chat composer and all other `ComposerInput` uses). When set,
    /// `layout_text` colors runs from this instead of the mention-chip
    /// projection — mutually exclusive with `mentions_enabled`, which the
    /// file editor never turns on (see `refresh_projection`).
    syntax_doc: Option<komet_syntax::HighlightedDocument>,
    /// Height cap for `ComposerTextElement`'s intrinsic layout, in px.
    /// Defaults to the chat composer's `TEXTAREA_MAX - TEXTAREA_PAD_V` (a
    /// deliberately small autogrow ceiling — a chat message rarely runs
    /// past a few lines). The file editor overrides this to something much
    /// larger via `set_max_content_height` so a full file isn't clipped to
    /// that same ~240px chat-sized box; `ComposerTextElement::request_layout`
    /// additionally clamps against the parent's actual available height
    /// when it's known (a flex_1 container reports one, an auto-height chat
    /// wrapper generally doesn't), so a large override still triggers the
    /// input's own internal scroll instead of silently overflowing past the
    /// pane and getting clipped by the parent's `overflow_hidden`.
    max_content_height: f32,
    /// Right-click menu (Cut/Copy/Paste/Select All) at the click position.
    context_menu: crate::popover::Popup<InputContextMenu>,
}

/// Where the input's right-click menu opened.
struct InputContextMenu {
    position: Point<Pixels>,
}

/// Row availability in right-click order: Cut, Copy, Paste, Select All. Paste
/// stays offered even with an empty clipboard — the click reads it, and an
/// older clipboard shouldn't make the row look broken.
fn context_menu_availability(text_len: usize, has_selection: bool) -> [bool; 4] {
    [has_selection, has_selection, true, text_len > 0]
}

impl ComposerInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::with_context(placeholder, "Composer", cx)
    }

    /// An input in a custom KEY context — palettes use `"PaletteSearch"`,
    /// whose keymap binds only text-editing keys so navigation keys bubble to
    /// the surrounding frame (see `init`).
    pub fn with_context(
        placeholder: impl Into<SharedString>,
        key_context: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            key_context,
            accessibility_role: Role::MultilineTextInput,
            focus_handle: cx.focus_handle(),
            content: String::new(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            drag_position: None,
            drag_generation: 0,
            drag_autoscroll_active: false,
            scroll_top: 0.0,
            scroll_left: 0.0,
            single_line: false,
            follow_cursor: true,
            text_size: INPUT_TEXT_SIZE,
            configured_line_height: INPUT_LINE_HEIGHT,
            last_lines: Vec::new(),
            line_starts: vec![0],
            last_bounds: None,
            line_height: px(INPUT_LINE_HEIGHT),
            content_height: INPUT_LINE_HEIGHT,
            max_line_width: 0.0,
            last_width: 0.0,
            projection: TextProjection::default(),
            ghost: None,
            mentions_enabled: false,
            cancel_on_escape: false,
            popup_nav: false,
            layout_epoch: 0,
            display_is_placeholder: true,
            blink_anchor: Instant::now(),
            blink_task: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit: None,
            mention_open: false,
            mention_has_selection: false,
            mention_hits: Vec::new(),
            mention_tooltip: MentionTooltipPhase::Hidden,
            mention_tooltip_generation: 0,
            mention_tooltip_popup: None,
            mention_tooltip_task: None,
            mention_tooltip_view: None,
            syntax_doc: None,
            max_content_height: TEXTAREA_MAX - TEXTAREA_PAD_V,
            context_menu: crate::popover::Popup::default(),
        }
    }

    pub fn with_text_metrics(mut self, text_size: f32, line_height: f32) -> Self {
        self.text_size = text_size;
        self.configured_line_height = line_height;
        self.line_height = px(line_height);
        self.content_height = line_height;
        self
    }

    pub fn with_accessibility_role(mut self, role: Role) -> Self {
        self.accessibility_role = role;
        self
    }

    pub fn set_single_line(&mut self, single_line: bool, cx: &mut Context<Self>) {
        self.single_line = single_line;
        self.accessibility_role = if single_line {
            Role::TextInput
        } else {
            Role::MultilineTextInput
        };
        if single_line {
            self.scroll_top = 0.0;
        } else {
            self.scroll_left = 0.0;
        }
        cx.notify();
    }

    /// Raise (or lower) the intrinsic layout's height cap past the chat
    /// composer's default ~240px — the file editor calls this with a large
    /// value (e.g. `f32::MAX`) so it isn't bound by that chat-sized ceiling.
    /// `ComposerTextElement::request_layout` still clamps against the real
    /// available height from the parent when GPUI reports one (a flex_1
    /// container does), so this doesn't cause unbounded overflow — it just
    /// stops the fixed 240px value from being the binding constraint.
    pub fn set_max_content_height(&mut self, max: f32, cx: &mut Context<Self>) {
        self.max_content_height = max;
        cx.notify();
    }

    /// Set (or clear) the Tree-sitter highlight document painted over this
    /// input's text. Only meaningful while `mentions_enabled` is false (the
    /// file editor's usage) — sets both simultaneously would be ambiguous
    /// about which coloring wins, so callers should pick one per input.
    pub fn set_syntax_doc(
        &mut self,
        doc: Option<komet_syntax::HighlightedDocument>,
        cx: &mut Context<Self>,
    ) {
        self.syntax_doc = doc;
        cx.notify();
    }

    /// Reset the caret blink phase (solid again) — called on every edit and
    /// caret move, matching textarea behavior.
    fn reset_blink(&mut self) {
        self.blink_anchor = Instant::now();
    }

    /// Caret paint gate: focused input in an active window, in the "on" blink
    /// phase. Also (re)arms the half-period repaint driver while focused, and
    /// drops it on blur so an unfocused input schedules no frames.
    fn caret_shown(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let focused = self.focus_handle.is_focused(window);
        if !focused || !window.is_window_active() {
            self.blink_task = None;
            return false;
        }
        if self.blink_task.is_none() {
            self.blink_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(CARET_BLINK_MS))
                        .await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
        caret_visible(self.blink_anchor.elapsed().as_millis() as u64)
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn set_mention_controls(
        &mut self,
        open: bool,
        has_selection: bool,
        cx: &mut Context<Self>,
    ) {
        if self.mention_open == open && self.mention_has_selection == has_selection {
            return;
        }
        self.mention_open = open;
        self.mention_has_selection = has_selection;
        cx.notify();
    }

    pub(crate) fn enable_mentions(&mut self) {
        self.mentions_enabled = true;
        self.refresh_projection();
    }

    pub(crate) fn enable_escape_cancel(&mut self) {
        self.cancel_on_escape = true;
    }

    /// Redirige ↑/↓ vers [`ComposerInputEvent::PopupNavigate`] tant qu'une
    /// popup de suggestions est ouverte (barre d'adresse du navigateur).
    pub fn set_popup_nav(&mut self, enabled: bool) {
        self.popup_nav = enabled;
    }

    fn refresh_projection(&mut self) {
        self.projection = if self.mentions_enabled {
            TextProjection::new(&self.content)
        } else {
            TextProjection {
                display: self.content.clone(),
                mentions: Vec::new(),
            }
        };
    }

    /// Replace a completed `@query` token as one non-coalescing undo step.
    pub fn replace_mention(
        &mut self,
        range: Range<usize>,
        path: &str,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_mention_tooltip();
        let path = local_file_link(path, is_dir);
        let next = self.content[range.end..].chars().next();
        let existing_separator = next.filter(|ch| ch.is_whitespace() && *ch != '\n' && *ch != '\r');
        let inserted = if existing_separator.is_some() {
            path
        } else {
            format!("{path} ")
        };
        self.record_edit(&range, &inserted);
        self.content =
            self.content[..range.start].to_owned() + &inserted + &self.content[range.end..];
        self.refresh_projection();
        let cursor =
            range.start + inserted.len() + existing_separator.map(char::len_utf8).unwrap_or(0);
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    /// Replace a completed plain-text token (slash commands) as one
    /// non-coalescing undo step. Unlike [`Self::replace_mention`], the
    /// replacement is ordinary text — no link, no chip projection.
    pub fn replace_plain_token(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        cx: &mut Context<Self>,
    ) {
        let next = self.content[range.end..].chars().next();
        let existing_separator = next.filter(|ch| ch.is_whitespace() && *ch != '\n' && *ch != '\r');
        let inserted = if existing_separator.is_some() {
            replacement.to_owned()
        } else {
            format!("{replacement} ")
        };
        self.record_edit(&range, &inserted);
        self.content =
            self.content[..range.start].to_owned() + &inserted + &self.content[range.end..];
        self.refresh_projection();
        let cursor =
            range.start + inserted.len() + existing_separator.map(char::len_utf8).unwrap_or(0);
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    pub fn insert_dropped_mention(
        &mut self,
        path: &str,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let range = self.selected_range.clone();
        let Some((inserted, cursor_advance)) =
            dropped_file_mention(&self.content, range.clone(), path, is_dir)
        else {
            return false;
        };
        self.invalidate_mention_tooltip();
        self.record_edit(&range, &inserted);
        self.content =
            self.content[..range.start].to_owned() + &inserted + &self.content[range.end..];
        self.refresh_projection();
        let cursor = range.start + cursor_advance;
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
        true
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Set (or clear) the inline completion preview. Only paints while the
    /// caret sits at the end of a non-empty draft — see the prepaint gate.
    pub fn set_ghost(&mut self, ghost: Option<SharedString>, cx: &mut Context<Self>) {
        if self.ghost == ghost {
            return;
        }
        self.ghost = ghost;
        cx.notify();
    }

    pub fn has_newline(&self) -> bool {
        self.content.contains('\n')
    }

    /// Unwrapped width of the widest line — feeds the compact/expanded flip.
    pub fn measured_text_width(&self) -> f32 {
        self.max_line_width
    }

    pub fn measured_content_height(&self) -> f32 {
        self.content_height
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.invalidate_mention_tooltip();
        let text = text.into();
        self.content = if self.single_line {
            text.replace(['\r', '\n'], "")
        } else {
            text
        };
        self.refresh_projection();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.scroll_top = 0.0;
        self.scroll_left = 0.0;
        self.follow_cursor = true;
        // Programmatic replacement (draft load, clear-on-submit) is a new
        // document, not an edit — undo must not reach back past it.
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_edit = None;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    /// Append a transcript quote as one undoable edit while keeping the
    /// existing draft's edit history intact.
    pub fn append_transcript_quote(&mut self, quoted: &str, cx: &mut Context<Self>) {
        self.invalidate_mention_tooltip();
        let trimmed_end = self.content.trim_end().len();
        let inserted = append_transcript_quote(&self.content, quoted);
        let suffix = inserted[trimmed_end..].to_owned();
        let replaced = trimmed_end..self.content.len();
        self.record_edit(&replaced, &suffix);
        self.content.replace_range(replaced.clone(), &suffix);
        self.refresh_projection();
        let cursor = replaced.start + suffix.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    /// Focus the field and select the whole content — the "focus the address
    /// bar" affordance (Ctrl+L / the browser empty-state row).
    pub fn focus_select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.follow_cursor = true;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn invalidate_mention_tooltip(&mut self) {
        self.mention_tooltip_generation = self.mention_tooltip_generation.wrapping_add(1);
        self.mention_tooltip = MentionTooltipPhase::Hidden;
        self.mention_tooltip_popup = None;
        self.mention_tooltip_task = None;
        self.mention_tooltip_view = None;
    }

    fn set_mention_hits(&mut self, hits: Vec<MentionHit>) {
        self.mention_hits = hits;
        let live = self
            .mention_tooltip
            .target()
            .is_none_or(|target| self.mention_hits.iter().any(|hit| &hit.target == target));
        if !live {
            self.invalidate_mention_tooltip();
        }
    }

    fn start_mention_tooltip_wait(&mut self, target: MentionTooltipTarget, cx: &mut Context<Self>) {
        self.mention_tooltip_generation = self.mention_tooltip_generation.wrapping_add(1);
        let generation = self.mention_tooltip_generation;
        self.mention_tooltip = MentionTooltipPhase::Waiting { target, generation };
        self.mention_tooltip_popup = None;
        self.mention_tooltip_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MENTION_TOOLTIP_DELAY).await;
            this.update(cx, |input, cx| {
                let live = input.mention_tooltip.target().is_some_and(|target| {
                    input.mention_hits.iter().any(|hit| &hit.target == target)
                });
                let next = mention_tooltip_promote(input.mention_tooltip.clone(), generation, live);
                if next != input.mention_tooltip {
                    input.mention_tooltip = next;
                    input.mention_tooltip_task = None;
                    if let MentionTooltipPhase::Visible { target, generation } =
                        &input.mention_tooltip
                    {
                        input.mention_tooltip_view = Some(cx.new(|_| MentionPathTooltip {
                            path: target.path.clone(),
                            activation: *generation,
                        }));
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn on_mention_pointer_move(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.invalidate_mention_tooltip();
            return;
        }
        let target = self
            .mention_hits
            .iter()
            .find(|hit| hit.bounds.contains(&position))
            .map(|hit| hit.target.clone());
        let in_popup = self
            .mention_tooltip_popup
            .is_some_and(|popup| popup.contains(&position));
        let next_generation = self.mention_tooltip_generation.wrapping_add(1);
        let next = mention_tooltip_reduce(
            self.mention_tooltip.clone(),
            target.clone(),
            in_popup,
            next_generation,
        );
        if next == self.mention_tooltip {
            return;
        }
        match next {
            MentionTooltipPhase::Waiting { target, .. } => {
                self.start_mention_tooltip_wait(target, cx)
            }
            _ => {
                self.invalidate_mention_tooltip();
                self.mention_tooltip = next;
                cx.notify();
            }
        }
    }

    fn visible_mention_tooltip(
        &self,
    ) -> Option<(
        MentionTooltipTarget,
        Point<Pixels>,
        u64,
        Entity<MentionPathTooltip>,
    )> {
        let MentionTooltipPhase::Visible { target, generation } = &self.mention_tooltip else {
            return None;
        };
        self.mention_hits
            .iter()
            .find(|hit| hit.target == *target)
            .and_then(|hit| {
                let view = self.mention_tooltip_view.clone()?;
                Some((target.clone(), hit.anchor, *generation, view))
            })
    }

    fn check_mention_tooltip_visibility(
        &mut self,
        popup: Bounds<Pixels>,
        pointer: Point<Pixels>,
    ) -> bool {
        let Some((target, _, _, _)) = self.visible_mention_tooltip() else {
            return false;
        };
        let in_chip = self
            .mention_hits
            .iter()
            .any(|hit| hit.target == target && hit.bounds.contains(&pointer));
        if mention_tooltip_contains(in_chip, popup.contains(&pointer)) {
            self.mention_tooltip_popup = Some(popup);
            true
        } else {
            self.invalidate_mention_tooltip();
            false
        }
    }

    // ---- undo history ----

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    /// Called with the range about to be replaced, BEFORE the content changes,
    /// so the pushed snapshot is the pre-edit state.
    fn record_edit(&mut self, range: &Range<usize>, new_text: &str) {
        let kind = if new_text.is_empty() {
            EditKind::Delete
        } else {
            EditKind::Insert
        };
        // A run merges only while it stays single-character, contiguous with
        // the previous edit, of the same kind, and inside the idle window. A
        // pause, a word break, a paste, or a caret jump all break the run so
        // undo lands on a boundary the user recognizes.
        let mergeable = match (kind, &self.last_edit) {
            (EditKind::Insert, Some((EditKind::Insert, at, when))) => {
                range.is_empty()
                    && range.start == *at
                    && new_text.chars().count() == 1
                    && !new_text.starts_with(['\n', ' ', '\t'])
                    && when.elapsed() < UNDO_COALESCE
            }
            (EditKind::Delete, Some((EditKind::Delete, at, when))) => {
                range.end == *at && when.elapsed() < UNDO_COALESCE
            }
            _ => false,
        };
        if !mergeable {
            self.undo_stack.push(self.snapshot());
            if self.undo_stack.len() > UNDO_LIMIT {
                self.undo_stack.remove(0);
            }
        }
        // Any fresh edit invalidates the redo branch.
        self.redo_stack.clear();
        let tail = match kind {
            EditKind::Insert => range.start + new_text.len(),
            EditKind::Delete => range.start,
        };
        self.last_edit = Some((kind, tail, Instant::now()));
    }

    fn restore(&mut self, snapshot: EditSnapshot, cx: &mut Context<Self>) {
        self.invalidate_mention_tooltip();
        self.content = snapshot.content;
        self.refresh_projection();
        self.selected_range = snapshot.selected_range;
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
        self.follow_cursor = true;
        // Never merge a subsequent edit into a step that undo just crossed.
        self.last_edit = None;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        let Some(previous) = self.undo_stack.pop() else {
            return;
        };
        self.redo_stack.push(self.snapshot());
        self.restore(previous, cx);
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.redo_stack.pop() else {
            return;
        };
        self.undo_stack.push(self.snapshot());
        self.restore(next, cx);
    }

    // ---- editing ops ----

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.projection.normalize_range(offset..offset).start;
        self.selected_range = offset..offset;
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::CursorMoved);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.projection.normalize_range(offset..offset).start;
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::CursorMoved);
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        if let Some(boundary) = self.projection.previous_boundary(offset) {
            return boundary;
        }
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(ix, _)| (ix < offset).then_some(ix))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        if let Some(boundary) = self.projection.next_boundary(offset) {
            return boundary;
        }
        self.content
            .grapheme_indices(true)
            .find_map(|(ix, _)| (ix > offset).then_some(ix))
            .unwrap_or(self.content.len())
    }

    fn previous_word_boundary(&self, offset: usize) -> usize {
        if let Some(boundary) = self.projection.previous_boundary(offset) {
            return boundary;
        }
        self.content
            .split_word_bound_indices()
            .rev()
            .find_map(|(ix, word)| (ix < offset && !word.trim().is_empty()).then_some(ix))
            .unwrap_or(0)
    }

    fn next_word_boundary(&self, offset: usize) -> usize {
        if let Some(boundary) = self.projection.next_boundary(offset) {
            return boundary;
        }
        self.content
            .split_word_bound_indices()
            .find_map(|(ix, word)| {
                let end = ix + word.len();
                (end > offset && !word.trim().is_empty()).then_some(end)
            })
            .unwrap_or(self.content.len())
    }

    /// Byte range of the logical line containing `offset`.
    fn line_range_at(&self, offset: usize) -> Range<usize> {
        let start = self.content[..offset]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let end = self.content[offset..]
            .find('\n')
            .map(|i| offset + i)
            .unwrap_or(self.content.len());
        start..end
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                return;
            }
            self.select_to(next, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            self.move_to(prev, cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.selected_range.end);
            self.move_to(next, cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.popup_nav {
            cx.emit(ComposerInputEvent::PopupNavigate(-1));
            return;
        }
        if self.mention_has_selection {
            cx.emit(ComposerInputEvent::MentionNavigate(-1));
            return;
        }
        if let Some(ix) = self.vertical_target(-1.0) {
            self.move_to(ix, cx);
        }
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.popup_nav {
            cx.emit(ComposerInputEvent::PopupNavigate(1));
            return;
        }
        if self.mention_has_selection {
            cx.emit(ComposerInputEvent::MentionNavigate(1));
            return;
        }
        if let Some(ix) = self.vertical_target(1.0) {
            self.move_to(ix, cx);
        }
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.vertical_target(-1.0) {
            self.select_to(ix, cx);
        }
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.vertical_target(1.0) {
            self.select_to(ix, cx);
        }
    }

    /// Offset one wrapped line above/below the cursor, keeping its x column.
    /// Clamps to the document edges, matching the platform's behavior on the
    /// first and last line.
    fn vertical_target(&self, dir: f32) -> Option<usize> {
        let current = self.point_for_index(self.cursor_offset())?;
        let target_y = f32::from(current.y) + dir * f32::from(self.line_height);
        if target_y < 0.0 {
            return Some(0);
        }
        if target_y >= self.content_height {
            return Some(self.content.len());
        }
        Some(self.index_for_point(point(current.x, px(target_y))))
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        let line = self.line_range_at(self.cursor_offset());
        self.move_to(line.start, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        let line = self.line_range_at(self.cursor_offset());
        self.move_to(line.end, cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        let line = self.line_range_at(self.cursor_offset());
        self.select_to(line.start, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        let line = self.line_range_at(self.cursor_offset());
        self.select_to(line.end, cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_doc_start(&mut self, _: &SelectDocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_doc_end(&mut self, _: &SelectDocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let prev = self.previous_word_boundary(self.cursor_offset());
        self.move_to(prev, cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        let next = self.next_word_boundary(self.cursor_offset());
        self.move_to(next, cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let prev = self.previous_word_boundary(self.cursor_offset());
        self.select_to(prev, cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        let next = self.next_word_boundary(self.cursor_offset());
        self.select_to(next, cx);
    }

    /// Opt/Cmd + Delete family. With a live selection these delete the
    /// selection only (platform behavior) — the extend runs off the cursor.
    fn delete_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            if self.cursor_offset() == offset {
                return;
            }
            self.select_to(offset, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prev = self.previous_word_boundary(self.cursor_offset());
        self.delete_to(prev, window, cx);
    }

    fn delete_word_right(
        &mut self,
        _: &DeleteWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = self.next_word_boundary(self.cursor_offset());
        self.delete_to(next, window, cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = self.line_range_at(self.cursor_offset()).start;
        self.delete_to(start, window, cx);
    }

    fn delete_to_line_end(
        &mut self,
        _: &DeleteToLineEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let end = self.line_range_at(self.cursor_offset()).end;
        self.delete_to(end, window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        } else if let Some(text) = crate::markdown::selection::selected_text() {
            // The composer keeps focus while the user reads the transcript —
            // Cmd+C with no input selection copies the markdown selection.
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        // Image data (or copied files) beats text — the original composer's
        // onPaste prevents the default text insert when `clipboardData.files`
        // is non-empty and stages the images instead.
        let mut images: Vec<gpui::Image> = Vec::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in &item.entries {
            match entry {
                ClipboardEntry::Image(image) => images.push(image.clone()),
                ClipboardEntry::ExternalPaths(files) => {
                    paths.extend(files.paths().iter().cloned());
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if !images.is_empty() {
            cx.emit(ComposerInputEvent::PastedImages(images));
            return;
        }
        if !paths.is_empty() {
            cx.emit(ComposerInputEvent::PastedPaths(paths));
            return;
        }
        if let Some(text) = item.text() {
            if self.single_line {
                let sanitized = text.replace(['\r', '\n'], "");
                self.replace_text_in_range(None, &sanitized, window, cx);
            } else {
                // Multiline input: newlines are welcome (unlike the single-line example).
                self.replace_text_in_range(None, &text, window, cx);
            }
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.single_line {
            cx.emit(ComposerInputEvent::Submitted);
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(if self.mention_has_selection {
            ComposerInputEvent::MentionAccept
        } else {
            ComposerInputEvent::Submitted
        });
    }

    fn mention_tab(&mut self, _: &MentionTab, _: &mut Window, cx: &mut Context<Self>) {
        if self.mention_has_selection {
            cx.emit(ComposerInputEvent::MentionAccept);
        } else {
            cx.propagate();
        }
    }

    fn mention_escape(&mut self, _: &MentionEscape, _: &mut Window, cx: &mut Context<Self>) {
        if self.mention_open {
            cx.emit(ComposerInputEvent::MentionDismiss);
        } else if self.cancel_on_escape {
            cx.emit(ComposerInputEvent::Cancelled);
        } else {
            cx.propagate();
        }
    }

    // ---- geometry ----

    /// Content-local point for a byte index (y grows down from content top).
    fn point_for_index(&self, index: usize) -> Option<Point<Pixels>> {
        self.point_for_display_index(self.projection.raw_to_display(index))
    }

    fn visible_point_for_index(&self, index: usize) -> Option<Point<Pixels>> {
        let point = self.point_for_index(index)?;
        let height = self.last_bounds?.size.height;
        let y = point.y - px(self.scroll_top);
        (y >= px(0.0) && y + self.line_height <= height).then_some(gpui::point(point.x, y))
    }

    /// Content-local point for a shaped projection byte index. The icon layer
    /// uses this to occupy its explicit projection slot without inventing a
    /// second coordinate system beside the custom text editor.
    fn point_for_display_index(&self, index: usize) -> Option<Point<Pixels>> {
        for (line_ix, line) in self.last_lines.iter().enumerate() {
            let line_start = *self.line_starts.get(line_ix)?;
            let line_len = line.len();
            if index < line_start {
                continue;
            }
            if index <= line_start + line_len {
                let local = line.position_for_index(index - line_start, self.line_height)?;
                let y_offset: f32 = self
                    .last_lines
                    .iter()
                    .take(line_ix)
                    .map(|l| f32::from(l.size(self.line_height).height))
                    .sum();
                return Some(point(local.x, local.y + px(y_offset)));
            }
        }
        None
    }

    /// Content-local boxes occupied by a projected byte range, split at every
    /// soft wrap. A caret exactly at a wrap boundary belongs visually to both
    /// rows in GPUI; using the explicit wrap indices lets the range's first
    /// glyph start at x=0 on the new row instead of inheriting the old row's
    /// end caret (which previously caused mention washes to be discarded).
    fn bounds_for_display_range(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let mut bounds = Vec::new();
        let mut y_offset = px(0.0);
        for (line_ix, line) in self.last_lines.iter().enumerate() {
            let line_start = self.line_starts.get(line_ix).copied().unwrap_or(0);
            let local_start = range.start.saturating_sub(line_start).min(line.len());
            let local_end = range.end.saturating_sub(line_start).min(line.len());
            if local_start >= local_end
                || range.end <= line_start
                || range.start >= line_start + line.len()
            {
                y_offset += line.size(self.line_height).height;
                continue;
            }

            let row_ends = line
                .wrap_boundaries()
                .iter()
                .map(|boundary| line.runs()[boundary.run_ix].glyphs[boundary.glyph_ix].index)
                .chain(std::iter::once(line.len()));
            for (row_ix, row_start, segment) in
                display_row_segments(local_start..local_end, row_ends)
            {
                let row_y = y_offset + self.line_height * row_ix;
                let start_x = if segment.start == row_start {
                    px(0.0)
                } else {
                    line.position_for_index(segment.start, self.line_height)
                        .map(|point| point.x)
                        .unwrap_or(px(0.0))
                };
                if let Some(end_point) = line.position_for_index(segment.end, self.line_height)
                    && end_point.x > start_x
                {
                    bounds.push(Bounds::new(
                        point(start_x, row_y),
                        size(end_point.x - start_x, self.line_height),
                    ));
                }
            }
            y_offset += line.size(self.line_height).height;
        }
        bounds
    }

    /// Byte index closest to a content-local point.
    fn index_for_point(&self, position: Point<Pixels>) -> usize {
        if self.display_is_placeholder {
            return 0;
        }
        let mut y = f32::from(position.y);
        if y < 0.0 {
            return 0;
        }
        for (line_ix, line) in self.last_lines.iter().enumerate() {
            let height = f32::from(line.size(self.line_height).height);
            let line_start = self.line_starts.get(line_ix).copied().unwrap_or(0);
            if y < height || line_ix + 1 == self.last_lines.len() {
                let local = point(position.x, px(y.min(height - 1.0).max(0.0)));
                let ix = line
                    .closest_index_for_position(local, self.line_height)
                    .unwrap_or_else(|ix| ix);
                return self
                    .projection
                    .display_to_raw((line_start + ix).min(self.projection.display.len()));
            }
            y -= height;
        }
        self.content.len()
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds else {
            return 0;
        };
        let local = point(
            position.x - bounds.left() + px(self.scroll_left),
            position.y - bounds.top() + px(self.scroll_top),
        );
        self.index_for_point(local)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_mention_tooltip();
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        self.drag_position = Some(event.position);
        self.drag_generation = self.drag_generation.wrapping_add(1);
        self.drag_autoscroll_active = false;
        let index = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(index, cx);
        } else {
            self.move_to(index, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
        self.drag_position = None;
        self.drag_generation = self.drag_generation.wrapping_add(1);
        self.drag_autoscroll_active = false;
    }

    /// Right-click: keep a selection the click landed in (so Cut/Copy act on
    /// it), otherwise put the caret under the pointer, then open the menu there.
    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_mention_tooltip();
        window.focus(&self.focus_handle, cx);
        let index = self.index_for_mouse_position(event.position);
        if self.selected_range.is_empty() || !self.selected_range.contains(&index) {
            self.move_to(index, cx);
        }
        self.context_menu.open(InputContextMenu {
            position: event.position,
        });
        cx.notify();
    }

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.begin_close() {
            crate::popover::reap_popup(cx, |input: &mut Self| &mut input.context_menu);
            cx.notify();
        }
    }

    /// The Cut/Copy/Paste/Select All menu at the right-click position. No
    /// Spellcheck row: there is no spellcheck backend to drive.
    fn render_context_menu(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let position = self.context_menu.get()?.position;
        let closing = self.context_menu.closing_since();
        let has_selection = !self.selected_range.is_empty();
        let [cut, copy, _, select_all_enabled] =
            context_menu_availability(self.content.len(), has_selection);
        let card = crate::popover::popover_card(theme)
            .w(px(170.0))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_context_menu(cx)))
            .flex()
            .flex_col()
            .child(
                crate::popover::menu_row(theme, false, "composer-context-cut", cx.entity_id())
                    .id("composer-context-cut")
                    .when(!cut, |row| row.opacity(0.38).cursor_default())
                    .when(cut, |row| {
                        row.on_click(cx.listener(|this, _, window, cx| {
                            this.close_context_menu(cx);
                            this.cut(&Cut, window, cx);
                        }))
                    })
                    .child("Cut"),
            )
            .child(
                crate::popover::menu_row(theme, false, "composer-context-copy", cx.entity_id())
                    .id("composer-context-copy")
                    .when(!copy, |row| row.opacity(0.38).cursor_default())
                    .when(copy, |row| {
                        row.on_click(cx.listener(|this, _, window, cx| {
                            this.close_context_menu(cx);
                            this.copy(&Copy, window, cx);
                        }))
                    })
                    .child("Copy"),
            )
            .child(
                crate::popover::menu_row(theme, false, "composer-context-paste", cx.entity_id())
                    .id("composer-context-paste")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_context_menu(cx);
                        this.paste(&Paste, window, cx);
                    }))
                    .child("Paste"),
            )
            .child(crate::popover::menu_separator())
            .child(
                crate::popover::menu_row(
                    theme,
                    false,
                    "composer-context-select-all",
                    cx.entity_id(),
                )
                .id("composer-context-select-all")
                .when(!select_all_enabled, |row| {
                    row.opacity(0.38).cursor_default()
                })
                .when(select_all_enabled, |row| {
                    row.on_click(cx.listener(|this, _, window, cx| {
                        this.close_context_menu(cx);
                        this.select_all(&SelectAll, window, cx);
                    }))
                })
                .child("Select All"),
            );
        Some(crate::popover::menu_at(
            "composer-context-menu",
            position,
            card.into_any_element(),
            closing,
        ))
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        self.on_mention_pointer_move(event.position, cx);
        if self.is_selecting {
            self.drag_position = Some(event.position);
            let position = self.drag_selection_position(event.position);
            self.select_to(self.index_for_mouse_position(position), cx);
            if self.drag_scroll_delta(event.position) != 0.0 && !self.drag_autoscroll_active {
                self.start_drag_autoscroll(cx);
            }
        }
    }

    fn start_drag_autoscroll(&mut self, cx: &mut Context<Self>) {
        self.drag_autoscroll_active = true;
        let generation = self.drag_generation;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(DRAG_SCROLL_FRAME_MS))
                    .await;
                let keep_running = this
                    .update(cx, |input, cx| input.drag_autoscroll_tick(generation, cx))
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        })
        .detach();
    }

    fn drag_selection_position(&self, position: Point<Pixels>) -> Point<Pixels> {
        let Some(bounds) = self.last_bounds else {
            return position;
        };
        point(
            position.x.clamp(bounds.left(), bounds.right() - px(0.5)),
            position.y.clamp(bounds.top(), bounds.bottom() - px(0.5)),
        )
    }

    fn drag_scroll_delta(&self, position: Point<Pixels>) -> f32 {
        let Some(bounds) = self.last_bounds else {
            return 0.0;
        };
        input_drag_scroll_delta(
            f32::from(position.y),
            f32::from(bounds.top()),
            f32::from(bounds.bottom()),
            f32::from(self.line_height),
        )
    }

    fn drag_autoscroll_tick(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
        if !self.is_selecting || self.drag_generation != generation {
            return false;
        }
        let (Some(position), Some(bounds)) = (self.drag_position, self.last_bounds) else {
            self.drag_autoscroll_active = false;
            return false;
        };
        let delta = self.drag_scroll_delta(position);
        if delta == 0.0 {
            self.drag_autoscroll_active = false;
            return false;
        }
        let next = (self.scroll_top + delta).clamp(
            0.0,
            input_max_scroll(self.content_height, f32::from(bounds.size.height)),
        );
        if next == self.scroll_top {
            self.drag_autoscroll_active = false;
            return false;
        }
        self.scroll_top = next;
        let edge_position = self.drag_selection_position(position);
        self.select_to(self.index_for_mouse_position(edge_position), cx);
        // Selection motion normally resumes caret following. During an edge
        // drag the autoscroll loop owns the viewport instead.
        self.follow_cursor = false;
        true
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.last_bounds else {
            return;
        };
        let delta_y = f32::from(event.delta.pixel_delta(self.line_height).y);
        let next = input_scroll_offset(
            self.scroll_top,
            delta_y,
            self.content_height,
            f32::from(bounds.size.height),
        );
        if next == self.scroll_top {
            return;
        }
        self.invalidate_mention_tooltip();
        self.scroll_top = next;
        self.follow_cursor = false;
        cx.stop_propagation();
        cx.emit(ComposerInputEvent::ViewportChanged);
        cx.notify();
    }

    // ---- utf16 mapping (IME) ----

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    /// Shape the text at a width; store measured layout; return content height.
    /// Called from the element's measured-layout closure.
    fn layout_text(
        &mut self,
        width: Pixels,
        style: &TextStyle,
        window: &mut Window,
        cx: &App,
    ) -> f32 {
        // Rebuild this even for an empty draft. Otherwise deleting the final
        // mention can leave its previous paint geometry alive while the
        // placeholder is already being shaped, tinting "Do anything" for a
        // frame (or longer when no subsequent layout is requested).
        self.refresh_projection();
        let (display, is_placeholder) = if self.content.is_empty() {
            (self.placeholder.clone(), true)
        } else {
            (SharedString::from(self.projection.display.clone()), false)
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        self.line_height = px(INPUT_LINE_HEIGHT);

        // Chips read as inline code: the markdown renderer's recipe (mono font
        // + monochrome `code_text` over the rounded `code_wash` painted beneath.
        let (chip_font, chip_color) = {
            let theme = Theme::of(cx);
            (gpui::font(theme.font_mono.clone()), theme.code_text)
        };
        let run_for = |len: usize, underline: bool, chip: bool| TextRun {
            len,
            font: if chip {
                chip_font.clone()
            } else {
                style.font()
            },
            color: if chip { chip_color } else { style.color },
            // Rounded mention washes are painted explicitly beneath the text;
            // TextRun backgrounds are square and can disappear in wrapped runs.
            background_color: None,
            underline: underline.then_some(UnderlineStyle {
                color: Some(style.color),
                thickness: px(1.0),
                wavy: false,
            }),
            strikethrough: None,
        };
        let runs: Vec<TextRun> = match self.marked_range.as_ref() {
            Some(marked) if !is_placeholder => {
                let start = self.projection.raw_to_display(marked.start);
                let end = self.projection.raw_to_display(marked.end);
                vec![
                    run_for(start, false, false),
                    run_for(end.saturating_sub(start), true, false),
                    run_for(display.len() - end, false, false),
                ]
                .into_iter()
                .filter(|r| r.len > 0)
                .collect()
            }
            _ if is_placeholder => vec![run_for(display.len(), false, false)],
            _ if self.syntax_doc.is_some() => {
                // File editor path: color from Tree-sitter spans instead of
                // mention chips. `display == self.content` byte-for-byte
                // here (mentions_enabled is false whenever syntax_doc is
                // set, so refresh_projection never rewrites the text — see
                // its doc comment), so zipping the raw lines against
                // `doc.lines` by index is safe: no offset remapping needed,
                // unlike the marked_range/mention branches above which must
                // go through `projection.raw_to_display`.
                let doc = self.syntax_doc.as_ref().expect("checked by guard");
                let theme = Theme::of(cx);
                let mono = gpui::font(theme.font_mono.clone());
                let mut runs = Vec::new();
                for (i, line) in display.split('\n').enumerate() {
                    let spans: &[komet_syntax::HighlightSpan] =
                        doc.lines.get(i).map(|v| v.as_slice()).unwrap_or(&[]);
                    runs.extend(crate::markdown::render::runs_for_syntax_line_with_plain(
                        line,
                        spans,
                        &mono,
                        style.color,
                        theme,
                    ));
                    if i + 1 < display.split('\n').count() {
                        runs.push(run_for(1, false, false)); // the '\n' itself
                    }
                }
                runs
            }
            _ => {
                let mut runs = Vec::new();
                let mut at = 0;
                for (_, chip) in &self.projection.mentions {
                    if at < chip.start {
                        runs.push(run_for(chip.start - at, false, false));
                    }
                    runs.push(run_for(chip.len(), false, true));
                    at = chip.end;
                }
                if at < display.len() {
                    runs.push(run_for(display.len() - at, false, false));
                }
                runs
            }
        };

        let wrap_width = (!self.single_line).then_some(width);
        let lines = window
            .text_system()
            .shape_text(display, font_size, &runs, wrap_width, None)
            .map(|small| small.into_vec())
            .unwrap_or_default();

        // Logical line byte offsets (each shaped line covers one \n-split line).
        let mut line_starts = Vec::with_capacity(lines.len());
        let mut at = 0usize;
        for line in &lines {
            line_starts.push(at);
            at += line.len() + 1; // + '\n'
        }
        if line_starts.is_empty() {
            line_starts.push(0);
        }

        let content_height: f32 = lines
            .iter()
            .map(|l| f32::from(l.size(self.line_height).height))
            .sum();
        let max_line_width: f32 = lines
            .iter()
            .map(|l| f32::from(l.unwrapped_layout.width))
            .fold(0.0, f32::max);

        self.display_is_placeholder = is_placeholder;
        self.last_lines = lines;
        self.line_starts = line_starts;
        self.content_height = content_height.max(INPUT_LINE_HEIGHT);
        self.max_line_width = if is_placeholder { 0.0 } else { max_line_width };
        self.last_width = f32::from(width);
        self.layout_epoch += 1;
        self.content_height
    }

    /// Keep the cursor visible when content exceeds the element height.
    fn clamp_scroll(&mut self, element_height: f32) -> bool {
        if self.single_line {
            let previous = self.scroll_top;
            self.scroll_top = 0.0;
            return self.scroll_top != previous;
        }
        let previous = self.scroll_top;
        if self.follow_cursor
            && let Some(cursor) = self.point_for_index(self.cursor_offset())
        {
            self.scroll_top = input_scroll_offset_for_cursor(
                self.scroll_top,
                f32::from(cursor.y),
                f32::from(self.line_height),
                self.content_height,
                element_height,
            );
        }
        self.scroll_top = self
            .scroll_top
            .clamp(0.0, input_max_scroll(self.content_height, element_height));
        self.scroll_top != previous
    }

    /// Keep the cursor horizontally visible inside a single-line input.
    fn clamp_horizontal_scroll(&mut self, element_width: f32) -> bool {
        let previous = self.scroll_left;
        if !self.single_line || element_width <= 0.0 {
            self.scroll_left = 0.0;
            return self.scroll_left != previous;
        }
        let max_scroll = (self.max_line_width - element_width + 2.0).max(0.0);
        if self.follow_cursor
            && let Some(cursor) = self.point_for_index(self.cursor_offset())
        {
            let cx = f32::from(cursor.x);
            if cx < self.scroll_left {
                self.scroll_left = cx;
            } else if cx + 2.0 > self.scroll_left + element_width {
                self.scroll_left = cx + 2.0 - element_width;
            }
        }
        self.scroll_left = self.scroll_left.clamp(0.0, max_scroll);
        self.scroll_left != previous
    }
}

impl EventEmitter<ComposerInputEvent> for ComposerInput {}

impl Focusable for ComposerInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for ComposerInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self
            .projection
            .normalize_range(self.range_from_utf16(&range_utf16));
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content.get(range)?.to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.selected_range = self.projection.normalize_range(self.selected_range.clone());
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let range = self.projection.normalize_range(range);
        self.invalidate_mention_tooltip();
        // An IME commit is the tail of a composition whose pre-composition
        // snapshot was already taken (`replace_and_mark_text_in_range`);
        // recording here would pin undo to the half-composed text instead.
        if self.marked_range.is_none() {
            self.record_edit(&range, new_text);
        }
        self.content =
            self.content[0..range.start].to_owned() + new_text + &self.content[range.end..];
        self.refresh_projection();
        let cursor = range.start + new_text.len();
        self.selected_range = cursor..cursor;
        self.marked_range.take();
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let range = self.projection.normalize_range(range);
        self.invalidate_mention_tooltip();
        // First keystroke of a composition: snapshot the text as it stood
        // before any of it existed, so one undo drops the whole composition.
        if self.marked_range.is_none() {
            self.undo_stack.push(self.snapshot());
            if self.undo_stack.len() > UNDO_LIMIT {
                self.undo_stack.remove(0);
            }
            self.redo_stack.clear();
            self.last_edit = None;
        }
        self.content =
            self.content[0..range.start].to_owned() + new_text + &self.content[range.end..];
        self.refresh_projection();
        if new_text.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(range.start..range.start + new_text.len());
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .map(|new_range| new_range.start + range.start..new_range.end + range.start)
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.follow_cursor = true;
        self.reset_blink();
        cx.emit(ComposerInputEvent::Edited);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self
            .projection
            .normalize_range(self.range_from_utf16(&range_utf16));
        let start = self.point_for_index(range.start)?;
        let origin = point(
            bounds.left() + start.x,
            bounds.top() + start.y - px(self.scroll_top),
        );
        Some(Bounds::new(origin, size(px(2.0), self.line_height)))
    }

    fn character_index_for_point(
        &mut self,
        point_in_window: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.index_for_mouse_position(point_in_window);
        Some(self.offset_to_utf16(index))
    }
}

/// The custom element: measured auto-grow layout + shaped-line painting.
struct ComposerTextElement {
    input: Entity<ComposerInput>,
    /// Max content height before internal scrolling kicks in.
    max_content_height: f32,
}

struct MentionPathTooltip {
    path: SharedString,
    /// Stable for one `Waiting → Visible` promotion; a later activation gets
    /// a new key and therefore exactly one fresh fade-in.
    activation: u64,
}

impl Render for MentionPathTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        motion::fade_quick(
            ("file-mention-path-tooltip", self.activation),
            div()
                .h(px(MENTION_TOOLTIP_HEIGHT))
                .max_w(px(480.0))
                .flex()
                .items_center()
                .px(px(8.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.surface_raised)
                .font_family(theme.font_mono.clone())
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(self.path.clone()),
        )
    }
}

struct ComposerTextPrepaint {
    cursor: Option<PaintQuad>,
    mention_quads: Vec<PaintQuad>,
    mention_hits: Vec<MentionHit>,
    selection_quads: Vec<PaintQuad>,
    /// Completion preview: window-space origin of the end-of-text caret plus
    /// the suffix to paint there (shaped at paint time — it never joins the
    /// content's own layout, so hit-testing and the caret ignore it).
    ghost: Option<(Point<Pixels>, SharedString)>,
}

impl IntoElement for ComposerTextElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl gpui::Element for ComposerTextElement {
    type RequestLayoutState = ();
    type PrepaintState = ComposerTextPrepaint;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        let input = self.input.clone();
        let text_style = window.text_style();
        let max_content = self.max_content_height;
        let layout_id =
            window.request_measured_layout(style, move |known, available, window, cx| {
                let width = known.width.unwrap_or(match available.width {
                    gpui::AvailableSpace::Definite(width) => width,
                    _ => px(320.0),
                });
                let content_height = input.update(cx, |input, cx| {
                    input.layout_text(width, &text_style, window, cx)
                });
                // Clamp to whichever is tighter: the input's own declared
                // ceiling (`max_content`, 240px for the chat composer, a
                // large override for the file editor) or the real available
                // height from the parent when GPUI reports one — a flex_1
                // container does, the chat composer's auto-height wrapper
                // generally doesn't. Without this second clamp, a large
                // `max_content` override would size the element past its
                // flex_1 parent's actual bounds: `clamp_scroll` then sees a
                // `bounds.size.height` equal to the full (unclamped) content
                // height, `input_max_scroll` computes zero, and internal
                // scrolling never engages — the excess just gets silently
                // cut off by the parent's `overflow_hidden` instead of
                // scrolling. Reading `available.height` here is what makes
                // the file editor's box actually fill and scroll instead of
                // rendering a short, stuck-at-the-top box in a mostly blank
                // pane (the bug this comment is fixing).
                let cap = match available.height {
                    gpui::AvailableSpace::Definite(h) => f32::from(h).min(max_content),
                    _ => max_content,
                };
                size(width, px(content_height.min(cap)))
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.input.update(cx, |input, cx| {
            let scrolled_v = input.clamp_scroll(f32::from(bounds.size.height));
            let scrolled_h = input.clamp_horizontal_scroll(f32::from(bounds.size.width));
            input.last_bounds = Some(bounds);
            if scrolled_v || scrolled_h {
                cx.emit(ComposerInputEvent::ViewportChanged);
            }
        });
        let input = self.input.read(cx);
        let scroll = px(input.scroll_top);
        let scroll_left = px(input.scroll_left);
        let origin = point(bounds.left() - scroll_left, bounds.top() - scroll);
        let selection_color = Theme::of(cx).selection;
        let caret_color = Theme::of(cx).caret;
        // The inline-code recipe: chips wash violet like `code` spans do.
        let mention_color = Theme::of(cx).code_wash;

        let mut mention_quads = Vec::new();
        let mut mention_hits = Vec::new();
        for (mention, display) in &input.projection.mentions {
            let target = MentionTooltipTarget {
                range: mention.range.clone(),
                path: SharedString::from(format!(
                    "{}{}",
                    mention.path,
                    if mention.is_dir { "/" } else { "" }
                )),
            };
            for local_bounds in input.bounds_for_display_range(display.clone()) {
                let chip_bounds = Bounds::new(
                    point(
                        origin.x + local_bounds.origin.x,
                        origin.y + local_bounds.origin.y + px(2.0),
                    ),
                    size(local_bounds.size.width, local_bounds.size.height - px(4.0)),
                );
                mention_quads.push(quad(
                    chip_bounds,
                    px(5.0),
                    mention_color,
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
                let above_anchor = chip_bounds.top() - px(MENTION_TOOLTIP_HEIGHT) - px(1.0);
                let anchor_y = if above_anchor >= px(0.0) {
                    above_anchor
                } else {
                    // GPUI positions at anchor + 1px; subtracting one keeps the
                    // below fallback flush so the pointer can enter the popup.
                    chip_bounds.bottom() - px(1.0)
                };
                let visible_bounds = chip_bounds.intersect(&bounds);
                if visible_bounds.size.width == px(0.0) || visible_bounds.size.height == px(0.0) {
                    continue;
                }
                mention_hits.push(MentionHit {
                    target: target.clone(),
                    bounds: visible_bounds,
                    // The fixed-height popup starts at anchor + 1px. Moving
                    // the anchor above the chip therefore yields conventional
                    // above-target placement without cursor tracking.
                    anchor: point(chip_bounds.left(), anchor_y),
                });
            }
        }
        let mut selection_quads = Vec::new();
        let mut cursor = None;
        if input.selected_range.is_empty() || input.display_is_placeholder {
            if let Some(p) = input.point_for_index(input.cursor_offset()) {
                cursor = Some(fill(
                    Bounds::new(
                        point(origin.x + p.x, origin.y + p.y),
                        size(px(2.0), input.line_height),
                    ),
                    caret_color,
                ));
            } else if input.display_is_placeholder {
                cursor = Some(fill(
                    Bounds::new(origin, size(px(2.0), input.line_height)),
                    caret_color,
                ));
            }
        } else if let (Some(start), Some(end)) = (
            input.point_for_index(input.selected_range.start),
            input.point_for_index(input.selected_range.end),
        ) {
            let lh = input.line_height;
            if start.y == end.y {
                selection_quads.push(fill(
                    Bounds::from_corners(
                        point(origin.x + start.x, origin.y + start.y),
                        point(origin.x + end.x, origin.y + start.y + lh),
                    ),
                    selection_color,
                ));
            } else {
                // First visual row, full middle rows, last visual row.
                selection_quads.push(fill(
                    Bounds::from_corners(
                        point(origin.x + start.x, origin.y + start.y),
                        point(bounds.right(), origin.y + start.y + lh),
                    ),
                    selection_color,
                ));
                if end.y > start.y + lh {
                    selection_quads.push(fill(
                        Bounds::from_corners(
                            point(origin.x, origin.y + start.y + lh),
                            point(bounds.right(), origin.y + end.y),
                        ),
                        selection_color,
                    ));
                }
                selection_quads.push(fill(
                    Bounds::from_corners(
                        point(origin.x, origin.y + end.y),
                        point(origin.x + end.x, origin.y + end.y + lh),
                    ),
                    selection_color,
                ));
            }
        }
        let tooltip = input.visible_mention_tooltip();
        if let Some((_target, anchor, _activation, view)) = tooltip {
            let view = view.into();
            let input = self.input.clone();
            window.set_tooltip(AnyTooltip {
                view,
                mouse_position: anchor,
                check_visible_and_update: Rc::new(move |popup, window, cx| {
                    input.update(cx, |input, _| {
                        input.check_mention_tooltip_visibility(popup, window.mouse_position())
                    })
                }),
            });
        }
        // The ghost only shows where accepting it would insert: a collapsed
        // caret at the end of real (non-placeholder, non-IME) text.
        let ghost = input
            .ghost
            .clone()
            .filter(|g| {
                !g.is_empty()
                    && !input.display_is_placeholder
                    && input.marked_range.is_none()
                    && input.selected_range.is_empty()
                    && input.cursor_offset() == input.content.len()
            })
            .and_then(|g| {
                input
                    .point_for_index(input.content.len())
                    .map(|p| (point(origin.x + p.x, origin.y + p.y), g))
            });
        ComposerTextPrepaint {
            cursor,
            mention_quads,
            mention_hits,
            selection_quads,
            ghost,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        self.input.update(cx, |input, _| {
            input.set_mention_hits(prepaint.mention_hits.clone())
        });
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let input = self.input.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                input.update(cx, |input, cx| input.on_mouse_move(event, cx));
            }
        });

        // WrappedLine isn't Clone — temporarily take the shaped lines out of the
        // entity for painting, then put them back for mouse mapping.
        let (lines, line_height, scroll, scroll_left) = self.input.update(cx, |input, _| {
            (
                std::mem::take(&mut input.last_lines),
                input.line_height,
                input.scroll_top,
                input.scroll_left,
            )
        });

        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for quad in prepaint.mention_quads.drain(..) {
                window.paint_quad(quad);
            }
            for quad in prepaint.selection_quads.drain(..) {
                window.paint_quad(quad);
            }
            let mut y = bounds.top() - px(scroll);
            for line in &lines {
                let height = line.size(line_height).height;
                let _ = line.paint(
                    point(bounds.left() - px(scroll_left), y),
                    line_height,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                );
                y += height;
            }
            if let Some((ghost_origin, ghost)) = prepaint.ghost.take() {
                let style = window.text_style();
                let font_size = style.font_size.to_pixels(window.rem_size());
                let run = TextRun {
                    len: ghost.len(),
                    font: style.font(),
                    color: Theme::of(cx).text_faint,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window
                    .text_system()
                    .shape_line(ghost, font_size, &[run], None);
                // (Clipping comes from the surrounding content mask.)
                let _ = line.paint(
                    ghost_origin,
                    line_height,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            // Caret only when this input is actually focused in an active
            // window (Electron hides it on window deactivation too), and only
            // in the "on" blink phase — solid while typing, ~500ms blink idle.
            if self
                .input
                .update(cx, |input, cx| input.caret_shown(window, cx))
                && let Some(cursor) = prepaint.cursor.take()
            {
                window.paint_quad(cursor);
            }
        });
        self.input.update(cx, |input, _| {
            input.last_lines = lines;
        });
    }
}

impl Render for ComposerInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let menu_theme = Theme::of(cx).clone();
        let context_menu = self.render_context_menu(&menu_theme, cx);
        let theme = Theme::of(cx);
        let text_color = if self.content.is_empty() {
            theme.text_faint
        } else {
            theme.text
        };
        div()
            .key_context(self.key_context)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_doc_start))
            .on_action(cx.listener(Self::select_doc_end))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::mention_tab))
            .on_action(cx.listener(Self::mention_escape))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::delete_to_line_end))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .w_full()
            .text_size(px(INPUT_TEXT_SIZE))
            .line_height(px(INPUT_LINE_HEIGHT))
            .text_color(text_color)
            .font_family(theme.font_sans.clone())
            .child(ComposerTextElement {
                input: cx.entity(),
                // Internal scrolling once content exceeds this input's
                // configured ceiling (see `max_content_height`'s doc comment
                // — the chat composer's default vs. the file editor's
                // override).
                max_content_height: self.max_content_height,
            })
            .when_some(context_menu, |el, menu| el.child(menu))
    }
}

// ---------------------------------------------------------------------------
// Composer wrapper
// ---------------------------------------------------------------------------

/// Events the shell listens for.
#[derive(Debug, Clone)]
pub enum ComposerEvent {
    /// A prompt was sent optimistically — give the transcript its exact row
    /// identity so it can anchor the prompt at the top with the reply's
    /// reserved space below it.
    Sent { chat_id: String, message_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MentionToken {
    range: Range<usize>,
    query: String,
}

/// The `@` must begin a token. This intentionally excludes `name@example.com`
/// and ordinary words while allowing punctuation such as `(@src`.
fn mention_token(text: &str, cursor: usize) -> Option<MentionToken> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let token_start = text[..cursor]
        .char_indices()
        .rev()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(at + ch.len_utf8()))
        .unwrap_or(0);
    let relative_at = text[token_start..cursor].rfind('@')?;

    let at = token_start + relative_at;
    let valid_boundary = at == 0
        || text[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_whitespace() || matches!(ch, '(' | '[' | '{'));
    if text[at + 1..cursor].contains('@') || !valid_boundary {
        return None;
    }
    let end = text[cursor..]
        .char_indices()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(cursor + at))
        .unwrap_or(text.len());
    Some(MentionToken {
        range: at..end,
        query: text[at + 1..cursor].to_string(),
    })
}

/// The `/` must open the input: slash commands are whole-prompt prefixes
/// (`/compact`, `/goal ship it`), so only the first token triggers, and a
/// query containing another `/` (a typed path) never does.
fn slash_token(text: &str, cursor: usize) -> Option<MentionToken> {
    if cursor > text.len() || !text.is_char_boundary(cursor) || !text.starts_with('/') {
        return None;
    }
    let end = text
        .char_indices()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(at))
        .unwrap_or(text.len());
    // Cursor outside the command token (typing the argument): popup closed.
    if cursor == 0 || cursor > end {
        return None;
    }
    let query = &text[1..cursor];
    if query.contains('/') {
        return None;
    }
    Some(MentionToken {
        range: 0..end,
        query: query.to_string(),
    })
}

/// Parse a Komet-owned command.  Native agent commands are intentionally not
/// parsed here: if Komet does not recognize the complete command, the text is
/// sent unchanged to the agent (the issue #42 fallback rule).
fn parse_komet_command(text: &str) -> Option<(&str, Option<&str>)> {
    let mut words = text.trim().splitn(2, char::is_whitespace);
    let command = words.next()?.strip_prefix('/')?;
    let argument = words
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    matches!(
        command,
        "new" | "worktree" | "prompt" | "attach" | "model" | "sandbox" | "mcp"
    )
    .then_some((command, argument))
}

fn parse_sandbox_level(argument: Option<&str>) -> Option<komet_proto::SandboxLevel> {
    let value = argument?.trim().to_ascii_lowercase();
    match value.as_str() {
        "ro" | "read-only" | "readonly" | "read" => Some(komet_proto::SandboxLevel::ReadOnly),
        "workspace" | "workspace-write" | "write" => {
            Some(komet_proto::SandboxLevel::WorkspaceWrite)
        }
        "danger" | "full" | "danger-full-access" | "yolo" => {
            Some(komet_proto::SandboxLevel::DangerFullAccess)
        }
        _ => None,
    }
}

/// What `/prompt …` asks for. `save`/`delete` manage the library; anything
/// else is the name of a snippet to insert.
enum PromptAction<'a> {
    Insert(&'a str),
    Save {
        name: &'a str,
        harness: Option<&'a str>,
        body: &'a str,
    },
    Delete(&'a str),
}

fn parse_prompt_action(argument: &str) -> PromptAction<'_> {
    let argument = argument.trim();
    if let Some(rest) = argument.strip_prefix("save ")
        && let Some((head, body)) = rest.split_once('=')
    {
        let mut words = head.split_whitespace();
        if let (Some(name), Some(body)) =
            (words.next(), Some(body.trim()).filter(|b| !b.is_empty()))
        {
            let harness = words.next().and_then(|word| word.strip_prefix('@'));
            return PromptAction::Save {
                name,
                harness,
                body,
            };
        }
    }
    if let Some(name) = argument.strip_prefix("delete ") {
        return PromptAction::Delete(name.trim());
    }
    PromptAction::Insert(argument)
}

fn with_komet_commands(
    mut commands: Vec<SlashCommand>,
    prompts: impl IntoIterator<Item = (String, Option<String>)>,
    harness: HarnessId,
) -> Vec<SlashCommand> {
    for (name, description, input_hint) in [
        ("new", "Open a new chat", None),
        ("worktree", "Choose a checkout or worktree", None),
        ("prompt", "Insert a saved prompt", Some("[name]")),
        ("attach", "Attach files", None),
        ("model", "Choose the chat model", Some("[name]")),
        ("sandbox", "Change access mode", Some("[level]")),
        (
            "mcp",
            "Send one prompt with Komet MCP enabled",
            Some("<prompt>"),
        ),
    ] {
        if !commands.iter().any(|command| command.name == name) {
            commands.push(SlashCommand {
                name: name.into(),
                description: format!("Komet · {description}"),
                input_hint: input_hint.map(str::to_owned),
                source: CommandSource::Custom,
                ..SlashCommand::default()
            });
        }
    }
    for (prompt_name, prompt_harness) in prompts {
        if let Some(tag) = prompt_harness
            && !tag.eq_ignore_ascii_case(crate::settings::providers::cli_name(harness))
        {
            continue;
        }
        let name = format!("prompt {prompt_name}");
        if !commands.iter().any(|command| command.name == name) {
            commands.push(SlashCommand {
                name,
                description: "Komet · Insert saved prompt".into(),
                input_hint: None,
                source: CommandSource::Custom,
                ..SlashCommand::default()
            });
        }
    }
    commands
}

/// Cache key for advertised commands: harness + the chat project's cwd.
type SlashCacheKey = (HarnessId, Option<String>);

/// Slash-command completion state: like [`FileMentionState`] but the
/// candidate list is fetched once per harness + project (`ListCommands`) and
/// filtered locally per keystroke — no RPC, debounce, or skeleton churn while
/// typing.
#[derive(Debug, Clone, Default)]
struct SlashState {
    token: Option<MentionToken>,
    /// Indices into the cached command list, filter-ranked for the query.
    filtered: Vec<usize>,
    active: Option<usize>,
    /// Harness + cwd the popup is showing commands for (cache key).
    key: Option<SlashCacheKey>,
    request: u64,
    loading: bool,
    error: Option<SharedString>,
    dismissed: Option<(Range<usize>, String)>,
}

#[derive(Debug, Clone, Default)]
struct FileMentionState {
    token: Option<MentionToken>,
    results: Vec<FileSearchMatch>,
    active: Option<usize>,
    request: u64,
    loading: bool,
    /// Why the last search failed, for the popup. A failure MUST NOT render
    /// as "No matching files": cross-device searches fail for reasons the
    /// user can act on (host daemon too old for `SearchFiles`, device
    /// offline), and the empty state hid them (user report).
    error: Option<SharedString>,
    /// Full token text, not just the cursor-relative query: moving within a
    /// dismissed token keeps it closed, while any edit re-enables completion.
    dismissed: Option<(Range<usize>, String)>,
}

fn mention_response_is_current(state: &FileMentionState, request: u64) -> bool {
    state.request == request && state.token.is_some()
}

/// A failed file search, translated for the popup. `UnknownMethod` is the
/// version-skew case: `SearchFiles` shipped after v0.1.9, so a session hosted
/// by a device on an older daemon answers "unknown method" while the same
/// search works for local sessions.
fn mention_error_message(err: &RpcError) -> SharedString {
    match err {
        RpcError::UnknownMethod(_) => {
            "The session's device runs an older Komet — update it to search its files".into()
        }
        RpcError::Transport(_) | RpcError::Closed => "The session's device is unreachable".into(),
        RpcError::BadParams(_) | RpcError::Failed(_) | RpcError::Unsupported(_) => {
            "File search failed".into()
        }
    }
}

/// A prompt held in the local UI queue while an agent turn is live.
/// Drained automatically when the session transitions to Completed/Aborted.
#[derive(Clone)]
struct QueuedPrompt {
    text: String,
    steer: bool,
    staged: Vec<StagedAttachment>,
    /// Éléments « Add element » indexés pendant la capture (même cycle de
    /// vie que les pièces jointes : vidés à l'envoi, rendus à la file).
    elements: Vec<ElementContext>,
    use_mcp: bool,
}

pub struct Composer {
    state: Entity<AppState>,
    input: Entity<ComposerInput>,
    /// Picker controls for the selected chat; on the new-session canvas, the
    /// shell moves draft controls above the prompt with the target selectors.
    pickers: Entity<Pickers>,
    /// Draft checkout controls move above the composer on the home canvas;
    /// agent/model controls remain in the composer action row.
    home_canvas: bool,
    /// Right-pane second chat: this composer owns its chat key and never
    /// selects a chat globally (which would redirect the main conversation).
    side: bool,
    /// Draft text per chat key ("" = new-chat canvas), surviving navigation.
    drafts: HashMap<String, String>,
    voice_data_dir: Option<PathBuf>,
    voice_model: crate::voice::VoiceModel,
    voice_capture: Option<crate::voice::VoiceCapture>,
    voice_target_key: Option<String>,
    voice_transcribing: bool,
    /// Waveform history for the recording bar (openbot `levels`).
    voice_levels: crate::voice::VoiceLevels,
    /// Take start — drives the remaining-time countdown.
    voice_started_at: Option<Instant>,
    /// Incremented on every start/cancel so a stale transcriber task can
    /// never insert or clean up a newer session's state.
    voice_session: u64,
    /// In-flight button → bar morph (one per flip; manual drive like
    /// [`FlipMorph`], frames requested while active).
    voice_morph: Option<VoiceMorph>,
    /// Morph progress actually rendered last frame — a flip morphs from here.
    voice_bar_t: f32,
    /// Last user prompt sent as a full turn (steers excluded): the error
    /// chip's Réessayer action resubmits it verbatim.
    last_sent: Option<String>,
    /// Staged-but-unsent attachments per chat key (use-attachments.ts `stash`):
    /// navigating away and back restores them; memory-only, like the original.
    attachments: HashMap<String, Vec<StagedAttachment>>,
    /// Éléments de page indexés via « Add element » du navigateur, par chat :
    /// pastilles `<browser-element>` sérialisées dans le prompt au send.
    elements: HashMap<String, Vec<ElementContext>>,
    /// The staged attachment being viewed full-size (click a thumbnail).
    preview: Option<attachments::PreviewImage>,
    /// Focused while the lightbox is open so Escape reaches it; the input
    /// gets focus back on close.
    preview_focus: FocusHandle,
    /// Focus grab deferred to the next render (open sites don't all have a
    /// `Window` — the `KOMET_ATTACH_PREVIEW` boot knob opens in `new`).
    preview_focus_pending: bool,
    /// In-flight file-picker prompt (paperclip).
    picker_task: Option<Task<()>>,
    attach_menu_open: bool,
    access_menu_open: bool,
    mention_task: Option<Task<()>>,
    mention_scroll: gpui::ScrollHandle,
    mention: FileMentionState,
    slash_task: Option<Task<()>>,
    slash_scroll: gpui::ScrollHandle,
    slash: SlashState,
    /// Advertised commands per harness + project cwd (one `ListCommands` per
    /// key per composer lifetime; the engine caches discovery on its side).
    slash_cache: HashMap<SlashCacheKey, Vec<SlashCommand>>,
    current_key: String,
    sending: bool,
    /// MCP servers are injected only for the next prompt when explicitly armed.
    use_mcp_next_prompt: bool,
    last_sent_used_mcp: bool,
    failure: Option<SharedString>,
    wizard: Option<Wizard>,
    wizard_focus: FocusHandle,
    /// The dock's own "Other" field. The prompt input stays the prompt: a
    /// pending question never borrows it, so steering and typing keep working.
    wizard_input: Entity<ComposerInput>,
    permission_focus: FocusHandle,
    /// Highlighted action on the approval card (Tab/Shift-Tab). `None` = no
    /// explicit pick, so Enter takes the plain Allow.
    permission_cursor: Option<usize>,
    /// The request `permission_cursor` belongs to. A request resolved elsewhere
    /// (watchdog auto-deny, another device) never runs `answer_permission`, so
    /// the cursor is dropped when the pending id changes — a stale highlight
    /// must not make the next card's Enter deny.
    permission_cursor_for: Option<String>,
    /// Set by send/answer/decision so the next paint hands the keyboard back to
    /// the prompt (no action can leave focus on a retired surface).
    refocus_input_pending: bool,
    /// Requests already answered locally (suppresses the panel until the doc
    /// frame marks them resolved).
    answered_requests: HashSet<String>,
    advance_task: Option<Task<()>>,
    send_task: Option<Task<()>>,
    /// Countdown ticker for the permission watchdog, tagged with the deadline
    /// it serves: a new deadline replaces it, and no pending permission (or
    /// the same deadline already running) leaves it alone.
    permission_tick: Option<(i64, Task<()>)>,
    // -- compact/expanded flip state (hysteresis; see `composer_flip`) --
    /// Current layout mode (persisted across frames — never derived fresh).
    expanded_mode: bool,
    /// `layout_epoch` of the measurement that caused the last flip: the flip is
    /// re-evaluated only after the input has been laid out in the new mode, so
    /// at most one flip can happen per layout pass.
    flip_epoch: u64,
    /// Compact-mode input capacity, learned while compact (layout-stable).
    compact_capacity: f32,
    /// Input width first measured after expanding — container-width deltas
    /// while expanded shift `compact_capacity` by the same amount.
    expanded_anchor: f32,
    /// Last input width seen in the current mode (resize detection).
    last_seen_width: f32,
    /// Set while an interactive resize is in flight; mode is frozen until
    /// widths have settled for [`RESIZE_SETTLE_MS`].
    width_changed_at: Option<Instant>,
    settle_task: Option<Task<()>>,
    /// In-flight compact↔expanded morph (one per committed flip; manual
    /// drive — see [`FlipMorph`]).
    flip_morph: Option<FlipMorph>,
    /// Pill height actually rendered last frame — a committed flip morphs
    /// from here, so mid-flight reversals hand off without a jump.
    last_rendered_height: f32,
    /// Monotonic clock anchor for the morph timeline.
    morph_clock: Instant,
    /// Set on every session/route change: flips committed before this instant
    /// SNAP instead of morphing (see [`ROUTE_SNAP_MS`]).
    route_snap_until: Option<Instant>,
    escape_stop_armed_at: Option<Instant>,
    /// Clears a stale arming hint once its 3-second stop window lapses
    /// (while the run stays live the hint must not linger forever).
    escape_hint_task: Option<Task<()>>,
    /// Local UI prompt queue: prompts captured while a session turn is live.
    /// Drained in FIFO order as soon as the session becomes idle again.
    /// Cleared when navigating to a different chat.
    prompt_queue: VecDeque<QueuedPrompt>,
    _observe: Subscription,
    _pickers_observe: Subscription,
    _input_events: Subscription,
    _wizard_input_events: Subscription,
}

impl EventEmitter<ComposerEvent> for Composer {}

/// The level the access chip moves to on click.
fn next_access(level: komet_proto::SandboxLevel) -> komet_proto::SandboxLevel {
    match level {
        komet_proto::SandboxLevel::WorkspaceWrite => komet_proto::SandboxLevel::DangerFullAccess,
        komet_proto::SandboxLevel::DangerFullAccess => komet_proto::SandboxLevel::ReadOnly,
        komet_proto::SandboxLevel::ReadOnly => komet_proto::SandboxLevel::WorkspaceWrite,
    }
}

impl Composer {
    pub fn configure_voice(
        &mut self,
        data_dir: PathBuf,
        model: crate::voice::VoiceModel,
        cx: &mut Context<Self>,
    ) {
        self.voice_data_dir = Some(data_dir);
        self.voice_model = model;
        cx.notify();
    }

    /// Keep draft checkout controls above the composer on the home canvas.
    pub fn set_home_canvas(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.home_canvas != visible {
            self.home_canvas = visible;
            cx.notify();
        }
    }

    /// Pin this composer to the right pane's second chat. Its key is the
    /// new-chat canvas until the first send, then that chat alone.
    pub fn set_side_chat(&mut self, cx: &mut Context<Self>) {
        self.side = true;
        self.current_key = String::new();
        cx.notify();
    }

    /// The side chat just landed: keep its key so follow-up prompts steer the
    /// same session, without ever selecting it in the main view.
    pub fn set_side_chat_id(&mut self, chat_id: String, cx: &mut Context<Self>) {
        if self.side {
            self.current_key = chat_id;
            cx.notify();
        }
    }

    /// Advance the access chip. In an existing chat the new level is saved to
    /// that chat, so it reopens at this level on every device. On the new-chat
    /// screen it applies to the draft only and leaves the Security default as is.
    fn cycle_access_mode(&mut self, cx: &mut Context<Self>) {
        let next = next_access(self.state.read(cx).access_mode);
        self.set_access_mode(next, cx);
    }

    fn set_access_mode(&mut self, level: komet_proto::SandboxLevel, cx: &mut Context<Self>) {
        if !self.side && self.state.read(cx).selected_chat.is_some() {
            self.pickers
                .update(cx, |pickers, cx| pickers.set_chat_sandbox(level, cx));
        }
        // Also set it directly: a chat without a saved configuration (unknown
        // harness) cannot be written, but its next message still uses this level.
        self.state.update(cx, |state, cx| {
            state.set_access_mode(level);
            cx.notify();
        });
        self.access_menu_open = false;
        cx.notify();
    }

    fn voice_morph_flip(&mut self, opening: bool, cx: &mut Context<Self>) {
        if motion::reduced_motion(cx) {
            self.voice_morph = None;
            self.voice_bar_t = if opening { 1.0 } else { 0.0 };
            return;
        }
        self.voice_morph = Some(VoiceMorph {
            from: self.voice_bar_t,
            start: Instant::now(),
            opening,
        });
    }

    fn voice_elapsed_seconds(&self) -> u32 {
        self.voice_started_at.map_or(0, |started| {
            started.elapsed().as_secs().min(u32::MAX as u64) as u32
        })
    }

    /// Stop the take and let the transcriber drain the tail (openbot
    /// `onFinish`): the bar morphs shut while `voice_transcribing` shows.
    fn finish_dictation(&mut self, cx: &mut Context<Self>) {
        let Some(capture) = self.voice_capture.take() else {
            return;
        };
        self.voice_transcribing = true;
        self.voice_started_at = None;
        self.voice_levels.clear();
        self.voice_morph_flip(false, cx);
        if let Err(err) = capture.stop() {
            self.failure = Some(err.to_string().into());
        }
        cx.notify();
    }

    /// Abandon the take without transcribing (openbot `onCancel`): dropping
    /// the capture stops the stream; bumping `voice_session` makes the
    /// transcriber task discard the drained tail instead of inserting it.
    fn cancel_dictation(&mut self, cx: &mut Context<Self>) {
        if self.voice_capture.is_none() {
            return;
        }
        self.voice_session += 1;
        self.voice_capture = None;
        self.voice_transcribing = false;
        self.voice_started_at = None;
        self.voice_levels.clear();
        self.voice_morph_flip(false, cx);
        cx.notify();
    }

    fn toggle_dictation(&mut self, cx: &mut Context<Self>) {
        if self.voice_capture.is_some() {
            self.finish_dictation(cx);
            return;
        }

        if self.voice_transcribing {
            return;
        }
        let Some(data_dir) = self.voice_data_dir.as_ref() else {
            self.failure = Some("Voice settings are not initialized".into());
            cx.notify();
            return;
        };
        if !self.voice_model.is_installed(data_dir) {
            self.failure =
                Some("Download a voice model in Settings → Voice before dictating".into());
            cx.notify();
            return;
        }
        let capture = match crate::voice::VoiceCapture::start() {
            Ok(capture) => capture,
            Err(err) => {
                self.failure = Some(err.to_string().into());
                cx.notify();
                return;
            }
        };
        let transcript_rx =
            match capture.start_live_transcription(self.voice_model, data_dir.clone()) {
                Ok(receiver) => receiver,
                Err(err) => {
                    self.failure = Some(err.to_string().into());
                    cx.notify();
                    return;
                }
            };
        let target_key = self.current_key.clone();
        self.voice_capture = Some(capture);
        self.voice_target_key = Some(target_key.clone());
        self.voice_started_at = Some(Instant::now());
        self.voice_levels.clear();
        self.voice_session += 1;
        let session = self.voice_session;
        self.failure = None;
        self.voice_morph_flip(true, cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut transcript_rx = transcript_rx;
            while let Some(transcript) = transcript_rx.recv().await {
                let target_key = target_key.clone();
                let update = this.update(cx, |this, cx| {
                    if this.voice_session != session {
                        return;
                    }
                    match transcript {
                        Ok(recognized) => {
                            let (draft, cursor, is_current) = if this.current_key == target_key {
                                let input = this.input.read(cx);
                                (input.text().to_owned(), input.cursor_offset(), true)
                            } else {
                                let draft =
                                    this.drafts.get(&target_key).cloned().unwrap_or_default();
                                let cursor = draft.len();
                                (draft, cursor, false)
                            };
                            let updated = insert_dictation_text(&draft, cursor, &recognized);
                            this.drafts.insert(target_key, updated.clone());
                            if is_current {
                                this.input.update(cx, |input, cx| {
                                    input.set_text(updated, cx);
                                });
                            }
                            this.failure = None;
                        }
                        Err(message) => {
                            this.failure = Some(message.into());
                            this.voice_capture.take();
                            this.voice_transcribing = true;
                        }
                    }
                });
                if update.is_err() {
                    tracing::debug!("composer closed before live transcription completed");
                    return;
                }
            }
            let update = this.update(cx, |this, cx| {
                if this.voice_session != session {
                    return;
                }
                this.voice_capture.take();
                this.voice_transcribing = false;
                this.voice_target_key = None;
                cx.notify();
            });
            if update.is_err() {
                tracing::debug!("composer closed before live transcription completed");
            }
        })
        .detach();
        // Waveform + countdown ticker: 50ms matches the composer pill cadence
        // and keeps `input_level()` (a 100ms RMS window) smooth. Reaching the
        // capture limit finishes the take exactly like the finish button.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let keep_running = this
                    .update(cx, |this, cx| {
                        let Some(level) = this
                            .voice_capture
                            .as_ref()
                            .map(|capture| capture.input_level())
                        else {
                            return false;
                        };
                        this.voice_levels.push_rms(level);
                        if this.voice_elapsed_seconds() >= crate::voice::MAX_CAPTURE_SECONDS {
                            this.finish_dictation(cx);
                            return false;
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        })
        .detach();
    }

    fn render_voice_button(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::of(cx);
        let recording = self.voice_capture.is_some();
        let transcribing = self.voice_transcribing;
        // Advance the button → bar morph (manual drive, like FlipMorph): the
        // elastic 600ms open overshoots slightly, the 360ms close eases out.
        if let Some(morph) = self.voice_morph {
            self.voice_bar_t = morph.value(Instant::now());
            if morph.done(Instant::now()) {
                self.voice_morph = None;
            } else {
                window.request_animation_frame();
            }
        }
        let morph_t = self.voice_bar_t;
        let phase = if recording {
            crate::voice::DictationPhase::Recording
        } else if transcribing {
            crate::voice::DictationPhase::Transcribing
        } else {
            crate::voice::DictationPhase::Idle
        };
        let bar_active = recording || morph_t > 0.0;
        if !bar_active {
            let icon_color = theme.text_muted;
            return div()
                .id("composer-dictation")
                .aria_label(phase.aria_label())
                .size(px(28.0))
                .flex_none()
                .rounded_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .text_color(icon_color)
                .when(!transcribing, |el| {
                    el.cursor_pointer()
                        .hover(|style| style.bg(crate::theme::ink(0.10)))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_dictation(cx)))
                })
                .when(transcribing, |el| el.opacity(0.55))
                .child(
                    icon(icons::MICROPHONE)
                        .size(px(15.0))
                        .text_color(icon_color),
                )
                .into_any_element();
        }

        // Recording bar (openbot `.voice-recording-status`): the 28px slot
        // grows to 152px — 188px while the last-15s countdown is up — with the
        // waveform, remaining time and the cancel/finish pair inside.
        let limit = crate::voice::voice_limit(self.voice_elapsed_seconds());
        let bar_target = if limit.counting_down { 188.0 } else { 152.0 };
        let width = motion::lerp(28.0, bar_target, morph_t);
        let levels = self.voice_levels.padded();
        let remaining = limit.remaining_seconds;
        let bar = div()
            .id("composer-dictation")
            .aria_label(phase.aria_label())
            .h(px(28.0))
            .w(px(width))
            .flex_none()
            .overflow_hidden()
            .rounded_full()
            .flex()
            .flex_row()
            .items_center()
            .when(recording, |el| el.bg(theme.accent.opacity(0.14)))
            .when(!recording, |el| el.justify_end());
        if !recording {
            // Exit morph: the slot collapses back onto the plain mic button.
            return bar
                .child(
                    div()
                        .size(px(28.0))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(transcribing, |el| el.opacity(0.55))
                        .child(
                            icon(icons::MICROPHONE)
                                .size(px(15.0))
                                .text_color(theme.text_muted),
                        ),
                )
                .into_any_element();
        }
        let cancel_color =
            motion::hover_blend("composer-voice-cancel", theme.text_muted, theme.text);
        bar.child(
            div()
                .w_full()
                .h_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .pl(px(12.0))
                .pr(px(3.0))
                .with_animation(
                    "composer-voice-status-in",
                    motion::VOICE_CONTENT_IN.animation(),
                    |el, t| el.opacity(t),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(20.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.0))
                                .children(levels.iter().map(|&level| {
                                    div()
                                        .flex_none()
                                        .w(px(3.0))
                                        .h(px(3.0 + level * 15.0))
                                        .rounded_full()
                                        .bg(theme.text)
                                })),
                        ),
                )
                .when(limit.counting_down, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(12.0))
                            .text_color(if limit.warning {
                                theme.warning
                            } else {
                                theme.text
                            })
                            .child(SharedString::from(format!(
                                "{}:{:02}",
                                remaining / 60,
                                remaining % 60
                            ))),
                    )
                })
                .child(
                    div()
                        .id("composer-voice-cancel")
                        .size(px(22.0))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(cancel_color)
                        .on_hover(motion::hover_listener(
                            "composer-voice-cancel",
                            cx.entity_id(),
                        ))
                        .hover(|style| style.bg(crate::theme::ink(0.10)))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_dictation(cx)))
                        .child(
                            icon(icons::WINDOW_CLOSE)
                                .size(px(13.0))
                                .text_color(cancel_color),
                        ),
                )
                .child(
                    div()
                        .id("composer-voice-finish")
                        .size(px(22.0))
                        .flex_none()
                        .rounded_full()
                        .bg(theme.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.85))
                        .on_click(cx.listener(|this, _, _, cx| this.finish_dictation(cx)))
                        .child(
                            icon(icons::CHECK)
                                .size(px(14.0))
                                .text_color(theme.on_accent),
                        ),
                ),
        )
        .into_any_element()
    }

    /// Permission selector shared by the compact and expanded composer bars.
    fn render_access_mode_control(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use komet_proto::SandboxLevel as Level;

        let level = self.state.read(cx).access_mode;
        let label = crate::settings::security::level_title(level);
        let (glyph, color) = match level {
            Level::ReadOnly => (icons::EYE, theme.accent),
            Level::WorkspaceWrite => (icons::SHIELD, theme.accent),
            Level::DangerFullAccess => (icons::DANGER_TRIANGLE, theme.warning),
        };
        let chip = div()
            .id("composer-access-mode")
            .relative()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .text_size(px(12.0))
            .text_color(color)
            .cursor_pointer()
            .hover(|style| style.opacity(0.8))
            .on_click(cx.listener(|this, _, _, cx| {
                this.access_menu_open = !this.access_menu_open;
                cx.notify();
            }))
            .child(icon(glyph).size(px(13.0)).flex_none().text_color(color))
            .child(label);
        let chip = chip.child(
            icon(icons::ALT_ARROW_DOWN)
                .size(px(12.0))
                .flex_none()
                .text_color(color.opacity(0.75)),
        );

        if !self.access_menu_open {
            return chip.into_any_element();
        }

        let mut menu = crate::popover::popover_card(theme)
            .w(px(340.0))
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.access_menu_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .px(px(8.0))
                    .py(px(7.0))
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child("Choose agent access"),
            );

        let options = [
            (Level::ReadOnly, icons::EYE),
            (Level::WorkspaceWrite, icons::SHIELD),
            (Level::DangerFullAccess, icons::DANGER_TRIANGLE),
        ];
        for (index, (option, glyph)) in options.into_iter().enumerate() {
            let selected = option == level;
            let title = crate::settings::security::level_title(option);
            let description = crate::settings::security::level_description(option);
            let icon_color = if option == Level::DangerFullAccess {
                theme.warning
            } else {
                theme.text_muted
            };
            menu = menu.child(
                crate::popover::menu_row(
                    theme,
                    false,
                    format!("composer-access-option-{index}"),
                    cx.entity_id(),
                )
                .id(("composer-access-option", index))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_access_mode(option, cx);
                }))
                .child(icon(glyph).size(px(14.0)).flex_none().text_color(
                    if selected && option != Level::DangerFullAccess {
                        theme.accent
                    } else {
                        icon_color
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(if selected {
                                    gpui::FontWeight::MEDIUM
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if option == Level::DangerFullAccess {
                                    theme.warning
                                } else {
                                    theme.text
                                })
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted)
                                .child(description),
                        ),
                )
                .when(selected, |row| {
                    row.child(icon(icons::CHECK).size(px(13.0)).text_color(theme.accent))
                }),
            );
        }

        chip.child(crate::popover::anchored_menu_above(
            "composer-access-menu",
            menu.into_any_element(),
            None,
        ))
        .into_any_element()
    }

    /// The picker entity, for the shell's canvas target selectors.
    pub fn pickers(&self) -> &Entity<Pickers> {
        &self.pickers
    }

    /// Queue a prompt as a new turn (in-place prompt Edit → Send).
    pub fn submit_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.submit_text_with_mcp_option(text, false, None, cx);
    }

    /// Queue a prompt as a new turn with Komet Pilot's MCP tools enabled.
    pub fn submit_text_with_mcp(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.submit_text_with_mcp_option(text, true, None, cx);
    }

    /// Queue a Komet Pilot prompt using the explicitly selected agent/model.
    pub fn submit_text_with_mcp_and_model(
        &mut self,
        text: impl Into<String>,
        harness: HarnessId,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.submit_text_with_mcp_option(text, true, Some((harness, model)), cx);
    }

    fn submit_text_with_mcp_option(
        &mut self,
        text: impl Into<String>,
        use_mcp: bool,
        model_override: Option<(HarnessId, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        let text = text.into().trim().to_string();
        // A pending question no longer blocks the composer: steering (or
        // queueing) while the agent waits is exactly what the dock is for.
        if text.is_empty() || self.sending || self.send_blocked(cx) {
            return;
        }
        if self.run_live(cx) {
            self.interrupt(cx);
        }
        // The text was handed in, not typed: a draft in the input is not its
        // owner, so the send must leave the input and its files alone.
        self.send(text, false, false, use_mcp, model_override, cx);
    }

    pub fn stage_action_prompt(&mut self, prompt: impl Into<String>, cx: &mut Context<Self>) {
        let prompt = prompt.into();
        self.input.update(cx, |input, cx| {
            input.set_text(append_action_prompt(input.text(), prompt), cx);
        });
    }

    /// Add a transcript excerpt to the draft as a quoted block and focus it.
    pub fn quote_transcript_text(
        &mut self,
        quoted: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = self.input.update(cx, |input, cx| {
            input.append_transcript_quote(quoted, cx);
            input.focus_handle.clone()
        });
        window.focus(&focus, cx);
    }

    /// Resubmit the last full-turn prompt verbatim (the error chip's
    /// Réessayer action). No-op when nothing was sent yet; `submit_text`
    /// re-applies the sending/blocked guards.
    pub fn resubmit_last(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.last_sent.clone() {
            self.send(text, false, false, self.last_sent_used_mcp, None, cx);
        }
    }

    /// In-place Edit → Send on an already-sent prompt (transcript bubble).
    /// Truncates the transcript from the target prompt onwards and dispatches a fresh run.
    pub fn submit_edit(
        &mut self,
        target_message_id: String,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let text = text.into().trim().to_string();
        if text.is_empty() || self.sending || self.send_blocked(cx) {
            return;
        }
        self.send_edit(target_message_id, text, cx);
    }

    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            let mut input = ComposerInput::new("Do anything…", cx);
            input.enable_mentions();
            input
        });
        let pickers = cx.new(|cx| Pickers::new(state.clone(), cx));
        // The footer toolbar (checkout kind + ref picker) is rendered INLINE
        // by the composer from picker state — a pickers-side notify (refs
        // loaded, popover toggled, pick made) must repaint the composer too.
        let pickers_observe = cx.observe(&pickers, |this: &mut Self, _, cx| {
            this.prefetch_slash_commands(cx);
            cx.notify();
        });
        let observe = cx.observe(&state, |this: &mut Self, _, cx| this.on_state_changed(cx));
        let input_events = cx.subscribe(&input, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Submitted => this.on_submit(cx),
            ComposerInputEvent::Edited | ComposerInputEvent::CursorMoved => {
                this.on_input_edited(cx)
            }
            ComposerInputEvent::ViewportChanged => cx.notify(),
            // The slash popup and the mention popup share the input's
            // completion key routing; they are mutually exclusive by token
            // shape (`/` at offset 0 vs `@` at a token boundary).
            ComposerInputEvent::MentionNavigate(delta) => {
                if this.slash.token.is_some() {
                    this.move_slash(*delta, cx)
                } else {
                    this.move_mention(*delta, cx)
                }
            }
            ComposerInputEvent::MentionAccept => {
                if this.slash.token.is_some() {
                    this.accept_slash(cx)
                } else {
                    this.accept_mention(cx)
                }
            }
            ComposerInputEvent::MentionDismiss => {
                if this.slash.token.is_some() {
                    this.dismiss_slash(cx)
                } else {
                    this.dismiss_mention(cx)
                }
            }
            ComposerInputEvent::PastedImages(images) => {
                let staged = images
                    .iter()
                    .map(|image| attachments::stage_clipboard_image(image.clone()))
                    .collect();
                this.add_staged(staged, cx);
            }
            ComposerInputEvent::PastedPaths(paths) => this.add_paths(paths.clone(), true, cx),
            ComposerInputEvent::Cancelled | ComposerInputEvent::PopupNavigate(_) => {}
        });
        let current_key = state.read(cx).selected_chat.clone().unwrap_or_default();
        // The question dock's "Other" field. Escape here is the question's
        // cancel (never the prompt's stop window), so it is wired at the input.
        let wizard_input = cx.new(|cx| {
            let mut input = ComposerInput::new("Type your own answer…", cx);
            input.enable_escape_cancel();
            input
        });
        let wizard_input_events =
            cx.subscribe(&wizard_input, |this: &mut Self, _, event, cx| match event {
                ComposerInputEvent::Edited | ComposerInputEvent::CursorMoved => {
                    this.on_wizard_edited(cx)
                }
                ComposerInputEvent::Submitted => this.on_wizard_submit(cx),
                ComposerInputEvent::Cancelled => this.wizard_cancel(cx),
                _ => {}
            });
        let mut composer = Self {
            state,
            input,
            pickers,
            home_canvas: false,
            side: false,
            drafts: HashMap::new(),
            voice_data_dir: None,
            voice_model: crate::voice::VoiceModel::default(),
            voice_capture: None,
            voice_target_key: None,
            voice_transcribing: false,
            voice_levels: crate::voice::VoiceLevels::default(),
            voice_started_at: None,
            voice_session: 0,
            voice_morph: None,
            voice_bar_t: 0.0,
            last_sent: None,
            attachments: HashMap::new(),
            elements: HashMap::new(),
            preview: None,
            preview_focus: cx.focus_handle(),
            preview_focus_pending: false,
            picker_task: None,
            attach_menu_open: false,
            access_menu_open: false,
            mention_task: None,
            mention_scroll: gpui::ScrollHandle::new(),
            mention: FileMentionState::default(),
            slash_task: None,
            slash_scroll: gpui::ScrollHandle::new(),
            slash: SlashState::default(),
            slash_cache: HashMap::new(),
            current_key,
            sending: false,
            use_mcp_next_prompt: false,
            last_sent_used_mcp: false,
            failure: None,
            wizard: None,
            wizard_focus: cx.focus_handle(),
            wizard_input,
            permission_focus: cx.focus_handle(),
            permission_cursor: None,
            permission_cursor_for: None,
            refocus_input_pending: false,
            answered_requests: HashSet::new(),
            advance_task: None,
            send_task: None,
            permission_tick: None,
            expanded_mode: false,
            flip_epoch: 0,
            compact_capacity: 0.0,
            expanded_anchor: 0.0,
            last_seen_width: 0.0,
            width_changed_at: None,
            settle_task: None,
            flip_morph: None,
            last_rendered_height: 0.0,
            morph_clock: Instant::now(),
            route_snap_until: None,
            escape_stop_armed_at: None,
            escape_hint_task: None,
            prompt_queue: VecDeque::new(),
            _observe: observe,
            _pickers_observe: pickers_observe,
            _input_events: input_events,
            _wizard_input_events: wizard_input_events,
        };
        composer.prefetch_slash_commands(cx);
        // Dev knob: pre-stage attachments (drop/paste can't be synthesized on
        // a rig) — `KOMET_ATTACH=/path/a.png[,/path/b.png]`, and
        // `KOMET_ATTACH_PREVIEW=1` boots with the first one's lightbox open.
        if let Ok(spec) = std::env::var("KOMET_ATTACH") {
            let staged: Vec<StagedAttachment> = spec
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .filter_map(|path| {
                    match attachments::stage_file(std::path::Path::new(path.trim())) {
                        Ok(att) => Some(att),
                        Err(err) => {
                            tracing::warn!(%path, error = %err, "KOMET_ATTACH stage failed");
                            None
                        }
                    }
                })
                .collect();
            if std::env::var("KOMET_ATTACH_PREVIEW").is_ok_and(|v| v == "1")
                && let Some(first) = staged.first()
                && let Some(image) = first.image.as_ref()
            {
                composer.preview = Some(attachments::PreviewImage {
                    name: first.name.clone().into(),
                    image: image.clone(),
                });
                composer.preview_focus_pending = true;
            }
            if !staged.is_empty() {
                composer
                    .attachments
                    .entry(composer.current_key.clone())
                    .or_default()
                    .extend(staged);
            }
        }
        composer
    }

    /// Capture-knob passthrough (`KOMET_OPEN_DIALOG=model`): open the
    /// combined harness/model menu.
    pub fn debug_open_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pickers
            .update(cx, |pickers, cx| pickers.open_model_menu(window, cx));
    }

    pub fn is_sending(&self) -> bool {
        self.sending
    }

    // ---- attachment staging (use-attachments.ts) ----

    /// Staged attachments for the chat the composer is showing.
    fn staged(&self) -> &[StagedAttachment] {
        self.attachments
            .get(&self.current_key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    fn add_staged(&mut self, staged: Vec<StagedAttachment>, cx: &mut Context<Self>) {
        if staged.is_empty() {
            return;
        }
        self.attachments
            .entry(self.current_key.clone())
            .or_default()
            .extend(staged);
        cx.notify();
    }

    /// Stage files selected by the image-only or generic-file picker.
    pub(crate) fn add_paths(
        &mut self,
        paths: Vec<PathBuf>,
        images_only: bool,
        cx: &mut Context<Self>,
    ) {
        let mut staged = Vec::new();
        for path in &paths {
            if images_only && attachments::format_by_extension(path).is_none() {
                continue;
            }
            let result = if images_only {
                attachments::stage_file(path)
            } else {
                attachments::stage_any_file(path)
            };
            match result {
                Ok(att) => staged.push(att),
                Err(message) => {
                    self.failure = Some(message.into());
                    cx.notify();
                }
            }
        }
        self.add_staged(staged, cx);
    }

    /// Add a file-tree or file-tab drop through the existing file-mention
    /// pipeline. This keeps the reference workspace-relative and therefore
    /// valid for local and remote sessions alike.
    pub fn add_workspace_path(
        &mut self,
        path: &str,
        is_directory: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inserted = self.input.update(cx, |input, cx| {
            input.insert_dropped_mention(path, is_directory, cx)
        });
        if inserted {
            self.reset_mention(None, cx);
            self.reset_slash(None, cx);
            let focus = self.input.read(cx).focus_handle.clone();
            window.focus(&focus, cx);
            cx.notify();
        }
    }

    fn remove_attachment(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(list) = self.attachments.get_mut(&self.current_key) {
            list.retain(|a| a.id != id);
            if list.is_empty() {
                self.attachments.remove(&self.current_key);
            }
        }
        cx.notify();
    }

    /// Drop a deleted chat's per-chat composer state — staged attachments hold
    /// raw image bytes, and a deleted chat's stage could never be sent again.
    pub fn purge_chat(&mut self, chat_id: &str) {
        self.attachments.remove(chat_id);
        self.elements.remove(chat_id);
    }

    // ---- éléments de page indexés (« Add element » du navigateur) ----

    /// Éléments capturés pour le chat courant.
    fn staged_elements(&self) -> &[ElementContext] {
        self.elements
            .get(&self.current_key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Indexe un élément de page : pastille dans le strip, bloc
    /// `<browser-element>` dans le prompt au send.
    pub fn add_element(&mut self, context: ElementContext, cx: &mut Context<Self>) {
        self.elements
            .entry(self.current_key.clone())
            .or_default()
            .push(context);
        cx.notify();
    }

    fn remove_element(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(list) = self.elements.get_mut(&self.current_key) {
            if index < list.len() {
                list.remove(index);
            }
            if list.is_empty() {
                self.elements.remove(&self.current_key);
            }
        }
        cx.notify();
    }

    /// Pastilles d'éléments sous le strip de pièces jointes : pastille
    /// `tag · détail` avec pastille TARGET, retirée par son ×.
    fn render_element_strip(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let elements = self.staged_elements();
        if elements.is_empty() {
            return None;
        }
        let mut strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(ELEMENT_CHIP_GAP))
            .px(px(STRIP_PAD_X))
            .pt(px(STRIP_PAD_TOP));
        for (ix, element) in elements.iter().enumerate() {
            let group: SharedString = format!("composer-element-{ix}").into();
            let label = element_chip_label(element);
            strip = strip.child(
                div()
                    .group(group.clone())
                    .h(px(ELEMENT_CHIP_H))
                    .max_w(px(ELEMENT_CHIP_MAX_W))
                    .pl(px(8.0))
                    .pr(px(5.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .rounded_full()
                    .border_1()
                    .border_color(crate::theme::hairline(0.10))
                    .bg(crate::theme::ink(0.04))
                    .child(
                        crate::icons::icon(crate::icons::TARGET)
                            .size(px(11.0))
                            .text_color(theme.accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(px(11.0))
                            .text_color(theme.text)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .id(("composer-element-remove", ix))
                            .size(px(14.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .opacity(0.0)
                            .group_hover(group, |s| s.opacity(1.0))
                            .hover(|s| s.bg(crate::theme::ink(0.10)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_element(ix, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE)
                                    .size(px(9.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            );
        }
        Some(strip)
    }

    /// Staged files share the same strip; only image entries open a preview.
    fn render_attachment_strip(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let staged = self.staged();
        if staged.is_empty() {
            return None;
        }
        let mut strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(STRIP_GAP))
            .px(px(STRIP_PAD_X))
            .pt(px(STRIP_PAD_TOP));
        for (ix, att) in staged.iter().enumerate() {
            let group: SharedString = format!("composer-att-{}", att.id).into();
            let remove_id = att.id.clone();
            let body: gpui::AnyElement = if let Some(image) = att.image.as_ref() {
                let preview = attachments::PreviewImage {
                    name: att.name.clone().into(),
                    image: image.clone(),
                };
                div()
                    .id(("composer-att-thumb", ix))
                    .size(px(STRIP_THUMB))
                    .rounded(px(8.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(crate::theme::hairline(0.10))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preview = Some(preview.clone());
                        this.preview_focus_pending = true;
                        cx.notify();
                    }))
                    .child(
                        img(image.clone())
                            .w(px(STRIP_THUMB - 2.0))
                            .h(px(STRIP_THUMB - 2.0))
                            .rounded(px(7.0))
                            .object_fit(ObjectFit::Cover),
                    )
                    .into_any_element()
            } else {
                div()
                    .id(("composer-att-thumb", ix))
                    .size(px(STRIP_THUMB))
                    .rounded(px(8.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(crate::theme::hairline(0.10))
                    .bg(crate::theme::ink(0.035))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .child(
                        crate::icons::icon(crate::icons::PAPERCLIP)
                            .size(px(18.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .px(px(4.0))
                            .text_size(px(9.0))
                            .text_color(theme.text_muted)
                            .overflow_hidden()
                            .child(SharedString::from(att.name.clone())),
                    )
                    .into_any_element()
            };
            strip = strip.child(
                div()
                    .group(group.clone())
                    .relative()
                    .child(body)
                    // Own layer: inside the frosted pill everything shares one
                    // draw order and images render last, so without it the
                    // thumbnail paints OVER this button (user report).
                    .child(crate::frost::layered(
                        div()
                            .id(("composer-att-remove", ix))
                            .absolute()
                            .top(px(-6.0))
                            .right(px(-6.0))
                            .size(px(18.0))
                            .rounded_full()
                            .bg(theme.bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .shadow_sm()
                            .opacity(0.0)
                            .group_hover(group, |s| s.opacity(1.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // The button overhangs the thumbnail, whose
                                // hitbox is right underneath — don't let the
                                // same click also open the preview.
                                cx.stop_propagation();
                                this.remove_attachment(&remove_id, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE_CIRCLE)
                                    .size(px(14.0))
                                    .text_color(theme.text_muted),
                            ),
                    )),
            );
        }
        Some(strip)
    }

    /// Open the native picker for images or arbitrary file attachments.
    fn open_file_picker(&mut self, images_only: bool, cx: &mut Context<Self>) {
        let attachment_kind = if images_only { "image" } else { "file" };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(format!("Attach {attachment_kind}").into()),
        });
        self.picker_task = Some(cx.spawn(async move |this, cx| match rx.await {
            Ok(Ok(Some(paths))) => {
                if let Err(err) =
                    this.update(cx, |composer, cx| composer.add_paths(paths, images_only, cx))
                {
                    tracing::debug!(error = %err, "composer closed while attaching files");
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                let message = format!("Could not open {attachment_kind} picker: {err}");
                tracing::warn!(error = %message, "attachment picker failed");
                if let Err(err) = this.update(cx, |composer, cx| {
                    composer.failure = Some(message.into());
                    cx.notify();
                }) {
                    tracing::debug!(error = %err, "composer closed after attachment picker failure");
                }
            }
            Err(err) => {
                let message = format!("{attachment_kind} picker was interrupted: {err}");
                tracing::warn!(error = %message, "attachment picker interrupted");
                if let Err(err) = this.update(cx, |composer, cx| {
                    composer.failure = Some(message.into());
                    cx.notify();
                }) {
                    tracing::debug!(error = %err, "composer closed after attachment picker interruption");
                }
            }
        }));
    }

    fn sync_mention_controls(&mut self, cx: &mut Context<Self>) {
        let open = self.mention.token.is_some() || self.slash.token.is_some();
        let has_selection = if self.slash.token.is_some() {
            self.slash.active.is_some()
        } else {
            self.mention.active.is_some()
        };
        self.input.update(cx, |input, cx| {
            input.set_mention_controls(open, has_selection, cx)
        });
    }

    /// Tear down the entire completion lifecycle. Advancing the generation is
    /// important even when the spawned task is dropped: an RPC response may
    /// already be queued for delivery on the UI executor.
    fn reset_mention(&mut self, dismissed: Option<(Range<usize>, String)>, cx: &mut Context<Self>) {
        let request = self.mention.request.wrapping_add(1);
        self.mention_task = None;
        self.mention = FileMentionState {
            request,
            dismissed,
            ..FileMentionState::default()
        };
        self.sync_mention_controls(cx);
    }

    fn on_input_edited(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.text().to_string(), input.cursor_offset())
        };
        self.drafts.insert(self.current_key.clone(), text.clone());
        self.update_slash(&text, cursor, cx);
        let token = mention_token(&text, cursor);
        let still_dismissed = token.as_ref().is_some_and(|token| {
            self.mention
                .dismissed
                .as_ref()
                .is_some_and(|(range, value)| {
                    token.range == *range && text.get(range.clone()) == Some(value.as_str())
                })
        });
        if still_dismissed {
            self.mention.token = None;
            self.mention_task = None;
            self.sync_mention_controls(cx);
            cx.notify();
            return;
        }
        self.mention.dismissed = None;
        if token == self.mention.token {
            self.sync_mention_controls(cx);
            cx.notify();
            return;
        }
        self.mention.request = self.mention.request.wrapping_add(1);
        self.mention_task = None;
        // Refining an open menu keeps the stale rows visible until the new
        // response lands — clearing here made the popup bounce through the
        // skeleton (and a different height) on every keystroke.
        let refining = self.mention.token.is_some() && token.is_some();
        self.mention.token = token.clone();
        if !refining {
            self.mention.results.clear();
            self.mention.active = None;
        }
        self.mention.error = None;
        self.mention.loading = token.is_some();
        self.sync_mention_controls(cx);
        let Some(token) = token else {
            cx.notify();
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.mention.loading = false;
            cx.notify();
            return;
        };
        let selected_worktree = match self.pickers.read(cx).checkout_plan() {
            crate::pickers::CheckoutPlan::ReuseWorktree { path, .. } => Some(path),
            _ => None,
        };
        let (params, target) = {
            let state = self.state.read(cx);
            let mut params = serde_json::Map::new();
            params.insert("query".into(), token.query.clone().into());
            let target = if let Some(chat) = state.selected_chat_row() {
                params.insert("chatId".into(), chat.id.clone().into());
                Some(chat.device_id.clone())
            } else if let Some(space) = state.selected_space_row() {
                params.insert("spaceId".into(), space.id.clone().into());
                if let Some(path) = selected_worktree {
                    params.insert("path".into(), path.into());
                }
                Some(space.device_id.clone())
            } else {
                None
            };
            if let Some(target) = &target {
                params.insert("targetDeviceId".into(), target.clone().into());
            }
            (serde_json::Value::Object(params), target)
        };
        if target.is_none() {
            self.mention.loading = false;
            cx.notify();
            return;
        }
        let request = self.mention.request;
        self.mention_task = Some(cx.spawn(async move |this, cx| {
            // A short debounce prevents one full workspace walk per keystroke
            // during normal typing. The generation check below still guards
            // requests that were already in flight when the query changed.
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            let mut result = engine
                .client()
                .call(methods::SEARCH_FILES, params.clone())
                .await;
            if matches!(result, Err(RpcError::Transport(_)) | Err(RpcError::Closed)) {
                // One retry rides out a cold relay dial to the host device
                // (the diffs pane retries forever; a keystroke-scoped search
                // gets a single second chance).
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                result = engine.client().call(methods::SEARCH_FILES, params).await;
            }
            this.update(cx, |composer, cx| {
                if !mention_response_is_current(&composer.mention, request) {
                    return;
                }
                composer.mention.loading = false;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<FileSearchMatch>>(value) {
                        Ok(results) => {
                            composer.mention.error = None;
                            composer.mention.active = (!results.is_empty()).then_some(0);
                            composer.mention.results = results;
                        }
                        Err(err) => tracing::warn!(%err, "file mention response decode failed"),
                    },
                    Err(err) => {
                        tracing::warn!(%err, "file mention search failed");
                        composer.mention.results.clear();
                        composer.mention.active = None;
                        composer.mention.error = Some(mention_error_message(&err));
                    }
                }
                composer.sync_mention_controls(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn move_mention(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.mention.active =
            crate::popover::menu_step(self.mention.active, self.mention.results.len(), delta);
        if let Some(active) = self.mention.active {
            self.mention_scroll.scroll_to_item(active);
        }
        self.sync_mention_controls(cx);
        cx.notify();
    }

    fn dismiss_mention(&mut self, cx: &mut Context<Self>) {
        let dismissed = self.mention.token.as_ref().and_then(|token| {
            self.input
                .read(cx)
                .text()
                .get(token.range.clone())
                .map(|text| (token.range.clone(), text.to_string()))
        });
        self.reset_mention(dismissed, cx);
        cx.notify();
    }

    fn accept_mention(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.mention.token.clone() else {
            return;
        };
        let Some((path, is_dir)) = self
            .mention
            .active
            .and_then(|active| self.mention.results.get(active))
            .map(|result| (result.path.clone(), result.is_dir))
        else {
            return;
        };
        self.input.update(cx, |input, cx| {
            input.replace_mention(token.range, &path, is_dir, cx)
        });
        self.reset_mention(None, cx);
        cx.notify();
    }

    fn render_file_mention_popup(
        &self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let token = self.mention.token.as_ref()?;
        let mut card = crate::popover::popover_card(theme)
            .w(px(380.0))
            .max_h(px(280.0))
            .overflow_hidden()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_mention(cx)));
        if self.mention.loading && self.mention.results.is_empty() {
            card = card.child(crate::popover::skeleton_rows(
                "file-mention-loading",
                theme,
                3,
                cx.entity_id(),
                window,
                cx,
            ));
        } else if let Some(error) = self.mention.error.clone() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger_muted)
                    .child(error),
            );
        } else if self.mention.results.is_empty() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child(if token.query.is_empty() {
                        "No files available"
                    } else {
                        "No matching files"
                    }),
            );
        } else {
            let mut list = div()
                .id("file-mention-scroll")
                .size_full()
                .max_h(px(270.0))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .overflow_y_scroll()
                .track_scroll(&self.mention_scroll);
            for (ix, result) in self.mention.results.iter().enumerate() {
                let selected = self.mention.active == Some(ix);
                let path = result.path.clone();
                let tooltip_path: SharedString = path.clone().into();
                list = list.child(
                    crate::popover::menu_row(
                        theme,
                        selected,
                        format!("file-mention-result-{ix}"),
                        cx.entity_id(),
                    )
                    .id(("file-mention-result", ix))
                    .tooltip(move |_, cx| {
                        cx.new(|_| MentionPathTooltip {
                            path: tooltip_path.clone(),
                            activation: ix as u64,
                        })
                        .into()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mention.active = Some(ix);
                        this.accept_mention(cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                crate::icons::icon(if result.is_dir {
                                    crate::icons::FOLDER
                                } else {
                                    crate::icons::DOCUMENT
                                })
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .overflow_hidden()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(theme.text)
                                    .child(path),
                            ),
                    ),
                );
            }
            card = card.child(list);
        }
        let anchor = self
            .input
            .read(cx)
            .visible_point_for_index(token.range.start)?;
        // No exit phase: the completion popup tracks the token under the
        // caret — a fade-out on every keystroke-driven dismissal would read
        // as input lag, not polish.
        Some(crate::popover::anchored_menu_above_at(
            "file-mention-popup",
            anchor,
            card.into_any_element(),
            None,
        ))
    }

    fn render_input_with_completion(
        &self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .relative()
            .child(self.input.clone())
            .children(self.render_file_mention_popup(theme, window, cx))
            .children(self.render_slash_popup(theme, window, cx))
    }

    // ---- slash commands ---------------------------------------------------

    /// The cache key for the active project: resolved harness + selected
    /// chat's configured cwd (None when no chat is selected).
    fn slash_cache_key(&self, cx: &mut Context<Self>) -> Option<SlashCacheKey> {
        let harness = self.pickers.read(cx).resolved(cx).harness?;
        let cwd = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|chat| chat.cwd.clone());
        Some((harness, cwd))
    }

    /// Eagerly prefetch slash commands for the active harness so that typing `/`
    /// opens immediately without delay.
    fn prefetch_slash_commands(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.slash_cache_key(cx) else {
            return;
        };
        if self.slash_cache.contains_key(&key) || self.slash_task.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = {
            let state = self.state.read(cx);
            state
                .selected_chat_row()
                .map(|chat| chat.device_id.clone())
                .or_else(|| state.selected_space_row().map(|s| s.device_id.clone()))
        };
        let prompts = self
            .state
            .read(cx)
            .data_dir
            .as_deref()
            .map(crate::settings::prompts::PromptLibrary::load)
            .map(|library| {
                library
                    .prompts
                    .into_iter()
                    .map(|prompt| (prompt.name, prompt.harness))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let (harness, cwd) = key.clone();
        let request = self.slash.request;
        self.slash_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::json!({ "harness": harness });
            if let Some(object) = params.as_object_mut() {
                if let Some(target) = &target {
                    object.insert("targetDeviceId".into(), target.clone().into());
                }
                if let Some(cwd) = &cwd {
                    object.insert("cwd".into(), cwd.clone().into());
                }
            }
            let result = engine.client().call(methods::LIST_COMMANDS, params).await;
            this.update(cx, |composer, cx| {
                composer.slash_task = None;
                if composer.slash.request != request {
                    return;
                }
                composer.slash.loading = false;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<SlashCommand>>(value) {
                        Ok(commands) => {
                            composer
                                .slash_cache
                                .insert(key, with_komet_commands(commands, prompts, harness));
                        }
                        Err(err) => {
                            tracing::warn!(%err, "slash command decode failed");
                            composer.slash_cache.entry(key).or_default();
                        }
                    },
                    Err(err) => {
                        tracing::debug!(%err, "slash command discovery failed");
                        composer.slash_cache.entry(key).or_default();
                    }
                }
                // The user may have switched projects while this probe ran;
                // fetch the new key instead of leaving its popup empty.
                if composer.slash.key.is_some()
                    && composer.slash.key != composer.slash_cache_key(cx)
                {
                    composer.prefetch_slash_commands(cx);
                }
                if composer.slash.token.is_some() {
                    composer.refilter_slash(cx);
                }
            })
            .ok();
        }));
    }

    /// Track the `/` token on every edit: open/refresh the popup, fetch the
    /// harness's command list on first open, filter locally per keystroke.
    fn update_slash(&mut self, text: &str, cursor: usize, cx: &mut Context<Self>) {
        let token = slash_token(text, cursor);
        let still_dismissed = token.as_ref().is_some_and(|token| {
            self.slash.dismissed.as_ref().is_some_and(|(range, value)| {
                token.range == *range && text.get(range.clone()) == Some(value.as_str())
            })
        });
        if still_dismissed {
            self.slash.token = None;
            self.sync_mention_controls(cx);
            return;
        }
        self.slash.dismissed = None;
        let key = self.slash_cache_key(cx);
        let key_changed = self.slash.key != key;
        if token == self.slash.token && !key_changed {
            self.refilter_slash(cx);
            return;
        }
        self.slash.token = token.clone();
        self.slash.key = key;
        self.slash.error = None;
        if token.is_none() {
            self.slash.active = None;
            self.sync_mention_controls(cx);
            return;
        }
        // No resolved harness (catalog still loading): empty popup, no fetch.
        let Some(key) = self.slash.key.clone() else {
            self.slash.loading = false;
            self.refilter_slash(cx);
            return;
        };
        if self.slash_cache.contains_key(&key) {
            self.slash.loading = false;
            self.refilter_slash(cx);
            return;
        }
        // First open for this harness: trigger prefetch.
        self.slash.request = self.slash.request.wrapping_add(1);
        self.slash.loading = true;
        self.refilter_slash(cx);
        self.prefetch_slash_commands(cx);
        cx.notify();
    }

    /// Re-rank the cached list for the current query (pure local filter).
    fn refilter_slash(&mut self, cx: &mut Context<Self>) {
        let query = self
            .slash
            .token
            .as_ref()
            .map(|t| t.query.clone())
            .unwrap_or_default();
        let commands = self
            .slash
            .key
            .as_ref()
            .and_then(|key| self.slash_cache.get(key))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        self.slash.filtered = crate::popover::filter_indices(&query, &names);
        self.slash.active = (!self.slash.filtered.is_empty()).then_some(0);
        self.sync_mention_controls(cx);
        cx.notify();
    }

    fn move_slash(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.slash.active =
            crate::popover::menu_step(self.slash.active, self.slash.filtered.len(), delta);
        if let Some(active) = self.slash.active {
            self.slash_scroll.scroll_to_item(active);
        }
        self.sync_mention_controls(cx);
        cx.notify();
    }

    fn dismiss_slash(&mut self, cx: &mut Context<Self>) {
        let dismissed = self.slash.token.as_ref().and_then(|token| {
            self.input
                .read(cx)
                .text()
                .get(token.range.clone())
                .map(|text| (token.range.clone(), text.to_string()))
        });
        self.reset_slash(dismissed, cx);
        cx.notify();
    }

    fn accept_slash(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.slash.token.clone() else {
            return;
        };
        let Some(command) = self
            .slash
            .active
            .and_then(|active| self.slash.filtered.get(active))
            .and_then(|&ix| {
                self.slash
                    .key
                    .as_ref()
                    .and_then(|key| self.slash_cache.get(key))
                    .and_then(|c| c.get(ix))
            })
            .cloned()
        else {
            return;
        };
        self.input.update(cx, |input, cx| {
            input.replace_plain_token(token.range, &format!("/{}", command.name), cx)
        });
        self.reset_slash(None, cx);
        cx.notify();
    }

    /// Tear down the slash completion (mirrors [`Self::reset_mention`]).
    fn reset_slash(&mut self, dismissed: Option<(Range<usize>, String)>, cx: &mut Context<Self>) {
        let request = self.slash.request.wrapping_add(1);
        self.slash_task = None;
        self.slash = SlashState {
            request,
            dismissed,
            key: self.slash.key.clone(),
            ..SlashState::default()
        };
        self.sync_mention_controls(cx);
    }

    fn render_slash_popup(
        &self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let token = self.slash.token.as_ref()?;
        let commands = self
            .slash
            .key
            .as_ref()
            .and_then(|key| self.slash_cache.get(key))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut card = crate::popover::popover_card(theme)
            .w(px(400.0))
            .max_h(px(280.0))
            .overflow_hidden()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_slash(cx)));
        if self.slash.loading && commands.is_empty() {
            card = card.child(crate::popover::skeleton_rows(
                "slash-loading",
                theme,
                3,
                cx.entity_id(),
                window,
                cx,
            ));
        } else if let Some(error) = self.slash.error.clone() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.danger_muted)
                    .child(error),
            );
        } else if self.slash.filtered.is_empty() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child(if commands.is_empty() {
                        "This agent has no slash commands"
                    } else {
                        "No matching commands"
                    }),
            );
        } else {
            let offline = commands.iter().any(|c| c.source != CommandSource::Custom)
                && commands
                    .iter()
                    .filter(|c| c.source != CommandSource::Custom)
                    .all(|c| c.source == CommandSource::Fallback);
            if offline {
                card = card.child(
                    div()
                        .px(px(12.0))
                        .py(px(6.0))
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child("Offline list · live discovery unavailable"),
                );
            }
            let mut list = div()
                .id("slash-popup-scroll")
                .size_full()
                .max_h(px(270.0))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .overflow_y_scroll()
                .track_scroll(&self.slash_scroll);
            for (row_ix, &cmd_ix) in self.slash.filtered.iter().enumerate() {
                let Some(command) = commands.get(cmd_ix) else {
                    continue;
                };
                let selected = self.slash.active == Some(row_ix);
                let name: SharedString = format!("/{}", command.name).into();
                let mut description = command.description.clone();
                if let Some(hint) = &command.input_hint {
                    if description.is_empty() {
                        description = format!("<{hint}>");
                    } else {
                        description = format!("{description} · <{hint}>");
                    }
                }
                let description: SharedString = description.into();
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        crate::icons::icon(crate::icons::COMMAND)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(name),
                    );
                if command.source != CommandSource::Native {
                    let label = match command.source {
                        CommandSource::Skill => "skill",
                        CommandSource::Custom => "custom",
                        CommandSource::Fallback => "offline",
                        CommandSource::Native => unreachable!(),
                    };
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(px(10.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(SharedString::from(label)),
                    );
                }
                row = row.child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child(description),
                );
                list = list.child(
                    crate::popover::menu_row(
                        theme,
                        selected,
                        format!("slash-result-{row_ix}"),
                        cx.entity_id(),
                    )
                    .id(("slash-result", row_ix))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.slash.active = Some(row_ix);
                        this.accept_slash(cx);
                    }))
                    .child(row),
                );
            }
            card = card.child(list);
        }
        let anchor = self
            .input
            .read(cx)
            .visible_point_for_index(token.range.start)?;
        Some(crate::popover::anchored_menu_above_at(
            "slash-popup",
            anchor,
            card.into_any_element(),
            None,
        ))
    }

    /// Shell-driven `mod-shift-q`: focus the oldest actionable request's first
    /// control and return its entry so the transcript can bring it into view.
    /// Returns `None` when nothing is waiting (the caller keeps the prompt).
    pub fn focus_next_request(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let (entry_id, target) = {
            let state = self.state.read(cx);
            next_actionable_request(&state.transcript, &self.answered_requests)
        }?;
        match target {
            RequestTarget::Permission => window.focus(&self.permission_focus, cx),
            RequestTarget::Question => {
                // An options-only question mounts no input; the dock's own
                // focus handle is what carries digits/Enter/Escape.
                let free_text = self.wizard.as_ref().is_some_and(Wizard::allows_free_text);
                let focus = if free_text {
                    self.wizard_input.read(cx).focus_handle.clone()
                } else {
                    self.wizard_focus.clone()
                };
                window.focus(&focus, cx);
            }
        }
        Some(entry_id)
    }

    fn on_state_changed(&mut self, cx: &mut Context<Self>) {
        let (key, pending) = {
            let s = self.state.read(cx);
            (
                s.selected_chat.clone().unwrap_or_default(),
                pending_input_request_excluding(&s.transcript, &self.answered_requests),
            )
        };

        // Draft swap on chat navigation — the input entity itself survives.
        if key != self.current_key && !self.side {
            let old_text = self.input.read(cx).text().to_string();
            if old_text.is_empty() {
                self.drafts.remove(&self.current_key);
            } else {
                self.drafts.insert(self.current_key.clone(), old_text);
            }
            let draft = self.drafts.get(&key).cloned().unwrap_or_default();
            self.current_key = key;
            self.failure = None;
            self.use_mcp_next_prompt = false;
            self.wizard = None;
            // Discard any queued prompts for the old chat — they were meant for
            // that session's context and would be confusing on a different chat.
            self.prompt_queue.clear();
            // Attachments stay stashed under their chat key (the map swap IS
            // the navigation); only the transient chrome resets.
            self.preview = None;
            self.reset_mention(None, cx);

            // Route changes snap (round 5/6): a mode difference between the
            // old and new session's composer must not glide across
            // navigation. Killing the in-flight morph here isn't enough —
            // the nav-driven flip only commits AFTER the swapped draft has
            // been re-measured, one or two renders later, so the whole
            // window snaps (see ROUTE_SNAP_MS).
            self.flip_morph = None;
            self.last_rendered_height = 0.0;
            self.route_snap_until = Some(Instant::now() + Duration::from_millis(ROUTE_SNAP_MS));
            self.input.update(cx, |input, cx| input.set_text(draft, cx));
            // Reopening the chat a held send was typed in is the moment it can
            // leave; the link-flip drain in the shell sees whichever chat is
            // selected then, so entries for other chats stay parked.
            if self.send_block(cx).is_none() {
                self.drain_queued_sends(cx);
            }
        }

        // Question dock lifecycle (wizard state cached per request id).
        match pending {
            Some((request_id, questions)) => {
                let same = self
                    .wizard
                    .as_ref()
                    .is_some_and(|w| w.request_id == request_id);
                if !same {
                    self.reset_mention(None, cx);
                    self.wizard = Some(Wizard::new(request_id, questions));
                    self.advance_task = None;
                    // The dock owns its own field; the prompt input keeps the
                    // user's draft untouched.
                    self.wizard_input
                        .update(cx, |input, cx| input.set_text("", cx));
                }
            }
            _ => {
                if let Some(wizard) = self.wizard.as_ref() {
                    // Release when explicitly resolved.
                    let transcript = &self.state.read(cx).transcript;
                    let released = input_request_resolved(transcript, &wizard.request_id)
                        || (!transcript.is_empty()
                            && !self.answered_requests.contains(&wizard.request_id));
                    if released {
                        self.wizard = None;
                        self.advance_task = None;
                        self.wizard_input
                            .update(cx, |input, cx| input.set_text("", cx));
                    }
                }
            }
        }
        // Permission panel latch: clear optimistic hide when doc confirms resolution
        {
            // Borrowed, not cloned: this runs on every AppState notify
            // (each streaming frame). Only `self` fields are mutated below.
            let state = self.state.clone();
            let transcript = &state.read(cx).transcript;
            let mut to_remove = Vec::new();
            for rid in self.answered_requests.iter() {
                if permission_request_resolved(transcript, rid)
                    || input_request_resolved(transcript, rid)
                {
                    to_remove.push(rid.clone());
                }
            }
            for rid in to_remove {
                self.answered_requests.remove(&rid);
            }
            // If a permission was answered but transcript now shows no pending
            // permission yet still not marked resolved (e.g. older doc), allow
            // re-render to fall through to wizard/composer instead of stale gate.
            if let Some(pending) = pending_permission_request(transcript) {
                let pending_rid = pending.request_id;
                // A different request means the highlight was chosen for one
                // that is now gone (auto-denied, resolved elsewhere): reset it
                // so Enter on the new card takes the plain Allow.
                if self.permission_cursor_for.as_deref() != Some(pending_rid.as_str()) {
                    self.permission_cursor = None;
                    self.permission_cursor_for = Some(pending_rid);
                }
            } else {
                self.permission_cursor_for = None;
                // No pending permission — any permission-origin answered id that
                // isn't an input can be cleared if transcript is non-empty (superseded)
                let stale: Vec<String> = self
                    .answered_requests
                    .iter()
                    .filter(|rid| rid.starts_with("sandbox-ask") || rid.starts_with("perm-"))
                    .cloned()
                    .collect();
                // Only clear stale if transcript advanced (non-empty check prevents flicker on initial load)
                if !transcript.is_empty() {
                    // Keep at most one cycle: if no pending and not resolved, it was superseded — clear
                    for rid in stale {
                        if !permission_request_resolved(transcript, &rid)
                            && pending_permission_request(transcript).is_none()
                        {
                            // superseded permission — clear optimistic gate
                            self.answered_requests.remove(&rid);
                        }
                    }
                }
            }
        }
        // Watchdog countdown: keeps the approval card's remaining-time label
        // moving without a doc frame. The engine still owns the auto-deny.
        self.sync_permission_countdown(cx);
        // Prompt-queue drain: when the session becomes idle and there are
        // queued prompts, pop and send the next one automatically.
        if !self.run_live(cx) && !self.prompt_queue.is_empty() {
            self.drain_prompt_queue(cx);
            return; // drain_prompt_queue → send() → cx.notify() already called
        }
        cx.notify();
    }

    fn run_live(&self, cx: &App) -> bool {
        let s = self.state.read(cx);
        let Some(chat_id) = s.selected_chat.as_deref() else {
            return false;
        };
        matches!(
            s.indicator_for(chat_id, chrono::Utc::now()),
            Indicator::Working | Indicator::AwaitingInput
        )
    }

    /// New chats need either a project or an explicit project-less device
    /// target. Existing chats already carry their host in the registry row.
    fn send_blocked(&self, cx: &App) -> bool {
        let state = self.state.read(cx);
        state.selected_chat.is_none() && !state.can_start_new_chat()
    }

    fn button_mode(&self, cx: &App) -> SendButtonMode {
        // A staged image counts as content: image-only sends are legal
        // (the prompt body becomes "See the attached image(s).").
        let has_text = !self.input.read(cx).text().trim().is_empty()
            || !self.staged().is_empty()
            || !self.staged_elements().is_empty();
        // `can_steer` = agent supports mid-turn injection (StepBoundary). When
        // the agent only supports TurnBoundary steering (or no steering at all),
        // we use the Queue mode so the prompt waits locally for the turn to finish.
        let can_steer = self.run_live(cx)
            && matches!(
                self.pickers.read(cx).resolved_steering_mode(cx),
                Some(komet_proto::SteeringMode::StepBoundary)
            );
        send_button_mode(self.run_live(cx), has_text, can_steer)
    }

    fn on_submit(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().trim().to_string();
        if self.handle_komet_command(&text, cx) {
            return;
        }
        let use_mcp = self.use_mcp_next_prompt;
        match self.button_mode(cx) {
            SendButtonMode::Stop => self.interrupt(cx),
            _ if text.is_empty()
                && self.staged().is_empty()
                && self.staged_elements().is_empty() => {}
            _ if self.send_blocked(cx) => {}
            SendButtonMode::Queue => self.enqueue_prompt(text, false, use_mcp, cx),
            SendButtonMode::Send => {
                self.send(text, false, true, use_mcp, None, cx);
                self.use_mcp_next_prompt = false;
            }
            SendButtonMode::Steer if use_mcp => self.enqueue_prompt(text, false, use_mcp, cx),
            SendButtonMode::Steer => {
                self.send(text, true, true, false, None, cx);
                self.use_mcp_next_prompt = false;
            }
        }
        // Send is a hand-off, not an exit: the keyboard stays on the prompt.
        self.refocus_input_pending = true;
        cx.notify();
    }

    /// Execute the Komet-owned commands that have a safe local equivalent.
    /// Commands needing a picker remain ordinary text until their picker is
    /// wired to the surrounding shell; they never block sending.
    fn handle_komet_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some((command, argument)) = parse_komet_command(text) else {
            return false;
        };
        match command {
            "new" => {
                self.state
                    .update(cx, |state, cx| state.select_chat(None, cx));
                self.input.update(cx, |input, cx| input.set_text("", cx));
                true
            }
            "worktree" => {
                self.pickers
                    .update(cx, |pickers, cx| pickers.select_new_worktree(cx));
                self.input.update(cx, |input, cx| input.set_text("", cx));
                true
            }
            "attach" => {
                self.input.update(cx, |input, cx| input.set_text("", cx));
                self.open_file_picker(false, cx);
                true
            }
            "sandbox" => {
                if let Some(argument) = argument {
                    let Some(level) = parse_sandbox_level(Some(argument)) else {
                        return false;
                    };
                    self.state.update(cx, |state, cx| {
                        state.set_access_mode(level);
                        cx.notify();
                    });
                } else {
                    self.cycle_access_mode(cx);
                }
                self.input.update(cx, |input, cx| input.set_text("", cx));
                true
            }
            "mcp" => {
                let Some(prompt) = argument else {
                    self.failure = Some("Usage : /mcp <prompt>".into());
                    cx.notify();
                    return true;
                };
                if self.run_live(cx) {
                    self.enqueue_prompt(prompt.to_owned(), false, true, cx);
                } else {
                    self.send(prompt.to_owned(), false, true, true, None, cx);
                }
                self.refocus_input_pending = true;
                true
            }
            "prompt" => {
                let Some(argument) = argument else {
                    return false;
                };
                let Some(data_dir) = self.state.read(cx).data_dir.clone() else {
                    return false;
                };
                let mut library = crate::settings::prompts::PromptLibrary::load(&data_dir);
                match parse_prompt_action(argument) {
                    PromptAction::Insert(name) => {
                        let Some(prompt) = library.find(name) else {
                            return false;
                        };
                        self.input
                            .update(cx, |input, cx| input.set_text(&prompt.body, cx));
                    }
                    PromptAction::Save {
                        name,
                        harness,
                        body,
                    } => {
                        library.upsert(crate::settings::prompts::PromptSnippet {
                            name: name.into(),
                            body: body.into(),
                            harness: harness.map(str::to_owned),
                        });
                        if let Err(err) = library.save(&data_dir) {
                            tracing::warn!(%err, "prompt library save failed");
                        }
                        self.input.update(cx, |input, cx| input.set_text("", cx));
                    }
                    PromptAction::Delete(name) => {
                        if library.delete(name)
                            && let Err(err) = library.save(&data_dir)
                        {
                            tracing::warn!(%err, "prompt library save failed");
                        }
                        self.input.update(cx, |input, cx| input.set_text("", cx));
                    }
                }
                true
            }
            "model" => {
                let Some(query) = argument else {
                    return false;
                };
                let selected = self
                    .pickers
                    .update(cx, |pickers, cx| pickers.select_model_query(query, cx));
                if selected {
                    self.input.update(cx, |input, cx| input.set_text("", cx));
                }
                selected
            }
            _ => false,
        }
    }

    /// Push a prompt onto the local queue while a turn is live. The input and
    /// staged attachments are cleared immediately (same as a real send), and the
    /// bandeau « N queued » appears. The queue drains automatically when the
    /// session becomes idle.
    fn enqueue_prompt(&mut self, text: String, steer: bool, use_mcp: bool, cx: &mut Context<Self>) {
        // Snapshot staged attachments for this queued item.
        let staged = self
            .attachments
            .remove(&self.current_key)
            .unwrap_or_default();
        let elements = self.elements.remove(&self.current_key).unwrap_or_default();
        self.preview = None;
        self.prompt_queue.push_back(QueuedPrompt {
            text,
            steer,
            staged,
            elements,
            use_mcp,
        });
        self.use_mcp_next_prompt = false;
        // Clear the input right away, exactly like a real send.
        self.input.update(cx, |input, cx| input.set_text("", cx));
        self.drafts.remove(&self.current_key);
        self.failure = None;
        self.refocus_input_pending = true;
        cx.notify();
    }

    /// Pop the front queued prompt and send it. Called from `on_state_changed`
    /// when the session transitions to idle (no live run).
    fn drain_prompt_queue(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = self.prompt_queue.pop_front() {
            // Restore staged attachments for this item so `send()` picks them up.
            if !item.staged.is_empty() {
                self.attachments
                    .entry(self.current_key.clone())
                    .or_default()
                    .extend(item.staged);
            }
            if !item.elements.is_empty() {
                self.elements
                    .entry(self.current_key.clone())
                    .or_default()
                    .extend(item.elements);
            }
            self.send(item.text, item.steer, false, item.use_mcp, None, cx);
        }
    }

    /// Hand the offline outbox back to the send path (transparency plan
    /// Task 10). The shell calls this when the link flips to `Ready`, and the
    /// chat-key swap calls it when the user reopens the chat a held send
    /// belongs to. Only entries parked under the current chat are taken —
    /// another chat's text would otherwise run in this chat's project and
    /// sandbox. Taking before sending is the dedupe guarantee: the texts are
    /// out of the state before the first send runs, so a link that dies
    /// mid-drain has `send()` re-park that one text once — nothing replays,
    /// nothing is lost.
    pub fn drain_queued_sends(&mut self, cx: &mut Context<Self>) {
        let chat_key = self.current_key.clone();
        let queued = self
            .state
            .update(cx, |state, _| state.take_queued_sends_for(&chat_key));
        if queued.is_empty() {
            return;
        }
        for queued in queued {
            // The first send puts the composer back into `sending`, so the rest
            // normally ride the local prompt queue, which drains itself at the
            // next idle turn. Either route keeps the text alive exactly once.
            let sendable = !self.sending
                && !self.send_blocked(cx)
                && self.state.read(cx).send_block_reason().is_none();
            if sendable {
                self.send(queued.text, false, false, queued.use_mcp, None, cx);
            } else {
                // Re-park without the input-clearing path: the text already
                // left the input when it was queued, and the draft staged
                // since then is not this message's to take.
                self.prompt_queue.push_back(QueuedPrompt {
                    text: queued.text,
                    steer: false,
                    staged: Vec::new(),
                    elements: Vec::new(),
                    use_mcp: queued.use_mcp,
                });
            }
        }
        cx.notify();
    }

    /// Why a send cannot leave right now (`None` = it can). The state narrates
    /// the link; a vanished engine handle is blocked even while that narration
    /// still says `Ready`, because teardown clears the handle without a frame.
    fn send_block(&self, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        if let Some(reason) = state.send_block_reason() {
            return Some(reason);
        }
        if state.engine().is_none() {
            return Some("engine unreachable — press Retry".to_string());
        }
        None
    }

    /// Park a send the link cannot carry and show its named reason. The input
    /// clears the way a successful send does — the text now lives in the outbox,
    /// so leaving it here would deliver it twice. That only holds when the text
    /// came from the input: a replayed text (outbox drain, prompt queue) has to
    /// be put back rather than overwrite or clear an unrelated draft. Files are
    /// the exception: the outbox is text-only, and a text-only copy would
    /// silently drop them, so a send with staged attachments stays exactly
    /// where it is.
    fn hold_send(
        &mut self,
        text: String,
        reason: String,
        from_input: bool,
        use_mcp: bool,
        cx: &mut Context<Self>,
    ) {
        // The outbox is text-only: a text-only copy would silently drop the
        // files, so a send with staged attachments stays where it is. Only a
        // text that was typed here is already there; a replayed text (prompt
        // queue, outbox drain) is put back into an empty input instead of
        // being lost.
        if !self.staged().is_empty() || !self.staged_elements().is_empty() {
            if !from_input && self.input.read(cx).text().trim().is_empty() {
                self.input
                    .update(cx, |input, cx| input.set_text(text.clone(), cx));
            }
            self.failure = Some(
                format!(
                    "{} — send blocked; your staged items stay in the composer",
                    capitalized(reason.as_str())
                )
                .into(),
            );
            cx.notify();
            return;
        }
        if text.trim().is_empty() {
            self.failure = Some(format!("{} — send blocked", capitalized(&reason)).into());
            cx.notify();
            return;
        }
        let chat_key = self.current_key.clone();
        self.state.update(cx, |state, _| {
            state.queue_send(chat_key, text, use_mcp);
        });
        if from_input {
            self.input.update(cx, |input, cx| input.set_text("", cx));
            self.drafts.remove(&self.current_key);
        }
        self.failure = None;
        cx.notify();
    }

    /// Queue a Run (or Steer) doc command with an optimistic echo. New chats
    /// thread the picked config in: worktree creation (when the isolated toggle
    /// is on), `Mutate createChat` with the `ChatConfig` + cwd, and the model /
    /// reasoning / options on the Run request itself (§1.7).
    /// `from_input` says the text was composed in the prompt field right now:
    /// only then do the input, the draft cache and the staged files follow it
    /// out. A replayed text (outbox drain, prompt queue) must leave the draft
    /// the user prepared in the meantime alone.
    fn send(
        &mut self,
        text: String,
        steer: bool,
        from_input: bool,
        use_mcp: bool,
        model_override: Option<(HarnessId, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        if !steer && !text.trim().is_empty() {
            self.last_sent = Some(text.clone());
            self.last_sent_used_mcp = use_mcp;
        }
        // A downed link is not a dead button: park the text in the state outbox
        // and say why (transparency plan Task 10). `send_block` also covers a
        // vanished engine handle, which the status frame reports late.
        if let Some(reason) = self.send_block(cx) {
            self.hold_send(text, reason, from_input, use_mcp, cx);
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.failure = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        // Chat id: the side composer owns its key (new-chat canvas until its
        // first send); the main composer follows the global selection.
        let side_chat = if self.side {
            self.state
                .read(cx)
                .chats
                .iter()
                .find(|c| c.id == self.current_key)
                .cloned()
        } else {
            None
        };
        let (chat_id, is_new) = if self.side {
            if self.current_key.is_empty() {
                (uuid::Uuid::new_v4().to_string(), true)
            } else {
                (self.current_key.clone(), false)
            }
        } else {
            match self.state.read(cx).selected_chat.clone() {
                Some(id) => (id, false),
                None => (uuid::Uuid::new_v4().to_string(), true),
            }
        };
        // Where the new session runs (Current checkout / reuse an existing
        // worktree / fresh worktree off the picked base) — resolved NOW so
        // the async block needs no picker access.
        let plan = self.pickers.read(cx).checkout_plan();
        // Fully-resolved model/reasoning/options — concrete values (chat config
        // or defaults), so the engine never has to guess a "default".
        let mut resolved = self.pickers.read(cx).resolved(cx);
        // The side chat keeps its own config: after its first send the global
        // selection still names the MAIN chat, so pickers would otherwise
        // silently run this chat with that one's harness and model.
        if let Some(config) = side_chat.as_ref().and_then(|c| c.config.as_ref()) {
            resolved.harness = Some(config.harness);
            resolved.model = config.model.clone();
            resolved.reasoning = config.reasoning;
            resolved.model_options = config.model_options.clone();
        }
        if let Some((harness, model)) = model_override {
            resolved.harness = Some(harness);
            resolved.model = model;
            resolved.reasoning = None;
            resolved.model_options.clear();
        }
        let existing_cwd = side_chat
            .as_ref()
            .or_else(|| self.state.read(cx).selected_chat_row())
            .and_then(|c| c.cwd.clone());
        // The PROJECT fixes the new chat's device + base folder — sessions are
        // minted onto the project's device, not necessarily this one. With no
        // project ("Don't work in a project") the composer's device pick is
        // the host and the session runs from `~` there.
        let space = self.state.read(cx).selected_space_row().cloned();
        let local_device_id = self.state.read(cx).local_device_id.clone();
        let target_device_id = self.state.read(cx).effective_device_id();
        let device_id = if is_new {
            target_device_id
                .clone()
                .unwrap_or_else(|| "local".to_string())
        } else {
            side_chat
                .as_ref()
                .or_else(|| self.state.read(cx).selected_chat_row())
                .map(|c| c.device_id.clone())
                .or_else(|| local_device_id.clone())
                .unwrap_or_else(|| "local".to_string())
        };
        // Uploads/read-backs target the chat's HOST device (forwardable RPCs);
        // for a new chat that's the target device (None when it's local).
        let host_device_id = if is_new {
            target_device_id
                .as_deref()
                .and_then(|id| self.state.read(cx).rpc_target_for_device(id))
        } else {
            side_chat
                .as_ref()
                .or_else(|| self.state.read(cx).selected_chat_row())
                .map(|c| c.device_id.clone())
        };
        let rpc_target_device_id = self.state.read(cx).rpc_target_for_device(&device_id);
        let space_id = space.as_ref().map(|s| s.id.clone());
        let space_path = space.as_ref().map(|s| s.path.clone());
        let space_remote = space.as_ref().is_some_and(|s| {
            self.state
                .read(cx)
                .rpc_target_for_device(&s.device_id)
                .is_some()
        });
        // Snapshot-and-clear NOW (use-attachments.ts takeAttachments): the
        // strip empties the instant you hit send; a failure hands the files
        // back into the chat's stash. A replayed text has no files of its own,
        // so the current draft's stash is left alone.
        let staged = if from_input {
            self.preview = None;
            self.attachments
                .remove(&self.current_key)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Éléments « Add element » : même snapshot-and-clear que les fichiers ;
        // sérialisés en blocs `<browser-element>` dans le prompt.
        let staged_elements = if from_input {
            self.elements.remove(&self.current_key).unwrap_or_default()
        } else {
            Vec::new()
        };
        let element_blocks = staged_elements
            .iter()
            .map(|element| element.prompt_block())
            .collect::<Vec<_>>()
            .join("\n\n");
        let message_id = uuid::Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().timestamp_millis();

        // The echo carries synthetic attachment refs from the first frame, so
        // photos render while the send is still pending instead of waiting for
        // the upload to finish (real paths replace them in the post-upload
        // refresh). The refs resolve instantly: the staged bytes are seeded
        // into the transcript cache under every device key the transcript
        // consults, and the synthetic paths never persist — the queued command
        // and the doc entry are built from `with_attachments` on real paths.
        let echo_paths: Vec<String> = staged
            .iter()
            .map(|att| format!("pending/{}/{}", att.id, att.name))
            .collect();
        let echo_text = attachments::with_attachments(&text, &echo_paths);
        let echo_text = if element_blocks.is_empty() {
            echo_text
        } else if echo_text.trim().is_empty() {
            element_blocks.clone()
        } else {
            format!("{}\n\n{}", echo_text.trim_end(), element_blocks)
        };
        for (path, att) in echo_paths.iter().zip(&staged) {
            if let Some(image) = att.image.as_ref() {
                attachments::seed_attachment(&device_id, path, &att.name, image.clone());
                attachments::seed_attachment_alias(&device_id, &att.id, &att.name, image.clone());
            }
            if let Some(local) = local_device_id.as_deref()
                && local != device_id
                && let Some(image) = att.image.as_ref()
            {
                attachments::seed_attachment(local, path, &att.name, image.clone());
                attachments::seed_attachment_alias(local, &att.id, &att.name, image.clone());
            }
        }

        // Optimistic echo (client-minted id doubles as the persisted message id,
        // so the doc frame dedups it away).
        let echo = SessionMessageEntry {
            id: message_id.clone(),
            role: komet_doc::MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: echo_text.clone(),
            }],
            created_at,
            device_id: "local".into(),
            status: None,
            continuation_of: None,
        };
        // Snapshot the draft's access before selecting a newly created chat.
        // Until its CreateChat mutation arrives, that selected row has no
        // config and resolves to WorkspaceWrite; taking this after
        // `select_chat` would silently downgrade a Full access first run.
        let sandbox = self.state.read(cx).access_mode;
        self.state.update(cx, |s, cx| {
            if is_new && !self.side {
                s.select_chat(Some(chat_id.clone()), cx);
            }
            s.push_echo(&chat_id, echo);
            // Working overlay until the host executes the queued command —
            // without it a remote send flashed Completed (and could ring the
            // done-chime) in the queue→drain→sync gap.
            s.begin_pending_send(&chat_id, &message_id, chrono::Utc::now());
            cx.notify();
        });

        if from_input {
            self.input.update(cx, |input, cx| input.set_text("", cx));
            self.drafts.remove(&self.current_key);
        }
        self.failure = None;
        self.sending = true;
        cx.emit(ComposerEvent::Sent {
            chat_id: chat_id.clone(),
            message_id: message_id.clone(),
        });
        cx.notify();

        // Orchestrator run: the chat's own pick (`ChatConfig.orchestrator`,
        // surfaced through `resolved`) starts a planner/executor run instead
        // of a plain run once both roles name a model.
        let orchestrator_config = if steer || rpc_target_device_id.is_some() {
            None
        } else {
            resolved.orchestrator.clone().and_then(|mut config| {
                // The mode is implied by the picked providers; keep it
                // consistent so a same-provider pair and a cross-provider
                // pair both validate.
                config.mode = if config.planner.harness == config.executor.harness {
                    komet_proto::OrchestratorMode::SameProvider
                } else {
                    komet_proto::OrchestratorMode::CrossProvider
                };
                // Orchestrator runs are hosted on this device (`local_only`
                // RPC), so the remote-chat path keeps the plain run.
                (!config.planner.model.is_empty() && !config.executor.model.is_empty())
                    .then_some(config)
            })
        };

        let steer_cmd = steer && !is_new;
        let restore_text = text.clone();
        let err_chat_id = chat_id.clone();
        let err_message_id = message_id.clone();
        // Access chip maps to SandboxOptions for Claude/Codex/OpenCode.
        // Native-first access mapping (ARCHITECTURE.md §6): Grok/Antigravity
        // drive native CLI sandbox flags, Cursor passes `sandbox` through the
        // shim into SDK params, Cline maps Full access natively via
        // `auto_approve` while ReadOnly/WorkspaceWrite ride the Komet-side
        // ACP permission bridge, and Hermes/Pi/Qoder/Perch have no native
        // sandbox so the bridge IS their access control.
        let harness_supports_sandbox = resolved.harness.as_ref().is_none_or(|h| {
            !matches!(
                h,
                komet_proto::HarnessId::Cursor
                    | komet_proto::HarnessId::Grok
                    | komet_proto::HarnessId::Hermes
                    | komet_proto::HarnessId::Pi
                    | komet_proto::HarnessId::Antigravity
                    | komet_proto::HarnessId::Cline
                    | komet_proto::HarnessId::Qoder
                    | komet_proto::HarnessId::Perch
            )
        });
        let sandbox_options = if harness_supports_sandbox {
            Some(komet_proto::SandboxOptions::from_level(sandbox))
        } else {
            None
        };
        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result: Result<(), String> = async {
                // Attachments stage FIRST — before the chat row or anything
                // else exists. A staging failure aborts with NOTHING created,
                // instead of stranding a just-minted empty chat with the
                // message gone (the "failed to stage → empty transcript"
                // report). Stage on the host device (sequential — the chunks
                // share one channel), then thread the refs into the prompt
                // text (`with_attachments`, the persisted transport) and the
                // paths onto the Run request (inline image blocks).
                let mut content = text.clone();
                if !element_blocks.is_empty() {
                    content = if content.trim().is_empty() {
                        element_blocks.clone()
                    } else {
                        format!("{}\n\n{}", content.trim_end(), element_blocks)
                    };
                }
                let mut attachment_paths: Vec<String> = Vec::new();
                if !staged.is_empty() {
                    for att in &staged {
                        match attachments::upload_attachment(
                            &engine,
                            cx.background_executor(),
                            host_device_id.as_deref(),
                            att,
                        )
                        .await
                        {
                            Ok(path) => attachment_paths.push(path),
                            Err(err) => {
                                tracing::warn!(name = %att.name, error = %err, "attachment upload failed");
                                return Err(
                                    "Couldn't upload the attachment — the device may be offline."
                                        .to_string(),
                                );
                            }
                        }
                    }
                    // Seed the transcript cache from local bytes so the sent
                    // bubble's thumbnails never round-trip (seedTranscript-
                    // Attachment in the original send path).
                    let seed_device = host_device_id.clone().unwrap_or_else(|| device_id.clone());
                    for (path, att) in attachment_paths.iter().zip(&staged) {
                        if let Some(image) = att.image.as_ref() {
                            attachments::seed_attachment(&seed_device, path, &att.name, image.clone());
                            if seed_device != device_id {
                                attachments::seed_attachment(&device_id, path, &att.name, image.clone());
                            }
                        }
                    }
                    content = attachments::with_attachments(&content, &attachment_paths);
                    // Refresh the echo in place with the attachment refs
                    // (same id, same clock — the bubble grows its thumbnails
                    // without flickering).
                    let refreshed = SessionMessageEntry {
                        id: message_id.clone(),
                        role: komet_doc::MessageRole::User,
                        parts: vec![MessagePart::Text {
                            id: "t0".into(),
                            text: content.clone(),
                        }],
                        created_at,
                        device_id: "local".into(),
                        status: None,
                        continuation_of: None,
                    };
                    let echo_chat_id = chat_id.clone();
                    this.update(cx, |composer, cx| {
                        composer.state.update(cx, |s, cx| {
                            s.remove_echo(&echo_chat_id, &message_id);
                            s.push_echo(&echo_chat_id, refreshed);
                            cx.notify();
                        });
                    })
                    .ok();
                }

                // Resolve the working directory: existing chats keep theirs;
                // new chats run per the checkout plan: the
                // space's folder as-is, an EXISTING worktree of the picked ref
                // (a plain cwd override — multiple sessions share one
                // worktree), or a fresh isolated worktree created off the
                // picked base ref (CreateWorktree on send, targeted at the
                // space's device; the RPC relay-forwards).
                let mut cwd = if is_new {
                    // Project-less sessions run from the host's home dir —
                    // "~" is expanded on the host when the run spawns.
                    space_path.clone().or_else(|| Some("~".to_string()))
                } else {
                    existing_cwd
                }
                .unwrap_or_else(|| ".".to_string());
                let mut worktree_cwd: Option<String> = None;
                // The picked ref rides createChat so the session footer names
                // it from the first frame (it read "Select ref" until the
                // host's diff reconciler got around to stamping the branch).
                let mut chat_branch: Option<String> = None;
                if is_new {
                    match &plan {
                        crate::pickers::CheckoutPlan::CurrentCheckout { branch } => {
                            chat_branch = branch.clone();
                        }
                        crate::pickers::CheckoutPlan::ReuseWorktree { path, branch } => {
                            cwd = path.clone();
                            worktree_cwd = Some(path.clone());
                            chat_branch = Some(branch.clone());
                        }
                        crate::pickers::CheckoutPlan::NewWorktree { base } => {
                            chat_branch = base.clone();
                            if let (Some(repo_path), Some(base)) = (&space_path, base) {
                                let mut params = serde_json::json!({
                                    "repoPath": repo_path,
                                    "branch": base,
                                });
                                if space_remote
                                    && let Some(object) = params.as_object_mut()
                                {
                                    object.insert(
                                        "targetDeviceId".into(),
                                        serde_json::Value::String(device_id.clone()),
                                    );
                                }
                                let value = engine
                                    .client()
                                    .call(methods::CREATE_WORKTREE, params)
                                    .await
                                    .map_err(|e| format!("Worktree failed: {e}"))?;
                                let worktree: komet_proto::Worktree = serde_json::from_value(value)
                                    .map_err(|e| format!("Worktree reply malformed: {e}"))?;
                                cwd = worktree.path.clone();
                                worktree_cwd = Some(worktree.path);
                            }
                        }
                    }
                }

                // Best-effort Mutate createChat with the picked config: the
                // engine resolves device + cwd from the PROJECT row when one
                // is picked; project-less chats name the host device outright
                // (idempotent; the doc host would materialize the chat on
                // first command anyway, so failures are non-fatal).
                if is_new {
                    let mut mutate = serde_json::json!({
                        "op": "createChat",
                        "chatId": chat_id,
                    });
                    if let Some(object) = mutate.as_object_mut() {
                        match &space_id {
                            Some(space_id) => {
                                object.insert(
                                    "spaceId".into(),
                                    serde_json::Value::String(space_id.clone()),
                                );
                            }
                            None => {
                                object.insert(
                                    "deviceId".into(),
                                    serde_json::Value::String(device_id.clone()),
                                );
                            }
                        }
                    }
                    if let Some(object) = mutate.as_object_mut() {
                        if let Some(worktree_cwd) = &worktree_cwd {
                            object.insert(
                                "cwd".into(),
                                serde_json::Value::String(worktree_cwd.clone()),
                            );
                        }
                        if let Some(branch) = &chat_branch {
                            object.insert(
                                "branch".into(),
                                serde_json::Value::String(branch.clone()),
                            );
                        }
                        if let Some(config) = resolved.chat_config(sandbox)
                            && let Ok(config) = serde_json::to_value(&config)
                        {
                            object.insert("config".into(), config);
                        }
                    }
                    if let Err(err) = engine.client().call(methods::MUTATE, mutate).await {
                        tracing::warn!(error = %err, "CreateChat mutate unavailable; doc host will materialize the chat");
                    }
                }

                // Orchestrator: a run that hands planning to the planner and every
                // task to an executor. It is a long call (plans, dispatches, verifies),
                // so it runs detached and the composer is released right away.
                if let Some(orchestrator_config) = orchestrator_config {
                    let request = komet_proto::StartOrchestratorRequest {
                        chat_id: chat_id.clone(),
                        message_id: message_id.clone(),
                        prompt: content.clone(),
                        config: orchestrator_config.clone(),
                        active_permission: sandbox,
                    };
                    let params = serde_json::to_value(&request)
                        .map_err(|e| format!("Send failed: {e}"))?;
                    let composer_handle = this.clone();
                    let engine = engine.clone();
                    let error_chat_id = chat_id.clone();
                    let error_message_id = message_id.clone();
                    cx.spawn(async move |cx| {
                        let result = engine
                            .client()
                            .call(methods::START_ORCHESTRATOR, params)
                            .await;
                        if let Err(err) = result {
                            cx.update(|cx| {
                                if let Some(composer) = composer_handle.upgrade() {
                                    composer.update(cx, |composer, cx| {
                                        composer.failure =
                                            Some(format!("Orchestrator failed: {err}").into());
                                        // Nothing reached the engine: drop the optimistic
                                        // echo and the pending overlay so the transcript
                                        // doesn't keep a message that never ran.
                                        composer.state.update(cx, |s, cx| {
                                            s.remove_echo(&error_chat_id, &error_message_id);
                                            s.end_pending_send(&error_chat_id, &error_message_id);
                                            cx.notify();
                                        });
                                        cx.notify();
                                    });
                                }
                            });
                        }
                    })
                    .detach();
                    return Ok(());
                }

                let command = if steer_cmd {
                    SessionCommandPayload::Steer {
                        prompt: content.clone(),
                        message_id: Some(message_id.clone()),
                    }
                } else {
                    SessionCommandPayload::Run {
                        request: RunRequest {
                            prompt: content.clone(),
                            harness: resolved.harness,
                            model: resolved.model.clone(),
                            reasoning: resolved.reasoning,
                            model_options: resolved.model_options.clone(),
                            cwd,
                            sandbox,
                            sandbox_options: sandbox_options.clone(),
                            auto_approve: false,
                            resume: None,
                            attachments: attachment_paths,
                            worktree: None,
                            permission_timeout_ms: None,
                            use_mcp,
                            mcp: None, mcp_external: Vec::new(),
                        },
                        message_id: message_id.clone(),
                    }
                };
                let command = serde_json::to_value(&command)
                    .map_err(|e| format!("Send failed: {e}"))?;
                let mut params = serde_json::json!({ "chatId": chat_id, "command": command });
                if let Some(target) = rpc_target_device_id
                    && let Some(object) = params.as_object_mut()
                {
                    object.insert(
                        "targetDeviceId".into(),
                        serde_json::Value::String(target),
                    );
                }
                engine
                    .client()
                    .call(methods::QUEUE_COMMAND, params)
                    .await
                    .map_err(|e| format!("Send failed: {e}"))?;
                Ok(())
            }
            .await;
            if result.is_err() && is_new {
                // A failed new-chat send must not strand a just-minted empty
                // chat in the sidebar. Staging now runs before CreateChat, so
                // usually nothing was created — but a post-mutate failure
                // (QueueCommand) still leaves a row. Best-effort delete; a
                // no-op if the chat was never materialized.
                let _ = attachments::call_with_timeout(
                    &engine,
                    cx.background_executor(),
                    methods::MUTATE,
                    serde_json::json!({ "op": "deleteChat", "chatId": err_chat_id }),
                    std::time::Duration::from_secs(5),
                )
                .await;
            }
            this.update(cx, |composer, cx| {
                composer.sending = false;
                if let Err(message) = result {
                    // Failure: red banner, echo removed, prompt back in the
                    // draft, staged files back in the stash. A failed NEW
                    // chat restores to the CANVAS (key "") and navigates back
                    // there — the minted chat is gone (deleted above), so
                    // nothing may restore under its key.
                    let restore_key: String = if is_new {
                        String::new()
                    } else {
                        err_chat_id.clone()
                    };
                    composer.failure = Some(message.into());
                    composer.state.update(cx, |s, cx| {
                        s.remove_echo(&err_chat_id, &err_message_id);
                        s.end_pending_send(&err_chat_id, &err_message_id);
                        if is_new && s.selected_chat.as_deref() == Some(err_chat_id.as_str()) {
                            // Back to the canvas; the navigation draft-swap
                            // loads the restored draft below.
                            s.select_chat(None, cx);
                        }
                        cx.notify();
                    });
                    if is_new && composer.current_key != restore_key {
                        // A re-key swap to the canvas is pending (the
                        // select_chat(None) above); it loads this draft into
                        // the input on flush — setting the input directly
                        // here would be clobbered by that same swap.
                        composer.drafts.insert(restore_key.clone(), restore_text.clone());
                    } else {
                        // Already keyed to the restore target (either an
                        // existing chat, or the deleted row's watch event
                        // re-keyed to the canvas before this handler ran —
                        // no further swap will fire). Set the input directly.
                        composer.input.update(cx, |input, cx| input.set_text(restore_text, cx));
                    }
                    if !staged.is_empty() {
                        // Merge by id (stashAttachments): files the user staged
                        // while the send was in flight survive the hand-back —
                        // draining the minted chat's slot too when the restore
                        // target is the canvas.
                        let mut merged = staged.clone();
                        for key in [err_chat_id.clone(), restore_key.clone()] {
                            if let Some(slot) = composer.attachments.get_mut(&key) {
                                let fresh: Vec<_> = slot
                                    .drain(..)
                                    .filter(|e| !merged.iter().any(|f| f.id == e.id))
                                    .collect();
                                merged.extend(fresh);
                            }
                        }
                        composer.attachments.insert(restore_key.clone(), merged);
                    }
                    if !staged_elements.is_empty() {
                        // Même main-d'œuvre que les fichiers : les éléments
                        // capturés pendant le send reviennent dans la pastille.
                        let mut merged = staged_elements.clone();
                        for key in [err_chat_id.clone(), restore_key.clone()] {
                            if let Some(slot) = composer.elements.get_mut(&key) {
                                let fresh: Vec<_> = slot
                                    .drain(..)
                                    .filter(|e| {
                                        !merged.iter().any(|f| {
                                            f.url == e.url
                                                && f.selector == e.selector
                                                && f.text == e.text
                                        })
                                    })
                                    .collect();
                                merged.extend(fresh);
                            }
                        }
                        composer.elements.insert(restore_key, merged);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn send_edit(&mut self, target_message_id: String, text: String, cx: &mut Context<Self>) {
        // An edit rewrites the transcript in place, so it cannot ride the text
        // outbox (a drained copy would land as a new turn). Name why it is
        // held instead of failing generically — the edited text stays put.
        if let Some(reason) = self.send_block(cx) {
            self.failure = Some(
                format!(
                    "{} — edit not sent; it stays in the transcript until the link is back",
                    capitalized(reason.as_str())
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.failure = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };

        let resolved = self.pickers.read(cx).resolved(cx);
        let existing_cwd = self
            .state
            .read(cx)
            .selected_chat_row()
            .and_then(|c| c.cwd.clone())
            .unwrap_or_else(|| ".".to_string());
        let sandbox = self.state.read(cx).access_mode;
        let harness_supports_sandbox = resolved.harness.as_ref().is_none_or(|h| {
            !matches!(
                h,
                komet_proto::HarnessId::Cursor
                    | komet_proto::HarnessId::Grok
                    | komet_proto::HarnessId::Hermes
                    | komet_proto::HarnessId::Pi
                    | komet_proto::HarnessId::Antigravity
                    | komet_proto::HarnessId::Cline
                    | komet_proto::HarnessId::Qoder
                    | komet_proto::HarnessId::Perch
            )
        });
        let sandbox_options = if harness_supports_sandbox {
            Some(komet_proto::SandboxOptions::from_level(sandbox))
        } else {
            None
        };

        let new_message_id = uuid::Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().timestamp_millis();

        let echo = SessionMessageEntry {
            id: new_message_id.clone(),
            role: komet_doc::MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: text.clone(),
            }],
            created_at,
            device_id: "local".into(),
            status: None,
            continuation_of: None,
        };

        let err_chat_id = chat_id.clone();
        let err_message_id = new_message_id.clone();

        self.state.update(cx, |s, cx| {
            s.truncate_transcript_from(&chat_id, &target_message_id);
            s.push_echo(&chat_id, echo);
            s.begin_pending_send(&chat_id, &new_message_id, chrono::Utc::now());
            cx.notify();
        });

        self.failure = None;
        self.sending = true;
        cx.emit(ComposerEvent::Sent {
            chat_id: chat_id.clone(),
            message_id: new_message_id.clone(),
        });
        cx.notify();

        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result: Result<(), String> = async {
                let command = SessionCommandPayload::Edit {
                    message_id: target_message_id,
                    new_message_id: new_message_id.clone(),
                    request: RunRequest {
                        prompt: text,
                        harness: resolved.harness,
                        model: resolved.model.clone(),
                        reasoning: resolved.reasoning,
                        model_options: resolved.model_options.clone(),
                        cwd: existing_cwd,
                        sandbox,
                        sandbox_options,
                        auto_approve: false,
                        resume: None,
                        attachments: Vec::new(),
                        worktree: None,
                        permission_timeout_ms: None,
                        use_mcp: false,
                        mcp: None,
                        mcp_external: Vec::new(),
                    },
                };
                let command =
                    serde_json::to_value(&command).map_err(|e| format!("Edit failed: {e}"))?;
                let params = serde_json::json!({ "chatId": chat_id, "command": command });
                engine
                    .client()
                    .call(methods::QUEUE_COMMAND, params)
                    .await
                    .map_err(|e| format!("Edit failed: {e}"))?;
                Ok(())
            }
            .await;

            this.update(cx, |composer, cx| {
                composer.sending = false;
                if let Err(message) = result {
                    composer.failure = Some(message.into());
                    composer.state.update(cx, |s, cx| {
                        s.remove_echo(&err_chat_id, &err_message_id);
                        s.end_pending_send(&err_chat_id, &err_message_id);
                        cx.notify();
                    });
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn interrupt(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        let params = serde_json::json!({
            "chatId": chat_id,
            "command": { "kind": "interrupt" },
        });
        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::QUEUE_COMMAND, params).await;
            if let Err(err) = result {
                this.update(cx, |composer, cx| {
                    composer.failure = Some(format!("Stop failed: {err}").into());
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    fn press_escape_stop(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.run_live(cx) {
            self.escape_stop_armed_at = None;
            return false;
        }
        let now = Instant::now();
        if let Some(armed) = self.escape_stop_armed_at
            && now.duration_since(armed) < Duration::from_secs(3)
        {
            self.escape_stop_armed_at = None;
            self.interrupt(cx);
            cx.notify();
            return true;
        }
        self.escape_stop_armed_at = Some(now);
        cx.notify();
        // The arming window lapses on its own; clear the hint state so
        // "Press Esc again" can't outlive it.
        let expires_in = Duration::from_secs(3);
        self.escape_hint_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(expires_in).await;
            this.update(cx, |composer, cx| {
                composer.escape_stop_armed_at = None;
                composer.escape_hint_task = None;
                cx.notify();
            })
            .ok();
        }));
        false
    }

    fn is_escape_stop_armed(&self, cx: &App) -> bool {
        // Only while a run is live and the 3s stop window is still open —
        // otherwise a stale arming would show "Press Esc again" with nothing
        // to stop.
        self.run_live(cx)
            && self
                .escape_stop_armed_at
                .is_some_and(|armed| armed.elapsed() < Duration::from_secs(3))
    }

    fn mention_escape(&mut self, _: &MentionEscape, _: &mut Window, cx: &mut Context<Self>) {
        if self.press_escape_stop(cx) {
            return;
        }
        cx.propagate();
    }

    // ---- wizard glue ----

    /// Repaint twice a second while the approval card counts down; stops when
    /// the request resolves or a different deadline takes over. The engine
    /// owns the auto-deny — this only keeps the visible label honest.
    fn sync_permission_countdown(&mut self, cx: &mut Context<Self>) {
        let expires_at = {
            let state = self.state.read(cx);
            pending_permission_request(&state.transcript).and_then(|request| request.expires_at)
        };
        let Some(deadline) = expires_at else {
            self.permission_tick = None;
            return;
        };
        if self
            .permission_tick
            .as_ref()
            .is_some_and(|(served, _)| *served == deadline)
        {
            return;
        }
        self.permission_tick = Some((
            deadline,
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let Some(next) = this
                        .update(cx, |composer, cx| {
                            let state = composer.state.read(cx);
                            let pending = pending_permission_request(&state.transcript)
                                .and_then(|request| request.expires_at);
                            cx.notify();
                            pending
                        })
                        .ok()
                    else {
                        break;
                    };
                    if next != Some(deadline) {
                        break;
                    }
                }
            }),
        ));
    }

    fn wizard_select(&mut self, option_ix: usize, cx: &mut Context<Self>) {
        let Some(wizard) = self.wizard.as_mut() else {
            return;
        };
        let step = wizard.select(option_ix);
        match step {
            WizardStep::AutoAdvance => self.schedule_auto_advance(cx),
            WizardStep::Done(answers) => self.wizard_finish(answers, cx),
            WizardStep::Stay => {}
        }
        cx.notify();
    }

    /// The dock's "Other" field mirrored into the reducer.
    fn on_wizard_edited(&mut self, cx: &mut Context<Self>) {
        if self.wizard.is_none() {
            return;
        }
        let text = self.wizard_input.read(cx).text().to_string();
        if let Some(wizard) = self.wizard.as_mut() {
            wizard.set_typed(text);
        }
        cx.notify();
    }

    /// Enter in the dock's field submits the page (Shift-Enter stays a
    /// newline, owned by the input itself).
    fn on_wizard_submit(&mut self, cx: &mut Context<Self>) {
        self.on_wizard_edited(cx);
        self.wizard_advance(cx);
    }

    fn schedule_auto_advance(&mut self, cx: &mut Context<Self>) {
        self.advance_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(AUTO_ADVANCE_MS))
                .await;
            this.update(cx, |composer, cx| composer.wizard_advance(cx))
                .ok();
        }));
    }

    fn wizard_advance(&mut self, cx: &mut Context<Self>) {
        let Some(wizard) = self.wizard.as_mut() else {
            return;
        };
        let step = wizard.advance();
        let typed = wizard.typed().to_string();
        match step {
            WizardStep::Done(answers) => self.wizard_finish(answers, cx),
            _ => {
                // Re-bind the dock field to the page's own typed answer.
                self.wizard_input
                    .update(cx, |input, cx| input.set_text(typed, cx));
                cx.notify();
            }
        }
    }

    fn wizard_back(&mut self, cx: &mut Context<Self>) {
        let Some(wizard) = self.wizard.as_mut() else {
            return;
        };
        if wizard.back() {
            let typed = wizard.typed().to_string();
            self.wizard_input
                .update(cx, |input, cx| input.set_text(typed, cx));
            cx.notify();
        }
    }

    /// Escape (or the Cancel button): resolve the question with no answers.
    /// Every harness maps an empty answer set to decline/cancel — never to an
    /// implicit allow.
    fn wizard_cancel(&mut self, cx: &mut Context<Self>) {
        self.wizard_finish(Vec::new(), cx);
    }

    /// Submit RespondInput and retire the panel.
    fn wizard_finish(&mut self, answers: Vec<UserInputAnswer>, cx: &mut Context<Self>) {
        let Some(wizard) = self.wizard.take() else {
            return;
        };
        self.advance_task = None;
        self.answered_requests.insert(wizard.request_id.clone());
        // Only the dock field is cleared; a draft in the prompt input is the
        // user's and survives the answer.
        self.wizard_input
            .update(cx, |input, cx| input.set_text("", cx));
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        let request_id = wizard.request_id.clone();
        let command = SessionCommandPayload::RespondInput {
            request_id: request_id.clone(),
            answers,
        };
        let params = match serde_json::to_value(&command) {
            Ok(value) => serde_json::json!({ "chatId": chat_id, "command": value }),
            Err(_) => return,
        };
        self.send_task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::QUEUE_COMMAND, params).await;
            if let Err(err) = result {
                this.update(cx, |composer, cx| {
                    composer.failure = Some(format!("Answer failed: {err}").into());
                    // The answer never left this device — put the panel back.
                    composer.answered_requests.remove(&request_id);
                    cx.notify();
                })
                .ok();
                return;
            }
            // Safety net against a dead-looking session: the command queued,
            // but the host may still REJECT it (e.g. the run's resolver is
            // gone). If the very same request is still the live pending input
            // once the host has had ample time to execute and the resolved
            // flag to sync back, the answer demonstrably didn't take —
            // un-hide the panel instead of leaving the question unanswerable.
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |composer, cx| {
                let still_pending = pending_input_requests(&composer.state.read(cx).transcript)
                    .iter()
                    .any(|request| request.request_id == request_id && request.actionable);
                if still_pending && composer.answered_requests.remove(&request_id) {
                    cx.notify();
                }
            })
            .ok();
        }));
        self.refocus_input_pending = true;
        cx.notify();
    }

    fn on_wizard_key(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
        // Keys bubbling out of the dock's field must not double-handle: digits
        // select options only while that field is empty, and Enter is the
        // field's own Submit action when it has focus.
        let input_focused = self.wizard_input.read(cx).focus_handle.is_focused(window);
        let input_empty = self.wizard_input.read(cx).is_empty();
        let key = event.keystroke.key.as_str();
        if let Ok(digit) = key.parse::<usize>()
            && (1..=9).contains(&digit)
        {
            if !input_focused || input_empty {
                self.wizard_select(digit - 1, cx);
                // Consumed as a selection: stop the platform from also
                // inserting the digit into the focused field.
                cx.stop_propagation();
            }
        } else if key == "enter" {
            if !input_focused {
                self.wizard_advance(cx);
                cx.stop_propagation();
            }
        } else if key == "escape" {
            // Escape is the question's cancel — never the prompt's stop
            // window. When the field has focus its own binding already
            // emitted `Cancelled`; this covers focus on the dock chrome.
            self.wizard_cancel(cx);
            cx.stop_propagation();
        }
    }

    fn on_permission_key(
        &mut self,
        event: &KeyDownEvent,
        request_id: String,
        choices: Vec<komet_proto::PermissionChoice>,
        actions: Vec<komet_proto::AgentPermissionAction>,
        cx: &mut Context<Self>,
    ) {
        // `keystroke.key` is the unmodified name, so Shift-Tab arrives as
        // "tab" with the shift flag — spell it the way `permission_key`
        // matches, or the Prev arm can never fire.
        let key = if event.keystroke.key == "tab" && event.keystroke.modifiers.shift {
            "shift-tab"
        } else {
            event.keystroke.key.as_str()
        };

        // Build resolved actions (mirroring render_permission_panel logic)
        let mut resolved_actions: Vec<komet_proto::PermissionChoice> = Vec::new();
        if !actions.is_empty() {
            for a in &actions {
                if a.behavior == komet_proto::PermissionBehavior::Allow {
                    resolved_actions.push(komet_proto::PermissionChoice::Allow);
                } else {
                    resolved_actions.push(komet_proto::PermissionChoice::Deny);
                }
            }
        } else {
            resolved_actions = choices.clone();
        }

        // Digit keys select actions by index (1-9)
        let len = resolved_actions.len();
        match permission_key(key) {
            PermissionKey::Choose(index) => {
                if let Some(decision) = resolved_actions.get(index).cloned() {
                    self.answer_permission(request_id, decision, cx);
                    cx.stop_propagation();
                }
            }
            PermissionKey::Primary => {
                // Tab pick first; otherwise the plain Allow — never an
                // AllowAlways the user did not choose.
                let index = self
                    .permission_cursor
                    .or_else(|| primary_permission_index(&resolved_actions));
                if let Some(decision) = index.and_then(|i| resolved_actions.get(i)).cloned() {
                    self.answer_permission(request_id, decision, cx);
                    cx.stop_propagation();
                }
            }
            PermissionKey::Next => {
                if len > 0 {
                    self.permission_cursor = Some(
                        self.permission_cursor
                            .map_or(0, |current| (current + 1) % len),
                    );
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            PermissionKey::Prev => {
                if len > 0 {
                    self.permission_cursor = Some(
                        self.permission_cursor
                            .map_or(len - 1, |current| (current + len - 1) % len),
                    );
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            PermissionKey::ArmStop => {
                // Escape must never approve or deny: it closes the card and
                // arms the composer's stop window, in that order.
                self.permission_cursor = None;
                self.press_escape_stop(cx);
                cx.stop_propagation();
            }
            PermissionKey::Ignore => {}
        }
    }

    /// Send one permission decision, with the sandbox mutation `AllowAlways`
    /// implies. Digits, Tab+Enter and the card's buttons all converge here.
    fn answer_permission(
        &mut self,
        request_id: String,
        decision: komet_proto::PermissionChoice,
        cx: &mut Context<Self>,
    ) {
        // AllowAlways(Pattern/Chat) must MUTATE the sandbox table
        // (updatedPermissions), not just answer once: chat-scope always-allow
        // lifts the session's bash fallback for OpenCode and auto-approves
        // Codex.
        let updated = match &decision {
            komet_proto::PermissionChoice::AllowAlways { .. } => {
                let mut opts =
                    komet_proto::SandboxOptions::from_level(self.state.read(cx).access_mode);
                if let Some(perms) = &mut opts.opencode {
                    if let Some(pos) = perms.bash.patterns.iter().position(|(p, _)| p == "*") {
                        perms.bash.patterns[pos] = ("*".into(), komet_proto::Perm::Allow);
                    } else {
                        perms
                            .bash
                            .patterns
                            .push(("*".into(), komet_proto::Perm::Allow));
                    }
                }
                Some(opts)
            }
            _ => None,
        };
        self.permission_cursor = None;
        self.refocus_input_pending = true;
        self.send_permission_decision(request_id, decision, updated, cx);
    }

    fn send_permission_decision(
        &mut self,
        request_id: String,
        decision: komet_proto::PermissionChoice,
        updated_permissions: Option<komet_proto::SandboxOptions>,
        cx: &mut Context<Self>,
    ) {
        self.answered_requests.insert(request_id.clone());
        if let Some(engine) = self.state.read(cx).engine().cloned() {
            let payload = komet_doc::SessionCommandPayload::Permit {
                request_id: request_id.clone(),
                decision: komet_proto::PermissionDecision {
                    request_id: request_id.clone(),
                    choice: decision,
                    selected_action_id: None,
                    updated_permissions,
                },
            };
            let params = serde_json::json!({
                "chatId": self.state.read(cx).selected_chat.clone().unwrap_or_default(),
                "command": serde_json::to_value(&payload).unwrap_or_default()
            });
            cx.spawn(async move |_, _| {
                engine
                    .client()
                    .call(komet_rpc::methods::QUEUE_COMMAND, params)
                    .await
                    .ok();
            })
            .detach();
        }
        self.refocus_input_pending = true;
        cx.notify();
    }

    // ---- render pieces ----

    /// The agent-asked-a-question dock, rendered ABOVE the still-usable
    /// composer (komet question-panel.tsx chrome: the same floating pill,
    /// uppercase header + "1/3" counter chip, option rows with number kbd
    /// chips, an "Other" field when the host allows free text, and a
    /// Back / Cancel / Next-Submit footer). The passive history card lives in
    /// the thread; this is the one active affordance.
    fn render_wizard(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = Theme::of(cx).clone();
        let Some(wizard) = self.wizard.clone() else {
            return gpui::Empty.into_any_element();
        };
        let counter = wizard.counter();
        let Some(question) = wizard.current().cloned() else {
            return gpui::Empty.into_any_element();
        };
        let page = wizard.page;
        let last = page + 1 >= wizard.questions.len();
        let typed_empty = self.wizard_input.read(cx).is_empty();
        let allows_free_text = question.allow_free_text;
        let can_advance = wizard.page_has_pick() || (allows_free_text && !typed_empty);
        // Questions queued behind this one stay in the thread; say so here so
        // the dock never looks like the only thing the agent is waiting on.
        let queued = pending_input_requests(&self.state.read(cx).transcript)
            .into_iter()
            .filter(|request| request.actionable && request.request_id != wizard.request_id)
            .count();

        let options = question.options.iter().enumerate().map(|(ix, label)| {
            // Selection reads on the row only while no typed override exists
            // (typed answers win — komet question-panel.tsx `isSel`).
            let picked = wizard.is_picked(ix) && !(allows_free_text && !typed_empty);
            let description = question
                .option_descriptions
                .get(ix)
                .filter(|description| !description.is_empty())
                .cloned();
            div()
                .id(("wizard-option", ix))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(if picked {
                    crate::theme::ink(0.16)
                } else {
                    gpui::transparent_black()
                })
                // komet question-panel.tsx option rows: `transition-colors`.
                .bg(if picked {
                    crate::theme::ink(0.09)
                } else {
                    motion::hover_blend(
                        &format!("wizard-option-{ix}"),
                        crate::theme::ink(0.025),
                        crate::theme::ink(0.06),
                    )
                })
                .on_hover(motion::hover_listener(
                    format!("wizard-option-{ix}"),
                    cx.entity_id(),
                ))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.wizard_select(ix, cx)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if picked {
                                    theme.text
                                } else {
                                    theme.text.opacity(0.9)
                                })
                                .child(SharedString::from(label.clone())),
                        )
                        .when_some(description, |el, description| {
                            el.child(
                                div()
                                    .text_size(px(12.0))
                                    .line_height(px(16.0))
                                    .text_color(theme.text_muted.opacity(0.75))
                                    .child(SharedString::from(description)),
                            )
                        }),
                )
                // A checked box makes multi-select state readable at a
                // glance (the row wash alone is too subtle while several
                // rows carry it).
                .when(question.multi_select, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .size(px(18.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(if picked {
                                theme.text_muted
                            } else {
                                crate::theme::ink(0.2)
                            })
                            .when(picked, |el| {
                                el.child(
                                    crate::icons::icon(crate::icons::CHECK)
                                        .size(px(12.0))
                                        .text_color(theme.text),
                                )
                            }),
                    )
                })
                .when(ix < 9, |el| {
                    el.child(
                        // Number kbd chip: `size-[22px] rounded-md text-[11px]`.
                        div()
                            .flex_none()
                            .size(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .bg(if picked {
                                crate::theme::ink(0.16)
                            } else {
                                crate::theme::ink(0.05)
                            })
                            .text_size(px(11.0))
                            .text_color(if picked {
                                theme.text
                            } else {
                                theme.text_muted.opacity(0.6)
                            })
                            .child(SharedString::from(format!("{}", ix + 1))),
                    )
                })
        });

        div()
            .id("question-dock")
            .track_focus(&self.wizard_focus)
            .on_action(cx.listener(|this, _: &MentionEscape, _, cx| this.wizard_cancel(cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_wizard_key(event, window, cx)
            }))
            .w_full()
            .min_w_0()
            .rounded(px(26.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.input_glass_bg())
            .when(!theme.is_glass(), |el| el.shadow_lg())
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(16.0))
                    .pt(px(16.0))
                    .flex()
                    .flex_col()
                    // Header: tracked uppercase + counter chip when paged,
                    // plus how many questions wait behind this one.
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted.opacity(0.6))
                                    .child(SharedString::from(crate::popover::tracked_upper(
                                        &question.header,
                                    ))),
                            )
                            .when(wizard.questions.len() > 1, |el| {
                                el.child(
                                    div()
                                        .h(px(20.0))
                                        .px(px(6.0))
                                        .flex()
                                        .items_center()
                                        .rounded(px(6.0))
                                        .bg(crate::theme::ink(0.06))
                                        .text_size(px(10.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted.opacity(0.6))
                                        .child(SharedString::from(counter)),
                                )
                            })
                            .when(queued > 0, |el| {
                                el.child(
                                    div()
                                        .h(px(20.0))
                                        .px(px(6.0))
                                        .flex()
                                        .items_center()
                                        .rounded(px(6.0))
                                        .bg(crate::theme::ink(0.06))
                                        .text_size(px(10.0))
                                        .text_color(theme.text_muted.opacity(0.6))
                                        .child(SharedString::from(if queued == 1 {
                                            "+1 queued".to_owned()
                                        } else {
                                            format!("+{queued} queued")
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .mt(px(6.0))
                            .text_size(px(15.0))
                            .line_height(px(20.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(SharedString::from(question.question.clone())),
                    )
                    .when(question.multi_select, |el| {
                        el.child(
                            div()
                                .mt(px(4.0))
                                .text_size(px(12.0))
                                .text_color(theme.text_muted.opacity(0.65))
                                .child(SharedString::from("Select one or more options.")),
                        )
                    })
                    // A secret answer is never written to the transcript or
                    // exported — say it before the field, not after.
                    .when(question.secret, |el| {
                        el.child(
                            div()
                                .mt(px(4.0))
                                .text_size(px(12.0))
                                .text_color(theme.text_muted.opacity(0.65))
                                .child(SharedString::from(
                                    "Sensitive: this answer is not kept in the transcript.",
                                )),
                        )
                    })
                    .child(
                        div()
                            .mt(px(12.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .children(options),
                    )
                    // "Other" over a hairline — only when the host takes a
                    // free-text answer.
                    .when(allows_free_text, |el| {
                        el.child(
                            div()
                                .mt(px(12.0))
                                .border_t_1()
                                .border_color(crate::theme::hairline(0.06))
                                .pt(px(10.0))
                                .pb(px(4.0))
                                .px(px(4.0))
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted.opacity(0.6))
                                        .child(SharedString::from(crate::popover::tracked_upper(
                                            "Other",
                                        ))),
                                )
                                .child(self.wizard_input.clone()),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px(px(16.0))
                    .pb(px(16.0))
                    .pt(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(if page > 0 {
                                crate::popover::btn_ghost(
                                    &theme,
                                    "Back",
                                    "wizard-back",
                                    cx.entity_id(),
                                )
                                .id("wizard-back")
                                .on_click(cx.listener(|this, _, _, cx| this.wizard_back(cx)))
                                .into_any_element()
                            } else {
                                gpui::Empty.into_any_element()
                            })
                            .child(
                                crate::popover::btn_ghost(
                                    &theme,
                                    "Cancel",
                                    "wizard-cancel",
                                    cx.entity_id(),
                                )
                                .id("wizard-cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.wizard_cancel(cx))),
                            ),
                    )
                    .child(
                        crate::popover::btn_primary(&theme, if last { "Submit" } else { "Next" })
                            .id("wizard-submit")
                            .px(px(16.0))
                            .when(!can_advance, |el| el.opacity(0.4))
                            .on_click(cx.listener(|this, _, _, cx| this.wizard_advance(cx))),
                    ),
            )
            .into_any_element()
    }

    /// A surface card —
    /// title, muted description, tool-input detail, then a row of provider
    /// actions (fallback: Deny danger + Allow primary). Allow-always rides as
    /// an extra secondary action and persists via `updated_permissions`.
    fn render_permission_panel(
        &mut self,
        pending: PendingPermissionRequest,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let PendingPermissionRequest {
            request_id,
            kind,
            summary,
            choices,
            actions,
            expires_at,
            ..
        } = pending;
        let theme = Theme::of(cx).clone();
        let countdown =
            permission_countdown_label(chrono::Utc::now().timestamp_millis(), expires_at);

        // Title / description split: the kind names WHAT runs,
        // the summary stays the one-line ask.
        let detail_line = match &kind {
            komet_proto::PermissionKind::Command { cmdline } => Some(cmdline.clone()),
            komet_proto::PermissionKind::FileWrite { path } => Some(path.clone()),
            _ => None,
        };

        // Provider-native actions win (`request.actions` when
        // non-empty); otherwise derive from the fixed choice set.
        let mut resolved_actions: Vec<(String, String, bool)> = Vec::new(); // (id, label, is_allow)
        if !actions.is_empty() {
            for a in &actions {
                resolved_actions.push((
                    a.id.clone(),
                    a.label.clone(),
                    a.behavior == komet_proto::PermissionBehavior::Allow,
                ));
            }
        } else {
            for c in &choices {
                match c {
                    komet_proto::PermissionChoice::Deny => {
                        resolved_actions.push(("deny".into(), "Deny".into(), false))
                    }
                    komet_proto::PermissionChoice::Allow => {
                        resolved_actions.push(("accept".into(), "Allow".into(), true))
                    }
                    komet_proto::PermissionChoice::AllowAlways { .. } => {
                        resolved_actions.push(("allow-always".into(), "Allow always".into(), true))
                    }
                }
            }
        }

        let send_decision = move |this: &mut Self,
                                  rid: String,
                                  decision: komet_proto::PermissionChoice,
                                  updated_permissions: Option<komet_proto::SandboxOptions>,
                                  cx: &mut Context<Self>| {
            this.answered_requests.insert(rid.clone());
            let payload = komet_doc::SessionCommandPayload::Permit {
                request_id: rid.clone(),
                decision: komet_proto::PermissionDecision {
                    request_id: rid.clone(),
                    choice: decision,
                    selected_action_id: None,
                    updated_permissions,
                },
            };
            if let Some(engine) = this.state.read(cx).engine().cloned()
                && let Some(chat_id) = this.state.read(cx).selected_chat.clone()
            {
                let params = serde_json::json!({
                    "chatId": chat_id,
                    "command": serde_json::to_value(&payload).unwrap_or_default()
                });
                let request_id_for_revert = rid.clone();
                cx.spawn(async move |this, cx| {
                    let result = engine
                        .client()
                        .call(komet_rpc::methods::QUEUE_COMMAND, params)
                        .await;
                    if result.is_err() {
                        // Send failed — unhide so user can retry
                        this.update(cx, |composer, cx| {
                            if composer.run_live(cx) {
                                composer.answered_requests.remove(&request_id_for_revert);
                            }
                            cx.notify();
                        })
                        .ok();
                    } else {
                        // Safety net: if doc didn't mark resolved within 2s, retry is needed
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        this.update(cx, |composer, cx| {
                            let (still_pending, resolved) = {
                                let transcript = &composer.state.read(cx).transcript;
                                (
                                    pending_permission_request(transcript).is_some_and(|pending| {
                                        pending.request_id == request_id_for_revert
                                    }),
                                    permission_request_resolved(transcript, &request_id_for_revert),
                                )
                            };
                            if still_pending && !resolved {
                                // Host hasn't resolved — allow retry, but keep hidden briefly
                                // Check again after another second before exposing
                                let rid2 = request_id_for_revert.clone();
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor().timer(Duration::from_secs(1)).await;
                                    this.update(cx, |composer, cx| {
                                        let (resolved, pending) = {
                                            let t = &composer.state.read(cx).transcript;
                                            (
                                                permission_request_resolved(t, &rid2),
                                                pending_permission_request(t).is_some_and(
                                                    |pending| pending.request_id == rid2,
                                                ),
                                            )
                                        };
                                        // Both retry paths unhide the same way:
                                        // the request is still actionable.
                                        if resolved || pending && composer.run_live(cx) {
                                            composer.answered_requests.remove(&rid2);
                                        }
                                        cx.notify();
                                    })
                                    .ok();
                                })
                                .detach();
                            } else if resolved {
                                // Keep hidden; will be cleared by on_state_changed latch
                            }
                        })
                        .ok();
                    }
                })
                .detach();
            }
            cx.notify();
        };

        let req_for_keys = request_id.clone();
        let choices_for_keys = choices.clone();
        let actions_for_keys = actions.clone();
        let mut card = div()
            .id("permission-panel")
            .track_focus(&self.permission_focus)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.on_permission_key(
                    event,
                    req_for_keys.clone(),
                    choices_for_keys.clone(),
                    actions_for_keys.clone(),
                    cx,
                )
            }))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .rounded(px(26.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.input_glass_bg())
            .when(!theme.is_glass(), |el| el.shadow_lg());

        let kind_icon = match &kind {
            komet_proto::PermissionKind::Command { .. } => icons::TERMINAL,
            komet_proto::PermissionKind::FileWrite { .. } => icons::PEN,
            komet_proto::PermissionKind::Tool { .. } => icons::WIDGET,
        };
        let mut body = div()
            .w_full()
            .min_w_0()
            .px(px(16.0))
            .pt(px(16.0))
            .pb(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            // Eyebrow: matches `question-dock` tracked-uppercase header + chip.
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                icon(kind_icon)
                                    .size(px(13.0))
                                    .text_color(theme.text_muted.opacity(0.65))
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted.opacity(0.6))
                                    .child(SharedString::from(crate::popover::tracked_upper(
                                        "Permission",
                                    ))),
                            ),
                    )
                    .when_some(countdown, |el, label| {
                        el.child(
                            div()
                                .h(px(20.0))
                                .px(px(7.0))
                                .flex()
                                .items_center()
                                .rounded(px(6.0))
                                .bg(crate::theme::ink(0.06))
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted.opacity(0.7))
                                .child(label),
                        )
                    }),
            )
            // Summary headline.
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(14.0))
                    .line_height(px(20.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(SharedString::from(summary)),
            );

        // Monospace detail (command / path): each line is fixed-height & truncated.
        if let Some(detail) = &detail_line {
            let (lines, truncated_by) = permission_detail_lines(detail);
            body = body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(10.0))
                    .bg(crate::theme::ink(0.035))
                    .border_1()
                    .border_color(crate::theme::hairline(0.06))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .children(
                        lines.into_iter().map(|line| {
                            div().h(px(16.0)).w_full().min_w_0().truncate().child(line)
                        }),
                    )
                    .when(truncated_by > 0, |block| {
                        block.child(
                            div()
                                .h(px(16.0))
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(SharedString::from(format!("… {truncated_by} more lines"))),
                        )
                    }),
            );
        }

        // Footer separated by the same subtle hairline as `question-dock`.
        let cursor = self.permission_cursor;
        let action_buttons = resolved_actions.into_iter().enumerate().map(
            |(index, (action_id, label, is_allow))| {
                let req = request_id.clone();
                let decision: komet_proto::PermissionChoice =
                    if action_id == "allow-always" || label == "Allow always" {
                        komet_proto::PermissionChoice::AllowAlways {
                            scope: komet_proto::Scope::Chat,
                        }
                    } else if is_allow {
                        komet_proto::PermissionChoice::Allow
                    } else {
                        komet_proto::PermissionChoice::Deny
                    };
                let is_always = matches!(
                    decision,
                    komet_proto::PermissionChoice::AllowAlways { .. }
                );
                let element_id = format!("perm-action-{}-{action_id}", req);
                let btn = if is_allow && !is_always {
                    crate::popover::btn_primary(&theme, &label)
                        .id(SharedString::from(element_id))
                        .px(px(14.0))
                        .gap(px(5.0))
                } else {
                    crate::popover::btn_ghost(
                        &theme,
                        &label,
                        &element_id,
                        cx.entity_id(),
                    )
                    .id(SharedString::from(element_id))
                    .px(px(12.0))
                    .gap(px(5.0))
                    .when(!is_allow, |el| {
                        el.text_color(theme.danger)
                            .hover(|s| s.bg(theme.danger.opacity(0.10)))
                    })
                };
                btn.when(cursor == Some(index), |el| {
                    el.border_1().border_color(theme.text.opacity(0.45))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let updated = match &decision {
                        komet_proto::PermissionChoice::AllowAlways { .. } => {
                            let mut opts = komet_proto::SandboxOptions::from_level(
                                this.state.read(cx).access_mode,
                            );
                            if let Some(perms) = &mut opts.opencode {
                                if let Some(pos) =
                                    perms.bash.patterns.iter().position(|(p, _)| p == "*")
                                {
                                    perms.bash.patterns[pos] =
                                        ("*".into(), komet_proto::Perm::Allow);
                                } else {
                                    perms
                                        .bash
                                        .patterns
                                        .push(("*".into(), komet_proto::Perm::Allow));
                                }
                            }
                            Some(opts)
                        }
                        _ => None,
                    };
                    send_decision(this, req.clone(), decision.clone(), updated, cx);
                }))
            },
        );

        card = card.child(body).child(
            div()
                .w_full()
                .min_w_0()
                .border_t_1()
                .border_color(crate::theme::hairline(0.06))
                .px(px(16.0))
                .py(px(12.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            icon(icons::DANGER_TRIANGLE)
                                .size(px(12.0))
                                .text_color(theme.warning)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text_muted.opacity(0.75))
                                .child("This agent wants to proceed"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .children(action_buttons),
                ),
        );
        card.into_any_element()
    }

    fn render_send_button(
        &mut self,
        mode: SendButtonMode,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::of(cx);
        // Komet composer-actions.tsx: a size-7 filled circle — up-arrow to
        // send/steer, a dark rounded square on the same light circle to stop.
        match mode {
            SendButtonMode::Stop => div()
                .id("composer-stop")
                .size(px(28.0))
                .flex_none()
                .rounded_full()
                .bg(theme.text)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
                .child(div().size(px(11.0)).rounded(px(3.0)).bg(theme.bg))
                .into_any_element(),
            SendButtonMode::Send | SendButtonMode::Steer | SendButtonMode::Queue => {
                // Dimmed and inert while no project is picked (`send_blocked`
                // also gates `on_submit`, so Enter is a no-op too).
                let blocked = self.send_blocked(cx);
                div()
                    .id("composer-send")
                    .size(px(28.0))
                    .flex_none()
                    .rounded_full()
                    .bg(theme.text)
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(blocked, |el| el.opacity(0.35))
                    .when(!blocked, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.opacity(0.85))
                            .on_click(cx.listener(|this, _, _, cx| this.on_submit(cx)))
                    })
                    .child(
                        crate::icons::icon(crate::icons::ARROW_UP)
                            .size(px(14.0))
                            .text_color(theme.bg),
                    )
                    .into_any_element()
            }
        }
    }
}

/// Focus lands on the prompt input (window-level focus fallbacks — e.g. after
/// the focused terminal panel is hidden — route here).
impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _child = crate::perf::child_frame(crate::perf::ChildView::Composer);
        let theme = Theme::of(cx).clone();
        // Send/answer/decision hand the keyboard back here on the next paint;
        // the surface that had focus may already be gone.
        if std::mem::take(&mut self.refocus_input_pending) {
            let focus = self.input.read(cx).focus_handle.clone();
            window.focus(&focus, cx);
        }
        let wizard_active = self.wizard.is_some();
        if self.mention.token.is_some() && !self.input.focus_handle(cx).is_focused(window) {
            self.reset_mention(None, cx);
        }
        if self.slash.token.is_some() && !self.input.focus_handle(cx).is_focused(window) {
            self.reset_slash(None, cx);
        }
        let mode = self.button_mode(cx);
        let (text_width, has_newline, content_height, last_width, epoch) = {
            let input = self.input.read(cx);
            (
                input.measured_text_width(),
                input.has_newline(),
                input.measured_content_height(),
                input.last_width,
                input.layout_epoch,
            )
        };
        let now = Instant::now();
        // Only measurements taken *after* the last flip may drive the next one
        // (at most one flip per layout pass — a flip invalidates the widths).
        let measured_since_flip = epoch > self.flip_epoch && last_width > 0.0;
        if measured_since_flip {
            // A same-mode width change is an interactive window/pane resize:
            // freeze the mode until sizes settle for RESIZE_SETTLE_MS.
            if self.last_seen_width > 0.0 && (last_width - self.last_seen_width).abs() > 0.5 {
                self.width_changed_at = Some(now);
            }
            self.last_seen_width = last_width;
            if self.expanded_mode {
                if self.expanded_anchor <= 0.0 {
                    self.expanded_anchor = last_width;
                }
            } else {
                // The compact pill's content box is the layout-stable capacity
                // both thresholds measure against.
                self.compact_capacity = last_width - 8.0;
            }
        }
        let resizing = self
            .width_changed_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(RESIZE_SETTLE_MS));
        if resizing && self.settle_task.is_none() {
            // Re-evaluate once the settle window has passed.
            self.settle_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(RESIZE_SETTLE_MS + 20))
                    .await;
                this.update(cx, |composer, cx| {
                    composer.settle_task = None;
                    cx.notify();
                })
                .ok();
            }));
        }
        // Layout-stable compact capacity: measured directly while compact;
        // while expanded, the learned value shifted by any container resize
        // (the expanded input width tracks the container 1:1).
        let capacity = if !self.expanded_mode {
            if last_width > 0.0 {
                last_width - 8.0
            } else {
                f32::MAX // before first measure default to compact
            }
        } else if self.compact_capacity > 0.0 {
            if self.expanded_anchor > 0.0 && last_width > 0.0 {
                self.compact_capacity + (last_width - self.expanded_anchor)
            } else {
                self.compact_capacity
            }
        } else {
            f32::MAX
        };
        let next = composer_flip(
            self.expanded_mode,
            text_width,
            capacity,
            has_newline,
            resizing,
        );
        let committed_flip = next != self.expanded_mode && measured_since_flip;
        if committed_flip {
            self.expanded_mode = next;
            self.flip_epoch = epoch;
            self.expanded_anchor = 0.0;
            // The mode change moves the input width; don't read that jump as
            // an interactive resize.
            self.last_seen_width = 0.0;
        }
        // New chats render expanded regardless of `expanded_mode` (see below),
        // so a mode flip there changes nothing visible — never morph it.
        let new_chat = self.state.read(cx).selected_chat.is_none();
        // Morph clock in ms; dividing by the measurement knob stretches the
        // timeline exactly like shell.rs eval_tween's scaled duration.
        let now_ms = self.morph_clock.elapsed().as_secs_f32() * 1000.0 / motion::speed_scale();
        let route_snap = self
            .route_snap_until
            .is_some_and(|until| Instant::now() < until);
        self.flip_morph = flip_morph_step(
            self.flip_morph,
            committed_flip && !new_chat,
            self.last_rendered_height,
            now_ms,
            motion::reduced_motion(cx),
            route_snap,
        );

        let failure = self.failure.clone();
        // Centered composer column (komet `mx-auto w-full max-w-3xl`).
        let container = div()
            .w_full()
            .max_w(px(768.0))
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(Theme::SPACE_SM))
            .px(px(Theme::SPACE_LG))
            .pb(px(Theme::SPACE_LG))
            .on_action(cx.listener(Self::mention_escape))
            .when_some(failure, |el, message| {
                // komet composer.tsx `Notice` palette: amber for a link hold
                // you can wait out, red for send/run failures. Click dismisses.
                el.child(
                    notice_row(
                        message.clone(),
                        is_link_hold_notice(message.as_ref()),
                        &theme,
                    )
                    .id("composer-failure")
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.failure = None;
                        cx.notify();
                    })),
                )
            });

        // The offline outbox announces itself (transparency plan Task 10): the
        // parked count plus the reason stored with the newest entry, so a held
        // Return reads as a deliberate hold instead of a dead button. Only this
        // chat's entries — another chat's text is not waiting on this composer.
        // Not dismissible — clicking it must never drop a queued message.
        let queued = {
            let key = self.current_key.as_str();
            let state = self.state.read(cx);
            queued_sends_notice(
                state
                    .queued_sends()
                    .iter()
                    .filter(|entry| entry.chat_key == key),
            )
        };
        let container = container.when_some(queued, |el, notice| {
            el.child(notice_row(notice, true, &theme))
        });

        // The local prompt queue is a surface, not a counter (transparency
        // plan Task 11): every held prompt is listed and can be dropped before
        // it is ever sent. Cancelling the front item lets the next drain.
        let mut queue_rows = div().flex().flex_col();
        for (ix, item) in self.prompt_queue.iter().enumerate() {
            queue_rows = queue_rows.child(
                div()
                    .id(("composer-queue-item", ix))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(3.0))
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .text_color(theme.text_muted)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .child(SharedString::from(item.text.clone())),
                    )
                    .child(
                        div()
                            .id(("composer-queue-cancel", ix))
                            .flex_none()
                            .cursor_pointer()
                            .text_color(theme.text_faint)
                            .hover(|s| s.text_color(theme.danger))
                            .child("Cancel")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cancel_queued(&mut this.prompt_queue, ix);
                                cx.notify();
                            })),
                    ),
            );
        }
        let queue_len = self.prompt_queue.len();
        let container = container.when_some(prompt_queue_summary(queue_len), |el, label| {
            el.child(
                div()
                    .id("composer-prompt-queue")
                    .mt(px(6.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_raised.opacity(0.45))
                    .px(px(8.0))
                    .py(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(px(4.0))
                            .pb(px(4.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("Prompt queue"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(theme.text_muted)
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .id("composer-queue-clear")
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .text_color(theme.text_faint)
                                            .hover(|s| s.text_color(theme.danger))
                                            .child("Clear")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.prompt_queue.clear();
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(queue_rows),
            )
        });

        // Turn-boundary steering notice: for agents without mid-turn
        // injection (Grok over ACP today), a "steer" is queued and applies
        // when the current turn finishes. Without this hint the queue read
        // as a dropped steer (user report: "my steer didn't apply until
        // grok already finished").
        let steer_queues = mode == SendButtonMode::Steer
            && self.pickers.read(cx).resolved_steering_mode(cx)
                == Some(komet_proto::SteeringMode::TurnBoundary);
        let container = container.when(steer_queues, |el| {
            el.child(
                div()
                    .mt(px(6.0))
                    .px(px(12.0))
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .text_color(theme.text_muted.opacity(0.8))
                    .child("This agent can't be steered mid-turn — your message will be queued and sent when the current turn finishes."),
            )
        });

        // First Escape while a run is live only arms a 3s stop window; say so
        // explicitly so the second press (which actually stops) isn't a
        // surprise — without this the first press read as a dead key.
        let container = container.when(self.is_escape_stop_armed(cx), |el| {
            el.child(
                div()
                    .id("composer-escape-hint")
                    .mt(px(6.0))
                    .px(px(12.0))
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .text_color(theme.text_muted.opacity(0.8))
                    .child("Press Esc again to stop the current run."),
            )
        });

        if let Some(pending) = pending_permission_request(&self.state.read(cx).transcript) {
            // Optimistic gate: hide panel immediately after click until doc syncs
            if !self.answered_requests.contains(&pending.request_id) {
                let panel = self.render_permission_panel(pending, cx);
                return container.child(motion::fade_quick(
                    "composer-permission",
                    div().w_full().min_w_0().overflow_hidden().child(panel),
                ));
            }
        }
        // The question dock sits ABOVE a live composer: the prompt keeps its
        // focus, draft, steering and send button while the agent waits.
        let container = if wizard_active {
            let dock = self.render_wizard(cx);
            container.child(motion::fade_quick(
                "composer-wizard",
                div().w_full().min_w_0().child(dock),
            ))
        } else {
            container
        };

        // Always use the expanded two-row composer layout (input above, actions
        // below) in both new and existing sessions, matching Antigravity.
        let expanded = true;

        // Committed-height morph: the layout below is already the NEW mode's;
        // only the pill's height (and the entrance fade/text glide driven by
        // `morph_t`) animates. Steady state renders exactly the target.
        // Staged attachments add the wrap strip's height to the pill in BOTH
        // modes (attachment-ui.tsx AttachmentStrip sits above the input row).
        let staged_count = self.staged().len();
        let strip_width_hint = if last_width > 0.0 { last_width } else { 720.0 };
        let strip_h = attachment_strip_height(staged_count, strip_width_hint)
            + element_strip_height(self.staged_elements(), strip_width_hint);
        let base_height = if expanded {
            composer_total_height(content_height)
        } else {
            COMPACT_TOTAL_HEIGHT
        };
        let target_height = base_height + strip_h;
        let (pill_height, morph_t, morphing) = match self.flip_morph {
            Some(m) if !m.done(now_ms) => {
                (m.height(target_height, now_ms), m.progress(now_ms), true)
            }
            _ => (target_height, 1.0, false),
        };
        if !morphing {
            self.flip_morph = None;
        } else {
            // Manual tween drive: keep frames coming (shell.rs motion_active).
            window.request_animation_frame();
        }
        self.last_rendered_height = pill_height;

        let send_button = self.render_send_button(mode, cx);
        let voice_button = self.render_voice_button(window, cx);
        // The plus button offers separate image and generic-file pickers.
        let mut attach = div()
            .id("composer-attach")
            .size(px(28.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            // komet composer-actions.tsx attach: `transition-colors`.
            .bg(motion::hover_blend(
                "composer-attach",
                gpui::transparent_black(),
                crate::theme::ink(0.10),
            ))
            .on_hover(motion::hover_listener("composer-attach", cx.entity_id()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.attach_menu_open = !this.attach_menu_open;
                cx.notify();
            }))
            .child(
                crate::icons::icon(crate::icons::PLUS)
                    .size(px(16.0))
                    .text_color(theme.text_muted),
            );
        if self.attach_menu_open {
            let image_row =
                crate::popover::menu_row(&theme, false, "composer-attach-image", cx.entity_id())
                    .id("composer-attach-image")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.attach_menu_open = false;
                        this.open_file_picker(true, cx);
                        cx.notify();
                    }))
                    .child(
                        crate::icons::icon(crate::icons::IMAGE)
                            .size(px(16.0))
                            .text_color(theme.text_muted),
                    )
                    .child(SharedString::from("Image"));
            let file_row =
                crate::popover::menu_row(&theme, false, "composer-attach-file", cx.entity_id())
                    .id("composer-attach-file")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.attach_menu_open = false;
                        this.open_file_picker(false, cx);
                        cx.notify();
                    }))
                    .child(
                        crate::icons::icon(crate::icons::PAPERCLIP)
                            .size(px(16.0))
                            .text_color(theme.text_muted),
                    )
                    .child(SharedString::from("File"));
            let menu = div()
                .w(px(170.0))
                .flex()
                .flex_col()
                .child(image_row)
                .child(file_row)
                .into_any_element();
            attach = attach.child(crate::popover::anchored_menu_above(
                "composer-attach-menu",
                menu,
                None,
            ));
        }
        // Staged-thumbnail strip (attachment-ui.tsx AttachmentStrip), above
        // the input inside the pill in both modes — followed by the element
        // pills captured via the browser's « Add element » mode.
        let strip = self.render_attachment_strip(&theme, cx);
        let element_strip = self.render_element_strip(&theme, cx);

        // The pill chrome (komet composer.tsx): `rounded-[26px] border
        // border-white/[0.08] bg-white/[0.03] shadow-xl` — a floating pill with
        // a hairline over a faint wash, never a solid grey box. Picker chips,
        // attach, and the send circle all live INSIDE the pill.
        let pill_bg = theme.input_glass_bg();
        // No drop shadow on glass: it paints BEHIND the translucent fill and
        // shows through as an inner glow (theme.rs's card_selected_shadows
        // lesson; user report).
        let pill = div()
            .rounded(px(18.0))
            .bg(theme.glossy_bg(pill_bg))
            .border_1()
            .border_color(theme.border)
            .shadow(if theme.is_frost() {
                theme.glossy_rim_shadow()
            } else {
                theme.glossy_shadow()
            });
        // The pill's bottom edge is stationary on screen (the composer sits at
        // the bottom of the shell column; growth moves the TOP edge), so the
        // controls pin to the bottom and only the text glides with the reveal
        // (round-9 follow-up: the send/attach/chips must not ride the height,
        // and none of them fade — the full cluster stays visible throughout).
        let cluster_dy = morph_cluster_dy(morph_t);
        let body = if expanded {
            // Expanded: textarea on top, actions row absolute at the pill's
            // stationary bottom — constant screen-y through the morph. The
            // text container is laid out at TARGET size (committed layout
            // never reflows mid-tween — the caret can't jump); its top pad
            // eases so the first line glides from its compact resting place.
            // The whole control cluster stays at full alpha — chips,
            // attach and send are all (near-)stationary on the bottom anchor.
            let text_pt = morph_text_pad(morph_t);
            pill.h(px(pill_height))
                .overflow_hidden()
                .relative()
                .flex()
                .flex_col()
                .children(strip)
                .children(element_strip)
                .child(
                    div()
                        .h(px(
                            (base_height - PILL_BORDER_V - ACTIONS_ROW_HEIGHT).max(0.0)
                        ))
                        .px(px(14.0))
                        .pt(px(text_pt))
                        .pb(px(2.0))
                        .child(self.render_input_with_completion(&theme, window, cx)),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(-cluster_dy))
                        .h(px(ACTIONS_ROW_HEIGHT))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .pl(px(10.0))
                        .pr(px(morph_cluster_inset(true, morph_t)))
                        .pt(px(2.0))
                        .pb(px(6.0))
                        .child(attach)
                        .child(div().flex_1().min_w_0().child(self.pickers.clone()))
                        .child(self.render_access_mode_control(&theme, cx))
                        .child(voice_button)
                        .child(send_button),
                )
        } else {
            // Compact pill: input and the actions cluster on one 47px line
            // (`py-3 pl-4 pr-2` textarea, `gap-2 py-1.5 pl-1 pr-2` cluster;
            // the 22.75px line centers to the same 12px inset as `py-3`).
            // The row is BOTTOM-justified: during the collapse morph the pill
            // top sweeps down over a stationary row, the text walks down from
            // its expanded resting place via a decaying relative offset, and
            // the whole inline cluster (chips + attach/send) holds its spot at
            // full alpha (2.5px centering delta gliding in).
            let text_glide = match self.flip_morph {
                Some(m) if morphing => collapse_text_glide(m.from, morph_t),
                _ => 0.0,
            };
            pill.h(px(pill_height))
                .overflow_hidden()
                .flex()
                .flex_col()
                .justify_end()
                .children(strip)
                .children(element_strip)
                .child(
                    div()
                        .h(px(COMPACT_TOTAL_HEIGHT - PILL_BORDER_V))
                        .flex()
                        .flex_row()
                        .items_center()
                        .pl(px(8.0))
                        .child(attach)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(4.0))
                                .pr(px(8.0))
                                .relative()
                                .top(px(-text_glide))
                                .child(self.render_input_with_completion(&theme, window, cx)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .when(self.home_canvas, |el| el.flex_1().min_w_0())
                                .flex()
                                .flex_row()
                                .items_center()
                                // Shared cluster metrics (`gap-1 pl-1 pr-2`,
                                // komet composer-actions.tsx): identical
                                // internals to expanded; the right inset
                                // glides 12→8 on collapse.
                                .gap(px(4.0))
                                .pl(px(4.0))
                                .pr(px(morph_cluster_inset(false, morph_t)))
                                .relative()
                                .top(px(-cluster_dy))
                                .child(self.render_access_mode_control(&theme, cx))
                                .when(self.home_canvas, |el| el.child(div().flex_1().min_w_0()))
                                .child(div().flex_none().child(self.pickers.clone()))
                                .child(voice_button)
                                .child(send_button),
                        ),
                )
        };
        // The file dropzone lives in the shell (the whole conversation column,
        // not just the pill — shell.rs `chat-dropzone`); drops land back here
        // via `add_paths`.
        // Frosted: the pill backdrop-blurs the transcript scrolling under it
        // (the popover glass treatment; radius matches the pill's rounding).
        let input_surface =
            crate::frost::frosted(18.0, 16.0, motion::fade_quick("composer-input", body));
        // Antigravity-inspired two-tier composer frame: outer rounded envelope
        // with visible padding (`p-1`) surrounding both the top picker bar
        // (`Device`, `Project`, `Branch`, `ContextUsage`) and the inner chat pill.
        let top_bar = self
            .pickers
            .update(cx, |pickers, cx| pickers.render_top_bar(window, cx));
        let composer_frame = if let Some(top_bar) = top_bar {
            div()
                .w_full()
                .p(px(4.0))
                .rounded(px(22.0))
                .bg(crate::theme::wash(0.025))
                .border_1()
                .border_color(theme.border.opacity(0.65))
                .flex()
                .flex_col()
                .child(top_bar)
                .child(input_surface)
                .into_any_element()
        } else {
            input_surface.into_any_element()
        };
        let container = container.child(composer_frame);
        let context_footer = (!self.home_canvas)
            .then(|| {
                self.pickers
                    .update(cx, |pickers, cx| pickers.render_session_context_footer(cx))
            })
            .flatten();
        let container = match context_footer {
            Some(footer) => container.child(footer),
            None => container,
        };
        // Full-size preview of a staged thumbnail (AttachmentPreviewDialog).
        if let Some(preview) = self.preview.clone() {
            if std::mem::take(&mut self.preview_focus_pending) {
                window.focus(&self.preview_focus, cx);
            }
            let weak = cx.weak_entity();
            return container.child(attachments::lightbox(
                window.viewport_size(),
                &preview,
                &self.preview_focus,
                move |window, cx| {
                    // Hand focus back to the input so typing (and the next
                    // Escape) lands where it did before the lightbox opened.
                    if let Ok(input_focus) = weak.update(cx, |this, cx| {
                        this.preview = None;
                        cx.notify();
                        this.input.read(cx).focus_handle.clone()
                    }) {
                        window.focus(&input_focus, cx);
                    }
                },
            ));
        }
        container
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_prompt_preserves_and_separates_an_existing_draft() {
        assert_eq!(
            append_action_prompt("My note \n", "Commit these changes.".into()),
            "My note\n\nCommit these changes."
        );
        assert_eq!(
            append_action_prompt("  \n", "Commit these changes.".into()),
            "Commit these changes."
        );
    }

    #[test]
    fn transcript_quote_keeps_existing_draft_and_quotes_every_line() {
        assert_eq!(
            append_transcript_quote("Follow up", "first line\nsecond line"),
            "Follow up\n\nShared from transcript:\n> first line\n> second line\n\n"
        );
        assert_eq!(
            append_transcript_quote("", "one line"),
            "Shared from transcript:\n> one line\n\n"
        );
    }

    #[test]
    fn dictation_is_inserted_at_cursor_without_losing_existing_draft() {
        assert_eq!(
            insert_dictation_text("hello world", 5, "  local voice "),
            "hello local voice world"
        );
        assert_eq!(
            insert_dictation_text("Bonjour", 7, "le monde"),
            "Bonjour le monde"
        );
        assert_eq!(
            insert_dictation_text("déjà écrit", 6, "bonjour"),
            "déjà bonjour écrit"
        );
        assert_eq!(insert_dictation_text("draft", 2, "  "), "draft");
    }

    #[test]
    fn context_menu_offer_depends_on_selection_and_text() {
        // Empty input: only Paste is actionable.
        assert_eq!(
            context_menu_availability(0, false),
            [false, false, true, false]
        );
        // Text but no selection: Select All joins Paste.
        assert_eq!(
            context_menu_availability(4, false),
            [false, false, true, true]
        );
        // A selection makes Cut and Copy actionable too.
        assert_eq!(context_menu_availability(4, true), [true, true, true, true]);
    }

    #[test]
    fn element_chip_label_prefers_selector_then_text() {
        let el = ElementContext {
            tag: "button".into(),
            text: "Submit".into(),
            ..ElementContext::default()
        };
        assert_eq!(element_chip_label(&el), "button · Submit");
        let el = ElementContext {
            selector: "#login".into(),
            ..el
        };
        assert_eq!(element_chip_label(&el), "button · #login");
        let el = ElementContext {
            title: "Example".into(),
            tag: String::new(),
            selector: String::new(),
            text: String::new(),
            ..ElementContext::default()
        };
        assert_eq!(element_chip_label(&el), "element · Example");
    }

    #[test]
    fn element_strip_height_wraps_and_is_empty_when_no_elements() {
        assert_eq!(element_strip_height(&[], 400.0), 0.0);
        let el = ElementContext {
            tag: "div".into(),
            ..ElementContext::default()
        };
        // Une pastille : pad-top + une ligne de 26 px.
        let one = element_strip_height(std::slice::from_ref(&el), 400.0);
        assert!(one > STRIP_PAD_TOP && one < STRIP_PAD_TOP + 40.0);
        // Assez de pastilles pour dépasser la largeur : la hauteur grandit.
        let many: Vec<ElementContext> = (0..12).map(|_| el.clone()).collect();
        assert!(element_strip_height(&many, 300.0) > one);
    }

    #[test]
    fn access_chip_cycles_through_every_level() {
        use komet_proto::SandboxLevel::*;
        assert_eq!(next_access(WorkspaceWrite), DangerFullAccess);
        assert_eq!(next_access(DangerFullAccess), ReadOnly);
        assert_eq!(next_access(ReadOnly), WorkspaceWrite);
    }

    fn tooltip_target(range: Range<usize>, path: &str) -> MentionTooltipTarget {
        MentionTooltipTarget {
            range,
            path: path.into(),
        }
    }

    #[test]
    fn mention_tooltip_wait_survives_pointer_jitter_and_promotes_once() {
        let target = tooltip_target(3..20, "src/composer.rs");
        let waiting = MentionTooltipPhase::Waiting {
            target: target.clone(),
            generation: 1,
        };
        let restarted = mention_tooltip_reduce(waiting.clone(), Some(target.clone()), false, 2);
        assert_eq!(restarted, waiting);
        assert!(matches!(
            restarted,
            MentionTooltipPhase::Waiting { generation: 1, .. }
        ));
        assert_eq!(
            mention_tooltip_promote(restarted.clone(), 2, true),
            restarted,
            "a stale timer must not reveal the tooltip"
        );
        let visible = mention_tooltip_promote(restarted, 1, true);
        assert!(matches!(
            visible,
            MentionTooltipPhase::Visible { generation: 1, .. }
        ));
        assert_eq!(
            mention_tooltip_reduce(visible.clone(), Some(target), false, 3),
            visible,
            "one visible activation keeps its presentation generation stable"
        );
    }

    #[test]
    fn mention_tooltip_changes_target_and_cancels_disappeared_target() {
        let first = tooltip_target(0..10, "src/a.rs");
        let second = tooltip_target(20..30, "src/a.rs");
        let visible = MentionTooltipPhase::Visible {
            target: first,
            generation: 4,
        };
        assert!(matches!(
            mention_tooltip_reduce(visible, Some(second), false, 5),
            MentionTooltipPhase::Waiting { generation: 5, .. }
        ));
        assert_eq!(
            mention_tooltip_promote(
                MentionTooltipPhase::Waiting {
                    target: tooltip_target(20..30, "src/a.rs"),
                    generation: 5,
                },
                5,
                false,
            ),
            MentionTooltipPhase::Hidden
        );
    }

    #[test]
    fn mention_tooltip_stays_visible_over_chip_or_popup_only() {
        assert!(mention_tooltip_contains(true, false));
        assert!(mention_tooltip_contains(false, true));
        assert!(!mention_tooltip_contains(false, false));
    }

    #[test]
    fn mention_wash_moves_wholly_to_the_next_visual_row_at_a_wrap() {
        assert_eq!(
            display_row_segments(12..24, [12, 40]),
            vec![(1, 12, 12..24)]
        );
        assert_eq!(
            display_row_segments(8..24, [12, 40]),
            vec![(0, 0, 8..12), (1, 12, 12..24)]
        );
    }

    #[test]
    fn mention_token_requires_a_token_boundary_and_tracks_full_token() {
        assert_eq!(
            mention_token("Fix @src/com", 12),
            Some(MentionToken {
                range: 4..12,
                query: "src/com".into(),
            })
        );
        assert!(mention_token("mail@example.com", 16).is_none());
        assert!(mention_token("word@file", 9).is_none());
        assert!(mention_token("path/@file", 10).is_none());
        assert_eq!(
            mention_token("See (@lib", 9).map(|token| token.range),
            Some(5..9)
        );
    }

    #[test]
    fn slash_token_only_opens_the_prompt() {
        assert_eq!(
            slash_token("/comp", 5),
            Some(MentionToken {
                range: 0..5,
                query: "comp".into(),
            })
        );
        // Token range spans the whole command word even mid-cursor.
        assert_eq!(
            slash_token("/compact now", 3),
            Some(MentionToken {
                range: 0..8,
                query: "co".into(),
            })
        );
        // Not at offset 0 → prose, not a command.
        assert!(slash_token("run /compact", 12).is_none());
        // Cursor past the command word (typing the argument) → closed.
        assert!(slash_token("/goal ship it", 10).is_none());
        // A typed absolute path is not a command.
        assert!(slash_token("/usr/bin", 8).is_none());
        // Bare "/" with cursor at 0 → closed; cursor after it → open-all.
        assert!(slash_token("/", 0).is_none());
        assert_eq!(slash_token("/", 1).map(|t| t.query), Some(String::new()));
    }

    #[test]
    fn komet_commands_are_strict_and_unknown_text_falls_through() {
        assert_eq!(
            parse_komet_command("/prompt review"),
            Some(("prompt", Some("review")))
        );
        assert_eq!(
            parse_komet_command("/mcp use the configured Supabase tools"),
            Some(("mcp", Some("use the configured Supabase tools")))
        );
        assert_eq!(parse_komet_command("/sandbox"), Some(("sandbox", None)));
        assert!(parse_komet_command("/prompt review extra").is_some());
        assert!(parse_komet_command("please /prompt review").is_none());
        assert!(parse_komet_command("/unknown thing").is_none());
    }

    #[test]
    fn sandbox_command_accepts_explicit_levels_only() {
        assert_eq!(
            parse_sandbox_level(Some("read-only")),
            Some(komet_proto::SandboxLevel::ReadOnly)
        );
        assert_eq!(
            parse_sandbox_level(Some("workspace-write")),
            Some(komet_proto::SandboxLevel::WorkspaceWrite)
        );
        assert_eq!(
            parse_sandbox_level(Some("yolo")),
            Some(komet_proto::SandboxLevel::DangerFullAccess)
        );
        assert_eq!(parse_sandbox_level(Some("unknown")), None);
        assert_eq!(parse_sandbox_level(None), None);
    }

    #[test]
    fn komet_command_entries_are_executable_and_do_not_shadow_native() {
        let native = vec![SlashCommand {
            name: "model".into(),
            description: "native".into(),
            input_hint: None,
            ..SlashCommand::default()
        }];
        let commands = with_komet_commands(
            native,
            [("review".to_string(), None)],
            HarnessId::ClaudeCode,
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.name == "model")
                .count(),
            1
        );
        for name in [
            "new",
            "worktree",
            "prompt",
            "attach",
            "sandbox",
            "mcp",
            "prompt review",
        ] {
            assert!(
                commands.iter().any(|command| command.name == name),
                "missing {name}"
            );
        }
    }

    #[test]
    fn prompt_actions_split_save_delete_and_insert() {
        assert!(matches!(
            parse_prompt_action("review"),
            PromptAction::Insert("review")
        ));
        let PromptAction::Save {
            name,
            harness,
            body,
        } = parse_prompt_action("save review @claude = check the diff")
        else {
            panic!("save action expected");
        };
        assert_eq!(
            (name, harness, body),
            ("review", Some("claude"), "check the diff")
        );
        let PromptAction::Save { harness, .. } = parse_prompt_action("save review = body only")
        else {
            panic!("save action expected");
        };
        assert_eq!(harness, None);
        // A malformed save falls back to insertion of the literal argument.
        assert!(matches!(
            parse_prompt_action("save review without equals"),
            PromptAction::Insert(_)
        ));
        assert!(matches!(
            parse_prompt_action("delete review"),
            PromptAction::Delete("review")
        ));
    }

    #[test]
    fn prompt_entries_are_filtered_by_harness_tag() {
        let commands = with_komet_commands(
            Vec::new(),
            [
                ("everywhere".to_string(), None),
                ("claude only".to_string(), Some("claude".to_string())),
                ("codex only".to_string(), Some("codex".to_string())),
            ],
            HarnessId::ClaudeCode,
        );
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"prompt everywhere"));
        assert!(names.contains(&"prompt claude only"));
        assert!(!names.contains(&"prompt codex only"));
    }

    #[test]
    fn dismissed_mentions_reject_stale_responses() {
        let mut state = FileMentionState {
            token: mention_token("@src", 4),
            request: 7,
            ..FileMentionState::default()
        };
        assert!(mention_response_is_current(&state, 7));
        state.request += 1;
        state.token = None;
        assert!(!mention_response_is_current(&state, 7));
        assert!(!mention_response_is_current(&state, 8));
    }

    #[test]
    fn file_mentions_serialize_to_strict_local_markdown() {
        let raw = local_file_link("src/a file#[x].rs", false);
        assert_eq!(
            raw,
            "[a file#\\[x\\].rs](komet-file:src/a%20file%23%5Bx%5D.rs)"
        );
        let links = file_mention_links(&raw);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].path, "src/a file#[x].rs");
        assert_eq!(links[0].basename, "a file#[x].rs");
        assert!(!links[0].is_dir);

        let folder = local_file_link("src/components", true);
        assert_eq!(folder, "[components](komet-file:src/components/)");
        let links = file_mention_links(&folder);
        assert_eq!(links[0].path, "src/components");
        assert!(links[0].is_dir);
    }

    #[test]
    fn file_mentions_reject_external_or_noncanonical_markdown() {
        assert!(file_mention_links("[site](https://example.com/a)").is_empty());
        assert!(file_mention_links("[a.rs](../a.rs)").is_empty());
        assert!(file_mention_links("[a.rs](src/a file.rs)").is_empty());
        assert!(file_mention_links("[other](src/a.rs)").is_empty());
        assert!(file_mention_links("[a.rs](src/a.rs)").is_empty());
        assert!(file_mention_links("[a.rs](src%5Cfake%5Ca.rs)").is_empty());
        assert!(file_mention_links("[a.rs](src/a%0A.rs)").is_empty());
    }

    #[test]
    fn duplicate_mention_basenames_use_unique_suffixes() {
        let raw = format!(
            "{} {}",
            local_file_link("src/one/mod.rs", false),
            local_file_link("src/two/mod.rs", false)
        );
        let projection = TextProjection::new(&raw);
        assert!(projection.display.contains("one/mod.rs"));
        assert!(projection.display.contains("two/mod.rs"));
    }

    #[test]
    fn mention_suffixes_compare_path_components() {
        let links = vec![
            FileMentionLink {
                range: 0..0,
                basename: "mod.rs".into(),
                path: "foo/mod.rs".into(),
                is_dir: false,
            },
            FileMentionLink {
                range: 0..0,
                basename: "oomod.rs".into(),
                path: "bar/oomod.rs".into(),
                is_dir: false,
            },
        ];
        assert_eq!(
            mention_display_labels(&links),
            vec!["mod.rs".to_string(), "oomod.rs".to_string()]
        );
    }

    #[test]
    fn projection_maps_and_expands_atomic_chip_ranges() {
        let raw = format!("open {} now", local_file_link("src/composer.rs", false));
        let projection = TextProjection::new(&raw);
        let (link, chip) = &projection.mentions[0];
        assert_eq!(
            &projection.display[chip.clone()],
            "\u{00A0}@composer.rs\u{00A0}"
        );
        assert_eq!(projection.display_to_raw(chip.start + 1), link.range.start);
        assert_eq!(projection.display_to_raw(chip.end - 1), link.range.end);
        assert_eq!(
            projection.previous_boundary(link.range.end),
            Some(link.range.start)
        );
        assert_eq!(
            projection.next_boundary(link.range.start),
            Some(link.range.end)
        );
        assert_eq!(
            projection.normalize_range(link.range.start + 2..link.range.end - 2),
            link.range
        );
    }

    #[test]
    fn sent_mention_display_projects_chips_for_the_transcript() {
        let raw = format!(
            "check {} and {}",
            local_file_link("src/composer.rs", false),
            local_file_link("src/components", true)
        );
        let (display, spans) = sent_mention_display(&raw).expect("mentions project");
        assert!(!display.contains(FILE_MENTION_SCHEME));
        assert!(display.contains("composer.rs"));
        assert!(display.contains("components"));
        assert_eq!(spans.len(), 2);
        assert_eq!(
            &display[spans[0].range.clone()],
            "\u{00A0}@composer.rs\u{00A0}"
        );
        assert!(!spans[0].is_dir);
        assert_eq!(spans[0].path.as_ref(), "src/composer.rs");
        assert!(spans[1].is_dir);
        assert_eq!(spans[1].path.as_ref(), "src/components/");
    }

    /// Ordinary prompts must stay on the zero-cost path, including ones that
    /// merely *talk about* the scheme without containing a valid mention.
    #[test]
    fn sent_mention_display_leaves_plain_prompts_untouched() {
        assert_eq!(sent_mention_display("fix the composer"), None);
        assert_eq!(
            sent_mention_display("what is a komet-file: link?"),
            None,
            "scheme substring without a valid mention link"
        );
        assert_eq!(
            sent_mention_display("[a.rs](komet-file:../a.rs)"),
            None,
            "a hostile path never becomes a chip in the transcript either"
        );
    }

    fn question(id: &str, options: &[&str], multi: bool) -> UserInputQuestion {
        UserInputQuestion {
            id: id.into(),
            header: "Header".into(),
            question: format!("Question {id}"),
            options: options.iter().map(|s| s.to_string()).collect(),
            multi_select: multi,
            option_descriptions: Vec::new(),
            allow_free_text: true,
            secret: false,
            default: None,
        }
    }

    #[test]
    fn flip_decision() {
        // Fits in the pill → compact stays compact.
        assert!(!composer_flip(false, 150.0, 300.0, false, false));
        // Overflow → expand.
        assert!(composer_flip(false, 320.0, 300.0, false, false));
        // Newline always expands (either mode, even mid-resize).
        assert!(composer_flip(false, 10.0, 300.0, true, false));
        assert!(composer_flip(true, 10.0, 300.0, true, true));
        // Narrow column (< MIN_COMPACT_INPUT_WIDTH) always expands.
        assert!(composer_flip(false, 10.0, 199.0, false, false));
        assert!(!composer_flip(false, 10.0, 200.0, false, false));
    }

    #[test]
    fn flip_hysteresis_band_prevents_oscillation() {
        let cap = 300.0;
        // Text just over capacity expands…
        assert!(composer_flip(false, cap + 1.0, cap, false, false));
        // …and the SAME width, now expanded, does NOT collapse back — the
        // collapse threshold sits COLLAPSE_HYSTERESIS below the expand one.
        assert!(composer_flip(true, cap + 1.0, cap, false, false));
        // Anywhere inside the band the two modes are both stable (no width in
        // (cap - 32, cap] flips in either direction).
        let in_band = cap - COLLAPSE_HYSTERESIS + 1.0;
        assert!(!composer_flip(false, in_band, cap, false, false));
        assert!(composer_flip(true, in_band, cap, false, false));
        // Comfortably under the band → collapses.
        assert!(!composer_flip(
            true,
            cap - COLLAPSE_HYSTERESIS - 1.0,
            cap,
            false,
            false
        ));
    }

    #[test]
    fn flip_frozen_during_interactive_resize() {
        // While resizing, both modes hold even across their thresholds…
        assert!(!composer_flip(false, 500.0, 300.0, false, true));
        assert!(composer_flip(true, 0.0, 300.0, false, true));
        // …including the narrow-column force-expand.
        assert!(!composer_flip(false, 10.0, 150.0, false, true));
        // Once settled, the same inputs flip.
        assert!(composer_flip(false, 500.0, 300.0, false, false));
        assert!(!composer_flip(true, 0.0, 300.0, false, false));
        assert!(composer_flip(false, 10.0, 150.0, false, false));
    }

    #[test]
    fn caret_blink_phase() {
        // Solid through the first half-period (typing burst never blinks).
        assert!(caret_visible(0));
        assert!(caret_visible(CARET_BLINK_MS - 1));
        // Off for the second half-period, back on for the third.
        assert!(!caret_visible(CARET_BLINK_MS));
        assert!(!caret_visible(2 * CARET_BLINK_MS - 1));
        assert!(caret_visible(2 * CARET_BLINK_MS));
    }

    #[test]
    fn auto_grow_math() {
        // The expanded textarea clamps to 54–240px, with a 40px actions row
        // and 2px border.
        assert_eq!(COMPOSER_MIN_HEIGHT, 96.0);
        assert_eq!(COMPOSER_MAX_HEIGHT, 282.0);
        // One line sits at the floor, making the new-chat composer 96px tall.
        assert_eq!(
            composer_total_height(input_content_height(1)),
            COMPOSER_MIN_HEIGHT
        );
        // Growth is linear once the textarea box exceeds its 54px floor.
        let h4 = composer_total_height(input_content_height(4));
        assert_eq!(
            h4,
            4.0 * INPUT_LINE_HEIGHT + TEXTAREA_PAD_V + ACTIONS_ROW_HEIGHT + PILL_BORDER_V
        );
        // Caps at a 260px textarea box (komet max-h-[260px] / the JS clamp).
        assert_eq!(
            composer_total_height(input_content_height(100)),
            COMPOSER_MAX_HEIGHT
        );
        // Zero lines still measures one.
        assert_eq!(input_content_height(0), INPUT_LINE_HEIGHT);
    }

    #[test]
    fn input_wheel_scroll_uses_gpui_direction_and_clamps() {
        // Positive wheel delta moves toward the start; negative moves down.
        assert_eq!(input_scroll_offset(40.0, 20.0, 200.0, 100.0), 20.0);
        assert_eq!(input_scroll_offset(40.0, -30.0, 200.0, 100.0), 70.0);
        // Neither edge can be overscrolled.
        assert_eq!(input_scroll_offset(10.0, 50.0, 200.0, 100.0), 0.0);
        assert_eq!(input_scroll_offset(90.0, -50.0, 200.0, 100.0), 100.0);
        // Short content has no internal scroll range.
        assert_eq!(input_scroll_offset(20.0, -50.0, 80.0, 100.0), 0.0);
    }

    #[test]
    fn input_scroll_reveals_only_when_caret_leaves_viewport() {
        // A visible caret preserves the user's viewport.
        assert_eq!(
            input_scroll_offset_for_cursor(40.0, 60.0, 20.0, 300.0, 100.0),
            40.0
        );
        // Moving above or below reveals the row with the smallest adjustment.
        assert_eq!(
            input_scroll_offset_for_cursor(80.0, 30.0, 20.0, 300.0, 100.0),
            30.0
        );
        assert_eq!(
            input_scroll_offset_for_cursor(20.0, 130.0, 20.0, 300.0, 100.0),
            50.0
        );
        // Revealing the final row clamps exactly to the content end.
        assert_eq!(
            input_scroll_offset_for_cursor(0.0, 290.0, 20.0, 300.0, 100.0),
            200.0
        );
    }

    #[test]
    fn input_drag_autoscroll_is_edge_proportional_and_capped() {
        let top = 100.0;
        let bottom = 300.0;
        let line = INPUT_LINE_HEIGHT;
        assert_eq!(input_drag_scroll_delta(200.0, top, bottom, line), 0.0);
        assert_eq!(input_drag_scroll_delta(90.0, top, bottom, line), -2.0);
        assert_eq!(input_drag_scroll_delta(315.0, top, bottom, line), 3.0);
        assert_eq!(input_drag_scroll_delta(-100.0, top, bottom, line), -line);
        assert_eq!(input_drag_scroll_delta(500.0, top, bottom, line), line);
    }

    /// One frame short of the full morph timeline (never rounds up to done).
    const ALMOST: f32 = 179.0;

    #[test]
    fn flip_morph_starts_once_per_committed_flip() {
        // No committed flip → no morph.
        assert_eq!(flip_morph_step(None, false, 49.0, 0.0, false, false), None);
        // A committed flip starts one, from the last rendered height…
        let m = flip_morph_step(None, true, 49.0, 100.0, false, false).unwrap();
        assert_eq!(m.from, 49.0);
        assert_eq!(m.start_ms, 100.0);
        // …and same-mode renders keep it UNCHANGED (no restart at the
        // boundary, whatever the heights are doing).
        assert_eq!(
            flip_morph_step(Some(m), false, 80.0, 150.0, false, false),
            Some(m)
        );
        // A finished morph clears on the next same-mode render.
        assert_eq!(
            flip_morph_step(Some(m), false, 124.0, 100.0 + ALMOST, false, false),
            Some(m)
        );
        assert_eq!(
            flip_morph_step(Some(m), false, 124.0, 300.0, false, false),
            None
        );
    }

    #[test]
    fn flip_morph_height_ramps_monotonically_to_target() {
        let m = FlipMorph {
            from: 49.0,
            start_ms: 0.0,
        };
        // Starts exactly at the committed height…
        let mut prev = m.height(124.0, 0.0);
        assert_eq!(prev, 49.0);
        // …ramps without ever moving backwards…
        for step in 1..=18 {
            let h = m.height(124.0, step as f32 * 10.0);
            assert!(h >= prev, "height regressed at {step}: {h} < {prev}");
            prev = h;
        }
        // …and lands exactly on the target when done (and stays there).
        assert_eq!(m.height(124.0, 180.0), 124.0);
        assert!(m.done(180.0));
        assert_eq!(m.height(124.0, 500.0), 124.0);
        // Collapse runs the same ramp downward.
        assert!(m.height(124.0, 90.0) > 49.0);
        let down = FlipMorph {
            from: 124.0,
            start_ms: 0.0,
        };
        assert!(down.height(49.0, 90.0) < 124.0);
        assert!(down.height(49.0, 90.0) > 49.0);
    }

    #[test]
    fn flip_morph_reverse_hands_off_from_current_height() {
        let m = FlipMorph {
            from: 49.0,
            start_ms: 0.0,
        };
        let mid = m.height(124.0, 90.0);
        assert!(mid > 49.0 && mid < 124.0);
        // A reverse flip mid-flight commits a new morph FROM the animated
        // height — continuous at the handoff, no pop to an endpoint.
        let rev = flip_morph_step(Some(m), true, mid, 90.0, false, false).unwrap();
        assert_eq!(rev.from, mid);
        assert_eq!(rev.height(49.0, 90.0), mid);
    }

    #[test]
    fn flip_morph_snaps_for_reduced_motion_and_first_paint() {
        // Reduced motion never creates a morph (the flip just snaps)…
        assert_eq!(flip_morph_step(None, true, 49.0, 0.0, true, false), None);
        // …and neither does a flip before anything was ever rendered.
        assert_eq!(flip_morph_step(None, true, 0.0, 0.0, false, false), None);
    }

    #[test]
    fn route_change_never_arms_the_morph() {
        // A flip committed inside the route-snap window must NOT animate —
        // switching sessions (chat↔chat or chat↔new-session) snaps the
        // composer straight to the target mode, like the header (round 6).
        assert_eq!(flip_morph_step(None, true, 49.0, 0.0, false, true), None);
        // The route change also kills anything already in flight…
        let m = FlipMorph {
            from: 49.0,
            start_ms: 0.0,
        };
        assert_eq!(
            flip_morph_step(Some(m), false, 80.0, 50.0, false, true),
            None
        );
        assert_eq!(
            flip_morph_step(Some(m), true, 80.0, 50.0, false, true),
            None
        );
        // …while outside the window the same flip animates as usual.
        let armed = flip_morph_step(None, true, 49.0, 300.0, false, false).unwrap();
        assert_eq!(armed.from, 49.0);
    }

    #[test]
    fn morph_anchoring_holds_controls_and_glides_text() {
        // Steady state (progress 1): no offsets, everything at rest.
        assert_eq!(morph_cluster_dy(1.0), 0.0);
        assert_eq!(morph_text_pad(1.0), 11.0);
        assert_eq!(collapse_text_glide(124.0, 1.0), 0.0);
        // At the commit instant the pieces start from the OLD mode's resting
        // geometry: text pad at the compact 9px inset, cluster displaced by
        // exactly the 2.5px centering delta.
        assert_eq!(morph_text_pad(0.0), 9.0);
        assert_eq!(morph_cluster_dy(0.0), CLUSTER_Y_DELTA);
        // Collapse glide: starts where the expanded text sat (17px below the
        // committed pill top → `from − 53` above the compact resting spot)…
        assert_eq!(collapse_text_glide(124.0, 0.0), 71.0);
        // …decays monotonically to zero…
        let mut prev = collapse_text_glide(124.0, 0.0);
        for step in 1..=10 {
            let g = collapse_text_glide(124.0, step as f32 / 10.0);
            assert!(g <= prev, "glide regressed at {step}");
            prev = g;
        }
        // …and can't go negative on shallow mid-flight reversals.
        assert_eq!(collapse_text_glide(50.0, 0.0), 0.0);
    }

    #[test]
    fn cluster_inset_glides_between_the_source_endpoints() {
        // The morph starts from the OLD mode's resting inset (no sideways
        // step at the commit) and eases to the committed mode's…
        assert_eq!(morph_cluster_inset(true, 0.0), 8.0); // expand: from compact pr-2
        assert_eq!(morph_cluster_inset(true, 1.0), 12.0); // …to expanded px-3
        assert_eq!(morph_cluster_inset(false, 0.0), 12.0); // collapse: from px-3
        assert_eq!(morph_cluster_inset(false, 1.0), 8.0); // …to pr-2
        // …monotonically, bounded by the 4px source delta.
        let mut prev = morph_cluster_inset(true, 0.0);
        for step in 1..=10 {
            let v = morph_cluster_inset(true, step as f32 / 10.0);
            assert!(v >= prev && v <= 8.0 + CLUSTER_X_DELTA);
            prev = v;
        }
        // Internal spacing is SHARED between modes (one cluster in the
        // source) — only this wrapper inset may differ across the flip.
    }

    #[test]
    fn flip_morph_tracks_live_target_and_drives_fade() {
        let m = FlipMorph {
            from: 49.0,
            start_ms: 0.0,
        };
        // Auto-grow can move the target mid-morph: evaluation tracks the
        // live value instead of finishing on a stale height.
        assert!(m.height(159.0, 90.0) > m.height(124.0, 90.0));
        // The eased progress is the actions-row fade: 0 at commit, 1 at rest.
        assert_eq!(m.progress(0.0), 0.0);
        assert_eq!(m.progress(180.0), 1.0);
        let mid = m.progress(90.0);
        assert!(mid > 0.0 && mid < 1.0);
    }

    #[test]
    fn send_button_morph() {
        // Not live → always Send regardless of text or steer capability
        assert_eq!(send_button_mode(false, false, false), SendButtonMode::Send);
        assert_eq!(send_button_mode(false, false, true), SendButtonMode::Send);
        assert_eq!(send_button_mode(false, true, false), SendButtonMode::Send);
        assert_eq!(send_button_mode(false, true, true), SendButtonMode::Send);
        // Live + steerable + text → Steer
        assert_eq!(send_button_mode(true, true, true), SendButtonMode::Steer);
        // Live + NOT steerable + text → Queue (local prompt queue)
        assert_eq!(send_button_mode(true, true, false), SendButtonMode::Queue);
        // Live + no text → Stop (regardless of steer capability)
        assert_eq!(send_button_mode(true, false, true), SendButtonMode::Stop);
        assert_eq!(send_button_mode(true, false, false), SendButtonMode::Stop);
    }

    #[test]
    fn wizard_single_select_auto_advances_and_completes() {
        let mut w = Wizard::new(
            "req".into(),
            vec![
                question("q1", &["a", "b"], false),
                question("q2", &["x"], false),
            ],
        );
        assert_eq!(w.counter(), "1/2");
        assert_eq!(w.select(1), WizardStep::AutoAdvance);
        assert!(w.is_picked(1));
        assert_eq!(w.advance(), WizardStep::Stay);
        assert_eq!(w.counter(), "2/2");
        assert_eq!(w.select(0), WizardStep::AutoAdvance);
        let WizardStep::Done(answers) = w.advance() else {
            panic!("expected Done")
        };
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].labels, vec!["b"]);
        assert_eq!(answers[1].labels, vec!["x"]);
    }

    #[test]
    fn wizard_multi_select_toggles_and_stays() {
        let mut w = Wizard::new("req".into(), vec![question("q", &["a", "b", "c"], true)]);
        assert_eq!(w.select(0), WizardStep::Stay);
        assert_eq!(w.select(2), WizardStep::Stay);
        assert!(w.is_picked(0) && w.is_picked(2));
        // Toggle off.
        assert_eq!(w.select(0), WizardStep::Stay);
        assert!(!w.is_picked(0));
        let WizardStep::Done(answers) = w.advance() else {
            panic!()
        };
        assert_eq!(answers[0].labels, vec!["c"]);
    }

    #[test]
    fn wizard_number_keys_and_bounds() {
        let mut w = Wizard::new("req".into(), vec![question("q", &["a", "b"], false)]);
        assert_eq!(w.press_number(9), WizardStep::Stay, "out of range ignored");
        assert_eq!(w.press_number(0), WizardStep::Stay);
        assert_eq!(w.press_number(2), WizardStep::AutoAdvance);
        assert!(w.is_picked(1));
        assert_eq!(w.select(5), WizardStep::Stay, "bad option ix ignored");
    }

    #[test]
    fn wizard_typed_answer_overrides_and_back_pages() {
        let mut w = Wizard::new(
            "req".into(),
            vec![
                question("q1", &["a"], false),
                question("q2", &["x", "y"], false),
            ],
        );
        w.select(0);
        w.advance();
        assert_eq!(w.page, 1);
        assert!(w.back());
        assert_eq!(w.page, 0);
        assert!(!w.back(), "already at first page");
        w.advance();
        w.set_typed("  custom answer  ".into());
        let WizardStep::Done(answers) = w.advance() else {
            panic!()
        };
        assert_eq!(answers[0].labels, vec!["a"]);
        assert_eq!(
            answers[1].labels,
            vec!["custom answer"],
            "typed overrides picked, trimmed"
        );
    }

    #[test]
    fn approval_timeout_shows_a_countdown_then_auto_denied() {
        // The watchdog label: minutes:seconds, rounded up to the next second.
        assert_eq!(permission_countdown_label(0, None), None);
        assert_eq!(
            permission_countdown_label(0, Some(659_000)).map(String::from),
            Some("Auto-denies in 10:59".to_string())
        );
        assert_eq!(
            permission_countdown_label(0, Some(1)).map(String::from),
            Some("Auto-denies in 0:01".to_string())
        );
        assert_eq!(
            permission_countdown_label(0, Some(0)).map(String::from),
            Some("Auto-denying…".to_string())
        );
        assert_eq!(
            permission_countdown_label(1_000_000, Some(500_000)).map(String::from),
            Some("Auto-denying…".to_string())
        );

        // The deadline rides the doc part into the pending request — the card
        // shows it without knowing the engine's settings.
        use komet_doc::MessageStatus;
        let deadline = 1_700_000_600_000;
        let entry = |parts: Vec<MessagePart>| SessionMessageEntry {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "d".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        };
        let mut part = MessagePart::Permission {
            id: "perm-r1".into(),
            request_id: "r1".into(),
            permission_kind: komet_proto::PermissionKind::Command {
                cmdline: "rm -rf dist".into(),
            },
            summary: "Run `rm -rf dist`".into(),
            choices: vec![
                komet_proto::PermissionChoice::Allow,
                komet_proto::PermissionChoice::Deny,
            ],
            actions: vec![],
            resolved: false,
            decision: None,
            tool_call_id: None,
            decided_by: None,
            decided_at: None,
            expires_at: Some(deadline),
        };
        let t = vec![entry(vec![part.clone()])];
        let pending = pending_permission_request(&t).expect("pending permission");
        assert_eq!(pending.expires_at, Some(deadline));
        // Watchdog fires: the engine resolves with Deny; the part carries the
        // decision, the queue is empty and the label would say "Auto-denying…"
        // only while the frame is still open.
        if let MessagePart::Permission {
            resolved, decision, ..
        } = &mut part
        {
            *resolved = true;
            *decision = Some(komet_proto::PermissionChoice::Deny);
        }
        let t = vec![entry(vec![part])];
        assert!(pending_permission_request(&t).is_none());
        assert!(permission_request_resolved(&t, "r1"));
    }

    #[test]
    fn wizard_free_text_only_where_the_host_allows_it() {
        let mut no_free = question("q", &["a", "b"], false);
        no_free.allow_free_text = false;
        let mut w = Wizard::new("req".into(), vec![no_free]);
        assert!(
            !w.allows_free_text(),
            "no Other field for an options-only question"
        );
        w.set_typed("typed anyway".into());
        assert_eq!(w.select(1), WizardStep::AutoAdvance);
        let WizardStep::Done(answers) = w.advance() else {
            panic!("expected Done")
        };
        assert_eq!(
            answers[0].labels,
            vec!["b"],
            "a typed override is ignored where the host only takes its options"
        );
        assert_eq!(answers[0].free_text, None);
    }

    #[test]
    fn wizard_keeps_a_typed_answer_per_page() {
        let mut w = Wizard::new(
            "req".into(),
            vec![question("q1", &["a"], false), question("q2", &["x"], false)],
        );
        w.set_typed("first".into());
        assert_eq!(w.advance(), WizardStep::Stay);
        assert_eq!(w.typed(), "", "a fresh page starts empty");
        w.set_typed("second".into());
        assert!(w.back());
        assert_eq!(
            w.typed(),
            "first",
            "paging back restores that page's own answer"
        );
        assert_eq!(w.advance(), WizardStep::Stay);
        assert_eq!(w.typed(), "second");
        let WizardStep::Done(answers) = w.advance() else {
            panic!("expected Done")
        };
        assert_eq!(answers[0].labels, vec!["first"]);
        assert_eq!(answers[0].free_text.as_deref(), Some("first"));
        assert_eq!(answers[1].labels, vec!["second"]);
    }

    #[test]
    fn two_pending_requests_are_ordered_and_keyboard_navigable() {
        use komet_doc::MessageStatus;
        let input = |rid: &str| MessagePart::Input {
            id: format!("in-{rid}"),
            request_id: rid.into(),
            questions: vec![question("q", &["a", "b"], false)],
            resolved: false,
            responses: vec![],
            source: komet_proto::QuestionSource::Native,
        };
        let entry = |id: &str, parts: Vec<MessagePart>| SessionMessageEntry {
            id: id.into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "d".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        };
        let t = vec![
            entry("m1", vec![input("r1")]),
            entry("m2", vec![input("r2")]),
        ];
        // Two requests: doc order decides which is active and which queues.
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into())
        );
        let requests = pending_input_requests(&t);
        assert_eq!(requests.len(), 2);
        // Keyboard path on the active one: digits pick, a pick on a
        // single-select is an auto-advance hint, a dead key does not.
        let mut w = Wizard::new("r1".into(), requests[0].questions.clone());
        assert_eq!(w.press_number(1), WizardStep::AutoAdvance);
        assert_eq!(w.press_number(0), WizardStep::Stay, "0 is not an option");
        assert_eq!(w.press_number(9), WizardStep::Stay, "no such option");
        // The dock's auto-advance timer lands on the next page; with one
        // question the wizard is Done, which releases the queued r2.
        let WizardStep::Done(answers) = w.advance() else {
            panic!("expected Done")
        };
        assert_eq!(answers[0].labels, vec!["a"]);
        // The queued request answers the same way, typed or picked.
        let mut w2 = Wizard::new("r2".into(), requests[1].questions.clone());
        w2.set_typed("later".into());
        let WizardStep::Done(answers) = w2.advance() else {
            panic!("expected Done")
        };
        assert_eq!(answers[0].labels, vec!["later"]);
        assert_eq!(answers[0].free_text.as_deref(), Some("later"));
    }

    #[test]
    fn optimistic_answer_releases_the_queue_before_the_doc_frame() {
        use komet_doc::MessageStatus;
        let input = |rid: &str, resolved: bool| MessagePart::Input {
            id: format!("in-{rid}"),
            request_id: rid.into(),
            questions: vec![question("q", &["a"], false)],
            resolved,
            responses: vec![],
            source: komet_proto::QuestionSource::Native,
        };
        let entry = |id: &str, parts: Vec<MessagePart>| SessionMessageEntry {
            id: id.into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "d".into(),
            status: Some(MessageStatus::Streaming),
            continuation_of: None,
        };
        let t = vec![
            entry("m1", vec![input("r1", false)]),
            entry("m2", vec![input("r2", false)]),
        ];
        assert_eq!(
            pending_input_requests(&t)
                .iter()
                .map(|r| r.request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2"],
            "two pending questions display in doc order"
        );
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into())
        );
        // Answering r1 here hides it at once — and does not hold r2 behind it
        // while the doc frame catches up.
        let answered: HashSet<String> = ["r1".to_string()].into_iter().collect();
        assert_eq!(
            pending_input_request_excluding(&t, &answered).map(|(id, _)| id),
            Some("r2".into())
        );
        // The frame lands: r1 resolved, r2 still open. The optimistic set is
        // now redundant (and is pruned by the latch), the queue is unchanged.
        let t = vec![
            entry("m1", vec![input("r1", true)]),
            entry("m2", vec![input("r2", false)]),
        ];
        assert!(input_request_resolved(&t, "r1"));
        assert_eq!(
            pending_input_request_excluding(&t, &answered).map(|(id, _)| id),
            Some("r2".into())
        );
        // Both resolved → no dock.
        let t = vec![
            entry("m1", vec![input("r1", true)]),
            entry("m2", vec![input("r2", true)]),
        ];
        assert!(pending_input_request_excluding(&t, &answered).is_none());
    }

    #[test]
    fn pending_input_detection() {
        use komet_doc::MessageStatus;
        let input_part = MessagePart::Input {
            id: "in-r1".into(),
            request_id: "r1".into(),
            questions: vec![question("q", &["a"], false)],
            resolved: false,
            responses: vec![],
            source: komet_proto::QuestionSource::Native,
        };
        let entry = |status: Option<MessageStatus>, parts: Vec<MessagePart>| SessionMessageEntry {
            id: "m".into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "d".into(),
            status,
            continuation_of: None,
        };
        // Streaming entry with unresolved input → panel.
        let t = vec![entry(
            Some(MessageStatus::Streaming),
            vec![input_part.clone()],
        )];
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into())
        );
        // DEAD entry with an unresolved input STILL gets the panel: the
        // question stays answerable until answered (the engine delivers the
        // answer as a resumed turn), so a run reaped under its question —
        // engine restart — must not orphan it (user report).
        let t = vec![entry(
            Some(MessageStatus::Aborted),
            vec![input_part.clone()],
        )];
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into())
        );
        // A NEWER assistant entry supersedes an unanswered question.
        let t = vec![
            entry(Some(MessageStatus::Aborted), vec![input_part.clone()]),
            SessionMessageEntry {
                id: "m2".into(),
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    id: "t2".into(),
                    text: "moved on".into(),
                }],
                created_at: 2,
                device_id: "d".into(),
                status: Some(MessageStatus::Complete),
                continuation_of: None,
            },
        ];
        assert!(pending_input_request(&t).is_none());
        // Resolved part → no panel.
        let resolved = MessagePart::Input {
            id: "in-r1".into(),
            request_id: "r1".into(),
            questions: vec![],
            resolved: true,
            responses: vec![],
            source: komet_proto::QuestionSource::Native,
        };
        let t = vec![entry(
            Some(MessageStatus::Streaming),
            vec![resolved.clone()],
        )];
        assert!(pending_input_request(&t).is_none());
        assert!(pending_input_request(&[]).is_none());

        // Regression (user forensics): a steer prompt appends a USER entry
        // AFTER the streaming assistant entry — the question must still be
        // found (a last-entry-only read vanished the panel exactly when the
        // user typed, bricking the answer flow).
        let user_echo = SessionMessageEntry {
            id: "u2".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t".into(),
                text: "I answered".into(),
            }],
            created_at: 1,
            device_id: "d".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };
        let t = vec![
            entry(Some(MessageStatus::Streaming), vec![input_part.clone()]),
            user_echo,
        ];
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into()),
            "question survives entries appended behind the streaming entry"
        );

        // Latch release: only an explicitly resolved matching part releases.
        assert!(!input_request_resolved(&t, "r1"));
        let t = vec![entry(Some(MessageStatus::Streaming), vec![resolved])];
        assert!(input_request_resolved(&t, "r1"));
        assert!(!input_request_resolved(&t, "other"));
    }

    #[test]
    fn every_open_request_is_enumerated_in_doc_order() {
        use komet_doc::MessageStatus;
        let input = |rid: &str| MessagePart::Input {
            id: format!("in-{rid}"),
            request_id: rid.into(),
            questions: vec![question("q", &["a"], false)],
            resolved: false,
            responses: vec![],
            source: komet_proto::QuestionSource::Native,
        };
        let permission = |rid: &str| MessagePart::Permission {
            id: format!("perm-{rid}"),
            request_id: rid.into(),
            permission_kind: komet_proto::PermissionKind::Command {
                cmdline: "ls".into(),
            },
            summary: "Run `ls`".into(),
            choices: vec![
                komet_proto::PermissionChoice::Allow,
                komet_proto::PermissionChoice::Deny,
            ],
            actions: vec![],
            resolved: false,
            decision: None,
            tool_call_id: None,
            decided_by: None,
            decided_at: None,
            expires_at: None,
        };
        let entry = |id: &str, status: Option<MessageStatus>, parts: Vec<MessagePart>| {
            SessionMessageEntry {
                id: id.into(),
                role: MessageRole::Assistant,
                parts,
                created_at: 0,
                device_id: "d".into(),
                status,
                continuation_of: None,
            }
        };

        // Two questions and one approval, all open, on one streaming turn.
        let t = vec![entry(
            "m1",
            Some(MessageStatus::Streaming),
            vec![input("r1"), permission("p1"), input("r2")],
        )];
        let requests = pending_input_requests(&t);
        assert_eq!(
            requests
                .iter()
                .map(|r| (r.request_id.as_str(), r.entry_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("r1", "m1"), ("r2", "m1")],
            "the queue keeps every open question, in doc order"
        );
        assert!(requests.iter().all(|r| r.actionable));
        assert_eq!(
            requests.iter().map(|r| r.order).collect::<Vec<_>>(),
            vec![0, 2],
            "the order is the doc position, so a peer renders the same queue"
        );
        assert_eq!(
            pending_permission_requests(&t)
                .iter()
                .map(|r| r.request_id.clone())
                .collect::<Vec<_>>(),
            vec!["p1".to_string()]
        );
        // The wizard serves the oldest one; the rest stay queued behind it.
        assert_eq!(
            pending_input_request(&t).map(|(id, _)| id),
            Some("r1".into())
        );

        // A turn that finished with the question unanswered is history: it
        // stays in the transcript, it is never a live form.
        let t = vec![entry(
            "m1",
            Some(MessageStatus::Complete),
            vec![input("r1")],
        )];
        assert_eq!(pending_input_requests(&t).len(), 1);
        assert!(!pending_input_requests(&t)[0].actionable);
        assert!(pending_input_request(&t).is_none());

        // A run reaped under its question stays answerable — the engine
        // delivers the answer as a resumed turn — until a newer assistant
        // entry moves on.
        let t = vec![entry("m1", Some(MessageStatus::Aborted), vec![input("r1")])];
        assert!(pending_input_requests(&t)[0].actionable);
        let t = vec![
            entry("m1", Some(MessageStatus::Aborted), vec![input("r1")]),
            entry(
                "m2",
                Some(MessageStatus::Complete),
                vec![MessagePart::Text {
                    id: "t2".into(),
                    text: "moved on".into(),
                }],
            ),
        ];
        assert!(!pending_input_requests(&t)[0].actionable);
    }

    #[test]
    fn permission_detail_caps_multiline_commands() {
        let (lines, rest) = permission_detail_lines("one\n\n");
        assert_eq!(lines.len(), 1);
        assert_eq!(rest, 0);

        let body = (1..=20)
            .map(|n| format!("line-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (lines, rest) = permission_detail_lines(&body);
        assert_eq!(lines.len(), PERMISSION_DETAIL_MAX_LINES);
        assert_eq!(rest, 20 - PERMISSION_DETAIL_MAX_LINES);
        assert_eq!(lines[0].as_ref(), "line-1");
    }

    #[test]
    fn pending_permission_detection() {
        use komet_doc::MessageStatus;
        let perm_part = MessagePart::Permission {
            id: "perm-p1".into(),
            request_id: "p1".into(),
            permission_kind: komet_proto::PermissionKind::Command {
                cmdline: "rm -rf dist".into(),
            },
            summary: "Run `rm -rf dist`".into(),
            choices: vec![
                komet_proto::PermissionChoice::Allow,
                komet_proto::PermissionChoice::Deny,
            ],
            actions: vec![],
            resolved: false,
            decision: None,
            tool_call_id: None,
            decided_by: None,
            decided_at: None,
            expires_at: None,
        };
        let entry = |status: Option<MessageStatus>, parts: Vec<MessagePart>| SessionMessageEntry {
            id: "m1".into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "d".into(),
            status,
            continuation_of: None,
        };

        // 1. Streaming entry with unresolved permission -> panel.
        let t = vec![entry(
            Some(MessageStatus::Streaming),
            vec![perm_part.clone()],
        )];
        assert_eq!(
            pending_permission_request(&t).map(|request| request.request_id),
            Some("p1".into())
        );

        // 2. Dead/Aborted entry with unresolved permission keeps panel.
        let t = vec![entry(Some(MessageStatus::Aborted), vec![perm_part.clone()])];
        assert_eq!(
            pending_permission_request(&t).map(|request| request.request_id),
            Some("p1".into())
        );

        // 3. Newer assistant entry supersedes unresolved permission.
        let t = vec![
            entry(Some(MessageStatus::Aborted), vec![perm_part.clone()]),
            SessionMessageEntry {
                id: "m2".into(),
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    id: "t2".into(),
                    text: "moved on".into(),
                }],
                created_at: 2,
                device_id: "d".into(),
                status: Some(MessageStatus::Complete),
                continuation_of: None,
            },
        ];
        assert!(pending_permission_request(&t).is_none());

        // 4. Steer user echo appended after streaming entry doesn't clear panel.
        let user_echo = SessionMessageEntry {
            id: "u2".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t".into(),
                text: "steer msg".into(),
            }],
            created_at: 1,
            device_id: "d".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };
        let t = vec![
            entry(Some(MessageStatus::Streaming), vec![perm_part.clone()]),
            user_echo,
        ];
        assert_eq!(
            pending_permission_request(&t).map(|request| request.request_id),
            Some("p1".into())
        );

        // 5. Explicit resolution releases.
        let resolved = MessagePart::Permission {
            id: "perm-p1".into(),
            request_id: "p1".into(),
            permission_kind: komet_proto::PermissionKind::Command {
                cmdline: "rm -rf dist".into(),
            },
            summary: "Run `rm -rf dist`".into(),
            choices: vec![],
            actions: vec![],
            resolved: true,
            decision: Some(komet_proto::PermissionChoice::Allow),
            tool_call_id: None,
            decided_by: None,
            decided_at: None,
            expires_at: None,
        };
        assert!(!permission_request_resolved(&t, "p1"));
        let t = vec![entry(Some(MessageStatus::Streaming), vec![resolved])];
        assert!(permission_request_resolved(&t, "p1"));
        assert!(!permission_request_resolved(&t, "other"));
    }

    /// The composer's offline contract (transparency plan Task 10): a send that
    /// cannot leave during a link drop is parked with a named reason, and the
    /// outbox hands its texts over exactly once, so the return of the link can
    /// neither lose a paragraph nor replay one.
    #[test]
    fn queued_send_survives_and_drains_once() {
        use komet_proto::view::ConnectionStatus;

        let mut state = AppState::new();
        state.connection = ConnectionStatus::Reconnecting {
            attempt: 2,
            retry_in_ms: 2500,
            reason: "engine connection lost".into(),
        };

        let reason = state
            .send_block_reason()
            .expect("a reconnecting link blocks a send");
        assert!(
            reason.contains("reconnecting"),
            "the reason must name the link state: {reason}"
        );

        let shown = state.queue_send("chat-a".into(), "fix the test".into(), true);
        assert_eq!(shown, reason, "the row shows the reason it stored");
        state.queue_send("chat-a".into(), "fix the test".into(), true);
        assert_eq!(
            state.queued_sends().len(),
            1,
            "mashing Return must not park the same paragraph twice"
        );

        assert_eq!(
            queued_sends_notice(state.queued_sends()),
            Some(SharedString::from("Queued 1 — reconnecting (2, 2.5s)"))
        );

        // Another chat's text is not this chat's to send.
        state.queue_send("chat-b".into(), "elsewhere".into(), false);
        assert_eq!(
            state.take_queued_sends_for("chat-a"),
            vec![QueuedSend {
                chat_key: "chat-a".into(),
                text: "fix the test".into(),
                reason: reason.clone(),
                use_mcp: true,
            }]
        );
        assert_eq!(
            state.queued_sends().len(),
            1,
            "draining one chat leaves the other chat's entry parked"
        );
        assert!(
            state.take_queued_sends_for("chat-a").is_empty(),
            "a second drain cannot replay the text"
        );
        assert_eq!(
            state.take_queued_sends_for("chat-b"),
            vec![QueuedSend {
                chat_key: "chat-b".into(),
                text: "elsewhere".into(),
                reason,
                use_mcp: false,
            }]
        );
        assert!(
            state.queued_sends().is_empty(),
            "taking empties the outbox — the only way out"
        );
        assert_eq!(queued_sends_notice(state.queued_sends()), None);
    }
}
