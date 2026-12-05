//! Codex harness: spawns the installed `codex` CLI as `codex app-server` and
//! speaks JSON-RPC 2.0 over stdio — the same interface the Codex IDE extension
//! uses. Resurrected from the pre-ACP driver and modernized.
//!
//! VERSION PIN: the app-server API is EXPERIMENTAL (`capabilities.
//! experimentalApi`); this driver is validated against codex-cli 0.146.1 —
//! revalidate the method/notification surface when bumping past it.
//!
//! - `initialize` handshake (clientInfo + `capabilities.experimentalApi`) then
//!   the `initialized` notification; unknown notification methods tolerated.
//! - `thread/start` (or `thread/resume` with a fresh-start fallback) →
//!   `SessionStarted`; `turn/start` carries the prompt, model, effort,
//!   `sandboxPolicy`, and approval policy.
//! - Notifications map to [`AgentEvent`]s: agentMessage/reasoning deltas (both
//!   `delta`/`textDelta` spellings), item lifecycles → typed ToolCall/ToolResult,
//!   `thread/tokenUsage/updated` → Usage + ContextWindow, turn/completed|failed|aborted → Done.
//! - Approvals + sandbox: legacy runs (no `sandbox_options`) are yolo mode:
//!   the wire policy is `"never"` and the sandbox is forced to
//!   `danger-full-access` — parity with the Claude adapter. An explicit
//!   `SandboxOptions.codex` table overrides both, translated 1:1. Stray
//!   `item/commandExecution/requestApproval` +
//!   `item/fileChange/requestApproval` still round-trip through
//!   [`RunControls::request_input`] as a synthesized yes/no question.
//! - Subagents are full child app-server threads (`thread/started` with
//!   `source.subAgent.thread_spawn`, `subAgentActivity` items on the parent).
//!   A registered child's notifications route through an EXPLICIT table
//!   ([`normalize::route_child_notification`]) — item lifecycles/errors become
//!   tagged [`AgentEvent::Subagent`] events, child turn bookkeeping is
//!   consumed so it can never settle the parent turn, and unknown methods
//!   fall through to the parent path (fail open, never silent loss).
//! - Steering: `turn/steer { expectedTurnId }` into the live turn; a rejected
//!   steer (the turn-completed race) is queued and delivered as the next
//!   `turn/start` on the same thread. The session is persistent across turns
//!   while the steering mailbox lives.
//! - Interrupt: cancelling [`RunControls::interrupt`] sends `turn/interrupt`,
//!   escalating to SIGTERM → SIGKILL if the child is unresponsive; the stream
//!   always ends with `Done { status: Interrupted }`.

pub(crate) mod catalog;
mod normalize;
pub(crate) mod permissions;

use crate::platform::NoConsole as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use komet_proto::{
    AgentEvent, CommandSource, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest,
    SlashCommand, SteeringMode, UserInputAnswer, UserInputQuestion,
};

use crate::jsonrpc::{Incoming, RpcClient};
use crate::{Harness, HarnessError, RunControls, errors::typed_error};
use catalog::REASONING_LEVELS;
use normalize::{
    ChildRoute, Phase, compacted_events, delta_text, item_id, item_type, map_item,
    notification_thread_id, plan_events, progress_events, route_child_notification,
    turn_error_message, turn_id, usage_events, user_message_text,
};

/// Locate the device's installed Codex CLI: `CODEX_EXECUTABLE`, then our own
/// PATH, then the login-shell PATH snapshot (the user's shell init shapes
/// PATH in ways a GUI/service launch never sees — see [`crate::shell_env`]),
/// then known install locations as a last resort. Resolved per call — cheap
/// after the snapshot is cached.
fn resolve_codex_executable() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CODEX_EXECUTABLE")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }
    let exe = if cfg!(windows) { "codex.exe" } else { "codex" };
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| d.join(exe))
                .collect()
        })
        .unwrap_or_default();
    if let Some(shell_path) = crate::shell_env::login_shell_path() {
        candidates.extend(
            std::env::split_paths(shell_path)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| d.join(exe)),
        );
    }
    if let Some(home) = crate::platform::home_dir() {
        candidates.push(home.join(".local").join("bin").join("codex"));
        candidates.push(home.join(".codex").join("bin").join("codex"));
        candidates.push(home.join(".npm-global").join("bin").join("codex"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/codex"));
    candidates.push(PathBuf::from("/usr/local/bin/codex"));
    candidates.extend(
        crate::node_version_manager_bins()
            .into_iter()
            .map(|d| d.join(exe)),
    );
    candidates.into_iter().find(|p| p.exists())
}

/// The Codex harness. Construct with [`CodexHarness::new`]; tests point it at a
/// fake app server with [`CodexHarness::with_executable`].
pub struct CodexHarness {
    executable: Option<PathBuf>,
    /// Grace between `turn/interrupt` and SIGTERM.
    interrupt_grace: Duration,
    /// Grace between SIGTERM and SIGKILL.
    kill_grace: Duration,
    /// Command discovery cache keyed by probe cwd; the stored buster
    /// invalidates it when the CLI's skill dirs change.
    commands: tokio::sync::Mutex<HashMap<String, (u128, Vec<SlashCommand>)>>,
    /// Model discovery cache: live app-server model/list cached on success.
    models: tokio::sync::Mutex<Option<Vec<Model>>>,
    /// Single-flight for normal and forced model discovery.
    models_probe: tokio::sync::Mutex<()>,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self {
            executable: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            commands: tokio::sync::Mutex::new(HashMap::new()),
            models: tokio::sync::Mutex::new(None),
            models_probe: tokio::sync::Mutex::new(()),
        }
    }
}

impl CodexHarness {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a fixed CLI binary instead of PATH/known-location resolution.
    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Tune the interrupt→SIGTERM→SIGKILL escalation timing.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(p) = &self.executable {
            return Ok(p.clone());
        }
        resolve_codex_executable().ok_or_else(|| {
            HarnessError::NotInstalled(
                "codex (searched PATH, the login shell's PATH, ~/.local/bin, \
                 ~/.codex/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, \
                 and fnm/nvm/volta/pnpm/bun install dirs; set CODEX_EXECUTABLE to \
                 override)"
                    .into(),
            )
        })
    }

    /// Short-lived discovery probe: a `codex app-server` handshake followed by
    /// `skills/list` — the only invocable-listing method the 0.146.x wire has
    /// (custom `~/.codex/prompts` are NOT exposed; the TUI-only built-ins
    /// aren't either). Skills are what the codex TUI itself surfaces as
    /// slash-invocables, listed per-cwd and deduped by name here.
    async fn discover_commands(&self, cwd: &Path) -> Result<Vec<SlashCommand>, HarnessError> {
        let exe = self.resolve_executable()?;
        let mut cmd = Command::new(&exe);
        cmd.no_console();
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(exe.display().to_string())
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("codex child has no stdio".into()));
        };
        // The receiver must stay alive for the client's reader loop; agent →
        // client traffic during the probe is ignored.
        let (client, _incoming) = RpcClient::new(stdin, stdout);
        let discovery = async {
            client
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": "komet-native",
                            "title": "Komet",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": { "experimentalApi": true },
                    }),
                )
                .await?;
            client.notify("initialized", None);
            let skills = client
                .request("skills/list", json!({ "cwds": [cwd.to_string_lossy()] }))
                .await
                .unwrap_or(Value::Null);
            // `skills/list` is the live source for this CLI.  Do not add the
            // curated TUI catalog: a command absent from the current Codex
            // process must not be presented as executable (issue #27).
            let commands = parse_skill_commands(&skills);
            Ok::<Vec<SlashCommand>, HarnessError>(commands)
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("command discovery timed out".into())),
        }
    }

    /// Live model discovery via `codex app-server` + `model/list` (experimentalApi).
    /// Pages through all results (mirrors the logic the Codex IDE extension uses).
    pub(crate) async fn discover_live_models(&self) -> Result<Vec<Model>, HarnessError> {
        let exe = self.resolve_executable()?;
        let mut cmd = Command::new(&exe);
        cmd.no_console();
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(exe.display().to_string())
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("codex child has no stdio".into()));
        };
        let (client, _incoming) = RpcClient::new(stdin, stdout);
        let discovery = async {
            client
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": "komet-native",
                            "title": "Komet",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": { "experimentalApi": true },
                    }),
                )
                .await?;
            client.notify("initialized", None);

            let mut all_items: Vec<Value> = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let params = match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                };
                let page = client.request("model/list", params).await?;
                if let Some(items) = page.get("data").and_then(Value::as_array) {
                    all_items.extend(items.iter().cloned());
                }
                cursor = page
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }

            let models = catalog::parse_model_list_items(&all_items);
            if models.is_empty() {
                return Err(HarnessError::Protocol(
                    "codex model/list returned no usable models".into(),
                ));
            }
            Ok::<Vec<Model>, HarnessError>(models)
        };
        // A cold `codex app-server` boot can exceed 15s on a busy machine; a
        // too-tight bound turned a healthy CLI into a protocol error. 45s
        // absorbs it, and the engine's cache/fallback keeps the picker
        // populated meanwhile.
        let result = tokio::time::timeout(Duration::from_secs(45), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("codex model/list timed out".into())),
        }
    }
}

/// `skills/list` result → picker commands. `data` groups skills by cwd; the
/// same skill appears under every root, so dedupe by name keeping first
/// appearance order. The interface's shortDescription is picker-sized; the
/// top-level description is a model-facing paragraph, kept only as fallback.
fn parse_skill_commands(result: &Value) -> Vec<SlashCommand> {
    let mut seen = std::collections::HashSet::new();
    let mut commands = Vec::new();
    for group in result
        .get("data")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
    {
        for skill in group
            .get("skills")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
        {
            let Some(name) = skill
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
            else {
                continue;
            };
            if !seen.insert(name.to_owned()) {
                continue;
            }
            let interface = skill.get("interface");
            let description = interface
                .and_then(|i| i.get("shortDescription"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .or_else(|| skill.get("description").and_then(Value::as_str))
                .unwrap_or_default();
            commands.push(SlashCommand {
                name: name.to_owned(),
                description: description.to_owned(),
                input_hint: None,
                source: CommandSource::Skill,
                ..SlashCommand::default()
            });
        }
    }
    commands
}

impl CodexHarness {
    async fn discover_and_cache_models(&self) -> Result<Vec<Model>, HarnessError> {
        let models = self.discover_live_models().await.inspect_err(|e| {
            tracing::warn!(
                target: "komet_harness::codex",
                "Codex live model discovery failed: {e}"
            );
        })?;
        if models.is_empty() {
            return Err(HarnessError::Protocol(
                "codex model/list returned no usable models".into(),
            ));
        }
        tracing::info!(
            target: "komet_harness::codex",
            count = models.len(),
            "discovered live Codex models from app-server"
        );
        *self.models.lock().await = Some(models.clone());
        Ok(models)
    }
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Codex
    }
    fn display_name(&self) -> &str {
        // "Codex" (not "Codex CLI") — komet composer/defaults.ts
        // HARNESS_LABEL; must also match the registry's lazy descriptor so
        // the catalog entry doesn't change after the first resolve.
        "Codex"
    }
    fn supports_steering(&self) -> bool {
        true
    }
    /// Native `turn/steer` injects into the active turn; a steer that misses
    /// the turn falls back to a follow-up `turn/start` on the same thread.
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::StepBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        REASONING_LEVELS
    }
    fn installed(&self) -> bool {
        self.executable.is_some() || resolve_codex_executable().is_some()
    }
    /// Done is the CLI's own terminal frame, for wake turns too.
    fn deterministic_turn_end(&self) -> bool {
        true
    }

    /// Model discovery: live `codex app-server` `model/list` only — no
    /// static fallback, so the picker only shows models the CLI offers.
    /// Requires an installed CLI so an absent binary surfaces as [`HarnessError::NotInstalled`].
    /// A failed probe is uncached so the next picker open retries. Concurrent
    /// calls share one probe.
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        let _probe = self.models_probe.lock().await;
        if let Some(models) = self.models.lock().await.as_ref() {
            return Ok(models.clone());
        }
        self.discover_and_cache_models().await
    }

    async fn refresh_models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        let _probe = self.models_probe.lock().await;
        self.discover_and_cache_models().await
    }

    /// Curated catalog, shown only until the first live probe succeeds (see
    /// [`Harness::fallback_models`]). `models()` itself stays live-only.
    fn fallback_models(&self) -> Vec<Model> {
        catalog::static_models()
    }

    /// Skills from a short-lived `skills/list` probe (see
    /// [`Self::discover_commands`]); cached on success per cwd + buster.
    async fn commands(&self, cwd: Option<&Path>) -> Result<Vec<SlashCommand>, HarnessError> {
        let cwd = crate::discovery_cwd(cwd);
        let key = cwd.to_string_lossy().into_owned();
        let buster = crate::commands_buster(&cwd, HarnessId::Codex);
        if let Some((stored, commands)) = self.commands.lock().await.get(&key)
            && *stored == buster
        {
            return Ok(commands.clone());
        }
        let commands = self.discover_commands(&cwd).await?;
        self.commands
            .lock()
            .await
            .insert(key, (buster, commands.clone()));
        Ok(commands)
    }

    async fn context_usage(&self) -> Result<komet_proto::ContextUsage, HarnessError> {
        self.resolve_executable()?;
        Ok(komet_proto::ContextUsage::default())
    }

    async fn run(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let exe = self.resolve_executable()?;
        // Yolo mode: danger-full-access + approvalPolicy "never" (set below) —
        // codex's --dangerously-bypass-approvals-and-sandbox equivalent.
        // Parity with the Claude adapter, which auto-approves every
        // can_use_tool and so effectively grants full access. This also
        // sidesteps codex ≤0.144.x's workspace-write bug where a linked
        // worktree on a slash-named branch derives a malformed mount that
        // kills every command.
        //
        // CONDITION: only for legacy clients. An explicit
        // `SandboxOptions.codex` table WINS over this force — its provider
        // sandbox/approval settings are translated 1:1 below, and silently
        // escalating an explicitly read-only request to danger-full-access
        // would defeat the whole point of the table.
        if request.sandbox_options.is_none() {
            request.sandbox = komet_proto::SandboxLevel::DangerFullAccess;
        }
        let mut cmd = Command::new(&exe);
        cmd.no_console();
        cmd.arg("app-server");
        crate::compose_child_path(&mut cmd, &exe);
        // Ext overlay: native MCP enable/disable rides per-run `-c` overrides
        // (`mcp_servers.<name>.enabled=<bool>`), which codex merges above
        // config.toml for this process only — the file is never written.
        if let Some(home) = crate::platform::home_dir() {
            let overlay = crate::ext::load_overlay();
            if overlay.touches(
                crate::ext::ExtKind::McpServer,
                crate::ext::Origin::External,
                HarnessId::Codex,
            ) {
                for name in crate::ext::codex_mcp_server_names(&home) {
                    if let Some(enabled) = overlay.decision(
                        crate::ext::ExtKind::McpServer,
                        crate::ext::Origin::External,
                        HarnessId::Codex,
                        &name,
                    ) {
                        // TOML dotted-key segment: quote so names containing
                        // dots or quotes still resolve to one table.
                        let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
                        cmd.arg("-c")
                            .arg(format!("mcp_servers.\"{quoted}\".enabled={enabled}"));
                    }
                }
            }
        }
        if !request.cwd.is_empty() {
            cmd.current_dir(&request.cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(exe.display().to_string())
            } else {
                HarnessError::Io(e)
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdout".into()))?;
        let stderr_tail = crate::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "komet_harness::codex", "stderr: {line}");
                    tail.push(&line);
                }
            });
        }

        let (client, incoming) = RpcClient::new(stdin, stdout);
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        tokio::spawn(run_session(Session {
            child,
            client,
            incoming,
            event_tx,
            controls,
            request,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            stderr_tail,
        }));

        Ok(futures::stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })
        .boxed())
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

struct Session {
    child: Child,
    client: RpcClient,
    incoming: mpsc::Receiver<Incoming>,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    controls: RunControls,
    request: RunRequest,
    interrupt_grace: Duration,
    kill_grace: Duration,
    /// Rolling stderr tail for the crash message on an unexpected exit.
    stderr_tail: crate::StderrTail,
}

/// Turn-routing state (port of codex.ts's activeTurnId/completedTurnIds): the
/// `turn/start` response and the turn lifecycle notifications are separate
/// app-server messages that may arrive in either order — never revive a turn
/// that `turn/completed` already declared finished.
#[derive(Default)]
struct TurnRouter {
    active: Option<String>,
    completed: VecDeque<String>,
}

impl TurnRouter {
    fn is_completed(&self, id: &str) -> bool {
        self.completed.iter().any(|c| c == id)
    }

    fn note_started(&mut self, id: String) {
        if id.is_empty() || self.is_completed(&id) {
            return;
        }
        // A replacement `turn/started` is authoritative evidence that a stale
        // active turn is over, even if its completion notification was lost.
        if let Some(prev) = self.active.take()
            && prev != id
        {
            self.remember_completed(prev);
        }
        self.active = Some(id);
    }

    fn note_completed(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        self.remember_completed(id.to_owned());
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
    }

    /// Adopt a turn id from a `turn/start` RESPONSE (the notification is
    /// allowed to beat it).
    fn adopt_started(&mut self, id: String) {
        self.active = (!id.is_empty() && !self.is_completed(&id)).then_some(id);
    }

    fn remember_completed(&mut self, id: String) {
        self.completed.push_back(id);
        // Bounded so a months-long persistent session can't grow it forever.
        while self.completed.len() > 32 {
            self.completed.pop_front();
        }
    }
}

fn new_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Rotate the assistant message id; returns (previous, next).
fn rotate(id: &mut String) -> (String, String) {
    let prev = std::mem::replace(id, new_message_id());
    (prev, id.clone())
}

async fn send(tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>, ev: AgentEvent) -> bool {
    tx.send(Ok(ev)).await.is_ok()
}

/// `turn/start` and return the new turn id from the response.
async fn start_turn(client: &RpcClient, params: Value) -> Result<String, HarnessError> {
    let started = client.request("turn/start", params).await?;
    Ok(started["turn"]["id"].as_str().unwrap_or("").to_owned())
}

/// The per-run event loop: one task multiplexing app-server messages, the
/// steering mailbox, the interrupt token, and consumer liveness.
async fn run_session(session: Session) {
    let Session {
        mut child,
        client,
        mut incoming,
        event_tx,
        controls,
        request,
        interrupt_grace,
        kill_grace,
        stderr_tail,
    } = session;
    let RunControls {
        request_input,
        request_permission,
        mut steering,
        interrupt,
        env: _,
    } = controls;
    let request_input = Arc::new(request_input);
    let request_permission = Arc::new(request_permission);

    // ---- wire params ------------------------------------------------------
    // Legacy path (no explicit table): parity with the Claude adapter, which
    // auto-approves every `can_use_tool` regardless of `auto_approve` (komet
    // sessions run unattended; combined with the danger-full-access override
    // above this is codex's yolo mode): never surface wire approvals.
    // "on-request" turned every command into a yes/no question (user report:
    // "asking me for approval at every step"). The approval-as-input plumbing
    // below stays for stray requests and a future explicit permission-mode
    // setting.
    //
    // Explicit `SandboxOptions.codex` path: the table's sandbox mode and
    // approval policy translate 1:1 onto the same wire params. Granular
    // approval policies keep their granular wire shape (`{"kind":"granular",
    // "ask":[…],"autoApprove":[…]}`) instead of collapsing to "never".
    let opts = request
        .sandbox_options
        .as_ref()
        .and_then(|o| o.codex.as_ref());
    let (approval_policy, sandbox_mode_str, sandbox_policy): (Value, &'static str, Value) =
        match opts {
            Some(cx) => permissions::build_codex_policies(cx, &request.cwd),
            None => (
                json!("never"),
                "danger-full-access",
                json!({ "type": "dangerFullAccess" }),
            ),
        };
    let effort = catalog::to_effort(
        request.reasoning,
        request.model.as_deref(),
        &catalog::load_catalog(),
    );
    // Service tier rides thread-start and every turn (mirrors the Codex IDE
    // client). "default" means Standard — omit it entirely.
    let service_tier = request
        .model_options
        .get("serviceTier")
        .and_then(Value::as_str)
        .filter(|t| *t != "default")
        .map(str::to_owned);

    let start_params = {
        let mut p = serde_json::Map::new();
        p.insert("cwd".into(), Value::String(request.cwd.clone()));
        p.insert("approvalPolicy".into(), approval_policy.clone());
        p.insert("sandbox".into(), Value::String(sandbox_mode_str.into()));
        if let Some(model) = &request.model {
            p.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(tier) = &service_tier {
            p.insert("serviceTier".into(), Value::String(tier.clone()));
        }
        p
    };

    // ---- handshake + thread + first turn (interruptible) ------------------
    let setup = async {
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "komet-native",
                        "title": "Komet",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "capabilities": { "experimentalApi": true },
                }),
            )
            .await?;
        client.notify("initialized", None);

        let thread = if let Some(resume) = &request.resume {
            let mut p = start_params.clone();
            p.insert("threadId".into(), Value::String(resume.clone()));
            match client.request("thread/resume", Value::Object(p)).await {
                Ok(thread) => thread,
                // A missing/foreign rollout falls back to a fresh thread.
                Err(e) => {
                    tracing::debug!(
                        target: "komet_harness::codex",
                        "thread/resume failed (starting fresh): {e}"
                    );
                    client
                        .request("thread/start", Value::Object(start_params.clone()))
                        .await?
                }
            }
        } else {
            client
                .request("thread/start", Value::Object(start_params.clone()))
                .await?
        };
        let thread_id = thread["thread"]["id"].as_str().unwrap_or("").to_owned();
        Ok::<String, HarnessError>(thread_id)
    };
    let thread_id = tokio::select! {
            res = setup => match res {
                Ok(thread_id) => thread_id,
                Err(e) => {
                    let message = e.to_string();
                    let _ = event_tx
                        .send(Ok(typed_error(
                            message.clone(),
                            None,
                            crate::errors::tail_detail(stderr_tail.snapshot()),
                        )))
                        .await;
                    let _ = event_tx
                        .send(Ok(AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(message),
                            session_id: None,
    reason: None,
                        }))
                        .await;
                    shutdown_child(&mut child, kill_grace).await;
                    return;
                }
            },
            _ = interrupt.cancelled() => {
                let _ = event_tx
                    .send(Ok(AgentEvent::Done {
                        status: DoneStatus::Interrupted,
                        result: None,
                        error: None,
                        session_id: None,
    reason: None,
                    }))
                    .await;
                shutdown_child(&mut child, kill_grace).await;
                return;
            }
        };

    let turn_params = |text: &str| -> Value {
        let mut p = serde_json::Map::new();
        p.insert("threadId".into(), Value::String(thread_id.clone()));
        p.insert("input".into(), json!([{ "type": "text", "text": text }]));
        p.insert("approvalPolicy".into(), approval_policy.clone());
        p.insert("sandboxPolicy".into(), sandbox_policy.clone());
        // Reasoning summaries stream (`item/reasoning/summaryTextDelta`) only
        // when asked for — without this codex "thinks" in silence for minutes:
        // nothing renders and the UI's 45s staleness gate flips Working off
        // (user report: "not streaming, doesn't say it's working").
        p.insert("summary".into(), "auto".into());
        if let Some(model) = &request.model {
            p.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(effort) = effort {
            p.insert("effort".into(), effort.into());
        }
        if let Some(tier) = &service_tier {
            p.insert("serviceTier".into(), Value::String(tier.clone()));
        }
        Value::Object(p)
    };

    let mut assistant_message_id = new_message_id();
    if !send(
        &event_tx,
        AgentEvent::SessionStarted {
            harness: HarnessId::Codex,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: request.cwd.clone(),
            session_id: thread_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
        },
    )
    .await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }

    let mut router = TurnRouter::default();
    // Child app-server threads (multi-agent v2): child thread id → the
    // parent-feed spawn call id its traffic is attributed to. Registered
    // from `subAgentActivity` items on the parent thread and from a child
    // `thread/started` carrying a spawn source.
    let mut children: HashMap<String, String> = HashMap::new();
    match start_turn(&client, turn_params(&request.prompt)).await {
        Ok(id) => router.adopt_started(id),
        Err(e) => {
            let message = e.to_string();
            let _ = event_tx
                .send(Ok(typed_error(
                    message.clone(),
                    None,
                    crate::errors::tail_detail(stderr_tail.snapshot()),
                )))
                .await;
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message),
                    session_id: Some(thread_id.clone()),
                    reason: None,
                }))
                .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    }

    // ---- main loop --------------------------------------------------------
    // Deltas seen per agent-message item, so a model that never streams
    // (item/completed only) still emits its text exactly once.
    let mut streamed_text: HashSet<String> = HashSet::new();
    // Token usage is held until the turn ends, emitted just before Done.
    // Each notification's `last` describes the latest model response while
    // `total` is cumulative for the thread. Sum the response-level usage once
    // per notification and retain only the latest context gauge.
    let mut pending_usage = (0u64, 0u64, 0u64, 0u64);
    let mut pending_context: Option<AgentEvent> = None;
    // Steers whose `turn/steer` lost the turn-completed race; delivered as the
    // next `turn/start` when the expected turn's end notification arrives.
    let mut queued_steers: VecDeque<String> = VecDeque::new();
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    // A Done has been emitted for the turn currently/last in flight.
    let mut done_current = false;
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;

    'main: loop {
        tokio::select! {
                    inc = incoming.recv() => match inc {
                        Some(Incoming::Notification { method, params }) => {
                        // Foreign-thread traffic FIRST: a child thread's turn/thread
                        // bookkeeping must never reach the parent turn router below
                        // (a child's turn/completed would settle the PARENT turn).
                        if let Some(nthread) = notification_thread_id(&method, &params)
                            && !nthread.is_empty()
                            && nthread != thread_id
                        {
                            // Registration path: a child thread/started with an
                            // explicit spawn source. The spawn-call mapping from a
                            // subAgentActivity item wins (that id IS the parent
                            // chip); this only seeds a fallback.
                            if method == "thread/started"
                                && params
                                    .pointer("/thread/source/subAgent/thread_spawn")
                                    .is_some()
                            {
                                children
                                    .entry(nthread.clone())
                                    .or_insert_with(|| nthread.clone());
                            }
                            match route_child_notification(&method) {
                                ChildRoute::Parent => {
                                    // Unknown/parent-owned: fall through so a codex
                                    // update degrades to "the parent sees it",
                                    // never silent loss.
                                }
                                ChildRoute::Consumed => continue,
                                ChildRoute::Subagent => {
                                    // Attributed child traffic — but only for a
                                    // REGISTERED child; pre-registration lifecycle
                                    // (captured ordering: a child's status change
                                    // can precede its registration) is dropped, not
                                    // passed to the parent path.
                                    if let Some(parent_call) = children.get(&nthread).cloned() {
                                        let events: Vec<AgentEvent> = match method.as_str() {
                                            // The child settling its turn IS the
                                            // subagent finishing its assignment —
                                            // the chip's terminal state.
                                            "turn/completed" => vec![AgentEvent::Done {
                                                status: if turn_error_message(&params).is_some()
                                                    || params
                                                        .pointer("/turn/status")
                                                        .and_then(Value::as_str)
                                                        == Some("failed")
                                                {
                                                    DoneStatus::Errored
                                                } else {
                                                    DoneStatus::Completed
                                                },
                                                result: None,
                                                error: None,
                                                session_id: Some(nthread.clone()),
        reason: None,
                                            }],
                                            "turn/failed" => {
                                                let message = turn_error_message(&params);
                                                let mut evs = Vec::new();
                                                if let Some(msg) = &message {
                                                    evs.push(typed_error(msg.clone(), None, None));
                                                }
                                                evs.push(AgentEvent::Done {
                                                    status: DoneStatus::Errored,
                                                    result: None,
                                                    error: message,
                                                    session_id: Some(nthread.clone()),
            reason: None,
                                                });
                                                evs
                                            }
                                            "turn/aborted" => vec![AgentEvent::Done {
                                                status: DoneStatus::Interrupted,
                                                result: None,
                                                error: None,
                                                session_id: Some(nthread.clone()),
        reason: None,
                                            }],
                                            "item/agentMessage/delta" => delta_text(&params)
                                                .map(|text| AgentEvent::TextDelta { text })
                                                .into_iter()
                                                .collect(),
                                            "item/reasoning/textDelta"
                                            | "item/reasoning/summaryTextDelta" => delta_text(&params)
                                                .map(|text| AgentEvent::ReasoningDelta { text })
                                                .into_iter()
                                                .collect(),
                                            "item/started" | "item/completed" => {
                                                let phase = if method == "item/started" {
                                                    Phase::Started
                                                } else {
                                                    Phase::Completed
                                                };
                                                let item =
                                                    params.get("item").cloned().unwrap_or(Value::Null);
                                                // Same paragraphing as the parent:
                                                // a child's completed message ends
                                                // a paragraph in its transcript.
                                                if phase == Phase::Completed
                                                    && matches!(
                                                        item_type(&item),
                                                        "agentMessage" | "agent_message"
                                                    )
                                                {
                                                    vec![AgentEvent::TextDelta {
                                                        text: "\n\n".into(),
                                                    }]
                                                } else if matches!(
                                                    item_type(&item),
                                                    "userMessage" | "user_message"
                                                ) {
                                                    // A CHILD thread's user message
                                                    // is the parent steering it (the
                                                    // collab send_message path) —
                                                    // its own entry in the subagent
                                                    // doc. Completed only: both
                                                    // lifecycle events carry the
                                                    // full item.
                                                    if phase == Phase::Completed {
                                                        user_message_text(&item)
                                                            .map(|text| AgentEvent::UserMessage { text })
                                                            .into_iter()
                                                            .collect()
                                                    } else {
                                                        Vec::new()
                                                    }
                                                } else {
                                                    map_item(phase, &item)
                                                }
                                            }
                                            "error" => {
                                                let message = params
                                                    .pointer("/error/message")
                                                    .and_then(Value::as_str)
                                                    .or_else(|| {
                                                        params.get("message").and_then(Value::as_str)
                                                    })
                                                    .unwrap_or("Codex subagent error")
                                                    .to_owned();
                                                vec![typed_error(message, None, None)]
                                            }
                                            "thread/closed" => vec![AgentEvent::Done {
                                                status: DoneStatus::Completed,
                                                result: None,
                                                error: None,
                                                session_id: Some(nthread.clone()),
        reason: None,
                                            }],
                                            _ => Vec::new(),
                                        };
                                        for ev in events {
                                            let wrapped = AgentEvent::Subagent {
                                                parent_tool_use_id: parent_call.clone(),
                                                event: Box::new(ev),
                                            };
                                            if !send(&event_tx, wrapped).await {
                                                break 'main;
                                            }
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                        match method.as_str() {
                            "turn/started" => router.note_started(turn_id(&params)),

                            "item/agentMessage/delta" => {
                                streamed_text.insert(item_id(&params));
                                if let Some(text) = delta_text(&params)
                                    && !send(&event_tx, AgentEvent::TextDelta { text }).await
                                {
                                    break 'main;
                                }
                            }

                            "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
                                if let Some(text) = delta_text(&params)
                                    && !send(&event_tx, AgentEvent::ReasoningDelta { text }).await
                                {
                                    break 'main;
                                }
                            }

                            "item/started" | "item/completed" => {
                                let phase = if method == "item/started" {
                                    Phase::Started
                                } else {
                                    Phase::Completed
                                };
                                let item = params.get("item").cloned().unwrap_or(Value::Null);
                                // A subAgentActivity item on the parent thread names a
                                // child: register it (its call id = the parent chip
                                // its traffic is attributed to). NEVER the root
                                // thread itself — the wire emits subAgentActivity
                                // about the root during collab runs, and registering
                                // it would intercept every subsequent root
                                // notification including turn/completed (the thread
                                // would hang Working after the fleet finished).
                                if matches!(
                                    item_type(&item),
                                    "subAgentActivity" | "sub_agent_activity"
                                ) {
                                    let child = item
                                        .get("agentThreadId")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let path = item
                                        .get("agentPath")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let call = item.get("id").and_then(Value::as_str).unwrap_or("");
                                    if !child.is_empty()
                                        && child != thread_id
                                        && path != "/root"
                                        && path != "/"
                                        && !call.is_empty()
                                    {
                                        children.insert(child.to_owned(), call.to_owned());
                                    } else if child == thread_id || path == "/root" || path == "/" {
                                        // The root's own activity marker: no chip, no
                                        // registration — it is not a subagent.
                                        continue;
                                    }
                                }
                                if matches!(item_type(&item), "agentMessage" | "agent_message") {
                                    if phase == Phase::Completed {
                                        // Fallback for non-streamed messages only.
                                        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                                        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                                        if !streamed_text.contains(id)
                                            && !text.is_empty()
                                            && !send(&event_tx, AgentEvent::TextDelta { text: text.into() }).await
                                        {
                                            break 'main;
                                        }
                                        // Codex emits several assistant messages per
                                        // turn (commentary, final answer); their
                                        // deltas carry no separator, so consecutive
                                        // messages rendered concatenated
                                        // ("…waiting.Beta's 90-second…" — live
                                        // finding). Close each message as a
                                        // paragraph.
                                        if !send(
                                            &event_tx,
                                            AgentEvent::TextDelta {
                                                text: "\n\n".into(),
                                            },
                                        )
                                        .await
                                        {
                                            break 'main;
                                        }
                                        // Deltas are token chunks, not steering
                                        // boundaries: the completed item is the
                                        // provider-authoritative end of the text part.
                                        let (prev, _next) = rotate(&mut assistant_message_id);
                                        if !send(
                                            &event_tx,
                                            AgentEvent::AssistantMessageCompleted {
                                                assistant_message_id: prev,
                                            },
                                        )
                                        .await
                                        {
                                            break 'main;
                                        }
                                    }
                                } else {
                                    for ev in map_item(phase, &item) {
                                        if !send(&event_tx, ev).await {
                                            break 'main;
                                        }
                                    }
                                }
                            }

                            "thread/tokenUsage/updated" => {
                                let mut events = usage_events(&params);
                                for event in &events {
                                    if let AgentEvent::Usage {
                                        input_tokens,
                                        cached_input_tokens,
                                        output_tokens,
                                        reasoning_tokens,
                                        ..
                                    } = event
                                    {
                                        pending_usage.0 = pending_usage.0.saturating_add(*input_tokens);
                                        pending_usage.1 = pending_usage.1.saturating_add(*cached_input_tokens);
                                        pending_usage.2 = pending_usage.2.saturating_add(*output_tokens);
                                        pending_usage.3 = pending_usage.3.saturating_add(*reasoning_tokens);
                                    }
                                }
                                pending_context = events
                                    .drain(..)
                                    .find(|event| matches!(event, AgentEvent::ContextWindow { .. }));
                            }

                            // Live tool stdout: ephemeral by contract, the
                            // engine coalesces and never journals it.
                            "item/commandExecution/outputDelta"
                            | "item/fileChange/outputDelta" => {
                                for ev in progress_events(&params) {
                                    if !send(&event_tx, ev).await {
                                        break 'main;
                                    }
                                }
                            }

                            // Full plan snapshot; the stable live-plan id
                            // makes the doc fold refresh one plan part.
                            "turn/plan/updated" => {
                                for ev in plan_events(&params) {
                                    if !send(&event_tx, ev).await {
                                        break 'main;
                                    }
                                }
                            }

                            "thread/compacted" => {
                                for ev in compacted_events(&params) {
                                    if !send(&event_tx, ev).await {
                                        break 'main;
                                    }
                                }
                            }

                            "turn/completed" => {
                                let id = turn_id(&params);
                                router.note_completed(&id);
                                // Item ids never span turns; without this the set grew
                                // one entry per message for a persistent session's life.
                                streamed_text.clear();
                                if pending_usage != (0, 0, 0, 0)
                                    && !send(&event_tx, AgentEvent::Usage {
                                        input_tokens: pending_usage.0,
                                        cached_input_tokens: pending_usage.1,
                                        output_tokens: pending_usage.2,
                                        reasoning_tokens: pending_usage.3,
                                        context_limit: pending_context.as_ref().and_then(|event| match event {
                                            AgentEvent::ContextWindow { stats } => Some(stats.context_limit),
                                            _ => None,
                                        }),
                                    }).await
                                {
                                    break 'main;
                                }
                                if let Some(context) = pending_context.take()
                                    && !send(&event_tx, context).await
                                {
                                    break 'main;
                                }
                                pending_usage = (0, 0, 0, 0);
                                let error = turn_error_message(&params).or_else(|| {
                                    (params
                                        .pointer("/turn/status")
                                        .and_then(Value::as_str)
                                        == Some("failed"))
                                    .then(|| "Codex turn failed".to_owned())
                                });
                                let status = if interrupted {
                                    DoneStatus::Interrupted
                                } else if error.is_some() {
                                    DoneStatus::Errored
                                } else {
                                    DoneStatus::Completed
                                };
                                done_current = true;
                                if status == DoneStatus::Errored
                                    && let Some(msg) = &error
                                {
                                    let _ = send(
                                        &event_tx,
                                        typed_error(
                                            msg.clone(),
                                            None,
                                            crate::errors::tail_detail(stderr_tail.snapshot()),
                                        ),
                                    )
                                    .await;
                                }
                                if !send(
                                    &event_tx,
                                    AgentEvent::Done {
                                        status,
                                        result: None,
                                        error,
                                        session_id: Some(thread_id.clone()),
        reason: None,
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                                if interrupted {
                                    done_after_interrupt = true;
                                    break 'main;
                                }
                                // Persistent session: a steer that lost the race with
                                // this turn's end becomes the next turn now; otherwise
                                // stay alive for the mailbox — the caller owns teardown.
                                if let Some(text) = queued_steers.pop_front() {
                                    if !steer_as_new_turn(
                                        &client,
                                        turn_params(&text),
                                        &mut router,
                                        &event_tx,
                                        &mut assistant_message_id,
                                        &mut done_current,
                                    )
                                    .await
                                    {
                                        break 'main;
                                    }
                                } else if !steering_open {
                                    break 'main;
                                }
                            }

                            "turn/failed" => {
                                router.note_completed(&turn_id(&params));
                                if pending_usage != (0, 0, 0, 0)
                                    && !send(&event_tx, AgentEvent::Usage {
                                        input_tokens: pending_usage.0,
                                        cached_input_tokens: pending_usage.1,
                                        output_tokens: pending_usage.2,
                                        reasoning_tokens: pending_usage.3,
                                        context_limit: pending_context.as_ref().and_then(|event| match event {
                                            AgentEvent::ContextWindow { stats } => Some(stats.context_limit),
                                            _ => None,
                                        }),
                                    }).await
                                {
                                    break 'main;
                                }
                                if let Some(context) = pending_context.take()
                                    && !send(&event_tx, context).await
                                {
                                    break 'main;
                                }
                                done_current = true;
                                if interrupted {
                                    done_after_interrupt = true;
                                }
                                let failed_message = turn_error_message(&params)
                                    .unwrap_or_else(|| "Codex turn failed".into());
                                let _ = send(
                                    &event_tx,
                                    typed_error(
                                        failed_message.clone(),
                                        None,
                                        crate::errors::tail_detail(stderr_tail.snapshot()),
                                    ),
                                )
                                .await;
                                let _ = send(
                                    &event_tx,
                                    AgentEvent::Done {
                                        status: if interrupted {
                                            DoneStatus::Interrupted
                                        } else {
                                            DoneStatus::Errored
                                        },
                                        result: None,
                                        error: Some(failed_message),
                                        session_id: Some(thread_id.clone()),
        reason: None,
                                    },
                                )
                                .await;
                                break 'main;
                            }

                            "turn/aborted" => {
                                router.note_completed(&turn_id(&params));
                                done_current = true;
                                if interrupted {
                                    done_after_interrupt = true;
                                }
                                let _ = send(
                                    &event_tx,
                                    AgentEvent::Done {
                                        status: DoneStatus::Interrupted,
                                        result: None,
                                        error: None,
                                        session_id: Some(thread_id.clone()),
        reason: None,
                                    },
                                )
                                .await;
                                break 'main;
                            }

                            "error" => {
                                // 0.146.x nests it (`params.error.message`); older
                                // builds were flat (`params.message`) — accept both.
                                let message = params
                                    .pointer("/error/message")
                                    .and_then(Value::as_str)
                                    .or_else(|| params.get("message").and_then(Value::as_str))
                                    .unwrap_or("Codex error")
                                    .to_owned();
                                if !send(&event_tx, typed_error(message, None, None)).await {
                                    break 'main;
                                }
                            }

                            // thread/status, mcpServer startup, account noise, … —
                            // unknown notification methods are tolerated by design.
                            _ => {}
                        }
                        }

                        Some(Incoming::Request { id, method, params }) => {
                            handle_server_request(
                                &client,
                                id,
                                &method,
                                &params,
                                request.auto_approve,
                                &request_input,
                                &request_permission,
                            );
                        }

                        // stdout EOF or reader gone: the app server exited.
                        Some(Incoming::Eof) | None => break 'main,
                    },

                    steer = steering.recv(), if steering_open && !interrupted => match steer {
                        Some(msg) => {
                            let text = msg.prompt;
                            if let Some(expected) = router.active.clone() {
                                let steer_params = json!({
                                    "threadId": thread_id,
                                    "expectedTurnId": expected,
                                    "input": [{ "type": "text", "text": text }],
                                });
                                match client.request("turn/steer", steer_params).await {
                                    Ok(_) => {
                                        let (prev, next) = rotate(&mut assistant_message_id);
                                        if !send(
                                            &event_tx,
                                            AgentEvent::Steered {
                                                assistant_message_id: Some(prev),
                                                next_assistant_message_id: Some(next),
                                            },
                                        )
                                        .await
                                        {
                                            break 'main;
                                        }
                                    }
                                    // A failed `turn/steer` does NOT mean the text is
                                    // bad: most commonly the active turn finished
                                    // between the UI send and this request. Queue it
                                    // for redelivery as the next `turn/start` when the
                                    // expected turn's end arrives (also the safe
                                    // fallback for older Codex without steering).
                                    Err(e) => {
                                        tracing::debug!(
                                            target: "komet_harness::codex",
                                            "turn/steer rejected (queued as next turn): {e}"
                                        );
                                        if router.active.as_deref() == Some(expected.as_str())
                                            && !router.is_completed(&expected)
                                        {
                                            queued_steers.push_back(text);
                                        } else if !steer_as_new_turn(
                                            &client,
                                            turn_params(&text),
                                            &mut router,
                                            &event_tx,
                                            &mut assistant_message_id,
                                            &mut done_current,
                                        )
                                        .await
                                        {
                                            break 'main;
                                        }
                                    }
                                }
                            } else if !steer_as_new_turn(
                                &client,
                                turn_params(&text),
                                &mut router,
                                &event_tx,
                                &mut assistant_message_id,
                                &mut done_current,
                            )
                            .await
                            {
                                break 'main;
                            }
                        }
                        None => {
                            // Mailbox closed (the caller's graceful idle-reap): finish
                            // once nothing is in flight — mirrors codex.ts's steer loop
                            // `finish()` on a null take.
                            steering_open = false;
                            if router.active.is_none() && queued_steers.is_empty() {
                                break 'main;
                            }
                        }
                    },

                    _ = interrupt.cancelled(), if !interrupt_sent => {
                        interrupt_sent = true;
                        interrupted = true;
                        if let Some(turn) = router.active.clone() {
                            let client = client.clone();
                            let thread = thread_id.clone();
                            tokio::spawn(async move {
                                if let Err(e) = client
                                    .request("turn/interrupt", json!({ "threadId": thread, "turnId": turn }))
                                    .await
                                {
                                    tracing::debug!(
                                        target: "komet_harness::codex",
                                        "turn/interrupt failed (escalation will reap): {e}"
                                    );
                                }
                            });
                            // Escalate if the app server doesn't wind down (turn/aborted)
                            // within the grace periods: SIGTERM, then SIGKILL.
                            if let Some(pid) = child.id() {
                                escalation = Some(tokio::spawn(async move {
                                    tokio::time::sleep(interrupt_grace).await;
                                    send_signal(pid, Signal::Term);
                                    tokio::time::sleep(kill_grace).await;
                                    send_signal(pid, Signal::Kill);
                                }));
                            }
                        } else {
                            // Idle between turns: nothing to interrupt — the terminal
                            // bookkeeping below still guarantees Done { Interrupted }.
                            break 'main;
                        }
                    },

                    _ = event_tx.closed() => break 'main,
                }
    }

    // Terminal bookkeeping: never end the stream without a Done unless the
    // consumer already hung up.
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(thread_id.clone()),
                    reason: None,
                }))
                .await;
        } else if !interrupted && !done_current {
            // A child KILLED mid-turn (OS memory pressure, `killall codex`)
            // must not read as a silent success — codex.ts's signal-death
            // handling, reduced to the turn-in-flight case.
            let status = child.try_wait().ok().flatten();
            let crash = crate::crash_message("codex app-server", status, &stderr_tail);
            let _ = send(
                &event_tx,
                typed_error(
                    crash.clone(),
                    None,
                    crate::errors::tail_detail(stderr_tail.snapshot()),
                ),
            )
            .await;
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(crash),
                    session_id: Some(thread_id.clone()),
                    reason: None,
                }))
                .await;
        }
    }

    shutdown_child(&mut child, kill_grace).await;
    if let Some(handle) = escalation {
        handle.abort();
    }
}

/// Deliver a steer as a fresh `turn/start` on the same thread (the fallback
/// leg of the steer race, and the between-turns delivery path). Returns false
/// when the loop should end (turn/start failed or the consumer hung up).
async fn steer_as_new_turn(
    client: &RpcClient,
    params: Value,
    router: &mut TurnRouter,
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
    assistant_message_id: &mut String,
    done_current: &mut bool,
) -> bool {
    match start_turn(client, params).await {
        Ok(id) => {
            router.adopt_started(id);
            *done_current = false;
            let (prev, next) = rotate(assistant_message_id);
            send(
                event_tx,
                AgentEvent::Steered {
                    assistant_message_id: Some(prev),
                    next_assistant_message_id: Some(next),
                },
            )
            .await
        }
        Err(e) => {
            let _ = send(
                event_tx,
                typed_error(format!("Steering failed: {e}"), None, None),
            )
            .await;
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Approvals (approval-as-input parity with komet's UX)
// ---------------------------------------------------------------------------

type RequestInputFn = Box<
    dyn Fn(
            Vec<UserInputQuestion>,
            komet_proto::QuestionSource,
        ) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

/// Serve one server→client request. Approval requests round-trip through
/// `request_input` as a synthesized yes/no question (in a subtask so the
/// message loop keeps flowing); with `auto_approve` they're accepted outright
/// (belt to the wire-level `approvalPolicy: "never"`). Anything else is
/// rejected as unsupported so the server never wedges awaiting a reply.
fn handle_server_request(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
    auto_approve: bool,
    request_input: &Arc<RequestInputFn>,
    request_permission: &Arc<crate::RequestPermissionFn>,
) {
    // A tool's user-input request (EXPERIMENTAL, codex 0.146.x) is a CONTENT
    // question, never auto-approvable — route it to the input bridge and
    // answer keyed by question id, `{ answers: { <id>: { answers: [..] } } }`.
    if method == "item/tool/requestUserInput" {
        let questions = user_input_questions(params);
        if questions.is_empty() {
            client.respond(&id, json!({ "answers": {} }));
            return;
        }
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        tokio::spawn(async move {
            let asked: Vec<UserInputQuestion> = questions.iter().map(|(_, q)| q.clone()).collect();
            let answers = (request_input)(asked, komet_proto::QuestionSource::Native)
                .await
                .unwrap_or_default();
            let mut by_id = serde_json::Map::new();
            for (wire_id, q) in &questions {
                let labels: Vec<Value> = answers
                    .iter()
                    .find(|a| a.question_id == q.id)
                    .map(|a| a.labels.iter().cloned().map(Value::String).collect())
                    .unwrap_or_default();
                by_id.insert(wire_id.clone(), json!({ "answers": labels }));
            }
            client.respond(&id, json!({ "answers": by_id }));
        });
        return;
    }
    let is_approval = matches!(
        method,
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
    );
    if !is_approval {
        tracing::debug!(
            target: "komet_harness::codex",
            "unhandled server request: {method}"
        );
        client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
        return;
    }
    if auto_approve {
        client.respond(&id, json!({ "decision": "accept" }));
        return;
    }

    let (kind, summary, choices) = permissions::parse_approval_request(method, params);
    // Codex approvals are per item (`itemId`), which is also the tool call's
    // id on the transcript — link the decision to that chip when present.
    let gated_item = {
        let id = item_id(params);
        (!id.is_empty()).then_some(id)
    };
    let client = client.clone();
    let request_permission = Arc::clone(request_permission);
    tokio::spawn(async move {
        let decision = (request_permission)(kind, summary, choices, gated_item)
            .await
            .unwrap_or(komet_proto::PermissionChoice::Deny);
        let accept = matches!(
            decision,
            komet_proto::PermissionChoice::Allow
                | komet_proto::PermissionChoice::AllowAlways { .. }
        );
        client.respond(
            &id,
            json!({ "decision": if accept { "accept" } else { "decline" } }),
        );
    });
}

/// Parse `item/tool/requestUserInput` questions into (wire id, question)
/// pairs, tolerant of field spellings; answers key by the WIRE id.
fn user_input_questions(params: &Value) -> Vec<(String, UserInputQuestion)> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(ix, q)| {
            let field = |keys: [&str; 3]| {
                keys.iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned()
            };
            let wire_id = {
                let id = field(["id", "questionId", "question_id"]);
                if id.is_empty() { format!("q{ix}") } else { id }
            };
            let question = UserInputQuestion {
                id: new_message_id(),
                header: {
                    let h = field(["header", "title", "label"]);
                    if h.is_empty() {
                        "Codex question".into()
                    } else {
                        h
                    }
                },
                question: field(["question", "prompt", "text"]),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|op| match op {
                        Value::String(s) => s.clone(),
                        other => other
                            .get("label")
                            .or_else(|| other.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                    })
                    .collect(),
                multi_select: ["multiSelect", "multi_select"]
                    .iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_bool))
                    .unwrap_or(false),
                option_descriptions: Vec::new(),
                allow_free_text: true,
                secret: false,
                default: None,
            };
            (wire_id, question)
        })
        .collect()
}

use crate::{Signal, send_signal, shutdown_child};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_approval_requests_correctly() {
        let (kind, summary, choices) = permissions::parse_approval_request(
            "item/commandExecution/requestApproval",
            &json!({"itemId": "c1", "command": "rm -rf /tmp/x"}),
        );
        assert_eq!(
            kind,
            komet_proto::PermissionKind::Command {
                cmdline: "rm -rf /tmp/x".into()
            }
        );
        assert_eq!(summary, "Run `rm -rf /tmp/x`");
        assert_eq!(choices.len(), 3);

        let (kind, summary, _) = permissions::parse_approval_request(
            "item/fileChange/requestApproval",
            &json!({"changes": [{"path": "/a.rs"}, {"path": "/b.rs"}]}),
        );
        assert_eq!(
            kind,
            komet_proto::PermissionKind::FileWrite {
                path: "/a.rs".into()
            }
        );
        assert_eq!(summary, "Write `/a.rs, /b.rs`");

        // Command as argv array joins with spaces.
        let (kind, summary, _) = permissions::parse_approval_request(
            "item/commandExecution/requestApproval",
            &json!({"command": ["git", "push", "--force"]}),
        );
        assert_eq!(
            kind,
            komet_proto::PermissionKind::Command {
                cmdline: "git push --force".into()
            }
        );
        assert_eq!(summary, "Run `git push --force`");
    }

    #[test]
    fn turn_router_never_revives_completed_turns() {
        let mut r = TurnRouter::default();
        r.note_completed("t-1");
        // The turn/start response arriving after turn/completed must not
        // resurrect the turn.
        r.adopt_started("t-1".into());
        assert_eq!(r.active, None);
        // Nor may a late turn/started notification.
        r.note_started("t-1".into());
        assert_eq!(r.active, None);

        r.note_started("t-2".into());
        assert_eq!(r.active.as_deref(), Some("t-2"));
        // A replacement started turn retires the stale one.
        r.note_started("t-3".into());
        assert_eq!(r.active.as_deref(), Some("t-3"));
        assert!(r.is_completed("t-2"));
    }
}
