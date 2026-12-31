//! SessionsEngine — per-chat agent runs: dispatch, steering, interrupts, input bridging,
//! journal + broadcast fan-out, and 120ms coalesced doc streaming.
//!
//! Pragmatic port of komet's `sessions.ts` (spec: feature-inventory §3.2):
//! - every `AgentEvent` is (a) appended to the on-disk run journal, (b) broadcast to
//!   in-process subscribers, (c) folded via `fold_event_into_parts` and diffed into the
//!   chat's `SessionDoc` through `SegmentWriter` on a coalesced `STREAM_COMMIT_MS` timer
//!   — except the broadcast-only frames ([`AgentEvent::ToolProgress`], a tool's
//!   live output tail, and [`AgentEvent::RunPhase`], the working phase the
//!   trailer names): neither has durable meaning, so neither is ever journaled
//!   and neither is ever folded;
//! - the user message entry is pushed to the doc immediately on dispatch (id = the
//!   command's client-minted message id, so optimistic echoes never flicker);
//! - a `Steered` event splits the assistant entry at the exact boundary;
//! - recovery (interrupt or a stale journal at boot) stamps the streaming entry `aborted`.
//!
//! Scope notes: sessions are keyed by chat id (one live run per chat). Komet's pulse
//! loop is ported as the 15s liveness heartbeat in `drive_run`; its stall watchdog is
//! deliberately NOT ported (rejected in review — agents may legitimately wait on
//! something for far longer than any timeout, and a live child IS the working signal).
//! Every dying path must instead carry its own visible error (child crash with stderr,
//! spawn failure, stream error, engine-restart recovery).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use chrono::Utc;
use futures::StreamExt;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use komet_doc::{
    CompactionSummaryPolicy, DocError, InputResponse, MessagePart, MessageRole, MessageStatus,
    ProviderSessionMark, STREAM_COMMIT_MS, SegmentWriter, SessionDoc, SubagentStatus,
    fold_event_into_parts_with, sanitize_tool_call,
};
use komet_harness::{
    CancellationToken, Harness, RunControls, SteerMessage, capabilities::supports_dynamic_mcp_bool,
    errors::classify_error,
};
use komet_proto::{
    AgentEvent, CompactionStatus, ContextHandoff, ContextSource, ContextSourceKind,
    ContextUsageSource, DoneReason, DoneStatus, ErrorKind, HarnessId, RunCause, RunPhase,
    RunRequest, SandboxLevel, Session, SessionStatus, UserInputAnswer, UserInputQuestion,
};

use crate::agent_accounts::AgentAccounts;
use crate::composio::ComposioApi;
use crate::doc_host::{ChatDocHandle, DocHost};
use crate::mcp::catalog::McpCatalog;
use crate::mcp::host::EngineMcpHost;
use crate::mcp::policy::McpPolicy;
use crate::mcp::server::{AskDecision, AskFn, McpEndpoint, PermissionAsk, RunningEndpoint};
use crate::mcp::{McpRegistry, McpSecretStore, ResolvedMcpServer};
use crate::registry::HarnessRegistry;
use crate::run_journal::RunJournal;
use crate::terminals::Terminals;
use crate::{EngineError, new_id, now_ms};

/// One journaled event: the durable seq plus the event, as broadcast to subscribers.
#[derive(Debug, Clone)]
pub struct JournaledEvent {
    pub seq: u64,
    pub event: AgentEvent,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegatedTaskStatus {
    pub task_id: String,
    pub provider: String,
    pub status: String,
    pub branch: Option<String>,
    pub result: Option<String>,
    pub partial_output: Option<String>,
    pub error: Option<String>,
}

/// Outcome of a steer attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Delivered into the live run's steering mailbox.
    Accepted,
    /// No live steerable run — the caller should dispatch the prompt as a new turn.
    NotSteerable,
}

/// Coalescing window for ephemeral tool output: at most one broadcast per
/// window per chat, however many chunks the harness streamed inside it.
const TOOL_PROGRESS_FLUSH: std::time::Duration = std::time::Duration::from_millis(100);

/// Tail retained per tool id: the open chip shows the END of a stream, and an
/// unbounded buffer would grow with `cat` of a huge file.
const TOOL_PROGRESS_CAP: usize = 4096;

/// Frames that exist only while a subscriber is looking: a tool's live output
/// tail, and the run's working phase. They are broadcast, never journaled and
/// never folded — the durable facts around them (`ToolCall`, the settled
/// `ToolResult`, the doc's own `Working` row status) say everything the
/// transcript needs. Descends `Subagent` wrappers because a child prints the
/// same kind of frame, and a long subagent run would otherwise fill the journal
/// with text nobody will ever replay.
fn is_ephemeral(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::ToolProgress { .. } | AgentEvent::RunPhase { .. } => true,
        AgentEvent::Subagent { event, .. } => is_ephemeral(event),
        _ => false,
    }
}

/// Extract a child exit code from the free-text the adapters already carry
/// ("process exited with code 1", "exit status 143"). Bounded, best-effort:
/// `None` means the producer did not expose one, never zero.
fn exit_code_from(message: &str) -> Option<i32> {
    let lower = message.to_lowercase();
    for key in ["exit code ", "exited with code ", "exit status "] {
        if let Some(ix) = lower.find(key) {
            let tail = &lower[ix + key.len()..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = digits.parse::<i32>() {
                return Some(code);
            }
        }
    }
    None
}

/// Pick the typed Error that explains this terminal frame. A matching message
/// always wins; when the Done only carries a generic/unknown text (or none),
/// the run's last typed Error is still the best explanation. A different,
/// classifiable message is newer evidence and must not be masked.
fn terminal_error_match<'a>(
    message: &str,
    last_error: Option<&'a (String, ErrorKind, Option<String>)>,
) -> Option<&'a (String, ErrorKind, Option<String>)> {
    last_error.filter(|(previous, kind, _)| {
        *kind != ErrorKind::Unknown
            && (message.trim().is_empty()
                || previous == message
                || classify_error(message, None).0 == ErrorKind::Unknown)
    })
}
/// Classify why a `Done` is not `Completed`. The typed `Error` the harness
/// already emitted wins; otherwise the Done's own error text and reason are
/// classified, with protocol/process markers as the last resort.
fn run_cause(
    status: DoneStatus,
    error: Option<&str>,
    reason: Option<DoneReason>,
    last_error: Option<&(String, ErrorKind, Option<String>)>,
) -> RunCause {
    if status == DoneStatus::Interrupted {
        return match reason {
            Some(DoneReason::EngineRestart) => RunCause::EngineRestart,
            _ => RunCause::Cancelled,
        };
    }
    let message = error.unwrap_or_default();
    if let Some((_, kind, _)) = terminal_error_match(message, last_error) {
        return RunCause::from_error_kind(*kind);
    }
    match reason {
        Some(DoneReason::ChildExit) => {
            let lower = message.to_lowercase();
            let crash = lower.contains("exit code")
                || lower.contains("exit status")
                || lower.contains("signal")
                || lower.contains("stderr")
                || lower.contains("crash");
            return if crash {
                RunCause::Crash
            } else {
                RunCause::Process
            };
        }
        Some(DoneReason::PromptStall) => return RunCause::Timeout,
        Some(DoneReason::NoRunningTurn) => return RunCause::Protocol,
        Some(DoneReason::UserRequested) => return RunCause::Cancelled,
        Some(DoneReason::EngineRestart) => return RunCause::EngineRestart,
        _ => {}
    }
    let (kind, _) = classify_error(message, None);
    if kind != ErrorKind::Unknown {
        return RunCause::from_error_kind(kind);
    }
    let lower = message.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&[
        "without done",
        "without a done",
        "protocol",
        "empty turn",
        "unexpected end",
        "stream ended",
    ]) {
        return RunCause::Protocol;
    }
    if has(&[
        "failed to spawn",
        "could not spawn",
        "failed to start",
        "could not start",
        "not installed",
        "launch",
    ]) {
        return RunCause::Process;
    }
    RunCause::Unknown
}

/// Terminal frame for a path that knows its cause without a harness Error
/// (request validation, policy rejection). Published immediately before Done.
fn explicit_run_outcome(result: DoneStatus, cause: RunCause, message: &str) -> AgentEvent {
    AgentEvent::RunOutcome {
        result,
        cause,
        message: Some(message.to_owned()),
        detail: None,
        exit_code: None,
    }
}
/// Build the additive terminal frame for a non-clean Done. It is published
/// BEFORE the Done so the journal's "last event is Done" invariant holds.
fn terminal_outcome(
    status: DoneStatus,
    error: Option<&str>,
    reason: Option<DoneReason>,
    last_error: Option<&(String, ErrorKind, Option<String>)>,
) -> AgentEvent {
    // A user stop / restart is not the run's last provider error: keep those
    // diagnostics off the cancellation frame so the two stay distinguishable.
    if status == DoneStatus::Interrupted {
        return AgentEvent::RunOutcome {
            result: status,
            cause: run_cause(status, error, reason, None),
            message: error
                .filter(|error| !error.trim().is_empty())
                .map(ToOwned::to_owned),
            detail: None,
            exit_code: None,
        };
    }
    let message = error
        .filter(|error| !error.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| last_error.map(|(message, _, _)| message.clone()));
    let cause = run_cause(status, message.as_deref(), reason, last_error);
    let detail = terminal_error_match(message.as_deref().unwrap_or_default(), last_error)
        .and_then(|(_, _, detail)| detail.clone());
    let exit_code = message
        .as_deref()
        .and_then(exit_code_from)
        .or_else(|| detail.as_deref().and_then(exit_code_from));
    AgentEvent::RunOutcome {
        result: status,
        cause,
        message,
        detail,
        exit_code,
    }
}

/// The phase the live run is in after this harness event, `Some` only when the
/// event CHANGES it — so a streamed turn broadcasts one frame, not one per
/// delta. `None` on `Done`: the row settles, so there is no wait left to name.
/// A harness that never signals stays on the phase it was dispatched with.
fn phase_change(event: &AgentEvent, current: Option<RunPhase>) -> Option<RunPhase> {
    let next = match event {
        AgentEvent::SessionStarted { .. } => RunPhase::WaitingModel,
        AgentEvent::TextDelta { text } | AgentEvent::ReasoningDelta { text }
            if !text.is_empty() =>
        {
            RunPhase::Streaming
        }
        AgentEvent::ToolCall { .. } => RunPhase::Tool,
        _ => return None,
    };
    (current != Some(next)).then_some(next)
}

/// Live counters of one subagent feed, held in the host's memory for the length
/// of the run. Neither the doc nor the journal carries them: the spawn chip
/// reads them ONCE at the child's terminal event, and `WatchActivity` snapshots
/// them per frame — so "3 tools · 12 s" is visible while the child runs without
/// the parent doc being rewritten for every one of those tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentFeed {
    /// Tools this feed ran — its own `ToolCall`s, never a nested child's.
    pub tool_count: u64,
    /// Host clock at the feed's first frame. A cycle's length is the difference
    /// of two readings of this same clock, so a viewer never has to trust one.
    pub started_at_ms: i64,
    /// Lifecycle the engine last read off this feed's own wrappers.
    pub status: SubagentStatus,
    /// Chip label of the last tool this feed started ("Read", "Run", …) — the
    /// spawn chip's one-line answer to "what is the child doing now". The LABEL
    /// only, never its arguments: a command line can carry a secret, and the
    /// arguments a viewer wants are one click away, in the transcript tab.
    pub last_tool: Option<&'static str>,
}

/// What one hub event did to a feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedHit {
    /// The feed started a tool; the payload is its chip label.
    Tool(&'static str),
    Status(SubagentStatus),
    /// The parent's spawn chip: opens the feed once, never restarts it.
    Opened,
}

/// The feeds one hub event touched, keyed by the parent they belong to. Same
/// attribution rule as [`crate::run_journal::project_feed`]: an event counts for
/// the feed its DIRECT wrapper names, so a sub-subagent's tools land on the
/// child that ran them and never inflate the root's chip.
pub(crate) fn touched_feeds(event: &AgentEvent) -> Vec<(String, FeedHit)> {
    let mut hits = Vec::new();
    if let AgentEvent::ToolCall { call, id, .. } = event
        && call.is_subagent_spawn()
    {
        // The spawn itself opens the feed: from here the chip is live, and the
        // clock starts before the child's first frame arrives. A re-emitted
        // spawn (title/rawInput refresh) must not reset a settled feed, so this
        // is an open-only hit, not a `Running` transition.
        hits.push((id.clone(), FeedHit::Opened));
    }
    if let AgentEvent::Subagent {
        parent_tool_use_id,
        event,
    } = event
    {
        let hit = match &**event {
            AgentEvent::ToolCall { call, .. } => {
                Some(FeedHit::Tool(komet_proto::view::tool_chip_content(call).0))
            }
            AgentEvent::Done { status, .. } => Some(FeedHit::Status(match status {
                DoneStatus::Errored => SubagentStatus::Failed,
                _ => SubagentStatus::Done,
            })),
            // A steer resurrects: the child works again, and the numbers the
            // chip will carry are the new cycle's, not the settled one's.
            AgentEvent::UserMessage { .. } => Some(FeedHit::Status(SubagentStatus::Running)),
            _ => None,
        };
        if let Some(hit) = hit {
            hits.push((parent_tool_use_id.clone(), hit));
        }
        hits.extend(touched_feeds(event));
    }
    hits
}

/// Read-only handle on the host's live counters, so the RPC layer can snapshot a
/// feed while streaming it without reaching into engine state.
#[derive(Clone, Default)]
pub struct SubagentFeeds {
    by_chat: Arc<Mutex<HashMap<String, HashMap<String, SubagentFeed>>>>,
}

impl SubagentFeeds {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, SubagentFeed>>> {
        self.by_chat.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply the feeds an event touched. A feed unknown to this run opens at
    /// `seen_at` — a harness that streams child frames without announcing the
    /// spawn still gets counted, from the first frame it sent.
    pub(crate) fn record(&self, chat_id: &str, hits: &[(String, FeedHit)], seen_at: i64) {
        if hits.is_empty() {
            return;
        }
        let mut by_chat = self.lock();
        let feeds = by_chat.entry(chat_id.to_owned()).or_default();
        for (parent, hit) in hits {
            let feed = feeds.entry(parent.clone()).or_insert(SubagentFeed {
                tool_count: 0,
                started_at_ms: seen_at,
                status: SubagentStatus::Running,
                last_tool: None,
            });
            match *hit {
                // `or_insert` above already opened an absent feed at
                // `seen_at`; an existing one keeps its counters and status.
                FeedHit::Opened => {}
                FeedHit::Tool(name) => {
                    feed.tool_count += 1;
                    feed.last_tool = Some(name);
                }
                FeedHit::Status(status) => {
                    if status == SubagentStatus::Running && feed.status != SubagentStatus::Running {
                        feed.tool_count = 0;
                        feed.started_at_ms = seen_at;
                        // The new cycle has not run a tool yet; the settled
                        // cycle's last one is not an answer to "what now".
                        feed.last_tool = None;
                    }
                    feed.status = status;
                }
            }
        }
    }

    /// The counters of one live feed, as this host measured them. `None` is "no
    /// run here counted this feed" — an old chat, another device, or a feed that
    /// settled and was retired with its run — which the activity frame reports
    /// by simply carrying no numbers rather than zeros.
    pub fn get(&self, chat_id: &str, parent: &str) -> Option<SubagentFeed> {
        self.lock().get(chat_id)?.get(parent).copied()
    }

    /// Retire a run's counters: they describe a turn that is over, and a doc
    /// chip already carries whatever survived of them.
    fn clear(&self, chat_id: &str) {
        self.lock().remove(chat_id);
    }
}

/// The chip's single terminal write: the host stamps the child's measured
/// numbers on its spawn chip when the child settles, and nothing else in the
/// run touches the doc. An absent chip (a spawn this fold never saw) is left
/// absent — the numbers have nothing to describe.
fn stamp_subagent_terminal(
    folded: &mut [MessagePart],
    parent: &str,
    feed: SubagentFeed,
    settled_at: i64,
) {
    for part in folded.iter_mut() {
        if let MessagePart::Tool {
            id,
            call,
            subagent_duration_ms,
            subagent_tool_count,
            ..
        } = part
            && id == parent
            && call.is_subagent_spawn()
        {
            *subagent_tool_count = Some(feed.tool_count);
            *subagent_duration_ms = Some(settled_at.saturating_sub(feed.started_at_ms) as u64);
        }
    }
}

/// Per-tool ephemeral output buffer for one run ([`AgentEvent::ToolProgress`]).
/// Entries keep their arrival order so a coalesced flush broadcasts the tools
/// in the sequence the user would have seen them print.
#[derive(Default)]
struct ToolProgressBuffer {
    order: Vec<String>,
    pending: HashMap<String, String>,
}

impl ToolProgressBuffer {
    /// Fold one chunk in. `append` extends the stream (a delta wire); anything
    /// else is the content so far and replaces it.
    fn push(&mut self, id: &str, text: &str, append: bool) {
        if !self.pending.contains_key(id) {
            self.order.push(id.to_owned());
        }
        let tail = self.pending.entry(id.to_owned()).or_default();
        if append {
            tail.push_str(text);
        } else {
            *tail = text.to_owned();
        }
        trim_tail(tail, TOOL_PROGRESS_CAP);
    }

    /// Drain every buffered tail, in arrival order.
    fn take(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::with_capacity(self.order.len());
        for id in std::mem::take(&mut self.order) {
            if let Some(text) = self.pending.remove(&id) {
                out.push((id, text));
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Drop the front of `s` until it fits in `cap` bytes, on a char boundary.
fn trim_tail(s: &mut String, cap: usize) {
    if s.len() <= cap {
        return;
    }
    let mut cut = s.len() - cap;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    s.drain(..cut);
}

/// A question set the harness is parked on. `secret_ids` names the questions
/// whose answer must never leave the host's memory (doc, journal, broadcast);
/// the harness itself still receives the real answers through `resolver`.
struct PendingInput {
    resolver: oneshot::Sender<Vec<UserInputAnswer>>,
    secret_ids: Vec<String>,
}

type PendingInputs = Arc<Mutex<HashMap<String, PendingInput>>>;

/// The durable/broadcast copy of an answer set: a secret field's content is
/// replaced with the withheld marker, never carrying what the user typed.
fn redact_secret_answers(
    answers: Vec<UserInputAnswer>,
    secret_ids: &[String],
) -> Vec<UserInputAnswer> {
    if secret_ids.is_empty() {
        return answers;
    }
    answers
        .into_iter()
        .map(|mut answer| {
            let secret = secret_ids.iter().any(|id| id == &answer.question_id);
            let answered = !answer.labels.is_empty() || answer.free_text.is_some();
            if secret && answered {
                answer.labels.clear();
                answer.free_text = Some(komet_proto::WITHHELD_SECRET_ANSWER.to_owned());
            }
            answer
        })
        .collect()
}

type PendingPermissionChoices =
    Arc<Mutex<HashMap<String, oneshot::Sender<komet_proto::PermissionChoice>>>>;

struct McpPermissionCancellation {
    pending: PendingPermissionChoices,
    engine_tx: mpsc::UnboundedSender<AgentEvent>,
    sessions: SessionsEngine,
    chat_id: String,
    request_id: String,
}

impl Drop for McpPermissionCancellation {
    fn drop(&mut self) {
        let Some(resolver) = lock(&self.pending).remove(&self.request_id) else {
            return;
        };
        drop(resolver);
        let choice = komet_proto::PermissionChoice::Deny;
        let _ = self.engine_tx.send(AgentEvent::PermissionResolved {
            request_id: self.request_id.clone(),
            choice,
        });
        match self.sessions.doc_handle(&self.chat_id) {
            Ok(handle) => {
                if let Err(error) = handle.doc().resolve_permission(&self.request_id) {
                    tracing::warn!(
                        chat = %self.chat_id,
                        request = %self.request_id,
                        error = %error,
                        "failed to resolve cancelled MCP permission"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    chat = %self.chat_id,
                    request = %self.request_id,
                    error = %error,
                    "failed to find document for cancelled MCP permission"
                );
            }
        }
    }
}

/// A harness-native session id plus the cwd it was created under. Harness
/// session stores are cwd-scoped (claude keys conversations by project
/// directory — komet sessions.ts:563 "harness session stores are keyed by
/// cwd"), so resume is only injected for runs launched from the same cwd.
#[derive(Debug, Clone)]
struct HarnessSessionRef {
    harness: HarnessId,
    session_id: String,
    cwd: String,
}

struct RunHandle {
    run_id: String,
    steerable: bool,
    steer_tx: mpsc::Sender<SteerMessage>,
    /// Harness-level cancellation (protocol interrupt + child teardown).
    interrupt_token: CancellationToken,
    /// Engine-level cancel: arms the run task's grace deadline so a harness that
    /// ignores its token can never strand the run.
    cancel: watch::Sender<bool>,
    engine_tx: mpsc::UnboundedSender<AgentEvent>,
    pending_inputs: PendingInputs,
    pending_permissions: PendingPermissionChoices,
    /// Steers accepted into the mailbox but not yet confirmed by a `Steered`
    /// event — the at-least-once ledger. A run can die with accepted steers
    /// still in its mailbox (idle reaper vs. a routed send; a mid-turn error
    /// discarding queued boundary steers): the run task drains this at exit
    /// and re-dispatches each entry as a fresh turn, so an accepted message
    /// can never silently evaporate from a transcript that shows it as sent.
    routed_steers: Arc<Mutex<std::collections::VecDeque<RoutedSteer>>>,
}

/// One accepted-but-unconfirmed steer: enough to re-dispatch it verbatim.
#[derive(Debug, Clone)]
struct RoutedSteer {
    prompt: String,
    message_id: String,
}

struct Inner {
    device_id: String,
    journal: Arc<RunJournal>,
    registry: Arc<HarnessRegistry>,
    mcp_registry: Arc<McpRegistry>,
    mcp_secrets: Arc<McpSecretStore>,
    agent_accounts: OnceLock<AgentAccounts>,
    /// Device-local PTY terminals. The internal MCP catalog reaches them
    /// through this back-edge for the `terminal_list` / `terminal_read` tools
    /// (the agent gate itself lives in `crate::terminals`).
    terminals: OnceLock<Terminals>,
    /// Set-once: the agent→visible-Browser job bridge (MCP `browser_*` tools
    /// wait on it; the UI executor drains it over IPC).
    browser_bridge: OnceLock<Arc<crate::browser_bridge::BrowserBridge>>,
    /// Set-once: the device-local encrypted credential vault (MCP `vault_*`
    /// tools and the Settings → Vault RPC surface share this handle).
    vault: OnceLock<Arc<crate::vault::VaultStore>>,
    /// Set-once (first wins), cleared on runtime retirement: sessions and
    /// doc-host reference each other through Arcs, so this back-edge must be
    /// severable for a replaced engine graph to drop.
    doc_host: Mutex<Option<DocHost>>,
    /// chat_id → live run.
    runs: Mutex<HashMap<String, RunHandle>>,
    /// chat_id → broadcast hub (retained across runs so subscribers survive turns).
    hubs: Mutex<HashMap<String, broadcast::Sender<JournaledEvent>>>,
    statuses: Mutex<HashMap<String, Session>>,
    sessions_tx: watch::Sender<Vec<Session>>,
    /// Last dispatched request per chat — the steer→new-turn fallback re-derives its
    /// run config from this (chat config rows land with the workspace doc in M4).
    last_requests: Mutex<HashMap<String, RunRequest>>,
    /// Harness-native session ids per chat (resume continuity across turns) —
    /// the live-process cache over the durable copy on the workspace chat row
    /// (komet kept the same pair on `chats.harness_session_id`). An empty
    /// session id is the "do not resume" tombstone after a rejected resume.
    harness_sessions: Mutex<HashMap<String, HarnessSessionRef>>,
    /// Latest context-window snapshot per chat (replaced, not summed).
    usage_stats: Mutex<HashMap<String, komet_proto::ContextUsageStats>>,
    /// Last model seen in `SessionStarted` per chat — `AgentEvent::Usage`
    /// carries token counts only, so the usage index reads the model here.
    models: Mutex<HashMap<String, String>>,
    /// Local usage-history sink (wired at engine assembly; absent in bare tests).
    usage_store: OnceLock<Arc<crate::usage::UsageStore>>,
    /// Auto-titler for untitled chats (wired at engine assembly; absent in bare tests).
    titles: OnceLock<crate::titles::TitleGenerator>,
    /// Fired with `(chat_id, cwd)` when a user prompt starts a turn (fresh
    /// dispatch or accepted steer) — the diff sync snapshots the checkout tree
    /// for the Changes pane's "Latest turn" scope. Absent in bare tests.
    turn_listener: OnceLock<TurnListener>,
    /// Fired after a completed Done frame has been appended to the local journal.
    /// The sequence is the durable idempotency key; origin is explicit run provenance.
    session_completed_listener: OnceLock<SessionCompletedListener>,
    /// Automation origin for the current unattended run in a chat. Transient
    /// provenance set before dispatch and removed when the run emits Done.
    automation_origins: Mutex<HashMap<String, String>>,
    /// Exact Composio tools authorized for an automation run. `Some(empty)`
    /// still marks an automation so its broader MCP surfaces stay disabled.
    automation_composio_tools: Mutex<HashMap<String, Vec<String>>>,
    /// D4 — permission-bridge hang guard: a runtime permission request left
    /// unanswered this long is auto-DENIED (Deny also interrupts the run) and
    /// its doc part resolved. `None` disables the guard entirely.
    permission_timeout: Mutex<Option<std::time::Duration>>,
    /// Opt-in: copy a compaction summary's TEXT into the synchronized doc
    /// instead of leaving it in the host's run journal only. Off by default —
    /// the summary is model prose about the whole conversation, so writing it
    /// into the oplog replicates it to every device forever, and a recap that
    /// quotes what the user asked to have compacted travels further than the
    /// transcript it came from.
    compaction_summary_in_doc: AtomicBool,
    /// Live per-subagent counters (see [`SubagentFeeds`]) — the host's only
    /// record of a child's tool count and elapsed time while it runs.
    subagent_feeds: SubagentFeeds,
    /// Local project-memory indexer (issue #78 Ph.1): allow-listed event
    /// projection → bounded queue → SQLite writer. Absent in bare tests.
    memory: OnceLock<Arc<crate::memory::MemoryIndexer>>,
    /// Local automation definitions exposed through the internal Komet MCP.
    automations: OnceLock<Arc<crate::AutomationService>>,
    /// Device-local repository manager used to create isolated delegated-task
    /// checkouts. Absent in bare tests.
    repos: OnceLock<crate::repos::Repos>,
}

/// Turn-start hook: called with `(chat_id, cwd)`.
pub type TurnListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Completion hook: called with `(chat_id, journal_sequence, origin automation)` after durable append.
pub type SessionCompletedListener = Arc<dyn Fn(&str, u64, Option<String>) + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct SessionsEngine {
    inner: Arc<Inner>,
}

impl SessionsEngine {
    pub fn new(
        device_id: String,
        journal: Arc<RunJournal>,
        registry: Arc<HarnessRegistry>,
        mcp_registry: Arc<McpRegistry>,
        mcp_secrets: Arc<McpSecretStore>,
    ) -> Self {
        let (sessions_tx, _) = watch::channel(Vec::new());
        Self {
            inner: Arc::new(Inner {
                device_id,
                journal,
                registry,
                mcp_registry,
                mcp_secrets,
                agent_accounts: OnceLock::new(),
                terminals: OnceLock::new(),
                browser_bridge: OnceLock::new(),
                vault: OnceLock::new(),
                doc_host: Mutex::new(None),
                runs: Mutex::new(HashMap::new()),
                hubs: Mutex::new(HashMap::new()),
                statuses: Mutex::new(HashMap::new()),
                sessions_tx,
                last_requests: Mutex::new(HashMap::new()),
                harness_sessions: Mutex::new(HashMap::new()),
                usage_stats: Mutex::new(HashMap::new()),
                models: Mutex::new(HashMap::new()),
                usage_store: OnceLock::new(),
                titles: OnceLock::new(),
                turn_listener: OnceLock::new(),
                session_completed_listener: OnceLock::new(),
                automation_origins: Mutex::new(HashMap::new()),
                automation_composio_tools: Mutex::new(HashMap::new()),
                permission_timeout: Mutex::new(Some(std::time::Duration::from_secs(10 * 60))),
                compaction_summary_in_doc: AtomicBool::new(matches!(
                    std::env::var("KOMET_COMPACTION_SUMMARY_IN_DOC")
                        .ok()
                        .as_deref()
                        .unwrap_or("0")
                        .trim(),
                    "1" | "true" | "yes" | "on"
                )),
                subagent_feeds: SubagentFeeds::default(),
                memory: OnceLock::new(),
                automations: OnceLock::new(),
                repos: OnceLock::new(),
            }),
        }
    }

    /// Whether compaction summary text is written into the doc (see the
    /// `compaction_summary_in_doc` field). Device-local, like the permission
    /// guard above: it decides what THIS host puts in its own doc.
    pub fn set_compaction_summary_in_doc(&self, enabled: bool) {
        self.inner
            .compaction_summary_in_doc
            .store(enabled, Ordering::Relaxed);
    }

    pub fn set_agent_accounts(&self, accounts: AgentAccounts) {
        if self.inner.agent_accounts.set(accounts).is_err() {
            tracing::warn!("agent accounts service was already wired to sessions");
        }
    }

    /// Wire the local usage-history store (once per engine graph).
    pub fn set_usage_store(&self, store: Arc<crate::usage::UsageStore>) {
        if self.inner.usage_store.set(store).is_err() {
            tracing::warn!("usage store was already wired to sessions");
        }
    }

    /// The usage-history store, when the engine wired one.
    pub fn usage_store(&self) -> Option<Arc<crate::usage::UsageStore>> {
        self.inner.usage_store.get().cloned()
    }

    /// Wire the local project-memory indexer (once per engine graph).
    pub fn set_memory(&self, indexer: Arc<crate::memory::MemoryIndexer>) {
        if self.inner.memory.set(indexer).is_err() {
            tracing::warn!("memory indexer was already wired to sessions");
        }
    }

    /// The project-memory indexer, when the engine wired one.
    pub fn memory(&self) -> Option<Arc<crate::memory::MemoryIndexer>> {
        self.inner.memory.get().cloned()
    }

    /// Wire this engine's local automation service for Komet Pilot tools.
    pub fn set_automation_service(&self, service: Arc<crate::AutomationService>) {
        if self.inner.automations.set(service).is_err() {
            tracing::warn!("automation service was already wired to sessions");
        }
    }

    pub fn set_repos(&self, repos: crate::repos::Repos) {
        if self.inner.repos.set(repos).is_err() {
            tracing::warn!("repository manager was already wired to sessions");
        }
    }

    pub fn repos(&self) -> Option<crate::repos::Repos> {
        self.inner.repos.get().cloned()
    }

    /// The local automation service, when wired (absent in bare test runtimes).
    pub fn automation_service(&self) -> Option<Arc<crate::AutomationService>> {
        self.inner.automations.get().cloned()
    }

    /// Wire the device's terminals so the internal MCP catalog can answer
    /// `terminal_list` / `terminal_read` (once per engine graph).
    pub fn set_terminals(&self, terminals: Terminals) {
        if self.inner.terminals.set(terminals).is_err() {
            tracing::warn!("terminals were already wired to sessions");
        }
    }

    /// The device's terminals, when wired (`None` in bare test runtimes).
    pub fn terminals(&self) -> Option<Terminals> {
        self.inner.terminals.get().cloned()
    }

    /// Wire the browser bridge so the internal MCP catalog can answer the
    /// `browser_*` tools and the RPC surface can serve the UI executor
    /// (once per engine graph).
    pub fn set_browser_bridge(&self, bridge: Arc<crate::browser_bridge::BrowserBridge>) {
        if self.inner.browser_bridge.set(bridge).is_err() {
            tracing::warn!("browser bridge was already wired to sessions");
        }
    }

    /// The browser bridge, when wired (`None` in bare test runtimes).
    pub fn browser_bridge(&self) -> Option<Arc<crate::browser_bridge::BrowserBridge>> {
        self.inner.browser_bridge.get().cloned()
    }

    /// Wire the credential vault (once per engine graph; device-local like
    /// the browser bridge — remote environments never see it).
    pub fn set_vault(&self, vault: Arc<crate::vault::VaultStore>) {
        if self.inner.vault.set(vault).is_err() {
            tracing::warn!("vault was already wired to sessions");
        }
    }

    /// The credential vault, when wired (`None` in bare test runtimes).
    pub fn vault(&self) -> Option<Arc<crate::vault::VaultStore>> {
        self.inner.vault.get().cloned()
    }

    /// Test-only constructor with ephemeral MCP stores.
    pub fn new_for_tests(
        device_id: String,
        journal: Arc<RunJournal>,
        registry: Arc<HarnessRegistry>,
    ) -> Self {
        Self::new(
            device_id,
            journal,
            registry,
            Arc::new(McpRegistry::empty(std::env::temp_dir())),
            Arc::new(McpSecretStore::ephemeral()),
        )
    }

    /// D4 — tune (or disable with `None`) the permission-bridge hang guard.
    /// Already-pending requests keep the timeout they were created with.
    pub fn set_permission_timeout(&self, timeout: Option<std::time::Duration>) {
        *lock(&self.inner.permission_timeout) = timeout;
    }

    /// Retrieve context & token usage metrics for a chat session.
    pub fn usage_for(&self, chat_id: &str) -> Option<komet_proto::ContextUsageStats> {
        lock(&self.inner.usage_stats).get(chat_id).cloned()
    }

    /// Wire the doc host (called once at engine assembly; the two services are mutually
    /// referential by design — sessions stream into docs, docs execute commands here).
    pub fn set_doc_host(&self, host: DocHost) {
        // First set wins (the OnceLock contract this slot replaced).
        let mut slot = lock(&self.inner.doc_host);
        if slot.is_none() {
            *slot = Some(host);
        }
    }

    /// Sever the doc-host back-edge (runtime retirement; the doc host's
    /// `shutdown_workers` clears its own sessions edge). Every access site
    /// already treats a missing doc host as "not wired".
    pub fn clear_doc_host(&self) {
        lock(&self.inner.doc_host).take();
    }

    /// Wire the chat auto-titler (called once at engine assembly). After each
    /// completed exchange the run task fires it for still-untitled chats.
    pub fn set_titles(&self, titles: crate::titles::TitleGenerator) {
        let _ = self.inner.titles.set(titles);
    }

    /// Wire the turn-start listener (called once at engine assembly).
    pub fn set_turn_listener(&self, listener: TurnListener) {
        let _ = self.inner.turn_listener.set(listener);
    }

    /// Wire the local automation completion hook (once per engine graph).
    pub fn set_session_completed_listener(&self, listener: SessionCompletedListener) {
        let _ = self.inner.session_completed_listener.set(listener);
    }

    /// Tag the next run in this chat with its automation origin before queueing it.
    pub fn set_automation_origin(&self, chat_id: &str, automation_id: &str) {
        lock(&self.inner.automation_origins).insert(chat_id.to_string(), automation_id.to_string());
    }

    pub fn set_automation_composio_tools(&self, chat_id: &str, tools: Vec<String>) {
        lock(&self.inner.automation_composio_tools).insert(chat_id.to_string(), tools);
    }

    /// Clear provenance when an unattended command could not be queued.
    pub(crate) fn clear_automation_origin(&self, chat_id: &str) {
        lock(&self.inner.automation_origins).remove(chat_id);
        lock(&self.inner.automation_composio_tools).remove(chat_id);
    }

    fn note_turn_start(&self, chat_id: &str, cwd: &str) {
        if let Some(listener) = self.inner.turn_listener.get() {
            listener(chat_id, cwd);
        }
    }

    fn doc_handle(&self, chat_id: &str) -> Result<Arc<ChatDocHandle>, EngineError> {
        let host = self
            .inner
            .doc_host()
            .ok_or_else(|| EngineError::Other("doc host not wired into sessions engine".into()))?;
        host.open(chat_id)
    }

    /// Status watch: the full session list, re-sent on every transition.
    pub fn watch_sessions(&self) -> watch::Receiver<Vec<Session>> {
        self.inner.sessions_tx.subscribe()
    }

    pub fn session_status(&self, chat_id: &str) -> Option<Session> {
        lock(&self.inner.statuses).get(chat_id).cloned()
    }

    /// Any run currently working or blocked on input — the auto-updater's
    /// "don't restart from under a session" gate.
    pub fn any_active(&self) -> bool {
        lock(&self.inner.statuses).values().any(|s| {
            matches!(
                s.status,
                komet_proto::SessionStatus::Working | komet_proto::SessionStatus::AwaitingInput
            )
        })
    }

    /// The last request dispatched for a chat (steer→new-turn fallback).
    pub fn last_request(&self, chat_id: &str) -> Option<RunRequest> {
        lock(&self.inner.last_requests).get(chat_id).cloned()
    }

    /// Create a separate provider-owned child chat on a fresh git worktree.
    /// The worktree starts at the parent's current committed branch; dirty
    /// files in the primary checkout are neither copied nor modified.
    pub async fn delegate_task(
        &self,
        parent_chat_id: &str,
        provider: HarnessId,
        model: Option<&str>,
        task: &str,
    ) -> Result<DelegatedTaskStatus, String> {
        self.delegate_task_inner(
            parent_chat_id,
            provider,
            model,
            None,
            task,
            None,
            false,
            None,
        )
        .await
    }

    /// Create an isolated executor chat using an explicit role and permission ceiling.
    pub async fn delegate_orchestrator_task(
        &self,
        parent_chat_id: &str,
        role: &komet_proto::OrchestratorRoleConfig,
        permission: SandboxLevel,
        run_id: &str,
        task_id: &str,
        task: &str,
    ) -> Result<DelegatedTaskStatus, String> {
        self.delegate_task_inner(
            parent_chat_id,
            role.harness,
            Some(&role.model),
            role.reasoning,
            task,
            Some(permission),
            true,
            Some(format!("orchestrator:{run_id}:{task_id}")),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // delegation seam shared by both callers
    async fn delegate_task_inner(
        &self,
        parent_chat_id: &str,
        provider: HarnessId,
        model: Option<&str>,
        reasoning: Option<komet_proto::ReasoningLevel>,
        task: &str,
        permission_ceiling: Option<SandboxLevel>,
        allow_same_provider: bool,
        child_tag: Option<String>,
    ) -> Result<DelegatedTaskStatus, String> {
        const MAX_TASK_CHARS: usize = 12_000;
        const MAX_CHILDREN: usize = 8;

        let task = task.trim();
        if task.is_empty() || task.chars().count() > MAX_TASK_CHARS {
            return Err(format!(
                "task must contain between 1 and {MAX_TASK_CHARS} characters"
            ));
        }
        let workspace = self
            .inner
            .workspace()
            .ok_or_else(|| "Workspace registry is unavailable".to_string())?;
        let parent = workspace
            .chat(parent_chat_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Parent session was not found".to_string())?;
        if parent.device_id != self.inner.device_id || parent.archived {
            return Err("Delegation is only available from an active session hosted here".into());
        }

        let parent_request = self
            .last_request(parent_chat_id)
            .ok_or_else(|| "The parent session has no active provider request".to_string())?;
        let active_permission = permission_ceiling.unwrap_or(parent_request.sandbox);
        let parent_config_permission = parent
            .config
            .as_ref()
            .map(|config| config.sandbox)
            .unwrap_or(parent_request.sandbox);
        if !crate::orchestrator::permission_within(active_permission, parent_config_permission) {
            return Err(
                "The requested executor permission exceeds the parent's active permission".into(),
            );
        }
        if active_permission == SandboxLevel::ReadOnly && !allow_same_provider {
            return Err("A read-only parent session cannot delegate a writable task".into());
        }
        // The parent's provider-native options are level-derived; the child runs on the
        // plain `active_permission` level, so its request is built without them below.
        let parent_provider = parent_request
            .harness
            .or_else(|| parent.config.as_ref().map(|config| config.harness))
            .ok_or_else(|| "The parent session provider is unknown".to_string())?;
        if provider == parent_provider && !allow_same_provider {
            return Err("Choose a different provider for cross-provider delegation".into());
        }
        if provider == HarnessId::Mock {
            return Err("The mock harness cannot run delegated tasks".into());
        }
        if provider == HarnessId::CustomAcp && model.is_none_or(str::is_empty) {
            return Err("Select a configured custom ACP agent in the model field".into());
        }

        let descriptor = self
            .inner
            .registry
            .descriptors()
            .into_iter()
            .find(|descriptor| descriptor.id == provider)
            .ok_or_else(|| format!("Provider {:?} is unavailable", provider))?;
        if !descriptor.enabled.unwrap_or(false) || !descriptor.installed {
            return Err(format!(
                "Provider {:?} must be enabled and installed on this device",
                provider
            ));
        }

        let existing_children = workspace
            .read_chats()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|chat| chat.parent_chat_id.as_deref() == Some(parent_chat_id))
            .count();
        if existing_children >= MAX_CHILDREN {
            return Err(format!(
                "A session can have at most {MAX_CHILDREN} delegated tasks"
            ));
        }

        if let Some(tag) = &child_tag
            && let Some(child) = workspace
                .read_chats()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|chat| {
                    chat.parent_chat_id.as_deref() == Some(parent_chat_id)
                        && chat
                            .title
                            .as_deref()
                            .is_some_and(|title| title.starts_with(tag))
                })
        {
            return self.delegated_task_status(parent_chat_id, &child.id);
        }

        let repos = self
            .repos()
            .ok_or_else(|| "Isolated worktree service is unavailable".to_string())?;
        let parent_cwd = parent_request.cwd.clone();
        let checkout = repos
            .checkout_state(std::path::Path::new(&parent_cwd))
            .await;
        let (repo_root, base_branch) = match checkout {
            komet_proto::GitCheckoutState::Ready { root, branch, .. } if branch != "HEAD" => {
                (std::path::PathBuf::from(root), branch)
            }
            komet_proto::GitCheckoutState::Ready { .. } => {
                return Err("Delegated tasks need a named base branch, not detached HEAD".into());
            }
            komet_proto::GitCheckoutState::NotRepository { .. } => {
                return Err("Delegated tasks require a git-backed project checkout".into());
            }
            komet_proto::GitCheckoutState::Error { message, .. } => {
                return Err(format!("Could not verify an isolated checkout: {message}"));
            }
        };
        let worktree = repos
            .create_worktree(&repo_root, &base_branch)
            .await
            .map_err(|error| format!("Could not create an isolated task worktree: {error}"))?;

        let child_id = crate::new_id();
        let selected_model = model.map(str::trim).filter(|model| !model.is_empty());
        let child_config = komet_proto::ChatConfig {
            harness: provider,
            model: selected_model.map(str::to_owned),
            reasoning,
            model_options: serde_json::Map::new(),
            sandbox: active_permission,
            mcp_server_ids: Vec::new(),
            orchestrator: None,
        };
        let create_result = (|| {
            workspace.create_chat(
                &child_id,
                parent.space_id.as_deref(),
                Some(&self.inner.device_id),
                Some(child_config),
                Some(worktree.path.clone()),
            )?;
            workspace.set_chat_parent(&child_id, parent_chat_id)?;
            workspace.rename_chat(
                &child_id,
                &child_tag.as_ref().map_or_else(
                    || format!("Delegated: {}", task.chars().take(64).collect::<String>()),
                    |tag| format!("{tag} {}", task.chars().take(64).collect::<String>()),
                ),
            )?;
            workspace.set_chat_branch(&child_id, &worktree.branch)?;
            if let Some(checkout_id) = worktree.checkout_id.as_deref() {
                workspace.set_chat_checkout(&child_id, checkout_id)?;
            }
            Ok::<(), crate::EngineError>(())
        })();
        if let Err(error) = create_result {
            let _ = workspace.delete_chat(&child_id);
            let _ = repos
                .delete_worktree(&repo_root, std::path::Path::new(&worktree.path))
                .await;
            return Err(format!("Could not persist delegated session: {error}"));
        }

        let mut request = parent_request;
        request.prompt = task.to_owned();
        request.harness = Some(provider);
        request.model = selected_model.map(str::to_owned);
        request.reasoning = reasoning;
        request.model_options.clear();
        request.cwd = worktree.path.clone();
        request.sandbox = active_permission;
        request.sandbox_options = None;
        request.auto_approve = false;
        request.resume = None;
        request.attachments.clear();
        request.worktree = None;
        request.use_mcp = false;
        request.mcp = None;
        request.mcp_external.clear();
        if let Err(error) = self.dispatch(&child_id, provider, request, None).await {
            let _ = workspace.delete_chat(&child_id);
            let _ = repos
                .delete_worktree(&repo_root, std::path::Path::new(&worktree.path))
                .await;
            return Err(format!("Delegated provider failed to start: {error}"));
        }

        Ok(DelegatedTaskStatus {
            task_id: child_id,
            provider: provider.as_str().to_string(),
            status: "running".into(),
            branch: Some(worktree.branch),
            result: None,
            partial_output: None,
            error: None,
        })
    }

    /// Return a bounded status/result snapshot for a child of `parent_chat_id`.
    pub fn delegated_task_status(
        &self,
        parent_chat_id: &str,
        task_id: &str,
    ) -> Result<DelegatedTaskStatus, String> {
        const MAX_OUTPUT_CHARS: usize = 6_000;
        let workspace = self
            .inner
            .workspace()
            .ok_or_else(|| "Workspace registry is unavailable".to_string())?;
        let child = workspace
            .chat(task_id)
            .map_err(|error| error.to_string())?
            .filter(|chat| chat.parent_chat_id.as_deref() == Some(parent_chat_id))
            .ok_or_else(|| "No delegated task with that id belongs to this session".to_string())?;
        let provider = child
            .config
            .as_ref()
            .map(|config| config.harness.as_str().to_string())
            .unwrap_or_else(|| "unknown".into());
        let status = self
            .session_status(task_id)
            .map(|session| match session.status {
                SessionStatus::Idle => "idle",
                SessionStatus::Working => "working",
                SessionStatus::AwaitingInput => "awaiting_input",
                SessionStatus::Errored => "errored",
            })
            .unwrap_or("idle")
            .to_string();
        let (events, _) = self
            .subscribe(task_id, 0)
            .map_err(|error| error.to_string())?;
        let mut output = String::new();
        let mut terminal_status = None;
        let mut error = None;
        for event in events {
            match event.event {
                AgentEvent::TextDelta { text } => {
                    output.push_str(&text);
                    let excess = output.chars().count().saturating_sub(MAX_OUTPUT_CHARS);
                    if excess > 0 {
                        output = output.chars().skip(excess).collect();
                    }
                }
                AgentEvent::Done { status, .. } => {
                    terminal_status = Some(format!("{status:?}").to_lowercase())
                }
                AgentEvent::Error { message, .. } => {
                    error = Some(message.chars().take(1_000).collect());
                }
                _ => {}
            }
        }
        let status = terminal_status.unwrap_or(status);
        let finished = !matches!(
            status.as_str(),
            "working" | "awaitinginput" | "awaiting_input"
        );
        Ok(DelegatedTaskStatus {
            task_id: task_id.to_string(),
            provider,
            status,
            branch: child.branch,
            result: finished.then_some(output.clone()).filter(|s| !s.is_empty()),
            partial_output: (!finished).then_some(output).filter(|s| !s.is_empty()),
            error,
        })
    }

    /// Explicitly tombstone the harness session for a chat (e.g. on prompt edit).
    pub fn tombstone_harness_session(&self, chat_id: &str) {
        self.inner.invalidate_harness_session(chat_id);
    }

    /// IDs assigned to the chat for MCP servers (`ChatConfig.mcp_server_ids`).
    fn mcp_ids_for_chat(&self, chat_id: &str) -> Vec<String> {
        if let Some(host) = self.inner.doc_host()
            && let Some(ws) = host.workspace()
            && let Some(cfg) = ws.chat_config(chat_id)
        {
            return cfg.mcp_server_ids;
        }
        Vec::new()
    }

    /// Resolve MCP servers assigned to a chat (`ChatConfig.mcp_server_ids` → `ResolvedMcpServer`).
    /// Filters disabled / invalid entries and injects secrets from `McpSecretStore`.
    /// Never persists secrets; resolved values are in-memory only for the harness launch.
    /// Public/UI view should use `PublicMcpServerConfig`.
    pub fn prepare_mcp_for_run(&self, chat_id: &str) -> Vec<ResolvedMcpServer> {
        // Empty ids still resolve `always_load` servers — those are a global
        // assignment, not a per-chat opt-in.
        let ids = self.mcp_ids_for_chat(chat_id);
        self.inner
            .mcp_registry
            .resolve(&ids, &self.inner.mcp_secrets)
    }

    /// Build the `harness_mcp_servers` vector for the next harness launch.
    /// Kept separate from `RunRequest.mcp` (internal Komet MCP) — Task 4/5 wires this into
    /// `acp`/`claude`/`codex` via `into_harness_config`.
    pub fn harness_mcp_servers_for_run(&self, chat_id: &str) -> Vec<crate::mcp::McpServerConfig> {
        self.prepare_mcp_for_run(chat_id)
            .into_iter()
            .map(|r| r.into_harness_config())
            .collect()
    }

    /// Register a connector in Komet's private MCP registry. Secret values are
    /// rejected here because an agent tool call can be present in a transcript;
    /// users enter credentials later through Settings → Connectors.
    pub fn add_komet_connector(
        &self,
        mut config: crate::mcp::McpServerConfig,
    ) -> Result<crate::mcp::PublicMcpServerConfig, String> {
        if config.headers.values().any(|value| !value.is_empty())
            || config.env.values().any(|value| !value.is_empty())
        {
            return Err("connector credentials must be added in Komet Settings; agent tool arguments are not a secret channel".into());
        }
        config.id = config.id.trim().to_ascii_lowercase();
        if config.id.is_empty()
            || config.id.len() > 64
            || !config
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err(
                "connector id must contain only lowercase letters, digits, '-' or '_'".into(),
            );
        }
        if config.id == crate::mcp::config::COMPOSIO_SERVER_ID {
            return Err("the 'composio' connector id is reserved by Komet".into());
        }
        if let Some(url) = config.url.as_deref()
            && (url.contains('?')
                || url.split("//").nth(1).is_some_and(|authority| {
                    authority
                        .split('/')
                        .next()
                        .is_some_and(|part| part.contains('@'))
                }))
        {
            return Err("connector URLs with query strings or embedded credentials must be configured in Settings, not through an agent tool call".into());
        }
        config.validate().map_err(|error| error.to_string())?;
        let public = config.public_view();
        self.inner
            .mcp_registry
            .save(&config)
            .map_err(|error| error.to_string())?;
        Ok(public)
    }

    /// Install a skill in Komet's isolated skill directory. No agent CLI
    /// configuration is written; Komet exposes it only to its own runs.
    pub fn install_komet_skill(
        &self,
        id: &str,
        name: &str,
        description: &str,
        content: &str,
    ) -> Result<(), String> {
        let id = id.trim();
        if id.is_empty()
            || id.len() > 80
            || id == "."
            || id == ".."
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("skill id must be 1–80 letters, digits, '.', '_' or '-'".into());
        }
        if content.len() > 128 * 1024 {
            return Err("skill content exceeds the 128 KiB limit".into());
        }
        let safe_frontmatter = |value: &str, fallback: &str| {
            let value = value.trim().lines().next().unwrap_or("").trim();
            if value.is_empty() {
                fallback.to_owned()
            } else {
                value.replace('"', "'")
            }
        };
        let document = if content.trim_start().starts_with("---") {
            content.to_owned()
        } else {
            format!(
                "---\nname: \"{}\"\ndescription: \"{}\"\n---\n\n{}\n",
                safe_frontmatter(name, id),
                safe_frontmatter(description, "Installed in Komet"),
                content
            )
        };
        let home = komet_harness::platform::home_dir().ok_or("Cannot determine home directory")?;
        let dir = komet_harness::ext::komet_skills_dir(&home).join(id);
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let file = dir.join("SKILL.md");
        let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|error| error.to_string())?;
        std::io::Write::write_all(&mut temp, document.as_bytes())
            .map_err(|error| error.to_string())?;
        temp.as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        temp.persist(file)
            .map_err(|error| error.error.to_string())?;
        Ok(())
    }

    /// Save a user-defined ACP agent in Komet's local manifest and expose the
    /// shared Custom ACP harness in the model picker.
    pub fn save_custom_acp_agent(
        &self,
        agent: crate::custom_acp::CustomAcpAgent,
    ) -> Result<Vec<crate::custom_acp::CustomAcpAgent>, String> {
        let enabled = agent.enabled;
        let agents = crate::custom_acp::CustomAcpStore::load_default().save(agent)?;
        self.inner
            .registry
            .invalidate_models(komet_proto::HarnessId::CustomAcp);
        if enabled {
            self.inner
                .registry
                .set_enabled(komet_proto::HarnessId::CustomAcp, true)?;
        }
        Ok(agents)
    }

    /// Remove a Komet ACP profile without changing any external CLI config.
    pub fn remove_custom_acp_agent(
        &self,
        id: &str,
    ) -> Result<Vec<crate::custom_acp::CustomAcpAgent>, String> {
        let agents = crate::custom_acp::CustomAcpStore::load_default().remove(id)?;
        self.inner
            .registry
            .invalidate_models(komet_proto::HarnessId::CustomAcp);
        Ok(agents)
    }

    /// Per-run localhost Komet MCP. Bind failure is visible then the run
    /// continues without internal tools — the agent's own MCP config is
    /// unaffected.
    #[allow(clippy::too_many_arguments)] // engine assembly seam, not a public API
    async fn start_internal_mcp(
        &self,
        chat_id: &str,
        run_id: &str,
        cwd: &str,
        agent: &str,
        ask: AskFn,
        automation_tools: Option<Vec<String>>,
        extension_management_only: bool,
        full_access: bool,
    ) -> Result<Option<RunningEndpoint>, String> {
        let restricted = automation_tools.is_some();
        let Some(workspace) = self.inner.workspace() else {
            tracing::warn!(chat = %chat_id, "internal MCP skipped: workspace not wired");
            return if restricted {
                Err("Connected tools require an available workspace.".into())
            } else {
                Ok(None)
            };
        };
        let host = Arc::new(EngineMcpHost::new(
            self.clone(),
            workspace,
            chat_id.to_string(),
        ));
        let mut catalog = if restricted {
            McpCatalog::automation(host)
        } else if extension_management_only {
            McpCatalog::extension_management(host)
        } else {
            McpCatalog::komet_default(host)
        };
        if !restricted
            && !extension_management_only
            && let Some(indexer) = self.memory()
            && indexer.global_enabled()
        {
            let project_id = komet_memory::project_id_for(cwd);
            match indexer.is_enabled(&project_id) {
                Ok(true) => {
                    catalog = catalog.with_memory(crate::mcp::catalog::MemoryToolParams {
                        service: indexer.service().clone(),
                        blackboard: indexer.blackboard().clone(),
                        project_id,
                        chat_id: chat_id.to_string(),
                        agent: agent.to_string(),
                        run_id: run_id.to_string(),
                    });
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(chat = %chat_id, error = %error, "memory MCP tools unavailable");
                }
            }
        }
        let mut policy = if let Some(allowed_slugs) = automation_tools {
            let api_key = self
                .inner
                .mcp_secrets
                .composio_platform_api_key()
                .map_err(|error| format!("Composio credential store: {error}"))?
                .ok_or_else(|| {
                    "Connect Composio before enabling connected tools for this automation."
                        .to_string()
                })?;
            let api = ComposioApi::new(api_key, self.inner.device_id.clone())
                .map_err(|error| format!("Composio configuration: {error}"))?;
            let session = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let session = api.create_session().await?;
                let tools = session.tools().await?;
                Ok::<_, anyhow::Error>((session, tools))
            })
            .await
            .map_err(|_| "Composio tool lookup timed out".to_string())?
            .map_err(|error| format!("Composio tool lookup failed: {error}"))?;
            catalog = catalog.with_composio_allowlist(session.0, session.1, &allowed_slugs)?;
            McpPolicy::automation_allowlist(
                allowed_slugs
                    .into_iter()
                    .map(|slug| format!("composio_{}", slug.to_ascii_lowercase())),
            )
        } else if extension_management_only {
            McpPolicy::komet_default()
        } else {
            match self.inner.mcp_secrets.composio_platform_api_key() {
                Ok(Some(api_key)) => {
                    let api = ComposioApi::new(api_key, self.inner.device_id.clone());
                    let session = match api {
                        Ok(api) => {
                            match tokio::time::timeout(std::time::Duration::from_secs(10), async {
                                let session = api.create_session().await?;
                                let tools = session.tools().await?;
                                Ok::<_, anyhow::Error>((session, tools))
                            })
                            .await
                            {
                                Ok(result) => result,
                                Err(_) => Err(anyhow::anyhow!("Composio startup timed out")),
                            }
                        }
                        Err(error) => Err(error),
                    };
                    match session {
                        Ok((session, tools)) => {
                            catalog = catalog.with_composio(session, tools);
                        }
                        Err(error) => {
                            let message = format!("Composio tools unavailable: {error}");
                            tracing::warn!(chat = %chat_id, error = %error, "Composio session unavailable");
                            self.inner.publish(
                                chat_id,
                                &AgentEvent::Error {
                                    message,
                                    kind: ErrorKind::Unknown,
                                    detail: None,
                                    retryable: true,
                                },
                            );
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(chat = %chat_id, error = %error, "Composio credential unavailable");
                }
            }
            McpPolicy::komet_default()
        };
        if full_access && !restricted {
            for tool in [
                "browser_open",
                "browser_navigate",
                "browser_click",
                "browser_fill",
                "browser_press_key",
                "browser_screenshot",
            ] {
                policy.set_rule("komet", tool, crate::mcp::policy::Decision::Allow);
            }
        }
        match McpEndpoint::start(run_id, Arc::new(catalog), policy, ask).await {
            Ok(endpoint) => Ok(Some(endpoint)),
            Err(err) => {
                let message = format!("Komet MCP unavailable: {err}");
                tracing::warn!(chat = %chat_id, error = %err, "internal MCP endpoint failed");
                if restricted {
                    return Err(message);
                }
                self.inner.publish(
                    chat_id,
                    &AgentEvent::Error {
                        message,
                        kind: ErrorKind::Unknown,
                        detail: None,
                        retryable: false,
                    },
                );
                Ok(None)
            }
        }
    }

    /// Subscribe to a chat's live event stream: returns the journal replay after
    /// `after_seq` plus a live receiver. Subscribe-then-replay ordering means overlap
    /// (dedupe by seq) rather than gaps.
    pub fn subscribe(
        &self,
        chat_id: &str,
        after_seq: u64,
    ) -> Result<(Vec<JournaledEvent>, broadcast::Receiver<JournaledEvent>), EngineError> {
        let rx = self.hub_receiver(chat_id);
        let replay = self
            .inner
            .journal
            .replay(chat_id, after_seq)?
            .into_iter()
            .map(|(seq, event)| JournaledEvent { seq, event })
            .collect();
        Ok((replay, rx))
    }

    /// Live-only receiver (no journal replay).
    pub fn subscribe_live(&self, chat_id: &str) -> broadcast::Receiver<JournaledEvent> {
        self.hub_receiver(chat_id)
    }

    /// The chat's live receiver, subscribed before any journal projection so a
    /// frame appended in between lands in the stream (dedupe by `seq`).
    fn hub_receiver(&self, chat_id: &str) -> broadcast::Receiver<JournaledEvent> {
        let mut hubs = lock(&self.inner.hubs);
        hubs.entry(chat_id.to_string())
            .or_insert_with(|| broadcast::channel(1024).0)
            .subscribe()
    }

    /// Latest journal seq for a chat (0 when the journal is missing/empty).
    /// Lets live-only streams (issue #31) subscribe from "now" without a
    /// full replay.
    pub fn latest_seq(&self, chat_id: &str) -> u64 {
        self.inner
            .journal
            .last_seq(chat_id)
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Targeted journal lookup for one tool part (issue #10): empty when the
    /// journal is missing, rotated, or simply has no such id — never an error.
    pub fn tool_events(&self, chat_id: &str, part_id: &str) -> Vec<AgentEvent> {
        self.inner.journal.events_for_part(chat_id, part_id)
    }

    /// The compaction recap this host's run journal kept for one cycle. `None`
    /// is "there is nothing here" (the agent compacted without writing one, the
    /// file rotated, or this device never had the journal) — the caller answers
    /// `unavailable` rather than showing an empty summary as if the agent had
    /// said nothing.
    pub fn compaction_summary(&self, chat_id: &str, compaction_id: &str) -> Option<String> {
        self.inner
            .journal
            .compaction_summary(chat_id, compaction_id)
    }

    /// Komet-native session compaction (`CompactSession` RPC): snapshots the
    /// session's durable state into `komet-memory`, records a completed manual
    /// compaction boundary in the chat doc, and marks the next turn to start
    /// from a clean context window seeded by `<komet-memory>`.
    ///
    /// Refuses while a turn is in flight. A PARKED steerable session (turn
    /// completed, child + mailbox kept warm) is stopped and settled first —
    /// otherwise the next routed message would enter the old context window
    /// this compaction is about to invalidate. Refuses too when project
    /// memory cannot hand anything back: without a usable `<komet-memory>`
    /// briefing the reset would be pure amnesia (a never-switched chat gets
    /// no transcript replay either).
    pub async fn compact_session(&self, chat_id: &str) -> Result<serde_json::Value, String> {
        if self.is_running(chat_id) {
            let turn_active = self.session_status(chat_id).is_some_and(|s| {
                matches!(
                    s.status,
                    SessionStatus::Working | SessionStatus::AwaitingInput
                )
            });
            if turn_active {
                return Err("wait for the active run to finish before compacting".into());
            }
            self.interrupt(chat_id)
                .await
                .map_err(|err| format!("failed to settle the parked session: {err}"))?;
        }
        // The chat doc carries BOTH the visible boundary and the durable
        // reset marker — without it the compaction cannot be recorded or
        // enforced across restarts, so fail before touching memory state.
        let doc = lock(&self.inner.doc_host)
            .clone()
            .ok_or_else(|| "chat document host unavailable".to_string())?
            .open(chat_id)
            .map_err(|err| format!("failed to open chat doc: {err}"))?;

        let now = now_ms();
        let (cwd, agent) = {
            let last = lock(&self.inner.last_requests);
            last.get(chat_id)
                .map(|r| {
                    (
                        r.cwd.clone(),
                        r.harness
                            .as_ref()
                            .map(|harness| harness.as_str().to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                    )
                })
                .unwrap_or_else(|| (String::new(), "unknown".to_string()))
        };
        let mut snapshot_saved = false;
        let mut snapshot_fact_id: Option<i64> = None;
        if !cwd.is_empty()
            && let Some(indexer) = self.inner.memory.get()
        {
            match indexer.snapshot_session_state(&cwd, chat_id, &agent) {
                Ok(Some(id)) => {
                    snapshot_saved = true;
                    snapshot_fact_id = Some(id);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(chat = %chat_id, error = %error, "compact_session: memory snapshot failed");
                }
            }
            indexer.reset_delta_cursor(chat_id);
        }

        // Usable-handoff gate: the next dispatch drops `resume` and a
        // never-switched chat gets no transcript replay, so compaction is
        // only honest when project memory can actually inject a briefing.
        // `briefing` returns None when memory is disabled or the project has
        // nothing useful — and it already sees the snapshot fact just written
        // (create_fact is synchronous).
        let handoff_ready = !cwd.is_empty()
            && self.inner.memory.get().is_some_and(|indexer| {
                indexer
                    .briefing(&cwd, Some((chat_id, agent.as_str())), None)
                    .ok()
                    .flatten()
                    .is_some()
            });
        if !handoff_ready {
            return Err(
                "project memory has no handoff for this session — compaction \
                 would drop the context with nothing to replace it"
                    .into(),
            );
        }

        // Capture last known context window fill before resetting.
        let tokens_before = {
            let usage = lock(&self.inner.usage_stats);
            usage.get(chat_id).map(|u| u.used())
        };
        let compaction_id = format!("komet-compact-{now}");
        let part = MessagePart::Compaction {
            id: format!("cmp-{compaction_id}"),
            compaction_id: compaction_id.clone(),
            status: komet_proto::CompactionStatus::Completed,
            trigger: Some("manual".to_string()),
            tokens_before,
            tokens_after: None,
            error: None,
            summary: None,
            summary_bytes: None,
            summary_in_journal: false,
        };
        if let Err(err) = doc
            .doc()
            .record_compaction_part(&part, &self.inner.device_id, now)
        {
            return Err(format!("failed to record compaction boundary: {err}"));
        }
        // Durable reset marker: survives engine restarts and failed first
        // launches. Dispatch enforces it across BOTH resume sources (journal
        // scan + provider-session marks) and it is cleared only when the
        // replacement SessionStarted lands.
        doc.doc()
            .set_compact_reset_pending(true)
            .map_err(|err| format!("failed to persist compaction reset: {err}"))?;

        // Drop the cached harness session resume token so the next turn opens
        // a clean context window backed by Komet's compacted memory handoff.
        lock(&self.inner.harness_sessions).remove(chat_id);

        Ok(serde_json::json!({
            "status": "ok",
            "compactionId": compaction_id,
            "snapshotSaved": snapshot_saved,
            "snapshotFactId": snapshot_fact_id,
            "tokensBefore": tokens_before,
        }))
    }

    /// One subagent's feed, projected from this host's run journal — the only
    /// copy of a child's content that exists (there is no child doc, and the
    /// parent's doc holds nothing but its spawn chip). `None` means "this host
    /// has nothing to show": a viewer on another device, a chat whose journal
    /// died with it, or a rotated-away file. The RPC renders that as an explicit
    /// `Unavailable`, never as an empty transcript.
    pub fn subagent_events(
        &self,
        chat_id: &str,
        parent_tool_use_id: &str,
    ) -> Option<Vec<(u64, AgentEvent)>> {
        self.inner
            .journal
            .subagent_events(chat_id, parent_tool_use_id)
    }

    /// Live view of one subagent's feed: **subscribe first, then project**, so a
    /// nested event appended in between shows up in the live stream and the
    /// replay overlaps (dedupe by `seq`) instead of leaving a hole — the same
    /// ordering rule [`SessionsEngine::subscribe`] applies to a whole chat.
    ///
    /// The replay is `None` when this host holds no journal for the chat: an
    /// honest "nothing to show here", distinct from `Some(vec![])` = "the
    /// journal is here, this feed is empty (yet)".
    ///
    /// The live receiver is the CHAT's stream, unfiltered: it also carries the
    /// parent's traffic. Consumers keep the frames whose wrapper tags their own
    /// `parent_tool_use_id` (one hop: a nested wrapper belongs to its own feed).
    pub fn subscribe_subagent(
        &self,
        chat_id: &str,
        parent_tool_use_id: &str,
        after_seq: u64,
    ) -> Result<
        (
            Option<Vec<JournaledEvent>>,
            broadcast::Receiver<JournaledEvent>,
        ),
        EngineError,
    > {
        // Subscribe to the hub directly: `subscribe` would parse the whole
        // chat journal into a replay that this call discards (the feed's own
        // projection below reads the file again).
        let live = self.hub_receiver(chat_id);
        let Some(journal) = self.subagent_events(chat_id, parent_tool_use_id) else {
            return Ok((None, live));
        };
        let mut replay: Vec<_> = journal
            .into_iter()
            .map(|(seq, event)| JournaledEvent { seq, event })
            .collect();
        // Same cursor rule as the chat's replay: a cursor ahead of this feed's
        // last event belongs to an earlier era (the file was replaced), so it
        // gets the whole feed rather than nothing.
        let last = replay.last().map(|event| event.seq).unwrap_or(0);
        if after_seq != 0 && after_seq <= last {
            replay.retain(|event| event.seq > after_seq);
        }
        Ok((Some(replay), live))
    }

    /// Whether a run is live on this host for `chat_id` — the one case where a
    /// missing journal is "not yet" rather than "not here".
    pub fn is_running(&self, chat_id: &str) -> bool {
        lock(&self.inner.runs).contains_key(chat_id)
    }

    /// The host's live per-subagent counters, for a stream that wants to say
    /// "3 tools · 12 s" while the child runs. Cloneable and read-only: holding
    /// one is not holding the engine.
    pub fn subagent_feeds(&self) -> SubagentFeeds {
        self.inner.subagent_feeds.clone()
    }

    /// Start (or route) a run for `chat_id`.
    ///
    /// - The user message entry is written to the doc immediately (id = `message_id`).
    /// - A live steerable run receives the prompt as its next turn via the mailbox
    ///   (komet's persistent-session routing); otherwise any live run is interrupted
    ///   first — never two runtimes driving one chat.
    pub async fn dispatch(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        request: RunRequest,
        message_id: Option<String>,
    ) -> Result<String, EngineError> {
        self.dispatch_with(chat_id, harness_id, request, message_id, false, false)
            .await
    }

    /// [`Self::dispatch`] with the startup-crash retry marker: the retry
    /// re-dispatches with `startup_retry = true`, which makes that attempt
    /// final (its own startup death surfaces instead of retrying again).
    /// `force_switched` carries the first attempt's provider-switch flag: the
    /// retry re-derives `switched_from` as `None` (the active provider was
    /// already updated), which would skip the Komet environment injection a
    /// switched resume needs. Boxed future: `drive_run` re-enters this for
    /// that retry, and the erasure breaks the opaque-type cycle the recursion
    /// would otherwise form.
    fn dispatch_with<'a>(
        &'a self,
        chat_id: &'a str,
        harness_id: HarnessId,
        request: RunRequest,
        message_id: Option<String>,
        startup_retry: bool,
        force_switched: bool,
    ) -> futures::future::BoxFuture<'a, Result<String, EngineError>> {
        Box::pin(self.dispatch_inner(
            chat_id,
            harness_id,
            request,
            message_id,
            startup_retry,
            force_switched,
        ))
    }

    async fn dispatch_inner(
        &self,
        chat_id: &str,
        harness_id: HarnessId,
        mut request: RunRequest,
        mut message_id: Option<String>,
        startup_retry: bool,
        force_switched: bool,
    ) -> Result<String, EngineError> {
        // Ordinary runs always get only the approval-gated extension tools;
        // broader Komet and external MCP tools remain opt-in per prompt.
        let automation_tools = lock(&self.inner.automation_composio_tools)
            .get(chat_id)
            .cloned();
        let requested_mcp = request.use_mcp;
        let mcp_supported = requested_mcp && supports_dynamic_mcp_bool(harness_id);
        let extension_management_mcp =
            !requested_mcp && automation_tools.is_none() && supports_dynamic_mcp_bool(harness_id);
        if extension_management_mcp {
            request.use_mcp = true;
        }
        if automation_tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
            && !mcp_supported
        {
            let message = format!(
                "{} cannot receive selected Composio tools in this automation",
                harness_id.as_str()
            );
            self.inner.publish(
                chat_id,
                &AgentEvent::Error {
                    message: message.clone(),
                    kind: ErrorKind::Unknown,
                    detail: None,
                    retryable: false,
                },
            );
            self.inner.publish(
                chat_id,
                &explicit_run_outcome(DoneStatus::Errored, RunCause::Config, &message),
            );
            self.inner.publish(
                chat_id,
                &AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message.clone()),
                    session_id: None,
                    reason: None,
                },
            );
            self.set_status(chat_id, SessionStatus::Idle, false);
            return Err(EngineError::Other(message));
        }
        request.mcp_external = if automation_tools.is_some() {
            Vec::new()
        } else if mcp_supported {
            self.prepare_mcp_for_run(chat_id)
                .into_iter()
                .filter(|server| server.config.id != crate::mcp::config::COMPOSIO_SERVER_ID)
                .map(resolved_mcp_to_proto)
                .collect()
        } else {
            Vec::new()
        };
        request.mcp = None;
        // Project-less chats store cwd `~` (the creating device can't know the
        // host's home); expand it here, on the host, where the run spawns.
        request.cwd = expand_home(&request.cwd);
        // Fail-fast gate: an explicit `sandbox_options` table that violates
        // its own provider rules never reaches a harness spawn. The options
        // WIN over the coarse sandbox level (and `auto_approve` grants
        // nothing), so validation judges the table alone.
        if let Err(validation) = komet_proto::validate_run_request(&request) {
            tracing::warn!(chat = %chat_id, ?validation, "run rejected: sandbox validation failed");
            let message = validation.to_string();
            self.inner.publish(
                chat_id,
                &AgentEvent::Error {
                    message: message.clone(),
                    kind: ErrorKind::Unknown,
                    detail: None,
                    retryable: false,
                },
            );
            self.inner.publish(
                chat_id,
                &explicit_run_outcome(DoneStatus::Errored, RunCause::Config, &message),
            );
            self.inner.publish(
                chat_id,
                &AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message.clone()),
                    session_id: None,
                    reason: None,
                },
            );
            self.set_status(chat_id, SessionStatus::Idle, false);
            return Err(EngineError::Other(message));
        }
        // A provider with EXPLICIT non-empty options is caught by
        // validate_run_request's `request.harness` check above. When the
        // harness is resolved IMPLICITLY (request.harness absent → the chat's
        // stored config), enforce the same rule against the resolved
        // harness_id so e.g. a Cursor session cannot silently run with
        // OpenCode/Codex options it cannot apply.
        if request
            .sandbox_options
            .as_ref()
            .is_some_and(|o| !o.is_empty())
            && matches!(
                harness_id,
                komet_proto::HarnessId::Cursor
                    | komet_proto::HarnessId::Grok
                    | komet_proto::HarnessId::Hermes
                    | komet_proto::HarnessId::Pi
                    | komet_proto::HarnessId::Antigravity
                    | komet_proto::HarnessId::Cline
                    | komet_proto::HarnessId::Qoder
            )
        {
            let validation = komet_proto::ValidationError::ProviderOptionsRejected {
                provider: harness_id,
            };
            let message = validation.to_string();
            self.inner.publish(
                chat_id,
                &komet_proto::AgentEvent::Error {
                    message: message.clone(),
                    kind: komet_proto::ErrorKind::Unknown,
                    detail: None,
                    retryable: false,
                },
            );
            self.inner.publish(
                chat_id,
                &explicit_run_outcome(DoneStatus::Errored, RunCause::Config, &message),
            );
            self.inner.publish(
                chat_id,
                &komet_proto::AgentEvent::Done {
                    status: komet_proto::DoneStatus::Errored,
                    result: None,
                    error: Some(message.clone()),
                    session_id: None,
                    reason: None,
                },
            );
            self.set_status(chat_id, komet_proto::SessionStatus::Idle, false);
            return Err(EngineError::Other(message));
        }
        // Symmetric reasoning validation: a requested level must be a known
        // unified id. Per-model support is enforced by each harness (omit the
        // flag rather than fail the run — leftover Medium on Haiku/Claude-via-
        // Antigravity/gpt-5.5 must not become "Run failed"). Grok/Pi advertise
        // real ladders; do not treat them as empty.
        if let Some(level) = request.reasoning {
            let supported = komet_proto::ReasoningLevel::ALL;
            if let Err(validation) = komet_proto::validate_reasoning(Some(level), supported) {
                tracing::warn!(chat = %chat_id, ?validation, "run rejected: reasoning validation failed");
                let message = validation.to_string();
                self.inner.publish(
                    chat_id,
                    &AgentEvent::Error {
                        message: message.clone(),
                        kind: ErrorKind::Unknown,
                        detail: None,
                        retryable: false,
                    },
                );
                self.inner.publish(
                    chat_id,
                    &explicit_run_outcome(DoneStatus::Errored, RunCause::Config, &message),
                );
                self.inner.publish(
                    chat_id,
                    &AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(message.clone()),
                        session_id: None,
                        reason: None,
                    },
                );
                self.set_status(chat_id, SessionStatus::Idle, false);
                return Err(EngineError::Other(message));
            }
        }
        // Every dispatched prompt is a turn — routed steer or fresh run alike.
        self.note_turn_start(chat_id, &request.cwd);
        let routed = lock(&self.inner.runs).get(chat_id).map(|h| {
            (
                h.run_id.clone(),
                h.steerable,
                h.steer_tx.clone(),
                h.routed_steers.clone(),
            )
        });
        if let Some((run_id, steerable, steer_tx, ledger)) = routed {
            // Live inter-agent delta on the routed path too: a steer bypasses
            // the fresh-run prompt assembly below, so fetch the bounded delta
            // here and prepend it to the STEERED text only — the doc's user
            // message and the orphan re-dispatch ledger keep the raw prompt.
            // `is_closed` avoids spending the delta cursor on a mailbox that
            // cannot accept the message anyway.
            let delta_block = if steerable
                && !steer_tx.is_closed()
                && !request.prompt.trim_start().starts_with('/')
                && let Some(indexer) = self.inner.memory.get()
            {
                match indexer.live_delta(&request.cwd, chat_id, harness_id.as_str()) {
                    Ok(Some(delta)) => {
                        let block = crate::memory::memory_delta_block(&delta);
                        indexer.note_briefing(
                            &request.cwd,
                            chat_id,
                            harness_id.as_str(),
                            block.chars().count(),
                        );
                        Some(block)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let steered_prompt = match delta_block {
                Some(block) => format!("{block}\n\n{}", request.prompt),
                None => request.prompt.clone(),
            };
            let message = SteerMessage {
                prompt: steered_prompt,
                message_id: message_id.clone(),
            };
            if steerable && steer_tx.try_send(message).is_ok() {
                // The run can vanish between the send and here (the idle
                // reaper, a parked child death): the ledger entry below is
                // the at-least-once guarantee — the run task's exit drain
                // re-dispatches any accepted steer no `Steered` confirmed.
                let user_id = message_id.clone().unwrap_or_else(new_id);
                lock(&ledger).push_back(RoutedSteer {
                    prompt: request.prompt.clone(),
                    message_id: user_id.clone(),
                });
                let handle = self.doc_handle(chat_id)?;
                handle.write_user_message(&user_id, &request.prompt, now_ms())?;
                if self.is_live(chat_id, &run_id) {
                    // Working BEFORE the lastMessageAt bump: both ride the
                    // workspace doc from this one peer, so causal order makes it
                    // impossible for an observer to hold [new message, old status]
                    // — that gap read as unseen-with-no-live-run = a phantom
                    // "completed" flash on every remote send (2026-07-31).
                    self.set_status(chat_id, SessionStatus::Working, false);
                    self.inner.note_message(chat_id, &request.prompt);
                    return Ok(run_id);
                }
                // The run died around the send. If its exit drain already
                // claimed the entry, that re-dispatch owns the message —
                // otherwise reclaim it and fall through to a fresh run.
                let reclaimed = {
                    let mut ledger = lock(&ledger);
                    let before = ledger.len();
                    ledger.retain(|s| s.message_id != user_id);
                    ledger.len() != before
                };
                if !reclaimed {
                    self.inner.note_message(chat_id, &request.prompt);
                    return Ok(run_id);
                }
                // Keep the already-written doc entry's id for the fresh run
                // below (write_user_message dedupes by id).
                message_id = Some(user_id);
            }
            // Mailbox closed (runtime mid-teardown / non-steering harness) or
            // the routed run died with the message reclaimed: replace it.
            self.interrupt(chat_id).await?;
        }

        let harness = self.inner.registry.resolve(harness_id)?;
        // Send-path sync (models-refresh T5): a non-empty `request.model`
        // must be offered by the harness's LIVE catalog. A remembered id the
        // CLI no longer offers never dispatches — the UI sends None (harness
        // default) instead, but a stale id can still arrive from an older
        // client or a raced Rescan. Mock is exempt (tests / scripted runs).
        if harness_id != komet_proto::HarnessId::Mock
            && let Some(model) = request.model.as_deref().filter(|m| !m.is_empty())
        {
            let live = harness.models().await.map_err(|e| {
                EngineError::Other(format!(
                    "model catalog unavailable for {harness_id:?} CLI: {e}"
                ))
            })?;
            // Reasoning-variant families (Antigravity) list the FAMILY id in
            // the catalog while older clients may still send a suffixed wire
            // id (`gemini-3.1-pro-low`) — accept either; the adapter resolves
            // the wire id after this check.
            let offered = live.iter().any(|m| {
                m.id == model
                    || m.options.iter().any(|option| {
                        option.id == komet_proto::REASONING_MODEL_VARIANTS
                            && option.choices.iter().any(|choice| choice.label == model)
                    })
            });
            if !offered {
                let message = format!("model {model} not offered by {harness_id:?} CLI — Rescan");
                tracing::warn!(chat = %chat_id, model = %model, "run rejected: model not in live catalog");
                self.inner.publish(
                    chat_id,
                    &AgentEvent::Error {
                        message: message.clone(),
                        kind: ErrorKind::Unknown,
                        detail: None,
                        retryable: false,
                    },
                );
                self.inner.publish(
                    chat_id,
                    &AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(message.clone()),
                        session_id: None,
                        reason: None,
                    },
                );
                self.set_status(chat_id, SessionStatus::Idle, false);
                return Err(EngineError::Other(message));
            }
        }
        // External MCP stays with the agent (Claude Desktop, Codex config,
        // Cursor mcp.json, …). Komet only injects the per-run internal server
        // via `request.mcp` after `run_id` is minted.
        let handle = self.doc_handle(chat_id)?;
        let user_id = message_id.unwrap_or_else(new_id);
        handle.write_user_message(&user_id, &request.prompt, now_ms())?;
        let active_provider = handle
            .doc()
            .active_provider()
            .and_then(|slug| komet_proto::HarnessId::from_slug(&slug))
            .or_else(|| self.inner.harness_owner(chat_id));
        let switched_from = active_provider.filter(|active| *active != harness_id);
        if let Some(from) = switched_from {
            handle.doc().mark_provider_switched()?;
            // The setChatConfig path already wrote a `System` switch marker
            // the moment the harness changed (rpc.rs `note_config_switch`) —
            // attaching another one to this message would draw the divider
            // twice. The part stays as the fallback for switches that never
            // went through a config write (a failed mutate, an older client).
            let marker_recorded =
                handle
                    .doc()
                    .read_entries()
                    .unwrap_or_default()
                    .iter()
                    .any(|entry| {
                        entry.role == komet_doc::MessageRole::System
                            && entry.parts.iter().any(|part| {
                                matches!(
                                    part,
                                    MessagePart::Switch {
                                        from_harness: Some(f),
                                        to_harness: Some(t),
                                        ..
                                    } if f == from.as_str() && t == harness_id.as_str()
                                )
                            })
                    });
            if !marker_recorded {
                let marker = MessagePart::Switch {
                    id: format!("switch-{}", new_id()),
                    from: from.display_name().into(),
                    to: harness_id.display_name().into(),
                    from_harness: Some(from.as_str().into()),
                    to_harness: Some(harness_id.as_str().into()),
                    from_model: None,
                    to_model: None,
                    context: None,
                };
                handle.doc().append_switch_part(&user_id, &marker)?;
            }
            // Preserve sessions created before provider marks were introduced:
            // the active provider's current session is still discoverable via
            // the single-provider cache and becomes its per-provider mark.
            if let Some(session_id) = self.inner.resume_for(chat_id, &request.cwd, from) {
                let seen = handle
                    .doc()
                    .read_entries()?
                    .iter()
                    .rev()
                    .find(|entry| entry.id != user_id)
                    .map(|entry| entry.id.clone());
                handle.doc().set_provider_session(
                    from.as_str(),
                    &ProviderSessionMark {
                        session_id,
                        cwd: request.cwd.clone(),
                        seen,
                    },
                )?;
            }
        }
        handle.doc().set_active_provider(harness_id.as_str())?;
        // Durable compaction reset (chat doc meta): enforced on EVERY dispatch
        // until the replacement SessionStarted clears it — survives restarts
        // and failed first launches, and bypasses both resume sources below
        // (provider-session marks AND the journal/map lookup in resume_for).
        let force_compact_briefing = handle.doc().compact_reset_pending();
        if force_compact_briefing {
            request.resume = None;
        }

        // Engine-owned resume (komet sessions.ts:736 — every dispatch read the
        // chat's stored harness session): callers always send `resume: None`;
        // the engine threads the chat's prior harness session back in so a new
        // process (app restart) continues the same harness conversation. The
        // startup-crash retry injects too — a stale id is the harness's
        // problem now (`session/load` falls back to `session/new` internally),
        // and starting the retry fresh silently dropped a good conversation.
        let mut resume_injected = false;
        if request.resume.is_none() && !force_compact_briefing {
            request.resume = if handle.doc().provider_switched() {
                handle
                    .doc()
                    .provider_session(harness_id.as_str())
                    .filter(|mark| mark.cwd.is_empty() || mark.cwd == request.cwd)
                    .map(|mark| mark.session_id)
                    .filter(|session_id| !session_id.is_empty())
            } else {
                self.inner.resume_for(chat_id, &request.cwd, harness_id)
            };
            resume_injected = request.resume.is_some();
        }
        let objective = request
            .prompt
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .chars()
            .take(160)
            .collect::<String>();
        let should_replay = handle.doc().provider_switched()
            && !request.prompt.trim_start().starts_with('/')
            && !request
                .prompt
                .starts_with("Previous conversation for context:");
        let seen = should_replay
            .then(|| {
                handle
                    .doc()
                    .provider_session(harness_id.as_str())
                    .filter(|mark| mark.cwd.is_empty() || mark.cwd == request.cwd)
                    .and_then(|mark| mark.seen)
            })
            .flatten();
        let (memory_task_query, prompt, transcript_replayed) = prepare_provider_prompt(
            handle.doc(),
            should_replay,
            seen.as_deref(),
            &user_id,
            &request.prompt,
        )?;
        request.prompt = prompt;
        // Project-memory handoff (issue #78 Ph.1): inject the deterministic
        // briefing as a delimited context block — only for a fresh harness
        // session (no resume) or an agent switch, never for slash commands,
        // and only when memory has something useful to say. The block is
        // appended to the RUN prompt inside drive_run, after the user
        // message was already written to the doc — it is never persisted as
        // part of the user's message or the transcript.
        let mut memory_warning = None;
        let memory_briefing = if request.prompt.trim_start().starts_with('/') {
            None
        } else {
            let fresh_or_switched =
                force_compact_briefing || request.resume.is_none() || switched_from.is_some();
            if fresh_or_switched && let Some(indexer) = self.inner.memory.get() {
                // Seed the delta cursor so the next follow-up turn reports
                // changes occurring AFTER this briefing.
                let _ = indexer.live_delta(&request.cwd, chat_id, harness_id.as_str());
                match indexer.briefing(
                    &request.cwd,
                    Some((chat_id, harness_id.as_str())),
                    Some(memory_task_query.as_str()),
                ) {
                    Ok(Some(text)) => Some(crate::memory::memory_context_block(&text)),
                    Ok(None) => None,
                    Err(error) => {
                        memory_warning = Some(format!("Project memory unavailable: {error}"));
                        None
                    }
                }
            } else if let Some(indexer) = self.inner.memory.get() {
                // Follow-up turn: inject an ultra-compact delta ONLY when
                // other parallel agents acted, collided, or sent messages.
                match indexer.live_delta(&request.cwd, chat_id, harness_id.as_str()) {
                    Ok(Some(delta)) => Some(crate::memory::memory_delta_block(&delta)),
                    Ok(None) => None,
                    Err(error) => {
                        tracing::debug!(chat = %chat_id, error = %error, "memory live delta failed");
                        None
                    }
                }
            } else {
                None
            }
        };
        let memory_chars = memory_briefing
            .as_ref()
            .map(|block| block.chars().count())
            .unwrap_or(0);
        if let Some(block) = &memory_briefing
            && let Some(indexer) = self.inner.memory.get()
        {
            indexer.note_briefing(
                &request.cwd,
                chat_id,
                harness_id.as_str(),
                block.chars().count(),
            );
        }
        // Observable handoff: record what the receiving agent gets, attached to
        // the same user turn so it survives reloads and other devices. The card
        // names sources and sizes only — the briefing text stays out of the doc.
        if let Some(from) = switched_from {
            let mut sources = vec![ContextSource {
                kind: ContextSourceKind::Request,
                label: "Current request".into(),
                detail: None,
            }];
            if transcript_replayed {
                let earlier = handle
                    .doc()
                    .read_entries()
                    .map(|entries| entries.len().saturating_sub(1))
                    .unwrap_or(0);
                sources.push(ContextSource {
                    kind: ContextSourceKind::Transcript,
                    label: "Conversation transcript".into(),
                    detail: Some(format!("{earlier} earlier messages")),
                });
            }
            if resume_injected {
                sources.push(ContextSource {
                    kind: ContextSourceKind::Agent,
                    label: "Agent session resumed".into(),
                    detail: None,
                });
            }
            if memory_chars > 0 {
                sources.push(ContextSource {
                    kind: ContextSourceKind::Memory,
                    label: "Project memory".into(),
                    detail: Some(format!("{memory_chars} chars")),
                });
            }
            let marker = MessagePart::Switch {
                id: format!("handoff-{}", new_id()),
                from: from.display_name().into(),
                to: harness_id.display_name().into(),
                from_harness: Some(from.as_str().into()),
                to_harness: Some(harness_id.as_str().into()),
                from_model: None,
                to_model: None,
                context: Some(ContextHandoff {
                    objective,
                    memory_chars,
                    transcript_replayed,
                    sources,
                    warning: memory_warning,
                    prepared_at: now_ms(),
                }),
            };
            handle.doc().append_switch_part(&user_id, &marker)?;
        }
        let run_id = new_id();
        let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(32);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (engine_tx, engine_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let pending_inputs: PendingInputs = Arc::new(Mutex::new(HashMap::new()));
        let pending_permissions: PendingPermissionChoices = Arc::new(Mutex::new(HashMap::new()));

        // Input bridge: the harness asks questions; we mint the request id, park the
        // resolver for `respond_input`, and surface the event through the run pipeline.
        let request_input = {
            let pending = pending_inputs.clone();
            let engine_tx = engine_tx.clone();
            Box::new(
                move |questions: Vec<UserInputQuestion>, source: komet_proto::QuestionSource| {
                    let (tx, rx) = oneshot::channel();
                    let request_id = new_id();
                    let secret_ids = questions
                        .iter()
                        .filter(|q| q.secret)
                        .map(|q| q.id.clone())
                        .collect();
                    lock(&pending).insert(
                        request_id.clone(),
                        PendingInput {
                            resolver: tx,
                            secret_ids,
                        },
                    );
                    let _ = engine_tx.send(AgentEvent::InputRequested {
                        request_id,
                        questions,
                        // Which wire asked, as reported by the harness: the
                        // doc part carries it so the transcript says where an
                        // answer was going (native tool vs permission-shaped).
                        source,
                    });
                    rx
                },
            )
        };
        // Permission bridge: the harness asks "may I run X"; we mint the
        // request id, park the resolver for `respond_permission`, and surface
        // `PermissionRequested` through the run pipeline (mirror of the input
        // bridge above).
        let request_permission = Arc::new({
            let pending = pending_permissions.clone();
            let engine_tx = engine_tx.clone();
            let sessions = self.clone();
            let chat = chat_id.to_string();
            let permission_timeout: Option<std::time::Duration> = request
                .permission_timeout_ms
                .map(std::time::Duration::from_millis)
                .or(*lock(&self.inner.permission_timeout));
            Box::new(
                move |kind: komet_proto::PermissionKind,
                      summary: String,
                      choices: Vec<komet_proto::PermissionChoice>,
                      tool_call_id: Option<String>| {
                    let (tx, rx) = oneshot::channel();
                    let request_id = new_id();
                    lock(&pending).insert(request_id.clone(), tx);
                    let expires_at = permission_timeout.map(|timeout| {
                        crate::now_ms()
                            .saturating_add(timeout.as_millis().min(i64::MAX as u128) as i64)
                    });
                    let _ = engine_tx.send(AgentEvent::PermissionRequested {
                        request_id: request_id.clone(),
                        kind,
                        summary,
                        choices,
                        actions: Vec::new(),
                        provider: None,
                        tool_call_id,
                        expires_at,
                    });
                    // D4 — hang guard: an unanswered request auto-denies after
                    // the configured window. `respond_permission` is a no-op
                    // (Ok(false)) if the user already answered — the race is
                    // safe either way, and Deny carries the deny→interrupt
                    // semantics so a hung run can't outlive its prompt.
                    if let Some(timeout) = permission_timeout {
                        let watchdog_sessions = sessions.clone();
                        let watchdog_chat = chat.clone();
                        let watchdog_request_id = request_id.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(timeout).await;
                            if let Ok(true) = watchdog_sessions.respond_permission(
                                &watchdog_chat,
                                &watchdog_request_id,
                                komet_proto::PermissionChoice::Deny,
                            ) {
                                // The doc part must resolve too, or a dead
                                // approval panel would keep rendering.
                                if let Ok(handle) = watchdog_sessions.doc_handle(&watchdog_chat) {
                                    let _ = handle.doc().resolve_permission(&watchdog_request_id);
                                }
                                tracing::info!(
                                    chat = %watchdog_chat,
                                    request = %watchdog_request_id,
                                    "permission auto-denied: bridge timeout"
                                );
                            }
                        });
                    }
                    (request_id, rx)
                },
            )
        });
        let mcp_ask: AskFn = {
            let request_permission = request_permission.clone();
            let pending = pending_permissions.clone();
            let engine_tx = engine_tx.clone();
            let sessions = self.clone();
            let chat = chat_id.to_string();
            Arc::new(move |ask: PermissionAsk| {
                let (request_id, receiver) = request_permission(
                    komet_proto::PermissionKind::Tool {
                        name: format!("{}: {}", ask.server, ask.tool),
                    },
                    ask.summary,
                    vec![
                        komet_proto::PermissionChoice::Allow,
                        komet_proto::PermissionChoice::Deny,
                    ],
                    // An MCP approval arrives on the server's own channel, which
                    // has no agent tool-call id to link the decision to.
                    None,
                );
                let cancellation = McpPermissionCancellation {
                    pending: pending.clone(),
                    engine_tx: engine_tx.clone(),
                    sessions: sessions.clone(),
                    chat_id: chat.clone(),
                    request_id,
                };
                Box::pin(async move {
                    let _cancellation = cancellation;
                    match receiver.await {
                        Ok(komet_proto::PermissionChoice::Allow) => AskDecision::Allow,
                        Ok(komet_proto::PermissionChoice::AllowAlways { .. }) => {
                            AskDecision::AllowSession
                        }
                        Ok(komet_proto::PermissionChoice::Deny) | Err(_) => AskDecision::Deny,
                    }
                })
            })
        };
        let full_access = request.sandbox == SandboxLevel::DangerFullAccess || request.auto_approve;
        let internal_mcp = if mcp_supported || extension_management_mcp {
            match self
                .start_internal_mcp(
                    chat_id,
                    &run_id,
                    &request.cwd,
                    harness_id.as_str(),
                    mcp_ask,
                    automation_tools.clone(),
                    extension_management_mcp,
                    full_access,
                )
                .await
            {
                Ok(endpoint) => endpoint,
                Err(message) => {
                    self.inner.publish(
                        chat_id,
                        &AgentEvent::Error {
                            message: message.clone(),
                            kind: ErrorKind::Unknown,
                            detail: None,
                            retryable: false,
                        },
                    );
                    self.inner.publish(
                        chat_id,
                        &explicit_run_outcome(DoneStatus::Errored, RunCause::Config, &message),
                    );
                    self.inner.publish(
                        chat_id,
                        &AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(message.clone()),
                            session_id: None,
                            reason: None,
                        },
                    );
                    self.set_status(chat_id, SessionStatus::Idle, false);
                    return Err(EngineError::Other(message));
                }
            }
        } else {
            None
        };
        if let Some(endpoint) = internal_mcp.as_ref() {
            request.mcp = Some(komet_proto::McpInjection {
                server_name: "komet".into(),
                url: endpoint.url().to_string(),
                auth_token: endpoint.auth_token().to_string(),
            });
        }
        let env = if harness_id == HarnessId::Copilot {
            self.inner
                .agent_accounts
                .get()
                .map(AgentAccounts::copilot_token_for_run)
                .transpose()?
                .flatten()
                .map(|token| vec![("COPILOT_GITHUB_TOKEN".into(), token)])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        lock(&self.inner.last_requests).insert(chat_id.to_string(), request.clone());
        let interrupt_token = CancellationToken::new();
        let controls = RunControls {
            request_input,
            request_permission: Box::new({
                let request_permission = request_permission.clone();
                move |kind, summary, choices, tool_call_id| {
                    request_permission(kind, summary, choices, tool_call_id).1
                }
            }),
            steering: steer_rx,
            interrupt: interrupt_token.clone(),
            env,
        };

        lock(&self.inner.runs).insert(
            chat_id.to_string(),
            RunHandle {
                run_id: run_id.clone(),
                steerable: harness.supports_steering(),
                steer_tx,
                interrupt_token,
                cancel: cancel_tx,
                engine_tx,
                pending_inputs,
                pending_permissions,
                routed_steers: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            },
        );
        self.set_status(chat_id, SessionStatus::Working, true);
        // AFTER Working (same causal-order guarantee as the steer path): the
        // lastMessageAt bump must never be observable ahead of the live run.
        self.inner.note_message(chat_id, &request.prompt);

        // Project memory (issue #78): seed chat→project context once the run
        // is definitely fresh — NOT for a routed steer, whose live run still
        // owns the chat: overwriting its cwd/project here would re-attribute
        // the run's remaining events (and its Done) to the steer's cwd.
        if let Some(indexer) = self.inner.memory.get() {
            indexer.note_chat(chat_id, &request.cwd, harness_id);
            indexer.index_workspace(&request.cwd);
        }

        tokio::spawn(drive_run(
            self.inner.clone(),
            chat_id.to_string(),
            run_id.clone(),
            harness,
            request,
            handle.doc_arc(),
            controls,
            engine_rx,
            cancel_rx,
            RunResumeState {
                user_message_id: user_id,
                resume_injected,
                startup_retry,
                switched: switched_from.is_some() || force_switched,
            },
            internal_mcp,
            memory_briefing,
        ));
        Ok(run_id)
    }

    /// Push a steer prompt into the live run's mailbox. `NotSteerable` when no live
    /// steerable run exists — the caller (command executor) dispatches a new turn.
    pub async fn steer(
        &self,
        chat_id: &str,
        prompt: &str,
        message_id: Option<String>,
    ) -> Result<SteerOutcome, EngineError> {
        let target = lock(&self.inner.runs)
            .get(chat_id)
            .filter(|h| h.steerable)
            .map(|h| {
                (
                    h.run_id.clone(),
                    h.steer_tx.clone(),
                    h.routed_steers.clone(),
                )
            });
        let Some((run_id, steer_tx, ledger)) = target else {
            return Ok(SteerOutcome::NotSteerable);
        };
        let message = SteerMessage {
            prompt: prompt.to_string(),
            message_id: message_id.clone(),
        };
        if steer_tx.try_send(message).is_err() {
            return Ok(SteerOutcome::NotSteerable);
        }
        // Accepted: ledger first (at-least-once across a dying run), then the
        // user entry (client-minted id), then Working BEFORE the
        // lastMessageAt bump — same causal-order invariant as the dispatch
        // route (an observer must never hold [new message, settled status]:
        // the phantom "completed" flash, 2026-07-31).
        let user_id = message_id.unwrap_or_else(new_id);
        lock(&ledger).push_back(RoutedSteer {
            prompt: prompt.to_string(),
            message_id: user_id.clone(),
        });
        let handle = self.doc_handle(chat_id)?;
        handle.write_user_message(&user_id, prompt, now_ms())?;
        // A routed steer is a turn too. Fired here (not only on the confirmed
        // path) — a reclaim falls back to dispatch, which just re-snapshots.
        if let Some(request) = self.last_request(chat_id) {
            self.note_turn_start(chat_id, &request.cwd);
        }
        if self.is_live(chat_id, &run_id) {
            self.set_status(chat_id, SessionStatus::Working, false);
            self.inner.note_message(chat_id, prompt);
            return Ok(SteerOutcome::Accepted);
        }
        // The run died around the send. Exit drain claimed the entry → its
        // re-dispatch owns the message; still ours → reclaim and report
        // NotSteerable so the executor falls back to a fresh dispatch
        // (same message id — the doc entry dedupes).
        let reclaimed = {
            let mut ledger = lock(&ledger);
            let before = ledger.len();
            ledger.retain(|s| s.message_id != user_id);
            ledger.len() != before
        };
        if reclaimed {
            return Ok(SteerOutcome::NotSteerable);
        }
        self.inner.note_message(chat_id, prompt);
        Ok(SteerOutcome::Accepted)
    }

    /// Interrupt the live run, if any. The run settles with a synthetic
    /// `Done{interrupted}` and its streaming entry stamped `aborted`; this waits
    /// (bounded) for that settlement so callers observe a consistent doc.
    pub async fn interrupt(&self, chat_id: &str) -> Result<bool, EngineError> {
        let target = lock(&self.inner.runs).get(chat_id).map(|h| {
            (
                h.run_id.clone(),
                h.interrupt_token.clone(),
                h.cancel.clone(),
                h.pending_inputs.clone(),
                h.pending_permissions.clone(),
                h.engine_tx.clone(),
            )
        });
        let Some((run_id, token, cancel, pending, pending_perms, engine_tx)) = target else {
            return Ok(false);
        };
        // Engine-side grace deadline FIRST: the run task must observe
        // `interrupted` before any teardown it triggers can end the stream,
        // or a harness that closes on its emptied question callback would be
        // misclassified as "stream ended without Done" (Errored) instead of
        // settling Interrupted.
        let _ = cancel.send(true);
        // Unpark any blocked question (mirrors komet: harness teardown can await a
        // parked question callback — a run stuck on a question would deadlock the stop).
        let parked: Vec<_> = lock(&pending)
            .drain()
            .map(|(_, pending_input)| pending_input.resolver)
            .collect();
        for resolver in parked {
            let _ = resolver.send(Vec::new());
        }
        // Unpark any blocked permissions (mirrors the question drain above) AND
        // publish each denial into the doc pipeline: without the synthetic
        // `PermissionResolved`, the transcript's `MessagePart::Permission`
        // stays `resolved: false` forever and its approval panel resurrects on
        // every later render of this dead run.
        let parked_perms: Vec<_> = lock(&pending_perms).drain().collect();
        for (request_id, tx) in parked_perms {
            let _ = tx.send(komet_proto::PermissionChoice::Deny);
            let _ = engine_tx.send(AgentEvent::PermissionResolved {
                request_id,
                choice: komet_proto::PermissionChoice::Deny,
            });
        }
        // Harness-level interrupt (protocol + child teardown).
        token.cancel();
        // Bounded settle wait (the run task appends Done + stamps `aborted`).
        for _ in 0..500 {
            if !self.is_live(chat_id, &run_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(true)
    }

    /// Write the durable answer through the same path for live and orphaned
    /// questions. `device`/`decided_at` come from the command entry — the
    /// answering device, which is not necessarily this host — so a peer can see
    /// whose answer the agent got. Loro list position, never clock order,
    /// selects the merged winner.
    pub fn record_input_response(
        &self,
        chat_id: &str,
        request_id: &str,
        answers: &[UserInputAnswer],
        applied: bool,
        device: &str,
        decided_at: i64,
    ) -> Result<bool, EngineError> {
        let handle = self.doc_handle(chat_id)?;
        Ok(handle.doc().record_input_response(
            request_id,
            &InputResponse {
                answers: answers.to_vec(),
                decided_at,
                device: device.to_string(),
                applied,
            },
        )?)
    }

    /// The single writer for a permission outcome, including the device and
    /// timestamp. Called for live decisions and dead-run fallbacks alike.
    pub fn record_permission_decision(
        &self,
        chat_id: &str,
        request_id: &str,
        choice: &komet_proto::PermissionChoice,
        device: &str,
        decided_at: i64,
    ) -> Result<bool, EngineError> {
        let handle = self.doc_handle(chat_id)?;
        Ok(handle.doc().decide_permission(
            request_id,
            Some(choice),
            Some(device),
            Some(decided_at),
        )?)
    }

    /// Resolve a pending `request_input` question set. Returns `false` when no such
    /// request is pending (unknown id, or the run already settled).
    pub fn respond_input(
        &self,
        chat_id: &str,
        request_id: &str,
        answers: Vec<UserInputAnswer>,
    ) -> Result<bool, EngineError> {
        let target = lock(&self.inner.runs)
            .get(chat_id)
            .map(|h| (h.pending_inputs.clone(), h.engine_tx.clone()));
        let Some((pending, engine_tx)) = target else {
            return Ok(false);
        };
        let Some(pending_input) = lock(&pending).remove(request_id) else {
            return Ok(false);
        };
        if pending_input.resolver.send(answers.clone()).is_err() {
            return Ok(false);
        }
        // The harness has the real answers; everything that outlives this run
        // (journal, live broadcast) gets the secret-free copy.
        let answers = redact_secret_answers(answers, &pending_input.secret_ids);
        let _ = engine_tx.send(AgentEvent::InputResolved {
            request_id: request_id.to_string(),
            answers,
        });
        Ok(true)
    }

    /// Resolve a pending permission request.
    /// Returns `false` when no such request is pending (unknown id, run
    /// already settled, or the decision raced a dead run).
    pub fn respond_permission(
        &self,
        chat_id: &str,
        request_id: &str,
        choice: komet_proto::PermissionChoice,
    ) -> Result<bool, EngineError> {
        let target = lock(&self.inner.runs)
            .get(chat_id)
            .map(|h| (h.pending_permissions.clone(), h.engine_tx.clone()));
        let Some((pending, engine_tx)) = target else {
            return Ok(false);
        };
        let Some(resolver) = lock(&pending).remove(request_id) else {
            return Ok(false);
        };
        let is_deny = choice == komet_proto::PermissionChoice::Deny;
        if resolver.send(choice.clone()).is_err() {
            return Ok(false);
        }
        let _ = engine_tx.send(AgentEvent::PermissionResolved {
            request_id: request_id.to_string(),
            choice,
        });
        if is_deny {
            // Deny stops the agent — interrupt the run (like Esc) so it
            // doesn't continue with the next tool.
            drop(pending);
            drop(engine_tx);
            // fire-and-forget: don't block the doc_host caller
            let sessions = self.clone();
            let chat = chat_id.to_string();
            tokio::spawn(async move {
                let _ = sessions.interrupt(&chat).await;
            });
        }
        Ok(true)
    }

    /// Boot recovery: for every journal whose last event is not `Done` (a run died
    /// mid-stream), stamp this device's abandoned `streaming` doc entries `aborted`
    /// with a VISIBLE "Run interrupted by engine restart" error part, close the
    /// journal with a synthetic `Done{interrupted}` — and then PICK THE RUN BACK
    /// UP: a fresh crashed turn with revival budget left is re-dispatched against
    /// the remembered harness session (komet: "not just eulogized";
    /// `MAX_AUTO_RESUME` = 3 consecutive revivals, fresh = crashed < 12h ago).
    pub fn recover_stale(&self) -> Result<usize, EngineError> {
        const MAX_AUTO_RESUME: u32 = 3;
        const RESUME_FRESH_MS: i64 = 12 * 60 * 60 * 1000;
        // Each revived run spawns a full agent CLI (plus its MCP servers), so
        // resuming N crashed chats at once turns boot into a process storm.
        // Stagger the dispatches; `KOMET_RESUME_STAGGER_MS=0` restores the old
        // all-at-once behavior.
        let stagger_ms = std::env::var("KOMET_RESUME_STAGGER_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(4_000);

        let stale = self.inner.journal.stale_sessions()?;
        let mut recovered = 0usize;
        let mut resume_slot = 0u64;
        for chat_id in stale {
            if lock(&self.inner.runs).contains_key(&chat_id) {
                continue; // a live run owns this journal
            }
            let handle = self.doc_handle(&chat_id)?;
            // Harness continuity first: the crashed run's session id may only
            // exist in the journal (the debounced workspace-row write may
            // never have landed) — remember it so the revived run resumes the
            // same harness conversation (komet recoverDraft, sessions.ts:538).
            if let Some((session_id, cwd, harness)) = self.inner.journal_harness_session(&chat_id) {
                self.inner
                    .remember_harness_session(&chat_id, &session_id, &cwd, harness);
            }
            // The revival prompt: the last user message (idempotent re-dispatch
            // under the SAME id — `write_user_message` dedupes by id, so the
            // transcript never shows a duplicate).
            let prompt = handle.doc().read_entries().ok().and_then(|entries| {
                entries
                    .iter()
                    .rev()
                    .find(|e| e.role == MessageRole::User)
                    .and_then(|e| {
                        e.parts.iter().find_map(|p| match p {
                            MessagePart::Text { text, .. } => Some((e.id.clone(), text.clone())),
                            _ => None,
                        })
                    })
            });
            let attempts = self.inner.journal.resume_attempts(&chat_id);
            let fresh = handle
                .doc()
                .read_entries()
                .ok()
                .and_then(|entries| {
                    entries
                        .iter()
                        .rev()
                        .find(|e| e.status == Some(MessageStatus::Streaming))
                        .map(|e| now_ms() - e.created_at < RESUME_FRESH_MS)
                })
                .unwrap_or(false);
            let will_resume = fresh && prompt.is_some() && attempts < MAX_AUTO_RESUME;

            let note = if will_resume {
                "Run interrupted by engine restart — resuming"
            } else {
                "Run interrupted by engine restart"
            };
            self.inner.publish(
                &chat_id,
                &explicit_run_outcome(DoneStatus::Interrupted, RunCause::EngineRestart, note),
            );
            let done = AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: Some(note.into()),
                session_id: None,
                reason: Some(DoneReason::EngineRestart),
            };
            self.inner.publish(&chat_id, &done);
            let stamped = handle.mark_abandoned_streams(note)?.len();
            self.set_status(&chat_id, SessionStatus::Idle, false);
            tracing::info!(chat = %chat_id, stamped, will_resume, attempts, "recovered stale session journal");
            recovered += 1;

            if !will_resume {
                continue;
            }
            // Multi-device guard: only the chat's HOST device re-dispatches a
            // crashed run. A non-host device booting with a stale journal (its
            // own crashed run from an earlier era, since the chat migrated) has
            // stamped the doc + closed the journal above — but must NEVER spawn
            // a competing run: the host owns the run plane (§7 device routing).
            if let Some(host) = self.inner.doc_host()
                && !host.is_host(&chat_id)
            {
                tracing::info!(
                    chat = %chat_id,
                    "auto-resume skipped: chat hosted by another device"
                );
                continue;
            }
            let attempt = self.inner.journal.note_resume_attempt(&chat_id);
            let (user_id, prompt_text) = prompt.expect("gated by will_resume");
            let sessions = self.clone();
            let delay = resume_slot * stagger_ms;
            resume_slot += 1;
            tokio::spawn(async move {
                if delay > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                let Some(host) = sessions.inner.doc_host() else {
                    return;
                };
                let request = sessions
                    .last_request(&chat_id)
                    .or_else(|| host.request_from_chat_row(&chat_id, &prompt_text))
                    // Last resort: the journal's own cwd (komet's draft config)
                    // — a crash can predate the debounced workspace-row write.
                    .or_else(|| {
                        let (_, cwd, _) = sessions.inner.journal_harness_session(&chat_id)?;
                        Some(RunRequest {
                            prompt: String::new(),
                            harness: None,
                            model: None,
                            reasoning: None,
                            model_options: Default::default(),
                            cwd,
                            sandbox: komet_proto::SandboxLevel::WorkspaceWrite,
                            sandbox_options: None,
                            auto_approve: false,
                            attachments: Vec::new(),
                            resume: None,
                            // Auto-resume after an engine restart: reconnects
                            // to the journal's already-existing `cwd` — must
                            // never mint a fresh worktree on top of a session
                            // that already has one (or doesn't need one).
                            worktree: None,
                            permission_timeout_ms: None,
                            use_mcp: false,
                            mcp: None,
                            mcp_external: Vec::new(),
                        })
                    });
                let Some(mut request) = request else {
                    tracing::warn!(chat = %chat_id, "auto-resume skipped: no run config");
                    return;
                };
                request.prompt = prompt_text;
                request.resume = None; // dispatch re-injects the remembered session
                request.attachments = Vec::new();
                let harness_id = host.harness_for_request(&chat_id, &request);
                match sessions
                    .dispatch(&chat_id, harness_id, request, Some(user_id))
                    .await
                {
                    Ok(_) => {
                        tracing::info!(chat = %chat_id, attempt, "auto-resumed crashed run")
                    }
                    Err(err) => {
                        tracing::warn!(chat = %chat_id, error = %err, "auto-resume dispatch failed")
                    }
                }
            });
        }
        Ok(recovered)
    }

    /// Graceful shutdown: interrupt every live run so streaming entries settle.
    pub async fn shutdown(&self) {
        let chats: Vec<String> = lock(&self.inner.runs).keys().cloned().collect();
        for chat_id in chats {
            if let Err(err) = self.interrupt(&chat_id).await {
                tracing::warn!(chat = %chat_id, error = %err, "shutdown interrupt failed");
            }
        }
    }

    fn is_live(&self, chat_id: &str, run_id: &str) -> bool {
        lock(&self.inner.runs)
            .get(chat_id)
            .is_some_and(|h| h.run_id == run_id)
    }

    fn set_status(&self, chat_id: &str, status: SessionStatus, fresh_start: bool) {
        self.inner.set_status(chat_id, status, fresh_start);
    }
}

fn resolved_mcp_to_proto(server: crate::mcp::ResolvedMcpServer) -> komet_proto::ResolvedMcpServer {
    let config = server.config;
    komet_proto::ResolvedMcpServer {
        config: komet_proto::McpServerConfig {
            id: config.id,
            name: config.name,
            enabled: config.enabled,
            transport: match config.transport {
                crate::mcp::McpTransport::Stdio => komet_proto::McpTransport::Stdio,
                crate::mcp::McpTransport::Http => komet_proto::McpTransport::Http,
                crate::mcp::McpTransport::Sse => komet_proto::McpTransport::Sse,
            },
            command: config.command,
            args: config.args,
            url: config.url,
            headers: config.headers,
            env: config.env,
            always_load: config.always_load,
        },
        resolved_headers: server.resolved_headers,
        resolved_env: server.resolved_env,
    }
}

fn prepare_provider_prompt(
    doc: &SessionDoc,
    should_replay: bool,
    seen: Option<&str>,
    current_user_id: &str,
    prompt: &str,
) -> Result<(String, String, bool), DocError> {
    let memory_task_query = prompt.to_string();
    if should_replay {
        let replayed = replay_prompt(doc, seen, current_user_id, prompt)?;
        Ok((memory_task_query, replayed, true))
    } else {
        Ok((memory_task_query, prompt.to_string(), false))
    }
}

fn replay_prompt(
    doc: &SessionDoc,
    seen: Option<&str>,
    current_user_id: &str,
    prompt: &str,
) -> Result<String, DocError> {
    let entries = doc.read_entries()?;
    let start = seen
        .and_then(|id| entries.iter().position(|entry| entry.id == id))
        .map_or(0, |index| index + 1);
    let mut history = Vec::new();
    for entry in entries.iter().skip(start) {
        if entry.id == current_user_id {
            break;
        }
        let role = match entry.role {
            MessageRole::User => "User",
            MessageRole::Assistant => "Assistant",
            MessageRole::System => continue,
        };
        let text = entry
            .parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() && !(role == "User" && text.trim_start().starts_with('/')) {
            history.push(format!("{role}:\n{text}"));
        }
    }
    if history.is_empty() {
        return Ok(prompt.to_string());
    }
    Ok(format!(
        "Previous conversation for context:\n{}\n\nCurrent user request:\n{prompt}",
        history.join("\n\n")
    ))
}

impl Inner {
    fn harness_owner(&self, chat_id: &str) -> Option<HarnessId> {
        lock(&self.harness_sessions)
            .get(chat_id)
            .map(|session| session.harness)
            .or_else(|| {
                self.journal_harness_session(chat_id)
                    .map(|(_, _, harness)| harness)
            })
    }

    /// Journal + broadcast one event (the two unconditional legs of the pipeline).
    fn publish(&self, chat_id: &str, event: &AgentEvent) -> u64 {
        // Belt on top of the drive_run gate: a progress frame must never reach
        // the journal, whatever path delivered it — including one nested in a
        // subagent wrapper, whose child's live output is the biggest such frame.
        if is_ephemeral(event) {
            self.broadcast_ephemeral(chat_id, event.clone());
            return 0;
        }
        // The summary text is journal-only unless this host opted into the doc:
        // the live feed is not where a recap belongs either, so the broadcast
        // copy carries the cycle's size and availability, not its prose.
        if matches!(event, AgentEvent::ContextCompaction { .. }) {
            return self.publish_compaction(chat_id, event);
        }
        let usage_changed = match event {
            AgentEvent::SessionStarted { model, .. } => {
                lock(&self.models).insert(chat_id.to_string(), model.clone());
                let mut usage_stats = lock(&self.usage_stats);
                let default_limit = komet_proto::default_context_limit_for_model(model);
                usage_stats
                    .entry(chat_id.to_string())
                    .or_insert_with(|| komet_proto::ContextUsageStats::new(default_limit));
                true
            }
            AgentEvent::ContextWindow { stats } => {
                let mut usage_stats = lock(&self.usage_stats);
                let entry = usage_stats.entry(chat_id.to_string()).or_insert_with(|| {
                    komet_proto::ContextUsageStats::new(if stats.context_limit > 0 {
                        stats.context_limit
                    } else {
                        200_000
                    })
                });
                entry.apply_snapshot(stats);
                true
            }
            AgentEvent::Usage {
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                context_limit,
            } => {
                let mut usage_stats = lock(&self.usage_stats);
                let entry = usage_stats.entry(chat_id.to_string()).or_insert_with(|| {
                    komet_proto::ContextUsageStats::new(context_limit.unwrap_or(200_000))
                });
                entry.apply_turn(
                    *input_tokens,
                    *cached_input_tokens,
                    *output_tokens,
                    *reasoning_tokens,
                    *context_limit,
                );
                // Durable measured-usage index (Settings › Usage). Local only;
                // no prompt or credential ever reaches this record.
                if let Some(store) = self.usage_store.get()
                    && let Some(harness) = self.harness_owner(chat_id)
                {
                    let at = Utc::now();
                    let duration_ms = lock(&self.statuses)
                        .get(chat_id)
                        .and_then(|session| session.started_at.as_ref())
                        .map(|started_at| {
                            at.signed_duration_since(*started_at)
                                .num_milliseconds()
                                .max(0) as u64
                        });
                    let turn = crate::usage::TurnUsage {
                        ts: at.timestamp_millis(),
                        chat: chat_id.to_string(),
                        harness,
                        account: self
                            .agent_accounts
                            .get()
                            .and_then(|accounts| accounts.active_account_key(harness)),
                        model: lock(&self.models).get(chat_id).cloned(),
                        project: self.journal_harness_session(chat_id).map(|(_, cwd, _)| cwd),
                        input_tokens: *input_tokens,
                        cached_input_tokens: *cached_input_tokens,
                        output_tokens: *output_tokens,
                        reasoning_tokens: *reasoning_tokens,
                        duration_ms,
                    };
                    if let Err(err) = store.record_turn(&turn) {
                        tracing::warn!(chat = %chat_id, error = %err, "usage turn append failed");
                    }
                }
                true
            }
            AgentEvent::Error {
                kind: ErrorKind::RateLimit,
                ..
            } => {
                // Rate-limit rejections feed the Usage dashboard counters
                // (issue #53, M6). Counts only — the error text stays in the
                // journal, never in the usage index.
                if let Some(store) = self.usage_store.get()
                    && let Some(harness) = self.harness_owner(chat_id)
                {
                    let account = self
                        .agent_accounts
                        .get()
                        .and_then(|accounts| accounts.active_account_key(harness));
                    if let Err(err) = store.record_rate_limit(harness, account) {
                        tracing::warn!(chat = %chat_id, error = %err, "rate-limit record failed");
                    }
                }
                false
            }
            _ => false,
        };
        if usage_changed {
            self.broadcast_usage(chat_id);
        }
        let seq = match self.journal.append(chat_id, event) {
            Ok(seq) => seq,
            Err(err) => {
                tracing::error!(chat = %chat_id, error = %err, "journal append failed");
                0
            }
        };
        if let Some(hub) = lock(&self.hubs).get(chat_id) {
            let _ = hub.send(JournaledEvent {
                seq,
                event: event.clone(),
            });
        }
        // Project-memory indexing (issue #78): offer the allow-listed
        // projection to the bounded queue. seq 0 = journal append failed —
        // nothing durable to index. Never blocks on SQLite.
        if seq > 0
            && let Some(indexer) = self.memory.get()
        {
            indexer.index_event(chat_id, seq, event);
        }
        seq
    }

    /// One compaction frame: the WHOLE event goes to the journal (summary text
    /// included — that is what `GetCompactionSummary` reads back), while the
    /// live feed gets the same frame with the prose removed. The recap is model
    /// text about the entire conversation; a broadcast copy would put it on
    /// every subscriber's heap and in every reconnect replay for a chip that
    /// only needs to say "compacted, N bytes available".
    fn publish_compaction(&self, chat_id: &str, event: &AgentEvent) -> u64 {
        let seq = match self.journal.append(chat_id, event) {
            Ok(seq) => seq,
            Err(err) => {
                tracing::error!(chat = %chat_id, error = %err, "journal append failed");
                0
            }
        };
        let mut stripped = event.clone();
        if let AgentEvent::ContextCompaction {
            summary,
            summary_delta,
            ..
        } = &mut stripped
        {
            *summary = None;
            *summary_delta = None;
        }
        if let Some(hub) = lock(&self.hubs).get(chat_id) {
            let _ = hub.send(JournaledEvent {
                seq,
                event: stripped,
            });
        }
        seq
    }

    /// The summary policy the fold writes the doc with — this host's own choice
    /// (see [`SessionsEngine::set_compaction_summary_in_doc`]).
    fn compaction_summary_policy(&self) -> CompactionSummaryPolicy {
        if self.compaction_summary_in_doc.load(Ordering::Relaxed) {
            CompactionSummaryPolicy::SummaryInDoc
        } else {
            CompactionSummaryPolicy::JournalOnly
        }
    }

    /// Broadcast one event WITHOUT journaling it (ephemeral streams: tool
    /// output progress). A journaled progress frame would rewrite the run
    /// journal thousands of times per turn for text that has no durable
    /// meaning, and replaying it on reconnect would splice stale output into
    /// chips that already resolved. `seq` 0 says "no durable position".
    fn broadcast_ephemeral(&self, chat_id: &str, event: AgentEvent) {
        if let Some(hub) = lock(&self.hubs).get(chat_id) {
            let _ = hub.send(JournaledEvent { seq: 0, event });
        }
    }

    /// Bump the session's freshness on stream activity WITHOUT a status
    /// transition. Long silent-LOOKING stretches (thinking heartbeats, a big
    /// tool input being generated) still carry events — the UI's 45s
    /// staleness gate must not flip "Working" off mid-run. Throttled: a
    /// workspace-doc mirror per delta would be far too chatty.
    fn touch_session(&self, chat_id: &str) {
        const TOUCH_THROTTLE_MS: i64 = 10_000;
        let now = Utc::now();
        let session = {
            let mut statuses = lock(&self.statuses);
            let Some(entry) = statuses.get_mut(chat_id) else {
                return;
            };
            let age = now
                .signed_duration_since(entry.updated_at)
                .num_milliseconds();
            if age < TOUCH_THROTTLE_MS {
                return;
            }
            entry.updated_at = now;
            self.attach_usage(chat_id, entry);
            let session = entry.clone();
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            self.sessions_tx.send_replace(list);
            session
        };
        if let Some(ws) = self.workspace() {
            ws.record_session(&session);
        }
    }

    fn attach_usage(&self, chat_id: &str, session: &mut Session) {
        session.context_usage = lock(&self.usage_stats).get(chat_id).cloned();
    }

    /// Push the latest context-window snapshot onto the live Session row so
    /// WatchSessions (and the footer ring) see it without a status change.
    fn broadcast_usage(&self, chat_id: &str) {
        let stats = lock(&self.usage_stats).get(chat_id).cloned();
        let mut statuses = lock(&self.statuses);
        let Some(entry) = statuses.get_mut(chat_id) else {
            return;
        };
        entry.context_usage = stats;
        let mut list: Vec<Session> = statuses.values().cloned().collect();
        list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
        self.sessions_tx.send_replace(list);
    }

    fn set_status(&self, chat_id: &str, status: SessionStatus, fresh_start: bool) {
        let now = Utc::now();
        let session = {
            let mut statuses = lock(&self.statuses);
            let entry = statuses
                .entry(chat_id.to_string())
                .or_insert_with(|| Session {
                    chat_id: chat_id.to_string(),
                    device_id: self.device_id.clone(),
                    status,
                    started_at: None,
                    updated_at: now,
                    context_usage: None,
                });
            // `started_at` is the elapsed-timer base and must only ever mean
            // "this turn". Entering Working from a settled state always
            // restamps (a steer into a parked session is a NEW turn — reusing
            // the old base showed the previous turn's 30min on send), and a
            // settled session drops its base entirely so no later reader can
            // resurrect a stale elapsed.
            let was_active = matches!(
                entry.status,
                SessionStatus::Working | SessionStatus::AwaitingInput
            );
            entry.status = status;
            entry.updated_at = now;
            match status {
                SessionStatus::Working if fresh_start || !was_active => {
                    entry.started_at = Some(now);
                }
                SessionStatus::Working | SessionStatus::AwaitingInput => {}
                SessionStatus::Idle | SessionStatus::Errored => {
                    entry.started_at = None;
                }
            }
            self.attach_usage(chat_id, entry);
            let session = entry.clone();
            let mut list: Vec<Session> = statuses.values().cloned().collect();
            list.sort_by(|a, b| a.chat_id.cmp(&b.chat_id));
            // send_replace: keep the current value fresh even with no receivers,
            // so late WatchSessions subscribers see the last transition.
            self.sessions_tx.send_replace(list);
            session
        };
        // Mirror the transition into the workspace doc's session-status row so
        // remote devices' sidebars show this run (staleness-checked client-side).
        if let Some(ws) = self.workspace() {
            ws.record_session(&session);
        }
    }

    /// The doc host, once wired. `None` before assembly or after retirement.
    fn doc_host(&self) -> Option<DocHost> {
        lock(&self.doc_host).clone()
    }

    fn workspace(&self) -> Option<crate::workspace_host::WorkspaceHost> {
        self.doc_host().and_then(|host| host.workspace().cloned())
    }

    /// Sidebar freshness: push a message-persist preview into the chat's workspace row.
    fn note_message(&self, chat_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(ws) = self.workspace() {
            ws.note_message(chat_id, text);
        }
    }

    /// Record the chat's harness-native session id (and its cwd): live-process
    /// cache plus the durable workspace chat row — the row is what survives an
    /// engine restart (komet sessions.ts:1039).
    fn remember_harness_session(
        &self,
        chat_id: &str,
        session_id: &str,
        cwd: &str,
        harness: HarnessId,
    ) {
        if session_id.is_empty() {
            return;
        }
        lock(&self.harness_sessions).insert(
            chat_id.to_string(),
            HarnessSessionRef {
                harness,
                session_id: session_id.to_string(),
                cwd: cwd.to_string(),
            },
        );
        if let Some(ws) = self.workspace() {
            ws.set_chat_harness_session(chat_id, session_id, cwd);
        }
    }

    /// Forget a harness session that proved unusable during a turn.  The
    /// empty-turn guard is deliberately retryable, but resuming the same ACP
    /// session would replay the failure forever.  Keep an explicit empty
    /// tombstone in the workspace row so the journal fallback cannot revive
    /// the poisoned id on the next dispatch.
    fn invalidate_harness_session(&self, chat_id: &str) {
        lock(&self.harness_sessions).remove(chat_id);
        if let Some(ws) = self.workspace() {
            ws.set_chat_harness_session(chat_id, "", "");
        }
    }

    // NB: there is deliberately no `forget_harness_session` anymore. The old
    // tombstone fired on "run died before SessionStarted", which — since the
    // ACP conversion made stale ids a harness-internal fallback — only ever
    // meant a child STARTUP failure, and permanently severed good
    // conversations (user incident 2026-08-13). A truly stale id simply
    // yields a fresh session whose SessionStarted overwrites the row.

    /// The session id to resume for a run in `chat_id` launching from `cwd`
    /// (komet sessions.ts:736, looked up on every dispatch):
    /// live-process cache → workspace chat row → journal scan (the crash path
    /// where the debounced row write never landed — SessionStarted/Done events
    /// are journaled per event, flushed immediately). Cwd-gated throughout:
    /// harness session stores are keyed by cwd, so a session created elsewhere
    /// never rides `--resume`. An empty stored id is the explicit tombstone —
    /// no resume, no falling through to staler sources.
    fn resume_for(&self, chat_id: &str, cwd: &str, harness: HarnessId) -> Option<String> {
        let cwd_ok = |session_cwd: &str| session_cwd.is_empty() || session_cwd == cwd;
        if let Some(known) = lock(&self.harness_sessions).get(chat_id).cloned() {
            return (known.harness == harness
                && !known.session_id.is_empty()
                && cwd_ok(&known.cwd))
            .then_some(known.session_id);
        }
        let (session_id, session_cwd, owner) = self.journal_harness_session(chat_id)?;
        if owner != harness || !cwd_ok(&session_cwd) || session_id.is_empty() {
            return None;
        }
        // Cache the journal hit (memory + row) so later dispatches skip the scan.
        self.remember_harness_session(chat_id, &session_id, &session_cwd, owner);
        Some(session_id)
    }

    /// The last harness session id named anywhere in the chat's journal, with
    /// the cwd of the `SessionStarted` that governs it. `Done.session_id`
    /// inherits the cwd of the most recent `SessionStarted` (same run).
    fn journal_harness_session(&self, chat_id: &str) -> Option<(String, String, HarnessId)> {
        let events = match self.journal.replay(chat_id, 0) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(chat = %chat_id, error = %err, "journal scan for harness session failed");
                return None;
            }
        };
        let mut current_cwd = String::new();
        let mut current_harness = None;
        let mut found: Option<(String, String, HarnessId)> = None;
        for (_, event) in events {
            match event {
                AgentEvent::SessionStarted {
                    harness,
                    session_id,
                    cwd,
                    ..
                } => {
                    current_cwd = cwd;
                    current_harness = Some(harness);
                    if !session_id.is_empty() {
                        found = Some((session_id, current_cwd.clone(), harness));
                    }
                }
                AgentEvent::Done {
                    session_id: Some(session_id),
                    ..
                } if !session_id.is_empty() => {
                    found = Some((session_id, current_cwd.clone(), current_harness?));
                }
                _ => {}
            }
        }
        found
    }

    fn remove_run(&self, chat_id: &str, run_id: &str) {
        let removed = {
            let mut runs = lock(&self.runs);
            if runs.get(chat_id).is_some_and(|h| h.run_id == run_id) {
                runs.remove(chat_id);
                true
            } else {
                false
            }
        };
        if removed {
            // The live counters describe a turn that is over: whatever the
            // chips kept at their terminal write is the doc's record now.
            self.subagent_feeds.clear(chat_id);
        }
    }
}

// ── run task ────────────────────────────────────────────────────────────────

/// Apply the render-parts privacy policy: strip heavy/sensitive tool inputs before doc
/// entry. Full inputs live only in the local run journal.
fn render_parts(parts: &[MessagePart]) -> Vec<MessagePart> {
    parts
        .iter()
        .map(|part| match part {
            MessagePart::Tool {
                id,
                call,
                is_error,
                resolved,
                output,
                diff,
                output_ref,
                output_bytes,
                diff_ref,
                diff_stats,
                subagent_ref,
                subagent_status,
                subagent_tail,
                subagent_duration_ms,
                subagent_tool_count,
            } => MessagePart::Tool {
                id: id.clone(),
                call: sanitize_tool_call(call),
                is_error: *is_error,
                resolved: *resolved,
                // Output summaries, diff stats, and sidecar refs are
                // deliberately kept: unlike raw tool inputs they are the
                // transcript's record of what happened, and the strip already
                // bounded them (session document schema).
                output: output.clone(),
                diff: diff.clone(),
                output_ref: output_ref.clone(),
                output_bytes: *output_bytes,
                diff_ref: diff_ref.clone(),
                diff_stats: diff_stats.clone(),
                subagent_ref: subagent_ref.clone(),
                subagent_status: *subagent_status,
                subagent_tail: subagent_tail.clone(),
                // Two numbers about the child's own work — no content, nothing
                // to strip, and the chip's only record of the cycle.
                subagent_duration_ms: *subagent_duration_ms,
                subagent_tool_count: *subagent_tool_count,
            },
            other => other.clone(),
        })
        .collect()
}

/// The persisted assistant text of a folded segment (workspace preview source).
fn folded_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sync_segment<'a>(
    doc: &'a SessionDoc,
    writer: &mut Option<SegmentWriter<'a>>,
    entry_id: &str,
    device_id: &str,
    started_at: i64,
    folded: &[MessagePart],
) -> Result<(), DocError> {
    if folded.is_empty() {
        return Ok(());
    }
    let rendered = render_parts(folded);
    if writer.is_none() {
        *writer = Some(SegmentWriter::begin(doc, entry_id, device_id, started_at)?);
    }
    if let Some(w) = writer.as_mut() {
        w.sync(&rendered)?;
    }
    Ok(())
}

fn finish_segment<'a>(
    doc: &'a SessionDoc,
    writer: Option<SegmentWriter<'a>>,
    entry_id: &str,
    device_id: &str,
    started_at: i64,
    folded: &[MessagePart],
    status: MessageStatus,
) -> Result<(), DocError> {
    let rendered = render_parts(folded);
    match writer {
        Some(w) => w.finish(&rendered, status),
        None if !folded.is_empty() => {
            SegmentWriter::begin(doc, entry_id, device_id, started_at)?.finish(&rendered, status)
        }
        None => Ok(()),
    }
}

/// Fold one compaction frame into its durable home — exactly one part per
/// cycle, wherever that cycle first landed:
/// - the live segment already holds it: refine in place, like any other part;
/// - no segment is open (the boundary arrived between two turns): fold the
///   frame into the run's own accumulator and write a `System` entry for it, so
///   the fact keeps its position at the tail and its chunk sizes keep
///   accumulating across frames;
/// - the doc already carries the cycle elsewhere (it began parked and a steer
///   re-opened the session): refine THAT part, never mint a twin in the new
///   assistant entry;
/// - otherwise: fold into the segment (a mid-turn boundary).
///
/// Returns the part id of a `Completed` cycle still missing its post-compaction
/// count, for [`fill_compaction_tokens_after`] to answer later.
#[allow(clippy::too_many_arguments)]
fn route_compaction(
    doc: &SessionDoc,
    folded: &mut Vec<MessagePart>,
    stray: &mut Vec<MessagePart>,
    has_segment: bool,
    event: &AgentEvent,
    device_id: &str,
    policy: CompactionSummaryPolicy,
) -> Option<String> {
    let AgentEvent::ContextCompaction { id, .. } = event else {
        return None;
    };
    let part_id = format!("cmp-{id}");
    let outside_segment = !folded.iter().any(|part| part.id() == part_id)
        && (!has_segment || doc.has_compaction_part(&part_id));
    if !outside_segment {
        fold_event_into_parts_with(folded, event, policy);
        return None;
    }
    fold_event_into_parts_with(stray, event, policy);
    let index = stray.iter().position(|part| part.id() == part_id)?;
    let pending_count = matches!(
        stray[index],
        MessagePart::Compaction {
            status: CompactionStatus::Completed,
            tokens_after: None,
            ..
        }
    );
    if let Err(err) = doc.record_compaction_part(&stray[index], device_id, now_ms()) {
        tracing::warn!(error = %err, "failed to persist an inter-turn compaction");
        return None;
    }
    pending_count.then_some(part_id)
}

/// Stamp the post-compaction count the boundary frame itself did not carry onto
/// the one cycle still waiting for it. The newest unfilled compaction in the
/// live segment wins — a reading answers the most recent squeeze, never an older
/// one — and a cycle that was still waiting by then stays unknown rather than
/// borrowing somebody else's number. A part whose agent reported its own count
/// is never overwritten.
fn fill_compaction_tokens_after(
    folded: &mut [MessagePart],
    pending: &mut Option<String>,
    doc: &SessionDoc,
    tokens_after: u64,
) {
    if let Some(MessagePart::Compaction {
        tokens_after: slot, ..
    }) = folded.iter_mut().rev().find(|part| {
        matches!(
            part,
            MessagePart::Compaction {
                status: CompactionStatus::Completed,
                tokens_after: None,
                ..
            }
        )
    }) {
        *slot = Some(tokens_after);
        // The pending inter-turn cycle is older than this one, so this reading
        // is not its answer either; drop the claim instead of mislabelling.
        *pending = None;
        return;
    }
    let Some(part_id) = pending.take() else {
        return;
    };
    if let Err(err) = doc.apply_compaction_tokens_after(&part_id, tokens_after) {
        tracing::warn!(error = %err, "failed to stamp a compaction's post-window count");
    }
}

/// `~` / `~/…` → this host's home directory. Anything else passes through.
fn expand_home(cwd: &str) -> String {
    match cwd.strip_prefix("~") {
        Some("") => crate::repos::home_dir().to_string_lossy().into_owned(),
        Some(rest) if rest.starts_with('/') => crate::repos::home_dir()
            .join(&rest[1..])
            .to_string_lossy()
            .into_owned(),
        _ => cwd.to_string(),
    }
}

/// Resume bookkeeping for one run task: which user entry the run answers (so
/// the startup-crash retry re-dispatches idempotently against the same doc
/// entry), whether `dispatch` injected the resume id itself (only
/// engine-injected resumes retry — a caller-specified resume fails loudly),
/// and whether this run already IS the retry (one attempt only).
struct RunResumeState {
    user_message_id: String,
    resume_injected: bool,
    startup_retry: bool,
    switched: bool,
}

/// Broadcast every buffered tool-output tail as one snapshot per tool, and
/// disarm the flush window. Ephemeral by construction: no journal write, no
/// fold, no doc commit — a reconnect simply starts with nothing streamed.
fn flush_tool_progress(
    inner: &Inner,
    chat_id: &str,
    progress: &mut ToolProgressBuffer,
    flush_at: &mut Option<tokio::time::Instant>,
) {
    for (id, text) in progress.take() {
        inner.broadcast_ephemeral(
            chat_id,
            AgentEvent::ToolProgress {
                id,
                text,
                append: false,
            },
        );
    }
    *flush_at = None;
}

/// Default turn-quiesce window per adapter. Most harnesses acknowledge tool
/// work on the wire, so 120s of total silence with completed output is a fair
/// missing-Done signal. Qoder exposes no tool/update frames while its CLI runs
/// a tool loop: the generic window parked routine work every couple of minutes
/// (2026-10-30: a 12-minute tool loop was parked at 2 minutes, repeatedly).
/// Its bound stays long enough to catch a genuinely lost Done without firing
/// during normal operation.
fn default_turn_quiesce(harness_id: HarnessId) -> std::time::Duration {
    match harness_id {
        HarnessId::Qoder => std::time::Duration::from_secs(20 * 60),
        _ => std::time::Duration::from_secs(120),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_run(
    inner: Arc<Inner>,
    chat_id: String,
    run_id: String,
    harness: Arc<dyn Harness>,
    request: RunRequest,
    doc: Arc<SessionDoc>,
    controls: RunControls,
    mut engine_rx: mpsc::UnboundedReceiver<AgentEvent>,
    mut cancel_rx: watch::Receiver<bool>,
    resume_state: RunResumeState,
    _internal_mcp: Option<RunningEndpoint>,
    memory_briefing: Option<String>,
) {
    let device_id = inner.device_id.clone();
    // Captured for post-run auto-titling (the request moves into the harness).
    let harness_id = harness.id();
    let user_prompt = request.prompt.clone();
    let run_cwd = request.cwd.clone();
    // Kept whole for the startup-crash retry (same user entry; dispatch
    // re-injects the stored resume id). Option so the retry branch (inside
    // the event loop) can take ownership.
    let mut retry_request = Some(RunRequest {
        resume: None,
        ..request.clone()
    });
    // Project-memory handoff (issue #78): prepend the delimited Komet memory
    // block to the prompt the HARNESS sees — after `retry_request` is cloned
    // so a startup-crash retry re-derives its own block instead of stacking.
    // `user_prompt` stays clean: the doc's user message was already written
    // from the unmodified prompt upstream.
    let mut request = request;
    // Tell the agent it is running inside Komet on fresh sessions and switches
    // (after `retry_request` is cloned so retries never stack blocks, and never
    // written into the user's persisted message).
    if request.resume.is_none() || resume_state.switched {
        komet_harness::context::inject_komet_environment(&mut request, harness_id);
    }
    if let Some(block) = memory_briefing {
        request.prompt = format!("{block}\n\n{}", request.prompt);
    }
    // The run is dispatched and the CLI is being spawned: name that wait from
    // the first frame, before the harness has anything to say. Ephemeral, so a
    // viewer that connects mid-run simply reads the row's `Working` status.
    let mut run_phase = Some(RunPhase::Starting);
    inner.broadcast_ephemeral(
        &chat_id,
        AgentEvent::RunPhase {
            phase: RunPhase::Starting,
        },
    );
    let mut stream = match harness.run(request, controls).await {
        Ok(stream) => stream,
        Err(err) => {
            let message = err.to_string();
            inner.publish(
                &chat_id,
                &AgentEvent::Error {
                    message: message.clone(),
                    kind: ErrorKind::Unknown,
                    detail: None,
                    retryable: false,
                },
            );
            let outcome = terminal_outcome(DoneStatus::Errored, Some(&message), None, None);
            inner.publish(&chat_id, &outcome);
            inner.publish(
                &chat_id,
                &AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message),
                    session_id: None,
                    reason: None,
                },
            );
            inner.remove_run(&chat_id, &run_id);
            inner.set_status(&chat_id, SessionStatus::Errored, false);
            return;
        }
    };

    let doc_ref: &SessionDoc = &doc;
    let mut folded: Vec<MessagePart> = Vec::new();
    // Ephemeral tool output, buffered per tool id and broadcast on a coalesced
    // window (see [`ToolProgressBuffer`]). Nothing here reaches the doc or the
    // journal.
    let mut progress = ToolProgressBuffer::default();
    let mut progress_flush_at: Option<tokio::time::Instant> = None;
    // Every tool id this run has folded, across segment resets. Adapters
    // re-emit shape-bearing `tool_call_update`s (title/rawInput refreshes,
    // long-running completions) as full ToolCall events; once the fold has
    // reset at a steer/park boundary those ids are gone from `folded`, and
    // folding the echo would mint an orphan chip mid-text in the NEXT
    // segment — the mid-word transcript splits.
    let mut seen_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut entry_id = new_id();
    let mut segment_started = now_ms();
    let mut writer: Option<SegmentWriter<'_>> = None;
    // Compaction cycles with no home in the streaming segment: a boundary that
    // arrived between two turns (it got its own `System` entry) and any later
    // frame of that cycle. The fold keeps accumulating them, so a cycle's chunk
    // sizes add up across frames whatever entry its part ended up in.
    let mut stray_compactions: Vec<MessagePart> = Vec::new();
    // A `Completed` inter-turn cycle whose post-compaction count the agent did
    // not report — waiting for the next native window reading, and only for it.
    let mut pending_tokens_after: Option<String> = None;
    let mut dirty = false;
    let mut flush_at = tokio::time::Instant::now();
    // Set when the engine interrupts the run: the harness gets this long to end its own
    // stream (its token was cancelled); past it, a terminal Done is synthesized.
    let mut interrupt_deadline: Option<tokio::time::Instant> = None;
    let mut interrupted = false;
    let mut saw_session_started = false;
    // Liveness heartbeat: this loop RUNNING is proof the harness stream is
    // open, so freshness must not depend on events arriving. Silent stretches
    // are normal and UNBOUNDED — a long tool call, redacted thinking, an
    // agent waiting on an external process, a question parked for an hour —
    // and each starved the UI's 45s staleness gate in turn (working strip /
    // AwaitingInput dot vanishing mid-run, both user-reported). No stall
    // timeout here by design (a first port was rejected — agents may
    // legitimately be quiet for >10min): a live child means Working, dying
    // paths each carry their own error, and engine death stops these ticks
    // so the gate still catches real crashes. touch_session throttles at 10s.
    let mut live_heartbeat = tokio::time::interval(std::time::Duration::from_secs(15));
    live_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // PERSISTENT SESSION (komet runsBySession): a completed turn on a
    // steerable harness parks here instead of ending the run — the child and
    // its steering mailbox stay warm, and the next user message (dispatch
    // routes into a live run) starts the next turn with zero respawn/resume
    // latency. `Some(when)` = idle since then; the 30-min reaper below ends
    // a session nobody comes back to (komet SESSION_IDLE_MS).
    const SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
    let mut idle_since: Option<tokio::time::Instant> = None;
    let steerable = harness.supports_steering();
    // TURN-QUIESCE WATCHDOG (2026-08-12 stuck-Working incident): a harness
    // that loses a turn's Done — the adapter never settles `session/prompt`
    // even though the agent finished — strands Working forever: the live
    // heartbeat above keeps the row fresh, and there is no per-turn timeout
    // by design. This is NOT that stall timeout: it never ends the run or
    // errors anything. When the stream has been silent past the window AND
    // the fold shows completed output with nothing in flight (no unresolved
    // tool, no open question), the turn parks exactly like a Done would —
    // segment finalized Complete, status Idle, child and mailbox warm. A
    // false trip (the agent was quietly waiting on something invisible)
    // costs a status dip: the parked-resume path below re-arms Working the
    // moment output flows again, and nothing is lost. `KOMET_TURN_QUIESCE_MS`
    // overrides the window; 0 disables.
    let quiesce_after: Option<std::time::Duration> = match std::env::var("KOMET_TURN_QUIESCE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(ms) => Some(std::time::Duration::from_millis(ms)),
        None => Some(default_turn_quiesce(harness_id)),
    };
    let mut last_stream_activity = tokio::time::Instant::now();
    // SELF-CONTINUED turns get a much SHORTER quiesce window. A turn the
    // agent starts on its own (background-task wake) can never receive a
    // harness Done: the adapter has no `session/prompt` outstanding to
    // settle — verified in claude-agent-acp's autonomous-result lane, which
    // consumes the SDK's turn-end without emitting anything; codex shows
    // the same shape. The watchdog is that turn shape's ONLY settle path,
    // so the default 120s window read as 2min of stuck-Working after every
    // background notification (user report 2026-08-13). The in-flight
    // fold gate below still protects running tools; reasoning heartbeats
    // push the window during real thinking. `KOMET_SELF_TURN_QUIESCE_MS`
    // overrides; 0 falls back to the normal window. An explicit
    // `KOMET_TURN_QUIESCE_MS=0` still disables the watchdog entirely.
    let self_quiesce_after: Option<std::time::Duration> =
        match std::env::var("KOMET_SELF_TURN_QUIESCE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(0) => None,
            Some(ms) => Some(std::time::Duration::from_millis(ms)),
            None => Some(std::time::Duration::from_secs(20)),
        };
    let mut self_continued_turn = false;
    // The most recent typed Error this run emitted. It already carries the
    // kind and capped stderr detail; RunOutcome enriches that same chip instead
    // of guessing a second time.
    let mut last_error: Option<(String, ErrorKind, Option<String>)> = None;

    let final_status = loop {
        let event: AgentEvent = tokio::select! {
            biased;
            changed = cancel_rx.changed(), if !interrupted => {
                let _ = changed;
                interrupted = true;
                interrupt_deadline = Some(
                    tokio::time::Instant::now() + std::time::Duration::from_secs(3),
                );
                continue;
            }
            _ = tokio::time::sleep_until(
                interrupt_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if interrupt_deadline.is_some() => AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: None,
                // Engine synthesized it because the user stopped the run.
                reason: Some(DoneReason::UserRequested),
            },
            _ = live_heartbeat.tick() => {
                inner.touch_session(&chat_id);
                continue;
            }
            // Idle reaper (komet SESSION_IDLE_MS): a parked persistent session
            // nobody returned to in 30 minutes releases its child. The turn
            // was finalized at Done, so this end is clean — no aborted stamp.
            _ = tokio::time::sleep_until(
                idle_since.map(|at| at + SESSION_IDLE).unwrap_or_else(tokio::time::Instant::now)
            ), if idle_since.is_some() => {
                tracing::info!(chat = %chat_id, "reaping idle persistent session");
                if let Some(token) = lock(&inner.runs)
                    .get(&chat_id)
                    .filter(|h| h.run_id == run_id)
                    .map(|h| h.interrupt_token.clone())
                {
                    token.cancel();
                }
                break SessionStatus::Idle;
            }
            Some(event) = engine_rx.recv() => event,
            next = stream.next() => match next {
                Some(Ok(event)) => event,
                // A stream error while PARKED is a post-turn child death —
                // the turn was already finalized, so the run ends clean
                // instead of stamping a completed session Errored.
                Some(Err(err)) if idle_since.is_some() => {
                    tracing::warn!(chat = %chat_id, error = %err, "parked session child died; ending clean");
                    break SessionStatus::Idle;
                }
                Some(Err(err)) => AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(err.to_string()),
                    session_id: None,
                    reason: None,
                },
                None if interrupted => AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                    reason: Some(DoneReason::UserRequested),
                },
                // Stream end while PARKED idle: a per-turn adapter closing
                // after its final Done — a clean end, not a crash (the turn
                // was already finalized). Persistent adapters keep the
                // stream open and never hit this.
                None if idle_since.is_some() => break SessionStatus::Idle,
                None => AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some("harness stream ended without Done".into()),
                    session_id: None,
                    reason: None,
                },
            },
            _ = tokio::time::sleep_until(flush_at), if dirty => {
                // Coalesced STREAM_COMMIT_MS tick: one doc commit per window.
                if let Err(err) = sync_segment(
                    doc_ref, &mut writer, &entry_id, &device_id, segment_started, &folded,
                ) {
                    tracing::warn!(chat = %chat_id, error = %err, "segment sync failed");
                }
                dirty = false;
                continue;
            }
            _ = tokio::time::sleep_until(
                progress_flush_at.unwrap_or_else(tokio::time::Instant::now)
            ), if progress_flush_at.is_some() => {
                // Coalesced live-output tick: broadcast, nothing else. Not
                // stream activity — it must not push the quiesce window.
                flush_tool_progress(
                    &inner, &chat_id, &mut progress, &mut progress_flush_at,
                );
                continue;
            }
            // Turn-quiesce watchdog (see the knob above). Armed only when the
            // fold says nothing is in flight: an unresolved tool part is a
            // command still running (legitimately silent for minutes — the
            // rejected stall-timeout case), an unresolved input part is a
            // question awaiting the user. The live-plan chip is exempt from
            // the tool check: it is a singleton that never resolves. An EMPTY
            // fold still arms — a Steered boundary that no output ever
            // follows is one of the wedge shapes — it just parks without
            // writing a segment (an empty finalize would leave a stub entry).
            _ = tokio::time::sleep_until({
                let mut window = quiesce_after.unwrap_or_default();
                if self_continued_turn && let Some(short) = self_quiesce_after {
                    window = window.min(short);
                }
                last_stream_activity + window
            }), if quiesce_after.is_some()
                && idle_since.is_none()
                && !interrupted
                && steerable
                && !folded.iter().any(|p| match p {
                    MessagePart::Tool { id, resolved: false, .. } => {
                        id != komet_proto::LIVE_PLAN_TOOL_ID
                    }
                    MessagePart::Input { resolved: false, .. } => true,
                    _ => false,
                }) =>
            {
                tracing::warn!(
                    chat = %chat_id,
                    quiet_ms = quiesce_after.unwrap_or_default().as_millis() as u64,
                    "turn quiesced: stream silent after completed output with no \
                     turn-end; parking (suspected missing harness Done)"
                );
                if !folded.is_empty() || writer.is_some() {
                    if let Err(err) = finish_segment(
                        doc_ref,
                        writer.take(),
                        &entry_id,
                        &device_id,
                        segment_started,
                        &folded,
                        MessageStatus::Complete,
                    ) {
                        tracing::warn!(chat = %chat_id, error = %err, "quiesce segment finish failed");
                    }
                    inner.note_message(&chat_id, &folded_text(&folded));
                }
                folded.clear();
                dirty = false;
                entry_id = new_id();
                segment_started = now_ms();
                idle_since = Some(tokio::time::Instant::now());
                self_continued_turn = false;
                inner.set_status(&chat_id, SessionStatus::Idle, false);
                continue;
            }
        };

        // Any stream activity proves the run is alive — keep the session's
        // freshness inside the UI's 45s staleness window (throttled), and
        // push the quiesce watchdog's window out.
        inner.touch_session(&chat_id);
        last_stream_activity = tokio::time::Instant::now();
        if let AgentEvent::Error {
            message,
            kind,
            detail,
            ..
        } = &event
        {
            last_error = Some((message.clone(), *kind, detail.clone()));
        }
        // The engine's input bridge is the sole authority on input requests:
        // it mints the id and parks the resolver BEFORE emitting the event,
        // so a legitimate id is always pending here. A harness emitting its
        // own copy (a different id no resolver knows) would fold an
        // unanswerable twin chip into the doc — and answering the twin would
        // never resume the run. Dropped BEFORE the parked gate below: letting
        // it un-park the session and then dropping it would disarm the idle
        // reaper with no turn running (a leaked child no reap ever ends).
        if let AgentEvent::InputRequested { request_id, .. } = &event {
            let pending = lock(&inner.runs)
                .get(&chat_id)
                .map(|h| h.pending_inputs.clone());
            let known = pending.is_some_and(|p| lock(&p).contains_key(request_id));
            if !known {
                tracing::warn!(
                    chat = %chat_id,
                    request = %request_id,
                    "dropping harness-emitted InputRequested (unknown id; \
                     the engine input bridge owns this lifecycle)"
                );
                continue;
            }
        }
        if let AgentEvent::PermissionRequested { request_id, .. } = &event {
            let pending = lock(&inner.runs)
                .get(&chat_id)
                .map(|h| h.pending_permissions.clone());
            let known = pending.is_some_and(|p| lock(&p).contains_key(request_id));
            if !known {
                tracing::warn!(
                    chat = %chat_id,
                    request = %request_id,
                    "dropping harness-emitted PermissionRequested (unknown id; \
                     the engine permission bridge owns this lifecycle)"
                );
                continue;
            }
        }
        // PARKED: a steer boundary, a terminal Done, or SELF-CONTINUED OUTPUT
        // re-opens the session; everything else stays gated. The ACP child
        // keeps forwarding `session/update` frames after a turn completes,
        // and they split two ways:
        //
        // - Post-turn NOISE — late tool_call_updates for commands folded in a
        //   prior segment, command refreshes, reasoning heartbeats. Treating
        //   those as "the next turn" re-armed Working with no Done ever
        //   coming (the eternally-running session bug) and folded orphan
        //   parts into a phantom segment. Still dropped.
        // - SELF-CONTINUED WORK — Claude Code re-invokes itself when a
        //   background task finishes (turns no prompt started) and streams
        //   real output for them. Dropping those LOST transcript content
        //   (2026-08-12: "Build finished successfully…" streamed by the
        //   agent, absent from the doc). Fresh text or a genuinely new tool
        //   call resumes the session: new segment, Working, and the turn
        //   settles again via Done — or via the quiesce watchdog, which is
        //   what makes this resume safe where the naive version was not.
        //
        // The RESUME_GATE separates the two by arrival time: a finished
        // turn's tail flush lands within milliseconds of its Done, while a
        // self-continued turn starts a whole new agent round trip (seconds
        // at minimum, minutes in the incident). Inside the gate everything
        // non-boundary stays inert, exactly as before.
        const RESUME_GATE: std::time::Duration = std::time::Duration::from_secs(1);
        if idle_since.is_some() {
            let self_continued = idle_since
                .is_some_and(|parked_at| parked_at.elapsed() >= RESUME_GATE)
                && (matches!(
                    &event,
                    AgentEvent::TextDelta { text } if !text.is_empty()
                ) || matches!(
                    &event,
                    AgentEvent::ToolCall { id, .. }
                        if id == komet_proto::LIVE_PLAN_TOOL_ID || !seen_tools.contains(id)
                ));
            if self_continued {
                tracing::info!(
                    chat = %chat_id,
                    "parked session resumed by self-continued agent output"
                );
                idle_since = None;
                self_continued_turn = true;
                // The park cleared the fold; rotate to a fresh entry and
                // fall through — this event is the new segment's first part.
                entry_id = new_id();
                segment_started = now_ms();
                inner.set_status(&chat_id, SessionStatus::Working, true);
            } else {
                match &event {
                    AgentEvent::Steered { .. } => {
                        idle_since = None;
                        inner.set_status(&chat_id, SessionStatus::Working, true);
                    }
                    AgentEvent::Done { .. } => {
                        idle_since = None;
                    }
                    // A question with NO turn behind it (post-turn permission
                    // noise): answer it empty right here. Un-parking into
                    // AwaitingInput would disarm the idle reaper with no Done
                    // ever coming — stranded status, leaked warm child.
                    AgentEvent::InputRequested { request_id, .. } => {
                        let pending_input = lock(&inner.runs)
                            .get(&chat_id)
                            .and_then(|h| lock(&h.pending_inputs).remove(request_id));
                        if let Some(pending_input) = pending_input {
                            let _ = pending_input.resolver.send(Vec::new());
                        }
                        tracing::debug!(chat = %chat_id, "parked session: post-turn input request auto-declined");
                        continue;
                    }
                    // A stale answer settling after its turn already closed:
                    // nothing is running — stay parked.
                    AgentEvent::InputResolved { .. } => continue,
                    // A permission request with NO turn behind it: deny it right here.
                    AgentEvent::PermissionRequested { request_id, .. } => {
                        let resolver = lock(&inner.runs)
                            .get(&chat_id)
                            .and_then(|h| lock(&h.pending_permissions).remove(request_id));
                        if let Some(tx) = resolver {
                            let _ = tx.send(komet_proto::PermissionChoice::Deny);
                        }
                        tracing::debug!(chat = %chat_id, "parked session: post-turn permission request auto-denied");
                        continue;
                    }
                    AgentEvent::PermissionResolved { .. } => continue,
                    // A compaction that fires between two turns is a durable
                    // FACT, not a turn: journal it and give it its own `System`
                    // entry, but stay PARKED — un-parking into Working would
                    // arm the row with no Done behind it (the wedge this gate
                    // exists to prevent). The UI reads the liveliness off the
                    // part's own `inProgress` status.
                    AgentEvent::ContextCompaction { .. } => {
                        inner.publish(&chat_id, &event);
                        if let Some(part_id) = route_compaction(
                            doc_ref,
                            &mut folded,
                            &mut stray_compactions,
                            false,
                            &event,
                            &device_id,
                            inner.compaction_summary_policy(),
                        ) {
                            pending_tokens_after = Some(part_id);
                        }
                        continue;
                    }
                    _ => continue,
                }
            }
        }
        // Live tool output: buffered and broadcast on the coalesced tick
        // above. It is NOT folded, NOT journaled, and never marks the segment
        // dirty — the doc's record of a tool's output stays the one result.
        if let AgentEvent::ToolProgress { id, text, append } = &event {
            progress.push(id, text, *append);
            if progress_flush_at.is_none() {
                progress_flush_at = Some(tokio::time::Instant::now() + TOOL_PROGRESS_FLUSH);
            }
            continue;
        }
        // Anything durable flushes the pending burst first, so a chip's live
        // stream can never arrive after the result that closed it.
        if !progress.is_empty() {
            flush_tool_progress(&inner, &chat_id, &mut progress, &mut progress_flush_at);
        }

        // Empty reasoning deltas are PURE heartbeats: redacted thinking and
        // tool-input-generation windows stream them with no text. They fold
        // to nothing, so journaling/publishing them is only noise (hundreds
        // per long turn observed) — the touch above already did their job.
        if matches!(&event, AgentEvent::ReasoningDelta { text } if text.is_empty()) {
            continue;
        }

        // Stale tool echoes: a ToolCall/ToolResult naming an id folded in a
        // PRIOR segment (the fold reset at a steer or park since) belongs to
        // a chip that already rendered in its own entry. Folding the echo
        // would splice a phantom chip into the middle of the current
        // segment's streaming text (the mid-word transcript splits). Dropped;
        // same-segment refreshes still land in place.
        let in_segment = |folded: &[MessagePart], id: &str| {
            folded
                .iter()
                .any(|p| matches!(p, MessagePart::Tool { id: pid, .. } if pid == id))
        };
        match &event {
            // The live plan chip is a deliberate singleton (every update
            // reuses `LIVE_PLAN_TOOL_ID` so the fold refreshes in place):
            // treating its reappearance after a park/steer reset as a stale
            // echo dropped the todo list for the rest of the run — from the
            // first boundary on, plans never rendered again.
            AgentEvent::ToolCall { id, .. } if id == komet_proto::LIVE_PLAN_TOOL_ID => {}
            AgentEvent::ToolResult { id, .. } if id == komet_proto::LIVE_PLAN_TOOL_ID => {}
            AgentEvent::ToolCall { id, .. } => {
                if !in_segment(&folded, id) && seen_tools.contains(id) {
                    continue;
                }
                seen_tools.insert(id.clone());
            }
            AgentEvent::ToolResult { id, .. }
                if !in_segment(&folded, id) && seen_tools.contains(id) =>
            {
                continue;
            }
            _ => {}
        }

        // Startup-crash retry: a run that dies before ever starting (errored
        // Done, no SessionStarted, nothing streamed) means the AGENT CHILD
        // failed to come up — not that the injected resume id was bad. Since
        // the ACP conversion (2026-08-08) a stale id is handled inside the
        // harness (`session/load` falls back to `session/new`), so the old
        // guess here — tombstone the id, retry fresh — fired only on child
        // startup failures and permanently severed GOOD conversations (user
        // incident 2026-08-13). The id stays; retry ONCE against the same
        // user entry, resume and all, in case the crash was transient. A
        // helper that is down hard fails the retry too and surfaces its
        // crash text (the harness now appends exit status + stderr).
        if resume_state.resume_injected
            && !resume_state.startup_retry
            && !saw_session_started
            && folded.is_empty()
            && !interrupted
            && matches!(
                &event,
                AgentEvent::Done {
                    status: DoneStatus::Errored,
                    ..
                }
            )
            && let Some(retry) = retry_request.take()
        {
            tracing::warn!(
                chat = %chat_id,
                "run died before session start; retrying once (resume kept)"
            );
            inner.remove_run(&chat_id, &run_id);
            let engine = SessionsEngine {
                inner: inner.clone(),
            };
            let chat = chat_id.clone();
            let message_id = resume_state.user_message_id.clone();
            let switched = resume_state.switched;
            tokio::spawn(async move {
                // The user entry write inside dispatch is idempotent by
                // message id; `startup_retry` makes this attempt final, and
                // `switched` keeps the first attempt's provider-switch flag so
                // the environment block is still injected on the retry.
                if let Err(err) = engine
                    .dispatch_with(&chat, harness_id, retry, Some(message_id), true, switched)
                    .await
                {
                    tracing::error!(chat = %chat, error = %err, "startup-crash retry dispatch failed");
                    // No run is coming: publish a visible terminal failure
                    // (Error + RunOutcome + Done) instead of only flipping the
                    // status, which would leave the turn unexplained.
                    let message = err.to_string();
                    engine.inner.publish(
                        &chat,
                        &AgentEvent::Error {
                            message: message.clone(),
                            kind: ErrorKind::Unknown,
                            detail: None,
                            retryable: false,
                        },
                    );
                    engine.inner.publish(
                        &chat,
                        &explicit_run_outcome(DoneStatus::Errored, RunCause::Process, &message),
                    );
                    engine.inner.publish(
                        &chat,
                        &AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(message),
                            session_id: None,
                            reason: None,
                        },
                    );
                    engine
                        .inner
                        .set_status(&chat, SessionStatus::Errored, false);
                }
            });
            return;
        }

        // A steer boundary splits the assistant entry exactly where the fold resets.
        if let AgentEvent::Steered {
            next_assistant_message_id,
            ..
        } = &event
        {
            inner.publish(&chat_id, &event);
            // A steer boundary means a real prompt owns the turn again — its
            // Done will come; the short self-continued window stands down.
            self_continued_turn = false;
            if let Err(err) = finish_segment(
                doc_ref,
                writer.take(),
                &entry_id,
                &device_id,
                segment_started,
                &folded,
                MessageStatus::Complete,
            ) {
                tracing::warn!(chat = %chat_id, error = %err, "segment finish failed");
            }
            inner.note_message(&chat_id, &folded_text(&folded));
            folded.clear();
            dirty = false;
            entry_id = next_assistant_message_id.clone().unwrap_or_else(new_id);
            segment_started = now_ms();
            // The elapsed timer is per user message, not per child process: a
            // steer boundary restarts it (matches the parked-resume path and
            // the composer's optimistic overlay, which already reads 0:00).
            inner.set_status(&chat_id, SessionStatus::Working, true);
            // The boundary confirms delivery of the oldest accepted steer —
            // retire its at-least-once ledger entry.
            if let Some(h) = lock(&inner.runs)
                .get(&chat_id)
                .filter(|h| h.run_id == run_id)
            {
                lock(&h.routed_steers).pop_front();
            }
            continue;
        }

        match &event {
            AgentEvent::SessionStarted {
                harness: started_harness,
                session_id,
                cwd,
                ..
            } => {
                saw_session_started = true;
                // The event's own cwd (where the harness actually created the
                // session) scopes the stored id, not the request's.
                inner.remember_harness_session(&chat_id, session_id, cwd, *started_harness);
                if !session_id.is_empty()
                    && let Err(error) = doc.set_provider_session(
                        started_harness.as_str(),
                        &ProviderSessionMark {
                            session_id: session_id.clone(),
                            cwd: cwd.clone(),
                            seen: Some(resume_state.user_message_id.clone()),
                        },
                    )
                {
                    tracing::warn!(
                        chat = %chat_id,
                        provider = %started_harness.as_str(),
                        error = %error,
                        "failed to persist provider session mark"
                    );
                }
                // The replacement provider session has started: the durable
                // compaction reset has done its job — later turns resume
                // normally. Cleared HERE (not at dispatch) so a failed first
                // launch keeps every retry on the fresh-context path.
                if doc.compact_reset_pending()
                    && let Err(error) = doc.set_compact_reset_pending(false)
                {
                    tracing::warn!(
                        chat = %chat_id,
                        error = %error,
                        "failed to clear compaction reset marker"
                    );
                }
            }
            AgentEvent::Done {
                session_id: Some(session_id),
                status,
                error,
                ..
            } => {
                // OpenCode can report a successful ACP stop with no wire
                // output.  The harness converts that into the retryable
                // "empty turn" error; do not persist the same poisoned
                // session or every later command will fail identically.
                let poisoned_empty_turn = *status == DoneStatus::Errored
                    && error
                        .as_deref()
                        .is_some_and(|message| message.contains("returned an empty turn"));
                if poisoned_empty_turn {
                    inner.invalidate_harness_session(&chat_id);
                } else {
                    inner.remember_harness_session(&chat_id, session_id, &run_cwd, harness_id);
                }
            }
            AgentEvent::InputRequested { .. } => {
                // Known-id guaranteed: the unknown-id twin was dropped above,
                // before the parked gate.
                inner.set_status(&chat_id, SessionStatus::AwaitingInput, false);
            }
            AgentEvent::InputResolved { .. } => {
                inner.set_status(&chat_id, SessionStatus::Working, false);
            }
            _ => {}
        }

        // Terminal metadata goes out BEFORE Done (the journal's completion
        // invariant is "last event is Done") and is folded now, so the Done's
        // own error fallback sees the enriched chip and dedupes against it.
        if let AgentEvent::Done {
            status,
            error,
            reason,
            ..
        } = &event
            && *status != DoneStatus::Completed
        {
            let outcome = terminal_outcome(*status, error.as_deref(), *reason, last_error.as_ref());
            inner.publish(&chat_id, &outcome);
            let summary_policy = inner.compaction_summary_policy();
            fold_event_into_parts_with(&mut folded, &outcome, summary_policy);
        }

        // Live subagent counters FIRST: a viewer that snapshots a feed when it
        // receives this frame must see what this frame says, not what preceded
        // it.
        let feed_hits = touched_feeds(&event);
        inner.subagent_feeds.record(&chat_id, &feed_hits, now_ms());

        let journal_sequence = inner.publish(&chat_id, &event);
        if matches!(&event, AgentEvent::Done { .. }) {
            let origin = lock(&inner.automation_origins).remove(&chat_id);
            lock(&inner.automation_composio_tools).remove(&chat_id);
            if journal_sequence > 0
                && matches!(
                    &event,
                    AgentEvent::Done {
                        status: DoneStatus::Completed,
                        ..
                    }
                )
                && let Some(listener) = inner.session_completed_listener.get()
            {
                listener(&chat_id, journal_sequence, origin);
            }
        }

        // Then the trailer's phase: a viewer that receives this frame sees the
        // phase the event it just folded put the run in. Broadcast-only — see
        // [`phase_change`] and [`AgentEvent::RunPhase`].
        if let Some(next) = phase_change(&event, run_phase) {
            run_phase = Some(next);
            inner.broadcast_ephemeral(&chat_id, AgentEvent::RunPhase { phase: next });
        } else if matches!(&event, AgentEvent::Done { .. }) {
            run_phase = None;
        }

        // Defensive rule from komet: a mid-run SessionStarted re-emission (Claude SDK
        // background re-invocations) must not wipe the segment being written.
        let skip_fold = matches!(&event, AgentEvent::SessionStarted { .. }) && !folded.is_empty();
        if !skip_fold {
            let summary_policy = inner.compaction_summary_policy();
            let has_segment = !folded.is_empty() || writer.is_some();
            let pending = if matches!(&event, AgentEvent::ContextCompaction { .. }) {
                route_compaction(
                    doc_ref,
                    &mut folded,
                    &mut stray_compactions,
                    has_segment,
                    &event,
                    &device_id,
                    summary_policy,
                )
            } else {
                fold_event_into_parts_with(&mut folded, &event, summary_policy);
                None
            };
            if pending.is_some() {
                pending_tokens_after = pending;
            }
            // full-output sidecar PARKED (2026-08-10, product call): the fold's
            // summary/stats ARE the doc's whole record — no refs stamped, no
            // uploads. Full outputs survive only in the host's local run
            // journal. To reintroduce: `komet_doc::sidecar_payload(&event)`
            // → `apply_sidecar_refs` → `doc_host.upload_tool_sidecar`, all
            // still in place and tested.
        }

        // The spawn chip's ONE terminal write, and the only moment this run
        // touches the doc for a subagent's numbers: the fold has already
        // settled the chip's lifecycle for this event, so stamping after it
        // means the status and its numbers land in the same coalesced commit.
        for (parent, hit) in &feed_hits {
            let FeedHit::Status(status) = *hit else {
                continue;
            };
            if status == SubagentStatus::Running {
                continue;
            }
            if let Some(feed) = inner.subagent_feeds.get(&chat_id, parent) {
                stamp_subagent_terminal(&mut folded, parent, feed, now_ms());
            }
        }

        if let AgentEvent::ContextWindow { stats } = &event
            && stats.source == ContextUsageSource::Native
            && stats.used() > 0
        {
            // The boundary frame rarely carries the post-compaction count; the
            // next native window reading IS that number. A parked session never
            // gets here (its usage frames are post-turn noise that can predate
            // the boundary) and an approximate/estimated reading is a guess, so
            // both leave the count unknown: the line draws no arrow rather than
            // a wrong one.
            fill_compaction_tokens_after(
                &mut folded,
                &mut pending_tokens_after,
                doc_ref,
                stats.used(),
            );
        }

        if let AgentEvent::Done { status, .. } = &event {
            // A question still pending at turn end can never be legitimately
            // answered (its turn is over): drain the resolvers NOW, or a late
            // `respond_input` finds one, emits InputResolved, and un-parks
            // the session into Working with no turn behind it — stranded
            // Working, timer forever, reaper disarmed. Empty answers unblock
            // the harness-side bridge like an interrupt does.
            let pending = lock(&inner.runs)
                .get(&chat_id)
                .filter(|h| h.run_id == run_id)
                .map(|h| h.pending_inputs.clone());
            if let Some(pending) = pending {
                for (_, pending_input) in lock(&pending).drain() {
                    let _ = pending_input.resolver.send(Vec::new());
                }
            }
            // Mirror of the input drain above, for the same reason: a
            // permission still pending at turn end can never be legitimately
            // answered. Draining the resolver here (not just the doc-part
            // force-resolve below) closes the underlying oneshot too, so a
            // `respond_permission` racing this Done can't find a live
            // resolver for a run that's already gone.
            let pending_perms = lock(&inner.runs)
                .get(&chat_id)
                .filter(|h| h.run_id == run_id)
                .map(|h| h.pending_permissions.clone());
            if let Some(pending_perms) = pending_perms {
                for (request_id, tx) in lock(&pending_perms).drain() {
                    let _ = tx.send(komet_proto::PermissionChoice::Deny);
                    inner.publish(
                        &chat_id,
                        &AgentEvent::PermissionResolved {
                            request_id,
                            choice: komet_proto::PermissionChoice::Deny,
                        },
                    );
                }
            }
            let message_status = match status {
                DoneStatus::Interrupted => MessageStatus::Aborted,
                DoneStatus::Completed | DoneStatus::Errored => MessageStatus::Complete,
            };
            // No dangling chips: a run that ends for ANY reason (completed,
            // errored, interrupted) terminally resolves its input AND
            // permission parts — neither must outlive the run that asked it
            // (its resolver died with the run; an answer could never land).
            // Permission force-resolves to Deny (mirrors the synthetic
            // `PermissionResolved` just published above, and the deny-wins-
            // on-conflict rule in `fold_event_into_parts`): an agent that's
            // gone can't act on a belated Allow, so Deny is the only decision
            // that can't misrepresent what happened.
            for part in folded.iter_mut() {
                match part {
                    MessagePart::Input { resolved, .. } => *resolved = true,
                    MessagePart::Permission {
                        resolved, decision, ..
                    } => {
                        *resolved = true;
                        if decision.is_none() {
                            *decision = Some(komet_proto::PermissionChoice::Deny);
                        }
                    }
                    _ => {}
                }
            }
            // A Done landing on a PARKED session with nothing streamed (the
            // idle reaper's or an interrupt's own teardown) has no entry to
            // finalize — writing one would leave an empty aborted stub.
            let nothing_streamed = writer.is_none() && folded.is_empty();
            if !nothing_streamed {
                if let Err(err) = finish_segment(
                    doc_ref,
                    writer.take(),
                    &entry_id,
                    &device_id,
                    segment_started,
                    &folded,
                    message_status,
                ) {
                    tracing::warn!(chat = %chat_id, error = %err, "final segment finish failed");
                }
                inner.note_message(&chat_id, &folded_text(&folded));
            }
            if let Some(mut mark) = doc.provider_session(harness_id.as_str())
                && let Ok(entries) = doc.read_entries()
                && let Some(last) = entries.last()
            {
                mark.seen = Some(last.id.clone());
                if let Err(error) = doc.set_provider_session(harness_id.as_str(), &mark) {
                    tracing::warn!(
                        chat = %chat_id,
                        provider = %harness_id.as_str(),
                        error = %error,
                        "failed to update provider transcript watermark"
                    );
                }
            }
            if *status == DoneStatus::Completed {
                // A cleanly completed turn resets the auto-resume revival
                // budget: only consecutive crash-revive-crash cycles spend it.
                inner.journal.clear_resume_attempts(&chat_id);
            }
            // Exchange completed on an untitled chat → name it (fire-and-forget;
            // interrupted/errored turns never trigger naming).
            if *status == DoneStatus::Completed
                && let Some(titles) = inner.titles.get()
            {
                titles.maybe_generate(&chat_id, harness_id, &user_prompt, &run_cwd);
            }
            // PERSISTENT SESSION: a cleanly completed turn on a steerable
            // harness PARKS instead of ending — child + mailbox stay warm for
            // the next routed dispatch; per-turn state resets for it.
            if *status == DoneStatus::Completed && steerable && !interrupted {
                folded.clear();
                dirty = false;
                entry_id = new_id();
                segment_started = now_ms();
                // Resume-retry is strictly a first-turn concern.
                saw_session_started = true;
                idle_since = Some(tokio::time::Instant::now());
                self_continued_turn = false;
                inner.set_status(&chat_id, SessionStatus::Idle, false);
                continue;
            }
            break match status {
                DoneStatus::Errored => SessionStatus::Errored,
                _ => SessionStatus::Idle,
            };
        }

        if !folded.is_empty() && !dirty {
            dirty = true;
            flush_at =
                tokio::time::Instant::now() + std::time::Duration::from_millis(STREAM_COMMIT_MS);
        }
    };

    // Claim any accepted-but-unconfirmed steers BEFORE the handle goes away:
    // a routed send that raced this exit either finds its entry gone (we own
    // it — re-dispatched below) or reclaims it and starts a fresh run itself.
    let orphans: Vec<RoutedSteer> = lock(&inner.runs)
        .get(&chat_id)
        .filter(|h| h.run_id == run_id)
        .map(|h| std::mem::take(&mut *lock(&h.routed_steers)).into())
        .unwrap_or_default();
    // The run truly ended (a parked session `continue`d above): any spawn chip
    // still `running` can never settle now. Mark it failed without inventing
    // terminal numbers — same rule as the boot recovery sweep.
    if let Err(err) = doc.fail_running_subagents(&device_id) {
        tracing::warn!(chat = %chat_id, error = %err, "subagent end-of-run sweep failed");
    }
    inner.remove_run(&chat_id, &run_id);
    inner.set_status(&chat_id, final_status, false);
    if !interrupted && !orphans.is_empty() {
        // The dying run accepted these into its mailbox but never confirmed a
        // Steered boundary (idle-reaper race, a mid-turn error discarding
        // queued boundary steers, a parked child death). Their user entries
        // are already in the transcript — a message that shows as sent must
        // never silently not run. Re-dispatch each as a fresh turn
        // (write_user_message dedupes by id; resume is engine-injected).
        let engine = SessionsEngine {
            inner: inner.clone(),
        };
        let chat = chat_id.clone();
        tokio::spawn(async move {
            for steer in orphans {
                let Some(mut request) = engine.last_request(&chat) else {
                    tracing::warn!(chat = %chat, "orphaned steer lost: no run config to re-dispatch");
                    break;
                };
                request.prompt = steer.prompt.clone();
                request.resume = None;
                request.attachments = Vec::new();
                tracing::info!(chat = %chat, "re-dispatching steer orphaned by a dying run");
                if let Err(err) = engine
                    .dispatch(&chat, harness_id, request, Some(steer.message_id.clone()))
                    .await
                {
                    tracing::warn!(chat = %chat, error = %err, "orphaned steer re-dispatch failed");
                    let message = err.to_string();
                    engine.inner.publish(
                        &chat,
                        &AgentEvent::Error {
                            message: message.clone(),
                            kind: ErrorKind::Unknown,
                            detail: None,
                            retryable: false,
                        },
                    );
                    engine.inner.publish(
                        &chat,
                        &explicit_run_outcome(DoneStatus::Errored, RunCause::Process, &message),
                    );
                    engine.inner.publish(
                        &chat,
                        &AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(message),
                            session_id: None,
                            reason: None,
                        },
                    );
                    engine
                        .inner
                        .set_status(&chat, SessionStatus::Errored, false);
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use komet_proto::{ContextUsageSource, ContextUsageStats, ToolCall};

    #[test]
    fn qoder_gets_a_longer_turn_quiesce_window() {
        // Qoder's CLI can run 12+ minutes of tool loops with no ACP traffic;
        // the generic 120s window parked it repeatedly mid-run (2026-10-30).
        assert_eq!(
            default_turn_quiesce(HarnessId::Qoder),
            std::time::Duration::from_secs(20 * 60)
        );
        assert_eq!(
            default_turn_quiesce(HarnessId::ClaudeCode),
            std::time::Duration::from_secs(120)
        );
    }

    #[test]
    fn user_stop_and_engine_restart_are_different_causes() {
        let stopped = terminal_outcome(
            DoneStatus::Interrupted,
            None,
            Some(DoneReason::UserRequested),
            None,
        );
        assert!(matches!(
            stopped,
            AgentEvent::RunOutcome {
                result: DoneStatus::Interrupted,
                cause: RunCause::Cancelled,
                ..
            }
        ));

        let last = (
            "401".to_string(),
            ErrorKind::Auth,
            Some("stderr".to_string()),
        );
        let stopped_with_error = terminal_outcome(
            DoneStatus::Interrupted,
            None,
            Some(DoneReason::UserRequested),
            Some(&last),
        );
        assert!(matches!(
            stopped_with_error,
            AgentEvent::RunOutcome {
                cause: RunCause::Cancelled,
                message: None,
                detail: None,
                exit_code: None,
                ..
            }
        ));

        let restarted = terminal_outcome(
            DoneStatus::Interrupted,
            Some("Run interrupted by engine restart"),
            Some(DoneReason::EngineRestart),
            Some(&last),
        );
        assert!(matches!(
            restarted,
            AgentEvent::RunOutcome {
                result: DoneStatus::Interrupted,
                cause: RunCause::EngineRestart,
                ..
            }
        ));
    }

    #[test]
    fn typed_error_wins_over_keyword_guessing() {
        let last = ("boom".to_string(), ErrorKind::Auth, Some("401".to_string()));
        let outcome = terminal_outcome(DoneStatus::Errored, Some("boom"), None, Some(&last));
        assert!(matches!(
            outcome,
            AgentEvent::RunOutcome {
                cause: RunCause::Auth,
                detail: Some(detail),
                ..
            } if detail == "401"
        ));
    }

    #[test]
    fn generic_done_text_keeps_the_runs_typed_error() {
        let last = ("boom".to_string(), ErrorKind::Auth, Some("401".to_string()));
        let outcome = terminal_outcome(DoneStatus::Errored, Some("run failed"), None, Some(&last));
        assert!(matches!(
            outcome,
            AgentEvent::RunOutcome {
                cause: RunCause::Auth,
                detail: Some(detail),
                ..
            } if detail == "401"
        ));
    }

    #[test]
    fn newer_classifiable_done_text_is_not_masked_by_an_old_typed_error() {
        let last = ("boom".to_string(), ErrorKind::Auth, Some("401".to_string()));
        let outcome = terminal_outcome(
            DoneStatus::Errored,
            Some("network unreachable"),
            None,
            Some(&last),
        );
        assert!(matches!(
            outcome,
            AgentEvent::RunOutcome {
                cause: RunCause::Network,
                detail: None,
                ..
            }
        ));
    }
    #[test]
    fn child_exit_is_a_crash_and_carries_the_exit_code() {
        let outcome = terminal_outcome(
            DoneStatus::Errored,
            Some("agent process exited with code 137 after a signal"),
            Some(DoneReason::ChildExit),
            None,
        );
        assert!(matches!(
            outcome,
            AgentEvent::RunOutcome {
                cause: RunCause::Crash,
                exit_code: Some(137),
                ..
            }
        ));
    }

    #[test]
    fn stall_and_missing_terminator_are_not_generic() {
        assert_eq!(
            run_cause(
                DoneStatus::Errored,
                Some("prompt stalled"),
                Some(DoneReason::PromptStall),
                None,
            ),
            RunCause::Timeout
        );
        assert_eq!(
            run_cause(
                DoneStatus::Errored,
                Some("stream ended without Done"),
                None,
                None,
            ),
            RunCause::Protocol
        );
    }
    #[test]
    fn secret_answers_are_redacted_only_in_the_persisted_copy() {
        let answers = vec![
            UserInputAnswer {
                question_id: "token".into(),
                labels: vec!["ghp_x".into()],
                free_text: Some("ghp_x".into()),
            },
            UserInputAnswer {
                question_id: "env".into(),
                labels: vec!["prod".into()],
                free_text: None,
            },
            UserInputAnswer {
                question_id: "token2".into(),
                labels: vec![],
                free_text: None,
            },
        ];
        let redacted = redact_secret_answers(answers.clone(), &["token".into(), "token2".into()]);
        // The harness already received `answers`; only the journal/broadcast
        // copy is redacted.
        assert_eq!(answers[0].free_text.as_deref(), Some("ghp_x"));
        assert!(redacted[0].labels.is_empty());
        assert_eq!(
            redacted[0].free_text.as_deref(),
            Some(komet_proto::WITHHELD_SECRET_ANSWER)
        );
        assert_eq!(redacted[1], answers[1], "non-secret answers travel intact");
        assert_eq!(
            redacted[2], answers[2],
            "a secret question the user skipped stays empty, not marked"
        );

        assert_eq!(redact_secret_answers(answers.clone(), &[]), answers);
    }

    #[test]
    fn tool_progress_buffer_coalesces_per_tool_and_caps_the_tail() {
        let mut buf = ToolProgressBuffer::default();
        buf.push("a", "one ", true);
        buf.push("a", "two", true);
        buf.push("b", "second tool", false);
        assert_eq!(
            buf.take(),
            vec![
                ("a".to_string(), "one two".to_string()),
                ("b".to_string(), "second tool".to_string()),
            ],
            "one frame per tool, in arrival order"
        );
        // A snapshot replaces what the same window accumulated for that tool.
        buf.push("a", "stale", true);
        buf.push("a", "fresh", false);
        assert_eq!(buf.take(), vec![("a".to_string(), "fresh".to_string())]);
        // The TAIL survives the cap, cut on a char boundary.
        buf.push("c", &"é".repeat(TOOL_PROGRESS_CAP), true);
        buf.push("c", "tail", true);
        let (id, text) = buf.take().into_iter().next().unwrap();
        assert_eq!(id, "c");
        assert!(text.len() <= TOOL_PROGRESS_CAP);
        assert!(text.ends_with("tail"));
    }

    #[tokio::test]
    async fn tool_progress_is_broadcast_but_never_journaled() {
        let (_dir, sessions) = test_engine();
        let chat = "chat-ephemeral";
        let (_replay, mut rx) = sessions.subscribe(chat, 0).unwrap();
        sessions.inner.publish(
            chat,
            &AgentEvent::ToolProgress {
                id: "call-1".into(),
                text: "compiling".into(),
                append: true,
            },
        );
        sessions.inner.publish(
            chat,
            &AgentEvent::TextDelta {
                text: "durable".into(),
            },
        );
        // Live frames reach subscribers with no durable position…
        let frame = rx.recv().await.unwrap();
        assert!(matches!(frame.event, AgentEvent::ToolProgress { .. }));
        assert_eq!(frame.seq, 0);
        // …and the journal holds only the durable event.
        assert!(matches!(
            rx.recv().await.unwrap().event,
            AgentEvent::TextDelta { .. }
        ));
        assert_eq!(
            sessions.latest_seq(chat),
            1,
            "a progress frame must never add a journal line"
        );
    }

    #[test]
    fn phase_change_names_only_what_changed() {
        // The four waits a user can be in, in the order a run actually visits
        // them, and the rule that a streamed turn yields ONE frame per change.
        assert_eq!(
            phase_change(
                &AgentEvent::SessionStarted {
                    harness: HarnessId::ClaudeCode,
                    model: "m".into(),
                    tools: vec![],
                    cwd: "/w".into(),
                    session_id: "s".into(),
                    assistant_message_id: "a".into(),
                },
                Some(RunPhase::Starting),
            ),
            Some(RunPhase::WaitingModel),
            "a harness that started is no longer a harness that is starting"
        );
        let started = Some(RunPhase::WaitingModel);
        assert_eq!(
            phase_change(&AgentEvent::TextDelta { text: "hi".into() }, started),
            Some(RunPhase::Streaming)
        );
        assert_eq!(
            phase_change(
                &AgentEvent::TextDelta {
                    text: " there".into()
                },
                Some(RunPhase::Streaming)
            ),
            None,
            "one frame per phase change, not one per token"
        );
        assert_eq!(
            phase_change(
                &AgentEvent::ReasoningDelta {
                    text: String::new()
                },
                Some(RunPhase::Streaming),
            ),
            None,
            "an empty delta changes nothing"
        );
        assert_eq!(
            phase_change(
                &AgentEvent::ToolCall {
                    id: "t1".into(),
                    call: ToolCall::ReadFile {
                        path: "/w/x".into()
                    },
                },
                Some(RunPhase::Streaming),
            ),
            Some(RunPhase::Tool)
        );
        // Nothing invents a phase for a signal the harness never sent.
        assert_eq!(
            phase_change(
                &AgentEvent::Usage {
                    input_tokens: 1,
                    cached_input_tokens: 0,
                    output_tokens: 1,
                    reasoning_tokens: 0,
                    context_limit: None,
                },
                Some(RunPhase::Starting),
            ),
            None,
            "a silent harness stays on the phase it was dispatched with"
        );
    }

    #[tokio::test]
    async fn run_phase_frames_are_broadcast_but_never_journaled() {
        let (_dir, sessions) = test_engine();
        let chat = "chat-phase";
        let (_replay, mut rx) = sessions.subscribe(chat, 0).unwrap();
        let mut phase = Some(RunPhase::Starting);
        // Exactly what `drive_run` does per harness event, in order.
        let events = [
            AgentEvent::SessionStarted {
                harness: HarnessId::ClaudeCode,
                model: "m".into(),
                tools: vec![],
                cwd: "/w".into(),
                session_id: "s".into(),
                assistant_message_id: "a".into(),
            },
            AgentEvent::TextDelta { text: "hi".into() },
            AgentEvent::TextDelta {
                text: " there".into(),
            },
            AgentEvent::ToolCall {
                id: "t1".into(),
                call: ToolCall::ReadFile {
                    path: "/w/x".into(),
                },
            },
        ];
        for event in events {
            sessions.inner.publish(chat, &event);
            if let Some(next) = phase_change(&event, phase) {
                phase = Some(next);
                sessions
                    .inner
                    .broadcast_ephemeral(chat, AgentEvent::RunPhase { phase: next });
            }
        }
        let mut seen = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let AgentEvent::RunPhase { phase } = frame.event {
                assert_eq!(frame.seq, 0, "a phase frame has no durable position");
                seen.push(phase);
            }
        }
        assert_eq!(
            seen,
            vec![RunPhase::WaitingModel, RunPhase::Streaming, RunPhase::Tool],
            "the trailer's phases, one frame per change"
        );
        assert_eq!(
            sessions.latest_seq(chat),
            4,
            "three durable events plus… exactly those four: no phase row in the journal"
        );
    }

    fn test_engine() -> (tempfile::TempDir, SessionsEngine) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path()).unwrap());
        let registry = Arc::new(HarnessRegistry::new());
        (
            dir,
            SessionsEngine::new_for_tests("dev".into(), journal, registry),
        )
    }

    #[test]
    fn resume_session_is_never_returned_to_a_different_harness_or_cwd() {
        let (_dir, sessions) = test_engine();
        lock(&sessions.inner.harness_sessions).insert(
            "chat-1".into(),
            HarnessSessionRef {
                harness: HarnessId::ClaudeCode,
                session_id: "claude-session".into(),
                cwd: "/workspace".into(),
            },
        );
        assert_eq!(
            sessions
                .inner
                .resume_for("chat-1", "/workspace", HarnessId::ClaudeCode)
                .as_deref(),
            Some("claude-session")
        );
        assert!(
            sessions
                .inner
                .resume_for("chat-1", "/workspace", HarnessId::Devin)
                .is_none()
        );
        assert!(
            sessions
                .inner
                .resume_for("chat-1", "/other", HarnessId::ClaudeCode)
                .is_none()
        );
    }

    #[test]
    fn provider_replay_includes_only_entries_after_the_seen_watermark() {
        let doc = SessionDoc::init("chat-1").unwrap();
        let message = |id: &str, role, text: &str| komet_doc::SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };
        doc.push_message(&message("user-1", MessageRole::User, "first prompt"))
            .unwrap();
        doc.push_message(&message(
            "assistant-1",
            MessageRole::Assistant,
            "first answer",
        ))
        .unwrap();
        doc.push_message(&message("user-2", MessageRole::User, "second prompt"))
            .unwrap();
        doc.push_message(&message(
            "assistant-2",
            MessageRole::Assistant,
            "second answer",
        ))
        .unwrap();
        doc.push_message(&message("user-3", MessageRole::User, "third prompt"))
            .unwrap();
        let (task_query, replay, transcript_replayed) =
            prepare_provider_prompt(&doc, true, Some("assistant-1"), "user-3", "third prompt")
                .unwrap();
        assert_eq!(task_query, "third prompt");
        assert!(transcript_replayed);
        assert!(replay.contains("second prompt"));
        assert!(replay.contains("second answer"));
        assert!(replay.contains("third prompt"));
        assert!(!replay.contains("first prompt"));
        assert!(!replay.contains("first answer"));
    }

    #[test]
    fn memory_task_query_is_not_the_replayed_provider_transcript() {
        let doc = SessionDoc::init("chat-1").unwrap();
        let message = |id: &str, role, text: &str| komet_doc::SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        };
        doc.push_message(&message("user-1", MessageRole::User, "old request"))
            .unwrap();
        doc.push_message(&message(
            "assistant-1",
            MessageRole::Assistant,
            "old answer",
        ))
        .unwrap();
        doc.push_message(&message(
            "user-2",
            MessageRole::User,
            "fix the cache invalidation bug",
        ))
        .unwrap();

        let (task_query, replayed, did_replay) =
            prepare_provider_prompt(&doc, true, None, "user-2", "fix the cache invalidation bug")
                .unwrap();

        assert!(did_replay);
        assert_eq!(task_query, "fix the cache invalidation bug");
        assert!(replayed.contains("old request"));
        assert!(replayed.contains("old answer"));
        assert!(replayed.contains("fix the cache invalidation bug"));
        assert_ne!(task_query, replayed);
    }

    #[test]
    fn dropping_mcp_permission_cleans_up_pending_request_without_interrupting() {
        let (_dir, sessions) = test_engine();
        let pending: PendingPermissionChoices = Arc::default();
        let (resolver, mut receiver) = oneshot::channel();
        let request_id = "permission-1".to_string();
        lock(&pending).insert(request_id.clone(), resolver);
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();

        drop(McpPermissionCancellation {
            pending: pending.clone(),
            engine_tx,
            sessions,
            chat_id: "chat-1".into(),
            request_id: request_id.clone(),
        });

        assert!(!lock(&pending).contains_key(&request_id));
        assert!(receiver.try_recv().is_err());
        assert!(matches!(
            engine_rx.try_recv(),
            Ok(AgentEvent::PermissionResolved {
                request_id: resolved_id,
                choice: komet_proto::PermissionChoice::Deny,
            }) if resolved_id == request_id
        ));
    }

    fn native_window(used: u64, input: u64, output: u64) -> AgentEvent {
        AgentEvent::ContextWindow {
            stats: ContextUsageStats::window(
                used,
                128_000,
                ContextUsageSource::Native,
                input,
                0,
                output,
                0,
            ),
        }
    }

    fn turn_usage(input: u64, output: u64) -> AgentEvent {
        AgentEvent::Usage {
            input_tokens: input,
            cached_input_tokens: 0,
            output_tokens: output,
            reasoning_tokens: 0,
            context_limit: Some(128_000),
        }
    }

    #[test]
    fn context_window_replaces_gauge_and_usage_does_not_accumulate() {
        let (_dir, engine) = test_engine();
        let chat = "chat-1";
        engine.set_status(chat, SessionStatus::Working, true);

        engine
            .inner
            .publish(chat, &native_window(10_000, 10_000, 500));
        let first = engine.usage_for(chat).expect("native snapshot");
        assert_eq!(first.used(), 10_000);
        assert_eq!(first.source, ContextUsageSource::Native);
        assert_eq!(
            engine
                .session_status(chat)
                .and_then(|s| s.context_usage)
                .map(|s| s.used()),
            Some(10_000),
            "WatchSessions row carries the snapshot"
        );

        engine.inner.publish(chat, &turn_usage(3_000, 100));
        let after_turn = engine.usage_for(chat).unwrap();
        assert_eq!(after_turn.used(), 10_000);
        assert_eq!(after_turn.input_tokens, 3_000);
        assert_eq!(after_turn.output_tokens, 100);
        assert_eq!(after_turn.source, ContextUsageSource::Native);

        engine
            .inner
            .publish(chat, &native_window(20_000, 19_000, 1_000));
        let second = engine.usage_for(chat).unwrap();
        assert_eq!(second.used(), 20_000);
        assert_eq!(second.input_tokens, 19_000);
        assert_eq!(
            engine
                .watch_sessions()
                .borrow()
                .iter()
                .find(|s| s.chat_id == chat)
                .and_then(|s| s.context_usage.as_ref())
                .map(|s| s.used()),
            Some(20_000),
        );
    }

    #[test]
    fn usage_events_feed_the_local_usage_index() {
        let (dir, engine) = test_engine();
        let store = Arc::new(crate::usage::UsageStore::open(&dir.path().join("store")).unwrap());
        engine.set_usage_store(store.clone());
        let chat = "chat-index";
        lock(&engine.inner.harness_sessions).insert(
            chat.into(),
            HarnessSessionRef {
                harness: HarnessId::ClaudeCode,
                session_id: "claude-session".into(),
                cwd: "/workspace".into(),
            },
        );
        engine.inner.publish(
            chat,
            &AgentEvent::SessionStarted {
                harness: HarnessId::ClaudeCode,
                model: "claude-sonnet".into(),
                tools: Vec::new(),
                cwd: "/workspace".into(),
                session_id: "claude-session".into(),
                assistant_message_id: "a".into(),
            },
        );
        engine.inner.publish(chat, &turn_usage(120, 8));

        let totals = store.totals(Utc::now() - chrono::Duration::days(1));
        let claude = totals.get(&HarnessId::ClaudeCode).expect("indexed turn");
        assert_eq!(claude.runs, 1);
        assert_eq!(claude.input_tokens, 120);
        assert_eq!(claude.output_tokens, 8);
    }

    #[test]
    fn usage_events_are_not_indexed_without_a_store() {
        let (_dir, engine) = test_engine();
        engine.inner.publish("chat-none", &turn_usage(5, 1));
        assert!(engine.usage_store().is_none());
    }

    #[test]
    fn approximate_usage_does_not_overwrite_native_window() {
        let (_dir, engine) = test_engine();
        let chat = "chat-2";
        engine.set_status(chat, SessionStatus::Working, true);
        engine.inner.publish(chat, &native_window(9_999, 9_999, 0));
        engine.inner.publish(
            chat,
            &AgentEvent::ContextWindow {
                stats: ContextUsageStats::window(
                    3_000,
                    0,
                    ContextUsageSource::Approximate,
                    3_000,
                    0,
                    40,
                    0,
                ),
            },
        );
        let stats = engine.usage_for(chat).unwrap();
        assert_eq!(stats.used(), 9_999);
        assert_eq!(stats.source, ContextUsageSource::Native);
        assert_eq!(stats.input_tokens, 9_999);
    }

    #[test]
    fn billed_prompt_overshoot_is_capped_for_every_source() {
        let (_dir, engine) = test_engine();
        let chat = "chat-overshoot";
        engine.set_status(chat, SessionStatus::Working, true);

        engine.inner.publish(
            chat,
            &AgentEvent::SessionStarted {
                harness: HarnessId::Grok,
                model: "grok-4.5".into(),
                tools: Vec::new(),
                cwd: "/tmp".into(),
                session_id: "s".into(),
                assistant_message_id: "a".into(),
            },
        );
        engine.inner.publish(
            chat,
            &AgentEvent::Usage {
                input_tokens: 3_000_000,
                cached_input_tokens: 0,
                output_tokens: 18_000,
                reasoning_tokens: 0,
                context_limit: None,
            },
        );
        let stats = engine.usage_for(chat).unwrap();
        assert_eq!(stats.context_limit, 131_072);
        assert_eq!(stats.used(), 0);
        assert_eq!(stats.input_tokens, 3_000_000);
        assert_eq!(stats.source, ContextUsageSource::Approximate);

        let chat_native = "chat-native-overshoot";
        engine.set_status(chat_native, SessionStatus::Working, true);
        engine.inner.publish(
            chat_native,
            &AgentEvent::ContextWindow {
                stats: ContextUsageStats::window(
                    3_000_000,
                    500_000,
                    ContextUsageSource::Native,
                    3_000_000,
                    0,
                    0,
                    0,
                ),
            },
        );
        let native = engine.usage_for(chat_native).unwrap();
        assert_eq!(native.used(), 500_000);
        assert_eq!(native.input_tokens, 3_000_000);
        assert_eq!(native.source, ContextUsageSource::Native);
    }

    /// Send-path sync (models-refresh T5): a catalog with a single offered
    /// model; dispatches name whatever they want.
    struct StaticCatalogHarness;

    #[async_trait::async_trait]
    impl Harness for StaticCatalogHarness {
        fn id(&self) -> HarnessId {
            HarnessId::Codex
        }
        fn display_name(&self) -> &str {
            "Static"
        }
        fn supports_steering(&self) -> bool {
            false
        }
        fn steering_mode(&self) -> komet_proto::SteeringMode {
            komet_proto::SteeringMode::StepBoundary
        }
        fn reasoning_levels(&self) -> &[komet_proto::ReasoningLevel] {
            &[]
        }
        async fn models(&self) -> Result<Vec<komet_proto::Model>, komet_harness::HarnessError> {
            Ok(vec![komet_proto::Model {
                id: "offered-1".into(),
                label: "Offered 1".into(),
                description: None,
                reasoning_levels: vec![],
                options: vec![],
            }])
        }
        async fn run(
            &self,
            _request: RunRequest,
            _controls: RunControls,
        ) -> Result<
            futures::stream::BoxStream<'static, Result<AgentEvent, komet_harness::HarnessError>>,
            komet_harness::HarnessError,
        > {
            Ok(futures::stream::empty().boxed())
        }
    }

    fn catalog_engine() -> (tempfile::TempDir, SessionsEngine) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(RunJournal::open(dir.path()).unwrap());
        let registry = Arc::new(HarnessRegistry::new());
        registry.register(Arc::new(StaticCatalogHarness));
        (
            dir,
            SessionsEngine::new_for_tests("dev".into(), journal, registry),
        )
    }

    fn catalog_probe_request(model: Option<&str>) -> RunRequest {
        RunRequest {
            prompt: "hi".into(),
            harness: None,
            model: model.map(str::to_string),
            reasoning: None,
            model_options: Default::default(),
            cwd: "/tmp".into(),
            sandbox: komet_proto::SandboxLevel::WorkspaceWrite,
            sandbox_options: None,
            auto_approve: false,
            resume: None,
            attachments: Vec::new(),
            worktree: None,
            permission_timeout_ms: None,
            use_mcp: false,
            mcp: None,
            mcp_external: Vec::new(),
        }
    }

    #[tokio::test]
    async fn dispatch_rejects_model_id_missing_from_live_catalog() {
        let (_dir, engine) = catalog_engine();
        // A model the live CLI no longer offers never dispatches: the
        // rejection names the id and points at Rescan.
        let err = engine
            .dispatch(
                "chat-stale-model",
                HarnessId::Codex,
                catalog_probe_request(Some("gone-1")),
                None,
            )
            .await
            .expect_err("model outside the live catalog must not dispatch");
        let message = err.to_string();
        assert!(
            message.contains("gone-1")
                && message.contains("not offered")
                && message.contains("Rescan"),
            "readable rescan rejection, got: {message}"
        );
        // The offered id passes the gate (it then fails on the unwired doc
        // host — proof the gate, not the plumbing, rejected the stale id).
        let err = engine
            .dispatch(
                "chat-offered-model",
                HarnessId::Codex,
                catalog_probe_request(Some("offered-1")),
                None,
            )
            .await
            .expect_err("no doc host wired in unit tests");
        assert!(
            !err.to_string().contains("not offered"),
            "offered id must pass the model gate, got: {err}"
        );
        // No model (or an empty one) always passes the gate.
        for model in [None, Some("")] {
            let err = engine
                .dispatch(
                    "chat-no-model",
                    HarnessId::Codex,
                    catalog_probe_request(model),
                    None,
                )
                .await
                .expect_err("no doc host wired in unit tests");
            assert!(
                !err.to_string().contains("not offered"),
                "model-less run must pass the model gate, got: {err}"
            );
        }
    }
}
