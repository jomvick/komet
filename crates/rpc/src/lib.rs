//! komet-rpc — the typed control plane (UiRpc / ControlRpc) over WebSocket + in-memory
//! transports, plus the device-room relay transport ({s,k,to,from} frames — [`device_room`]).
//!
//! Framing: ndjson envelopes, one JSON object per WebSocket text message (or per line on
//! byte transports), matching the shape of komet's Effect RPC without the Effect runtime:
//!
//! - client → server: `{id, method, params}` to invoke, `{id, cancel: true}` to stop a stream;
//! - server → client: `{id, ok}` / `{id, err}` for unary calls,
//!   `{id, item}`* then `{id, done: true}` (or `{id, err}`) for streams.
//!
//! The server dispatches into an [`RpcService`]; the [`RpcClient`] offers `call` and
//! `subscribe`. Both ends run over any pair of string channels, so the in-memory transport
//! ([`memory_client`]) exercises the exact same code path as the WebSocket one.

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

mod client;
pub mod device_room;
pub mod ipc_token;
mod server;

pub use client::{RpcClient, connect_ws, connect_ws_for};
pub use device_room::{
    DeviceFrameHeader, DeviceLink, HostRelay, HostRelayConfig, LinkCache, LinkCacheConfig,
    NudgeHandler, StaticToken, TokenSource, decode_device_frame, device_room_ws_url,
    encode_device_frame,
};
pub use server::{
    SingleService, serve_connection, serve_ws_listener, serve_ws_listener_with_router,
};

/// RPC method names — single source of truth for both ends.
/// Full surface: docs/research/feature-inventory.md §2.
pub mod methods {
    pub const LIST_HARNESSES: &str = "ListHarnesses";
    /// Read installed CLI versions; query provider versions only with
    /// `{checkLatest: true}`.
    pub const GET_HARNESS_CLI_STATUS: &str = "GetHarnessCliStatus";
    /// Install or update an agent CLI using its configured official source.
    pub const MANAGE_HARNESS_CLI: &str = "ManageHarnessCli";
    /// Flip a harness's enablement on the target device (Settings → Agents);
    /// replies with the device's fresh `ListHarnesses` catalog.
    pub const SET_HARNESS_ENABLED: &str = "SetHarnessEnabled";
    /// Device-local custom ACP definitions (commands/args only; env values are not returned).
    pub const LIST_CUSTOM_ACP_AGENTS: &str = "ListCustomAcpAgents";
    pub const SAVE_CUSTOM_ACP_AGENT: &str = "SaveCustomAcpAgent";
    pub const REMOVE_CUSTOM_ACP_AGENT: &str = "RemoveCustomAcpAgent";
    pub const CHECK_CUSTOM_ACP_AGENT: &str = "CheckCustomAcpAgent";
    pub const LIST_CUSTOM_ACP_ACCOUNTS: &str = "ListCustomAcpAccounts";
    pub const ADD_CUSTOM_ACP_ACCOUNT: &str = "AddCustomAcpAccount";
    /// Agent-native extension inventory (skills / MCP servers / plugins found
    /// in each agent's own config files, read-only) merged with the komet
    /// overlay's effective enabled state per agent. No params; IPC-only.
    pub const LIST_HARNESS_EXTENSIONS: &str = "ListHarnessExtensions";
    /// Set or clear the komet overlay decision for one
    /// `(kind, harness, id)` extension — agent config files are never
    /// written. Params `{kind, harness, id, enabled}`; `enabled: null`
    /// clears the entry so the agent-native default applies again.
    pub const SET_HARNESS_EXTENSION_ENABLED: &str = "SetHarnessExtensionEnabled";
    /// Install a skill into Komet's isolated skills directory (`~/.komet/skills`)
    /// without touching any agent CLI's own config.
    pub const INSTALL_KOMET_SKILL: &str = "InstallKometSkill";
    /// Remove a Komet-installed skill from `~/.komet/skills` and clear its
    /// overlay entries.
    pub const REMOVE_KOMET_SKILL: &str = "RemoveKometSkill";
    /// Automation definitions are stored on the selected owning engine only.
    pub const LIST_AUTOMATIONS: &str = "ListAutomations";
    pub const SAVE_AUTOMATION: &str = "SaveAutomation";
    pub const SET_AUTOMATION_ENABLED: &str = "SetAutomationEnabled";
    pub const DELETE_AUTOMATION: &str = "DeleteAutomation";
    pub const RUN_AUTOMATION_NOW: &str = "RunAutomationNow";
    /// Internal owner-engine-only per-target dispatch; never relay-forwarded.
    pub const DISPATCH_AUTOMATION_TARGET: &str = "DispatchAutomationTarget";
    pub const LIST_AUTOMATION_RUNS: &str = "ListAutomationRuns";
    pub const WATCH_AUTOMATION_RUNS: &str = "WatchAutomationRuns";
    pub const LIST_MODELS: &str = "ListModels";
    pub const START_ORCHESTRATOR: &str = "StartOrchestrator";
    pub const APPROVE_ORCHESTRATOR_PLAN: &str = "ApproveOrchestratorPlan";
    pub const REJECT_ORCHESTRATOR_PLAN: &str = "RejectOrchestratorPlan";
    pub const GET_ORCHESTRATOR_STATUS: &str = "GetOrchestratorStatus";
    pub const SET_ORCHESTRATOR_PLANNER: &str = "SetOrchestratorPlanner";
    pub const LIST_COMMANDS: &str = "ListCommands";
    pub const QUEUE_COMMAND: &str = "QueueCommand";
    pub const WATCH_DOC_MESSAGES: &str = "WatchDocMessages";
    /// Live reasoning stream (issue #31): text deltas of the in-progress
    /// turn, never persisted to the doc. Params `{chatId}`.
    pub const WATCH_REASONING: &str = "WatchReasoning";
    /// Live activity stream of the in-progress turn, every frame tagged `kind`:
    /// `toolProgress` (what the CLI prints while a command runs),
    /// `subagentStatus` (one spawn feed's live tool count, the NAME of the tool
    /// it is on and its elapsed time, read off the host's own counters — never
    /// the child's tool arguments — emitted when a feed changes, not per delta),
    /// and `compaction` (a boundary's progress, sizes only — never its recap).
    /// Ephemeral by construction — never journaled, never folded, never replayed.
    /// Params `{chatId}`.
    pub const WATCH_ACTIVITY: &str = "WatchActivity";
    /// Per-tool request/response detail rebuilt from the run journal
    /// (issue #10, complement of #31). Params `{chatId, partId}`.
    pub const GET_TOOL_DETAIL: &str = "GetToolDetail";
    /// One subagent's transcript, projected from the host's run journal — there
    /// is no child doc, the journal is the only copy of a child's content.
    /// Params `{chatId, parentToolUseId, afterSeq?}`. Replies as a stream of
    /// `{seq, phase: "replay"|"live", event}` frames (subscribe-then-replay, so
    /// `seq` dedupes the overlap), ending at the run's `Done`; or, when this
    /// host never ran the chat, a single `{status: "unavailable", reason}` value
    /// — never an empty transcript, which would read as "the subagent said
    /// nothing".
    pub const WATCH_SUBAGENT: &str = "WatchSubagent";
    /// A compaction recap rebuilt from the host's run journal — the doc carries
    /// only its size and whether one exists, so a summary line that opens needs
    /// this fetch. Params `{chatId, compactionId}`. Answer is `ok` with `text`,
    /// or `unavailable` with a reason (the journal is host-local: a device
    /// without it has nothing to offer, and an empty string would read as "the
    /// agent summarized nothing").
    pub const GET_COMPACTION_SUMMARY: &str = "GetCompactionSummary";
    /// Trigger a Komet-managed session compaction: snapshots durable project
    /// state into `komet-memory`, records a compaction boundary in the chat
    /// doc, and resets the active context window for the next turn.
    /// Params `{chatId}`. Reply `{status, compactionId, snapshotSaved,
    /// snapshotFactId, tokensBefore}`.
    pub const COMPACT_SESSION: &str = "CompactSession";
    /// Nudge every open room client to verify liveness NOW (window focus,
    /// app foregrounded). No params; IPC-only. Each room ignores the hint
    /// unless it has been broadcast-quiet ≥30s, so this is cheap to spam.
    pub const PROBE_SYNC: &str = "ProbeSync";
    /// Live sync introspection (`komet sync` / debug surfaces): per-room
    /// connection state, last pushed-frame/ack ages, rejoin/probe/resync
    /// counters for the workspace room and every open chat doc. No params;
    /// IPC-only.
    pub const SYNC_STATUS: &str = "SyncStatus";
    /// Credential readiness (`tokenConfigured`) as a live watch. Deliberately
    /// a different method from [`Self::SYNC_STATUS`]: that one is a unary
    /// room-stats read (`komet sync status`), while this one never sends
    /// `done` — a client that took the stream for a reply would hang forever.
    /// No params; IPC-only. The first frame arrives immediately.
    pub const WATCH_SYNC_CREDENTIALS: &str = "WatchSyncCredentials";
    /// s2→chat2 migration inventory (`komet sync status --legacy` /
    /// `komet sync migrate --dry-run`): registry chats still on roomGen < 2,
    /// with per-chat host/local-doc flags. Params: none; IPC-only.
    pub const SYNC_LEGACY: &str = "SyncLegacy";
    /// Drive the s2→chat2 migration on demand (`komet sync migrate`): opens
    /// each legacy chat this device hosts so the quiet-seed flips it, then
    /// waits (bounded) and reports per-chat outcomes. Params `{dryRun?}`;
    /// IPC-only.
    pub const SYNC_MIGRATE: &str = "SyncMigrate";
    pub const WATCH_CHATS: &str = "WatchChats";
    pub const WATCH_DEVICES: &str = "WatchDevices";
    pub const WATCH_SESSIONS: &str = "WatchSessions";
    /// Spaces registry (device+folder pairs) from the workspace doc.
    pub const WATCH_SPACES: &str = "WatchSpaces";
    /// Entity mutations against the workspace doc (feature-inventory §2 DataRpc).
    /// Params are tagged `{op: createChat|createSpace|renameSpace|deleteSpace|
    /// renameChat|setChatArchived|deleteChat|renameDevice|markChatSeen, …}`.
    pub const MUTATE: &str = "Mutate";
    /// This engine's identity → `{deviceId}` (IPC-only; never relay-forwarded —
    /// the answer is about whichever engine you are directly connected to).
    pub const LOCAL_DEVICE: &str = "LocalDevice";
    /// This engine runtime's fixed device and workspace identity.
    pub const ENGINE_INFO: &str = "EngineInfo";
    /// Readiness barrier for the engine runtime. The call completes once stores
    /// and journals are assembled, or fails with the assembly error.
    pub const ENGINE_READY: &str = "EngineReady";
    /// Ask a headless IPC owner to drain its runtime and exit successfully.
    /// Headed IPC owners do not implement this method: closing another app's
    /// engine behind its windows would leave that process unusable.
    pub const STOP_ENGINE: &str = "StopEngine";
    /// One-time local→synced profile import: what's importable (unary).
    pub const LOCAL_IMPORT_STATUS: &str = "LocalImportStatus";
    /// One-time local→synced profile import: run it (stream of progress items).
    pub const IMPORT_LOCAL_WORKSPACE: &str = "ImportLocalWorkspace";
    // Repos / worktrees / folders (ControlRpc, relay-forwardable).
    pub const LIST_REPOS: &str = "ListRepos";
    pub const ADD_REPO: &str = "AddRepo";
    pub const CLONE_REPO: &str = "CloneRepo";
    pub const CREATE_REPO: &str = "CreateRepo";
    pub const LIST_BRANCHES: &str = "ListBranches";
    pub const LIST_REFS: &str = "ListRefs";
    /// Titlebar GitHub control data for a checkout (`Option<GitHubStatus>`):
    /// repo URL, branch, the branch's PR + checks, recent commits, diff stats.
    pub const GET_GITHUB_STATUS: &str = "GetGitHubStatus";
    /// Read staged and unstaged paths for the Source Control composer.
    pub const GET_GIT_WORKING_TREE: &str = "GetGitWorkingTree";
    /// Stage/unstage explicit relative paths and commit the confirmed index.
    pub const GIT_STAGE_PATHS: &str = "GitStagePaths";
    pub const GIT_UNSTAGE_PATHS: &str = "GitUnstagePaths";
    pub const GIT_COMMIT: &str = "GitCommit";
    pub const OPEN_PROJECT: &str = "OpenProject";
    pub const LIST_GIT_HISTORY: &str = "ListGitHistory";
    /// Update remote-tracking refs without changing HEAD, the index, or files.
    pub const FETCH_ALL: &str = "FetchAll";
    pub const SWITCH_REF: &str = "SwitchRef";
    pub const LIST_FOLDERS: &str = "ListFolders";
    /// Fuzzy relative-path search rooted in a known chat or space checkout.
    pub const SEARCH_FILES: &str = "SearchFiles";
    // Device-local workspace filesystem operations. All are relay-forwardable;
    // WatchWorkspaceFiles is the only streaming method in this group.
    pub const LIST_WORKSPACE_DIRECTORY: &str = "ListWorkspaceDirectory";
    pub const SEARCH_WORKSPACE_FILES: &str = "SearchWorkspaceFiles";
    pub const READ_WORKSPACE_FILE: &str = "ReadWorkspaceFile";
    pub const WRITE_WORKSPACE_FILE: &str = "WriteWorkspaceFile";
    pub const WATCH_WORKSPACE_FILES: &str = "WatchWorkspaceFiles";
    pub const CREATE_WORKTREE: &str = "CreateWorktree";
    pub const DELETE_WORKTREE: &str = "DeleteWorktree";
    // Terminals (ControlRpc, relay-forwardable; SubscribeTerminal streams).
    pub const OPEN_TERMINAL: &str = "OpenTerminal";
    pub const SUBSCRIBE_TERMINAL: &str = "SubscribeTerminal";
    pub const WRITE_TERMINAL: &str = "WriteTerminal";
    pub const RESIZE_TERMINAL: &str = "ResizeTerminal";
    pub const CLOSE_TERMINAL: &str = "CloseTerminal";
    // Terminal read surface (ControlRpc, relay-forwardable — the terminal lives
    // on the device that owns the PTY). Agents never write to terminals.
    pub const LIST_TERMINALS: &str = "ListTerminals";
    pub const READ_TERMINAL_SCREEN: &str = "ReadTerminalScreen";
    pub const READ_TERMINAL_TAIL: &str = "ReadTerminalTail";
    pub const READ_TERMINAL_DELTA: &str = "ReadTerminalDelta";
    /// Checkout-diff stream for the target device's chats (DataRpc,
    /// relay-forwardable — diffs are produced where the checkout lives).
    pub const WATCH_CHECKOUT_DIFFS: &str = "WatchCheckoutDiffs";
    pub const GET_CHECKOUT_DIFF: &str = "GetCheckoutDiff";
    pub const GET_CHECKOUT_FILE_DIFF_TEXT: &str = "GetCheckoutFileDiffText";
    /// Explicit repository state for a checkout (branch, dirty counts, or the
    /// typed reason Git could not answer). Relay-forwarded to the owner.
    pub const GET_GIT_CHECKOUT_STATE: &str = "GetGitCheckoutState";
    // Agent accounts (ControlRpc, relay-forwardable — CLI logins are per-device).
    pub const LIST_AGENT_ACCOUNTS: &str = "ListAgentAccounts";
    /// Settings › Usage (issue #53): selected agents' provider quotas joined
    /// with Komet-measured token totals. Route to the target device.
    pub const GET_USAGE_REPORT: &str = "GetUsageReport";
    pub const ACTIVATE_AGENT_ACCOUNT: &str = "ActivateAgentAccount";
    pub const FORGET_AGENT_ACCOUNT: &str = "ForgetAgentAccount";
    pub const START_AGENT_LOGIN: &str = "StartAgentLogin";
    pub const COMPLETE_AGENT_LOGIN: &str = "CompleteAgentLogin";
    pub const POLL_AGENT_LOGIN: &str = "PollAgentLogin";
    pub const CANCEL_AGENT_LOGIN: &str = "CancelAgentLogin";
    // Uploads / attachments (ControlRpc, relay-forwardable — target the chat's host device).
    pub const UPLOAD_CHUNK: &str = "UploadChunk";
    pub const UPLOAD_COMMIT: &str = "UploadCommit";
    pub const READ_ATTACHMENT_CHUNK: &str = "ReadAttachmentChunk";
    /// Lazy full-tool-output fetch from the parked sidecar by doc-resident ref
    /// (chat2-sync A3). Edge-direct from any device — never relay-forwarded.
    pub const FETCH_TOOL_BLOB: &str = "FetchToolBlob";
    // Updates (ControlRpc, relay-forwardable — a device reports/applies its own
    // binary's update). Stream: current UpdateStatus, then every change.
    pub const UPDATE_STATUS: &str = "UpdateStatus";
    /// Wake the release checker immediately (manual "Check for updates").
    pub const CHECK_UPDATE: &str = "CheckUpdate";
    /// Download + apply the newest release on the target device (symlink-managed
    /// installs; the service restart is scheduled after the reply flushes).
    pub const APPLY_UPDATE: &str = "ApplyUpdate";
    /// Retrieve context & token usage metrics for a session thread.
    pub const GET_CONTEXT_USAGE: &str = "GetContextUsage";
    // MCP external servers (ControlRpc, relay-forwardable — each device owns
    // its local registry). Replies are secret-free (PublicMcpServerConfig):
    // secret VALUES flow in via SaveMcpServer only, never back out.
    pub const LIST_MCP_SERVERS: &str = "ListMcpServers";
    pub const GET_MCP_SERVER: &str = "GetMcpServer";
    pub const SAVE_MCP_SERVER: &str = "SaveMcpServer";
    pub const DELETE_MCP_SERVER: &str = "DeleteMcpServer";
    pub const SET_MCP_SERVER_ENABLED: &str = "SetMcpServerEnabled";
    pub const TEST_MCP_SERVER: &str = "TestMcpServer";
    pub const LIST_MCP_TOOLS: &str = "ListMcpTools";
    pub const WATCH_MCP_STATUS: &str = "WatchMcpStatus";
    // Credential vault (built-in browser + Settings → Vault). Device-local
    // like the MCP registry: the encrypted store and its OS-keyring master
    // key live on this machine only. Replies carry login METADATA
    // (VaultLoginMeta) — the password flows out solely via VaultRevealLogin,
    // an explicit user action, and via VaultLoginsForUrl secret-free.
    pub const VAULT_STATUS: &str = "VaultStatus";
    pub const VAULT_LIST_LOGINS: &str = "VaultListLogins";
    pub const VAULT_LOGINS_FOR_URL: &str = "VaultLoginsForUrl";
    pub const VAULT_SAVE_LOGIN: &str = "VaultSaveLogin";
    pub const VAULT_DELETE_LOGIN: &str = "VaultDeleteLogin";
    pub const VAULT_REVEAL_LOGIN: &str = "VaultRevealLogin";
    // Origin-checked secret release for browser autofill: the password only
    // leaves the store when the page origin matches the saved site.
    pub const VAULT_SECRET_FOR: &str = "VaultSecretFor";
    // Composio Platform sessions and connected accounts are local to the
    // device. Project API keys are accepted only on SaveComposioApiKey and
    // never returned by the RPC surface.
    pub const GET_COMPOSIO_STATUS: &str = "GetComposioStatus";
    pub const SAVE_COMPOSIO_API_KEY: &str = "SaveComposioApiKey";
    pub const DELETE_COMPOSIO_API_KEY: &str = "DeleteComposioApiKey";
    pub const SEARCH_COMPOSIO_INTEGRATIONS: &str = "SearchComposioIntegrations";
    pub const LIST_COMPOSIO_ACCOUNTS: &str = "ListComposioAccounts";
    pub const LIST_COMPOSIO_TOOLS: &str = "ListComposioTools";
    pub const CONNECT_COMPOSIO_INTEGRATION: &str = "ConnectComposioIntegration";
    pub const DISCONNECT_COMPOSIO_ACCOUNT: &str = "DisconnectComposioAccount";
    // Environments — remote workspaces backed by their own sync server. All are
    // local-connection only: an environment connection cannot manage the list.
    pub const LIST_ENVIRONMENTS: &str = "ListEnvironments";
    /// Stream of `Vec<Environment>`: current list, then every add/remove.
    pub const WATCH_ENVIRONMENTS: &str = "WatchEnvironments";
    /// `{link}` — decode + probe + persist + start the runtime.
    pub const ADD_ENVIRONMENT: &str = "AddEnvironment";
    /// `{id, purge}` — forget one (optionally delete its docs mirror).
    pub const REMOVE_ENVIRONMENT: &str = "RemoveEnvironment";
    /// `{link}` — decode only, for the paste preview: `{label, url}`.
    pub const PREVIEW_ENVIRONMENT: &str = "PreviewEnvironment";
    // Project transfer — copy one project folder between workspaces (this
    // machine ⇄ a paired one, or between two paired ones). Device-local: the
    // folder, the archive and the checksum all live on the addressed device.
    /// `{path}` → plan preview (files, bytes, ignored files, secrets, git
    /// state, warnings). Nothing is written.
    pub const PROJECT_TRANSFER_PLAN: &str = "ProjectTransferPlan";
    /// `{path, includeSecrets}` → `{transferId, files, bytes, sha256}`: build
    /// the archive in a staging file and announce it.
    pub const PROJECT_EXPORT_OPEN: &str = "ProjectExportOpen";
    /// `{transferId, offset, maxBytes?}` → `{data, nextOffset, done}`.
    pub const PROJECT_EXPORT_CHUNK: &str = "ProjectExportChunk";
    /// `{name, bytes, sha256}` → `{transferId}`: reserve a staging file.
    pub const PROJECT_IMPORT_BEGIN: &str = "ProjectImportBegin";
    /// `{transferId, offset, data}` → `{received}` (idempotent per range).
    pub const PROJECT_IMPORT_CHUNK: &str = "ProjectImportChunk";
    /// `{transferId, basePath, name}` → `{path}`: verify, extract safely, and
    /// return the created folder (the caller registers the space).
    pub const PROJECT_IMPORT_COMMIT: &str = "ProjectImportCommit";
    /// `{transferId}` — drop a staged archive/import.
    pub const PROJECT_TRANSFER_CANCEL: &str = "ProjectTransferCancel";
    /// `{remote, branch?, basePath, name}` → `{path}`: git-mode import — the
    /// destination clones the remote at the branch instead of receiving the
    /// archive. No project bytes cross the wire.
    pub const PROJECT_CLONE: &str = "ProjectClone";
    /// `{id}` — re-encode the pairing link for one environment: `{link}`. Only
    /// the engine holds the bearer (every other reply is redacted), so copying a
    /// link has to go through it.
    pub const ENVIRONMENT_LINK: &str = "EnvironmentLink";
    // Project memory (issue #78) — the index is device-local: settings,
    // per-project controls and forget all live on the machine that owns
    // the store, so every method is local-connection only.
    /// Status + project list for Settings → Memory: `{available, enabled,
    /// retentionDays, dir, events, chats, bytes, fts, untrackedChats,
    /// projects[]}`.
    pub const GET_MEMORY_STATUS: &str = "GetMemoryStatus";
    /// `{enabled}` — global kill switch (recording + briefing injection).
    pub const SET_MEMORY_ENABLED: &str = "SetMemoryEnabled";
    /// `{projectId, enabled}` — per-project recording switch.
    pub const SET_MEMORY_PROJECT_ENABLED: &str = "SetMemoryProjectEnabled";
    /// `{projectId, exclusions}` — per-project path glob exclusions.
    pub const SET_MEMORY_PROJECT_EXCLUSIONS: &str = "SetMemoryProjectExclusions";
    /// `{projectId}` — delete one project's derived memory (tombstoned).
    pub const FORGET_MEMORY_PROJECT: &str = "ForgetMemoryProject";
    /// Wipe all derived memory across projects (settings kept).
    pub const FORGET_ALL_MEMORY: &str = "ForgetAllMemory";
    /// Replay every journal into the index — the explicit "index history"
    /// action; pre-feature history is never indexed silently.
    pub const IMPORT_MEMORY_HISTORY: &str = "ImportMemoryHistory";
    /// `{projectId, chatId?, includeStale?, limit?}` — typed facts with provenance.
    pub const GET_MEMORY_FACTS: &str = "GetMemoryFacts";
    /// `{id}` — forget one retained fact.
    pub const FORGET_MEMORY_FACT: &str = "ForgetMemoryFact";
    /// `{id, confirmed}` — explicitly promote one fact to device-global scope.
    pub const PROMOTE_MEMORY_FACT: &str = "PromoteMemoryFact";
    /// `{projectId, destination}` — one-way Obsidian Markdown export.
    pub const EXPORT_MEMORY_OBSIDIAN: &str = "ExportMemoryObsidian";
    /// `{projectId, limit?}` — bounded project graph for the native memory panel.
    pub const GET_MEMORY_PROJECT_GRAPH: &str = "GetMemoryProjectGraph";
    /// `{projectId, limit?}` — per-agent project activity timeline.
    pub const GET_MEMORY_ACTIVITY: &str = "GetMemoryActivity";
    /// Browser visible → agent (spec 2026-11-24, IPC-only, jamais relay-forwarded) :
    /// `{max?}` → `{jobs: [BrowserJob]}` — draine la file de jobs d'outils
    /// `browser_*` destinés à la surface visible. Seul l'exécuteur UI local
    /// (l'app qui affiche le Browser) doit appeler.
    pub const POLL_BROWSER_JOBS: &str = "PollBrowserJobs";
    /// `{jobId, ok, value}` — résultat d'exécution d'un job browser ; complète
    /// le handler MCP en attente (voir `engine/src/browser_bridge.rs`).
    pub const BROWSER_JOB_RESULT: &str = "BrowserJobResult";
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("unknown method: {0}")]
    UnknownMethod(String),
    #[error("bad params: {0}")]
    BadParams(String),
    /// The request is well-formed but this engine/agent cannot honor it
    /// (e.g. an overlay toggle for an agent with no launch mediation).
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Failed(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("connection closed")]
    Closed,
}

/// A client-originated frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub params: serde_json::Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel: bool,
}

/// A server-originated frame. Exactly one of `ok` / `err` / `item` / `done` is meaningful.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

/// What a service returns for one invocation.
pub enum RpcReply {
    /// Unary response — sent as `{id, ok}`.
    Value(serde_json::Value),
    /// Stream — each item sent as `{id, item}`, then `{id, done: true}` when it ends.
    Stream(BoxStream<'static, serde_json::Value>),
}

impl RpcReply {
    /// Serialize a value into a unary reply.
    pub fn value<T: Serialize>(value: &T) -> Result<Self, RpcError> {
        serde_json::to_value(value)
            .map(RpcReply::Value)
            .map_err(|e| RpcError::Failed(format!("serialize response: {e}")))
    }
}

/// Server-side dispatch: one implementation serves every transport.
#[async_trait]
pub trait RpcService: Send + Sync + 'static {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError>;
}

/// Server-side selection of the service that answers one connection.
///
/// The UI keeps a single IPC port for every environment: the environment id rides the
/// WebSocket query (`?env=`) and the router resolves it once per connection. An
/// unresolvable id closes the connection — it never falls back to the local workspace.
#[async_trait]
pub trait ServiceRouter: Send + Sync {
    async fn service_for(&self, env: Option<String>) -> Result<Arc<dyn RpcService>, String>;
}

/// Deserialize typed params out of the envelope's `params` value.
pub fn parse_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))
}

/// Spawn an in-memory server for `service` and return a connected client.
/// Same envelopes, same dispatch loop as the WebSocket path — the in-process UI
/// transport (ARCHITECTURE §1 "zero serialization shortcuts").
pub fn memory_client(service: Arc<dyn RpcService>) -> RpcClient {
    let (client_out, server_in) = tokio::sync::mpsc::channel::<String>(256);
    let (server_out, client_in) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(serve_connection(service, server_out, server_in));
    RpcClient::new(client_out, client_in)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    struct TestService;

    #[async_trait]
    impl RpcService for TestService {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            match method {
                "Echo" => Ok(RpcReply::Value(params)),
                "Count" => {
                    let n = params.get("n").and_then(|v| v.as_u64()).unwrap_or(0);
                    Ok(RpcReply::Stream(
                        futures::stream::iter((0..n).map(|i| serde_json::json!(i))).boxed(),
                    ))
                }
                "Never" => Ok(RpcReply::Stream(futures::stream::pending().boxed())),
                "Boom" => Err(RpcError::Failed("boom".into())),
                other => Err(RpcError::UnknownMethod(other.into())),
            }
        }
    }

    #[tokio::test]
    async fn memory_call_stream_and_error() {
        let client = memory_client(Arc::new(TestService));

        let echoed = client
            .call("Echo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert_eq!(echoed, serde_json::json!({"x": 1}));

        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 3}))
            .await
            .unwrap();
        let mut seen = Vec::new();
        while let Some(v) = items.recv().await {
            seen.push(v);
        }
        assert_eq!(
            seen,
            vec![
                serde_json::json!(0),
                serde_json::json!(1),
                serde_json::json!(2)
            ]
        );

        let err = client
            .call("Boom", serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::Failed(m) if m == "boom"));
    }

    const TOKEN: &str = "test-ipc-token";

    #[tokio::test]
    async fn websocket_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(
            listener,
            Arc::new(TestService),
            TOKEN.into(),
        ));

        let client = connect_ws(&format!("ws://127.0.0.1:{port}"), TOKEN)
            .await
            .unwrap();
        let echoed = client
            .call("Echo", serde_json::json!("hello"))
            .await
            .unwrap();
        assert_eq!(echoed, serde_json::json!("hello"));

        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 2}))
            .await
            .unwrap();
        assert_eq!(items.recv().await, Some(serde_json::json!(0)));
        assert_eq!(items.recv().await, Some(serde_json::json!(1)));
        assert_eq!(items.recv().await, None);
    }

    #[tokio::test]
    async fn handshake_with_origin_header_is_rejected() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(
            listener,
            Arc::new(TestService),
            TOKEN.into(),
        ));

        // A browser page opening ws://127.0.0.1:{port} always sends Origin;
        // the server must refuse the handshake before serving any RPC.
        let mut req = format!("ws://127.0.0.1:{port}")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        req.headers_mut()
            .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
        let result = tokio_tungstenite::connect_async(req).await;
        assert!(
            result.is_err(),
            "handshake carrying an Origin header must be rejected"
        );

        // A native viewport (no Origin) still connects and can call RPC — the
        // reject must not be a blanket denial.
        let client = connect_ws(&format!("ws://127.0.0.1:{port}"), TOKEN)
            .await
            .unwrap();
        let echoed = client.call("Echo", serde_json::json!("ok")).await.unwrap();
        assert_eq!(echoed, serde_json::json!("ok"));
    }

    // Audit finding 5: another local user can reach 127.0.0.1, so a connection
    // without the token from the private token file must not be served.
    #[tokio::test]
    async fn handshake_without_the_right_token_is_rejected() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_ws_listener(
            listener,
            Arc::new(TestService),
            TOKEN.into(),
        ));
        let url = format!("ws://127.0.0.1:{port}");

        let bare = tokio_tungstenite::connect_async(url.as_str()).await;
        assert!(
            bare.is_err(),
            "a handshake without a token must be rejected"
        );

        for wrong in ["Bearer ", "Bearer wrong", "test-ipc-token"] {
            let mut req = url.as_str().into_client_request().unwrap();
            req.headers_mut()
                .insert("authorization", wrong.parse().unwrap());
            let result = tokio_tungstenite::connect_async(req).await;
            assert!(result.is_err(), "{wrong:?} must be rejected");
        }

        assert!(connect_ws(&url, "wrong").await.is_err());
        let client = connect_ws(&url, TOKEN).await.unwrap();
        let echoed = client.call("Echo", serde_json::json!("ok")).await.unwrap();
        assert_eq!(echoed, serde_json::json!("ok"));
    }

    #[test]
    fn ipc_token_file_is_private_and_fresh_per_launch() {
        let dir = tempfile::tempdir().unwrap();
        let first = ipc_token::publish(dir.path(), 27654).unwrap();
        assert_eq!(ipc_token::read(dir.path(), 27654).unwrap(), first.token());
        assert!(
            first.token().len() >= 64,
            "token must carry at least 244 random bits"
        );

        let second = ipc_token::publish(dir.path(), 27654).unwrap();
        assert_ne!(first.token(), second.token());
        assert_eq!(ipc_token::read(dir.path(), 27654).unwrap(), second.token());

        // Engines on other ports (two devices on one machine) keep their own.
        let other = ipc_token::publish(dir.path(), 27802).unwrap();
        assert_ne!(other.token(), second.token());
        assert_eq!(ipc_token::read(dir.path(), 27654).unwrap(), second.token());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| {
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777
            };
            assert_eq!(mode(&ipc_token::path(dir.path(), 27654)), 0o600);
            assert_eq!(mode(dir.path()), 0o700);
        }
    }

    // The token is only ever sent to this machine's engine.
    #[test]
    fn loopback_port_is_extracted_only_for_local_urls() {
        assert_eq!(
            ipc_token::loopback_port("ws://127.0.0.1:27654"),
            Some(27654)
        );
        assert_eq!(
            ipc_token::loopback_port("ws://localhost:27801/"),
            Some(27801)
        );
        assert_eq!(ipc_token::loopback_port("ws://[::1]:27654"), Some(27654));
        assert_eq!(
            ipc_token::loopback_port("ws://attacker.example:27654"),
            None
        );
        assert_eq!(
            ipc_token::loopback_port("ws://127.0.0.1.attacker.example:27654"),
            None
        );
        assert_eq!(
            ipc_token::loopback_port("ws://localhost@attacker.example:27654"),
            None
        );
        assert_eq!(ipc_token::loopback_port("wss://127.0.0.1:27654"), None);
        assert_eq!(ipc_token::loopback_port("ws://127.0.0.1"), None);
    }

    #[test]
    fn stopping_an_engine_removes_only_its_own_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let old = ipc_token::publish(dir.path(), 27654).unwrap();
        let current = ipc_token::publish(dir.path(), 27654).unwrap();
        // The replaced engine stopping must not delete the current token.
        drop(old);
        assert_eq!(ipc_token::read(dir.path(), 27654).unwrap(), current.token());
        drop(current);
        assert!(!ipc_token::path(dir.path(), 27654).exists());
    }

    #[test]
    fn missing_ipc_token_file_reports_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = ipc_token::read(dir.path(), 27654).unwrap_err();
        assert!(err.to_string().contains("ipc-27654.token"), "{err}");
    }

    #[tokio::test]
    async fn dropping_stream_receiver_cancels_server_side() {
        let client = memory_client(Arc::new(TestService));
        let items = client
            .subscribe("Never", serde_json::Value::Null)
            .await
            .unwrap();
        drop(items);
        // The next unary call still works — the dead stream didn't wedge the connection.
        let echoed = client.call("Echo", serde_json::json!(2)).await.unwrap();
        assert_eq!(echoed, serde_json::json!(2));
    }
}
