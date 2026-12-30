//! The conversation view: virtualized transcript with block-granularity rows,
//! stick-to-bottom, tool-group folding, and streaming markdown.
//!
//! Row model (docs/research/mugen-pretext.md §3):
//! - one row per BLOCK: user message = one bubble row; assistant messages split
//!   into one row per markdown top-level block, plus consecutive-tool groups and
//!   input/error chips;
//! - stable row ids `{msgId}#{partId}.{blockIx}` / `{msgId}#g{groupIx}` — LIVE
//!   (streaming) entries split per block exactly like completed ones (the list
//!   virtualizes them, so a fading live reply re-renders only its visible tail
//!   each frame — flat cost in the reply length); on completion each block row
//!   keeps its id, so row identity is continuous and nothing flickers;
//! - rows are cached per entry keyed by a content fingerprint — only changed
//!   messages rebuild (the anti-"streaming stutter" trick);
//! - row-set changes diff by (id, version) into one minimal `splice`.
//!
//! Stick-to-bottom is a velocity spring (mugen §1e, the same shape as
//! stackblitz's use-stick-to-bottom): while pinned, a per-frame stepper glides
//! the viewport toward the list end with a feed-forward term tracking the
//! smoothed target growth, so 120ms doc commits read as a continuous glide
//! instead of per-commit snaps. The pin breaks only on user input (the list's
//! scroll handler fires exclusively from its wheel/touch path) and re-engages
//! inside the 70px band; the first send in an empty chat anchors the prompt at
//! the viewport top and hands off to the same glide when the reply overflows.
//! While that anchor holds, wheel/touch is clamped rather than obeyed — the
//! whole turn is already visible, so there is nothing to scroll to.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, BorderStyle, ClipboardItem, Context, Entity, EventEmitter, Focusable as _,
    ListAlignment, ListOffset, ListScrollEvent, ListState, MouseButton, ObjectFit, SharedString,
    StyleRefinement, StyledImage as _, StyledText, Subscription, Task, TextRun, WeakEntity, Window,
    actions, canvas, div, img, list, prelude::*, px, quad,
};

use komet_doc::{MessagePart, MessageRole, MessageStatus, SessionMessageEntry, TranscriptFrame};
use komet_proto::TodoItem;
use komet_proto::ToolCall;
use komet_rpc::methods;

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::markdown::parser::{Block, BlockTree, IncrementalParser, parse_full};
use crate::markdown::render::{self, RenderCache, RenderOptions};
use crate::markdown::veil::RowVeil;
use crate::motion::{self, AnimationExt as _, RESIZE};
use crate::state::AppState;
use crate::subagent::{self, SubagentLive, subagent_badge};
use crate::syntax_cache::{DocumentHighlightKey, SyntaxHighlightCache};
use crate::theme::Theme;
use komet_syntax::LanguageId as Lang;

// ---------------------------------------------------------------------------
// Constants (mugen ports)
// ---------------------------------------------------------------------------

/// Re-engage the bottom pin when the user returns within this many px of the end.
pub const STICK_THRESHOLD_PX: f32 = 70.0;
/// List overdraw beyond the viewport.
pub const OVERDRAW_PX: f32 = 320.0;
/// Show the scroll-to-bottom button beyond this distance from the end.
pub const SCROLL_BUTTON_THRESHOLD_PX: f32 = 320.0;
/// Vertical gap opening a new turn (new message entry).
pub const GAP_TURN: f32 = 14.0;
/// Vertical gap between blocks within a turn.
pub const GAP_BLOCK: f32 = 8.0;
/// Transcript column max width (komet 46rem).
pub const MAX_CONTENT_WIDTH: f32 = 736.0;
/// Tool action row height / gap — analytic, so fold heights need no measurement.
/// Rows stack without a gap so their connector rails read as one sequence.
pub const CHIP_HEIGHT: f32 = 38.0;
pub const CHIP_GAP: f32 = 0.0;
const CHIPS_TOP_PAD: f32 = 2.0;
const TOOL_ACTIVITY_HEADER_HEIGHT: f32 = 30.0;
const TOOL_ACTION_INDENT: f32 = 12.0;

fn is_workspace_relative_tool_path(path: &str) -> bool {
    !path.is_empty()
        && !Path::new(path).is_absolute()
        && !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|component| {
            !matches!(component, "." | "..") && !component.eq_ignore_ascii_case(".git")
        })
}
const TOOL_ACTION_BRANCH: f32 = 10.0;
const DETAIL_PANEL_GAP: f32 = 4.0;
/// How long a user fold toggle keeps its height tween armed: the RESIZE
/// spec's 200ms plus margin. Past this the fold renders statically — an armed
/// tween replays on remount, i.e. on every scroll-back-into-view.
const FOLD_TWEEN_WINDOW: std::time::Duration = std::time::Duration::from_millis(400);
/// User-bubble attachment thumbnails (user-attachments.tsx): 112×80 thumbs in
/// a FIXED-height strip (load-state flips never shift the virtualizer).
pub const ATT_THUMB_W: f32 = 112.0;
pub const ATT_THUMB_H: f32 = 80.0;
pub const ATT_STRIP_H: f32 = ATT_THUMB_H + 10.0;
/// Working-trailer orb size. Cached views are laid out from their style, not
/// measured, so this must also be passed to `.cached(..)`.
const WORKING_ORB_PX: f32 = 20.0;

// ---------------------------------------------------------------------------
// Stick-to-bottom spring (mugen §1e — same constants as its DEFAULT_SPRING,
// which follows the shape of stackblitz/use-stick-to-bottom)
// ---------------------------------------------------------------------------

/// Retains velocity frame-to-frame (higher = more glide).
pub const SPRING_DAMPING: f32 = 0.7;
/// Pull toward the target (higher = snappier).
pub const SPRING_STIFFNESS: f32 = 0.05;
/// Inertia (higher = slower to start/stop).
pub const SPRING_MASS: f32 = 1.25;
/// Reference frame for the fixed-timestep integration (60fps).
pub const SPRING_FRAME_MS: f32 = 1000.0 / 60.0;
/// Cap on simulated frames per tick — a hitch catches up instead of teleporting.
pub const SPRING_MAX_CATCHUP_FRAMES: f32 = 8.0;
/// EMA rate for the feed-forward target-growth estimate.
pub const SPRING_GROWTH_EMA: f32 = 0.12;
/// While streaming, chase up to this many px above the true bottom (keeps the
/// growing tail visible instead of hugging a moving edge).
pub const SPRING_CHASE_MAX_LEAD: f32 = 32.0;
/// Treat as exactly pinned within this distance of the bottom.
pub const AT_BOTTOM_PX: f32 = 2.0;
/// Keep the spring loop warm this long after landing, so a streaming pause
/// resumes at cruise instead of re-accelerating from zero.
pub const SPRING_SETTLE_GRACE_MS: u64 = 500;
/// Teleport when farther than this many viewports from the end; glide the rest.
pub const GLIDE_MAX_VIEWPORTS: f32 = 2.5;
/// A freshly-sent prompt rests this far below the transcript viewport's top.
/// The titlebar overlays the full-height list, so its height is part of the
/// inset; the extra 10px matches the first row's breathing room.
pub(crate) const OWN_SEND_TOP_INSET_PX: f32 = Theme::TITLEBAR_HEIGHT + 10.0;
/// Epsilon of extra height under the reservation. The runway ends AT the
/// app's bottom — this is not scroll room (24px of it read as a janky
/// overshoot-and-fight zone, user report) — it exists only to keep the held
/// layout out of gpui's shorter-than-viewport regime, where a bottom-aligned
/// list reports no item bounds (sizing goes blind) and position becomes a
/// function of content height instead of the hold. Two pixels of travel is
/// below perception.
const OWN_SEND_SCROLL_SLACK_PX: f32 = 2.0;
/// Per-60fps-frame fraction of the remaining entry glide retained (~90%
/// covered in ~230ms, ease-out).
const OWN_SEND_GLIDE_RETAIN: f32 = 0.85;
/// The entry glide snaps to the absolute hold within this error.
const OWN_SEND_GLIDE_SNAP_PX: f32 = 1.0;

/// The reservation a held turn still needs: the room under the prompt's
/// top-inset position (`usable` = viewport minus inset and bottom chrome)
/// not yet consumed by the turn's own content. Zero once the reply has
/// filled the reserved space — the notes-app `minHeight` analogue.
fn own_turn_reservation(usable: f32, turn_height: f32) -> f32 {
    (usable - turn_height).max(0.0)
}

/// Pure stick-to-bottom spring stepper — the mugen `tick()` integration:
/// velocity relaxes toward `(damping·v + stiffness·diff)/mass` per 60fps
/// sub-frame, position advances by `v + target_vel` where `target_vel` is a
/// feed-forward EMA of target growth px/frame, and the chase point sits up to
/// [`SPRING_CHASE_MAX_LEAD`] px above the true bottom proportional to growth.
#[derive(Debug, Clone, Copy)]
pub struct StickSpring {
    /// Spring velocity, px per 60fps frame.
    velocity: f32,
    /// Feed-forward: smoothed target growth, px per 60fps frame.
    target_vel: f32,
    /// Target observed at the previous tick (`None` = fresh/parked).
    last_target: Option<f32>,
}

impl Default for StickSpring {
    fn default() -> Self {
        Self::new()
    }
}

impl StickSpring {
    pub fn new() -> Self {
        Self {
            velocity: 0.0,
            target_vel: 0.0,
            last_target: None,
        }
    }

    /// Park the spring (drops all state; the next tick starts cold).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Residual motion below mugen's settle thresholds (`v < .05 && targetVel
    /// < .05`)?
    pub fn is_idle(&self) -> bool {
        self.velocity < 0.05 && self.target_vel < 0.05
    }

    #[cfg(test)]
    pub(crate) fn target_vel(&self) -> f32 {
        self.target_vel
    }

    /// Advance one tick. `pos`/`target` are scroll offsets in px (larger =
    /// closer to the bottom); `frames` is elapsed time in 60fps frames
    /// (clamped by the caller to [`SPRING_MAX_CATCHUP_FRAMES`]). Returns the
    /// new position: never overshoots `target`, monotone while approaching,
    /// and snaps exactly once within 0.5px.
    pub fn step(&mut self, mut pos: f32, target: f32, mut frames: f32) -> f32 {
        let grew = self.last_target.map_or(0.0, |last| target - last);
        self.last_target = Some(target);
        if grew < -1.0 {
            // Target shrank (row collapse/removal) — growth estimate is stale.
            self.target_vel = 0.0;
        } else {
            let observed = grew.max(0.0) / frames.max(0.25);
            self.target_vel += SPRING_GROWTH_EMA * (observed - self.target_vel);
        }
        let chase = target - (self.target_vel * 9.0).min(SPRING_CHASE_MAX_LEAD);
        let mut v = self.velocity;
        while frames > 0.0 {
            let h = frames.min(1.0);
            frames -= h;
            let diff = (chase - pos).max(0.0);
            v += h * ((SPRING_DAMPING * v + SPRING_STIFFNESS * diff) / SPRING_MASS - v);
            pos = (pos + (v + self.target_vel) * h).min(target);
        }
        self.velocity = v;
        if target - pos <= 0.5 { target } else { pos }
    }
}

// ---------------------------------------------------------------------------
// Row model (pure)
// ---------------------------------------------------------------------------

/// One tool invocation inside an activity row.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolItem {
    pub call: ToolCall,
    pub is_error: bool,
    pub resolved: bool,
    /// Lifecycle of a spawned subagent, carried by the doc's spawn chip. The
    /// spawn tool call itself resolves early; this is what keeps the chip
    /// honest while the child keeps working.
    pub subagent_status: Option<komet_doc::SubagentStatus>,
    /// The child's cycle length, from the chip's single terminal write. `None`
    /// is "not measured on the host" (still running, or its run died before
    /// settling) — the chip shows no duration rather than a zero.
    pub subagent_duration_ms: Option<u64>,
    /// Tools the child ran, from the same terminal write. The live count rides
    /// `WatchActivity`, not the doc, so this arrives once — at the end.
    pub subagent_tool_count: Option<u64>,
    /// Journal part id (`MessagePart::Tool.id`, the tool call id): key for
    /// the on-demand `GetToolDetail` fetch (issue #10). Additive — existing
    /// rendering paths ignore it.
    pub part_id: SharedString,
    pub chip_label: &'static str,
    pub chip_detail: SharedString,
    /// Expandable detail: a code-block of output lines, or a real diff
    /// section rendered by the changes pane's component (ACP harnesses).
    /// Precomputed here because rows are cached by fingerprint — diffing and
    /// tokenizing per paint would run on every scroll frame.
    pub detail: Option<Arc<ToolDetail>>,
    /// Expandable full-invocation block: the complete tool call (whole
    /// command / pattern / URL / input JSON) that the chip header collapses
    /// to one truncated line. Rendered above `detail` in the open card.
    /// Precomputed for the same reason as `detail`.
    pub invocation: Option<Arc<ToolDetail>>,
    /// Sidecar key of the full output (chat2-sync A3) — the doc carries only
    /// a one-line summary; expanding offers a lazy "Show full output" fetch.
    pub output_ref: Option<SharedString>,
    /// Full-output size, for the affordance label ("Show full output (12 KB)").
    pub output_bytes: Option<u64>,
    /// Sidecar key of the full diff (doc carries only per-file stats).
    pub diff_ref: Option<SharedString>,
}

/// A chip's expandable detail payload.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolDetail {
    /// Command/tool output as a code block: verbatim lines (indentation
    /// intact), capped at [`OUTPUT_DETAIL_MAX_LINES`] with a counted tail.
    Output {
        lines: Vec<SharedString>,
        truncated_by: usize,
    },
    /// A file diff, in the changes pane's model: hunks with 3 lines of
    /// context, dual line numbers, and (for recognized languages) syntax
    /// tokens — rendered by `changes::render_file_body`.
    Diff {
        file: Arc<crate::changes::FileDiff>,
        old_text: Option<Arc<str>>,
        new_text: Option<Arc<str>>,
    },
    /// Per-file `+N −N` stat rows — what the thin doc keeps of an edit
    /// (chat2-sync A1). The full diff upgrades this to [`ToolDetail::Diff`]
    /// via the sidecar fetch.
    Stats {
        stats: Arc<Vec<komet_doc::ToolDiffStat>>,
    },
}

/// Max verbatim output lines per chip before the counted tail row.
pub const OUTPUT_DETAIL_MAX_LINES: usize = 24;

/// Max diff lines an inline tool-diff detail renders — the detail is one
/// stacked element inside its transcript row, so it must stay bounded
/// (~600 lines ≈ 12.6k px, several screens of context before the cut).
pub const DIFF_DETAIL_MAX_LINES: usize = 600;

/// Per-line height of an output detail block (diff blocks use the changes
/// pane's own [`crate::changes::DIFF_LINE_HEIGHT`]).
pub const OUTPUT_LINE_HEIGHT: f32 = 18.0;

/// Vertical padding of an output detail body (py(6) × 2).
const OUTPUT_BODY_PAD: f32 = 12.0;

/// The hairline between an expanded chip's header row and its detail body.
const DETAIL_SEPARATOR: f32 = 1.0;

/// Build a tool part's expandable detail. A diff wins over raw output (it is
/// the more structured record of the same action); post-strip docs carry diff
/// STATS instead of inline diff text, which win the same way.
pub fn tool_detail(
    output: Option<&str>,
    diff: Option<&komet_proto::ToolDiff>,
    diff_stats: Option<&[komet_doc::ToolDiffStat]>,
) -> Option<ToolDetail> {
    if let Some(diff) = diff {
        let mut file = diff_to_file(diff);
        if file.hunks.is_empty() {
            return None;
        }
        // A transcript diff renders as one stacked element inside its row —
        // cap it so a whole-file rewrite (or fetched full-diff blob) can't
        // build tens of thousands of elements per frame. The changes pane
        // has no such cap; it virtualizes per line.
        crate::changes::truncate_file_lines(&mut file, DIFF_DETAIL_MAX_LINES);
        return Some(ToolDetail::Diff {
            file: Arc::new(file),
            old_text: diff.old_text.as_deref().map(Arc::from),
            new_text: Some(Arc::from(diff.new_text.as_str())),
        });
    }
    if let Some(stats) = diff_stats.filter(|s| !s.is_empty()) {
        return Some(ToolDetail::Stats {
            stats: Arc::new(stats.to_vec()),
        });
    }
    let output = output?;
    let mut lines: Vec<SharedString> = output
        .lines()
        .map(|l| SharedString::from(l.to_owned()))
        .collect();
    // Trim trailing blank output lines so the block hugs its content.
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    let truncated_by = lines.len().saturating_sub(OUTPUT_DETAIL_MAX_LINES);
    lines.truncate(OUTPUT_DETAIL_MAX_LINES);
    Some(ToolDetail::Output {
        lines,
        truncated_by,
    })
}

/// Columns at which an invocation line soft-wraps into continuation lines.
/// The wrap is char-counted, not measured — block heights must be analytic —
/// so the budget is sized to fit the narrowest useful transcript pane.
pub const CALL_WRAP_COLS: usize = 80;

/// Soft-wrap one raw line into [`CALL_WRAP_COLS`]-char chunks so a long
/// single-line command stays fully readable instead of ellipsizing.
fn wrap_cols(line: &str, cols: usize) -> Vec<SharedString> {
    if line.chars().count() <= cols {
        return vec![SharedString::from(line.to_owned())];
    }
    line.chars()
        .collect::<Vec<_>>()
        .chunks(cols)
        .map(|chunk| SharedString::from(chunk.iter().collect::<String>()))
        .collect()
}

/// Build a chip's full-invocation block — the complete tool call the header
/// truncates to one line: the whole command, pattern, or URL, todo items one
/// per line, MCP/unknown input as pretty-printed JSON. Reuses the output
/// code-block payload so rendering and height stay one implementation.
pub fn call_block(call: &ToolCall) -> Option<ToolDetail> {
    let text: String = match call {
        ToolCall::Exec { command } => command.clone(),
        ToolCall::ReadFile { path } => path.clone(),
        ToolCall::WriteFile { path, content } => match content {
            Some(content) => format!("{path}\n{content}"),
            None => path.clone(),
        },
        ToolCall::EditFile { path, .. } => path.clone(),
        ToolCall::ApplyPatch { path } => path.clone().unwrap_or_else(|| "workspace".into()),
        ToolCall::Search { pattern, path } => match path {
            Some(path) => format!("{pattern} in {path}"),
            None => pattern.clone(),
        },
        ToolCall::Glob { pattern } => pattern.clone(),
        ToolCall::WebFetch { url, prompt } => match prompt {
            Some(prompt) => format!("{url}\n{prompt}"),
            None => url.clone(),
        },
        ToolCall::WebSearch { query } => query.clone(),
        ToolCall::Todo { items } => items
            .iter()
            .map(|i| format!("{} {}", if i.done { "[x]" } else { "[ ]" }, i.text))
            .collect::<Vec<_>>()
            .join("\n"),
        ToolCall::Mcp {
            server,
            tool,
            input,
        } => match input {
            Some(input) => format!(
                "{server} · {tool}\n{}",
                serde_json::to_string_pretty(input).unwrap_or_default()
            ),
            None => format!("{server} · {tool}"),
        },
        ToolCall::Unknown { name, input } => match input {
            Some(input) => format!(
                "{name}\n{}",
                serde_json::to_string_pretty(input).unwrap_or_default()
            ),
            None => name.clone(),
        },
    };
    let mut lines: Vec<SharedString> = text
        .lines()
        .flat_map(|l| wrap_cols(l, CALL_WRAP_COLS))
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    let truncated_by = lines.len().saturating_sub(OUTPUT_DETAIL_MAX_LINES);
    lines.truncate(OUTPUT_DETAIL_MAX_LINES);
    Some(ToolDetail::Output {
        lines,
        truncated_by,
    })
}

/// Reduce an inline [`komet_proto::ToolDiff`] to the changes pane's
/// [`crate::changes::FileDiff`]: hunks grouped with 3 context lines, dual
/// 1-based line numbers, unified-diff hunk headers, and add/del counts.
pub fn diff_to_file(diff: &komet_proto::ToolDiff) -> crate::changes::FileDiff {
    use crate::changes::{DiffLine, FileDiff, FileStatus, Hunk, LineKind};
    let old = diff.old_text.as_deref().unwrap_or("");
    let text_diff = similar::TextDiff::from_lines(old, &diff.new_text);
    let mut hunks = Vec::new();
    let (mut additions, mut deletions) = (0u32, 0u32);
    let mut max_line = 0u32;
    for group in text_diff.grouped_ops(3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let old_range = first.old_range().start..last.old_range().end;
        let new_range = first.new_range().start..last.new_range().end;
        let header = format!(
            "@@ -{},{} +{},{} @@",
            old_range.start + 1,
            old_range.len(),
            new_range.start + 1,
            new_range.len(),
        );
        let mut lines = Vec::new();
        for op in &group {
            for change in text_diff.iter_changes(op) {
                let kind = match change.tag() {
                    similar::ChangeTag::Delete => {
                        deletions += 1;
                        LineKind::Del
                    }
                    similar::ChangeTag::Insert => {
                        additions += 1;
                        LineKind::Add
                    }
                    similar::ChangeTag::Equal => LineKind::Context,
                };
                let old_no = change.old_index().map(|n| n as u32 + 1);
                let new_no = change.new_index().map(|n| n as u32 + 1);
                max_line = max_line.max(old_no.unwrap_or(0)).max(new_no.unwrap_or(0));
                lines.push(DiffLine {
                    kind,
                    old_no,
                    new_no,
                    text: change.value().trim_end_matches('\n').to_owned(),
                });
            }
        }
        hunks.push(Hunk { header, lines });
    }
    FileDiff {
        path: diff.path.clone(),
        old_path: None,
        status: if diff.old_text.is_none() {
            FileStatus::Added
        } else {
            FileStatus::Modified
        },
        binary: false,
        notices: Vec::new(),
        hunks,
        additions,
        deletions,
        max_line,
    }
}

#[derive(Clone, Copy, Debug)]
pub enum QuestionStatus {
    /// Every answer the transcript carries, live or not.
    Answered,
    /// Unanswered, and the run that asked is over — history, not a form.
    RunEnded,
    /// Unanswered, and the run is still waiting on it.
    Awaiting,
}

/// The agent switch a user turn carried (`MessagePart::Switch`), rendered as
/// brand marks above the bubble (zcode's "agent → agent" line, icons only).
/// The labels are the fallback for markers written before harness slugs.
#[derive(Clone)]
pub struct SwitchTransition {
    pub from: Option<komet_proto::HarnessId>,
    pub to: Option<komet_proto::HarnessId>,
    pub from_label: SharedString,
    pub to_label: SharedString,
    /// Provenance/size record of what Komet sent to the receiving agent.
    pub context: Option<komet_proto::ContextHandoff>,
}

#[derive(Clone)]
pub enum RowKind {
    User {
        /// Visible prompt (attachment-ref trailer already stripped). When the
        /// prompt carries file mentions this is the *projected* display text —
        /// chip labels in place of the raw Markdown links.
        text: SharedString,
        /// Raw prompt (mentions still Markdown links, attachment trailer
        /// stripped). Edit loads this back into the composer; Copy uses the
        /// clipboard form from [`prompt_clipboard_text`].
        source: SharedString,
        /// File-mention chips over `text`, in display-byte terms. Computed
        /// once per entry change in [`rows_for_entry`] (rows are cached by
        /// fingerprint), never per frame. Empty for ordinary prompts.
        mentions: Arc<Vec<crate::composer::SentMentionSpan>>,
        /// Image refs parsed out of the message text (message-attachments.ts):
        /// thumbnails load from the owning device via ReadAttachmentChunk.
        attachments: Arc<Vec<crate::attachments::UserAttachment>>,
        /// Optimistic echo not yet confirmed by a doc frame.
        pending: bool,
        /// The agent switch this turn carried — brand marks above the bubble.
        switch: Option<SwitchTransition>,
    },
    /// One top-level markdown block of a completed message.
    Markdown {
        tree: Arc<BlockTree>,
        block_ix: usize,
    },
    /// One top-level block of a STREAMING message. Split per block like
    /// completed rows (only the tail blocks' versions change per commit, so
    /// the settled prefix is never respliced or re-rendered); rendered with
    /// the fade veil.
    LiveMarkdown {
        tree: Arc<BlockTree>,
        block_ix: usize,
    },
    ToolGroup {
        tools: Arc<Vec<ToolItem>>,
        summary: SharedString,
        /// Whether this activity group belongs to the currently streaming turn.
        auto_open: bool,
    },
    QuestionRow {
        header: SharedString,
        question: SharedString,
        source: komet_proto::QuestionSource,
        status: QuestionStatus,
        responses: Arc<Vec<komet_doc::InputResponse>>,
        secret_question_ids: Arc<Vec<String>>,
    },
    PermissionRow {
        summary: SharedString,
        resolved: bool,
        decision: Option<komet_proto::PermissionChoice>,
        decided_by: Option<String>,
        decided_at: Option<i64>,
        tool_call_id: Option<String>,
    },
    ErrorChip {
        message: SharedString,
        kind: komet_proto::ErrorKind,
        detail: Option<String>,
        retryable: bool,
        /// Structured terminal cause (RunOutcome); `None` on documentation
        /// written before the field, so old chips render unchanged.
        cause: Option<komet_proto::RunCause>,
        exit_code: Option<i32>,
    },
    /// A mid-chat model switch, recorded by the engine as a `System` entry
    /// the moment `setChatConfig` lands (zcode's permanent "Model switched
    /// A → B" divider — visible from the switch, not deferred to the next
    /// user message like agent switches). Model fields are catalog ids;
    /// labels resolve at render time, harness slugs pick the catalog.
    ModelSwitch {
        from_model: Option<String>,
        to_model: Option<String>,
        from_harness: Option<SharedString>,
        to_harness: Option<SharedString>,
    },
    /// An agent (harness) switch recorded as a `System` entry at config-write
    /// time — the same permanent divider the user-message marker renders
    /// (brand icons), but visible from the moment of the switch.
    AgentSwitch { switch: SwitchTransition },
    /// One context-compaction boundary. Its own row kind, outside the tool
    /// grouping, because it is a fact about the *history* rather than an
    /// action the agent took — and its recap is fetched per cycle, not per
    /// tool call.
    Compaction {
        /// The agent's identity for this cycle (`GetCompactionSummary` key).
        compaction_id: SharedString,
        status: komet_proto::CompactionStatus,
        trigger: Option<SharedString>,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        /// Why it failed — including the engine's verdict when the run died
        /// mid-compaction. Rendered, never swallowed.
        error: Option<SharedString>,
        /// Recap text already in the doc (`SummaryInDoc` policy). Otherwise
        /// the text lives in the host's run journal and is fetched on expand.
        summary: Option<SharedString>,
        summary_bytes: Option<u64>,
        summary_in_journal: bool,
        /// Epoch-ms of the entry, for the `14:32` in the line.
        created_at: i64,
        /// The cycle is in flight on the streaming turn (drives the pulse).
        live: bool,
    },
}

/// How far a command got, as the read-only agent-shell panel states it. Only
/// what the doc's chip already knows (`resolved` / `is_error`) — the panel
/// invents no lifecycle of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentShellStatus {
    Running,
    Done,
    Failed,
}

impl AgentShellStatus {
    pub fn label(self) -> &'static str {
        match self {
            AgentShellStatus::Running => "running",
            AgentShellStatus::Done => "done",
            AgentShellStatus::Failed => "failed",
        }
    }
}

/// One command the AGENT ran in its OWN shell, for the read-only "Shell agent"
/// panel. Claude Code and Codex execute outside any Komet PTY, so the human has
/// no window on that traffic otherwise; this row is Komet's view of it, built
/// from the harness's tool events and never from a terminal Komet controls.
/// There is deliberately no input affordance attached to this data.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentShellEntry {
    /// Doc part id (= the wire's tool call id): keys the ephemeral output tail.
    pub id: SharedString,
    pub command: SharedString,
    pub status: AgentShellStatus,
    /// What the command printed: the harness's streamed/settled output when it
    /// exposed one (whole tail of it, with [`Self::output_live`] telling the
    /// panel where it came from), else the doc's error summary, else nothing.
    pub output: Vec<SharedString>,
    pub truncated_by: usize,
    /// `true` when `output` is the `WatchActivity` tail (ephemeral, live while
    /// the command runs and — for harnesses that send a settled snapshot — the
    /// whole print once it ends). `false` when it is the durable chip detail.
    pub output_live: bool,
}

/// Lines kept per entry in the shell panel: a whole `cargo test` run is a few
/// hundred lines, and this view exists to be read, not folded to two.
const SHELL_ENTRY_MAX_LINES: usize = 240;

/// One spawn chip as the composer's subagents popup shows it: the tab it
/// opens, plus the host's live counters while the child runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRowData {
    pub spawn: subagent::SubagentSpawn,
    pub live: Option<SubagentLive>,
    /// The device whose journal backs the feed; `None` is this device.
    pub target_device_id: Option<SharedString>,
}

impl SubagentRowData {
    pub(crate) fn is_running(&self) -> bool {
        matches!(
            self.spawn
                .status
                .or(self.live.as_ref().map(|live| live.status)),
            Some(komet_doc::SubagentStatus::Running)
        )
    }
}

/// Spawn chips in doc order, deduped by part id (the last write wins).
fn subagent_row_data_in_doc_order(
    rows: &[Row],
    live: &HashMap<SharedString, SubagentLive>,
) -> Vec<SubagentRowData> {
    let mut out: Vec<SubagentRowData> = Vec::new();
    for row in rows {
        let RowKind::ToolGroup { tools, .. } = &row.kind else {
            continue;
        };
        for tool in tools.iter() {
            let Some(status) = tool.subagent_status else {
                continue;
            };
            let spawn = subagent::SubagentSpawn {
                parent_tool_use_id: tool.part_id.clone(),
                title: subagent::spawn_title(&tool.call),
                model: tool.call.subagent_model().map(SharedString::from),
                status: Some(status),
                duration_ms: tool.subagent_duration_ms,
                tool_count: tool.subagent_tool_count,
            };
            let data = SubagentRowData {
                spawn,
                live: live.get(&tool.part_id).cloned(),
                target_device_id: None,
            };
            match out
                .iter_mut()
                .find(|row| row.spawn.parent_tool_use_id == tool.part_id)
            {
                Some(slot) => *slot = data,
                None => out.push(data),
            }
        }
    }
    group_subagent_rows(out)
}

/// Collapse spawns that share a task title into one row, so a task delegated
/// repeatedly (`proto_contracts` three times over) does not pile up identical
/// sidebar/Overview rows. The row keeps the place of the first spawn with that
/// name and is represented by the newest one — or by the last one still
/// running, since a settled rerun must not hide active work.
fn group_subagent_rows(spawns: Vec<SubagentRowData>) -> Vec<SubagentRowData> {
    let mut out: Vec<SubagentRowData> = Vec::new();
    for spawn in spawns {
        let titled = spawn.spawn.title.as_ref() != subagent::SUBAGENT_FALLBACK_TITLE;
        let title = spawn.spawn.title.trim();
        let group = titled.then(|| {
            out.iter_mut()
                .position(|row| row.spawn.title.trim().eq_ignore_ascii_case(title))
        });
        match group.flatten().and_then(|index| out.get_mut(index)) {
            Some(slot) => {
                if spawn.is_running() || !slot.is_running() {
                    *slot = spawn;
                }
            }
            None => out.push(spawn),
        }
    }
    out
}

/// Spawn chips for the composer popup: newest first, running before settled,
/// capped at five (a popup, not a log).
pub fn subagent_row_data(
    rows: &[Row],
    live: &HashMap<SharedString, SubagentLive>,
) -> Vec<SubagentRowData> {
    let mut out = subagent_row_data_in_doc_order(rows, live);
    out.reverse();
    out.sort_by_key(|row| !row.is_running());
    out.truncate(5);
    out
}

/// Every spawn chip in doc order — the persistent sidebar tree and Overview
/// list, where hiding spawns or reordering them as they settle would surprise.
pub fn subagent_row_data_all(
    rows: &[Row],
    live: &HashMap<SharedString, SubagentLive>,
) -> Vec<SubagentRowData> {
    subagent_row_data_in_doc_order(rows, live)
}

/// The agent's shell commands, in transcript order, from the doc's tool rows
/// plus the ephemeral output tails. Pure so it is testable without a gpui
/// context; a tool that is not an `Exec` call is simply not a shell command.
pub fn agent_shell_entries(
    rows: &[Row],
    tails: &[(SharedString, SharedString)],
) -> Vec<AgentShellEntry> {
    let mut out: Vec<AgentShellEntry> = Vec::new();
    for row in rows {
        let RowKind::ToolGroup { tools, .. } = &row.kind else {
            continue;
        };
        for tool in tools.iter() {
            let ToolCall::Exec { command } = &tool.call else {
                continue;
            };
            let status = if !tool.resolved {
                AgentShellStatus::Running
            } else if tool.is_error {
                AgentShellStatus::Failed
            } else {
                AgentShellStatus::Done
            };
            // The ephemeral tail wins: it is the command's own print (and, for
            // a settled Codex command, the whole `aggregatedOutput` with its
            // exit code), where the doc keeps at most an error summary.
            let (lines, truncated_by, output_live) = match tails
                .iter()
                .find(|(id, _)| *id == tool.part_id)
                .map(|(_, text)| text.as_str())
            {
                Some(text) => {
                    let ToolDetail::Output {
                        lines,
                        truncated_by,
                    } = output_lines(text, SHELL_ENTRY_MAX_LINES)
                    else {
                        unreachable!("output_lines builds an Output");
                    };
                    (lines, truncated_by, true)
                }
                None => match tool.detail.as_deref() {
                    Some(ToolDetail::Output {
                        lines,
                        truncated_by,
                    }) => (lines.clone(), *truncated_by, false),
                    // A diff/stat detail is an edit's payload, not a shell's.
                    _ => (Vec::new(), 0, false),
                },
            };
            out.push(AgentShellEntry {
                id: tool.part_id.clone(),
                command: SharedString::from(command.clone()),
                status,
                output: lines,
                truncated_by,
                output_live,
            });
        }
    }
    out
}

/// Remember one output tail for the shell panel (arrival-ordered, bounded).
/// Unlike the chip buffer, a resolved tool keeps its tail: the panel's job is
/// showing what a command printed AFTER it finished.
fn remember_shell_tail(
    tails: &mut Vec<(SharedString, SharedString)>,
    id: &str,
    text: &str,
    cap: usize,
) {
    if let Some(slot) = tails.iter_mut().find(|(key, _)| key == id) {
        slot.1 = SharedString::from(text.to_owned());
        return;
    }
    tails.push((SharedString::from(id), SharedString::from(text.to_owned())));
    let overflow = tails.len().saturating_sub(cap);
    if overflow > 0 {
        tails.drain(0..overflow);
    }
}

/// Cap on retained tails (see [`remember_shell_tail`]): a bounded window of
/// the run's most recent command output, never a journal.
const SHELL_TAIL_CAP: usize = 200;

/// Small stable tag for `perf`'s per-row counters. `RowKind` is not `Hash`
/// (it carries `Arc`s and `SharedString`s), and the tag is what the window
/// log prints — so it must not change with row content.
fn row_kind_tag(kind: &RowKind) -> &'static str {
    match kind {
        RowKind::User { .. } => "user",
        RowKind::Markdown { .. } => "markdown",
        RowKind::LiveMarkdown { .. } => "live_markdown",
        RowKind::ToolGroup { .. } => "tools",
        RowKind::QuestionRow { .. } => "question",
        RowKind::PermissionRow { .. } => "permission",
        RowKind::ErrorChip { .. } => "error",
        RowKind::AgentSwitch { .. } => "agent_switch",
        RowKind::ModelSwitch { .. } => "model_switch",
        RowKind::Compaction { .. } => "compaction",
    }
}

// Window actions dispatched by an error chip's action button; handled by
// the shell (it owns the settings outlet, the composer, and the pickers).
actions!(
    transcript,
    [
        ErrorOpenAccounts,
        ErrorOpenModelPicker,
        ErrorRetryTurn,
        RevealLastCompaction
    ]
);

/// A transcript row: stable id + content version (diff key) + block payload.
#[derive(Clone)]
pub struct Row {
    pub id: SharedString,
    pub version: u64,
    /// First row of its message entry (gets the turn gap).
    pub turn_start: bool,
    pub kind: RowKind,
    /// The owning message entry — hover anywhere on the entry's rows reveals
    /// its timestamp strip (komet chat-view.tsx `group`/`group-hover`).
    pub entry_id: SharedString,
    /// Epoch-ms for the 16px hover-timestamp strip UNDER this row: set on the
    /// LAST row of a completed entry (user rows always; assistant rows only
    /// once streaming ends — "the turn isn't at a time yet", chat-view.tsx).
    pub timestamp: Option<i64>,
}

/// Absolute hover-timestamp label, e.g. "Jul 1, 3:45 PM" — the exact
/// `formatTimestamp` shape (utils.ts: short month, numeric day, hour,
/// 2-digit minutes, no leading zero on the hour). Pure over an explicit
/// timezone so tests don't depend on the host's local time.
pub fn format_timestamp<Tz: chrono::TimeZone>(ms: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(utc) => utc
            .with_timezone(tz)
            .format("%b %-d, %-I:%M %p")
            .to_string(),
        None => String::new(),
    }
}

/// Clipboard form of a sent prompt: mention chip bearings (`U+00A0`) are
/// stripped so `@label` pastes cleanly. Ordinary prompts are unchanged.
pub fn prompt_clipboard_text(display: &str, source: &str) -> String {
    if display == source {
        source.to_string()
    } else {
        display.replace('\u{00A0}', "")
    }
}

/// Markdown source of an assistant turn's final answer: the last non-empty
/// text part. Earlier text blocks are progress narration around tool calls,
/// not the answer — joining them made Copy paste the whole journal.
pub fn assistant_output_text(entry: &SessionMessageEntry) -> String {
    entry
        .parts
        .iter()
        .rev()
        .find_map(|p| match p {
            MessagePart::Text { text, .. } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn prompt_icon_button(
    id: SharedString,
    icon_path: &'static str,
    copied: bool,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        // No `.occlude()`: BlockMouse stops the row hit-test, so the parent
        // `on_hover` sees a leave the instant the pointer reaches the icon,
        // unmounts this strip, remounts it, and the icons blink.
        .hover(|s| s.bg(crate::theme::wash(0.11)))
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_click(event, window, cx);
        })
        .child(
            crate::icons::icon(if copied {
                crate::icons::CHECK
            } else {
                icon_path
            })
            .size(px(12.0))
            .text_color(theme.text_muted.opacity(0.55)),
        )
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x1_0000_01b3);
    }
    hash
}

/// Stable one-byte code for the spawn chip's subagent lifecycle, so both the
/// entry fingerprint and the row fingerprint re-splice when it flips.
fn subagent_status_code(status: Option<komet_doc::SubagentStatus>) -> u8 {
    match status {
        None => 0,
        Some(komet_doc::SubagentStatus::Running) => 1,
        Some(komet_doc::SubagentStatus::Done) => 2,
        Some(komet_doc::SubagentStatus::Failed) => 3,
    }
}

fn tool_fingerprint(tools: &[ToolItem], auto_open: bool) -> u64 {
    let mut acc = Vec::with_capacity(tools.len() * 8 + 1);
    for t in tools {
        acc.extend_from_slice(t.chip_label.as_bytes());
        acc.extend_from_slice(t.chip_detail.as_bytes());
        acc.push(0);
        acc.push(t.is_error as u8 | (t.resolved as u8) << 1);
        acc.push(subagent_status_code(t.subagent_status));
        acc.extend_from_slice(&t.subagent_duration_ms.unwrap_or(u64::MAX).to_le_bytes());
        acc.extend_from_slice(&t.subagent_tool_count.unwrap_or(u64::MAX).to_le_bytes());
        // Detail payload arriving (or growing) must re-splice the row even
        // when the resolved bit didn't change.
        match t.detail.as_deref() {
            None => acc.push(0),
            Some(ToolDetail::Output {
                lines,
                truncated_by,
            }) => {
                acc.push(1);
                acc.extend_from_slice(&(lines.len() as u32).to_le_bytes());
                acc.extend_from_slice(&(*truncated_by as u32).to_le_bytes());
                for line in lines {
                    acc.extend_from_slice(line.as_bytes());
                    acc.push(0);
                }
            }
            Some(ToolDetail::Diff { file, .. }) => {
                acc.push(2);
                acc.extend_from_slice(file.path.as_bytes());
                acc.extend_from_slice(file.old_path.as_deref().unwrap_or("").as_bytes());
                acc.extend_from_slice(&file.additions.to_le_bytes());
                acc.extend_from_slice(&file.deletions.to_le_bytes());
                acc.extend_from_slice(&(file.hunks.len() as u32).to_le_bytes());
                acc.push(file.binary as u8);
                acc.push(match file.status {
                    crate::changes::FileStatus::Added => 0,
                    crate::changes::FileStatus::Deleted => 1,
                    crate::changes::FileStatus::Modified => 2,
                    crate::changes::FileStatus::Renamed => 3,
                });
                for notice in &file.notices {
                    acc.extend_from_slice(notice.as_bytes());
                    acc.push(0);
                }
                for hunk in &file.hunks {
                    acc.extend_from_slice(hunk.header.as_bytes());
                    acc.push(0);
                    for line in &hunk.lines {
                        acc.push(match line.kind {
                            crate::changes::LineKind::Context => 0,
                            crate::changes::LineKind::Add => 1,
                            crate::changes::LineKind::Del => 2,
                            crate::changes::LineKind::Meta => 3,
                        });
                        acc.extend_from_slice(&line.old_no.unwrap_or_default().to_le_bytes());
                        acc.extend_from_slice(&line.new_no.unwrap_or_default().to_le_bytes());
                        acc.extend_from_slice(line.text.as_bytes());
                        acc.push(0);
                    }
                }
            }
            Some(ToolDetail::Stats { stats }) => {
                acc.push(3);
                for stat in stats.iter() {
                    acc.extend_from_slice(stat.path.as_bytes());
                    acc.extend_from_slice(&stat.additions.to_le_bytes());
                    acc.extend_from_slice(&stat.deletions.to_le_bytes());
                    acc.push(0);
                }
            }
        }
        // The invocation block is pure over `call`, which the one-line hash
        // above only covers by length — hash its bytes so an in-place call
        // update (a streaming MCP input, a growing todo list) re-splices.
        if let Some(ToolDetail::Output {
            lines,
            truncated_by,
        }) = t.invocation.as_deref()
        {
            for line in lines {
                acc.extend_from_slice(line.as_bytes());
                acc.push(0);
            }
            acc.extend_from_slice(&(*truncated_by as u32).to_le_bytes());
        }
        // Sidecar refs arriving after the resolve tick must re-splice too —
        // they add the fetch affordance without changing the detail payload.
        acc.push(t.output_ref.is_some() as u8 | (t.diff_ref.is_some() as u8) << 1);
    }
    acc.push(auto_open as u8);
    fnv1a(&acc)
}

/// Build the block rows of one (already continuation-joined) entry.
///
/// `parse` maps `(part_key, text)` to a block tree — the entity supplies
/// incremental parsers for live parts and a cache for complete ones; tests pass
/// a plain `parse_full`.
/// Error chip row for `part` (one line; the typed fields feed the version so a
/// late kind/detail re-renders). `None` for non-error parts.
fn error_row(
    entry: &SessionMessageEntry,
    entry_id: SharedString,
    part: &MessagePart,
) -> Option<Row> {
    let MessagePart::Error {
        id: part_id,
        message,
        kind,
        detail,
        retryable,
        cause,
        exit_code,
    } = part
    else {
        return None;
    };
    // Version covers the typed fields: a kind/detail arriving late (re-fold)
    // re-renders the chip.
    let mut version = message.len() as u64;
    version = version.wrapping_mul(31).wrapping_add(*retryable as u64);
    if let Some(detail) = detail {
        version = version.wrapping_mul(31).wrapping_add(detail.len() as u64);
    }
    if let Some(cause) = cause {
        version = version.wrapping_mul(31).wrapping_add(*cause as u64 + 1);
    }
    if let Some(code) = exit_code {
        version = version.wrapping_mul(31).wrapping_add(*code as u64);
    }
    Some(Row {
        id: format!("{}#{}", entry.id, part_id).into(),
        version,
        turn_start: false,
        kind: RowKind::ErrorChip {
            // Harness-generated; the chip is one line.
            message: single_line(message).into(),
            kind: *kind,
            detail: detail.clone(),
            retryable: *retryable,
            cause: *cause,
            exit_code: *exit_code,
        },
        entry_id,
        timestamp: None,
    })
}

pub fn rows_for_entry(
    entry: &SessionMessageEntry,
    pending: bool,
    parse: &mut dyn FnMut(&str, &str) -> Arc<BlockTree>,
) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let streaming = entry.status == Some(MessageStatus::Streaming);
    let entry_id: SharedString = entry.id.clone().into();

    if entry.role == MessageRole::User {
        // Switch markers are not message text: they render as a brand-mark
        // line above the bubble (see [`switch_line`]).
        let mut switch: Option<SwitchTransition> = None;
        let raw: String = entry
            .parts
            .iter()
            .filter_map(|p| match p {
                MessagePart::Text { text, .. } => Some(text.clone()),
                MessagePart::Switch {
                    from,
                    to,
                    from_harness,
                    to_harness,
                    context,
                    ..
                } => {
                    switch = Some(SwitchTransition {
                        from: from_harness
                            .as_deref()
                            .and_then(komet_proto::HarnessId::from_slug),
                        to: to_harness
                            .as_deref()
                            .and_then(komet_proto::HarnessId::from_slug),
                        from_label: from.as_str().into(),
                        to_label: to.as_str().into(),
                        context: context.clone(),
                    });
                    None
                }
                _ => None,
            })
            .collect::<Vec<String>>()
            .join("\n\n");
        // Attachment refs ride the plain text (the `withAttachments`
        // transport); split them back out for the thumbnail strip.
        let parsed = crate::attachments::parse_user_message_images(&raw);
        // File mentions render as chips here too, not just in the composer.
        // The projection is pure over the text, so the raw-length row version
        // below stays a valid cache/diff key.
        let source: SharedString = parsed.text.clone().into();
        let (text, mentions) = match crate::composer::sent_mention_display(&parsed.text) {
            Some((display, spans)) => (display, spans),
            None => (parsed.text, Vec::new()),
        };
        let version = if switch.is_some() {
            (raw.len() as u64) << 2 | (pending as u64) << 1 | 1
        } else {
            (raw.len() as u64) << 1 | pending as u64
        };
        let mut rows = vec![Row {
            id: entry.id.clone().into(),
            version,
            turn_start: true,
            kind: RowKind::User {
                text: text.into(),
                source,
                mentions: Arc::new(mentions),
                attachments: Arc::new(parsed.attachments),
                pending,
                switch,
            },
            entry_id: entry_id.clone(),
            // User rows always carry the strip (chat-view.tsx: whenever
            // `createdAt` exists — the optimistic echo included).
            timestamp: Some(entry.created_at),
        }];
        // A run rejected before it spawned keeps its prompt here; the reason
        // rides the same entry as an error part (doc_host::record_rejection).
        for part in &entry.parts {
            if let Some(row) = error_row(entry, entry_id.clone(), part) {
                rows.push(row);
            }
        }
        return rows;
    }

    // Assistant/system: split parts into block rows, grouping consecutive tools.
    let last_part_ix = entry.parts.len().saturating_sub(1);
    let mut group_ix = 0usize;
    let mut pending_group: Vec<ToolItem> = Vec::new();
    let mut group_last_part_ix = 0usize;
    let flush_group =
        |rows: &mut Vec<Row>, group: &mut Vec<ToolItem>, group_ix: &mut usize, last_ix: usize| {
            if group.is_empty() {
                return;
            }
            let tools = std::mem::take(group);
            let auto_open = streaming && last_ix == last_part_ix;
            let summary = SharedString::from(tool_group_summary(&tools));
            rows.push(Row {
                id: format!("{}#g{}", entry.id, group_ix).into(),
                version: tool_fingerprint(&tools, auto_open),
                turn_start: false,
                kind: RowKind::ToolGroup {
                    tools: Arc::new(tools),
                    summary,
                    auto_open,
                },
                entry_id: entry.id.clone().into(),
                timestamp: None,
            });
            *group_ix += 1;
        };

    for (part_ix, part) in entry.parts.iter().enumerate() {
        match part {
            MessagePart::Tool {
                id,
                call,
                is_error,
                resolved,
                subagent_status,
                subagent_duration_ms,
                subagent_tool_count,
                output,
                diff,
                output_ref,
                output_bytes,
                diff_ref,
                diff_stats,
                ..
            } => {
                let (chip_label, chip_detail) = tool_chip_content(call);
                pending_group.push(ToolItem {
                    part_id: SharedString::from(id.clone()),
                    chip_label,
                    chip_detail: SharedString::from(chip_detail),
                    call: call.clone(),
                    is_error: *is_error,
                    resolved: *resolved,
                    subagent_status: *subagent_status,
                    subagent_duration_ms: *subagent_duration_ms,
                    subagent_tool_count: *subagent_tool_count,
                    detail: tool_detail(output.as_deref(), diff.as_ref(), diff_stats.as_deref())
                        .map(Arc::new),
                    invocation: call_block(call).map(Arc::new),
                    output_ref: output_ref.clone().map(SharedString::from),
                    output_bytes: *output_bytes,
                    diff_ref: diff_ref.clone().map(SharedString::from),
                });
                group_last_part_ix = part_ix;
            }
            other => {
                flush_group(
                    &mut rows,
                    &mut pending_group,
                    &mut group_ix,
                    group_last_part_ix,
                );
                match other {
                    MessagePart::Text { id: part_id, text } => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let key = format!("{}#{}", entry.id, part_id);
                        let tree = parse(&key, text);
                        // Live and completed parts split identically — one row
                        // per top-level block, same ids, so the live→complete
                        // handoff never changes row identity. The version is a
                        // content hash of the block's bytes (LSB = streaming),
                        // so a commit only splices rows whose bytes actually
                        // changed — the settled prefix of a live reply is
                        // untouched (and its render caches stay valid).
                        for block_ix in 0..tree.blocks.len() {
                            let range = &tree.blocks[block_ix].range;
                            let end = range.end.min(text.len());
                            let bytes = text
                                .as_bytes()
                                .get(range.start.min(end)..end)
                                .unwrap_or_default();
                            let version = (fnv1a(bytes) << 1) | streaming as u64;
                            rows.push(Row {
                                id: format!("{key}.{block_ix}").into(),
                                version,
                                turn_start: false,
                                entry_id: entry_id.clone(),
                                timestamp: None,
                                kind: if streaming {
                                    RowKind::LiveMarkdown {
                                        tree: tree.clone(),
                                        block_ix,
                                    }
                                } else {
                                    RowKind::Markdown {
                                        tree: tree.clone(),
                                        block_ix,
                                    }
                                },
                            });
                        }
                    }
                    MessagePart::Input {
                        id: part_id,
                        questions,
                        resolved,
                        responses,
                        source,
                        ..
                    } => {
                        let header = questions
                            .first()
                            .map(|q| q.header.clone())
                            .unwrap_or_else(|| "Question".to_string());
                        let question = questions
                            .iter()
                            .map(|q| q.question.as_str())
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let status = if *resolved {
                            QuestionStatus::Answered
                        } else if streaming {
                            QuestionStatus::Awaiting
                        } else {
                            QuestionStatus::RunEnded
                        };
                        let mut fingerprint =
                            format!("{header}\0{question}\0{source:?}\0{status:?}");
                        fingerprint.push_str(&format!("\0{responses:?}"));
                        rows.push(Row {
                            id: format!("{}#{}", entry.id, part_id).into(),
                            version: fnv1a(fingerprint.as_bytes()),
                            turn_start: false,
                            kind: RowKind::QuestionRow {
                                header: single_line(&header).into(),
                                question: question.into(),
                                source: *source,
                                status,
                                responses: Arc::new(responses.clone()),
                                secret_question_ids: Arc::new(
                                    questions
                                        .iter()
                                        .filter(|q| q.secret)
                                        .map(|q| q.id.clone())
                                        .collect(),
                                ),
                            },
                            entry_id: entry_id.clone(),
                            timestamp: None,
                        });
                    }
                    MessagePart::Permission {
                        id: part_id,
                        summary,
                        resolved,
                        decision,
                        decided_by,
                        decided_at,
                        tool_call_id,
                        ..
                    } => {
                        let fingerprint = format!(
                            "{summary}\0{resolved}\0{decision:?}\0{decided_by:?}\0{decided_at:?}\0{tool_call_id:?}"
                        );
                        rows.push(Row {
                            id: format!("{}#{}", entry.id, part_id).into(),
                            version: fnv1a(fingerprint.as_bytes()),
                            turn_start: false,
                            kind: RowKind::PermissionRow {
                                summary: single_line(summary).into(),
                                resolved: *resolved,
                                decision: decision.clone(),
                                decided_by: decided_by.clone(),
                                decided_at: *decided_at,
                                tool_call_id: tool_call_id.clone(),
                            },
                            entry_id: entry_id.clone(),
                            timestamp: None,
                        });
                    }
                    MessagePart::Error { .. } => {
                        // A rejection note can also hang off a USER entry (a run
                        // the engine refused before it spawned), so the chip is
                        // built by the shared helper both branches call.
                        if let Some(row) = error_row(entry, entry_id.clone(), other) {
                            rows.push(row);
                        }
                    }
                    MessagePart::Compaction {
                        id: part_id,
                        compaction_id,
                        status,
                        trigger,
                        tokens_before,
                        tokens_after,
                        error,
                        summary,
                        summary_bytes,
                        summary_in_journal,
                    } => {
                        // One row per cycle, refined in place — and every
                        // visible field is in the fingerprint, because the
                        // agent's frames trickle in (`inProgress`, then the
                        // boundary, then tokens/recap late). A version that
                        // missed them would keep the stale line cached.
                        let mut fingerprint = format!(
                            "{compaction_id}\0{status:?}\0{trigger:?}\0{tokens_before:?}\0{tokens_after:?}\0{error:?}\0{summary_bytes:?}\0{summary_in_journal}\0{}",
                            entry.created_at
                        );
                        if let Some(summary) = summary {
                            fingerprint.push_str(summary);
                        }
                        rows.push(Row {
                            id: format!("{}#{}", entry.id, part_id).into(),
                            version: fnv1a(fingerprint.as_bytes()),
                            turn_start: false,
                            kind: RowKind::Compaction {
                                compaction_id: compaction_id.clone().into(),
                                status: *status,
                                trigger: trigger.as_deref().map(single_line).map(Into::into),
                                tokens_before: *tokens_before,
                                tokens_after: *tokens_after,
                                error: error.as_deref().map(single_line).map(Into::into),
                                summary: summary.clone().map(Into::into),
                                summary_bytes: *summary_bytes,
                                summary_in_journal: *summary_in_journal,
                                created_at: entry.created_at,
                                live: matches!(status, komet_proto::CompactionStatus::InProgress),
                            },
                            entry_id: entry_id.clone(),
                            timestamp: None,
                        });
                    }
                    // A switch marker on a SYSTEM entry is the permanent
                    // config-switch divider written at `setChatConfig` time
                    // (zcode): agent switches draw the brand-icon line, model
                    // switches the "Model switched A → B" line — a combined
                    // change emits both, agent first.
                    MessagePart::Switch {
                        id: part_id,
                        from,
                        to,
                        from_model,
                        to_model,
                        from_harness,
                        to_harness,
                        ..
                    } if entry.role == MessageRole::System => {
                        let from_harness_id = from_harness
                            .as_deref()
                            .and_then(komet_proto::HarnessId::from_slug);
                        let to_harness_id = to_harness
                            .as_deref()
                            .and_then(komet_proto::HarnessId::from_slug);
                        let agent_changed = from_harness_id.is_some()
                            && to_harness_id.is_some()
                            && from_harness_id != to_harness_id;
                        let mut fingerprint = format!(
                            "{from:?}\0{to:?}\0{from_harness:?}\0{to_harness:?}\0{from_model:?}\0{to_model:?}"
                        );
                        fingerprint.push_str(&entry.id);
                        let version = fnv1a(fingerprint.as_bytes());
                        if agent_changed {
                            rows.push(Row {
                                id: format!("{}#{}", entry.id, part_id).into(),
                                version,
                                turn_start: false,
                                kind: RowKind::AgentSwitch {
                                    switch: SwitchTransition {
                                        from: from_harness_id,
                                        to: to_harness_id,
                                        from_label: from.as_str().into(),
                                        to_label: to.as_str().into(),
                                        context: None,
                                    },
                                },
                                entry_id: entry_id.clone(),
                                timestamp: None,
                            });
                        }
                        if from_model.is_some() || to_model.is_some() {
                            rows.push(Row {
                                id: format!("{}#{}m", entry.id, part_id).into(),
                                version,
                                turn_start: false,
                                kind: RowKind::ModelSwitch {
                                    from_model: from_model.clone(),
                                    to_model: to_model.clone(),
                                    from_harness: from_harness.as_deref().map(SharedString::from),
                                    to_harness: to_harness.as_deref().map(SharedString::from),
                                },
                                entry_id: entry_id.clone(),
                                timestamp: None,
                            });
                        }
                    }
                    // Tools are grouped by the outer arm; agent-switch markers
                    // on assistant/system entries are metadata-only and do
                    // not render as transcript rows.
                    MessagePart::Tool { .. } | MessagePart::Switch { .. } => {}
                }
            }
        }
    }
    flush_group(
        &mut rows,
        &mut pending_group,
        &mut group_ix,
        group_last_part_ix,
    );

    if let Some(first) = rows.first_mut() {
        first.turn_start = true;
    }
    // Timestamp strip under the entry's LAST row once the turn has settled
    // (chat-view.tsx: "No timestamp hover mid-stream"). The version bit keeps
    // the diff key honest for last-row kinds whose own version wouldn't
    // change when streaming flips off (chips).
    if !streaming && let Some(last) = rows.last_mut() {
        last.timestamp = Some(entry.created_at);
        last.version ^= 1 << 62;
    }
    rows
}

/// `KOMET_FRAME_STATS=1` logs live-row render-cost percentiles (p50/p95 µs
/// over rolling windows of [`FRAME_STATS_WINDOW`] samples) at `warn` level —
/// the smoothness measurement knob. Off by default; zero cost when off.
fn frame_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("KOMET_FRAME_STATS").is_ok_and(|v| !v.is_empty() && v != "0"))
}

const FRAME_STATS_WINDOW: usize = 240;

/// `KOMET_NO_RENDER_CACHE=1` bypasses the cross-frame flatten cache — the
/// A/B knob for the frame-cost measurement above.
fn render_cache_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("KOMET_NO_RENDER_CACHE").is_ok_and(|v| !v.is_empty() && v != "0")
    })
}

fn record_live_frame_us(us: u64) {
    thread_local! {
        static SAMPLES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }
    SAMPLES.with(|s| {
        let mut s = s.borrow_mut();
        s.push(us);
        if s.len() >= FRAME_STATS_WINDOW {
            s.sort_unstable();
            let p50 = s[s.len() / 2];
            let p95 = s[s.len() * 95 / 100];
            let max = *s.last().unwrap();
            tracing::warn!(
                n = s.len(),
                p50_us = p50,
                p95_us = p95,
                max_us = max,
                "live-row render cost"
            );
            s.clear();
        }
    });
}

/// How [`parse_for_row`] produced its tree — carries the incremental parser's
/// work counters so callers (and tests) can see that per-append parse work is
/// bounded by the reparsed tail, never the whole accumulated reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseOutcome {
    /// Streaming row: the live [`IncrementalParser`] advanced by one commit.
    Incremental {
        /// Bytes fed through `parse_full` for this commit (the reparse tail).
        parsed_bytes: usize,
        /// Leading top-level blocks left untouched (render caches stay valid).
        stable_prefix_blocks: usize,
    },
    /// Completed row served from the settled tree cache (no parse at all).
    Cached,
    /// Live→complete handoff: the live parser's exact tree was adopted.
    Handoff,
    /// Completed row parsed from scratch.
    Full,
}

/// The transcript's markdown parse wiring, extracted for testability: one call
/// per text part per sync. Streaming parts keep one [`IncrementalParser`] per
/// row key and advance it with the full accumulated text (`set_text` takes the
/// O(tail) append path for the prefix-extensions the doc watch delivers);
/// completed parts hit the settled cache, adopt the live parser's tree on the
/// live→complete flip (flicker-free handoff), or do one full parse.
pub fn parse_for_row(
    streaming: bool,
    key: &str,
    text: &str,
    live_parsers: &mut HashMap<String, IncrementalParser>,
    tree_cache: &mut HashMap<String, (usize, Arc<BlockTree>)>,
) -> (Arc<BlockTree>, ParseOutcome) {
    if streaming {
        let parser = live_parsers.entry(key.to_string()).or_default();
        parser.set_text(text);
        (
            // Display tree: hanging inline markers mended so closers arriving
            // later never reflow painted text (markdown/mend.rs). Completed
            // rows below use the canonical tree — the honest settle.
            Arc::new(parser.display_tree()),
            ParseOutcome::Incremental {
                parsed_bytes: parser.last_parse_bytes(),
                stable_prefix_blocks: parser.stable_prefix_blocks(),
            },
        )
    } else {
        if let Some((len, tree)) = tree_cache.get(key)
            && *len == text.len()
        {
            return (tree.clone(), ParseOutcome::Cached);
        }
        // On the live→complete flip reuse the live parser's tree when
        // the sources match — the split rows then share the exact tree
        // the unsplit row painted, guaranteeing a flicker-free handoff.
        let (tree, outcome) = match live_parsers.remove(key) {
            Some(parser) if parser.source() == text => {
                (Arc::new(parser.tree().clone()), ParseOutcome::Handoff)
            }
            _ => (Arc::new(parse_full(text)), ParseOutcome::Full),
        };
        tree_cache.insert(key.to_string(), (text.len(), tree.clone()));
        (tree, outcome)
    }
}

/// Markdown row ids are `{entry}#{part}.{blockIx}` — the part prefix is
/// everything before the block index.
fn part_prefix(id: &str) -> &str {
    id.rsplit_once('.').map(|(p, _)| p).unwrap_or(id)
}

/// Vertical gap opening `row` given its predecessor: turn gap at turn starts;
/// the markdown block gap between sibling block rows split from the same text
/// part — matching the live row's internal spacing exactly, so the
/// live→split handoff cannot shift a pixel; the block gap otherwise.
pub fn top_gap_for(prev: Option<&Row>, row: &Row) -> f32 {
    if row.turn_start {
        return GAP_TURN;
    }
    let is_md = |k: &RowKind| matches!(k, RowKind::Markdown { .. } | RowKind::LiveMarkdown { .. });
    let same_part_markdown = prev.is_some_and(|p| {
        is_md(&p.kind) && is_md(&row.kind) && part_prefix(&p.id) == part_prefix(&row.id)
    });
    if same_part_markdown {
        render::MD_BLOCK_GAP
    } else {
        GAP_BLOCK
    }
}

/// Minimal splice for a row-set change: `Some((old_range, new_count))`, or
/// `None` when the sets are identical by (id, version).
pub fn diff_rows(old: &[Row], new: &[Row]) -> Option<(Range<usize>, usize)> {
    let eq = |a: &Row, b: &Row| a.id == b.id && a.version == b.version;
    let mut prefix = 0usize;
    let max_prefix = old.len().min(new.len());
    while prefix < max_prefix && eq(&old[prefix], &new[prefix]) {
        prefix += 1;
    }
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let mut suffix = 0usize;
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    while suffix < max_suffix && eq(&old[old.len() - 1 - suffix], &new[new.len() - 1 - suffix]) {
        suffix += 1;
    }
    Some((prefix..old.len() - suffix, new.len() - suffix - prefix))
}

// ---------------------------------------------------------------------------
// Tool summaries / chips (pure)
// ---------------------------------------------------------------------------

/// The ToolGroup summary line — "Ran 3 commands · edited 2 files".
///
/// The rule lives in `komet_proto::view` so the terminal viewport reports the
/// same summary; this only adapts the row model's [`ToolItem`] to it.
pub fn tool_group_summary(tools: &[ToolItem]) -> String {
    let pairs: Vec<(&ToolCall, bool)> = tools.iter().map(|t| (&t.call, t.is_error)).collect();
    komet_proto::view::tool_group_summary(&pairs)
}

// `single_line` and the per-kind chip label/detail are shared with the terminal
// viewport (`komet_proto::view`): a tool must be named identically on every
// surface, and the one-line collapse is needed for the same reason in both (a
// literal newline breaks gpui's ellipsis logic and would be a cursor move in a
// cell grid).
pub use komet_proto::view::{single_line, tool_chip_content};

/// Analytic expanded-chips height — no measurement needed for the fold tween.
pub fn chips_height(count: usize) -> f32 {
    if count == 0 {
        return 0.0;
    }
    CHIPS_TOP_PAD + count as f32 * CHIP_HEIGHT + (count as f32 - 1.0) * CHIP_GAP
}

/// Analytic height an open detail adds to its chip's card (separator + body)
/// — output blocks by line count, diff blocks via the changes pane's own
/// [`crate::changes::body_height`]. The chip's own [`CHIP_HEIGHT`] is already
/// counted by [`chips_height`].
pub fn detail_height(detail: &ToolDetail) -> f32 {
    let body = match detail {
        ToolDetail::Output { .. } if let Some(height) = structured_output_height(detail) => height,
        ToolDetail::Output {
            lines,
            truncated_by,
        } => {
            let rows = lines.len() + usize::from(*truncated_by > 0);
            rows as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD
        }
        ToolDetail::Diff { file, .. } => crate::changes::body_height(file),
        ToolDetail::Stats { stats } => stats.len() as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD,
    };
    DETAIL_SEPARATOR + body
}

/// Height of the "Show full output/diff" affordance row appended below an
/// open detail whose full payload lives in the sidecar (chat2-sync A3).
pub const BLOB_AFFORDANCE_HEIGHT: f32 = 24.0;

/// Height of an action or journal section label.
const DETAIL_LABEL_H: f32 = 20.0;
const DETAIL_PANEL_BORDER: f32 = 2.0;

/// Analytic height of one Input/Output panel, including its gap and borders.
fn detail_section_height(detail: &ToolDetail) -> f32 {
    DETAIL_PANEL_GAP + DETAIL_PANEL_BORDER + DETAIL_LABEL_H + detail_height(detail)
}

enum StructuredOutput {
    Json(serde_json::Value),
    Csv(Vec<Vec<String>>),
    Checklist(Vec<(char, String)>),
    Tests(Vec<(bool, String)>),
}

fn structured_output(detail: &ToolDetail) -> Option<StructuredOutput> {
    let ToolDetail::Output {
        lines,
        truncated_by,
    } = detail
    else {
        return None;
    };
    if *truncated_by > 0 {
        return None;
    }
    let text = lines
        .iter()
        .map(|line| line.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
    {
        return Some(StructuredOutput::Json(value));
    }
    let checklist = lines
        .iter()
        .map(|line| {
            let line = line.trim();
            let (mark, text) = line.split_once(' ')?;
            let mark = match mark {
                "[x]" | "✓" => '✓',
                "[ ]" | "+" => '+',
                "○" => '○',
                "−" => '−',
                _ => return None,
            };
            Some((mark, text.trim().to_string()))
        })
        .collect::<Option<Vec<_>>>();
    if let Some(checklist) = checklist.filter(|items| !items.is_empty()) {
        return Some(StructuredOutput::Checklist(checklist));
    }
    let test_rows = lines
        .iter()
        .filter_map(|line| {
            let line = line.trim();
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("test result:")
                || lower.starts_with("tests:")
                || lower.contains(" passed")
                || lower.contains(" failed")
                || lower.starts_with("[pass]")
                || lower.starts_with("[fail]")
                || lower.starts_with("✓ ")
                || lower.starts_with("✕ ")
                || (lower.starts_with("test ")
                    && (lower.ends_with(" ... ok") || lower.ends_with(" ... FAILED")))
            {
                let passed = !lower.contains("fail")
                    && !lower.starts_with("✕ ")
                    && !lower.starts_with("[fail]");
                Some((passed, line.to_string()))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if !test_rows.is_empty() {
        return Some(StructuredOutput::Tests(test_rows));
    }
    let rows = lines
        .iter()
        .map(|line| split_csv_row(line))
        .collect::<Option<Vec<_>>>()?;
    let columns = rows.first()?.len();
    (rows.len() >= 2 && columns >= 2 && rows.iter().all(|row| row.len() == columns))
        .then_some(StructuredOutput::Csv(rows))
}

fn split_csv_row(line: &str) -> Option<Vec<String>> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(ch),
        }
    }
    if quoted {
        return None;
    }
    cells.push(cell);
    Some(cells)
}

#[derive(Clone, Copy)]
enum JsonTint {
    Neutral,
    String,
    Number,
    Boolean,
}

fn json_tree_rows(
    value: &serde_json::Value,
    depth: usize,
    rows: &mut Vec<(usize, String, String, JsonTint)>,
) {
    if rows.len() >= 80 {
        return;
    }
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                let preview = match value {
                    serde_json::Value::Object(child) => format!("{{}} · {} fields", child.len()),
                    serde_json::Value::Array(child) => format!("[] · {} items", child.len()),
                    serde_json::Value::String(text) => format!("\"{}\"", text),
                    _ => value.to_string(),
                };
                let tint = match value {
                    serde_json::Value::String(_) => JsonTint::String,
                    serde_json::Value::Number(_) => JsonTint::Number,
                    serde_json::Value::Bool(_) | serde_json::Value::Null => JsonTint::Boolean,
                    _ => JsonTint::Neutral,
                };
                rows.push((depth, key.clone(), preview, tint));
                if matches!(
                    value,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    json_tree_rows(value, depth + 1, rows);
                }
                if rows.len() >= 80 {
                    break;
                }
            }
        }
        serde_json::Value::Array(array) => {
            for (ix, value) in array.iter().enumerate() {
                let key = format!("[{ix}]");
                let preview = match value {
                    serde_json::Value::Object(child) => format!("{{}} · {} fields", child.len()),
                    serde_json::Value::Array(child) => format!("[] · {} items", child.len()),
                    serde_json::Value::String(text) => format!("\"{}\"", text),
                    _ => value.to_string(),
                };
                let tint = match value {
                    serde_json::Value::String(_) => JsonTint::String,
                    serde_json::Value::Number(_) => JsonTint::Number,
                    serde_json::Value::Bool(_) | serde_json::Value::Null => JsonTint::Boolean,
                    _ => JsonTint::Neutral,
                };
                rows.push((depth, key, preview, tint));
                if matches!(
                    value,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    json_tree_rows(value, depth + 1, rows);
                }
                if rows.len() >= 80 {
                    break;
                }
            }
        }
        _ => rows.push((
            depth,
            "value".to_string(),
            value.to_string(),
            JsonTint::Neutral,
        )),
    }
}

fn structured_output_height(detail: &ToolDetail) -> Option<f32> {
    match structured_output(detail)? {
        StructuredOutput::Json(value) => {
            let mut rows = Vec::new();
            json_tree_rows(&value, 0, &mut rows);
            Some(rows.len() as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD)
        }
        StructuredOutput::Csv(rows) => {
            Some(rows.len().min(17) as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD)
        }
        StructuredOutput::Checklist(items) => {
            Some(items.len() as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD)
        }
        StructuredOutput::Tests(items) => {
            Some(items.len() as f32 * OUTPUT_LINE_HEIGHT + OUTPUT_BODY_PAD)
        }
    }
}

/// Labeled Input/Output panel attached to an action row.
pub(crate) fn detail_section(label: &str, body: AnyElement, theme: &Theme) -> AnyElement {
    detail_section_with_action(label, body, None, theme)
}

fn detail_section_with_action(
    label: &str,
    body: AnyElement,
    action: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .mt(px(DETAIL_PANEL_GAP))
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(px(7.0))
        .border_1()
        .border_color(crate::theme::hairline(0.09))
        .bg(theme.surface_raised)
        .child(
            div()
                .h(px(DETAIL_LABEL_H))
                .flex_none()
                .px(px(11.0))
                .flex()
                .items_center()
                .bg(theme.surface)
                .text_size(px(10.8))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(SharedString::from(label.to_owned()))
                .child(div().flex_1())
                .children(action),
        )
        .child(
            div()
                .h(px(DETAIL_SEPARATOR))
                .flex_none()
                .bg(crate::theme::hairline(0.06)),
        )
        .child(body)
        .into_any_element()
}

fn copy_detail_button(text: String, id: SharedString, theme: &Theme) -> AnyElement {
    div()
        .id(id)
        .size(px(18.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(|style| style.bg(crate::theme::wash(0.09)))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        })
        .child(
            crate::icons::icon(crate::icons::COPY)
                .size(px(11.0))
                .text_color(theme.text_muted),
        )
        .into_any_element()
}

/// Line cap for a FETCHED full output (a defensive ceiling, not a doc cap —
/// the harness bounds outputs at 4KiB, so this is rarely reached).
const FULL_OUTPUT_MAX_LINES: usize = 400;

/// Build the upgraded detail from a fetched sidecar blob. Diff blobs parse
/// the `ToolDiff` JSON through the same pipeline as inline diffs; output
/// blobs render (near-)uncapped — fetching past the summary was the point.
fn blob_detail(text: &str, is_diff: bool) -> Option<ToolDetail> {
    if is_diff {
        let diff: komet_proto::ToolDiff = serde_json::from_str(text).ok()?;
        return tool_detail(None, Some(&diff), None);
    }
    let mut lines: Vec<SharedString> = text
        .lines()
        .map(|l| SharedString::from(l.to_owned()))
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    let truncated_by = lines.len().saturating_sub(FULL_OUTPUT_MAX_LINES);
    lines.truncate(FULL_OUTPUT_MAX_LINES);
    Some(ToolDetail::Output {
        lines,
        truncated_by,
    })
}

/// Line cap for a live (still-streaming) output: the tail is what changes, and
/// the analytic fold height must stay bounded no matter how much the tool prints.
const LIVE_OUTPUT_MAX_LINES: usize = 12;

/// Build the open-chip view of a tool's live output. The engine already caps the
/// buffer to a byte tail, so what arrives is the interesting end; the earlier
/// lines that scrolled off the cap are noted in place rather than dropped
/// silently. `truncated_by` stays 0: the marker renders as a first line, since
/// the elided part is above the visible tail, not below it.
fn live_output_detail(text: &str) -> ToolDetail {
    let mut lines: Vec<SharedString> = text
        .lines()
        .map(|l| SharedString::from(l.to_owned()))
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let hidden = lines.len().saturating_sub(LIVE_OUTPUT_MAX_LINES);
    if hidden > 0 {
        lines.drain(..hidden);
        lines.insert(0, SharedString::from(format!("… {hidden} earlier lines")));
    }
    ToolDetail::Output {
        lines,
        truncated_by: 0,
    }
}

/// One diff line's glyph: checked green-ish completed, filled in-progress
/// dot is N/A (`TodoItem` is boolean — see `diff_todos`), `+` added,
/// `○` reopened, `−` removed.
fn todo_diff_glyph(kind: komet_proto::view::TodoDiffKind) -> &'static str {
    use komet_proto::view::TodoDiffKind;
    match kind {
        TodoDiffKind::Added => "+",
        TodoDiffKind::Completed => "✓",
        TodoDiffKind::Reopened => "○",
        TodoDiffKind::Removed => "−",
    }
}

/// Render a todo diff as an output block (one glyph-prefixed line per
/// change). Empty diff → `None`, so an unchanged repeat call collapses to
/// its one-line summary instead of re-dumping the list.
fn todo_diff_detail(diff: &[komet_proto::view::TodoDiffLine]) -> Option<ToolDetail> {
    if diff.is_empty() {
        return None;
    }
    let text = diff
        .iter()
        .map(|line| format!("{} {}", todo_diff_glyph(line.kind), line.text))
        .collect::<Vec<_>>()
        .join("\n");
    Some(output_lines(&text, OUTPUT_DETAIL_MAX_LINES))
}

/// Build an output [`ToolDetail`] from raw text with a line cap (shared by
/// sidecar blob upgrades and journal-detail fetches).
fn output_lines(text: &str, max_lines: usize) -> ToolDetail {
    let mut lines: Vec<SharedString> = text
        .lines()
        .map(|l| SharedString::from(l.to_owned()))
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(SharedString::from("(no output)"));
    }
    let truncated_by = lines.len().saturating_sub(max_lines);
    lines.truncate(max_lines);
    ToolDetail::Output {
        lines,
        truncated_by,
    }
}

/// Compact byte size for the fetch affordance label ("812 B", "12 KB").
fn format_kb(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

// ---------------------------------------------------------------------------
// Working indicator flavour (pure; rendered by the shell strip)
// ---------------------------------------------------------------------------

/// Rotating flavour vocabulary (20 words / 7s, seeded per chat).
pub const FLAVOUR_WORDS: [&str; 20] = [
    "Thinking",
    "Pondering",
    "Scheming",
    "Brewing",
    "Weaving",
    "Tinkering",
    "Musing",
    "Composing",
    "Sifting",
    "Untangling",
    "Distilling",
    "Sketching",
    "Plotting",
    "Riffing",
    "Combobulating",
    "Percolating",
    "Marinating",
    "Noodling",
    "Puzzling",
    "Conjuring",
];
pub const FLAVOUR_ROTATE_SECS: i64 = 7;

/// The flavour word for a seed at an elapsed time.
pub fn flavour_word(seed: u64, elapsed_secs: i64) -> &'static str {
    let step = (elapsed_secs.max(0) / FLAVOUR_ROTATE_SECS) as u64;
    FLAVOUR_WORDS[((seed.wrapping_add(step)) % FLAVOUR_WORDS.len() as u64) as usize]
}

/// A stable per-chat seed.
pub fn flavour_seed(chat_id: &str) -> u64 {
    fnv1a(chat_id.as_bytes())
}

/// The working trailer's "Sending…" bridge: true while an in-flight send is
/// fresher than the session row's turn start — the row still carries the
/// PREVIOUS turn (or none), so a timer would count the send round-trip and
/// restart when the turn actually begins.
pub fn sending_bridge(
    send_started: Option<chrono::DateTime<chrono::Utc>>,
    turn_started: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    match (send_started, turn_started) {
        (Some(send), Some(turn)) => turn <= send,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// What the working trailer says while the run is live: the engine's phase
/// frame names the wait, and the flavour word is the fallback — an older
/// engine, or a viewer that subscribed after the frame flew by, must degrade
/// to today's rotating word, never to a blank. `sending` outranks a phase:
/// the frames on the wire still belong to the previous turn until this turn's
/// row arrives, so the "Sending…" bridge stays until the timer takes over.
/// No new orb animation here — phases map onto the existing orb states.
pub fn phase_trailer(
    phase: Option<komet_proto::RunPhase>,
    sending: bool,
    word: &'static str,
) -> (&'static str, crate::thinking_orbs::OrbState) {
    use crate::thinking_orbs::OrbState;
    if sending {
        return ("Sending", OrbState::Listening);
    }
    match phase {
        Some(komet_proto::RunPhase::Starting) => ("Starting the harness", OrbState::Connecting),
        Some(komet_proto::RunPhase::WaitingModel) => ("Waiting for the model", OrbState::Working),
        Some(komet_proto::RunPhase::Streaming) => ("Answering", OrbState::Working),
        Some(komet_proto::RunPhase::Tool) => ("Running a tool", OrbState::Searching),
        None => (word, OrbState::from_flavour_word(word)),
    }
}

/// "1m 32s"-style elapsed formatting.
pub fn format_elapsed(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

// ---------------------------------------------------------------------------
// Highlight store (background, time-sliced, paint-only)
// ---------------------------------------------------------------------------

struct HighlightEntry {
    key: DocumentHighlightKey,
    document: Option<Weak<komet_syntax::HighlightedDocument>>,
    _task: Option<Task<()>>,
}

/// Cache of tokenized code blocks keyed by `(row id, block ix)`. Tokenization
/// runs on the background executor, time-sliced; results apply as paint-only
/// run colors when they land.
#[derive(Default)]
struct HighlightStore {
    entries: HashMap<(SharedString, usize), HighlightEntry>,
    cache: SyntaxHighlightCache,
}

impl HighlightStore {
    /// Current tokens if ready; kicks a background tokenize when stale/missing.
    fn request(
        &mut self,
        row_id: SharedString,
        block_ix: usize,
        lang: Lang,
        code: &str,
        cx: &mut Context<Transcript>,
    ) -> Option<Arc<komet_syntax::HighlightedDocument>> {
        let slot_key = (row_id.clone(), block_ix);
        let document_key = DocumentHighlightKey::new(lang, code);
        if let Some(entry) = self.entries.get(&slot_key)
            && entry.key == document_key
        {
            let document = entry.document.as_ref()?;
            if let Some(document) = document.upgrade() {
                return Some(document);
            }
        }
        if let Some(document) = self.cache.get(&document_key) {
            self.entries.insert(
                slot_key,
                HighlightEntry {
                    key: document_key,
                    document: Some(Arc::downgrade(&document)),
                    _task: None,
                },
            );
            return Some(document);
        }
        let code = code.to_string();
        let source_bytes = code.len();
        let task = cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let document = cx
                .background_executor()
                .spawn(async move {
                    komet_syntax::highlight(komet_syntax::HighlightRequest {
                        source: &code,
                        path: None,
                        fence_tag: Some(match lang {
                            Lang::Rust => "rust",
                            Lang::JavaScript => "javascript",
                            Lang::Jsx => "jsx",
                            Lang::TypeScript => "typescript",
                            Lang::Tsx => "tsx",
                            Lang::Python => "python",
                            Lang::Go => "go",
                            Lang::Json => "json",
                            Lang::Jsonc => "jsonc",
                            Lang::Bash => "bash",
                            Lang::Toml => "toml",
                            Lang::Markdown => "markdown",
                            Lang::Html => "html",
                            Lang::Css => "css",
                            Lang::Yaml => "yaml",
                            Lang::C => "c",
                            Lang::Cpp => "cpp",
                            Lang::CSharp => "csharp",
                            Lang::Java => "java",
                            Lang::Kotlin => "kotlin",
                            Lang::Swift => "swift",
                            Lang::Ruby => "ruby",
                            Lang::Php => "php",
                            Lang::Sql => "sql",
                            Lang::Lua => "lua",
                            Lang::Dockerfile => "dockerfile",
                            Lang::Nix => "nix",
                            Lang::Make => "make",
                        }),
                    })
                    .ok()
                })
                .await;
            this.update(cx, |transcript, cx| {
                if let Some(document) = document {
                    let document = Arc::new(document);
                    let retained = transcript
                        .highlights
                        .cache
                        .insert(document_key, document.clone());
                    if let Some(entry) = transcript.highlights.entries.get_mut(&slot_key)
                        && entry.key == document_key
                    {
                        tracing::debug!(
                            language = ?lang,
                            source_bytes,
                            spans = document.lines.iter().map(Vec::len).sum::<usize>(),
                            elapsed_us = started.elapsed().as_micros() as u64,
                            "syntax highlight ready"
                        );
                        entry.document = retained.then(|| Arc::downgrade(&document));
                        cx.notify();
                    }
                }
            })
            .ok();
        });
        self.entries.insert(
            (row_id, block_ix),
            HighlightEntry {
                key: document_key,
                document: None,
                _task: Some(task),
            },
        );
        None
    }
}

// ---------------------------------------------------------------------------
// Transcript entity
// ---------------------------------------------------------------------------

struct CachedRows {
    fingerprint: u64,
    rows: Vec<Row>,
}

#[derive(Default, Clone, Copy)]
struct FoldState {
    /// User-selected disclosure state; an unset activity starts collapsed.
    open: Option<bool>,
    /// Bumped per toggle — keys the 200ms height tween.
    epoch: usize,
    /// Height at the moment of the toggle (the tween's start). The destination
    /// is always the *current* target height, so content growth after a toggle
    /// snaps instead of replaying a stale tween.
    from: f32,
    /// When the toggle happened. The tween is armed only for a short window
    /// after the click: gpui replays an element's animation on REMOUNT, and a
    /// virtualized row scrolling back into view is a remount — an armed-forever
    /// tween made every once-collapsed group flash open→closed on each
    /// reappearance (user report).
    toggled_at: Option<Instant>,
}

/// Layout state for the most recent locally-sent turn (notes-app parity):
/// EVERY send reserves the space below the prompt for the reply — a trailing
/// runway pad sized `usable − turn height`, i.e. a min-height for the turn,
/// shrinking 1:1 as the reply streams so the held layout never moves. The
/// entry is an eased glide onto the prompt; landed, the hold re-asserts the
/// prompt's position absolutely after every layout (the bottom spring can't
/// hold here: parking at exact distance 0 re-glues gpui's list, which then
/// hard-tracks the pad's stale bottom on every commit — rig-traced). Wheel
/// input releases the hold, leaving the reservation as plain scrollable
/// space. The anchor retires once the reply overflows the reservation (pad
/// ~0, height-neutral) and on explicit navigation / chat switches (revisits
/// start at the bottom).
struct OwnTurnAnchor {
    chat_id: String,
    message_id: SharedString,
    /// Current reservation pad on the last row (`usable − turn_height`).
    runway: f32,
    /// The step still owns the viewport (glide → hold). Any wheel/touch
    /// input releases it — the reservation stays behind as plain scrollable
    /// space, and the ordinary escape/restick rules apply from then on.
    held: bool,
    /// The entry glide has landed; the hold now re-asserts the prompt's
    /// position absolutely after every layout (glue- and lag-proof — the
    /// exact mechanism the shipped first-send anchor used).
    positioned: bool,
}

pub struct Transcript {
    state: Entity<AppState>,
    list: ListState,
    rows: Vec<Row>,
    chat_id: Option<String>,
    /// Side-chat mode: this transcript renders its own pinned chat instead of
    /// the state's selected chat (the second chat in the right pane).
    side: bool,
    side_entries: Vec<SessionMessageEntry>,
    side_watch: Option<Task<()>>,
    row_cache: HashMap<String, CachedRows>,
    live_parsers: HashMap<String, IncrementalParser>,
    tree_cache: HashMap<String, (usize, Arc<BlockTree>)>,
    folds: HashMap<SharedString, FoldState>,
    tool_details: HashMap<SharedString, bool>,
    /// Expanded « Détails » bodies on error chips, keyed by row id.
    /// Render-local like `folds` — never part of the row fingerprint.
    error_details: std::collections::HashSet<SharedString>,
    /// Expanded recap bodies on compaction markers, keyed by row id — same
    /// render-local rule as `error_details`.
    recaps_open: std::collections::HashSet<SharedString>,
    /// Streaming fade veils, one per live markdown row (dropped on completion).
    veils: HashMap<SharedString, Rc<RefCell<RowVeil>>>,
    /// Live rows present in the transcript's REPLAY after (re)attaching to a
    /// chat: their veils are created pre-seeded, so text that was already
    /// streamed before the switch never fades in — only appends after it do
    /// (mugen's `FadePainter.attach` baseline; user report: switching back to
    /// a streaming session dissolved the entire reply).
    veil_baseline: std::collections::HashSet<SharedString>,
    /// Armed at attach, disarmed on the first sync whose transcript is
    /// non-empty: the baseline must be captured from the doc REPLAY frame,
    /// not the attach-time sync — selection clears the transcript and the
    /// replay lands async, so capturing at attach seeded nothing and the
    /// still-streaming reply faded in whole on every session switch (user
    /// report, round 2).
    veil_attach_pending: bool,
    /// Cross-frame flatten/shape-input cache (see [`RenderCache`]): fade
    /// frames reuse settled blocks' text+runs; the incremental parser's stable
    /// boundary invalidates only the live tail per commit.
    render_cache: Rc<RefCell<RenderCache>>,
    highlights: HighlightStore,
    show_jump_button: bool,
    /// Distance from the bottom at the last observation (wheel event or spring
    /// tick) — restick and escape are direction-aware
    /// (see [`Transcript::should_restick`]).
    last_scroll_distance: f32,
    /// The stick-to-bottom pin. Broken only by user input (wheel/touch up);
    /// re-engaged inside the 70px band, after an own-send first overflows, and
    /// on the jump button.
    pinned: bool,
    /// A locally-sent prompt currently held near the viewport top while its
    /// reply grows into the empty space below it.
    own_turn: Option<OwnTurnAnchor>,
    /// A layout-affecting change needs one post-layout own-turn measurement.
    own_turn_kick: bool,
    /// One own-turn `on_next_frame` callback in flight at most.
    own_turn_scheduled: bool,
    /// Wall-clock of the previous entry-glide tick (`None` = not gliding).
    own_turn_last_tick: Option<Instant>,
    spring: StickSpring,
    /// Wall-clock of the previous spring tick (`None` = parked).
    spring_last_tick: Option<Instant>,
    /// When the spring last landed on the bottom (settle-grace bookkeeping).
    spring_settled_at: Option<Instant>,
    /// A doc commit / wake happened before layout measured it — run at least
    /// one spring tick even though the pre-layout distance still reads 0.
    spring_kick: bool,
    /// One `on_next_frame` callback in flight at most.
    spring_scheduled: bool,
    /// Vsync-driven rail glide. Each state advances from `Window::on_next_frame`.
    pub(crate) scroll_glide: Option<crate::rail::ScrollGlide>,
    pub(crate) scroll_glide_seq: u64,
    /// MessageRail width gate (set by the shell from the container width).
    rail_enabled: bool,
    /// Rail ticks paired with their row index, rebuilt lazily after each
    /// `sync`: the rail renders every animation frame, the transcript only
    /// changes on state notifies.
    pub(crate) rail_pairs: Option<std::rc::Rc<Vec<(crate::rail::RailTick, usize)>>>,
    /// Height of the shell's composer/status/terminal stack overlaying the
    /// transcript's bottom (measured last frame): the last row pads past it
    /// so pinned content rests above the glass chrome it scrolls under.
    bottom_clearance: f32,
    /// Hovered rail tick (grows + shows the preview card).
    rail_hover: Option<usize>,
    /// `(row id, entry id)` under the pointer — reveals the entry's timestamp
    /// strip (komet chat-view.tsx `group-hover`; the rows report hover
    /// themselves). Keyed by ROW so a row→row move within one entry can't
    /// clear the reveal when the old row's leave event arrives after the new
    /// row's enter (enter/leave order across rows is not guaranteed).
    hovered_entry: Option<(SharedString, SharedString)>,
    /// Code block showing "Copied" feedback: `(row id, block ix)`, cleared by
    /// the companion task after ~1.2s.
    copied_code: Option<(SharedString, usize)>,
    copied_clear: Option<Task<()>>,
    /// User prompt whose Copy action is showing the check, cleared after ~1.2s.
    copied_prompt: Option<SharedString>,
    copied_prompt_clear: Option<Task<()>>,
    context_menu: crate::popover::Popup<TranscriptContextMenu>,
    context_menu_focus: gpui::FocusHandle,
    context_menu_focus_pending: bool,
    context_menu_previous_focus: Option<gpui::FocusHandle>,
    /// Composer that in-place Edit → Send queues through. Bound by the shell
    /// after both entities exist — `None` until then (and in unit tests).
    composer: Option<WeakEntity<crate::composer::Composer>>,
    /// User prompt currently being edited in place.
    prompt_edit: Option<PromptEdit>,
    /// Transcript attachment being viewed full-size (click a user thumbnail).
    attachment_preview: Option<crate::attachments::PreviewImage>,
    pending_attachment_preview: Option<String>,
    attachment_preview_focus_pending: bool,
    /// Focused while the lightbox is open so Escape reaches it.
    attachment_preview_focus: gpui::FocusHandle,
    /// In-flight ReadAttachmentChunk loads, keyed `(deviceId, path)` — one per
    /// source; results land in the global attachment cache.
    attachment_loads: HashMap<(String, String), Task<()>>,
    /// Scheduled retry wake-ups for errored sources (the 2s→15s ladder).
    attachment_retries: HashMap<(String, String), Task<()>>,
    /// Sidecar blob fetches keyed by doc ref (`chatId/partId[.diff]`,
    /// chat2-sync A3). `Ready` holds the UPGRADED detail, built once on
    /// arrival — render swaps it in per chip; rows never rebuild for it.
    /// Deliberately NOT cleared on chat switch: refs are chat-qualified and a
    /// fetched blob stays valid.
    blob_details: HashMap<SharedString, BlobFetch>,
    /// Whether this turn has emitted reasoning. The provider text is never
    /// retained or shown; the transcript only displays a generic activity row.
    reasoning_active: bool,
    /// Ephemeral tool output per running tool (`WatchActivity`), keyed by the
    /// doc part id. The engine already coalesced it into one tail per tool, so
    /// a frame REPLACES the previous value. Rendered only inside an open chip
    /// of an unresolved tool; never journaled, never replayed, cleared when the
    /// turn ends or the chat changes.
    tool_progress: HashMap<SharedString, SharedString>,
    /// Output tails for the read-only "Shell agent" panel, in arrival order
    /// (see [`remember_shell_tail`]). Same ephemeral contract as
    /// `tool_progress` — nothing journaled, nothing written to the doc, gone
    /// on a chat switch — but NOT pruned when a tool resolves: a finished
    /// command's print is exactly what that panel is for.
    shell_tails: Vec<(SharedString, SharedString)>,
    /// Live subagent counters (`WatchActivity` `subagentStatus` frames), keyed by
    /// the SPAWN chip's doc part id. The host measured them; this map only
    /// carries them to the chip. Same lifetime rule as `tool_progress`: nothing
    /// journaled, nothing written to the doc, gone when the turn ends — a
    /// settled child's numbers arrive through the doc's terminal write instead.
    subagent_live: HashMap<SharedString, SubagentLive>,
    /// The live run's phase (`WatchActivity` `runPhase` frames), shown by the
    /// working trailer. Ephemeral like the frames themselves: no replay on
    /// (re)subscribe, nothing journaled, nothing carried to the next chat —
    /// `None` is the ordinary state, and the trailer then reads its flavour
    /// word as it did before the frames existed.
    run_phase: Option<komet_proto::RunPhase>,
    /// Dedicated cached view: its pulse ticks should not rebuild the transcript.
    working_orb: Entity<crate::loaders::WorkingOrb>,
    /// The chat the live-output watch belongs to (`None` = no watch running).
    activity_chat: Option<String>,
    activity_task: Option<Task<()>>,
    /// The chat the live reasoning belongs to (`None` = no watch running).
    reasoning_chat: Option<String>,
    /// The live reasoning subscription task. Dropped on chat switch, which
    /// cancels the server-side stream like every other watch in this file.
    reasoning_task: Option<Task<()>>,
    /// Per-tool journal detail (issue #10, complement of #31), keyed
    /// `{chatId}/{partId}`: request/response rebuilt from the run journal
    /// via `GetToolDetail`. `Unavailable` renders nothing — the chip falls
    /// back to the summary already displayed.
    journal_details: HashMap<SharedString, JournalDetail>,
    /// Per-compaction recap, keyed `{chatId}/recap/{compactionId}`: the doc
    /// carries the fact, the host's run journal carries the text
    /// (`GetCompactionSummary`). Same lifecycle as `journal_details` —
    /// chat-qualified keys, so a fetched recap stays valid across switches.
    compaction_recaps: HashMap<SharedString, CompactionRecap>,
    /// Last `Todo` list seen while building rows (top-to-bottom): Todo items
    /// ship complete in the doc, so each chip renders the diff against the
    /// previous call instead of the full dump. Reset at the start of every
    /// [`Self::sync`] pass — derivation is deterministic over entry order.
    todo_cursor: Option<Vec<TodoItem>>,
    /// Monotonic fetch order per blob ref: when a tool has BOTH a diff and
    /// an output blob fetched, the chip shows the one requested most
    /// recently (click "Show full output" after a diff → see the output).
    blob_fetch_order: HashMap<SharedString, u64>,
    blob_fetch_counter: u64,
    _observe: Subscription,
}

struct TranscriptContextMenu {
    position: gpui::Point<gpui::Pixels>,
    selected_text: Option<String>,
}

/// Actions from an agent response that require shell-level navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    OpenWorkspaceFile {
        path: String,
        line: Option<u32>,
        /// A side transcript can belong to a different chat than the selected one.
        chat_id: Option<String>,
    },
    /// A spawn chip's badge was clicked: open that subagent's transcript in the
    /// right pane. The chat and host device ride along because a tab is bound to
    /// the journal of the device that ran the agent, not to whichever device is
    /// displayed later.
    OpenSubagent {
        chat_id: SharedString,
        target_device_id: Option<SharedString>,
        spawn: subagent::SubagentSpawn,
    },
    /// A Run chip's « Shell » badge was clicked: open the read-only
    /// « Shell agent » surface. No payload — the panel is a projection of THIS
    /// chat's transcript, and a read-only view has nothing to address.
    OpenAgentShell,
}

impl EventEmitter<TranscriptEvent> for Transcript {}

/// One sidecar blob fetch's lifecycle.
enum BlobFetch {
    Loading(#[allow(dead_code)] Task<()>),
    /// Failed with the affordance re-armed as a retry.
    Failed,
    Ready(Arc<ToolDetail>),
}

/// One compaction recap's lifecycle (the doc carries the fact; only the
/// host's run journal carries the text).
enum CompactionRecap {
    Loading(#[allow(dead_code)] Task<()>),
    /// This device cannot read that journal (a remote host, or a cycle that
    /// predates the journal). The row says so instead of showing nothing.
    Unavailable,
    Ready(Arc<String>),
}

/// One journal-detail fetch's lifecycle (issue #10). Unlike blobs there is
/// no retry affordance: `Unavailable` (host offline, journal absent/rotated,
/// unknown id) is terminal and the chip keeps its existing summary.
enum JournalDetail {
    Loading(#[allow(dead_code)] Task<()>),
    Unavailable,
    Ready {
        request: Arc<ToolDetail>,
        response: Arc<ToolDetail>,
    },
}

/// Whether a journal-detail state renders its own section in an open chip.
/// `Unavailable` (and no fetch yet) render nothing — the chip falls back to
/// the summary already displayed.
#[cfg(test)]
fn journal_section_visible(fetch: Option<&JournalDetail>) -> bool {
    matches!(
        fetch,
        Some(JournalDetail::Loading(_)) | Some(JournalDetail::Ready { .. })
    )
}

/// In-place edit of a sent user prompt (issue #8).
struct PromptEdit {
    row_id: SharedString,
    input: Entity<ComposerInput>,
    _events: Subscription,
}

impl Transcript {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        // FollowMode stays Normal: the tail pin is ours (a per-frame spring),
        // not the list's per-layout hard snap.
        let list = ListState::new(0, ListAlignment::Bottom, px(OVERDRAW_PX));
        let working_orb = cx.new(|_| {
            crate::loaders::WorkingOrb::new(crate::thinking_orbs::OrbState::Working, WORKING_ORB_PX)
        });
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |event: &ListScrollEvent, _window, cx| {
            weak.update(cx, |this: &mut Transcript, cx| {
                this.handle_scroll(event, cx)
            })
            .ok();
        });
        let observe = cx.observe(&state, |this: &mut Self, _, cx| this.sync(cx));
        let mut this = Self {
            state,
            list,
            rows: Vec::new(),
            chat_id: None,
            side: false,
            side_entries: Vec::new(),
            side_watch: None,
            row_cache: HashMap::new(),
            live_parsers: HashMap::new(),
            tree_cache: HashMap::new(),
            folds: HashMap::new(),
            tool_details: HashMap::new(),
            error_details: std::collections::HashSet::new(),
            recaps_open: std::collections::HashSet::new(),
            veils: HashMap::new(),
            veil_baseline: std::collections::HashSet::new(),
            veil_attach_pending: true,
            render_cache: Rc::new(RefCell::new(RenderCache::default())),
            highlights: HighlightStore::default(),
            show_jump_button: false,
            last_scroll_distance: 0.0,
            pinned: true,
            own_turn: None,
            own_turn_kick: false,
            own_turn_scheduled: false,
            own_turn_last_tick: None,
            spring: StickSpring::new(),
            spring_last_tick: None,
            spring_settled_at: None,
            spring_kick: false,
            spring_scheduled: false,
            scroll_glide: None,
            scroll_glide_seq: 0,
            rail_enabled: true,
            rail_pairs: None,
            bottom_clearance: 0.0,
            rail_hover: None,
            hovered_entry: None,
            copied_code: None,
            copied_clear: None,
            copied_prompt: None,
            copied_prompt_clear: None,
            context_menu: crate::popover::Popup::default(),
            context_menu_focus: cx.focus_handle(),
            context_menu_focus_pending: false,
            context_menu_previous_focus: None,
            composer: None,
            prompt_edit: None,
            attachment_preview: None,
            pending_attachment_preview: None,
            attachment_preview_focus_pending: false,
            attachment_preview_focus: cx.focus_handle(),
            attachment_loads: HashMap::new(),
            attachment_retries: HashMap::new(),
            blob_details: HashMap::new(),
            reasoning_active: false,
            tool_progress: HashMap::new(),
            shell_tails: Vec::new(),
            subagent_live: HashMap::new(),
            run_phase: None,
            working_orb,
            activity_chat: None,
            activity_task: None,
            reasoning_chat: None,
            reasoning_task: None,
            journal_details: HashMap::new(),
            compaction_recaps: HashMap::new(),
            todo_cursor: None,
            blob_fetch_order: HashMap::new(),
            blob_fetch_counter: 0,
            _observe: observe,
        };
        this.sync(cx);
        this
    }

    fn workspace_file_handler(&self, cx: &Context<Self>) -> render::WorkspaceFileHandler {
        let transcript = cx.weak_entity();
        let chat_id = self.chat_id.clone();
        Rc::new(move |path, line, cx| {
            let _ = transcript.update(cx, |_this, cx| {
                cx.emit(TranscriptEvent::OpenWorkspaceFile {
                    path,
                    line,
                    chat_id: chat_id.clone(),
                });
                cx.notify();
            });
        })
    }

    /// Wire Edit → Send to the chat composer. The shell calls this once both
    /// entities exist; tests leave it unset (Send is then a no-op).
    pub fn bind_composer(&mut self, composer: WeakEntity<crate::composer::Composer>) {
        self.composer = Some(composer);
    }

    /// Turn this viewer into the right pane's second chat: it follows its own
    /// pinned chat id, never `state.selected_chat`.
    pub fn pin_side_chat(&mut self, cx: &mut Context<Self>) {
        self.side = true;
        cx.notify();
    }

    /// True once the right pane's second chat has been created.
    pub fn has_side_chat(&self) -> bool {
        self.side && self.chat_id.is_some()
    }

    /// Drop the side chat and return to the blank canvas (the Chat card was
    /// clicked again).
    pub fn reset_side_chat(&mut self, cx: &mut Context<Self>) {
        self.side_watch = None;
        self.side_entries.clear();
        self.chat_id = None;
        self.cancel_scroll_glide();
        self.rows.clear();
        self.rail_pairs = None;
        self.list.reset(0);
        self.stop_reasoning();
        self.stop_activity();
        self.sync(cx);
        cx.notify();
    }

    /// A send from the side composer: pin this viewer to the chat, seed the
    /// optimistic echo, and start a doc watch independent of the main chat's
    /// selection. The main transcript and its watch are never touched.
    pub fn attach_side_chat(
        &mut self,
        chat_id: String,
        echoes: Vec<SessionMessageEntry>,
        cx: &mut Context<Self>,
    ) {
        self.side_watch = None;
        self.side_entries = echoes;
        self.chat_id = Some(chat_id.clone());
        self.cancel_scroll_glide();
        self.rows.clear();
        self.rail_pairs = None;
        self.row_cache.clear();
        self.live_parsers.clear();
        self.tree_cache.clear();
        self.folds.clear();
        self.veils.clear();
        self.shell_tails.clear();
        self.list.reset(0);
        self.stop_reasoning();
        self.stop_activity();
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            cx.notify();
            return;
        };
        let weak = cx.weak_entity();
        self.side_watch = Some(cx.spawn(async move |_, cx| {
            let params = serde_json::json!({ "chatId": chat_id });
            let Ok(mut rx) = engine
                .client()
                .subscribe(methods::WATCH_DOC_MESSAGES, params)
                .await
            else {
                return;
            };
            while let Some(value) = rx.recv().await {
                let Ok(frame) = serde_json::from_value::<TranscriptFrame>(value) else {
                    continue;
                };
                let alive = weak.update(cx, |this, cx| {
                    if !this.side || this.chat_id.as_deref() != Some(chat_id.as_str()) {
                        return;
                    }
                    if let Err(err) =
                        komet_doc::apply_transcript_frame(&mut this.side_entries, frame)
                    {
                        tracing::warn!(%chat_id, error = %err, "side chat frame desync");
                        return;
                    }
                    this.sync(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
        self.sync(cx);
        cx.notify();
    }

    fn begin_prompt_edit(
        &mut self,
        row_id: SharedString,
        source: String,
        cx: &mut Context<Self>,
    ) -> gpui::FocusHandle {
        let input = cx.new(|cx| {
            let mut input = ComposerInput::new("", cx);
            input.enable_mentions();
            input.enable_escape_cancel();
            input.set_text(source, cx);
            input
        });
        let events = cx.subscribe(&input, |this, _, event, cx| match event {
            ComposerInputEvent::Submitted => this.submit_prompt_edit(cx),
            ComposerInputEvent::Cancelled => this.cancel_prompt_edit(cx),
            ComposerInputEvent::Edited => cx.notify(),
            _ => {}
        });
        let focus = input.focus_handle(cx);
        self.prompt_edit = Some(PromptEdit {
            row_id,
            input,
            _events: events,
        });
        cx.notify();
        focus
    }

    fn cancel_prompt_edit(&mut self, cx: &mut Context<Self>) {
        self.prompt_edit = None;
        cx.notify();
    }

    fn submit_prompt_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.prompt_edit.take() else {
            return;
        };
        let text = edit.input.read(cx).text().trim().to_string();
        if text.is_empty() {
            self.prompt_edit = Some(edit);
            return;
        }
        if let Some(composer) = self.composer.as_ref() {
            let row_id = edit.row_id.to_string();
            composer
                .update(cx, |composer, cx| composer.submit_edit(row_id, text, cx))
                .ok();
        }
        cx.notify();
    }

    // ---- rail plumbing (rendering lives in crate::rail) ----

    /// Shell-driven width gate: the rail hides below 48rem of container width.
    pub fn set_rail_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.rail_enabled != enabled {
            self.rail_enabled = enabled;
            cx.notify();
        }
    }

    pub(crate) fn rail_enabled(&self) -> bool {
        self.rail_enabled
    }

    /// Shell-driven: the measured height of the bottom chrome stack the
    /// transcript scrolls under. Sub-pixel jitter is ignored so steady-state
    /// frames don't re-notify.
    pub fn set_bottom_clearance(&mut self, height: f32, cx: &mut Context<Self>) {
        if (self.bottom_clearance - height).abs() > 0.5 {
            self.bottom_clearance = height;
            if self.own_turn.is_some() {
                self.remeasure_last_row();
                self.own_turn_kick = true;
            }
            cx.notify();
        }
    }

    pub(crate) fn rail_hover(&self) -> Option<usize> {
        self.rail_hover
    }

    /// Scroll the newest compaction marker into view — the Context popover's
    /// « see in thread » link. The bottom pin is released first: jumping into
    /// history means the user left the tail on purpose.
    pub fn reveal_last_compaction(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self
            .rows
            .iter()
            .rposition(|row| matches!(row.kind, RowKind::Compaction { .. }))
        else {
            return;
        };
        self.pinned = false;
        // Same idiom the in-thread search jump uses: land the marker at the
        // viewport top (an unmeasured item has no center to compute).
        if let Some(bounds) = self.list.bounds_for_item(ix) {
            let vp_top = f32::from(self.list.viewport_bounds().top());
            self.list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(vp_top - f32::from(bounds.top())),
            });
        } else {
            self.list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.0),
            });
        }
        cx.notify();
    }

    pub(crate) fn set_rail_hover(&mut self, hover: Option<usize>) {
        self.rail_hover = hover;
    }

    pub(crate) fn cancel_scroll_glide(&mut self) {
        self.scroll_glide_seq = self.scroll_glide_seq.wrapping_add(1);
        self.scroll_glide = None;
    }

    pub(crate) fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub(crate) fn list_state(&self) -> &ListState {
        &self.list
    }

    pub(crate) fn state_entity(&self) -> &Entity<AppState> {
        &self.state
    }

    /// Give the viewport to navigation without dropping the reservation:
    /// the pad stays, the hold stands down until a restick.
    pub(crate) fn prepare_for_navigation(&mut self) {
        if let Some(anchor) = self.own_turn.as_mut() {
            anchor.held = false;
        }
        self.own_turn_last_tick = None;
        self.pinned = false;
    }

    fn remeasure_last_row(&self) {
        if let Some(last) = self.rows.len().checked_sub(1) {
            self.list.remeasure_items(last..last + 1);
        }
    }

    pub(crate) fn distance_from_bottom(&self) -> f32 {
        let max = f32::from(self.list.max_offset_for_scrollbar().y);
        let cur = f32::from(self.list.scroll_px_offset_for_scrollbar().y);
        (max + cur).max(0.0)
    }

    /// Whether a user scroll should re-engage the bottom pin: inside the 70px
    /// stick band *and* moving toward the bottom. Direction matters — a small
    /// wheel-up notch near the bottom stays inside the band, and re-sticking
    /// on it would snap the view straight back, making the pin unbreakable.
    pub fn should_restick(distance: f32, previous_distance: f32) -> bool {
        distance <= STICK_THRESHOLD_PX && distance < previous_distance
    }

    fn handle_scroll(&mut self, _event: &ListScrollEvent, cx: &mut Context<Self>) {
        // The list invokes this handler ONLY from its wheel/touch input path
        // (programmatic scroll_by/scroll_to never re-enter it), while holding
        // its internal RefCell borrow — reading the ListState back
        // synchronously panics with "already mutably borrowed". Defer to the
        // end of the effect cycle, after the list has released its borrow.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this: &mut Transcript, cx| {
                // Wheel/touch while a runway lives: input owns the viewport,
                // and the BOTTOM PIN must stay out of it entirely. Escaping
                // releases the hold (the reservation stays behind as plain
                // scrollable space); returning toward the bottom re-arms the
                // HOLD, never `pinned` — a restick pin glued the view to the
                // bottom of the reservation pad, where streaming reads as
                // text stuck at the viewport top with the runway never
                // filling (user report; the pad can't resize there either,
                // its anchor being off-screen). macOS trackpad momentum can
                // even release-and-restick within one gesture right after a
                // send, so under the old rules the prompt never landed at
                // the top at all.
                if this.own_turn.is_some() {
                    let distance = this.distance_from_bottom();
                    let previous = this.last_scroll_distance;
                    this.last_scroll_distance = distance;
                    let held = this.own_turn.as_ref().is_some_and(|a| a.held);
                    if distance > previous + 1.0 && distance > AT_BOTTOM_PX {
                        // Input moving away from the bottom breaks the hold.
                        if let Some(anchor) = this.own_turn.as_mut() {
                            anchor.held = false;
                        }
                        this.own_turn_last_tick = None;
                        this.pinned = false;
                        this.spring.reset();
                        this.spring_last_tick = None;
                    } else if !held
                        && (distance <= AT_BOTTOM_PX || Self::should_restick(distance, previous))
                    {
                        // Returning to the bottom returns to the RUNWAY: the
                        // glide re-lands the prompt at its inset.
                        if let Some(anchor) = this.own_turn.as_mut() {
                            anchor.held = true;
                            anchor.positioned = false;
                        }
                        this.own_turn_last_tick = None;
                        this.own_turn_kick = true;
                    } else if held {
                        // Wheel-down while held: the bottom is a HARD STOP.
                        // The pad runs one frame behind a streaming commit,
                        // so the list's own end-clamp can briefly admit
                        // travel into the transient surplus — re-assert the
                        // hold in the same effect cycle, before anything
                        // paints, and the sink never reaches the screen.
                        // (scroll_to is bounds-free, so this also covers the
                        // wheel gluing the offset at the end.)
                        if let Some(ix) = this.own_turn_anchor_ix() {
                            this.list.scroll_to(ListOffset {
                                item_ix: ix,
                                offset_in_item: px(0.0),
                            });
                            this.list.scroll_by(px(-Self::own_send_inset(ix)));
                        }
                        this.last_scroll_distance = this.distance_from_bottom();
                    }
                    let show = distance > SCROLL_BUTTON_THRESHOLD_PX
                        && !this.own_turn.as_ref().is_some_and(|a| a.held);
                    if show != this.show_jump_button {
                        this.show_jump_button = show;
                    }
                    cx.notify();
                    return;
                }
                let distance = this.distance_from_bottom();
                let previous = this.last_scroll_distance;
                this.last_scroll_distance = distance;
                if distance > previous + 1.0 && distance > AT_BOTTOM_PX {
                    // User input moving away from the bottom breaks the pin.
                    // Content growth never lands here — it doesn't fire the
                    // scroll handler (mugen §1e: interrupt from input, not
                    // scrollbar position).
                    this.pinned = false;
                    this.spring.reset();
                    this.spring_last_tick = None;
                } else if distance <= AT_BOTTOM_PX || Self::should_restick(distance, previous) {
                    // Returning toward the bottom inside the 70px band (or
                    // arriving at it) re-engages the pin with a glide.
                    if !this.pinned {
                        this.pinned = true;
                        this.wake_spring();
                    }
                }
                let show = distance > SCROLL_BUTTON_THRESHOLD_PX && !this.pinned;
                if show != this.show_jump_button {
                    this.show_jump_button = show;
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// Reserve the reply's space below a locally-sent prompt — EVERY send,
    /// not just the first (a steer or a post-turn send used to collapse the
    /// previous reservation and drop the messages back down — user report).
    /// [`Self::step_own_turn`] sizes the reservation; the motion is just the
    /// bottom pin: with the pad installed, the spring's glide to the new
    /// bottom lands the prompt at the top. Replacing a still-held previous
    /// anchor collapses its pad into the same glide — one continuous motion.
    pub fn on_own_send(&mut self, chat_id: String, message_id: String, cx: &mut Context<Self>) {
        self.pinned = false;
        self.show_jump_button = false;
        self.spring.reset();
        self.spring_last_tick = None;
        self.spring_settled_at = None;
        self.spring_kick = false;
        self.scroll_glide_seq = self.scroll_glide_seq.wrapping_add(1);
        self.scroll_glide = None;
        // A glued offset re-snaps to the end on EVERY layout — the pad would
        // land and the viewport hard-track its bottom in the same frame,
        // skipping the glide entirely (rig-traced). Pin the offset to a
        // CONCRETE visible item first; the pad then reads as scrollable
        // distance for the glide to cover.
        self.materialize_scroll_anchor();
        self.own_turn = Some(OwnTurnAnchor {
            chat_id,
            message_id: SharedString::from(message_id),
            runway: 0.0,
            held: true,
            positioned: false,
        });
        self.own_turn_last_tick = None;
        self.own_turn_kick = true;
        self.remeasure_last_row();
        cx.notify();
    }

    /// Convert a glued scroll offset (`None`/past-the-end — layout re-snaps
    /// it to the end each frame) into a concrete `{item, offset}` anchored at
    /// the first visible row, which layout holds still.
    fn materialize_scroll_anchor(&mut self) {
        if !self.is_glued() {
            return;
        }
        let vp_top = f32::from(self.list.viewport_bounds().top());
        for ix in 0..self.rows.len() {
            if let Some(bounds) = self.list.bounds_for_item(ix)
                && f32::from(bounds.bottom()) > vp_top + 0.5
            {
                self.list.scroll_to(ListOffset {
                    item_ix: ix,
                    offset_in_item: px(vp_top - f32::from(bounds.top())),
                });
                return;
            }
        }
    }

    /// The held prompt's top offset from the viewport top. Row 0 already
    /// carries the titlebar chrome inside its own box (the first row's
    /// top gap), so the hold adds nothing — adding the inset on top parked
    /// a new chat's first prompt a double-chrome ~66px low (user report).
    fn own_send_inset(anchor_ix: usize) -> f32 {
        if anchor_ix == 0 {
            0.0
        } else {
            OWN_SEND_TOP_INSET_PX
        }
    }

    fn own_turn_anchor_ix(&self) -> Option<usize> {
        let anchor = self.own_turn.as_ref()?;
        self.rows
            .iter()
            .position(|row| row.turn_start && row.entry_id == anchor.message_id)
    }

    /// One post-layout own-turn step: size the reservation pad. Pure layout —
    /// all motion is the ordinary bottom pin (see [`OwnTurnAnchor`]).
    fn step_own_turn(&mut self, cx: &mut Context<Self>) {
        self.own_turn_kick = false;
        // Layout moves the bottom too (pad refinement, streaming growth):
        // refresh the wheel handler's escape baseline every frame so only a
        // WHEEL's own delta registers as user intent. Without this, the pad
        // growing at turn-completion between two wheel events read as
        // "scrolled away" and silently released the hold — the next wheels
        // then sank unopposed deep into the runway blank (rig-traced).
        self.last_scroll_distance = self.distance_from_bottom();
        let Some(anchor_ix) = self.own_turn_anchor_ix() else {
            // The optimistic echo may arrive on the next state notification.
            return;
        };
        let viewport = self.list.viewport_bounds();
        let viewport_height = f32::from(viewport.size.height);
        if viewport_height <= 0.0 {
            self.own_turn_kick = true;
            cx.notify();
            return;
        }
        let Some(last_ix) = self.rows.len().checked_sub(1) else {
            return;
        };
        let base_pad = self.bottom_clearance + Theme::TRANSCRIPT_FADE_BAND + 8.0;
        let inset = Self::own_send_inset(anchor_ix);
        // A glued offset hard-tracks a GROWING end — streamed text visually
        // pushes everything above it up while the runway blank persists
        // below (user report; the glued representation also hides every
        // item's bounds, so the sizing that would consume the runway goes
        // blind). Dissolve it for HELD and RELEASED views alike. The glued
        // sentinel resolves NUMERICALLY to the total content height (a
        // viewport top past the last item), so a small nudge lands in an
        // absurd overscroll that layout's under-fill normalizer re-glues on
        // the very next frame — an invisible wedge loop (rig-traced).
        // Stepping back a FULL viewport from the sentinel is exactly "end
        // at the screen bottom": the same visual position, concrete.
        if self.is_glued() {
            self.list.scroll_by(px(-viewport_height));
        }
        // The slack keeps the held layout scrollable (see the constant) —
        // the reservation deliberately over-fills by this much.
        let usable = viewport_height - inset - base_pad + OWN_SEND_SCROLL_SLACK_PX;
        let current = self.own_turn.as_ref().map_or(0.0, |a| a.runway);

        // A fresh anchor installs a provisional pad BEFORE anything needs
        // bounds: the just-sent rows sit below the fold, unmeasured, and
        // without the pad there is no scroll room to bring them into the
        // measured window (gating the pad on their bounds deadlocked — the
        // clamped scroll kept them unmeasured forever). Sized at FULL
        // `usable` — a deliberate overshoot by the turn's own height, safe
        // under the absolute hold (scroll_to pins the prompt regardless) and
        // REQUIRED for short chats: gpui's bottom-aligned list reports no
        // item bounds while its content is shorter than the viewport
        // (rig-traced: a new session's first send sat ~150px below the
        // inset forever — the old undershot pad left the content short, the
        // bounds-free scroll_to clamped, and the bounds-gated refinement
        // could never rescue it). Overshooting guarantees the scroll room;
        // the surplus sits below the fold until the refinement trues it.
        if current <= 0.0 {
            if let Some(anchor) = self.own_turn.as_mut() {
                anchor.runway = usable.max(0.0);
            }
            self.remeasure_last_row();
            cx.notify();
            return;
        }

        // ---- reservation sizing (skipped while unmeasured: the provisional
        // pad stands; the render gate re-runs this every live frame) --------
        if let (Some(anchor_bounds), Some(last_bounds)) = (
            self.list.bounds_for_item(anchor_ix),
            self.list.bounds_for_item(last_ix),
        ) {
            // Content height of the turn, excluding the pads on the last row.
            let turn_height = f32::from(last_bounds.bottom())
                - f32::from(anchor_bounds.top())
                - current
                - base_pad;
            let target = own_turn_reservation(usable, turn_height);
            // FLOOR: never shrink the pad faster than the viewport allows.
            // The step runs a frame behind content growth, so a wheel that
            // lands inside that window can sink the view toward the stale
            // end; snapping the pad straight to `target` then pulls the end
            // UP THROUGH the viewport (the list clamps instantly — a visible
            // yank, user report "stutter push back"). Shrinking is capped so
            // the end never rises above the current view; deferred surplus
            // burns off as the view moves away from the stop.
            let dist = self.distance_from_bottom();
            let floor = current - (dist - OWN_SEND_SCROLL_SLACK_PX).max(0.0);
            let target = target.max(floor.min(current));
            if target <= 0.5 {
                // The reply has outgrown the reserved space (or the prompt
                // alone overfills it): the pad is ~0, so dropping it is
                // height-neutral. A still-held view hands off to the bottom
                // pin; a released one doesn't move at all.
                let held = self.own_turn.take().is_some_and(|a| a.held);
                self.remeasure_last_row();
                if held {
                    self.engage_pin(cx);
                } else {
                    cx.notify();
                }
                return;
            }
            if (target - current).abs() > 0.5 {
                if let Some(anchor) = self.own_turn.as_mut() {
                    anchor.runway = target;
                }
                // Growth into the reservation shrinks the pad 1:1 — the held
                // layout never moves.
                self.remeasure_last_row();
                cx.notify();
            }
        }

        // ---- entry glide, then absolute hold -------------------------------
        let (held, positioned) = self
            .own_turn
            .as_ref()
            .map_or((false, false), |a| (a.held, a.positioned));
        if !held {
            return;
        }
        if positioned {
            // Landed: re-assert the prompt's position after every layout.
            // scroll_to is absolute and bounds-independent, so neither glue
            // re-snaps, pad-sizing lag, nor a splice's unmeasured flicker can
            // carry the view off the prompt (each broke the spring-held
            // variants of this — rig-traced). ONE-SIDED: only upward drift
            // (view above the hold) is corrected. The scroll slack under the
            // reservation is legal resting space — wheel-down sinks into it
            // and stops hard at the list's own clamp; snapping back up from
            // there made the bottom bounce/stutter on every scroll event
            // (user report). Way-below-slack (impossible short of a bug)
            // still re-asserts.
            let moved = match self.list.bounds_for_item(anchor_ix) {
                Some(b) => {
                    let err = f32::from(b.top()) - (f32::from(viewport.top()) + inset);
                    // The legal rest zone below the hold is the epsilon plus
                    // rounding; anything deeper is a transient-collision sink
                    // and rubber-bands back.
                    !(-(OWN_SEND_SCROLL_SLACK_PX + 2.0)..=0.5).contains(&err)
                }
                // Bounds vanish in the glued representation (dissolved
                // above, so at most for this one frame) and through splice
                // flicker. Near the stop that is dead-band space — no
                // assert (asserting on None here was the bottom bounce);
                // far from it the position is unknowable flicker: re-assert.
                None => self.distance_from_bottom() > OWN_SEND_SCROLL_SLACK_PX + 8.0,
            };
            if moved {
                // Correct with the entry glide's ease, not a snap: the only
                // in-band escapes are one-frame commit transients and splice
                // flicker, and an eased ~200ms return reads as native
                // rubber-banding where an instant re-assert read as stutter
                // (user report). Bounds-less flicker still snaps — there is
                // nothing to ease against.
                match self.list.bounds_for_item(anchor_ix) {
                    Some(b) => {
                        let err = f32::from(b.top()) - (f32::from(viewport.top()) + inset);
                        let now = Instant::now();
                        let frames = match self.own_turn_last_tick {
                            Some(last) => (now.duration_since(last).as_secs_f32() * 1000.0
                                / SPRING_FRAME_MS)
                                .min(SPRING_MAX_CATCHUP_FRAMES),
                            None => 1.0,
                        };
                        self.own_turn_last_tick = Some(now);
                        let ease = 1.0 - OWN_SEND_GLIDE_RETAIN.powf(frames);
                        if err.abs() <= OWN_SEND_GLIDE_SNAP_PX {
                            self.list.scroll_by(px(err));
                            self.own_turn_last_tick = None;
                        } else {
                            self.list.scroll_by(px(err * ease));
                        }
                        self.own_turn_kick = true;
                    }
                    None => {
                        self.list.scroll_to(ListOffset {
                            item_ix: anchor_ix,
                            offset_in_item: px(0.0),
                        });
                        self.list.scroll_by(px(-inset));
                        self.own_turn_last_tick = None;
                    }
                }
                cx.notify();
            } else {
                self.own_turn_last_tick = None;
            }
            return;
        }
        let now = Instant::now();
        let frames = match self.own_turn_last_tick {
            Some(last) => (now.duration_since(last).as_secs_f32() * 1000.0 / SPRING_FRAME_MS)
                .min(SPRING_MAX_CATCHUP_FRAMES),
            None => 1.0,
        };
        self.own_turn_last_tick = Some(now);
        let ease = 1.0 - OWN_SEND_GLIDE_RETAIN.powf(frames);
        // Remaining travel: the anchor's own error once it measures; the
        // bottom distance while it is still below the measured window (the
        // undershot provisional pad guarantees the bottom stops short of the
        // prompt, so this leg can never overshoot it).
        // The two error legs mean DIFFERENT things at zero: on the bounds
        // leg, err 0 is AT the hold (no correction needed); on the bounds-
        // less leg, err is the distance to the pad's bottom — arrival there
        // still needs the absolute snap onto the anchor (the short-chat/
        // glued landing, where bounds never appear). Conflating them once
        // marked entries "positioned" at the pad bottom without ever
        // landing (rig-caught: sends parked deep in blank runway).
        let (err, anchored) = match self.list.bounds_for_item(anchor_ix) {
            Some(bounds) => (
                f32::from(bounds.top()) - (f32::from(viewport.top()) + inset),
                true,
            ),
            None => (self.distance_from_bottom(), false),
        };
        let glide_max = GLIDE_MAX_VIEWPORTS * viewport_height;
        let err = if err > glide_max {
            self.list.scroll_by(px(err - glide_max));
            glide_max
        } else {
            err
        };
        let land = |list: &ListState| {
            list.scroll_to(ListOffset {
                item_ix: anchor_ix,
                offset_in_item: px(0.0),
            });
            list.scroll_by(px(-inset));
        };
        if motion::reduced_motion(cx) {
            land(&self.list);
            if let Some(anchor) = self.own_turn.as_mut() {
                anchor.positioned = true;
            }
            self.own_turn_last_tick = None;
        } else if anchored
            && (-(OWN_SEND_SCROLL_SLACK_PX + 2.0)..=OWN_SEND_GLIDE_SNAP_PX).contains(&err)
        {
            // At the hold — or resting inside the slack under it (a restick
            // that fired at the true bottom): land WITHOUT pulling the view
            // up. Only a still-above position gets the snap.
            if err > 0.5 {
                land(&self.list);
            }
            if let Some(anchor) = self.own_turn.as_mut() {
                anchor.positioned = true;
            }
            self.own_turn_last_tick = None;
        } else if !anchored && err <= OWN_SEND_GLIDE_SNAP_PX {
            // Arrived at the bottom with the anchor still unmeasured: the
            // absolute, bounds-free snap IS the landing.
            land(&self.list);
            if let Some(anchor) = self.own_turn.as_mut() {
                anchor.positioned = true;
            }
            self.own_turn_last_tick = None;
        } else {
            self.list.scroll_by(px(err * ease));
        }
        self.own_turn_kick = true;
        cx.notify();
    }

    /// Whether the transcript is currently pinned to the bottom.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Whether the shell should float the "Scroll to bottom" pill (scrolled
    /// more than [`SCROLL_BUTTON_THRESHOLD_PX`] off the end, unpinned).
    pub fn jump_button_shown(&self) -> bool {
        self.show_jump_button
    }

    /// The scroll-to-bottom pill's click: glide back to the end and re-pin.
    pub fn jump_to_bottom(&mut self, cx: &mut Context<Self>) {
        // With a live runway, "bottom" IS the held position (the reservation
        // makes prompt-at-top and pad-bottom the same place): re-arm the hold
        // and glide back instead of destroying the runway (user spec — only
        // navigating away and back clears it).
        if let Some(anchor) = self.own_turn.as_mut() {
            anchor.held = true;
            anchor.positioned = false;
            self.own_turn_last_tick = None;
            self.own_turn_kick = true;
            self.show_jump_button = false;
            cx.notify();
            return;
        }
        self.engage_pin(cx);
    }

    /// Re-engage the bottom pin with a glide. Long jumps teleport to within
    /// [`GLIDE_MAX_VIEWPORTS`] of the end first (mugen `springToBottom`);
    /// reduced motion snaps.
    fn engage_pin(&mut self, cx: &mut Context<Self>) {
        self.pinned = true;
        self.show_jump_button = false;
        if motion::reduced_motion(cx) {
            self.list.scroll_to_end();
            cx.notify();
            return;
        }
        let viewport = f32::from(self.list.viewport_bounds().size.height);
        let distance = self.distance_from_bottom();
        let glide_max = GLIDE_MAX_VIEWPORTS * viewport;
        if viewport > 0.0 && distance > glide_max {
            self.list.scroll_by(px(distance - glide_max));
        }
        self.wake_spring();
        cx.notify();
    }

    /// Arm the per-frame spring driver — `render` schedules the next frame
    /// while [`Self::spring_should_run`].
    fn wake_spring(&mut self) {
        self.spring_settled_at = None;
        self.spring_kick = true;
    }

    /// Whether the spring loop needs another frame: off the bottom, carrying
    /// residual motion, or inside the post-landing settle grace.
    fn spring_should_run(&self) -> bool {
        self.spring_kick
            || self.distance_from_bottom() > 0.5
            || !self.spring.is_idle()
            || self.spring_settled_at.is_some()
    }

    /// Whether the scroll offset is in a bottom-glued representation (`None`
    /// or anchored past the end) — states where the next layout hard-snaps to
    /// the new end instead of holding a pixel position.
    pub(crate) fn is_glued(&self) -> bool {
        self.list.logical_scroll_top().item_ix >= self.rows.len()
    }

    /// One spring frame: observe target growth, step the stepper, apply the
    /// delta, park after the settle grace. Runs from `window.on_next_frame`,
    /// i.e. after layout — measurements are fresh.
    fn step_spring(&mut self, cx: &mut Context<Self>) {
        self.spring_kick = false;
        if !self.pinned {
            self.spring_last_tick = None;
            return;
        }
        let now = Instant::now();
        let frames = match self.spring_last_tick {
            Some(last) => (now.duration_since(last).as_secs_f32() * 1000.0 / SPRING_FRAME_MS)
                .min(SPRING_MAX_CATCHUP_FRAMES),
            None => 1.0,
        };
        self.spring_last_tick = Some(now);

        let target = f32::from(self.list.max_offset_for_scrollbar().y);
        let mut distance = self.distance_from_bottom();
        // Long jumps (chat switch mid-history, huge pastes) teleport first.
        let viewport = f32::from(self.list.viewport_bounds().size.height);
        let glide_max = GLIDE_MAX_VIEWPORTS * viewport;
        if viewport > 0.0 && distance > glide_max {
            self.list.scroll_by(px(distance - glide_max));
            distance = glide_max;
        }
        let pos = target - distance;
        let next = self.spring.step(pos, target, frames);
        if next > pos {
            self.list.scroll_by(px(next - pos));
        }
        self.last_scroll_distance = (target - next).max(0.0);

        if target - next <= 0.5 {
            let settled = *self.spring_settled_at.get_or_insert(now);
            if now.duration_since(settled) >= Duration::from_millis(SPRING_SETTLE_GRACE_MS)
                && self.spring.is_idle()
            {
                // Park: stop scheduling frames until the next wake.
                self.spring.reset();
                self.spring_last_tick = None;
                self.spring_settled_at = None;
                return;
            }
        } else {
            self.spring_settled_at = None;
        }
        cx.notify();
    }

    /// Rebuild rows from app state; splice minimal ranges into the list.
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.rail_pairs = None;
        // Rows are built from a borrow of the state: this runs on every
        // AppState notify, and cloning the whole transcript here cost
        // O(transcript bytes) each time.
        let state = self.state.clone();
        let s = state.read(cx);
        // The right pane's second chat reads its own pinned copy: taking it out
        // lets `rows_for` keep its mutable cache borrows without cloning the
        // transcript on every frame.
        let side_entries = if self.side {
            std::mem::take(&mut self.side_entries)
        } else {
            Vec::new()
        };
        let entries: &[SessionMessageEntry] = if self.side {
            &side_entries
        } else {
            &s.transcript
        };
        let selected = if self.side {
            self.chat_id.clone()
        } else {
            s.selected_chat.clone()
        };

        let attached = selected != self.chat_id;
        if attached {
            self.cancel_scroll_glide();
            let keep_own_turn = self
                .own_turn
                .as_ref()
                .is_some_and(|anchor| selected.as_deref() == Some(anchor.chat_id.as_str()));
            if !keep_own_turn {
                self.own_turn = None;
                self.own_turn_kick = false;
            }
            self.chat_id = selected;
            self.rows.clear();
            self.row_cache.clear();
            self.live_parsers.clear();
            self.tree_cache.clear();
            self.folds.clear();
            // A chat switch drops the live reasoning watch: its stream
            // belongs to the previous chat (same rule as every watch here —
            // dropping the task cancels the subscription).
            self.stop_reasoning();
            // …and the live tool-output watch with it: its frames are keyed by
            // the previous chat's tool ids.
            self.stop_activity();
            // The shell panel's tails are chat-qualified keys too — a new chat
            // must not inherit the previous one's command output.
            self.shell_tails.clear();
            self.veils.clear();
            self.render_cache.borrow_mut().clear();
            self.highlights.entries.clear();
            self.list.reset(0);
            self.prompt_edit = None;
            // A kept own-turn hold (send-created chat) owns the viewport;
            // otherwise the fresh attach pins to the bottom.
            self.pinned = self.own_turn.is_none();
            self.spring.reset();
            self.spring_last_tick = None;
            self.spring_settled_at = None;
            self.spring_kick = false;
            self.show_jump_button = false;
        }

        let mut new_rows: Vec<Row> = Vec::new();
        // Todo diffs derive from entry order: restart the cursor so every
        // pass computes the same diffs whether rows came from cache or not.
        self.todo_cursor = None;
        for entry in entries {
            new_rows.extend(self.rows_for(entry, false));
        }
        let echoes: &[SessionMessageEntry] = if self.side { &[] } else { s.pending_echoes() };
        for echo in echoes {
            new_rows.extend(self.rows_for(echo, true));
        }
        let has_entries = !entries.is_empty();

        // Text already streamed before this (re)attach is the veil BASELINE:
        // its rows' veils seed instead of fading (render creates them from
        // this set), so only post-switch appends animate. Captured from the
        // first NON-EMPTY transcript after attach — the replay frame — never
        // the attach-time sync, whose transcript is still empty (selection
        // clears it; the doc watch refills it async).
        if attached {
            self.veil_baseline.clear();
            self.veil_attach_pending = true;
        }
        if self.veil_attach_pending && has_entries {
            self.veil_attach_pending = false;
            self.veil_baseline = new_rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::LiveMarkdown { .. }))
                .map(|r| r.id.clone())
                .collect();
        }

        // Veils live exactly as long as their live row — drop them on the
        // live→complete flip (any mid-fade chunk snaps to full, matching the
        // row's version splice).
        self.veils.retain(|id, _| {
            new_rows
                .iter()
                .any(|r| &r.id == id && matches!(r.kind, RowKind::LiveMarkdown { .. }))
        });
        self.veil_baseline.retain(|id| {
            new_rows
                .iter()
                .any(|r| &r.id == id && matches!(r.kind, RowKind::LiveMarkdown { .. }))
        });

        let was_empty = self.rows.is_empty();
        let old_last = self.rows.len().checked_sub(1);
        match diff_rows(&self.rows, &new_rows) {
            None => {
                self.rows = new_rows;
                if self.side {
                    self.side_entries = side_entries;
                }
                self.refresh_protected_attachments(cx);
                return;
            }
            Some((old_range, count)) => {
                let rows_removed = old_range.len() > count;
                // Any replaced row's cached flatten results are stale — and
                // because live replies splice only the rows whose content hash
                // changed (the tail), this is O(changed rows) per commit, never
                // O(reply).
                for row in &self.rows[old_range.clone()] {
                    self.render_cache.borrow_mut().invalidate_row(&row.id);
                }
                if rows_removed {
                    // A transcript shrink (deleted entry or removed markdown
                    // blocks) also drops projections that are no longer
                    // reachable from the visible rows. Keep this off the
                    // streaming path: there, the completed-entry caches are
                    // intentionally retained to avoid reparsing history on
                    // every doc delta.
                    let active_entries: std::collections::HashSet<String> = new_rows
                        .iter()
                        .map(|row| row.entry_id.to_string())
                        .collect();
                    self.row_cache
                        .retain(|entry_id, _| active_entries.contains(entry_id));

                    let active_rows: std::collections::HashSet<SharedString> =
                        new_rows.iter().map(|row| row.id.clone()).collect();
                    self.highlights
                        .entries
                        .retain(|(row_id, _), _| active_rows.contains(row_id));

                    let active_markdown_parts: std::collections::HashSet<String> = new_rows
                        .iter()
                        .filter(|row| {
                            matches!(
                                row.kind,
                                RowKind::Markdown { .. } | RowKind::LiveMarkdown { .. }
                            )
                        })
                        .filter_map(|row| row.id.rsplit_once('.').map(|(key, _)| key.to_string()))
                        .collect();
                    self.tree_cache
                        .retain(|key, _| active_markdown_parts.contains(key));
                    self.live_parsers
                        .retain(|key, _| active_markdown_parts.contains(key));
                }
                if old_range.len() == count {
                    // In-place content change, same row count — notably the
                    // live→complete flip, where EVERY row of the streamed
                    // message changes version (streaming bit, tool auto_open,
                    // timestamp bit) with identical ids. `splice` would reset
                    // those items to hint-less Unmeasured (heights read 0
                    // until the next paint) and, when the viewport-top item is
                    // inside the range, clobber the scroll anchor to the range
                    // start — the end-of-turn up/down jump the spring then has
                    // to walk back. `remeasure_items` keeps old sizes as hints
                    // and holds the anchor across the remeasure.
                    self.list.remeasure_items(old_range);
                } else {
                    self.list.splice(old_range, count);
                }
            }
        }
        self.rows = new_rows;
        if self.side {
            self.side_entries = side_entries;
        }
        // Live output is keyed by tool part id: a tool that resolved (or left
        // the transcript with a segment reset) must not keep its stream alive
        // in the map — the chip that would show it is gone.
        if !self.tool_progress.is_empty() {
            let running: std::collections::HashSet<SharedString> = self
                .rows
                .iter()
                .filter_map(|row| match &row.kind {
                    RowKind::ToolGroup { tools, .. } => Some(
                        tools
                            .iter()
                            .filter(|tool| !tool.resolved)
                            .map(|tool| tool.part_id.clone()),
                    ),
                    _ => None,
                })
                .flatten()
                .collect();
            self.tool_progress.retain(|id, _| running.contains(id));
        }
        // A spawn chip is the exception: its own tool call resolves while the
        // child keeps working, so its live counters are keyed on the lifecycle
        // the doc carries, not on `resolved`.
        if !self.subagent_live.is_empty() {
            let spawning: std::collections::HashSet<SharedString> = self
                .rows
                .iter()
                .filter_map(|row| match &row.kind {
                    RowKind::ToolGroup { tools, .. } => Some(
                        tools
                            .iter()
                            .filter(|tool| tool.subagent_status.is_some())
                            .map(|tool| tool.part_id.clone()),
                    ),
                    _ => None,
                })
                .flatten()
                .collect();
            self.subagent_live.retain(|id, _| spawning.contains(id));
        }
        self.refresh_protected_attachments(cx);
        if self.own_turn.is_some() {
            // Appending a reply moves the runway from the previous last row to
            // the new one. Both measurements must be invalidated because the
            // row diff itself only knows that rows were appended at the tail.
            if let Some(old_last) = old_last.filter(|&ix| ix < self.rows.len()) {
                self.list.remeasure_items(old_last..old_last + 1);
            }
            self.remeasure_last_row();
            self.own_turn_kick = true;
        }
        if self.pinned {
            if motion::reduced_motion(cx) || was_empty {
                // First fill (chat open) lands at the bottom instantly
                // (mugen initialScroll:'bottom'); reduced motion always snaps.
                self.list.scroll_to_end();
            } else if self.is_glued() {
                // A glued offset (`None` / anchored past the end) makes the
                // upcoming layout hard-snap to the new end — the per-commit
                // stutter. Materialize a pixel anchor a hair above the bottom
                // so layout holds position and the spring glides the growth.
                self.list.scroll_by(px(-0.75));
            }
            self.spring_kick = true;
        }
        // Live reasoning watch follows the selected chat's Working state:
        // starts it mid-turn, clears it at Done, never subscribes otherwise.
        self.maybe_start_reasoning(cx);
        // Same lifecycle for the live tool-output watch (Task 7).
        self.maybe_start_activity(cx);
        cx.notify();
    }

    /// Cached row build for one entry (streaming entries bypass the cache).
    fn rows_for(&mut self, entry: &SessionMessageEntry, pending: bool) -> Vec<Row> {
        let streaming = entry.status == Some(MessageStatus::Streaming);
        let fingerprint = entry_fingerprint(entry, pending);
        if !streaming
            && let Some(cached) = self.row_cache.get(&entry.id)
            && cached.fingerprint == fingerprint
        {
            let mut rows = cached.rows.clone();
            self.apply_todo_diffs(&mut rows);
            return rows;
        }

        let live_parsers = &mut self.live_parsers;
        let tree_cache = &mut self.tree_cache;
        let mut parse = |key: &str, text: &str| -> Arc<BlockTree> {
            // Render-cache invalidation rides on the row diff in `sync` (only
            // rows whose content hash changed are spliced — the reparsed tail).
            parse_for_row(streaming, key, text, live_parsers, tree_cache).0
        };
        let mut rows = rows_for_entry(entry, pending, &mut parse);

        if !streaming {
            self.row_cache.insert(
                entry.id.clone(),
                CachedRows {
                    fingerprint,
                    rows: rows.clone(),
                },
            );
        }
        self.apply_todo_diffs(&mut rows);
        rows
    }

    /// Replace each Todo chip's full-list invocation with the diff against
    /// the previous Todo call (Cursor-style live checklist instead of a
    /// repeated dump). Todo items ship complete in the doc, so no fetch is
    /// needed — pure derivation over row order. An empty diff clears the
    /// invocation, collapsing the chip back to its one-line summary.
    fn apply_todo_diffs(&mut self, rows: &mut [Row]) {
        for row in rows.iter_mut() {
            let RowKind::ToolGroup { tools, .. } = &mut row.kind else {
                continue;
            };
            if !tools
                .iter()
                .any(|t| matches!(t.call, ToolCall::Todo { .. }))
            {
                continue;
            }
            let tools_mut = Arc::make_mut(tools);
            for tool in tools_mut.iter_mut() {
                let ToolCall::Todo { items } = &tool.call else {
                    continue;
                };
                let diff = komet_proto::view::diff_todos(self.todo_cursor.as_deref(), items);
                tool.invocation = todo_diff_detail(&diff).map(Arc::new);
                // The harness output for todos is the same list as raw JSON —
                // the diff above replaces it, so it never renders as a dump.
                tool.detail = None;
                self.todo_cursor = Some(items.clone());
            }
        }
    }

    /// Fetch a sidecar blob (full tool output or diff) and build its upgraded
    /// [`ToolDetail`] once, off the render path. Re-entry while Loading/Ready
    /// is a no-op; Failed re-arms as a retry (the affordance label says so).
    fn spawn_blob_fetch(&mut self, blob_ref: SharedString, cx: &mut Context<Self>) {
        // Rank BEFORE the already-fetched guard: clicking a Ready ref is the
        // "show me this one again" toggle (recency bump + repaint, no
        // re-fetch) — with both a diff and an output fetched, the two
        // affordances must be able to trade places forever.
        self.blob_fetch_counter += 1;
        self.blob_fetch_order
            .insert(blob_ref.clone(), self.blob_fetch_counter);
        match self.blob_details.get(&blob_ref) {
            Some(BlobFetch::Ready(_)) => {
                cx.notify();
                return;
            }
            Some(BlobFetch::Loading(_)) => return,
            Some(BlobFetch::Failed) | None => {}
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let is_diff = blob_ref.ends_with(".diff");
        let ref_key = blob_ref.clone();
        let task = cx.spawn(async move |this, cx| {
            let reply = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                komet_rpc::methods::FETCH_TOOL_BLOB,
                serde_json::json!({ "blobRef": ref_key.as_ref() }),
                Duration::from_secs(20),
            )
            .await;
            let fetched = match reply {
                Ok(value) => {
                    let text = value
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or_default();
                    blob_detail(text, is_diff)
                        .map(|d| BlobFetch::Ready(Arc::new(d)))
                        .unwrap_or(BlobFetch::Failed)
                }
                Err(_) => BlobFetch::Failed,
            };
            this.update(cx, |this, cx| {
                this.blob_details.insert(ref_key, fetched);
                cx.notify();
            })
            .ok();
        });
        self.blob_details.insert(blob_ref, BlobFetch::Loading(task));
    }

    /// Journal key for a tool part: chat-qualified like blob refs, so entries
    /// never collide across chats.
    fn journal_key(chat_id: &str, part_id: &str) -> SharedString {
        SharedString::from(format!("{chat_id}/{part_id}"))
    }

    /// Fetch a tool's request/response from the run journal (`GetToolDetail`,
    /// issue #10) and cache it as render-ready [`ToolDetail`] blocks.
    /// Re-entry while Loading/Ready is a no-op; `Unavailable` is terminal —
    /// the chip keeps its existing summary (no retry affordance).
    fn spawn_journal_fetch(&mut self, chat_id: String, part_id: String, cx: &mut Context<Self>) {
        let key = Self::journal_key(&chat_id, &part_id);
        match self.journal_details.get(&key) {
            Some(JournalDetail::Ready { .. })
            | Some(JournalDetail::Loading(_))
            | Some(JournalDetail::Unavailable) => return,
            None => {}
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = {
            let state = self.state.read(cx);
            state
                .selected_chat_row()
                .and_then(|chat| state.rpc_target_for_device(&chat.device_id))
        };
        let fetch_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let mut payload = serde_json::json!({ "chatId": chat_id, "partId": part_id });
            if let Some(target) = target
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert(
                    "targetDeviceId".to_string(),
                    serde_json::Value::String(target),
                );
            }
            let reply = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                komet_rpc::methods::GET_TOOL_DETAIL,
                payload,
                Duration::from_secs(20),
            )
            .await;
            let fetched: Option<JournalDetail> = match reply {
                Ok(value) if value.get("status").and_then(|s| s.as_str()) == Some("ok") => {
                    let request = value
                        .get("request")
                        .and_then(|r| r.as_str())
                        .unwrap_or("(unknown call)");
                    let response = value.get("response").and_then(|r| r.as_str()).unwrap_or("");
                    Some(JournalDetail::Ready {
                        request: Arc::new(output_lines(request, 1)),
                        response: Arc::new(output_lines(response, OUTPUT_DETAIL_MAX_LINES)),
                    })
                }
                // Successful reply with non-ok status (e.g. unavailable):
                // terminal, no retry.
                Ok(_) => Some(JournalDetail::Unavailable),
                // Transport error / timeout: don't cache — drop the entry so
                // the next expand retries.
                Err(_) => None,
            };
            this.update(cx, |this, cx| {
                match fetched {
                    Some(detail) => {
                        this.journal_details.insert(fetch_key, detail);
                    }
                    None => {
                        this.journal_details.remove(&fetch_key);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.journal_details
            .insert(key, JournalDetail::Loading(task));
    }

    /// Fetch one compaction's recap from the run journal
    /// (`GetCompactionSummary`). The doc deliberately carries the fact —
    /// byte size, journal presence — and not the text, so the host's journal
    /// is the only source, and a viewer that cannot reach it gets the typed
    /// `Unavailable` rather than an empty summary. Re-entry while
    /// Loading/Ready/Unavailable is a no-op; a transport error is not cached,
    /// so the next expand retries.
    fn spawn_recap_fetch(
        &mut self,
        chat_id: String,
        compaction_id: String,
        cx: &mut Context<Self>,
    ) {
        let key = Self::recap_key(&chat_id, &compaction_id);
        if self.compaction_recaps.contains_key(&key) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = {
            let state = self.state.read(cx);
            state
                .selected_chat_row()
                .and_then(|chat| state.rpc_target_for_device(&chat.device_id))
        };
        let fetch_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let mut payload =
                serde_json::json!({ "chatId": chat_id, "compactionId": compaction_id });
            if let Some(target) = target
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert(
                    "targetDeviceId".to_string(),
                    serde_json::Value::String(target),
                );
            }
            let reply = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                komet_rpc::methods::GET_COMPACTION_SUMMARY,
                payload,
                Duration::from_secs(20),
            )
            .await;
            let fetched = match reply {
                Ok(value) if value.get("status").and_then(|s| s.as_str()) == Some("ok") => {
                    let text = value
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or_default();
                    Some(CompactionRecap::Ready(Arc::new(text.to_owned())))
                }
                // The host answered "nothing here": terminal, no retry.
                Ok(_) => Some(CompactionRecap::Unavailable),
                Err(_) => None,
            };
            this.update(cx, |this, cx| {
                match fetched {
                    Some(recap) => {
                        this.compaction_recaps.insert(fetch_key, recap);
                    }
                    None => {
                        this.compaction_recaps.remove(&fetch_key);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.compaction_recaps
            .insert(key, CompactionRecap::Loading(task));
    }

    /// Recap key: chat-qualified, and namespace-tagged so a compaction id can
    /// never collide with a tool part id in a cache.
    fn recap_key(chat_id: &str, compaction_id: &str) -> SharedString {
        SharedString::from(format!("{chat_id}/recap/{compaction_id}"))
    }

    /// Drop the live reasoning subscription and clear its text (chat switch,
    /// end of turn, unmount-equivalent paths). Render-local like `folds`.
    fn stop_reasoning(&mut self) {
        self.reasoning_task = None;
        self.reasoning_chat = None;
        self.reasoning_active = false;
    }

    /// Start the live reasoning watch (issue #31) when the selected chat is
    /// Working and no watch runs for it; clear the text when the turn ended.
    /// Called from [`Self::sync`]: guarded so a frame never restarts a live
    /// watch, and never subscribes for a finished chat.
    fn maybe_start_reasoning(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self.chat_id.clone() else {
            if self.reasoning_active || self.reasoning_task.is_some() {
                self.stop_reasoning();
            }
            return;
        };
        let working = self
            .state
            .read(cx)
            .indicator_for(&chat_id, chrono::Utc::now())
            == crate::state::Indicator::Working;
        if !working {
            if self.reasoning_active || self.reasoning_task.is_some() {
                self.stop_reasoning();
                cx.notify();
            }
            return;
        }
        if self.reasoning_chat.as_deref() == Some(chat_id.as_str()) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = {
            let state = self.state.read(cx);
            state
                .selected_chat_row()
                .and_then(|chat| state.rpc_target_for_device(&chat.device_id))
        };
        self.reasoning_task = None;
        self.reasoning_chat = Some(chat_id.clone());
        self.reasoning_active = false;
        let task = cx.spawn(async move |this, cx| {
            const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
            loop {
                let mut payload = serde_json::json!({ "chatId": chat_id });
                if let Some(target) = target.clone()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert(
                        "targetDeviceId".to_string(),
                        serde_json::Value::String(target),
                    );
                }
                let mut rx = match engine
                    .client()
                    .subscribe(komet_rpc::methods::WATCH_REASONING, payload)
                    .await
                {
                    Ok(rx) => rx,
                    Err(_) => {
                        cx.background_executor().timer(RETRY_DELAY).await;
                        let alive = this
                            .update(cx, |this, _| {
                                this.reasoning_chat.as_deref() == Some(chat_id.as_str())
                            })
                            .unwrap_or(false);
                        if !alive {
                            return;
                        }
                        continue;
                    }
                };
                while let Some(value) = rx.recv().await {
                    let alive = this
                        .update(cx, |this, cx| {
                            if this.reasoning_chat.as_deref() != Some(chat_id.as_str()) {
                                return false;
                            }
                            if value
                                .get("text")
                                .and_then(|text| text.as_str())
                                .is_some_and(|text| !text.is_empty())
                            {
                                this.reasoning_active = true;
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !alive {
                        return;
                    }
                }
                // Stream ended: the turn is Done (the server closes the
                // stream there) — clear the block and stop, no resubscribe.
                let cleared = this
                    .update(cx, |this, cx| {
                        if this.reasoning_chat.as_deref() == Some(chat_id.as_str()) {
                            this.stop_reasoning();
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !cleared {
                    return;
                }
                return;
            }
        });
        self.reasoning_task = Some(task);
    }

    /// The device that ran the selected chat, when it is not this machine: the
    /// `targetDeviceId` every live watch sends so the host answers from its own
    /// journal. `None` for a local chat (and for a new-chat canvas).
    fn remote_host(&self, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        state
            .selected_chat_row()
            .and_then(|chat| state.rpc_target_for_device(&chat.device_id))
    }

    /// The agent's own shell commands, for the read-only "Shell agent" panel:
    /// the doc's `Exec` chips in transcript order, each with the output tail
    /// the harness exposed. Render-time derivation — this view holds no state,
    /// owns no PTY, and offers no way to type into anything.
    pub fn agent_shell_log(&self) -> Vec<AgentShellEntry> {
        agent_shell_entries(&self.rows, &self.shell_tails)
    }

    /// Spawn chips for the composer's subagents popup, tagged with the chat's
    /// own device so a row opens the right feed.
    pub fn subagent_rows(&self, cx: &App) -> Vec<SubagentRowData> {
        self.subagent_rows_with(cx, subagent_row_data)
    }

    /// Every subagent row, uncapped and in doc order (Overview + sidebar tree).
    pub fn subagent_rows_all(&self, cx: &App) -> Vec<SubagentRowData> {
        self.subagent_rows_with(cx, subagent_row_data_all)
    }

    fn subagent_rows_with(
        &self,
        cx: &App,
        collect: fn(&[Row], &HashMap<SharedString, SubagentLive>) -> Vec<SubagentRowData>,
    ) -> Vec<SubagentRowData> {
        let target = self.remote_host(cx).map(SharedString::from);
        collect(&self.rows, &self.subagent_live)
            .into_iter()
            .map(|mut row| {
                row.target_device_id = target.clone();
                row
            })
            .collect()
    }

    /// Drop the live tool-output watch and clear its buffers. Render-local
    /// like `folds`: nothing here is ever written to the doc.
    fn stop_activity(&mut self) {
        self.activity_task = None;
        self.activity_chat = None;
        self.tool_progress.clear();
        self.subagent_live.clear();
        self.run_phase = None;
    }

    /// Start the live tool-output watch (transparency plan Task 7) while the
    /// selected chat has a run going; clear it when the turn ends. Mirrors
    /// [`Self::maybe_start_reasoning`], with a bounded retry budget: an older
    /// engine on the other end of a relay simply has no `WatchActivity`
    /// method, and a permanently re-subscribing loop would be pure churn.
    fn maybe_start_activity(&mut self, cx: &mut Context<Self>) {
        const RETRY_BUDGET: u32 = 3;
        let Some(chat_id) = self.chat_id.clone() else {
            if self.activity_task.is_some() {
                self.stop_activity();
            }
            return;
        };
        let live = matches!(
            self.state
                .read(cx)
                .indicator_for(&chat_id, chrono::Utc::now()),
            crate::state::Indicator::Working | crate::state::Indicator::AwaitingInput
        );
        if !live {
            if self.activity_task.is_some()
                || !self.tool_progress.is_empty()
                || !self.subagent_live.is_empty()
            {
                self.stop_activity();
                cx.notify();
            }
            return;
        }
        if self.activity_chat.as_deref() == Some(chat_id.as_str()) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let target = self.remote_host(cx);
        self.activity_task = None;
        self.activity_chat = Some(chat_id.clone());
        self.tool_progress.clear();
        self.subagent_live.clear();
        self.run_phase = None;
        let task = cx.spawn(async move |this, cx| {
            const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
            let mut retries = 0u32;
            loop {
                let mut payload = serde_json::json!({ "chatId": chat_id });
                if let Some(target) = target.clone()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert(
                        "targetDeviceId".to_string(),
                        serde_json::Value::String(target),
                    );
                }
                let mut rx = match engine
                    .client()
                    .subscribe(komet_rpc::methods::WATCH_ACTIVITY, payload)
                    .await
                {
                    Ok(rx) => rx,
                    Err(_) if retries < RETRY_BUDGET => {
                        retries += 1;
                        cx.background_executor().timer(RETRY_DELAY).await;
                        let alive = this
                            .update(cx, |this, _| {
                                this.activity_chat.as_deref() == Some(chat_id.as_str())
                            })
                            .unwrap_or(false);
                        if !alive {
                            return;
                        }
                        continue;
                    }
                    Err(_) => return,
                };
                while let Some(value) = rx.recv().await {
                    let alive = this
                        .update(cx, |this, cx| {
                            if this.activity_chat.as_deref() != Some(chat_id.as_str()) {
                                return false;
                            }
                            // Frames are kind-tagged (transparency plan Task 4).
                            // An untagged frame is an older engine's tool-output
                            // frame, which is exactly what this branch did
                            // before the tag existed — so the tag is additive on
                            // the wire and here.
                            match value.get("kind").and_then(|v| v.as_str()) {
                                Some("subagentStatus") => {
                                    let parent =
                                        value.get("parentToolUseId").and_then(|v| v.as_str());
                                    if let Some(parent) = parent
                                        && let Some(frame) =
                                            SubagentLive::from_frame(&value, parent)
                                    {
                                        this.subagent_live.insert(parent.into(), frame);
                                        cx.notify();
                                    }
                                }
                                // A boundary's live sizes: the context line owns
                                // that story (and the recap is an explicit fetch),
                                // so the transcript keeps its hands off.
                                Some("compaction") => {}
                                // The phase the user is waiting on. Broadcast
                                // only, never replayed: a frame that does not
                                // parse is ignored, and the trailer falls back
                                // to its flavour word — never to a blank.
                                Some("runPhase") => {
                                    if let Some(phase) = value.get("phase").and_then(|p| {
                                        serde_json::from_value::<komet_proto::RunPhase>(p.clone())
                                            .ok()
                                    }) {
                                        this.run_phase = Some(phase);
                                        cx.notify();
                                    }
                                }
                                _ => {
                                    let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                    let text =
                                        value.get("text").and_then(|t| t.as_str()).unwrap_or("");
                                    if !id.is_empty() && !text.is_empty() {
                                        // Coalesced frames are tail snapshots: replace.
                                        this.tool_progress.insert(id.into(), text.into());
                                        // …and keep a copy the resolved chip no
                                        // longer needs but the read-only shell
                                        // panel does.
                                        remember_shell_tail(
                                            &mut this.shell_tails,
                                            id,
                                            text,
                                            SHELL_TAIL_CAP,
                                        );
                                        cx.notify();
                                    }
                                }
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !alive {
                        return;
                    }
                }
                // The engine closes the stream at Done; live output is
                // ephemeral, so the buffers leave with it.
                let _ = this.update(cx, |this, cx| {
                    if this.activity_chat.as_deref() == Some(chat_id.as_str()) {
                        this.stop_activity();
                        cx.notify();
                    }
                });
                return;
            }
        });
        self.activity_task = Some(task);
    }

    fn toggle_fold(&mut self, row_id: SharedString, open_height: f32) {
        let entry = self.folds.entry(row_id).or_default();
        let currently_open = entry.open.unwrap_or(false);
        entry.from = if currently_open { open_height } else { 0.0 };
        entry.open = Some(!currently_open);
        entry.epoch += 1;
        entry.toggled_at = Some(Instant::now());
    }

    // ---- attachment read-back (user-attachments.tsx + transcript cache) ----

    /// Shield the open transcript's attachments from image-cache eviction —
    /// rebuilt on every row sync so a chat switch swaps the set. Without it,
    /// budget pressure evicted thumbnails still on screen (the list caches
    /// rendered rows, so a visible image's LRU tick goes stale).
    fn refresh_protected_attachments(&self, cx: &Context<Self>) {
        let devices = self.attachment_device_ids(cx);
        let mut keys = std::collections::HashSet::new();
        for row in &self.rows {
            if let RowKind::User { attachments, .. } = &row.kind {
                for att in attachments.iter() {
                    for dev in &devices {
                        keys.insert((dev.clone(), att.path.clone()));
                    }
                }
            }
        }
        crate::attachments::protect_attachments(keys);
    }

    /// Devices that may own a user message's attachment files: the chat's host
    /// device (uploads targeted it) plus this device (komet's
    /// `uniqueIds([attachmentDeviceId, m.device_id])`).
    fn attachment_device_ids(&self, cx: &Context<Self>) -> Vec<String> {
        let state = self.state.read(cx);
        let mut ids = Vec::new();
        let chat = self
            .chat_id
            .as_deref()
            .and_then(|chat_id| state.chats.iter().find(|chat| chat.id == chat_id))
            .or_else(|| state.selected_chat_row());
        if let Some(chat) = chat {
            ids.push(chat.device_id.clone());
        }
        if let Some(local) = state.local_device_id.clone()
            && !ids.contains(&local)
        {
            ids.push(local);
        }
        ids
    }

    /// Effective load state for one attachment across its candidate devices:
    /// first Loaded source wins; otherwise loads are (re)claimed and the
    /// snapshot degrades Loading → Error with a scheduled retry wake-up.
    fn attachment_state(
        &mut self,
        device_ids: &[String],
        path: &str,
        cx: &mut Context<Self>,
    ) -> crate::attachments::AttachmentSnapshot {
        use crate::attachments::{AttachmentSnapshot, attachment_snapshot, begin_load};
        for dev in device_ids {
            if let AttachmentSnapshot::Loaded(image) = attachment_snapshot(dev, path) {
                return AttachmentSnapshot::Loaded(image);
            }
        }
        let mut any_loading = false;
        let mut min_retry: Option<Duration> = None;
        for dev in device_ids {
            if begin_load(dev, path) {
                self.spawn_attachment_load(dev.clone(), path.to_string(), cx);
            }
            match attachment_snapshot(dev, path) {
                AttachmentSnapshot::Loaded(image) => return AttachmentSnapshot::Loaded(image),
                AttachmentSnapshot::Loading => any_loading = true,
                AttachmentSnapshot::Error { retry_in } => {
                    min_retry = Some(min_retry.map_or(retry_in, |m| m.min(retry_in)));
                }
            }
        }
        if any_loading {
            return AttachmentSnapshot::Loading;
        }
        match min_retry {
            Some(retry_in) => {
                if let Some(dev) = device_ids.first() {
                    self.schedule_attachment_retry((dev.clone(), path.to_string()), retry_in, cx);
                }
                AttachmentSnapshot::Error { retry_in }
            }
            // No candidate devices at all — the "unavailable" thumb, no retry.
            None => AttachmentSnapshot::Error {
                retry_in: Duration::MAX,
            },
        }
    }

    fn spawn_attachment_load(&mut self, device_id: String, path: String, cx: &mut Context<Self>) {
        use crate::attachments::{read_attachment_image, store_error, store_loaded};
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            store_error(&device_id, &path);
            return;
        };
        // Relay-forward only for a genuinely remote owner; the local engine's
        // files are served directly.
        let target = self.state.read(cx).rpc_target_for_device(&device_id);
        let key = (device_id.clone(), path.clone());
        let task = cx.spawn(async move |this, cx| {
            match read_attachment_image(&engine, cx.background_executor(), target.as_deref(), &path)
                .await
            {
                Some(loaded) => store_loaded(&device_id, &path, loaded.name.into(), loaded.image),
                None => store_error(&device_id, &path),
            }
            this.update(cx, |transcript, cx| {
                transcript
                    .attachment_loads
                    .remove(&(device_id.clone(), path.clone()));
                if transcript.pending_attachment_preview.as_deref() == Some(path.as_str())
                    && let crate::attachments::AttachmentSnapshot::Loaded(image) =
                        crate::attachments::attachment_snapshot(&device_id, &path)
                {
                    transcript.attachment_preview = Some(crate::attachments::PreviewImage {
                        name: image.name,
                        image: image.image,
                    });
                    transcript.pending_attachment_preview = None;
                    transcript.attachment_preview_focus_pending = true;
                }
                cx.notify();
            })
            .ok();
        });
        self.attachment_loads.insert(key, task);
    }

    fn open_attachment_preview(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_image_attachment(path) {
            return;
        }

        let devices = self.attachment_device_ids(cx);
        match self.attachment_state(&devices, path, cx) {
            crate::attachments::AttachmentSnapshot::Loaded(image) => {
                self.attachment_preview = Some(crate::attachments::PreviewImage {
                    name: image.name,
                    image: image.image,
                });
                self.pending_attachment_preview = None;
                window.focus(&self.attachment_preview_focus, cx);
            }
            crate::attachments::AttachmentSnapshot::Loading => {
                self.pending_attachment_preview = Some(path.to_string());
            }
            crate::attachments::AttachmentSnapshot::Error { retry_in }
                if retry_in != Duration::MAX =>
            {
                self.pending_attachment_preview = Some(path.to_string());
            }
            crate::attachments::AttachmentSnapshot::Error { .. } => {}
        }
        cx.notify();
    }

    fn has_image_attachment(&self, path: &str) -> bool {
        self.rows.iter().any(|row| {
            matches!(
                &row.kind,
                RowKind::User { attachments, .. }
                    if attachments.iter().any(|attachment| {
                        attachment.is_image && attachment.path == path
                    })
            )
        })
    }

    /// One wake-up per errored source: after the backoff elapses, a notify
    /// re-renders the thumb, whose `begin_load` then claims the retry.
    fn schedule_attachment_retry(
        &mut self,
        key: (String, String),
        delay: Duration,
        cx: &mut Context<Self>,
    ) {
        if delay == Duration::MAX || self.attachment_retries.contains_key(&key) {
            return;
        }
        let wake = key.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(delay + Duration::from_millis(60))
                .await;
            this.update(cx, |transcript, cx| {
                transcript.attachment_retries.remove(&wake);
                cx.notify();
            })
            .ok();
        });
        self.attachment_retries.insert(key, task);
    }

    /// The right-aligned thumbnail strip above a user bubble.
    fn render_user_attachments(
        &mut self,
        row_id: &SharedString,
        atts: &[crate::attachments::UserAttachment],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::attachments::AttachmentSnapshot;
        let device_ids = self.attachment_device_ids(cx);
        let mut strip = div()
            .w_full()
            .h(px(ATT_STRIP_H))
            .flex()
            .flex_row()
            .justify_end()
            .items_start()
            .gap(px(8.0))
            .overflow_hidden()
            .px(px(4.0))
            .pt(px(4.0));
        for (aix, att) in atts.iter().enumerate() {
            let sending = att.path.starts_with("pending://") || att.path.starts_with("pending/");
            let uploading = sending
                .then(|| self.state.read(cx).upload_progress_percent())
                .flatten();
            let frame = div()
                .flex_none()
                .w(px(if att.is_image { ATT_THUMB_W } else { 132.0 }))
                .h(px(ATT_THUMB_H))
                .rounded(px(8.0))
                .overflow_hidden();
            let thumb: AnyElement = if !att.is_image {
                let (att_icon, att_tint) = crate::icons::file_icon_for_path(&att.name);
                frame
                    .border_1()
                    .border_color(crate::theme::hairline(0.10))
                    .bg(crate::theme::ink(0.035))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .child(
                        crate::icons::icon(att_icon)
                            .size(px(18.0))
                            .text_color(att_tint.unwrap_or(crate::theme::Theme::of(cx).text_muted)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_size(px(11.0))
                            .text_color(crate::theme::Theme::of(cx).text)
                            .child(SharedString::from(att.name.clone())),
                    )
                    .into_any_element()
            } else {
                let state = self.attachment_state(&device_ids, &att.path, cx);
                match state {
                    AttachmentSnapshot::Loaded(image) => {
                        let preview = crate::attachments::PreviewImage {
                            name: image.name.clone(),
                            image: image.image.clone(),
                        };
                        frame
                            .id(SharedString::from(format!("{row_id}#att{aix}")))
                            .border_1()
                            .border_color(crate::theme::hairline(0.11))
                            .bg(crate::theme::ink(0.035))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.attachment_preview = Some(preview.clone());
                                window.focus(&this.attachment_preview_focus, cx);
                                cx.notify();
                            }))
                            .child(
                                img(image.image.clone())
                                    // EXPLICIT dims, not size_full: img layout
                                    // honors the intrinsic aspect ratio over a
                                    // percent height, so size_full let a tall photo
                                    // grow past the frame and the rectangular overflow
                                    // clip squared the bottom corners.
                                    .w(px(ATT_THUMB_W - 2.0))
                                    .h(px(ATT_THUMB_H - 2.0))
                                    // The IMG needs its own radii: the frame's
                                    // rounding only clips rectangularly, so the
                                    // sprite must round its own corners (7 = the
                                    // frame's 8 minus its 1px border).
                                    .rounded(px(7.0))
                                    .object_fit(ObjectFit::Cover),
                            )
                            .when(sending, |el| {
                                let pulse = motion::pulse_wave(motion::pulse_delta(
                                    &motion::KOMET_PULSE,
                                    cx.entity_id(),
                                    window,
                                    cx,
                                ));
                                let indicator: AnyElement = match uploading {
                                    Some(pct) => crate::loaders::upload_progress_ring(pct, 34.0),
                                    None => crate::loaders::mini_gradient_spinner(
                                        format!("att-sending-{row_id}-{aix}"),
                                        3.0,
                                        cx.entity_id(),
                                        window,
                                        cx,
                                    )
                                    .into_any_element(),
                                };
                                el.child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(gpui::hsla(0.0, 0.0, 0.0, 0.38 + 0.05 * pulse))
                                        .child(indicator),
                                )
                            })
                            .into_any_element()
                    }
                    // Errored/unavailable: the dashed "missing" thumb.
                    AttachmentSnapshot::Error { .. } => frame
                        .border_1()
                        .border_dashed()
                        .border_color(crate::theme::hairline(0.14))
                        .bg(crate::theme::ink(0.025))
                        .into_any_element(),
                    // Loading: the pulsing skeleton (same wash as popover skeletons).
                    AttachmentSnapshot::Loading => frame
                        .border_1()
                        .border_color(crate::theme::hairline(0.08))
                        .bg(crate::theme::ink(0.055))
                        .opacity(
                            0.35 + 0.4
                                * motion::pulse_wave(motion::pulse_delta(
                                    &motion::KOMET_PULSE,
                                    cx.entity_id(),
                                    window,
                                    cx,
                                )),
                        )
                        .into_any_element(),
                }
            };
            strip = strip.child(thumb);
        }
        strip.into_any_element()
    }

    // ---- rendering ----

    /// The working loader, INSIDE the conversation flow: appended under the
    /// last row while the run is live (moved out of the shell's status strip
    /// — user request), so it reads as part of the streaming reply and
    /// scrolls away with it. The spinner drives this entity's frames, which
    /// keeps the elapsed timer ticking through delta-quiet tool runs.
    fn render_working_trailer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let chat_id = self.chat_id.clone()?;
        let now = chrono::Utc::now();
        let (sending, elapsed_secs) = {
            let state = self.state.read(cx);
            if state.indicator_for(&chat_id, now) != crate::state::Indicator::Working {
                return None;
            }
            // During the send→turn window the session row's `started_at`
            // still belongs to the PREVIOUS turn — a timer based on the send
            // counted the round-trip and then restarted when the turn
            // actually began (user report). Bridge it as "Sending…" with no
            // timer instead; the word + timer start with the turn.
            let turn_started = state.session_for(&chat_id).and_then(|s| s.started_at);
            let sending = sending_bridge(state.pending_send_started(&chat_id, now), turn_started);
            let elapsed = turn_started
                .map(|t| now.signed_duration_since(t).num_seconds().max(0))
                .unwrap_or(0);
            (sending, elapsed)
        };
        let (word, orb_state) = phase_trailer(
            self.run_phase,
            sending,
            if sending {
                "Sending"
            } else {
                flavour_word(flavour_seed(&chat_id), elapsed_secs)
            },
        );
        self.working_orb.update(cx, |orb, cx| {
            orb.set_state(orb_state, cx);
        });
        let theme = Theme::of(cx).clone();
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::SPACE_SM))
                .pt(px(10.0))
                .text_size(px(11.0))
                .child(
                    self.working_orb.clone().cached(
                        StyleRefinement::default()
                            .flex_none()
                            .size(px(WORKING_ORB_PX)),
                    ),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!("{word}…"))),
                )
                .when(!sending, |el| {
                    el.child(
                        div()
                            .text_color(theme.text_faint)
                            .child(SharedString::from(format_elapsed(elapsed_secs))),
                    )
                })
                .into_any_element(),
        )
    }

    /// Show activity without exposing the provider's private reasoning text.
    fn render_reasoning_block(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.reasoning_active {
            return None;
        }
        let theme = Theme::of(cx).clone();
        Some(
            div()
                .w_full()
                .flex()
                .child(
                    div()
                        .h(px(TOOL_ACTIVITY_HEADER_HEIGHT))
                        .px(px(4.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(9.0))
                        .child(
                            crate::icons::icon(crate::icons::THINKING)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted)
                                .child(SharedString::from("Thinking…")),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The agent-switch line above a user bubble: brand marks only (zcode's
    /// "agent → agent" divider), with the stored labels as the fallback for
    /// markers written before harness slugs existed.
    fn switch_line(switch: &SwitchTransition, theme: &Theme) -> AnyElement {
        let content: AnyElement = match (switch.from, switch.to) {
            (Some(from), Some(to)) => {
                let (from_icon, from_tint) = crate::pickers::harness_brand_icon(from);
                let (to_icon, to_tint) = crate::pickers::harness_brand_icon(to);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        crate::icons::icon(from_icon)
                            .size(px(16.0))
                            .text_color(from_tint.unwrap_or(theme.text_muted)),
                    )
                    .child(
                        crate::icons::icon(crate::icons::ARROW_RIGHT)
                            .size(px(12.0))
                            .text_color(theme.text_faint),
                    )
                    .child(
                        crate::icons::icon(to_icon)
                            .size(px(16.0))
                            .text_color(to_tint.unwrap_or(theme.text)),
                    )
                    .into_any_element()
            }
            _ => div()
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{} → {}",
                    switch.from_label, switch.to_label
                )))
                .into_any_element(),
        };
        let mut column = div().w_full().flex().flex_col().gap(px(4.0)).child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .py(px(4.0))
                .child(div().flex_1().h(px(1.0)).bg(crate::theme::hairline(0.10)))
                .child(content)
                .child(div().flex_1().h(px(1.0)).bg(crate::theme::hairline(0.10))),
        );
        if let Some(context) = switch.context.as_ref() {
            column = column.child(Self::context_handoff_line(context, theme));
        }
        column.into_any_element()
    }

    /// What Komet prepared for the receiving agent: source labels and sizes,
    /// never the raw prompt, files or secret values.
    fn context_handoff_line(context: &komet_proto::ContextHandoff, theme: &Theme) -> AnyElement {
        let mut line = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .px(px(2.0))
            .text_size(px(10.0))
            .text_color(theme.text_faint)
            .child(
                crate::icons::icon(crate::icons::INFO_CIRCLE)
                    .size(px(10.0))
                    .text_color(theme.text_faint),
            )
            .child(SharedString::from("Context sent"));
        for source in &context.sources {
            line = line.child(
                div()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(crate::theme::wash(0.06))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(match &source.detail {
                        Some(detail) => format!("{} · {detail}", source.label),
                        None => source.label.clone(),
                    })),
            );
        }
        if context.memory_chars == 0
            && context
                .sources
                .iter()
                .all(|source| source.kind != komet_proto::ContextSourceKind::Memory)
        {
            line = line.child(SharedString::from(
                "no project-memory match — transcript fallback",
            ));
        }
        if let Some(warning) = context.warning.as_ref() {
            line = line.child(
                div()
                    .text_color(theme.danger_muted)
                    .child(SharedString::from(warning.clone())),
            );
        }
        line.into_any_element()
    }

    /// The permanent "⇄ Model switched A → B" divider (zcode): hairlines
    /// around the switch glyph and the resolved catalog labels — the raw id
    /// stands in when the catalog isn't loaded here, "Default" for the
    /// harness default (`None` model in the marker).
    fn model_switch_line(
        &self,
        from_model: Option<&str>,
        to_model: Option<&str>,
        from_harness: Option<&str>,
        to_harness: Option<&str>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pickers = self
            .composer
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .map(|composer| composer.read(cx).pickers().clone());
        let app: &gpui::App = cx;
        let label = |harness: Option<&str>, model: Option<&str>| -> String {
            let Some(model) = model else {
                return "Default".to_string();
            };
            harness
                .and_then(komet_proto::HarnessId::from_slug)
                .and_then(|harness| {
                    pickers
                        .as_ref()
                        .and_then(|pickers| pickers.read(app).model_label(harness, model))
                })
                .unwrap_or_else(|| model.to_string())
        };
        let line = div()
            .flex()
            .items_center()
            .gap(px(7.0))
            .text_size(px(11.0))
            .text_color(theme.text_muted)
            .child(
                crate::icons::icon(crate::icons::SWITCH)
                    .size(px(13.0))
                    .text_color(theme.text_muted),
            )
            .child(SharedString::from(format!(
                "Model switched {} → {}",
                label(from_harness, from_model),
                label(to_harness, to_model)
            )));
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .py(px(4.0))
            .child(div().flex_1().h(px(1.0)).bg(crate::theme::hairline(0.10)))
            .child(line)
            .child(div().flex_1().h(px(1.0)).bg(crate::theme::hairline(0.10)))
            .into_any_element()
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return gpui::Empty.into_any_element();
        };
        let _row = crate::perf::row_frame(row_kind_tag(&row.kind), row.id.as_ref());
        let theme = Theme::of(cx).clone();
        // The viewport spans the full window (under the titlebar): the first
        // row's gap adds the titlebar's height so a top-scrolled transcript
        // rests below the chrome it fades under.
        let top_gap = if ix == 0 {
            Theme::TITLEBAR_HEIGHT + GAP_TURN + 10.0
        } else {
            top_gap_for(ix.checked_sub(1).and_then(|i| self.rows.get(i)), &row)
        };
        // The last row must clear the composer/status stack the transcript
        // scrolls under PLUS the fade band above it, or the timestamp strip
        // (the row's lowest content) renders half-faded (or hidden) when the
        // transcript is pinned to the bottom.
        let bottom_pad = if ix + 1 == self.rows.len() {
            let runway = self
                .own_turn
                .as_ref()
                .filter(|anchor| {
                    self.rows
                        .iter()
                        .any(|candidate| candidate.entry_id == anchor.message_id)
                })
                .map_or(0.0, |anchor| anchor.runway);
            self.bottom_clearance + Theme::TRANSCRIPT_FADE_BAND + 8.0 + runway
        } else {
            0.0
        };
        // Live-run loader rides under the LAST row's content (above its
        // clearance pad), so it sits right beneath the working reply.
        let trailer = (ix + 1 == self.rows.len())
            .then(|| self.render_working_trailer(cx))
            .flatten();
        // Live reasoning (issue #31) rides just above the loader: muted,
        // italic, gone at Done. Render-local state — never doc-derived.
        let reasoning = (ix + 1 == self.rows.len())
            .then(|| self.render_reasoning_block(cx))
            .flatten();

        let inner: AnyElement = match &row.kind {
            RowKind::User {
                text,
                mentions,
                attachments,
                pending,
                switch,
                ..
            } => {
                let attachments = attachments.clone();
                let text = text.clone();
                let mentions = mentions.clone();
                let pending = *pending;
                let switch = switch.clone();
                // Attachment thumbnails ride ABOVE the bubble, right-aligned
                // (chat-view.tsx RowView: UserAttachmentStrip then the text
                // HStack); image-only sends show no bubble at all.
                let mut column = div().w_full().flex().flex_col();
                if let Some(switch) = switch.as_ref() {
                    column = column.child(Self::switch_line(switch, &theme));
                }
                if !attachments.is_empty() {
                    column = column.child(self.render_user_attachments(
                        &row.id,
                        &attachments,
                        window,
                        cx,
                    ));
                }
                if !text.is_empty() {
                    // `min_w_0` is load-bearing: gpui text answers min/max-content
                    // probes with its UNWRAPPED width, so without it the bubble's
                    // automatic min-size is the full single-line width — the flex
                    // item can't shrink, `justify_end` pushes the overflow off the
                    // left edge, and long prompts render as one clipped line
                    // instead of wrapping inside the 80% column cap.
                    let editing = self
                        .prompt_edit
                        .as_ref()
                        .is_some_and(|edit| edit.row_id == row.id);
                    column = column.child(if editing {
                        self.render_prompt_editor(&theme, cx)
                    } else {
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child(crate::frost::frosted(
                                Theme::BUBBLE_RADIUS,
                                14.0,
                                div()
                                    .min_w_0()
                                    .max_w(px(MAX_CONTENT_WIDTH * 0.8))
                                    .relative()
                                    .overflow_hidden()
                                    .bg(crate::theme::wash(0.075))
                                    .border_1()
                                    .border_color(crate::theme::hairline(0.16))
                                    .rounded(px(Theme::BUBBLE_RADIUS))
                                    .px(px(16.0))
                                    .py(px(10.0))
                                    .text_size(px(14.0))
                                    .line_height(px(22.0))
                                    .text_color(theme.text)
                                    .when(!theme.is_glass(), |el| el.shadow_sm())
                                    .when(pending, |el| el.opacity(0.65))
                                    .child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .left(px(12.0))
                                            .right(px(12.0))
                                            .h(px(1.0))
                                            .bg(crate::theme::wash(0.18)),
                                    )
                                    .child(user_bubble_text(&row.id, text, mentions, &theme)),
                            ))
                            .into_any_element()
                    });
                }
                column.into_any_element()
            }
            RowKind::Markdown { tree, block_ix } => {
                let opts = RenderOptions {
                    row_key: row.id.clone(),
                    hover_owner: Some(cx.entity_id()),
                    veil: None,
                    cache: (!render_cache_disabled()).then(|| self.render_cache.clone()),
                    now: Instant::now(),
                    copy: Some(self.copy_ui_for(&row.id, cx)),
                    open_workspace_file: Some(self.workspace_file_handler(cx)),
                };
                let highlight = self.code_highlight_for(&row.id, tree, Some(*block_ix), cx);
                let Some(top) = tree.blocks.get(*block_ix) else {
                    return gpui::Empty.into_any_element();
                };
                render::render_block(
                    &top.block,
                    *block_ix,
                    *block_ix,
                    &opts,
                    &theme,
                    window,
                    highlight
                        .get(block_ix)
                        .and_then(|o| o.as_deref())
                        .map(|document| document.lines.as_slice()),
                )
            }
            RowKind::LiveMarkdown { tree, block_ix } => {
                // Per-appended-chunk fade veil (opacity only — layout commits
                // instantly). Reduced motion renders with no veil at all.
                // Baseline rows (text already streamed when the transcript
                // attached) start seeded: the existing reply must not fade in
                // on a session switch — only fresh appends animate.
                let veil = (!motion::reduced_motion(cx)).then(|| {
                    self.veils
                        .entry(row.id.clone())
                        .or_insert_with(|| {
                            if self.veil_baseline.contains(&row.id) {
                                Rc::new(RefCell::new(RowVeil::seeded()))
                            } else {
                                Rc::default()
                            }
                        })
                        .clone()
                });
                let opts = RenderOptions {
                    row_key: row.id.clone(),
                    hover_owner: Some(cx.entity_id()),
                    veil: veil.clone(),
                    cache: (!render_cache_disabled()).then(|| self.render_cache.clone()),
                    now: Instant::now(),
                    copy: Some(self.copy_ui_for(&row.id, cx)),
                    open_workspace_file: Some(self.workspace_file_handler(cx)),
                };
                let highlight = self.code_highlight_for(&row.id, tree, Some(*block_ix), cx);
                let Some(top) = tree.blocks.get(*block_ix) else {
                    return gpui::Empty.into_any_element();
                };
                let timer = frame_stats_enabled().then(Instant::now);
                let el = render::render_block(
                    &top.block,
                    *block_ix,
                    *block_ix,
                    &opts,
                    &theme,
                    window,
                    highlight
                        .get(block_ix)
                        .and_then(|o| o.as_deref())
                        .map(|document| document.lines.as_slice()),
                );
                if let Some(start) = timer {
                    record_live_frame_us(start.elapsed().as_micros() as u64);
                }
                // The attach pass for this row is done (every element rendered
                // above seeded its baseline synchronously): elements appearing
                // from the NEXT pass on are newly streamed and fade normally.
                if let Some(veil) = &veil {
                    veil.borrow_mut().finish_seeding();
                }
                // Drive the veil clock: while any chunk is still dissolving,
                // repaint next frame (self-limiting — one callback per frame).
                if veil.is_some_and(|v| v.borrow().is_fading()) {
                    let id = cx.entity_id();
                    window.on_next_frame(move |_, cx| cx.notify(id));
                }
                el
            }
            RowKind::ToolGroup {
                tools,
                summary,
                auto_open,
            } => self.render_tool_group(&row.id, tools, summary, *auto_open, &theme, cx),
            RowKind::QuestionRow {
                header,
                question,
                source,
                status,
                responses,
                secret_question_ids,
            } => question_row(
                header.clone(),
                question.clone(),
                *source,
                *status,
                responses,
                secret_question_ids,
                &theme,
            ),
            RowKind::PermissionRow {
                summary,
                resolved,
                decision,
                decided_by,
                decided_at,
                tool_call_id,
            } => permission_row(
                summary.clone(),
                *resolved,
                decision.as_ref(),
                decided_by.as_deref(),
                *decided_at,
                tool_call_id.as_deref(),
                &theme,
            ),
            RowKind::ErrorChip {
                message,
                kind,
                detail,
                retryable,
                cause,
                exit_code,
            } => self.render_error_chip(
                &row.id, message, kind, detail, *retryable, *cause, *exit_code, &theme, cx,
            ),
            RowKind::AgentSwitch { switch } => Self::switch_line(switch, &theme),
            RowKind::ModelSwitch {
                from_model,
                to_model,
                from_harness,
                to_harness,
            } => self.model_switch_line(
                from_model.as_deref(),
                to_model.as_deref(),
                from_harness.as_deref(),
                to_harness.as_deref(),
                &theme,
                cx,
            ),
            RowKind::Compaction {
                compaction_id,
                status,
                trigger,
                tokens_before,
                tokens_after,
                error,
                summary,
                summary_bytes,
                summary_in_journal,
                created_at,
                live,
            } => self.render_compaction_row(
                &row.id,
                compaction_id,
                *status,
                trigger.as_deref(),
                *tokens_before,
                *tokens_after,
                error.as_deref(),
                summary.as_deref(),
                *summary_bytes,
                *summary_in_journal,
                *created_at,
                *live,
                window,
                &theme,
                cx,
            ),
        };
        // Hover-revealed timestamp strip (komet chat-view.tsx `Timestamp`):
        // a RESERVED 16px lane under the entry's last row — the label only
        // flips opacity, so revealing it never shifts the virtualizer's
        // layout. User entries align end (under the bubble), assistant start.
        // User prompts get Copy / Edit; settled assistant turns get Copy
        // (the reply markdown) in that same reserved lane.
        let is_user_row = matches!(row.kind, RowKind::User { .. });
        let editing_row = self
            .prompt_edit
            .as_ref()
            .is_some_and(|edit| edit.row_id == row.id);
        let (copy_text, edit_source) = match &row.kind {
            RowKind::User { text, source, .. } if !text.is_empty() && !editing_row => (
                Some(SharedString::from(prompt_clipboard_text(
                    text.as_ref(),
                    source.as_ref(),
                ))),
                Some(source.clone()),
            ),
            _ if row.timestamp.is_some() => (self.assistant_copy_for(&row.entry_id, cx), None),
            _ => (None, None),
        };
        let hovered = self
            .hovered_entry
            .as_ref()
            .is_some_and(|(_, entry)| entry == &row.entry_id);
        // Vertical breathing room from the source: assistant text blocks sit
        // in a `VStack padding={4}` (chat-view.tsx:183), so the strip starts
        // 4px below the message text — the native markdown column has no such
        // bottom padding, so the strip carries it as top inset (grown into the
        // reserved height: reveal still never shifts layout). User rows are
        // flush: the Timestamp follows the bubble HStack directly (VStack gap
        // defaults to 0 in mugen), the label's centering inside the 16px lane
        // is all the gap the original has.
        let strip = row.timestamp.map(|ms| {
            div()
                .h(px(20.0))
                .when(!is_user_row, |el| el.pt(px(4.0)))
                .w_full()
                .flex()
                .items_center()
                // No horizontal inset: the original's `px-1` netted out flush
                // because its message text was inset by the same amount (group
                // padding 4 + inner VStack 4 = 8 = group 4 + px-1 4). Here the
                // markdown text / user bubble sit AT the content column edges,
                // so the label must too — assistant label's left edge on the
                // text's first-character x, user label's right edge on the
                // bubble's right edge (user-reported 4px drift).
                .when(is_user_row, |el| el.justify_end())
                .child(motion::fade_quick(
                    SharedString::from(format!("ts-{}", row.id)),
                    self.hover_strip_contents(
                        &row.id,
                        ms,
                        hovered.then_some(copy_text.clone()).flatten(),
                        hovered.then_some(edit_source.clone()).flatten(),
                        hovered,
                        &theme,
                        cx,
                    ),
                ))
        });
        let entry_id = row.entry_id.clone();
        let row_id = row.id.clone();
        div()
            .id(row.id.clone())
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    let next = Some((row_id.clone(), entry_id.clone()));
                    if this.hovered_entry != next {
                        let entry_changed = this
                            .hovered_entry
                            .as_ref()
                            .is_none_or(|(_, entry)| entry != &entry_id);
                        this.hovered_entry = next;
                        if entry_changed {
                            cx.notify();
                        }
                    }
                } else if this
                    .hovered_entry
                    .as_ref()
                    .is_some_and(|(row, _)| row == &row_id)
                {
                    // Only the row that OWNS the current reveal may clear it —
                    // a stale leave from an earlier row must not blank the
                    // strip the newly entered row just lit.
                    this.hovered_entry = None;
                    cx.notify();
                }
            }))
            .w_full()
            .flex()
            .justify_center()
            .pt(px(top_gap))
            .pb(px(bottom_pad))
            // Wide gutters (komet `px-4 @3xl:px-12`) around the 46rem column.
            .px(px(48.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(MAX_CONTENT_WIDTH))
                    .min_w_0()
                    .child(inner)
                    .children(strip)
                    .children(reasoning)
                    .children(trailer),
            )
            .into_any_element()
    }

    fn render_prompt_editor(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(edit) = self.prompt_edit.as_ref() else {
            return gpui::Empty.into_any_element();
        };
        let can_send = !edit.input.read(cx).text().trim().is_empty();
        let entity = cx.weak_entity();
        let cancel_entity = entity.clone();
        let send_entity = entity;
        div()
            .w_full()
            .flex()
            .justify_end()
            .child(
                div()
                    .id("prompt-edit-bubble")
                    .min_w_0()
                    .w_full()
                    .max_w(px(MAX_CONTENT_WIDTH * 0.8))
                    .relative()
                    .overflow_hidden()
                    .bg(crate::theme::wash(0.075))
                    .border_1()
                    .border_color(crate::theme::hairline(0.18))
                    .rounded(px(Theme::BUBBLE_RADIUS))
                    .when(!theme.is_glass(), |el| el.shadow_sm())
                    .px(px(16.0))
                    .pt(px(12.0))
                    .pb(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .child(edit.input.clone())
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                crate::popover::btn_ghost(
                                    theme,
                                    "Cancel",
                                    "prompt-edit-cancel",
                                    cx.entity_id(),
                                )
                                .id("prompt-edit-cancel")
                                .occlude()
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default()
                                })
                                .on_click(move |_, _, cx| {
                                    cancel_entity
                                        .update(cx, |this, cx| this.cancel_prompt_edit(cx))
                                        .ok();
                                }),
                            )
                            .child(
                                crate::popover::btn_primary(theme, "Send")
                                    .id("prompt-edit-send")
                                    .rounded(px(999.0))
                                    .when(!can_send, |el| el.opacity(0.4))
                                    .occlude()
                                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                                        window.prevent_default()
                                    })
                                    .on_click(move |_, _, cx| {
                                        if can_send {
                                            send_entity
                                                .update(cx, |this, cx| this.submit_prompt_edit(cx))
                                                .ok();
                                        }
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn assistant_copy_for(&self, entry_id: &SharedString, cx: &App) -> Option<SharedString> {
        let text = self
            .state
            .read(cx)
            .transcript
            .iter()
            .find(|entry| entry.id == entry_id.as_ref())
            .map(assistant_output_text)?;
        (!text.is_empty()).then(|| SharedString::from(text))
    }

    /// Hover contents under a row: Copy (+ Edit on user prompts) + timestamp.
    /// Reserved-lane only — opacity flips, never a layout shift.
    #[allow(clippy::too_many_arguments)]
    fn hover_strip_contents(
        &self,
        row_id: &SharedString,
        timestamp_ms: i64,
        copy_text: Option<SharedString>,
        edit_source: Option<SharedString>,
        hovered: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let copied = self.copied_prompt.as_ref() == Some(row_id);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .children(copy_text.map(|clipboard| {
                self.prompt_action_buttons(row_id, clipboard, edit_source, copied, theme, cx)
            }))
            .child(
                div()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.5))
                    .text_color(theme.text_muted.opacity(if hovered { 0.72 } else { 0.42 }))
                    .child(SharedString::from(format_timestamp(
                        timestamp_ms,
                        &chrono::Local,
                    ))),
            )
    }

    fn prompt_action_buttons(
        &self,
        row_id: &SharedString,
        clipboard: SharedString,
        edit_source: Option<SharedString>,
        copied: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let copy_id = SharedString::from(format!("prompt-copy-{}", row_id));
        let copy_row = row_id.clone();
        let copy_entity = cx.weak_entity();
        let shared_text = clipboard.clone();
        let copy_text = clipboard;
        let share = self.composer.as_ref().map(|composer| {
            let composer = composer.clone();
            prompt_icon_button(
                SharedString::from(format!("prompt-share-{}", row_id)),
                crate::icons::REPLY,
                false,
                theme,
                move |_, window, cx| {
                    composer
                        .update(cx, |composer, cx| {
                            composer.quote_transcript_text(&shared_text, window, cx);
                        })
                        .ok();
                },
            )
        });
        let edit = edit_source.map(|source| {
            let edit_id = SharedString::from(format!("prompt-edit-{}", row_id));
            let edit_row = row_id.clone();
            let edit_entity = copy_entity.clone();
            prompt_icon_button(
                edit_id,
                crate::icons::PEN,
                false,
                theme,
                move |_, window, cx| {
                    let row = edit_row.clone();
                    let source = source.to_string();
                    if let Ok(focus) =
                        edit_entity.update(cx, |this, cx| this.begin_prompt_edit(row, source, cx))
                    {
                        window.focus(&focus, cx);
                    }
                },
            )
        });
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .children(edit)
            .child(prompt_icon_button(
                copy_id,
                crate::icons::COPY,
                copied,
                theme,
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.to_string()));
                    let row_key = copy_row.clone();
                    copy_entity
                        .update(cx, |this, cx| {
                            this.copied_prompt = Some(row_key);
                            this.copied_prompt_clear = Some(cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(1200))
                                    .await;
                                this.update(cx, |this, cx| {
                                    this.copied_prompt = None;
                                    this.copied_prompt_clear = None;
                                    cx.notify();
                                })
                                .ok();
                            }));
                            cx.notify();
                        })
                        .ok();
                },
            ))
            .children(share)
    }

    /// Copy-button wiring for one row's code blocks ([`render::CopyUi`]):
    /// click writes the block's code to the clipboard and shows a transient
    /// "Copied" check on that block for ~1.2s (overlay — no layout shift).
    fn copy_ui_for(&self, row_id: &SharedString, cx: &mut Context<Self>) -> render::CopyUi {
        let copied_ix = self
            .copied_code
            .as_ref()
            .filter(|(id, _)| id == row_id)
            .map(|(_, ix)| *ix);
        let row_key = row_id.clone();
        let entity = cx.weak_entity();
        let handler: render::CopyHandler = Rc::new(move |ix, code, _window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            let row_key = row_key.clone();
            entity
                .update(cx, |this, cx| {
                    this.copied_code = Some((row_key, ix));
                    this.copied_clear = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(1200))
                            .await;
                        this.update(cx, |this, cx| {
                            this.copied_code = None;
                            this.copied_clear = None;
                            cx.notify();
                        })
                        .ok();
                    }));
                    cx.notify();
                })
                .ok();
        });
        render::CopyUi { handler, copied_ix }
    }

    fn on_right_mouse_down(
        &mut self,
        event: &gpui::MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.context_menu.is_open() {
            self.context_menu_previous_focus = window.focused(cx);
        }
        self.context_menu_focus_pending = true;
        self.context_menu.open(TranscriptContextMenu {
            position: event.position,
            selected_text: crate::markdown::selection::selected_text(),
        });
        cx.notify();
    }

    fn close_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.begin_close() {
            self.context_menu_focus_pending = false;
            if let Some(focus) = self.context_menu_previous_focus.take() {
                window.focus(&focus, cx);
            }
            crate::popover::reap_popup(cx, |transcript: &mut Self| &mut transcript.context_menu);
            cx.notify();
        }
    }

    fn context_menu_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" && self.context_menu.is_open() {
            cx.stop_propagation();
            self.close_context_menu(window, cx);
        }
    }

    fn render_context_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.context_menu.get()?;
        let position = menu.position;
        let selected_text = menu.selected_text.clone();
        let closing = self.context_menu.closing_since();
        let card = crate::popover::popover_card(theme)
            .w(px(180.0))
            .track_focus(&self.context_menu_focus)
            .on_key_down(cx.listener(Self::context_menu_key_down))
            .on_mouse_down_out(
                cx.listener(|this, _, window, cx| this.close_context_menu(window, cx)),
            )
            .flex()
            .flex_col()
            .child(
                crate::popover::menu_row(theme, false, "transcript-context-copy", cx.entity_id())
                    .id("transcript-context-copy")
                    .when(selected_text.is_none(), |row| {
                        row.opacity(0.38).cursor_default()
                    })
                    .when(selected_text.is_some(), |row| {
                        row.on_click(cx.listener(move |this, _, window, cx| {
                            this.close_context_menu(window, cx);
                            if let Some(text) = &selected_text {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            }
                        }))
                    })
                    .child("Copy selected text"),
            );
        Some(crate::popover::menu_at(
            "transcript-context-menu",
            position,
            card.into_any_element(),
            closing,
        ))
    }

    /// Request highlights for the code blocks of a tree. `only` limits to one
    /// block index (split rows); `None` covers the whole tree (live rows).
    fn code_highlight_for(
        &mut self,
        row_id: &SharedString,
        tree: &Arc<BlockTree>,
        only: Option<usize>,
        cx: &mut Context<Self>,
    ) -> HashMap<usize, Option<Arc<komet_syntax::HighlightedDocument>>> {
        let mut out = HashMap::new();
        for (ix, top) in tree.blocks.iter().enumerate() {
            if only.is_some_and(|o| o != ix) {
                continue;
            }
            if let Block::CodeBlock { language, code } = &top.block
                && let Some(lang) = language
                    .as_deref()
                    .and_then(komet_syntax::language_for_alias)
            {
                out.insert(
                    ix,
                    self.highlights.request(row_id.clone(), ix, lang, code, cx),
                );
            }
        }
        out
    }

    fn tool_diff_highlight_for(
        &mut self,
        row_id: &SharedString,
        tool_ix: usize,
        detail: &ToolDetail,
        cx: &mut Context<Self>,
    ) -> Option<Arc<crate::changes::DiffHighlights>> {
        let ToolDetail::Diff {
            file,
            old_text,
            new_text,
        } = detail
        else {
            return None;
        };
        let cache_row: SharedString = format!("{row_id}#tool-diff-{tool_ix}").into();
        let old = match old_text {
            Some(source) => {
                let path = file.old_path.as_deref().unwrap_or(&file.path);
                let lang = komet_syntax::language_for_path(path)?;
                Some(
                    self.highlights
                        .request(cache_row.clone(), 0, lang, source, cx)?,
                )
            }
            None => None,
        };
        let new = match new_text {
            Some(source) => {
                let lang = komet_syntax::language_for_path(&file.path)?;
                Some(self.highlights.request(cache_row, 1, lang, source, cx)?)
            }
            None => None,
        };
        Some(Arc::new(crate::changes::DiffHighlights { old, new }))
    }

    fn render_tool_group(
        &mut self,
        row_id: &SharedString,
        tools: &Arc<Vec<ToolItem>>,
        summary: &SharedString,
        auto_open: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fold = self.folds.get(row_id).copied().unwrap_or_default();
        let open = fold.open.unwrap_or(false);
        // Chips render their EFFECTIVE detail: the precomputed doc-resident
        // one, upgraded in place by a fetched sidecar blob (chat2-sync A3).
        // Resolved per paint (a HashMap probe per chip) so fetched content
        // needs no row rebuild — arrival is a cx.notify, like a fold toggle.
        let details: Vec<Option<Arc<ToolDetail>>> = tools
            .iter()
            .map(|tool| {
                // Among fetched blobs, the most recently REQUESTED one wins —
                // a tool can carry both a diff and an output ref, and the
                // user's last click decides which upgrade is showing.
                let mut best: Option<(u64, Arc<ToolDetail>)> = None;
                for blob_ref in [&tool.diff_ref, &tool.output_ref].into_iter().flatten() {
                    if let Some(BlobFetch::Ready(detail)) = self.blob_details.get(blob_ref) {
                        let order = self.blob_fetch_order.get(blob_ref).copied().unwrap_or(0);
                        if best.as_ref().is_none_or(|(o, _)| order > *o) {
                            best = Some((order, detail.clone()));
                        }
                    }
                }
                best.map(|(_, d)| d).or_else(|| tool.detail.clone())
            })
            .collect();
        // Full-invocation blocks — with them, EVERY chip expands: the click
        // always answers "what exactly was this call?", output or not.
        let invocations: Vec<Option<Arc<ToolDetail>>> =
            tools.iter().map(|tool| tool.invocation.clone()).collect();
        // Live output of the tools still running (WatchActivity). Resolved
        // per paint like the fetched blobs: arrival is a cx.notify, never a
        // row rebuild. A resolved tool has its doc output — the ephemeral
        // stream would only duplicate it.
        let live: Vec<Option<Arc<ToolDetail>>> = tools
            .iter()
            .map(|tool| {
                if tool.resolved {
                    return None;
                }
                self.tool_progress
                    .get(&tool.part_id)
                    .map(|text| Arc::new(live_output_detail(text.as_ref())))
            })
            .collect();
        // Fetch affordance under each open detail whose full payload is still
        // sidecar-only: `(ref, label)`. Diff offered first (the richer
        // upgrade), then the output — a fetched ref hands the affordance to
        // the NEXT unfetched one instead of retiring it (both must stay
        // reachable when a tool has both).
        let affordances: Vec<Option<(SharedString, SharedString)>> = tools
            .iter()
            .map(|tool| {
                // The currently-displayed ref (same recency rule as
                // `details` above): its affordance is spent; any OTHER
                // Ready ref stays offered as a no-fetch toggle.
                let shown: Option<&SharedString> = {
                    let mut best: Option<(u64, &SharedString)> = None;
                    for blob_ref in [&tool.diff_ref, &tool.output_ref].into_iter().flatten() {
                        if matches!(self.blob_details.get(blob_ref), Some(BlobFetch::Ready(_))) {
                            let order = self.blob_fetch_order.get(blob_ref).copied().unwrap_or(0);
                            if best.is_none_or(|(o, _)| order > o) {
                                best = Some((order, blob_ref));
                            }
                        }
                    }
                    best.map(|(_, r)| r)
                };
                let candidates = [
                    (tool.diff_ref.as_ref(), "diff", None),
                    (tool.output_ref.as_ref(), "output", tool.output_bytes),
                ];
                for (blob_ref, what, bytes) in candidates {
                    let Some(blob_ref) = blob_ref else { continue };
                    let label = match self.blob_details.get(blob_ref) {
                        Some(BlobFetch::Ready(_)) => {
                            if shown == Some(blob_ref) {
                                continue;
                            }
                            format!("Show full {what}")
                        }
                        Some(BlobFetch::Loading(_)) => format!("Loading full {what}…"),
                        Some(BlobFetch::Failed) => {
                            format!("Couldn't load full {what} — tap to retry")
                        }
                        None => match bytes {
                            Some(b) => format!("Show full {what} ({})", format_kb(b)),
                            None => format!("Show full {what}"),
                        },
                    };
                    return Some((blob_ref.clone(), SharedString::from(label)));
                }
                None
            })
            .collect();
        let action_open: Vec<bool> = (0..tools.len())
            .map(|ix| {
                self.tool_details
                    .get(&SharedString::from(format!("{row_id}#d{ix}")))
                    .copied()
                    .unwrap_or(false)
            })
            .collect();
        let detail_highlights: Vec<Option<Arc<crate::changes::DiffHighlights>>> = details
            .iter()
            .enumerate()
            .map(|(ix, detail)| {
                detail
                    .as_deref()
                    .filter(|_| open && action_open[ix])
                    .and_then(|detail| self.tool_diff_highlight_for(row_id, ix, detail, cx))
            })
            .collect();
        // Journal-detail height per chip (issue #10): Ready renders two
        // labeled blocks, Loading one fixed row, Unavailable nothing.
        let journal_extras: Vec<f32> = tools
            .iter()
            .map(|tool| {
                let key = self
                    .chat_id
                    .as_deref()
                    .map(|c| Self::journal_key(c, tool.part_id.as_ref()));
                match key.and_then(|k| self.journal_details.get(&k)) {
                    Some(JournalDetail::Ready { request, response }) => {
                        detail_section_height(request) + detail_section_height(response)
                    }
                    Some(JournalDetail::Loading(_)) => BLOB_AFFORDANCE_HEIGHT,
                    _ => 0.0,
                }
            })
            .collect();
        let open_height = chips_height(tools.len())
            + tools
                .iter()
                .enumerate()
                .map(|(ix, tool)| {
                    if !action_open[ix] {
                        return 0.0;
                    }
                    let journal_ready = self
                        .chat_id
                        .as_deref()
                        .map(|chat_id| Self::journal_key(chat_id, tool.part_id.as_ref()))
                        .and_then(|key| self.journal_details.get(&key))
                        .is_some_and(|detail| matches!(detail, JournalDetail::Ready { .. }));
                    let invocation_height = if details[ix].is_none() && journal_ready {
                        0.0
                    } else {
                        invocations[ix]
                            .as_deref()
                            .map_or(0.0, detail_section_height)
                    };
                    let journal_height = if details[ix].is_none() {
                        journal_extras[ix]
                    } else {
                        0.0
                    };
                    invocation_height
                        + details[ix].as_deref().map_or(0.0, detail_section_height)
                        + live[ix].as_deref().map_or(0.0, detail_section_height)
                        + if affordances[ix].is_some() {
                            BLOB_AFFORDANCE_HEIGHT
                        } else {
                            0.0
                        }
                        + journal_height
                })
                .sum::<f32>();
        let target = if open { open_height } else { 0.0 };
        let toggle_id = row_id.clone();
        // Keep the group-level summary scannable; individual rows carry the
        // operation and its outcome.
        let failed = tools.iter().filter(|tool| tool.is_error).count();
        let running = tools.iter().any(|tool| !tool.resolved);
        let state = if failed > 0 {
            Some((format!("{failed} failed"), theme.danger))
        } else if auto_open || running {
            Some(("In progress".to_owned(), theme.busy))
        } else {
            None
        };
        let header = div()
            .id(SharedString::from(format!("{row_id}-hdr")))
            .group("tool-activity-header")
            .h(px(TOOL_ACTIVITY_HEADER_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(4.0))
            .cursor_pointer()
            .text_color(theme.text_muted)
            .hover(|s| s.text_color(theme.text))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_fold(toggle_id.clone(), open_height);
                cx.notify();
            }))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .h(px(TOOL_ACTIVITY_HEADER_HEIGHT))
                    .flex()
                    .items_center()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child(summary.clone()),
            )
            .when_some(state, |header, (state_label, state_tint)| {
                header.child(
                    div()
                        .flex_none()
                        .h(px(22.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(state_tint.opacity(0.10))
                        .flex()
                        .items_center()
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(state_tint)
                        .child(SharedString::from(state_label)),
                )
            })
            .child(
                crate::icons::icon(if open {
                    crate::icons::ALT_ARROW_DOWN
                } else {
                    crate::icons::ALT_ARROW_RIGHT
                })
                .size(px(14.0))
                .flex_none()
                .when(!open, |arrow| {
                    arrow
                        .opacity(0.0)
                        .group_hover("tool-activity-header", |style| style.opacity(1.0))
                })
                .text_color(theme.text_muted),
            );

        let chips = div()
            .pt(px(CHIPS_TOP_PAD))
            .flex()
            .flex_col()
            .gap(px(CHIP_GAP))
            .children(tools.iter().enumerate().map(|(ix, tool)| {
                let detail = details[ix].clone();
                let invocation = invocations[ix].clone();
                let live = live[ix].clone();
                let affordance = affordances[ix].clone();
                let affordance_h = if affordance.is_some() {
                    BLOB_AFFORDANCE_HEIGHT
                } else {
                    0.0
                };
                let key = SharedString::from(format!("{row_id}#d{ix}"));
                let is_todo = matches!(tool.call, ToolCall::Todo { .. });
                let journal_key = (!is_todo)
                    .then(|| {
                        self.chat_id
                            .as_deref()
                            .map(|c| Self::journal_key(c, tool.part_id.as_ref()))
                    })
                    .flatten();
                let journal_fetch = journal_key
                    .as_ref()
                    .and_then(|key| self.journal_details.get(key));
                let journal_ready = matches!(journal_fetch, Some(JournalDetail::Ready { .. }));
                let action_is_open = action_open[ix];
                let open_h = CHIP_HEIGHT
                    + if detail.is_none() && journal_ready {
                        0.0
                    } else {
                        invocation.as_deref().map_or(0.0, detail_section_height)
                    }
                    + detail.as_deref().map_or(0.0, detail_section_height)
                    + live.as_deref().map_or(0.0, detail_section_height)
                    + affordance_h
                    + if detail.is_none() {
                        journal_extras[ix]
                    } else {
                        0.0
                    };
                let action_height = if open && action_is_open {
                    open_h
                } else {
                    CHIP_HEIGHT
                };
                let journal_fetch_target = if tool.resolved && detail.is_none() && !is_todo {
                    self.chat_id
                        .as_ref()
                        .map(|chat_id| (chat_id.clone(), tool.part_id.to_string()))
                } else {
                    None
                };
                let action_toggle_key = key.clone();
                // A spawn chip's badge doubles as the entry point to the child's
                // transcript tab — and it carries the counters that make it worth
                // opening: the host's live numbers while the child works, the
                // doc's terminal write once it settled.
                let spawn_badge = match (self.chat_id.as_ref(), tool.subagent_status) {
                    (Some(chat_id), Some(_)) => {
                        let target = self.remote_host(cx).map(SharedString::from);
                        let spawn = subagent::SubagentSpawn {
                            parent_tool_use_id: tool.part_id.clone(),
                            title: subagent::spawn_title(&tool.call),
                            model: tool.call.subagent_model().map(SharedString::from),
                            status: tool.subagent_status,
                            duration_ms: tool.subagent_duration_ms,
                            tool_count: tool.subagent_tool_count,
                        };
                        let open = subagent::SubagentOpen {
                            chat_id: chat_id.clone().into(),
                            target_device_id: target,
                            spawn,
                        };
                        subagent_badge(
                            tool.subagent_status,
                            self.subagent_live.get(&tool.part_id),
                            tool.subagent_duration_ms,
                            theme,
                        )
                        .map(|badge| {
                            div()
                                .id(SharedString::from(format!("{key}-feed")))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .cursor_pointer()
                                .child(
                                    crate::icons::icon(crate::icons::GIT_BRANCH)
                                        .size(px(11.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(badge)
                                .on_click(cx.listener(move |_this, _, _, cx| {
                                    // The chip's own click expands its detail;
                                    // opening the tab is the badge's, and stops
                                    // there.
                                    cx.stop_propagation();
                                    cx.emit(TranscriptEvent::OpenSubagent {
                                        chat_id: open.chat_id.clone(),
                                        target_device_id: open.target_device_id.clone(),
                                        spawn: open.spawn.clone(),
                                    });
                                }))
                        })
                    }
                    _ => None,
                };
                let header_badge: Option<gpui::AnyElement> = spawn_badge
                    .map(|badge| badge.into_any_element())
                    .or_else(|| {
                        // A Run chip's own badge: open the read-only « Shell agent »
                        // panel, where the agent's command stream lives (Claude and
                        // Codex run it in their own pty, so no Komet terminal shows
                        // it). Opens a pane — it never sends anything anywhere.
                        matches!(tool.call, ToolCall::Exec { .. }).then(|| {
                            div()
                                .id(SharedString::from(format!("{key}-shell")))
                                .flex_none()
                                .px(px(5.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted)
                                .child(SharedString::from("Shell"))
                                .on_click(cx.listener(|_this, _, _, cx| {
                                    // The chip's own click expands its detail; the
                                    // badge's stops there (same rule as a spawn).
                                    cx.stop_propagation();
                                    cx.emit(TranscriptEvent::OpenAgentShell);
                                }))
                                .into_any_element()
                        })
                    })
                    .or_else(|| {
                        let path = match &tool.call {
                            ToolCall::ReadFile { path }
                            | ToolCall::WriteFile { path, .. }
                            | ToolCall::EditFile { path, .. } => Some(path.clone()),
                            ToolCall::ApplyPatch {
                                path: Some(path), ..
                            } => Some(path.clone()),
                            _ => None,
                        }?;
                        let openable = is_workspace_relative_tool_path(&path);
                        let is_image_attachment = self.has_image_attachment(&path);
                        let open_handler = self.workspace_file_handler(cx);
                        let (file_icon, file_tint) = crate::icons::file_icon_for_path(&path);
                        let label = path.rsplit('/').next().unwrap_or(&path).to_string();
                        let (file_text, file_wash, file_border) = if openable {
                            (
                                theme.file_ref_text,
                                theme.file_ref_wash,
                                theme.file_ref_text.opacity(0.28),
                            )
                        } else {
                            (theme.text_muted, theme.input_bg, theme.border)
                        };
                        Some(
                            div()
                                .id(SharedString::from(format!("{key}-file-open")))
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(file_border)
                                .bg(file_wash)
                                .text_size(px(10.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(file_text)
                                .when(openable, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(file_text.opacity(0.18)))
                                })
                                .when(is_image_attachment, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(theme.surface_raised))
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    if openable {
                                        open_handler(path.clone(), None, cx);
                                    } else if is_image_attachment {
                                        this.open_attachment_preview(&path, window, cx);
                                    }
                                }))
                                .child(
                                    crate::icons::icon(file_icon)
                                        .size(px(11.0))
                                        .text_color(file_tint.unwrap_or(file_text)),
                                )
                                .child(SharedString::from(label))
                                .into_any_element(),
                        )
                    });
                let mut action = div()
                    .h(px(action_height))
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .when(tool.subagent_status.is_some(), |el| {
                        el.pl(px(8.0))
                            .border_l_1()
                            .border_color(theme.accent.opacity(0.32))
                    })
                    .child(
                        chip_header_row(tool, theme, action_is_open, header_badge)
                            .id(SharedString::from(format!("{key}-hdr")))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let is_open = this
                                    .tool_details
                                    .entry(action_toggle_key.clone())
                                    .or_insert(false);
                                *is_open = !*is_open;
                                let is_open = *is_open;
                                if is_open
                                    && let Some((chat_id, part_id)) = &journal_fetch_target
                                    && !part_id.is_empty()
                                {
                                    this.spawn_journal_fetch(chat_id.clone(), part_id.clone(), cx);
                                }
                                cx.notify();
                            })),
                    );
                if open && action_is_open {
                    if let Some(invocation) = invocation.as_deref()
                        && !(detail.is_none() && journal_ready)
                    {
                        let copy = match invocation {
                            ToolDetail::Output {
                                lines,
                                truncated_by,
                            } => Some(copy_detail_button(
                                format!(
                                    "{}{}",
                                    lines
                                        .iter()
                                        .map(|line| line.as_ref())
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    if *truncated_by > 0 {
                                        format!("\n… {truncated_by} earlier lines omitted")
                                    } else {
                                        String::new()
                                    }
                                ),
                                SharedString::from(format!("{key}-input-copy")),
                                theme,
                            )),
                            _ => None,
                        };
                        action = action.child(detail_section_with_action(
                            "Input",
                            detail_body(invocation, None, theme),
                            copy,
                            theme,
                        ));
                    }
                    if let Some(detail) = detail.as_deref() {
                        let copy = match detail {
                            ToolDetail::Output {
                                lines,
                                truncated_by,
                            } => Some(copy_detail_button(
                                format!(
                                    "{}{}",
                                    lines
                                        .iter()
                                        .map(|line| line.as_ref())
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    if *truncated_by > 0 {
                                        format!("\n… {truncated_by} later lines omitted")
                                    } else {
                                        String::new()
                                    }
                                ),
                                SharedString::from(format!("{key}-output-copy")),
                                theme,
                            )),
                            _ => None,
                        };
                        action = action.child(detail_section_with_action(
                            if tool.is_error {
                                "Error output"
                            } else {
                                "Output"
                            },
                            detail_body(detail, detail_highlights[ix].clone(), theme),
                            copy,
                            theme,
                        ));
                    }
                    if let Some(live) = live.as_deref() {
                        let copy = match live {
                            ToolDetail::Output { lines, .. } => Some(copy_detail_button(
                                lines
                                    .iter()
                                    .map(|line| line.as_ref())
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                SharedString::from(format!("{key}-live-copy")),
                                theme,
                            )),
                            _ => None,
                        };
                        action = action.child(detail_section_with_action(
                            "Live output",
                            detail_body(live, None, theme),
                            copy,
                            theme,
                        ));
                    }
                    match (detail.is_none()).then_some(journal_fetch).flatten() {
                        Some(JournalDetail::Loading(_)) => {
                            action = action.child(
                                div()
                                    .h(px(BLOB_AFFORDANCE_HEIGHT))
                                    .flex_none()
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_faint)
                                    .child(SharedString::from("Loading request/response…")),
                            );
                        }
                        Some(JournalDetail::Ready { request, response }) => {
                            action = action
                                .child(detail_section(
                                    "Input",
                                    detail_body(request, None, theme),
                                    theme,
                                ))
                                .child(detail_section(
                                    "Output",
                                    detail_body(response, None, theme),
                                    theme,
                                ));
                        }
                        Some(JournalDetail::Unavailable) | None => {}
                    }
                    if let Some((blob_ref, label)) = affordance {
                        let loading = matches!(
                            self.blob_details.get(&blob_ref),
                            Some(BlobFetch::Loading(_))
                        );
                        let mut row = div()
                            .id(SharedString::from(format!("{key}-blob")))
                            .h(px(BLOB_AFFORDANCE_HEIGHT))
                            .flex_none()
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .text_size(px(10.5))
                            .text_color(theme.text_faint)
                            .child(label);
                        if !loading {
                            row = row
                                .cursor_pointer()
                                .hover(|s| s.text_color(theme.text_muted))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.spawn_blob_fetch(blob_ref.clone(), cx);
                                    cx.notify();
                                }));
                        }
                        action = action.child(row);
                    }
                }
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .ml(px(TOOL_ACTION_INDENT))
                            .w(px(1.0))
                            .flex_none()
                            .bg(crate::theme::ink(0.08)),
                    )
                    .child(
                        div()
                            .w(px(TOOL_ACTION_BRANCH))
                            .h(px(CHIP_HEIGHT))
                            .flex_none()
                            .flex()
                            .items_center()
                            .child(div().w_full().h(px(1.0)).bg(crate::theme::ink(0.12))),
                    )
                    .child(action)
                    .into_any_element()
            }));

        // Fold body: 200ms committed-height tween on an explicit activity
        // toggle only. Content growth never arms a new tween, and a settled
        // fold renders at its static height so virtualization cannot replay it.
        let animating = fold.epoch > 0
            && fold
                .toggled_at
                .is_some_and(|at| at.elapsed() < FOLD_TWEEN_WINDOW);
        let body: AnyElement = if animating {
            let from = fold.from;
            div()
                .overflow_hidden()
                .child(chips)
                .with_animation(
                    SharedString::from(format!("{row_id}-fold{}", fold.epoch)),
                    RESIZE.animation(),
                    move |el, t| el.h(px(motion::lerp(from, target, t))),
                )
                .into_any_element()
        } else {
            div()
                .overflow_hidden()
                .h(px(target))
                .child(chips)
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }
}

/// A sent message's text with its file-mention chips. The same recipe as the
/// markdown renderer's inline code (`flat_text_element`): chip ranges shape in
/// the mono font at monochrome `code_text`, [`StyledText`] supplies wrapped glyph
/// geometry through its layout handle, and a canvas paints the rounded
/// `code_wash` *beneath* the glyphs — so chips wrap, clip, and scroll exactly
/// like the text they decorate.
///
/// Per-frame cost while an assistant message streams below: shaping hits
/// gpui's line-layout cache (identical text + runs ⇒ reuse) and the underlay
/// repaints O(chips) quads — no layout work, no re-projection (spans were
/// computed once in [`rows_for_entry`]).
/// The user bubble's text: runs split at mention-chip boundaries (one plain
/// run when there are none), with the same selection machinery as rendered
/// markdown — the element registers into the frame's document-ordered
/// registry, so drags select, span into adjacent rows, and Cmd+C copies.
fn user_bubble_text(
    row_id: &SharedString,
    text: SharedString,
    mentions: Arc<Vec<crate::composer::SentMentionSpan>>,
    theme: &Theme,
) -> AnyElement {
    // Split runs at chip boundaries (spans are in order): body text keeps the
    // sans font, chips read as inline code. Size/line-height flow from the
    // bubble's div like every text child.
    let body_run = |len: usize| TextRun {
        len,
        font: gpui::font(theme.font_sans.clone()),
        color: theme.text,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let chip_run = |len: usize| TextRun {
        len,
        font: gpui::font(theme.font_mono.clone()),
        color: theme.code_text,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut runs = Vec::with_capacity(mentions.len() * 2 + 1);
    let mut at = 0;
    for span in mentions.iter() {
        if at < span.range.start {
            runs.push(body_run(span.range.start - at));
        }
        runs.push(chip_run(span.range.len()));
        at = span.range.end;
    }
    if at < text.len() {
        runs.push(body_run(text.len() - at));
    }
    let styled = StyledText::new(text.clone()).with_runs(runs);
    let layout = styled.layout().clone();
    let wash = theme.code_wash;
    let sel_key: std::sync::Arc<str> = format!("{row_id}:u").into();
    let sel_theme = theme.clone();
    let underlay = canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            for span in mentions.iter() {
                for rect in render::range_rects(&layout, &span.range, 0.0, 2.0) {
                    window.paint_quad(quad(
                        rect,
                        px(5.0),
                        wash,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
            render::paint_text_selection(window, &sel_key, &text, &layout, &sel_theme);
        },
    )
    .absolute()
    .size_full();
    div()
        .relative()
        .child(underlay)
        .child(styled)
        .into_any_element()
}

/// One action an error chip offers, decided by [`error_action`].
#[derive(Clone, Copy)]
enum ErrorUiAction {
    Accounts,
    ModelPicker,
    Retry,
    CopyLogs,
}

/// Exactly one action per error kind (spec): Auth → Comptes,
/// Billing/ModelUnavailable → model picker, CliCrash → copy the logs, and
/// Réessayer whenever the error is retryable (RateLimit/Overloaded/Network
/// by construction, plus Timeout and the generic empty-turn guard).
/// Anything else renders no button — Details alone.
fn error_action(
    kind: &komet_proto::ErrorKind,
    retryable: bool,
) -> Option<(&'static str, ErrorUiAction)> {
    use komet_proto::ErrorKind as K;
    match kind {
        K::Auth => Some(("Comptes", ErrorUiAction::Accounts)),
        K::Billing | K::ModelUnavailable => Some(("Changer de modèle", ErrorUiAction::ModelPicker)),
        K::CliCrash => Some(("Copier les logs", ErrorUiAction::CopyLogs)),
        _ if retryable => Some(("Réessayer", ErrorUiAction::Retry)),
        _ => None,
    }
}

impl Transcript {
    /// Human label for a structured terminal cause. French, matching the error
    /// chip's other actions; the raw enum stays available to logs and tests.
    fn run_cause_label(cause: komet_proto::RunCause) -> &'static str {
        use komet_proto::RunCause;
        match cause {
            RunCause::Auth => "Authentification",
            RunCause::Billing => "Facturation",
            RunCause::RateLimit => "Limite de débit",
            RunCause::Overloaded => "Service surchargé",
            RunCause::ModelUnavailable => "Modèle indisponible",
            RunCause::Network => "Réseau",
            RunCause::Config => "Configuration",
            RunCause::Protocol => "Protocole",
            RunCause::Process => "Processus",
            RunCause::Crash => "Crash",
            RunCause::Timeout => "Délai dépassé",
            RunCause::Cancelled => "Annulé",
            RunCause::EngineRestart => "Redémarrage du moteur",
            RunCause::Unknown => "Inconnue",
        }
    }
    /// Error chip with a « Détails » toggle (raw CLI text) and the kind's
    /// action button. Navigation/retry actions dispatch window actions the
    /// shell handles (it owns settings, composer, and pickers); copy runs
    /// inline. Unknown kinds without detail render today's plain chip.
    #[allow(clippy::too_many_arguments)]
    fn render_error_chip(
        &mut self,
        row_id: &SharedString,
        message: &SharedString,
        kind: &komet_proto::ErrorKind,
        detail: &Option<String>,
        retryable: bool,
        cause: Option<komet_proto::RunCause>,
        exit_code: Option<i32>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail_text = detail.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let expanded = self.error_details.contains(row_id);
        let action = error_action(kind, retryable);

        let mut card = div()
            .py(px(4.0))
            .w_full()
            .child(error_chip(message.clone(), theme));

        if detail_text.is_some() || action.is_some() || cause.is_some() || exit_code.is_some() {
            let mut bar = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(10.0))
                .pt(px(4.0));
            if cause.is_some() || exit_code.is_some() {
                let mut label = String::new();
                if let Some(cause) = cause {
                    label.push_str("Cause : ");
                    label.push_str(Self::run_cause_label(cause));
                }
                if let Some(code) = exit_code {
                    if !label.is_empty() {
                        label.push_str(" · ");
                    }
                    label.push_str(&format!("code {code}"));
                }
                bar = bar.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(label)),
                );
            }
            if detail_text.is_some() {
                let key = row_id.clone();
                let label: SharedString = (if expanded { "Masquer" } else { "Détails" }).into();
                bar = bar.child(
                    div()
                        .id(SharedString::from(format!("error-details-{key}")))
                        .cursor_pointer()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.error_details.remove(&key) {
                                this.error_details.insert(key.clone());
                            }
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            if let Some((label, act)) = action {
                let copy_text = format!("{message}\n{}", detail_text.unwrap_or(""));
                bar = bar.child(
                    div()
                        .id(SharedString::from(format!("error-action-{row_id}")))
                        .cursor_pointer()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .on_click(move |_, window: &mut Window, cx: &mut App| {
                            cx.stop_propagation();
                            match act {
                                ErrorUiAction::CopyLogs => {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_text.clone(),
                                    ));
                                }
                                ErrorUiAction::Accounts => {
                                    window.dispatch_action(Box::new(ErrorOpenAccounts), cx);
                                }
                                ErrorUiAction::ModelPicker => {
                                    window.dispatch_action(Box::new(ErrorOpenModelPicker), cx);
                                }
                                ErrorUiAction::Retry => {
                                    window.dispatch_action(Box::new(ErrorRetryTurn), cx);
                                }
                            }
                        })
                        .child(SharedString::from(label)),
                );
            }
            card = card.child(bar);
        }

        if expanded && let Some(raw) = detail_text {
            card = card.child(
                div()
                    .mx(px(10.0))
                    .mt(px(4.0))
                    .rounded(px(6.0))
                    .bg(crate::theme::ink(0.04))
                    .px(px(8.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(raw.to_owned())),
            );
        }
        card.into_any_element()
    }

    /// The compaction marker: one quiet line per boundary, its recap behind a
    /// disclosure. The recap TEXT is deliberately not in the doc by default
    /// (`CompactionSummaryPolicy::JournalOnly`) — it lives in the host's run
    /// journal, so expanding fetches it (`GetCompactionSummary`) and a viewer
    /// who cannot read that journal is told so, rather than shown an empty
    /// panel that looks like a bug.
    #[allow(clippy::too_many_arguments)]
    fn render_compaction_row(
        &mut self,
        row_id: &SharedString,
        compaction_id: &SharedString,
        status: komet_proto::CompactionStatus,
        trigger: Option<&str>,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        error: Option<&str>,
        summary: Option<&str>,
        summary_bytes: Option<u64>,
        summary_in_journal: bool,
        created_at: i64,
        live: bool,
        window: &mut Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use komet_proto::CompactionStatus as S;
        let line = compaction_line(status, trigger, tokens_before, tokens_after, created_at);
        let failed = matches!(status, S::Failed);
        let has_recap = compaction_has_recap(summary, summary_in_journal);
        let expanded = has_recap && self.recaps_open.contains(row_id);

        let mut card = div().py(px(4.0)).w_full().flex().flex_col().gap(px(4.0));

        let wave = live.then(|| {
            motion::pulse_wave(motion::pulse_delta(
                &motion::KOMET_PULSE,
                cx.entity_id(),
                window,
                cx,
            ))
        });
        let mut head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .px(px(10.0))
            .child(
                crate::icons::icon(crate::icons::ARCHIVE_UP_MINIMALISTIC)
                    .size(px(13.0))
                    .flex_none()
                    .text_color(if failed {
                        theme.danger
                    } else {
                        theme.text_faint
                    })
                    .when_some(wave, |el, wave| el.opacity(0.45 + 0.55 * wave)),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(if failed {
                        theme.danger
                    } else {
                        theme.text_muted
                    })
                    .child(SharedString::from(line)),
            );

        if has_recap {
            let key = row_id.clone();
            let label: SharedString = (if expanded { "Hide recap" } else { "Recap" }).into();
            let fetch = if summary.is_none() && summary_in_journal {
                self.chat_id
                    .as_ref()
                    .map(|chat_id| (chat_id.clone(), compaction_id.to_string()))
            } else {
                None
            };
            head = head.child(
                div()
                    .id(SharedString::from(format!("recap-toggle-{key}")))
                    .flex_none()
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .text_color(theme.text_faint)
                    .hover(|s| s.text_color(theme.text_muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let opening = !this.recaps_open.remove(&key);
                        if opening {
                            this.recaps_open.insert(key.clone());
                            if let Some((chat_id, compaction_id)) = &fetch {
                                this.spawn_recap_fetch(chat_id.clone(), compaction_id.clone(), cx);
                            }
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        card = card.child(head);

        // A failed boundary's reason is part of the marker, not a disclosure:
        // it explains why the line says "failed".
        if failed && let Some(error) = error.map(str::trim).filter(|e| !e.is_empty()) {
            card = card.child(
                div()
                    .px(px(10.0))
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(error.to_owned())),
            );
        }

        if expanded {
            let body: Option<(AnyElement, bool)> = if let Some(text) = summary {
                Some((recap_text(text, theme), false))
            } else {
                let cached = self
                    .chat_id
                    .as_ref()
                    .map(|chat_id| Self::recap_key(chat_id, compaction_id))
                    .and_then(|key| self.compaction_recaps.get(&key));
                match cached {
                    Some(CompactionRecap::Ready(text)) => Some((recap_text(text, theme), false)),
                    Some(CompactionRecap::Unavailable) => Some((
                        recap_note(
                            &summary_bytes
                                .map(|bytes| {
                                    format!(
                                        "The recap ({bytes} B) is in the host's run journal — this device cannot read it."
                                    )
                                })
                                .unwrap_or_else(
                                    || "The recap is in the host's run journal — this device cannot read it."
                                        .to_string()
                                ),
                            theme,
                        ),
                        true,
                    )),
                    // Loading, or the click's spawn has not landed yet: say
                    // something rather than render a blank panel.
                    Some(CompactionRecap::Loading(_)) | None => {
                        Some((recap_note("Fetching the recap from the host…", theme), true))
                    }
                }
            };
            if let Some((body, muted)) = body {
                card = card.child(
                    div()
                        .mx(px(10.0))
                        .rounded(px(6.0))
                        .bg(crate::theme::ink(0.04))
                        .px(px(8.0))
                        .py(px(6.0))
                        .when(muted, |el| el.text_color(theme.text_faint))
                        .child(body),
                );
            }
        }
        card.into_any_element()
    }
}

/// The recap body: the agent's own prose, wrapped, mono-free. Kept as plain
/// text (like the error chip's raw detail) — it is a summary OF the thread,
/// not thread content to re-parse and re-highlight.
fn recap_text(text: &str, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_size(px(12.0))
        .line_height(px(17.0))
        .text_color(theme.text_muted)
        .child(SharedString::from(text.to_owned()))
        .into_any_element()
}

/// A recap state that is not the recap itself (loading, journal unreachable).
fn recap_note(text: &str, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_size(px(11.5))
        .line_height(px(16.0))
        .text_color(theme.text_faint)
        .child(SharedString::from(text.to_owned()))
        .into_any_element()
}

/// The transcript ErrorChip — a port of komet chat-view.tsx `ErrorChip`
/// (34px-minimum row, `rounded-[10px] border border-red-400/[0.16]
/// bg-red-400/[0.05] px-2 text-[12px]`) with a 20px red-washed tile holding a
/// 12px DangerTriangle (`bg-red-400/[0.12] text-red-300/80`), a medium
/// "Error" label, then the human message at `text-foreground/80` — a subtle
/// red-tinted wash, never a bare red-stroke box. Unlike the web port, the
/// message WRAPS instead of truncating: startup-crash errors carry the
/// agent's exit status and stderr, and a one-line ellipsis was exactly what
/// made the npm fatal-fs-error case undiagnosable from the screenshot.
pub(crate) fn error_chip(message: SharedString, theme: &Theme) -> AnyElement {
    let red_300 = theme.danger_muted; // tailwind red-300
    let danger = theme.danger; // red-400
    div()
        .py(px(4.0))
        .w_full()
        .child(
            div()
                .min_h(px(34.0))
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .rounded(px(10.0))
                .border_1()
                .border_color(danger.opacity(0.16))
                .bg(danger.opacity(0.05))
                .px(px(8.0))
                .py(px(7.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .size(px(20.0))
                        .rounded(px(6.0))
                        .bg(danger.opacity(0.12))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                                .size(px(12.0))
                                .text_color(red_300.opacity(0.8)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(red_300.opacity(0.8))
                        .child(SharedString::from("Error")),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_color(theme.text.opacity(0.8))
                        .child(message),
                ),
        )
        .into_any_element()
}

pub(crate) fn question_row(
    header: SharedString,
    question: SharedString,
    source: komet_proto::QuestionSource,
    status: QuestionStatus,
    responses: &[komet_doc::InputResponse],
    secret_question_ids: &[String],
    theme: &Theme,
) -> AnyElement {
    let source_label = match source {
        komet_proto::QuestionSource::Native => "Agent question",
        komet_proto::QuestionSource::Elicitation => "Agent elicitation",
        komet_proto::QuestionSource::PermissionShaped => "Question via permission",
    };
    let mut card = div()
        .py(px(4.0))
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(crate::theme::hairline(0.08))
        .bg(crate::theme::ink(0.045))
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(SharedString::from(source_label))
                .child(div().flex_1())
                .child(SharedString::from(match status {
                    QuestionStatus::Answered => "Answered",
                    QuestionStatus::RunEnded => "Run ended",
                    QuestionStatus::Awaiting => "Awaiting answer",
                })),
        )
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(header),
        );
    if !question.is_empty() {
        card = card.child(
            div()
                .text_size(px(12.0))
                .text_color(theme.text.opacity(0.82))
                .child(question),
        );
    }
    for response in responses {
        let answer_text = response
            .answers
            .iter()
            .map(|answer| {
                if secret_question_ids
                    .iter()
                    .any(|id| id == &answer.question_id)
                {
                    "••••••".to_owned()
                } else {
                    answer
                        .free_text
                        .clone()
                        .unwrap_or_default()
                        .chars()
                        .chain(if answer.free_text.is_some() && !answer.labels.is_empty() {
                            Some(' ')
                        } else {
                            None
                        })
                        .collect::<String>()
                        + &answer.labels.join(", ")
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let answer_text = if answer_text.is_empty() {
            // An empty answer set is a cancel/decline (Escape, a turn ending,
            // a reaped run) — say that, not "nothing happened".
            "(cancelled — no answer sent)".to_owned()
        } else {
            answer_text
        };
        let mark = if response.applied {
            " · delivered to agent"
        } else {
            " · concurrent answer"
        };
        card = card.child(
            div()
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{}{}{}",
                    answer_text, mark, response.device
                ))),
        );
    }
    card.into_any_element()
}

fn permission_choice_label(choice: &komet_proto::PermissionChoice) -> &'static str {
    match choice {
        komet_proto::PermissionChoice::Allow => "Allow",
        komet_proto::PermissionChoice::AllowAlways { .. } => "Allow always",
        komet_proto::PermissionChoice::Deny => "Deny",
    }
}

pub(crate) fn permission_row(
    summary: SharedString,
    resolved: bool,
    decision: Option<&komet_proto::PermissionChoice>,
    decided_by: Option<&str>,
    decided_at: Option<i64>,
    tool_call_id: Option<&str>,
    theme: &Theme,
) -> AnyElement {
    let outcome = decision
        .map(permission_choice_label)
        .unwrap_or(if resolved {
            "No decision recorded"
        } else {
            "Awaiting decision"
        });
    let mut card = div()
        .py(px(4.0))
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(crate::theme::hairline(0.08))
        .bg(crate::theme::ink(0.045))
        .px(px(10.0))
        .py(px(8.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(
                    if matches!(decision, Some(komet_proto::PermissionChoice::Deny)) {
                        theme.danger
                    } else {
                        theme.text_muted
                    },
                )
                .child(SharedString::from(format!("Permission · {outcome}"))),
        );
    card = card.child(
        div()
            .text_size(px(12.5))
            .text_color(theme.text)
            .child(summary),
    );
    if let Some(tool_call_id) = tool_call_id {
        card = card.child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .child(SharedString::from(format!("Tool call {tool_call_id}"))),
        );
    }
    if decided_by.is_some() || decided_at.is_some() {
        let time = decided_at
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|date| date.format("%H:%M").to_string());
        let metadata = match (decided_by, time.as_deref()) {
            (Some(device), Some(time)) => format!("{device} · {time}"),
            (Some(device), None) => device.to_owned(),
            (None, Some(time)) => time.to_owned(),
            (None, None) => String::new(),
        };
        card = card.child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .child(SharedString::from(metadata)),
        );
    }
    card.into_any_element()
}

/// The one-line marker for a compaction boundary: what happened, how much it
/// squeezed, why, and when — each segment only when the agent actually said
/// it. No invented numbers: an unknown `tokens_after` renders `165k → ?`, and
/// an unknown `tokens_before` drops the token segment entirely rather than
/// guessing from the gauge (the gauge is a different measurement, and a later
/// native reading can fill the field in without rewriting history here).
pub(crate) fn compaction_line(
    status: komet_proto::CompactionStatus,
    trigger: Option<&str>,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
    created_at: i64,
) -> String {
    use komet_proto::CompactionStatus as S;
    let head = match status {
        S::InProgress => "Compacting context",
        S::Completed => "Context compacted",
        S::Failed => "Context compaction failed",
        S::Cancelled => "Context compaction cancelled",
    };
    let mut segments = vec![head.to_string()];
    if let Some(before) = tokens_before {
        let after = match tokens_after {
            Some(after) => komet_proto::format_tokens(after),
            None => "?".to_string(),
        };
        segments.push(format!("{} → {after}", komet_proto::format_tokens(before)));
    }
    if let Some(trigger) = trigger.map(str::trim).filter(|t| !t.is_empty()) {
        segments.push(trigger.to_owned());
    }
    if let Some(at) = chrono::DateTime::from_timestamp_millis(created_at) {
        segments.push(at.format("%H:%M").to_string());
    }
    segments.join(" · ")
}

/// Whether a boundary still has a recap to show: text already in the doc
/// (`SummaryInDoc`), or a complete one in the host's journal. A cycle that
/// produced no summary gets no affordance — the arrow alone is the story.
fn compaction_has_recap(summary: Option<&str>, summary_in_journal: bool) -> bool {
    summary.is_some() || summary_in_journal
}

/// A small glyph standing in for the tool's icon (komet uses an icon set; a
/// quiet monochrome character keeps the tile without shipping SVGs).
/// The glyph for a tool call (komet tool-chip.tsx `toolIcon`, Solar set).
fn tool_icon_spec(call: &ToolCall) -> (&'static str, Option<gpui::Hsla>) {
    match call {
        ToolCall::Exec { .. } => (crate::icons::COMMAND, None),
        ToolCall::ReadFile { path }
        | ToolCall::WriteFile { path, .. }
        | ToolCall::EditFile { path, .. } => crate::icons::file_icon_for_path(path),
        ToolCall::ApplyPatch { path, .. } => path
            .as_deref()
            .map(crate::icons::file_icon_for_path)
            .unwrap_or((crate::icons::DOCUMENT, None)),
        ToolCall::Search { .. } => (crate::icons::MAGNIFER, None),
        ToolCall::Glob { .. } => (crate::icons::FOLDER_WITH_FILES, None),
        ToolCall::WebFetch { .. } | ToolCall::WebSearch { .. } => (crate::icons::GLOBAL, None),
        ToolCall::Todo { .. } => (crate::icons::CHECKLIST, None),
        ToolCall::Mcp { .. } | ToolCall::Unknown { .. } => (crate::icons::WIDGET, None),
    }
}

/// The body of an expanded chip card, under the header's separator. Diffs
/// render through the changes pane's section body — the real component, with
/// hunk headers, dual line-number gutters, accent bars, row washes, and
/// syntax runs — so an inline tool diff is indistinguishable from the
/// checkout diff sidebar. Output renders as a code block: verbatim mono
/// lines, indentation intact, counted-tail truncation.
pub(crate) fn detail_body(
    detail: &ToolDetail,
    diff_highlights: Option<Arc<crate::changes::DiffHighlights>>,
    theme: &Theme,
) -> AnyElement {
    let body = div().w_full().min_w_0().flex().flex_col().overflow_hidden();
    match detail {
        ToolDetail::Diff { file, .. } => body
            .child(crate::changes::render_file_body_with_syntax(
                file,
                diff_highlights,
                theme,
            ))
            .into_any_element(),
        ToolDetail::Stats { stats } => body
            .py(px(6.0))
            .font_family(theme.font_mono.clone())
            .text_size(px(11.5))
            .children(stats.iter().map(|stat| {
                div()
                    .h(px(OUTPUT_LINE_HEIGHT))
                    .w_full()
                    .min_w_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(theme.text.opacity(0.85))
                            .child(SharedString::from(stat.path.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme.success)
                            .child(SharedString::from(format!("+{}", stat.additions))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme.danger)
                            .child(SharedString::from(format!("−{}", stat.deletions))),
                    )
            }))
            .into_any_element(),
        ToolDetail::Output {
            lines,
            truncated_by,
        } => {
            if let Some(structured) = structured_output(detail) {
                let rows: Vec<(String, String, _)> = match structured {
                    StructuredOutput::Json(value) => {
                        let mut tree = Vec::new();
                        json_tree_rows(&value, 0, &mut tree);
                        tree.into_iter()
                            .map(|(depth, key, value, tint)| {
                                let color = match tint {
                                    JsonTint::Neutral => theme.text_muted,
                                    JsonTint::String => theme.success,
                                    JsonTint::Number => theme.accent,
                                    JsonTint::Boolean => theme.warning_muted,
                                };
                                (format!("{}{}", "  ".repeat(depth), key), value, color)
                            })
                            .collect()
                    }
                    StructuredOutput::Csv(rows) => {
                        let rows = rows.into_iter().take(17).enumerate();
                        rows.map(|(row_ix, row)| {
                            let is_header = row_ix == 0;
                            (
                                row.join("  │  "),
                                String::new(),
                                if is_header {
                                    theme.accent
                                } else {
                                    theme.text.opacity(0.82)
                                },
                            )
                        })
                        .collect()
                    }
                    StructuredOutput::Checklist(items) => items
                        .into_iter()
                        .map(|(mark, text)| {
                            let tint = match mark {
                                '✓' => theme.success,
                                '+' => theme.accent,
                                '−' => theme.danger,
                                _ => theme.text_muted,
                            };
                            (format!("{mark}  {text}"), String::new(), tint)
                        })
                        .collect(),
                    StructuredOutput::Tests(items) => items
                        .into_iter()
                        .map(|(passed, text)| {
                            (
                                if passed { "✓" } else { "✕" }.to_string(),
                                text,
                                if passed { theme.success } else { theme.danger },
                            )
                        })
                        .collect(),
                };
                body.py(px(6.0))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(11.5))
                    .children(rows.into_iter().map(|(label, value, tint)| {
                        div()
                            .h(px(OUTPUT_LINE_HEIGHT))
                            .w_full()
                            .min_w_0()
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_color(tint)
                                    .child(SharedString::from(label)),
                            )
                            .when(!value.is_empty(), |row| {
                                row.child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_color(theme.text.opacity(0.82))
                                        .child(SharedString::from(value)),
                                )
                            })
                    }))
                    .into_any_element()
            } else {
                body.py(px(6.0))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(11.5))
                    .children(lines.iter().map(|line| {
                        div()
                            .h(px(OUTPUT_LINE_HEIGHT))
                            .w_full()
                            .min_w_0()
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .text_color(theme.text.opacity(0.85))
                            .child(div().w_full().min_w_0().truncate().child(line.clone()))
                    }))
                    .when(*truncated_by > 0, |block| {
                        block.child(
                            div()
                                .h(px(OUTPUT_LINE_HEIGHT))
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(SharedString::from(format!("… {truncated_by} more lines"))),
                        )
                    })
                    .into_any_element()
            }
        }
    }
}

/// One tool action row: icon, operation, concise target, and completion state.
/// `badge` is the caller's — a spawn chip's lifecycle badge, which is also the
/// click target that opens the child's transcript, and so belongs to whichever
/// view owns the click ([`crate::subagent::subagent_badge`] builds the styling).
/// It is generic because that click handler is what makes a badge
/// `Stateful<Div>` rather than the plain `Div` the builder returns.
pub(crate) fn chip_header_row<B: gpui::IntoElement + 'static>(
    tool: &ToolItem,
    theme: &Theme,
    open: bool,
    badge: Option<B>,
) -> gpui::Div {
    let (state_label, state_tint) = if tool.is_error {
        ("Failed", theme.danger)
    } else if tool.resolved {
        ("Done", theme.success)
    } else {
        ("Running", theme.busy)
    };
    div()
        .h(px(CHIP_HEIGHT))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .text_size(px(12.0))
        .child({
            let (icon_path, icon_tint) = tool_icon_spec(&tool.call);
            crate::icons::icon(icon_path)
                .size(px(14.0))
                .flex_none()
                .text_color(icon_tint.unwrap_or(theme.text_muted))
        })
        .child(
            div()
                .flex_none()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(SharedString::from(tool.chip_label)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(if tool.is_error {
                    theme.danger
                } else if tool.resolved {
                    theme.text.opacity(0.85)
                } else {
                    theme.text_muted
                })
                .child(tool.chip_detail.clone()),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(state_tint)
                .child(SharedString::from(state_label)),
        )
        .when_some(tool.call.subagent_model(), |row, model| {
            row.child(
                div()
                    .flex_none()
                    .h(px(18.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(theme.text_faint)
                    .child(SharedString::from(model.to_owned())),
            )
        })
        .when_some(badge, |row, badge| row.child(badge))
        .child(
            crate::icons::icon(if open {
                crate::icons::ALT_ARROW_DOWN
            } else {
                crate::icons::ALT_ARROW_RIGHT
            })
            .size(px(13.0))
            .flex_none()
            .text_color(theme.text_muted),
        )
}

fn entry_fingerprint(entry: &SessionMessageEntry, pending: bool) -> u64 {
    let mut acc: Vec<u8> = Vec::with_capacity(entry.parts.len() * 8 + 16);
    acc.extend_from_slice(entry.id.as_bytes());
    acc.push(match entry.status {
        None => 0,
        Some(MessageStatus::Streaming) => 1,
        Some(MessageStatus::Complete) => 2,
        Some(MessageStatus::Aborted) => 3,
    });
    acc.push(pending as u8);
    for part in &entry.parts {
        acc.extend_from_slice(part.id().as_bytes());
        acc.extend_from_slice(&(part.byte_len() as u64).to_le_bytes());
        if let MessagePart::Tool {
            is_error,
            resolved,
            subagent_status,
            subagent_duration_ms,
            subagent_tool_count,
            ..
        } = part
        {
            acc.push(*is_error as u8 | (*resolved as u8) << 1);
            acc.push(subagent_status_code(*subagent_status));
            // The chip's one terminal write has to re-splice the row: it is the
            // only moment a spawn chip gains its numbers, and a stale fingerprint
            // would keep rendering "running" over a doc that says otherwise.
            acc.extend_from_slice(&subagent_duration_ms.unwrap_or(u64::MAX).to_le_bytes());
            acc.extend_from_slice(&subagent_tool_count.unwrap_or(u64::MAX).to_le_bytes());
        }
        match part {
            MessagePart::Input {
                resolved,
                source,
                responses,
                ..
            } => {
                acc.push(0x10 | *resolved as u8);
                acc.push(match source {
                    komet_proto::QuestionSource::Native => 0,
                    komet_proto::QuestionSource::Elicitation => 1,
                    komet_proto::QuestionSource::PermissionShaped => 2,
                });
                acc.extend_from_slice(format!("{responses:?}").as_bytes());
            }
            MessagePart::Permission {
                resolved,
                decision,
                decided_by,
                decided_at,
                ..
            } => {
                acc.push(0x20 | *resolved as u8);
                acc.extend_from_slice(
                    format!("{decision:?}{decided_by:?}{decided_at:?}").as_bytes(),
                );
            }
            // A compaction part refines in place (status, then tokens, then
            // the recap), and `byte_len` only sees its summary/trigger text —
            // so the fields the line renders have to be in the fingerprint,
            // or the cached row never rebuilds.
            MessagePart::Compaction {
                status,
                trigger,
                tokens_before,
                tokens_after,
                error,
                summary_bytes,
                summary_in_journal,
                ..
            } => {
                acc.extend_from_slice(
                    format!(
                        "{status:?}{trigger:?}{tokens_before:?}{tokens_after:?}{error:?}\
                         {summary_bytes:?}{summary_in_journal}"
                    )
                    .as_bytes(),
                );
            }
            _ => {}
        }
    }
    fnv1a(&acc)
}

impl Render for Transcript {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _child = crate::perf::child_frame(crate::perf::ChildView::Transcript);
        if self.context_menu_focus_pending && self.context_menu.is_open() {
            self.context_menu_focus_pending = false;
            window.focus(&self.context_menu_focus, cx);
        }
        if self.attachment_preview_focus_pending && self.attachment_preview.is_some() {
            self.attachment_preview_focus_pending = false;
            window.focus(&self.attachment_preview_focus, cx);
        }
        // Live row ids let `perf` prune counters of rows that disappeared;
        // skipped entirely when the window-stats knob is off.
        if crate::perf::rows_enabled() {
            let ids: Vec<&str> = self.rows().iter().map(|row| row.id.as_ref()).collect();
            crate::perf::rows_live(&ids);
        }
        // Release gpui-side decoded copies of any images the attachment LRU
        // evicted since the last frame (no-op when nothing was evicted).
        crate::attachments::flush_evicted(Some(window), cx);
        // Own-turn driver: measurements are only authoritative after layout,
        // so reservation sizing, the send glide, and the outgrown-handoff
        // each advance at most once per requested frame. Scheduled on every
        // frame while an anchor is live (not just on kicks) so viewport
        // resizes and streaming growth re-derive the reservation; the step
        // only notifies on change, so a settled hold schedules no next frame.
        if (self.own_turn.is_some() || self.own_turn_kick) && !self.own_turn_scheduled {
            self.own_turn_scheduled = true;
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                entity
                    .update(cx, |this: &mut Transcript, cx| {
                        this.own_turn_scheduled = false;
                        this.step_own_turn(cx);
                    })
                    .ok();
            });
        }
        // Spring driver: one on_next_frame callback at a time; each tick
        // notifies, which re-enters render and schedules the next frame until
        // the spring parks. Reduced motion never schedules (sync snaps).
        if self.pinned
            && !motion::reduced_motion(cx)
            && !self.spring_scheduled
            && self.spring_should_run()
        {
            self.spring_scheduled = true;
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                entity
                    .update(cx, |this: &mut Transcript, cx| {
                        this.spring_scheduled = false;
                        this.step_spring(cx);
                    })
                    .ok();
            });
        }
        let rail = self.render_rail(cx);
        let context_theme = Theme::of(cx).clone();
        let context_menu = self.render_context_menu(&context_theme, cx);
        // The scroll-to-bottom pill is rendered by the SHELL (conversation
        // region overlay): it must float just above the composer and paint
        // OVER the bottom fade gradient, which is a later sibling of this
        // outlet — an overlay here would be tinted by the fade.
        let root = div()
            .relative()
            .size_full()
            .min_h_0()
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            // FIRST child ⇒ paints first: clears the frame's markdown text-
            // selection registry before any row's text elements re-register
            // (document paint order = selection order; see markdown/render.rs).
            .child(crate::markdown::render::selection_frame_reset())
            .child(
                list(self.list.clone(), cx.processor(Self::render_row))
                    .size_full()
                    .with_sizing_behavior(gpui::ListSizingBehavior::Auto),
            )
            .child(rail)
            .children(context_menu);
        // Full-size viewer for a clicked user-bubble thumbnail
        // (AttachmentPreviewDialog: bare lightbox, click closes).
        if let Some(preview) = self.attachment_preview.clone() {
            let weak = cx.weak_entity();
            return root.child(crate::attachments::lightbox(
                window.viewport_size(),
                &preview,
                &self.attachment_preview_focus,
                move |_, cx| {
                    weak.update(cx, |this, cx| {
                        this.attachment_preview = None;
                        this.pending_attachment_preview = None;
                        cx.notify();
                    })
                    .ok();
                },
            ));
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use komet_doc::MessagePart;

    #[test]
    fn only_safe_workspace_paths_are_openable_from_tool_chips() {
        for path in [
            "/home/user/.komet/uploads/image.png",
            "../outside.rs",
            "src/../outside.rs",
            ".git/config",
            "C:/repo/src/main.rs",
            "src\\main.rs",
        ] {
            assert!(!is_workspace_relative_tool_path(path), "{path}");
        }
        assert!(is_workspace_relative_tool_path("crates/ui/src/main.rs"));
    }

    // ---- streaming parse wiring (the transcript side, not the parser) ----

    #[test]
    fn live_row_parse_work_is_bounded_per_commit() {
        // Drive the EXACT wiring `rows_for` uses (`parse_for_row`) with the
        // prefix-extending commit snapshots the doc watch delivers, and prove
        // the per-commit parse work stays O(reparsed tail): a full-reparse
        // wiring would feed ~N/2 × final_len bytes through the parser across N
        // commits; the incremental path stays within a small multiple of the
        // final length regardless of N.
        let mut live_parsers = HashMap::new();
        let mut tree_cache = HashMap::new();
        let paragraph = "A paragraph of streaming prose that keeps arriving.\n\n";
        let commits = 120usize;
        let mut text = String::new();
        let mut total_parsed = 0usize;
        for i in 0..commits {
            // Each commit appends ~half a paragraph (crosses block boundaries).
            let chunk = &paragraph[..paragraph.len() / 2];
            text.push_str(if i % 2 == 0 {
                chunk
            } else {
                &paragraph[paragraph.len() / 2..]
            });
            let (tree, outcome) =
                parse_for_row(true, "e1#p1", &text, &mut live_parsers, &mut tree_cache);
            assert!(!tree.blocks.is_empty());
            let ParseOutcome::Incremental {
                parsed_bytes,
                stable_prefix_blocks,
            } = outcome
            else {
                panic!("streaming commit must take the incremental path");
            };
            total_parsed += parsed_bytes;
            // Per commit: never a full reparse once the doc has grown past the
            // tail window (last two complete blocks + the partial trailing
            // one + the delta ≤ 3 paragraphs here).
            assert!(
                parsed_bytes <= 3 * paragraph.len(),
                "commit {i}: parsed {parsed_bytes} bytes — not bounded by the tail window"
            );
            // The stable prefix grows with the doc — settled blocks are never
            // re-touched (this is what keeps render caches valid).
            assert!(stable_prefix_blocks + 2 >= tree.blocks.len().saturating_sub(1));
        }
        // Across the whole stream: work is commits × O(tail), an order of
        // magnitude under the ~commits × len/2 a full-reparse wiring costs.
        let final_len = text.len();
        let full_reparse_cost = commits * final_len / 2;
        assert!(total_parsed <= commits * 3 * paragraph.len());
        assert!(
            total_parsed * 10 < full_reparse_cost,
            "total parsed {total_parsed} vs full-reparse ~{full_reparse_cost}"
        );

        // Live→complete handoff: the completed part adopts the live parser's
        // exact tree without parsing a single byte.
        let (_, outcome) = parse_for_row(false, "e1#p1", &text, &mut live_parsers, &mut tree_cache);
        assert_eq!(outcome, ParseOutcome::Handoff);
        // And the settled cache serves repeats with no work at all.
        let (_, outcome) = parse_for_row(false, "e1#p1", &text, &mut live_parsers, &mut tree_cache);
        assert_eq!(outcome, ParseOutcome::Cached);
    }

    // ---- stick-to-bottom spring ----

    #[test]
    fn spring_converges_to_a_fixed_target() {
        let mut spring = StickSpring::new();
        let target = 400.0;
        let mut pos = 0.0;
        let mut frames = 0;
        while pos < target && frames < 600 {
            pos = spring.step(pos, target, 1.0);
            frames += 1;
        }
        assert_eq!(pos, target, "spring must land exactly on the target");
        assert!(
            frames < 300,
            "400px should converge within 5s of frames, took {frames}"
        );
        // Once landed it stays landed (and idles out).
        for _ in 0..120 {
            pos = spring.step(pos, target, 1.0);
            assert_eq!(pos, target);
        }
        assert!(spring.is_idle(), "no residual motion at rest");
    }

    #[test]
    fn spring_never_overshoots_or_oscillates() {
        let mut spring = StickSpring::new();
        let target = 250.0;
        let mut pos = 0.0;
        let mut last = pos;
        for _ in 0..600 {
            pos = spring.step(pos, target, 1.0);
            assert!(pos <= target, "overshoot: {pos} > {target}");
            assert!(
                pos >= last - 1e-3,
                "oscillation: position moved backwards {last} -> {pos}"
            );
            last = pos;
        }
        assert_eq!(pos, target);
    }

    #[test]
    fn spring_feed_forward_tracks_constant_growth() {
        // Target grows 2px/frame (≈120px/s — a typical stream). After warmup
        // the EMA feed-forward must carry the viewport at the same rate with a
        // bounded, stable lag — a glide, not 0,0,0,Npx steps.
        let growth = 2.0;
        let mut spring = StickSpring::new();
        let mut target = 600.0;
        let mut pos = 600.0;
        let mut deltas: Vec<f32> = Vec::new();
        for frame in 0..400 {
            target += growth;
            let next = spring.step(pos, target, 1.0);
            if frame >= 200 {
                deltas.push(next - pos);
            }
            pos = next;
        }
        // Steady state: per-frame movement ≈ growth rate…
        let mean = deltas.iter().sum::<f32>() / deltas.len() as f32;
        assert!(
            (mean - growth).abs() < 0.2,
            "steady-state speed {mean} should track growth {growth}"
        );
        // …with no stepping (every frame moves, none jumps).
        for d in &deltas {
            assert!(*d > 0.0, "viewport stalled mid-stream");
            assert!(*d < growth * 3.0, "viewport jumped: {d}px in one frame");
        }
        // The EMA growth estimate itself has locked on.
        assert!((spring.target_vel() - growth).abs() < 0.3);
        // Lag stays bounded by the chase lead.
        assert!(target - pos <= SPRING_CHASE_MAX_LEAD + growth);
    }

    #[test]
    fn spring_feed_forward_resets_when_target_shrinks() {
        let mut spring = StickSpring::new();
        let mut pos = 0.0;
        for i in 1..=50 {
            pos = spring.step(pos, 100.0 + i as f32 * 4.0, 1.0);
        }
        assert!(spring.target_vel() > 1.0);
        // A collapse (target shrinks by more than 1px) drops the estimate.
        spring.step(pos.min(120.0), 120.0, 1.0);
        assert_eq!(spring.target_vel(), 0.0);
    }

    #[test]
    fn spring_catchup_frames_glide_instead_of_teleporting() {
        // A 5-frame hitch advances roughly as far as 5 single steps would —
        // sub-stepped, still clamped at the target.
        let target = 300.0;
        let mut a = StickSpring::new();
        let mut pos_a = 0.0;
        for _ in 0..5 {
            pos_a = a.step(pos_a, target, 1.0);
        }
        let mut b = StickSpring::new();
        let pos_b = b.step(0.0, target, 5.0);
        assert!((pos_a - pos_b).abs() < 1.0, "{pos_a} vs {pos_b}");
        assert!(pos_b <= target);
    }

    #[test]
    fn restick_is_direction_aware() {
        // Scrolling away from the bottom never resticks, even inside the band
        // (a 20px wheel notch from the pinned bottom must break the pin).
        assert!(!Transcript::should_restick(20.0, 0.0));
        assert!(!Transcript::should_restick(69.0, 30.0));
        // Returning toward the bottom resticks once inside the 70px band…
        assert!(Transcript::should_restick(69.0, 120.0));
        assert!(Transcript::should_restick(0.0, 30.0));
        // …but not while still outside it.
        assert!(!Transcript::should_restick(200.0, 300.0));
        // No movement — leave the pin alone.
        assert!(!Transcript::should_restick(50.0, 50.0));
    }

    #[test]
    fn own_turn_reservation_is_a_min_height_for_the_turn() {
        let usable = 700.0;
        // A short turn reserves the rest of the usable viewport below it.
        assert_eq!(own_turn_reservation(usable, 100.0), 600.0);
        // Growth consumes the reservation 1:1 — total held height is stable.
        assert_eq!(own_turn_reservation(usable, 450.0), 250.0);
        // At/past the fill line nothing is reserved (bottom spring takes
        // over with no height jump).
        assert_eq!(own_turn_reservation(usable, 700.0), 0.0);
        assert_eq!(own_turn_reservation(usable, 1_200.0), 0.0);
    }

    fn parse(_: &str, text: &str) -> Arc<BlockTree> {
        Arc::new(parse_full(text))
    }

    fn assistant(id: &str, status: MessageStatus, parts: Vec<MessagePart>) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: MessageRole::Assistant,
            parts,
            created_at: 0,
            device_id: "dev".into(),
            status: Some(status),
            continuation_of: None,
        }
    }

    fn text_part(id: &str, text: &str) -> MessagePart {
        MessagePart::Text {
            id: id.into(),
            text: text.into(),
        }
    }

    #[test]
    fn agent_switch_renders_as_icons_not_text() {
        let entry = SessionMessageEntry {
            id: "user-switch".into(),
            role: MessageRole::User,
            parts: vec![
                text_part("prompt", "Continue with this provider"),
                MessagePart::Switch {
                    id: "switch-1".into(),
                    from: "Claude Code".into(),
                    to: "Muse Code".into(),
                    from_harness: Some("claude-code".into()),
                    to_harness: Some("muse".into()),
                    from_model: None,
                    to_model: None,
                    context: None,
                },
            ],
            created_at: 0,
            device_id: "dev".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };

        let rows = rows_for_entry(&entry, false, &mut parse);
        let Some(Row {
            kind: RowKind::User { text, switch, .. },
            ..
        }) = rows.first()
        else {
            panic!("expected user transcript row");
        };
        // The prompt stays the message; the switch is its own icon line (it
        // must not leak "Switched from …" into the bubble text).
        assert_eq!(text.as_ref(), "Continue with this provider");
        let switch = switch.as_ref().expect("switch carried by the row");
        assert_eq!(switch.from, Some(komet_proto::HarnessId::ClaudeCode));
        assert_eq!(switch.to, Some(komet_proto::HarnessId::Muse));
        assert_eq!(switch.from_label.as_ref(), "Claude Code");
        assert_eq!(switch.to_label.as_ref(), "Muse Code");

        // A marker without harness slugs (older doc) keeps the labels.
        let mut legacy = entry.clone();
        legacy.parts = vec![MessagePart::Switch {
            id: "switch-2".into(),
            from: "Claude Code".into(),
            to: "Muse Code".into(),
            from_harness: None,
            to_harness: None,
            from_model: None,
            to_model: None,
            context: None,
        }];
        let rows = rows_for_entry(&legacy, false, &mut parse);
        let RowKind::User { switch, .. } = &rows[0].kind else {
            panic!("expected user transcript row");
        };
        let switch = switch.as_ref().expect("switch carried by the row");
        assert!(switch.from.is_none() && switch.to.is_none());
        assert_eq!(switch.to_label.as_ref(), "Muse Code");
    }

    #[test]
    fn model_switch_system_entry_renders_as_its_own_row() {
        let entry = SessionMessageEntry {
            id: "sys-switch-1".into(),
            role: MessageRole::System,
            parts: vec![MessagePart::Switch {
                id: "switch-model-1".into(),
                from: "claude-opus".into(),
                to: "glm-5.3-flash".into(),
                from_harness: Some("claude-code".into()),
                to_harness: Some("claude-code".into()),
                from_model: Some("claude-opus".into()),
                to_model: Some("glm-5.3-flash".into()),
                context: None,
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };

        let rows = rows_for_entry(&entry, false, &mut parse);
        assert_eq!(rows.len(), 1);
        let RowKind::ModelSwitch {
            from_model,
            to_model,
            to_harness,
            ..
        } = &rows[0].kind
        else {
            panic!("expected model-switch row");
        };
        assert_eq!(from_model.as_deref(), Some("claude-opus"));
        assert_eq!(to_model.as_deref(), Some("glm-5.3-flash"));
        assert_eq!(to_harness.as_deref(), Some("claude-code"));

        // An agent-only switch on a system entry is the permanent agent
        // divider written at setChatConfig time — its own icon row.
        let mut agent_only = entry.clone();
        agent_only.parts = vec![MessagePart::Switch {
            id: "switch-agent-1".into(),
            from: "Claude Code".into(),
            to: "Muse Code".into(),
            from_harness: Some("claude-code".into()),
            to_harness: Some("muse".into()),
            from_model: None,
            to_model: None,
            context: None,
        }];
        let rows = rows_for_entry(&agent_only, false, &mut parse);
        assert_eq!(rows.len(), 1);
        let RowKind::AgentSwitch { switch } = &rows[0].kind else {
            panic!("expected agent-switch row");
        };
        assert_eq!(switch.from, Some(komet_proto::HarnessId::ClaudeCode));
        assert_eq!(switch.to, Some(komet_proto::HarnessId::Muse));

        // A combined agent+model change emits both dividers, agent first.
        let mut combined = agent_only.clone();
        combined.parts = vec![MessagePart::Switch {
            id: "switch-both-1".into(),
            from: "claude-opus".into(),
            to: "glm-5.3-flash".into(),
            from_harness: Some("claude-code".into()),
            to_harness: Some("muse".into()),
            from_model: Some("claude-opus".into()),
            to_model: Some("glm-5.3-flash".into()),
            context: None,
        }];
        let rows = rows_for_entry(&combined, false, &mut parse);
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0].kind, RowKind::AgentSwitch { .. }));
        assert!(matches!(rows[1].kind, RowKind::ModelSwitch { .. }));

        // A marker with no harness change and no model fields renders
        // nothing (nothing actually switched).
        let mut noop = agent_only.clone();
        noop.parts = vec![MessagePart::Switch {
            id: "switch-noop-1".into(),
            from: "Claude Code".into(),
            to: "Claude Code".into(),
            from_harness: Some("claude-code".into()),
            to_harness: Some("claude-code".into()),
            from_model: None,
            to_model: None,
            context: None,
        }];
        assert!(rows_for_entry(&noop, false, &mut parse).is_empty());
    }

    #[test]
    fn aborted_entry_omits_interrupted_banner_but_keeps_real_errors() {
        let mut parse = |_: &str, text: &str| -> Arc<BlockTree> { Arc::new(parse_full(text)) };
        let aborted = SessionMessageEntry {
            id: "e-aborted".into(),
            role: MessageRole::Assistant,
            parts: vec![text_part("t1", "Partial response")],
            created_at: 1,
            device_id: "dev".into(),
            status: Some(MessageStatus::Aborted),
            continuation_of: None,
        };
        let rows = rows_for_entry(&aborted, false, &mut parse);
        assert_eq!(rows.len(), 1);
        assert!(
            matches!(rows[0].kind, RowKind::Markdown { .. }),
            "aborted turn should only render its content, not an interrupted banner"
        );

        let mut aborted_with_error = aborted;
        aborted_with_error.id = "e-aborted-err".into();
        aborted_with_error.parts.push(MessagePart::Error {
            id: "err-1".into(),
            message: "Rate limit exceeded".into(),
            kind: komet_proto::ErrorKind::RateLimit,
            detail: None,
            retryable: true,
            cause: None,
            exit_code: None,
        });
        let rows = rows_for_entry(&aborted_with_error, false, &mut parse);
        assert!(
            rows.iter()
                .any(|r| matches!(r.kind, RowKind::ErrorChip { .. })),
            "genuine errors must still render their error chip"
        );
    }

    fn tool_part(id: &str, command: &str) -> MessagePart {
        MessagePart::Tool {
            id: id.into(),
            call: ToolCall::Exec {
                command: command.into(),
            },
            is_error: false,
            resolved: true,
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
            diff_stats: None,
            subagent_ref: None,
            subagent_status: None,
            subagent_tail: None,
            subagent_duration_ms: None,
            subagent_tool_count: None,
        }
    }

    fn test_tool_item(call: ToolCall) -> ToolItem {
        let (chip_label, chip_detail) = tool_chip_content(&call);
        ToolItem {
            part_id: SharedString::from("t"),
            call,
            chip_label,
            chip_detail: SharedString::from(chip_detail),
            is_error: false,
            resolved: true,
            subagent_status: None,
            subagent_duration_ms: None,
            subagent_tool_count: None,
            detail: None,
            invocation: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
        }
    }

    fn spawn_tool_item(id: &str, status: komet_doc::SubagentStatus) -> ToolItem {
        let call = ToolCall::Unknown {
            name: format!("Agent: {id}").into(),
            input: None,
        };
        let (chip_label, chip_detail) = tool_chip_content(&call);
        ToolItem {
            part_id: SharedString::from(id),
            call,
            chip_label,
            chip_detail: SharedString::from(chip_detail),
            is_error: false,
            resolved: true,
            subagent_status: Some(status),
            subagent_duration_ms: Some(1500),
            subagent_tool_count: Some(2),
            detail: None,
            invocation: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
        }
    }

    #[test]
    fn agent_shell_log_reads_commands_from_the_doc_and_output_from_the_stream() {
        let exec =
            |id: &str, command: &str, output: Option<&str>, resolved, is_error| MessagePart::Tool {
                id: id.into(),
                call: ToolCall::Exec {
                    command: command.into(),
                },
                is_error,
                resolved,
                output: output.map(str::to_owned),
                diff: None,
                output_ref: None,
                output_bytes: None,
                diff_ref: None,
                diff_stats: None,
                subagent_ref: None,
                subagent_status: None,
                subagent_tail: None,
                subagent_duration_ms: None,
                subagent_tool_count: None,
            };
        let entry = assistant(
            "m1",
            MessageStatus::Complete,
            vec![
                exec("c1", "cargo test", Some("test result: ok"), true, false),
                MessagePart::Tool {
                    id: "r1".into(),
                    call: ToolCall::ReadFile {
                        path: "src/main.rs".into(),
                    },
                    is_error: false,
                    resolved: true,
                    output: None,
                    diff: None,
                    output_ref: None,
                    output_bytes: None,
                    diff_ref: None,
                    diff_stats: None,
                    subagent_ref: None,
                    subagent_status: None,
                    subagent_tail: None,
                    subagent_duration_ms: None,
                    subagent_tool_count: None,
                },
                exec("c2", "rm /nope", Some("no such file"), true, true),
                exec("c3", "sleep 60", None, false, false),
            ],
        );
        let rows = rows_for_entry(&entry, false, &mut parse);
        let tails: Vec<(SharedString, SharedString)> = vec![(
            "c1".into(),
            "running 1 test\ntest result: ok. 3 passed\nexit code: 0".into(),
        )];
        let log = agent_shell_entries(&rows, &tails);
        assert_eq!(log.len(), 3, "only the agent's shell calls are listed");
        // The streamed tail wins over the doc's own (absent, here) summary.
        assert_eq!(log[0].id, SharedString::from("c1"));
        assert_eq!(log[0].command, SharedString::from("cargo test"));
        assert_eq!(log[0].status, AgentShellStatus::Done);
        assert!(log[0].output_live);
        assert_eq!(
            log[0]
                .output
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>(),
            vec![
                "running 1 test",
                "test result: ok. 3 passed",
                "exit code: 0"
            ]
        );
        // No stream tail for a failed command: the doc's error summary is all
        // there is, and the panel shows exactly that rather than nothing.
        assert_eq!(log[1].status, AgentShellStatus::Failed);
        assert!(!log[1].output_live);
        assert_eq!(log[1].output.len(), 1);
        // An unresolved command reads as running with no output yet.
        assert_eq!(log[2].status, AgentShellStatus::Running);
        assert!(log[2].output.is_empty());
    }

    #[test]
    fn shell_tails_update_in_place_and_stay_bounded() {
        let mut tails = Vec::new();
        remember_shell_tail(&mut tails, "a", "first", 2);
        // A coalesced frame replaces the tail for the same tool id — no second
        // entry, no duplication of what the chip already streamed.
        remember_shell_tail(&mut tails, "a", "first second", 2);
        assert_eq!(tails.len(), 1);
        assert_eq!(tails[0].1.to_string(), "first second");
        remember_shell_tail(&mut tails, "b", "b1", 2);
        remember_shell_tail(&mut tails, "c", "c1", 2);
        // The cap drops the OLDEST tails: a bounded window of recent command
        // output, never a journal.
        assert_eq!(
            tails
                .iter()
                .map(|(id, _)| id.to_string())
                .collect::<Vec<_>>(),
            vec!["b", "c"]
        );
    }

    #[test]
    fn subagent_row_data_reads_spawn_chips_and_prefers_live() {
        let spawn = |id: &str, status: komet_doc::SubagentStatus| MessagePart::Tool {
            id: id.into(),
            call: ToolCall::Unknown {
                name: "Agent: scan".into(),
                input: None,
            },
            is_error: false,
            resolved: true,
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
            diff_stats: None,
            subagent_ref: None,
            subagent_status: Some(status),
            subagent_tail: None,
            subagent_duration_ms: Some(1500),
            subagent_tool_count: Some(2),
        };
        let rows = rows_for_entry(
            &assistant(
                "m-rows",
                MessageStatus::Complete,
                vec![
                    tool_part("plain-exec", "ls"),
                    spawn("spawn-a", komet_doc::SubagentStatus::Running),
                ],
            ),
            false,
            &mut parse,
        );
        let out = subagent_row_data(&rows, &HashMap::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].spawn.parent_tool_use_id.as_ref(), "spawn-a");
        assert_eq!(out[0].spawn.title.as_ref(), "scan");
        assert_eq!(out[0].spawn.duration_ms, Some(1500));
        assert_eq!(out[0].spawn.tool_count, Some(2));
        assert!(out[0].live.is_none());

        let mut live = HashMap::new();
        live.insert(
            SharedString::from("spawn-a"),
            SubagentLive {
                status: komet_doc::SubagentStatus::Running,
                tool_count: 4,
                last_tool: None,
                elapsed_ms: 900,
            },
        );
        let out = subagent_row_data(&rows, &live);
        assert_eq!(out[0].live.as_ref().map(|l| l.tool_count), Some(4));
    }

    #[test]
    fn subagent_row_data_falls_back_when_spawn_has_no_task() {
        let part = |id: &str, name: &str| MessagePart::Tool {
            id: id.into(),
            call: ToolCall::Unknown {
                name: name.into(),
                input: None,
            },
            is_error: false,
            resolved: true,
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
            diff_stats: None,
            subagent_ref: None,
            subagent_status: Some(komet_doc::SubagentStatus::Done),
            subagent_tail: None,
            subagent_duration_ms: None,
            subagent_tool_count: None,
        };
        let rows = rows_for_entry(
            &assistant(
                "m-fallback",
                MessageStatus::Complete,
                vec![part("bare", "Agent"), part("blank", "Agent:   ")],
            ),
            false,
            &mut parse,
        );
        let out = subagent_row_data_all(&rows, &HashMap::new());
        assert_eq!(
            out.iter()
                .map(|row| row.spawn.title.as_ref())
                .collect::<Vec<_>>(),
            vec!["Subagent", "Subagent"]
        );
    }

    #[test]
    fn subagent_row_data_caps_at_five_with_running_first() {
        let tools = (0..7)
            .map(|ix| {
                let status = if ix >= 5 {
                    komet_doc::SubagentStatus::Running
                } else {
                    komet_doc::SubagentStatus::Done
                };
                spawn_tool_item(&format!("spawn-{ix}"), status)
            })
            .collect();
        let row = Row {
            id: "r".into(),
            version: 0,
            turn_start: false,
            kind: RowKind::ToolGroup {
                tools: Arc::new(tools),
                summary: SharedString::from(""),
                auto_open: false,
            },
            entry_id: "e".into(),
            timestamp: None,
        };
        let out = subagent_row_data(&[row], &HashMap::new());
        let ids: Vec<&str> = out
            .iter()
            .map(|row| row.spawn.parent_tool_use_id.as_ref())
            .collect();
        assert_eq!(
            ids,
            vec!["spawn-6", "spawn-5", "spawn-4", "spawn-3", "spawn-2"]
        );
    }

    #[test]
    fn subagent_row_data_all_keeps_every_spawn_in_doc_order() {
        let tools = (0..7)
            .map(|ix| {
                let status = if ix >= 5 {
                    komet_doc::SubagentStatus::Running
                } else {
                    komet_doc::SubagentStatus::Done
                };
                spawn_tool_item(&format!("spawn-{ix}"), status)
            })
            .collect();
        let row = Row {
            id: "r".into(),
            version: 0,
            turn_start: false,
            kind: RowKind::ToolGroup {
                tools: Arc::new(tools),
                summary: SharedString::from(""),
                auto_open: false,
            },
            entry_id: "e".into(),
            timestamp: None,
        };
        let out = subagent_row_data_all(&[row], &HashMap::new());
        let ids: Vec<&str> = out
            .iter()
            .map(|row| row.spawn.parent_tool_use_id.as_ref())
            .collect();
        assert_eq!(
            ids,
            vec![
                "spawn-0", "spawn-1", "spawn-2", "spawn-3", "spawn-4", "spawn-5", "spawn-6"
            ]
        );
    }

    #[test]
    fn subagent_row_data_groups_spawns_sharing_a_task_title() {
        let spawn = |id: &str, name: &str, status: komet_doc::SubagentStatus| MessagePart::Tool {
            id: id.into(),
            call: ToolCall::Unknown {
                name: name.into(),
                input: None,
            },
            is_error: false,
            resolved: true,
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
            diff_stats: None,
            subagent_ref: None,
            subagent_status: Some(status),
            subagent_tail: None,
            subagent_duration_ms: None,
            subagent_tool_count: None,
        };
        let rows = rows_for_entry(
            &assistant(
                "m-groups",
                MessageStatus::Complete,
                vec![
                    spawn(
                        "a",
                        "Agent: proto_contracts",
                        komet_doc::SubagentStatus::Done,
                    ),
                    spawn("b", "Agent: engine_scan", komet_doc::SubagentStatus::Done),
                    spawn(
                        "c",
                        "Agent: proto_contracts",
                        komet_doc::SubagentStatus::Running,
                    ),
                    spawn(
                        "d",
                        "Agent: Proto_Contracts",
                        komet_doc::SubagentStatus::Failed,
                    ),
                ],
            ),
            false,
            &mut parse,
        );
        let out = subagent_row_data_all(&rows, &HashMap::new());
        let ids: Vec<&str> = out
            .iter()
            .map(|row| row.spawn.parent_tool_use_id.as_ref())
            .collect();
        // First-appearance order, one row per task name, and the still-running
        // spawn stays the group's representative over a settled rerun.
        assert_eq!(ids, vec!["c", "b"]);
        assert_eq!(out[0].spawn.title.as_ref(), "proto_contracts");
        assert_eq!(
            out[0].spawn.status,
            Some(komet_doc::SubagentStatus::Running)
        );
    }

    #[test]
    fn subagent_row_data_keeps_one_row_per_spawn_and_the_last_state() {
        let tools = vec![
            spawn_tool_item("spawn-a", komet_doc::SubagentStatus::Running),
            spawn_tool_item("spawn-a", komet_doc::SubagentStatus::Done),
        ];
        let row = Row {
            id: "r".into(),
            version: 0,
            turn_start: false,
            kind: RowKind::ToolGroup {
                tools: Arc::new(tools),
                summary: SharedString::from(""),
                auto_open: false,
            },
            entry_id: "e".into(),
            timestamp: None,
        };
        let out = subagent_row_data(&[row], &HashMap::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].spawn.status, Some(komet_doc::SubagentStatus::Done));
    }

    #[test]
    fn subagent_status_is_carried_on_the_spawn_chip() {
        let spawn = |status, duration_ms, tool_count| MessagePart::Tool {
            id: "spawn".into(),
            call: ToolCall::Unknown {
                name: "Agent: scan".into(),
                input: None,
            },
            is_error: false,
            resolved: true,
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_stats: None,
            diff_ref: None,
            subagent_ref: None,
            subagent_status: status,
            subagent_tail: None,
            subagent_duration_ms: duration_ms,
            subagent_tool_count: tool_count,
        };
        let rows = rows_for_entry(
            &assistant(
                "m1",
                MessageStatus::Complete,
                vec![spawn(Some(komet_doc::SubagentStatus::Running), None, None)],
            ),
            false,
            &mut parse,
        );
        let RowKind::ToolGroup { tools, .. } = &rows[0].kind else {
            panic!("expected a tool group");
        };
        assert_eq!(
            tools[0].subagent_status,
            Some(komet_doc::SubagentStatus::Running)
        );
        assert_eq!(
            (tools[0].subagent_duration_ms, tools[0].subagent_tool_count),
            (None, None),
            "a chip mid-run carries no numbers, and the row invents none"
        );
        // A lifecycle flip must invalidate the cached row.
        let mut settled = tools.as_ref().clone();
        settled[0].subagent_status = Some(komet_doc::SubagentStatus::Done);
        assert_ne!(
            tool_fingerprint(tools, false),
            tool_fingerprint(&settled, false)
        );
        // So must the terminal write, which arrives with the flip and is the
        // only moment the chip gains its duration and count.
        settled[0].subagent_duration_ms = Some(41_000);
        settled[0].subagent_tool_count = Some(3);
        assert_ne!(
            tool_fingerprint(tools, false),
            tool_fingerprint(&settled, false),
            "a stamped chip must not render from the stale cached row"
        );
    }

    const MD: &str = "# Title\n\npara one\n\n```rust\nlet x = 1;\n```";

    #[test]
    fn live_entry_splits_per_block_with_id_continuity() {
        // Live rows split per block exactly like completed ones (the list
        // virtualizes them — the fading tail is the only per-frame work).
        let live = assistant("m1", MessageStatus::Streaming, vec![text_part("t0", MD)]);
        let live_rows = rows_for_entry(&live, false, &mut parse);
        assert_eq!(live_rows.len(), 3, "one live row per top-level block");
        assert!(
            live_rows
                .iter()
                .all(|r| matches!(r.kind, RowKind::LiveMarkdown { .. }))
        );
        assert_eq!(live_rows[0].id.as_ref(), "m1#t0.0");
        assert_eq!(live_rows[2].id.as_ref(), "m1#t0.2");

        let done = assistant("m1", MessageStatus::Complete, vec![text_part("t0", MD)]);
        let done_rows = rows_for_entry(&done, false, &mut parse);
        assert_eq!(done_rows.len(), 3, "three top-level blocks");
        // Every block row keeps its id across the flip — no flicker on handoff.
        for (live, done) in live_rows.iter().zip(&done_rows) {
            assert_eq!(live.id, done.id);
            // The flip changes the version even at identical text (the
            // streaming bit), forcing a splice.
            assert_ne!(live.version, done.version);
        }
        assert!(matches!(
            done_rows[0].kind,
            RowKind::Markdown { block_ix: 0, .. }
        ));
    }

    #[test]
    fn live_commit_changes_only_tail_row_versions() {
        // Streaming commit: appending to the last block leaves every settled
        // block row's (id, version) untouched — the diff splices only the tail.
        let t1 = "para one\n\npara two\n\npara three";
        let t2 = "para one\n\npara two\n\npara three grows here";
        let live1 = assistant("m1", MessageStatus::Streaming, vec![text_part("t0", t1)]);
        let live2 = assistant("m1", MessageStatus::Streaming, vec![text_part("t0", t2)]);
        let r1 = rows_for_entry(&live1, false, &mut parse);
        let r2 = rows_for_entry(&live2, false, &mut parse);
        assert_eq!(r1.len(), 3);
        assert_eq!(r2.len(), 3);
        assert_eq!(r1[0].version, r2[0].version, "settled block untouched");
        assert_eq!(r1[1].version, r2[1].version, "settled block untouched");
        assert_ne!(r1[2].version, r2[2].version, "tail block respliced");
        assert_eq!(diff_rows(&r1, &r2), Some((2..3, 1)));
    }

    #[test]
    fn streaming_tool_output_updates_with_same_length_are_rendered() {
        let mut first_tool = tool_part("tool-1", "git status");
        let mut second_tool = tool_part("tool-1", "git status");
        if let MessagePart::Tool { output, .. } = &mut first_tool {
            *output = Some("old".into());
        }
        if let MessagePart::Tool { output, .. } = &mut second_tool {
            *output = Some("new".into());
        }
        let first = assistant("m1", MessageStatus::Streaming, vec![first_tool]);
        let second = assistant("m1", MessageStatus::Streaming, vec![second_tool]);

        let old_rows = rows_for_entry(&first, false, &mut parse);
        let new_rows = rows_for_entry(&second, false, &mut parse);

        assert_ne!(old_rows[0].version, new_rows[0].version);
        assert_eq!(diff_rows(&old_rows, &new_rows), Some((0..1, 1)));
    }

    #[test]
    fn split_sibling_gaps_match_live_internal_spacing() {
        // The live row spaces its internal blocks by MD_BLOCK_GAP; after the
        // live→split handoff the same boundaries are inter-row gaps. They must
        // be identical or the whole message jumps at completion.
        let done = assistant(
            "m1",
            MessageStatus::Complete,
            vec![
                text_part("t0", MD),
                tool_part("a", "ls"),
                text_part("t1", "tail para"),
            ],
        );
        let rows = rows_for_entry(&done, false, &mut parse);
        // Rows: t0.0, t0.1, t0.2 (three MD blocks), g0, t1.0.
        assert_eq!(rows.len(), 5);
        // Sibling markdown blocks from the same part: md block gap.
        assert_eq!(top_gap_for(Some(&rows[0]), &rows[1]), render::MD_BLOCK_GAP);
        assert_eq!(top_gap_for(Some(&rows[1]), &rows[2]), render::MD_BLOCK_GAP);
        // Markdown → tool group and tool group → next part: block gap.
        assert_eq!(top_gap_for(Some(&rows[2]), &rows[3]), GAP_BLOCK);
        assert_eq!(top_gap_for(Some(&rows[3]), &rows[4]), GAP_BLOCK);
        // Turn starts get the turn gap regardless.
        assert_eq!(top_gap_for(None, &rows[0]), GAP_TURN);
    }

    #[test]
    fn consecutive_tools_fold_into_groups_between_text() {
        let entry = assistant(
            "m2",
            MessageStatus::Complete,
            vec![
                text_part("t0", "before"),
                tool_part("a", "ls"),
                tool_part("b", "pwd"),
                text_part("t1", "after"),
                tool_part("c", "make"),
            ],
        );
        let rows = rows_for_entry(&entry, false, &mut parse);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_ref()).collect();
        assert_eq!(ids, ["m2#t0.0", "m2#g0", "m2#t1.0", "m2#g1"]);
        let RowKind::ToolGroup { tools, .. } = &rows[1].kind else {
            panic!("group expected")
        };
        assert_eq!(tools.len(), 2);
        assert!(rows[0].turn_start && !rows[1].turn_start);
    }

    #[test]
    fn trailing_group_auto_opens_only_while_streaming() {
        let parts = vec![text_part("t0", "hi"), tool_part("a", "ls")];
        let streaming = assistant("m3", MessageStatus::Streaming, parts.clone());
        let rows = rows_for_entry(&streaming, false, &mut parse);
        let RowKind::ToolGroup { auto_open, .. } = rows[1].kind else {
            panic!()
        };
        assert!(auto_open, "trailing group opens while streaming");

        let complete = assistant("m3", MessageStatus::Complete, parts);
        let rows = rows_for_entry(&complete, false, &mut parse);
        let RowKind::ToolGroup { auto_open, .. } = rows[1].kind else {
            panic!()
        };
        assert!(!auto_open);

        // A non-trailing group never auto-opens.
        let mid = assistant(
            "m4",
            MessageStatus::Streaming,
            vec![tool_part("a", "ls"), text_part("t0", "hi")],
        );
        let rows = rows_for_entry(&mid, false, &mut parse);
        let RowKind::ToolGroup { auto_open, .. } = rows[0].kind else {
            panic!()
        };
        assert!(!auto_open);
    }

    #[test]
    fn user_rows_and_echo_versions() {
        let mut entry = assistant("u1", MessageStatus::Complete, vec![]);
        entry.role = MessageRole::User;
        entry.status = None;
        entry.parts = vec![text_part("t0", "hello")];
        let confirmed = rows_for_entry(&entry, false, &mut parse);
        let echoed = rows_for_entry(&entry, true, &mut parse);
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].id, echoed[0].id);
        // Pending → confirmed changes the version so the row re-renders.
        assert_ne!(confirmed[0].version, echoed[0].version);
        assert!(matches!(
            &echoed[0].kind,
            RowKind::User { pending: true, .. }
        ));
    }

    #[test]
    fn user_rows_split_attachment_refs_from_text() {
        let content = crate::attachments::with_attachments(
            "what color is this?",
            &["/data/uploads/ab12-red.png".to_string()],
        );
        let mut entry = assistant("u2", MessageStatus::Complete, vec![]);
        entry.role = MessageRole::User;
        entry.status = None;
        entry.parts = vec![text_part("t0", &content)];
        let rows = rows_for_entry(&entry, false, &mut parse);
        assert_eq!(rows.len(), 1);
        let RowKind::User {
            text, attachments, ..
        } = &rows[0].kind
        else {
            panic!("expected a user row");
        };
        assert_eq!(text.as_ref(), "what color is this?");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].path, "/data/uploads/ab12-red.png");
        assert_eq!(attachments[0].name, "ab12-red.png");

        // Image-only send: no bubble text, refs parsed.
        let only = crate::attachments::with_attachments("", &["/a/p.png".to_string()]);
        entry.parts = vec![text_part("t0", &only)];
        let rows = rows_for_entry(&entry, false, &mut parse);
        let RowKind::User {
            text, attachments, ..
        } = &rows[0].kind
        else {
            panic!("expected a user row");
        };
        assert_eq!(text.as_ref(), "");
        assert_eq!(attachments.len(), 1);
    }

    /// A sent prompt's file mentions render as chips in the transcript: the
    /// row carries the projected display text plus spans, while ordinary
    /// prompts keep the empty-spans fast path. The row version derives from
    /// the RAW text either way, so projection never perturbs the diff key.
    #[test]
    fn user_rows_project_file_mentions_into_chips() {
        let raw = "look at [composer.rs](komet-file:crates/ui/src/composer.rs) please";
        let mut entry = assistant("u3", MessageStatus::Complete, vec![]);
        entry.role = MessageRole::User;
        entry.status = None;
        entry.parts = vec![text_part("t0", raw)];
        let rows = rows_for_entry(&entry, false, &mut parse);
        let RowKind::User { text, mentions, .. } = &rows[0].kind else {
            panic!("expected a user row");
        };
        assert!(
            !text.contains("komet-file:"),
            "raw link left visible: {text}"
        );
        assert!(text.contains("composer.rs"));
        assert_eq!(mentions.len(), 1);
        assert!(!mentions[0].is_dir);
        assert_eq!(mentions[0].path.as_ref(), "crates/ui/src/composer.rs");
        assert_eq!(&text[mentions[0].range.clone()], {
            let projected: &str = "\u{00A0}@composer.rs\u{00A0}";
            projected
        });
        assert_eq!(rows[0].version, (raw.len() as u64) << 1);

        entry.parts = vec![text_part("t0", "no mentions here")];
        let rows = rows_for_entry(&entry, false, &mut parse);
        let RowKind::User { text, mentions, .. } = &rows[0].kind else {
            panic!("expected a user row");
        };
        assert_eq!(text.as_ref(), "no mentions here");
        assert!(mentions.is_empty());
    }

    #[test]
    fn user_rows_keep_raw_source_for_edit() {
        let raw = "look at [composer.rs](komet-file:crates/ui/src/composer.rs) please";
        let mut entry = assistant("u4", MessageStatus::Complete, vec![]);
        entry.role = MessageRole::User;
        entry.status = None;
        entry.parts = vec![text_part("t0", raw)];
        let rows = rows_for_entry(&entry, false, &mut parse);
        let RowKind::User { text, source, .. } = &rows[0].kind else {
            panic!("expected a user row");
        };
        assert_eq!(source.as_ref(), raw);
        assert_ne!(text.as_ref(), raw);
        let clip = prompt_clipboard_text(text, source);
        assert!(!clip.contains('\u{00A0}'));
        assert!(clip.contains("@composer.rs"));
        assert!(!clip.contains("komet-file:"));
        assert_eq!(prompt_clipboard_text("plain", "plain"), "plain");
    }

    #[test]
    fn assistant_output_copies_only_the_final_text_block() {
        let entry = assistant(
            "a1",
            MessageStatus::Complete,
            vec![
                text_part("t0", "J'attends le test..."),
                tool_part("tool", "ls"),
                text_part("t1", "Voici la réponse."),
                text_part("t2", "   "),
            ],
        );
        assert_eq!(assistant_output_text(&entry), "Voici la réponse.");
        assert_eq!(
            assistant_output_text(&assistant(
                "a2",
                MessageStatus::Complete,
                vec![tool_part("tool", "ls")]
            )),
            ""
        );
    }

    #[test]
    fn diff_rows_appends_and_middle_edits() {
        let entry1 = assistant("m1", MessageStatus::Complete, vec![text_part("t0", "one")]);
        let entry2 = assistant("m2", MessageStatus::Complete, vec![text_part("t0", "two")]);
        let r1 = rows_for_entry(&entry1, false, &mut parse);
        let mut both = r1.clone();
        both.extend(rows_for_entry(&entry2, false, &mut parse));

        // Identical → None.
        assert!(diff_rows(&r1, &r1.clone()).is_none());
        // Append → splice at the tail.
        assert_eq!(diff_rows(&r1, &both), Some((1..1, 1)));
        // Removal from the end.
        assert_eq!(diff_rows(&both, &r1), Some((1..2, 0)));

        // Middle content change: only the changed row splices.
        let entry1b = assistant(
            "m1",
            MessageStatus::Complete,
            vec![text_part("t0", "one more")],
        );
        let mut both_b = rows_for_entry(&entry1b, false, &mut parse);
        both_b.extend(rows_for_entry(&entry2, false, &mut parse));
        assert_eq!(diff_rows(&both, &both_b), Some((0..1, 1)));

        // Full reset when everything shifts.
        let r2 = rows_for_entry(&entry2, false, &mut parse);
        assert_eq!(diff_rows(&r1, &r2), Some((0..1, 1)));
    }

    #[test]
    fn diff_handles_live_to_split_growth() {
        let live = assistant("m1", MessageStatus::Streaming, vec![text_part("t0", MD)]);
        let done = assistant("m1", MessageStatus::Complete, vec![text_part("t0", MD)]);
        let live_rows = rows_for_entry(&live, false, &mut parse);
        let done_rows = rows_for_entry(&done, false, &mut parse);
        // Same ids; every version flips its streaming bit → one 3-row splice.
        assert_eq!(diff_rows(&live_rows, &done_rows), Some((0..3, 3)));
    }

    #[test]
    fn tool_diff_builds_real_hunks_with_context_and_numbers() {
        use crate::changes::LineKind;
        let old = (1..=20).map(|i| format!("line {i}")).collect::<Vec<_>>();
        let mut new = old.clone();
        new[9] = "LINE 10".into();
        let diff = komet_proto::ToolDiff {
            path: "/w/a.rs".into(),
            old_text: Some(old.join("\n") + "\n"),
            new_text: new.join("\n") + "\n",
        };
        let Some(ToolDetail::Diff {
            file,
            old_text,
            new_text,
        }) = tool_detail(None, Some(&diff), None)
        else {
            panic!("expected diff detail");
        };
        // One hunk: the change plus 3 context lines each side, real numbers.
        assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        assert_eq!(hunk.header, "@@ -7,7 +7,7 @@");
        assert_eq!(hunk.lines.len(), 8); // 6 context + 1 del + 1 add
        let del = hunk
            .lines
            .iter()
            .find(|l| l.kind == LineKind::Del)
            .expect("del line");
        assert_eq!(del.old_no, Some(10));
        assert_eq!(del.new_no, None);
        assert_eq!(del.text, "line 10");
        let add = hunk
            .lines
            .iter()
            .find(|l| l.kind == LineKind::Add)
            .expect("add line");
        assert_eq!(add.new_no, Some(10));
        assert_eq!(add.text, "LINE 10");
        assert_eq!((file.additions, file.deletions), (1, 1));
        assert_eq!(old_text.as_deref(), diff.old_text.as_deref());
        assert_eq!(new_text.as_deref(), Some(diff.new_text.as_str()));
        // New files carry Added status (and no old numbers).
        let created = komet_proto::ToolDiff {
            path: "/w/new.txt".into(),
            old_text: None,
            new_text: "only\n".into(),
        };
        let Some(ToolDetail::Diff {
            file,
            old_text,
            new_text,
        }) = tool_detail(None, Some(&created), None)
        else {
            panic!("expected diff detail");
        };
        assert_eq!(file.status, crate::changes::FileStatus::Added);
        assert!(old_text.is_none());
        assert_eq!(new_text.as_deref(), Some("only\n"));

        // Output: verbatim lines (indentation intact), counted-tail cap.
        let output = (0..40)
            .map(|i| format!("    indented {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let Some(ToolDetail::Output {
            lines,
            truncated_by,
        }) = tool_detail(Some(&output), None, None)
        else {
            panic!("expected output detail");
        };
        assert_eq!(lines.len(), OUTPUT_DETAIL_MAX_LINES);
        assert_eq!(truncated_by, 40 - OUTPUT_DETAIL_MAX_LINES);
        assert_eq!(lines[0].as_ref(), "    indented 0");

        // Nothing → no affordance.
        assert!(tool_detail(None, None, None).is_none());
        assert!(tool_detail(Some("\n\n"), None, None).is_none());
    }

    #[test]
    fn live_output_detail_shows_the_tail_under_a_bounded_height() {
        let lines = |count: usize| {
            (0..count)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let ToolDetail::Output {
            lines: shown,
            truncated_by,
        } = live_output_detail(&lines(30))
        else {
            panic!("expected output detail");
        };
        assert_eq!(
            truncated_by, 0,
            "the elided part is above the tail, so it renders as a first line"
        );
        assert_eq!(shown.len(), LIVE_OUTPUT_MAX_LINES + 1);
        assert_eq!(
            shown[0].as_ref(),
            format!("… {} earlier lines", 30 - LIVE_OUTPUT_MAX_LINES)
        );
        assert_eq!(shown[shown.len() - 1].as_ref(), "line 29");

        // A short burst is verbatim, no marker.
        let ToolDetail::Output { lines: shown, .. } = live_output_detail("a\nb\n") else {
            panic!("expected output detail");
        };
        assert_eq!(shown.len(), 2);

        // The open-chip fold height is analytic: it must not grow with the
        // stream, or expanding a long-running tool would mis-measure the fold.
        assert_eq!(
            detail_height(&live_output_detail(&lines(30))),
            detail_height(&live_output_detail(&lines(4_000)))
        );
    }

    #[test]
    fn tool_group_summaries() {
        let exec = |command: &str| {
            test_tool_item(ToolCall::Exec {
                command: command.into(),
            })
        };
        let edit = |path: &str| {
            test_tool_item(ToolCall::EditFile {
                path: path.into(),
                old_string: None,
                new_string: None,
            })
        };
        let tools = vec![
            exec("ls"),
            exec("pwd"),
            exec("make"),
            edit("a.rs"),
            edit("b.rs"),
        ];
        assert_eq!(
            tool_group_summary(&tools),
            "Ran 3 commands · edited 2 files"
        );
        // Distinct-path dedupe: editing one file twice counts once.
        let tools = vec![edit("a.rs"), edit("a.rs")];
        assert_eq!(tool_group_summary(&tools), "Edited 1 file");
        // Failures append.
        let mut failing = exec("boom");
        failing.is_error = true;
        assert_eq!(tool_group_summary(&[failing]), "Ran 1 command · 1 failed");
        // Reads / searches / misc.
        let tools = vec![
            test_tool_item(ToolCall::ReadFile { path: "x".into() }),
            test_tool_item(ToolCall::Glob {
                pattern: "*.rs".into(),
            }),
            test_tool_item(ToolCall::WebSearch { query: "q".into() }),
        ];
        assert_eq!(tool_group_summary(&tools), "Read 1 file · searched 2 times");
    }

    #[test]
    fn tool_chip_labels_per_kind() {
        assert_eq!(
            tool_chip_content(&ToolCall::Exec {
                command: "cargo test".into()
            }),
            ("Run", "cargo test".to_string())
        );
        assert_eq!(
            tool_chip_content(&ToolCall::Search {
                pattern: "foo".into(),
                path: Some("src".into())
            }),
            ("Search", "foo in src".to_string())
        );
        assert_eq!(
            tool_chip_content(&ToolCall::ApplyPatch { path: None }),
            ("Patch", "workspace".to_string())
        );
        assert_eq!(
            tool_chip_content(&ToolCall::Mcp {
                server: "gh".into(),
                tool: "issues".into(),
                input: None
            }),
            ("MCP", "gh · issues".to_string())
        );
        let todo = ToolCall::Todo {
            items: vec![
                komet_proto::TodoItem {
                    text: "a".into(),
                    done: true,
                },
                komet_proto::TodoItem {
                    text: "b".into(),
                    done: false,
                },
            ],
        };
        assert_eq!(tool_chip_content(&todo), ("Todo", "1/2 done".to_string()));
    }

    #[test]
    fn multiline_command_flattens_to_one_chip_line() {
        // The user's breaker: a multi-line script in a Run chip. The detail
        // must come out as ONE sanitized line — the chip's fixed 30px card
        // then truncates it with an ellipsis like the original's CSS.
        let (label, detail) = tool_chip_content(&ToolCall::Exec {
            command: "set -e\nfixture_in_original=0\n\tgrep -c  \"x\"".into(),
        });
        assert_eq!(label, "Run");
        assert_eq!(detail, "set -e fixture_in_original=0 grep -c \"x\"");
        assert!(!detail.contains('\n'));
        // The chip row height is a constant, independent of content shape.
        assert_eq!(chips_height(1), CHIPS_TOP_PAD + CHIP_HEIGHT);
        // Every detail kind is sanitized (MCP inputs / queries are model text).
        let (_, q) = tool_chip_content(&ToolCall::WebSearch {
            query: "line one\nline two".into(),
        });
        assert_eq!(q, "line one line two");
    }

    #[test]
    fn call_block_carries_the_full_invocation() {
        // Multi-line command: verbatim lines, not the flattened chip line.
        let Some(ToolDetail::Output {
            lines,
            truncated_by,
        }) = call_block(&ToolCall::Exec {
            command: "set -e\ncargo test".into(),
        })
        else {
            panic!("expected an output block")
        };
        assert_eq!(truncated_by, 0);
        assert_eq!(
            lines.iter().map(|l| l.as_ref()).collect::<Vec<_>>(),
            vec!["set -e", "cargo test"]
        );

        // A long single-line command soft-wraps instead of ellipsizing.
        let Some(ToolDetail::Output { lines, .. }) = call_block(&ToolCall::Exec {
            command: "x".repeat(CALL_WRAP_COLS * 2 + 10),
        }) else {
            panic!("expected an output block")
        };
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.chars().count() <= CALL_WRAP_COLS));

        // MCP input pretty-prints under the `server · tool` line.
        let Some(ToolDetail::Output { lines, .. }) = call_block(&ToolCall::Mcp {
            server: "gh".into(),
            tool: "issues".into(),
            input: Some(serde_json::json!({"repo": "komet"})),
        }) else {
            panic!("expected an output block")
        };
        assert_eq!(lines[0].as_ref(), "gh · issues");
        assert!(lines.iter().any(|l| l.contains("\"repo\": \"komet\"")));

        // Todos list one item per line with checkbox state.
        let Some(ToolDetail::Output { lines, .. }) = call_block(&ToolCall::Todo {
            items: vec![
                komet_proto::TodoItem {
                    text: "a".into(),
                    done: true,
                },
                komet_proto::TodoItem {
                    text: "b".into(),
                    done: false,
                },
            ],
        }) else {
            panic!("expected an output block")
        };
        assert_eq!(
            lines.iter().map(|l| l.as_ref()).collect::<Vec<_>>(),
            vec!["[x] a", "[ ] b"]
        );

        // Blank invocation → no block; the chip stays a plain card.
        assert!(
            call_block(&ToolCall::Exec {
                command: "  \n ".into()
            })
            .is_none()
        );
    }

    #[test]
    fn timestamp_strip_lands_on_the_last_settled_row() {
        use chrono::FixedOffset;
        // Fixed zone (UTC−4): "Jul 1, 3:45 PM" — the exact formatTimestamp
        // shape (short month, numeric day, no leading zero, 2-digit minutes).
        let tz = FixedOffset::west_opt(4 * 3600).unwrap();
        let ms = chrono::DateTime::parse_from_rfc3339("2026-07-01T19:45:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(format_timestamp(ms, &tz), "Jul 1, 3:45 PM");

        // User entries carry the strip on their single row (pending too).
        let user = SessionMessageEntry {
            id: "u1".into(),
            role: MessageRole::User,
            parts: vec![text_part("p1", "hi")],
            created_at: ms,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        };
        let rows = rows_for_entry(&user, true, &mut parse);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].timestamp, Some(ms));

        // Assistant entries: strip on the LAST row once settled…
        let done = assistant(
            "a1",
            MessageStatus::Complete,
            vec![text_part("p1", "one\n\ntwo")],
        );
        let rows = rows_for_entry(&done, false, &mut parse);
        assert!(rows.len() >= 2);
        assert_eq!(rows.last().unwrap().timestamp, Some(done.created_at));
        assert!(rows[..rows.len() - 1].iter().all(|r| r.timestamp.is_none()));

        // …but never mid-stream (chat-view.tsx: no hover under a moving reply).
        let live = assistant(
            "a2",
            MessageStatus::Streaming,
            vec![text_part("p1", "streaming…")],
        );
        let rows = rows_for_entry(&live, false, &mut parse);
        assert!(rows.iter().all(|r| r.timestamp.is_none()));
        // Every row knows its entry (the hover group).
        assert!(rows.iter().all(|r| r.entry_id.as_ref() == live.id));
    }

    #[test]
    fn single_line_collapses_all_whitespace_runs() {
        assert_eq!(single_line("a\nb"), "a b");
        assert_eq!(single_line("  a\t\t b \r\n c  "), "a b c");
        assert_eq!(single_line("plain"), "plain");
        assert_eq!(single_line(""), "");
        assert_eq!(single_line("\n\n"), "");
    }

    #[test]
    fn chips_height_is_analytic() {
        assert_eq!(chips_height(0), 0.0);
        assert_eq!(chips_height(1), CHIPS_TOP_PAD + CHIP_HEIGHT);
        assert_eq!(
            chips_height(3),
            CHIPS_TOP_PAD + 3.0 * CHIP_HEIGHT + 2.0 * CHIP_GAP
        );
    }

    #[test]
    fn flavour_words_rotate_every_seven_seconds() {
        let seed = flavour_seed("chat-1");
        assert_eq!(flavour_word(seed, 0), flavour_word(seed, 6));
        assert_ne!(flavour_word(seed, 0), flavour_word(seed, 7));
        // Deterministic per chat; different chats usually differ in phase.
        assert_eq!(flavour_word(seed, 3), flavour_word(seed, 3));
        assert_eq!(format_elapsed(59), "59s");
        assert_eq!(format_elapsed(92), "1m 32s");
        assert_eq!(format_elapsed(-5), "0s");
    }

    #[test]
    fn sending_bridge_holds_until_the_turn_outdates_the_send() {
        let send = chrono::DateTime::parse_from_rfc3339("2026-08-13T10:00:00Z")
            .unwrap()
            .to_utc();
        let before = send - chrono::Duration::seconds(90);
        let after = send + chrono::Duration::seconds(2);
        // In flight, row still on the previous turn (or no row yet).
        assert!(sending_bridge(Some(send), Some(before)));
        assert!(sending_bridge(Some(send), None));
        // The turn started after the send fired — timer takes over.
        assert!(!sending_bridge(Some(send), Some(after)));
        // No send in flight: never a bridge, whatever the row says.
        assert!(!sending_bridge(None, Some(before)));
        assert!(!sending_bridge(None, None));
    }

    #[test]
    fn working_trailer_names_the_phase() {
        use crate::thinking_orbs::OrbState;
        use komet_proto::RunPhase;

        // Three phases, three labels — each names the wait, none of them a
        // flavour word, and the orb state comes from the existing set.
        let (starting, starting_orb) = phase_trailer(Some(RunPhase::Starting), false, "Musing");
        let (waiting, waiting_orb) = phase_trailer(Some(RunPhase::WaitingModel), false, "Musing");
        let (tool, tool_orb) = phase_trailer(Some(RunPhase::Tool), false, "Musing");
        assert_eq!(starting, "Starting the harness");
        assert_eq!(starting_orb, OrbState::Connecting);
        assert_eq!(waiting, "Waiting for the model");
        assert_eq!(waiting_orb, OrbState::Working);
        assert_eq!(tool, "Running a tool");
        assert_eq!(tool_orb, OrbState::Searching);
        assert_eq!(
            phase_trailer(Some(RunPhase::Streaming), false, "Musing").0,
            "Answering"
        );
        for label in [starting, waiting, tool] {
            assert_ne!(label, "Musing");
            assert!(!FLAVOUR_WORDS.contains(&label), "{label} is a flavour word");
        }

        // No phase frame: exactly the old behavior, so an engine without the
        // frames is unchanged.
        assert_eq!(
            phase_trailer(None, false, "Musing"),
            ("Musing", OrbState::from_flavour_word("Musing"))
        );

        // A stale frame from the previous turn never outranks the send bridge.
        assert_eq!(
            phase_trailer(Some(RunPhase::Starting), true, "Sending"),
            ("Sending", OrbState::Listening)
        );
    }

    #[test]
    fn empty_text_parts_produce_no_rows() {
        let entry = assistant(
            "m9",
            MessageStatus::Streaming,
            vec![text_part("t0", ""), text_part("t1", "   ")],
        );
        assert!(rows_for_entry(&entry, false, &mut parse).is_empty());
    }

    #[test]
    fn journal_section_renders_only_for_loading_or_ready() {
        // Issue #10: Unavailable (and no fetch yet) render nothing — the
        // chip falls back to the summary already displayed.
        assert!(!journal_section_visible(None));
        assert!(!journal_section_visible(Some(&JournalDetail::Unavailable)));
        // Loading holds a live Task (only constructible with a cx), so it is
        // covered by inspection of the match arms above, not instantiated here.
        let ready = JournalDetail::Ready {
            request: Arc::new(output_lines("Run: ls", 1)),
            response: Arc::new(output_lines("ok", OUTPUT_DETAIL_MAX_LINES)),
        };
        assert!(journal_section_visible(Some(&ready)));
    }

    #[test]
    fn journal_key_is_chat_qualified() {
        assert_eq!(
            Transcript::journal_key("chat-a", "t1").as_ref(),
            "chat-a/t1"
        );
        assert_ne!(
            Transcript::journal_key("chat-a", "t1"),
            Transcript::journal_key("chat-b", "t1")
        );
    }

    #[test]
    fn todo_diff_detail_collapses_unchanged_repeats() {
        use komet_proto::view::{TodoDiffKind, TodoDiffLine};
        // Empty diff (identical repeat call) → None: the chip falls back to
        // its one-line summary instead of re-dumping the list.
        assert!(todo_diff_detail(&[]).is_none());
        let diff = vec![
            TodoDiffLine {
                text: "new".into(),
                kind: TodoDiffKind::Added,
            },
            TodoDiffLine {
                text: "done".into(),
                kind: TodoDiffKind::Completed,
            },
        ];
        let Some(ToolDetail::Output {
            lines,
            truncated_by,
        }) = todo_diff_detail(&diff)
        else {
            panic!("expected an output block");
        };
        assert_eq!(truncated_by, 0);
        assert_eq!(
            lines.iter().map(|l| l.as_ref()).collect::<Vec<_>>(),
            vec!["+ new", "✓ done"]
        );
    }

    fn compaction_part(
        compaction_id: &str,
        status: komet_proto::CompactionStatus,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
    ) -> MessagePart {
        MessagePart::Compaction {
            id: format!("cmp-{compaction_id}"),
            compaction_id: compaction_id.into(),
            status,
            trigger: Some("auto".into()),
            tokens_before,
            tokens_after,
            error: None,
            summary: None,
            summary_bytes: None,
            summary_in_journal: false,
        }
    }

    #[test]
    fn compaction_line_only_says_what_the_agent_said() {
        use komet_proto::CompactionStatus as S;
        // The plan's sample line, at epoch 0 (the local `%H:%M` the row uses).
        let at = chrono::DateTime::from_timestamp_millis(0)
            .unwrap()
            .format("%H:%M")
            .to_string();
        assert_eq!(
            compaction_line(S::Completed, Some("auto"), Some(165_000), Some(12_000), 0),
            format!("Context compacted · 165k → 12k · auto · {at}")
        );
        // An unknown `tokens_after` is a question mark, never a derived
        // number: the gauge is a different measurement and may arrive later.
        assert_eq!(
            compaction_line(S::Completed, None, Some(165_000), None, 0),
            format!("Context compacted · 165k → ? · {at}")
        );
        // No tokens at all: no arrow segment, and no reason either.
        assert_eq!(
            compaction_line(S::Completed, None, None, None, 0),
            format!("Context compacted · {at}")
        );
        assert_eq!(
            compaction_line(S::InProgress, None, None, None, 0),
            format!("Compacting context · {at}")
        );
        assert!(
            compaction_line(S::Failed, None, None, None, 0)
                .starts_with("Context compaction failed")
        );
    }

    #[test]
    fn compaction_row_is_not_grouped_with_tools() {
        use komet_proto::CompactionStatus::Completed;
        let mut parse = |_: &str, text: &str| -> Arc<BlockTree> { Arc::new(parse_full(text)) };
        let entry = assistant(
            "a1",
            MessageStatus::Complete,
            vec![
                tool_part("t1", "ls"),
                compaction_part("c1", Completed, Some(165_000), Some(12_000)),
                tool_part("t2", "pwd"),
            ],
        );
        let rows = rows_for_entry(&entry, false, &mut parse);
        // A boundary is not an action: it ends the tool group before it and
        // starts a new one after, instead of being swallowed as a third chip.
        assert_eq!(rows.len(), 3, "a tool group, a marker, a tool group");
        assert!(matches!(rows[0].kind, RowKind::ToolGroup { .. }));
        assert!(matches!(rows[1].kind, RowKind::Compaction { .. }));
        assert!(matches!(rows[2].kind, RowKind::ToolGroup { .. }));
        let RowKind::Compaction {
            compaction_id,
            tokens_after,
            live,
            ..
        } = &rows[1].kind
        else {
            unreachable!()
        };
        assert_eq!(compaction_id.as_ref(), "c1");
        assert_eq!(*tokens_after, Some(12_000));
        assert!(!*live, "a settled boundary does not pulse");
    }

    #[test]
    fn compaction_row_rebuilds_when_the_cycle_is_refined() {
        use komet_proto::CompactionStatus::{Completed, InProgress};
        let mut parse = |_: &str, text: &str| -> Arc<BlockTree> { Arc::new(parse_full(text)) };
        let open = assistant(
            "a1",
            MessageStatus::Complete,
            vec![compaction_part("c1", InProgress, None, None)],
        );
        let closed = assistant(
            "a1",
            MessageStatus::Complete,
            vec![compaction_part(
                "c1",
                Completed,
                Some(165_000),
                Some(12_000),
            )],
        );
        let before = rows_for_entry(&open, false, &mut parse).remove(0);
        let after = rows_for_entry(&closed, false, &mut parse).remove(0);
        // Same row id (the cycle stays one line) — different version, so the
        // row diff splices it instead of keeping the cached "Compacting".
        assert_eq!(before.id, after.id);
        assert_ne!(before.version, after.version);
        assert_ne!(
            entry_fingerprint(&open, false),
            entry_fingerprint(&closed, false)
        );
    }

    #[test]
    fn compaction_row_does_not_move_the_viewport_when_at_bottom() {
        use komet_proto::CompactionStatus::{Completed, InProgress};
        let mut parse = |_: &str, text: &str| -> Arc<BlockTree> { Arc::new(parse_full(text)) };
        let open = assistant(
            "a1",
            MessageStatus::Complete,
            vec![
                tool_part("t1", "ls"),
                compaction_part("c1", InProgress, None, None),
            ],
        );
        let closed = assistant(
            "a1",
            MessageStatus::Complete,
            vec![
                tool_part("t1", "ls"),
                compaction_part("c1", Completed, Some(165_000), Some(12_000)),
            ],
        );
        let old = rows_for_entry(&open, false, &mut parse);
        let new = rows_for_entry(&closed, false, &mut parse);
        // A refined cycle must land on sync()'s remeasure path, not splice:
        // remeasure keeps old size hints and holds the absolute anchor, so a
        // user at the bottom (or scrolled back up) keeps their viewport.
        let (range, count) = diff_rows(&old, &new).expect("the compaction row is refined");
        assert_eq!(range, 1..2, "only the boundary row's line moves");
        assert_eq!(range.len(), count, "same-count in-place update");
        assert_eq!(old[1].id, new[1].id, "the boundary stays one line");
        assert_eq!(
            diff_rows(&new, &new),
            None,
            "an unchanged row set touches nothing"
        );
    }

    #[test]
    fn failed_compaction_row_keeps_its_error() {
        use komet_proto::CompactionStatus::Failed;
        let mut part = compaction_part("c1", Failed, Some(165_000), None);
        if let MessagePart::Compaction {
            error,
            summary_in_journal,
            summary_bytes,
            ..
        } = &mut part
        {
            *error = Some("the engine restarted mid-compaction".into());
            *summary_bytes = Some(4_200);
            *summary_in_journal = true;
        }
        let mut parse = |_: &str, text: &str| -> Arc<BlockTree> { Arc::new(parse_full(text)) };
        let rows = rows_for_entry(
            &assistant("a1", MessageStatus::Complete, vec![part]),
            false,
            &mut parse,
        );
        let RowKind::Compaction {
            error,
            summary_in_journal,
            summary_bytes,
            live,
            ..
        } = &rows[0].kind
        else {
            panic!("compaction row expected");
        };
        assert_eq!(
            error.as_deref(),
            Some("the engine restarted mid-compaction")
        );
        assert!(*summary_in_journal);
        assert_eq!(*summary_bytes, Some(4_200));
        assert!(!*live, "a failed cycle is settled, not in flight");
        assert!(
            compaction_has_recap(None, *summary_in_journal),
            "a journal-held recap gets a disclosure"
        );
        assert!(
            !compaction_has_recap(None, false),
            "a cycle with no summary promises nothing"
        );
    }
}
