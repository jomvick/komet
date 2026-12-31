//! EngineRpc — the engine-side `RpcService`: sessions + docs + the workspace-doc
//! entity surface.
//!
//! Methods (feature-inventory §2):
//! - `ListHarnesses` → `[HarnessDescriptor]`
//! - `ListModels {harness}` → `[Model]`
//! - `QueueCommand {chatId, command}` → `{commandId}` (durable doc command)
//! - `WatchDocMessages {chatId}` → stream of joined `SessionMessageEntry[]`,
//!   re-emitted on every doc change
//! - `WatchChats` / `WatchDevices` → streams of the workspace doc's entity rows
//! - `WatchSessions` → stream of `Session[]`: this engine's live statuses merged with
//!   remote devices' workspace session rows
//! - `Mutate {op, …}` → `{ok}` — workspace entity mutations (createChat, renameChat,
//!   setChatArchived, setChatPinned, deleteChat, renameDevice, markChatSeen)
//! - `EngineInfo` → `{deviceId, workspaceScope}` — this runtime's fixed identity
//!   and data boundary (never forwarded)
//! - `LocalDevice` → `{deviceId}` — legacy engine identity (never forwarded)
//! - SyncStatus: reports whether a self-hosted bearer is configured.
//! - Repos (§3.5): `ListRepos`, `AddRepo {path}`, `CloneRepo {url}`,
//!   `CreateRepo {name}`, `ListBranches {repoPath}` (default branch first),
//!   `ListFolders {path?}`, `CreateWorktree {repoPath, branch}`, `DeleteWorktree
//!   {repoPath, worktreePath}`, `OpenProject {repoPath, target}`; `WatchCheckoutDiffs`
//!   → stream of `CheckoutDiff[]`
//! - Terminals (§3.4): `OpenTerminal {chatId?, spaceId?, cols, rows}` → `TerminalSession`,
//!   `SubscribeTerminal {terminalId, afterSeq?}` → stream of `TerminalEvent`
//!   (replay then live tail), `WriteTerminal {terminalId, data}`, `ResizeTerminal`,
//!   `CloseTerminal`. Read surface: `ListTerminals` →
//!   `{terminals: TerminalInfo[]}`, `ReadTerminalScreen {terminalId}` →
//!   `TerminalScreen`, `ReadTerminalTail {terminalId, lines}` →
//!   `TerminalTail`, `ReadTerminalDelta {terminalId, sinceSeq}` →
//!   `TerminalDelta`. Agents list and read every terminal over MCP but never
//!   write to one (see `crate::terminals` and docs/security.md). Terminal ownership
//!   remains scoped to the device that hosts the engine.
//! - Agent accounts (§3.7): `ListAgentAccounts {usageMode?, forceUsage?}` →
//!   `AgentAccountsSnapshot`, `ActivateAgentAccount`/`ForgetAgentAccount`
//!   `{harness, accountId}` → snapshot, `StartAgentLogin {harness}` →
//!   `{loginId, url, mode}`, `CompleteAgentLogin {loginId, code}` → snapshot,
//!   `PollAgentLogin {loginId}`, `CancelAgentLogin {loginId}`.
//! - Uploads (§3.7): `UploadChunk {uploadId, data, seq?}`,
//!   `UploadCommit {uploadId, fileName}` → `{path}`,
//!   `ReadAttachmentChunk {path, offset}` → `{name, mimeType, data, nextOffset,
//!   done}` (path-jailed to the uploads dir + workspace-known chat cwds).
//!
//! ## Device-addressed routing (`targetDeviceId`, feature-inventory §2.1)
//!
//! ControlRpc methods are relay-forwardable: params may carry `targetDeviceId`. When it
//! names another device, the call is forwarded verbatim over that device's relay DO via
//! the [`LinkCache`] — the remote engine sees its own id and handles locally, so the
//! forward can never loop. Streaming methods are proxied by re-subscribing remotely and
//! piping items. To make another method device-addressable, nothing per-method is needed
//! beyond listing it in [`forwardable`] (and [`is_stream_method`] if it streams);
//! handlers stay transport-agnostic. Currently routed: `ListHarnesses`, `ListModels`,
//! `QueueCommand`, `WatchDocMessages`, `WatchReasoning`, and `GetToolDetail`.

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::sync::watch;

use komet_doc::{MessagePart, SessionCommandPayload};
use komet_proto::{AgentEvent, ChatConfig, EngineInfo, HarnessId, ToolCall, WorkspaceScope};
use komet_rpc::{LinkCache, RpcError, RpcReply, RpcService, methods, parse_params};

use crate::agent_accounts::AgentAccounts;
use crate::auth::Auth;
use crate::diff_sync::CheckoutDiffSync;
use crate::doc_host::DocHost;
use crate::mcp::{McpRegistry, McpSecretStore, McpServerConfig, McpStatus};
use crate::registry::HarnessRegistry;
use crate::repos::{Repos, home_dir};
use crate::sessions::SessionsEngine;
use crate::terminals::Terminals;
use crate::uploads::Uploads;
use crate::workspace_host::WorkspaceHost;

const FILE_SEARCH_RPC_TIMEOUT: Duration = Duration::from_secs(6);
const FILE_SEARCH_FEATURED_PATHS: usize = 32;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatParams {
    chat_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListModelsParams {
    harness: HarnessId,
    #[serde(default)]
    force: bool,
    /// Chat project cwd for command discovery; absent = the engine's HOME.
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetHarnessEnabledParams {
    harness: HarnessId,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveCustomAcpAgentParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomAcpAccountParams {
    agent_id: String,
}

// ---------------------------------------------------------------------------
// Agent-native extensions (skills / MCP / plugins). The inventory is read-only
// (`komet_harness::ext::scan`); enablement lives only in komet's overlay file.
#[derive(Debug, serde::Serialize)]
struct ExtListEntry {
    #[serde(flatten)]
    item: komet_harness::ext::ExtItem,
    /// Agent slug → effective enabled state for that agent (overlay decision,
    /// else the agent-native hint, else `true`).
    enabled: BTreeMap<String, bool>,
    /// Agent slug → reason this (kind, agent) row is read-only: komet has no
    /// launch-time mediation for it, so a toggle would silently do nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    read_only: BTreeMap<String, String>,
    /// Agent slugs holding an explicit overlay decision — the UI marks these
    /// rows "modified" and offers a reset (`enabled: null`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modified: Vec<String>,
}

/// Why a (kind, origin, agent) extension row cannot be toggled, if it cannot.
/// `None` means the overlay decision is actually applied at launch.
///
/// Komet-owned MCPs never touch the agent's native config — komet filters
/// them out of the injected `mcpServers` set at launch — but that only
/// happens for agents komet actually injects into (`supports_dynamic_mcp`).
fn ext_row_readonly(
    kind: komet_harness::ext::ExtKind,
    origin: komet_harness::ext::Origin,
    agent: HarnessId,
) -> Option<String> {
    match kind {
        komet_harness::ext::ExtKind::McpServer => match origin {
            komet_harness::ext::Origin::Komet => {
                let (supported, reason) = komet_harness::capabilities::supports_dynamic_mcp(agent);
                (!supported).then(|| reason.to_string())
            }
            komet_harness::ext::Origin::External => {
                let (supported, reason) = komet_harness::capabilities::mediates_native_mcp(agent);
                (!supported).then(|| reason.to_string())
            }
        },
        komet_harness::ext::ExtKind::Skill => match origin {
            komet_harness::ext::Origin::Komet => None,
            komet_harness::ext::Origin::External => {
                Some("Managed in agent CLI config.".to_string())
            }
        },
        // Plugins are inventoried read-only for now.
        _ => Some("Plugins are managed in agent CLI config.".to_string()),
    }
}

/// Effective enabled state for one (item, agent) row — what launch will
/// actually do, not just the overlay resolution:
/// - komet MCPs additionally require the registry `enabled` flag: a
///   registry-disabled server never reaches `prepare_mcp_for_run`, so an
///   overlay `true` cannot resurrect it;
/// - external MCPs on OpenCode/Devin are disabled at launch unless the
///   overlay explicitly enables them — the native hint does not apply there.
fn ext_effective_enabled(
    item: &komet_harness::ext::ExtItem,
    agent: HarnessId,
    overlay: &komet_harness::ext::ExtOverlay,
) -> Option<bool> {
    use komet_harness::ext::{ExtKind, Origin};
    if !item.available_to(agent) {
        return None;
    }
    if item.kind == ExtKind::McpServer {
        match item.origin {
            Origin::Komet => {
                return Some(
                    item.hint_for(agent).unwrap_or(true)
                        && overlay.decision(item.kind, item.origin, agent, &item.id) != Some(false),
                );
            }
            Origin::External if matches!(agent, HarnessId::Opencode | HarnessId::Devin) => {
                return Some(
                    overlay.decision(item.kind, item.origin, agent, &item.id) == Some(true),
                );
            }
            Origin::External => {}
        }
    }
    overlay.enabled_for(item, agent)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationIdParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationEnabledParams {
    id: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveAutomationParams {
    automation: komet_proto::automation::Automation,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationRunParams {
    id: String,
    #[serde(default)]
    source_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationTargetRunParams {
    automation_id: String,
    source_id: String,
    target: komet_proto::automation::AutomationTarget,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationRunsParams {
    #[serde(default)]
    automation_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetExtEnabledParams {
    kind: komet_harness::ext::ExtKind,
    /// Which inventory the id belongs to — native (`external`) and
    /// komet-managed entries with the same id toggle independently.
    #[serde(default)]
    origin: komet_harness::ext::Origin,
    harness: HarnessId,
    id: String,
    /// `null` clears the overlay entry (back to the agent-native default).
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallKometSkillParams {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveKometSkillParams {
    id: String,
}

fn sanitize_skill_id(raw: &str) -> Result<String, RpcError> {
    let id = raw.trim();
    if id.is_empty()
        || id == "."
        || id == ".."
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(RpcError::Failed(format!(
            "Invalid skill id '{raw}': use letters, digits, '-', '_' or '.'"
        )));
    }
    Ok(id.to_string())
}

// ---------------------------------------------------------------------------
// MCP external servers (Task 7). Params accept secret values (headers/env) —
// they are write-only: replies always use the secret-free public view.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpIdParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveMcpServerParams {
    id: String,
    name: String,
    #[serde(default = "crate::mcp::default_enabled")]
    enabled: bool,
    transport: crate::mcp::McpTransport,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: HashMap<String, Option<String>>,
    #[serde(default)]
    env: HashMap<String, Option<String>>,
    #[serde(default)]
    always_load: bool,
}

impl SaveMcpServerParams {
    /// Merge into an existing config: empty/null secret values are skipped so
    /// re-saving a form that only shows masked placeholders never wipes the
    /// stored secret.
    fn into_config(self, existing: Option<&McpServerConfig>) -> McpServerConfig {
        // Provided (non-empty) value replaces; empty/null keeps the stored one.
        let keep = |v: &Option<String>, old: Option<&String>| -> Option<String> {
            match v {
                Some(s) if !s.is_empty() => Some(s.clone()),
                _ => old.cloned(),
            }
        };
        let mut headers = HashMap::new();
        for (k, v) in &self.headers {
            if let Some(val) = keep(v, existing.and_then(|e| e.headers.get(k))) {
                headers.insert(k.clone(), val);
            }
        }
        let mut env = HashMap::new();
        for (k, v) in &self.env {
            if let Some(val) = keep(v, existing.and_then(|e| e.env.get(k))) {
                env.insert(k.clone(), val);
            }
        }
        McpServerConfig {
            id: self.id,
            name: self.name,
            enabled: self.enabled,
            transport: self.transport,
            command: self.command,
            args: self.args,
            url: self.url,
            headers,
            env,
            always_load: self.always_load,
        }
    }
}

/// `{config: {...}}` override for `TestMcpServer`/`ListMcpTools`: probe unsaved
/// form values (secrets included). Dropped after the probe — never persisted.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestMcpOverride {
    config: McpServerConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueCommandParams {
    chat_id: String,
    command: SessionCommandPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolDetailParams {
    chat_id: String,
    part_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionSummaryParams {
    chat_id: String,
    compaction_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactSessionParams {
    chat_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentWatchParams {
    chat_id: String,
    parent_tool_use_id: String,
    /// Resume cursor: journal seqs `<= afterSeq` are already on the viewer's
    /// screen (a reconnect), so the replay starts above it.
    #[serde(default)]
    after_seq: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoPathParams {
    /// `repoPath` per §3.5 (the §2.1 shorthand `repo` is accepted as an alias).
    #[serde(alias = "repo")]
    repo_path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchRefParams {
    /// The checkout to switch — a session's cwd (main folder or worktree).
    repo_path: String,
    ref_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateWorktreeParams {
    #[serde(alias = "repo")]
    repo_path: String,
    branch: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteWorktreeParams {
    #[serde(alias = "repo")]
    repo_path: String,
    #[serde(alias = "path")]
    worktree_path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListFoldersParams {
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileSearchParams {
    query: String,
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    space_id: Option<String>,
    /// Existing linked worktree selected for a new chat. The engine accepts it
    /// only after verifying it against the space repository's worktree list.
    #[serde(default)]
    path: Option<String>,
}

fn tool_file_path(call: &ToolCall) -> Option<&str> {
    match call {
        ToolCall::ReadFile { path }
        | ToolCall::WriteFile { path, .. }
        | ToolCall::EditFile { path, .. } => Some(path),
        ToolCall::ApplyPatch { path } | ToolCall::Search { path, .. } => path.as_deref(),
        ToolCall::Exec { .. }
        | ToolCall::Glob { .. }
        | ToolCall::WebFetch { .. }
        | ToolCall::WebSearch { .. }
        | ToolCall::Todo { .. }
        | ToolCall::Mcp { .. }
        | ToolCall::Unknown { .. } => None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenTerminalParams {
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    space_id: Option<String>,
    cols: u16,
    rows: u16,
}

fn terminal_cwd(
    workspace: &WorkspaceHost,
    chat_id: Option<&str>,
    space_id: Option<&str>,
) -> String {
    if let Some(chat_id) = chat_id.filter(|id| !id.is_empty()) {
        return workspace
            .chat(chat_id)
            .ok()
            .flatten()
            .and_then(|chat| chat.cwd)
            .unwrap_or_else(|| home_dir().to_string_lossy().to_string());
    }
    if let Some(space_id) = space_id.filter(|id| !id.is_empty()) {
        return workspace
            .space(space_id)
            .ok()
            .flatten()
            .map(|space| space.path)
            .unwrap_or_else(|| home_dir().to_string_lossy().to_string());
    }
    home_dir().to_string_lossy().to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalIdParams {
    terminal_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeTerminalParams {
    terminal_id: String,
    #[serde(default)]
    after_seq: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteTerminalParams {
    terminal_id: String,
    /// Base64 input bytes (plain UTF-8 accepted leniently).
    data: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResizeTerminalParams {
    terminal_id: String,
    cols: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadTerminalTailParams {
    terminal_id: String,
    lines: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadTerminalDeltaParams {
    terminal_id: String,
    since_seq: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAgentAccountsParams {
    /// Legacy boolean (`true` meant "force"). Still honoured when `usage_mode`
    /// is absent so an older UI keeps working.
    #[serde(default)]
    force_usage: Option<bool>,
    /// Explicit usage mode: `"none"` | `"cached"` | `"fresh"`. Wins over
    /// `force_usage` when present.
    #[serde(default)]
    usage_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentAccountParams {
    harness: HarnessId,
    account_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetUsageReportParams {
    /// Agents the Usage page currently shows; empty = the default pair.
    #[serde(default)]
    agents: Vec<HarnessId>,
    #[serde(default)]
    usage_mode: Option<String>,
    #[serde(default)]
    force_usage: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartAgentLoginParams {
    harness: HarnessId,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginIdParams {
    login_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompleteAgentLoginParams {
    login_id: String,
    code: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadChunkParams {
    upload_id: String,
    /// Base64 payload chunk.
    data: String,
    #[serde(default)]
    seq: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadCommitParams {
    upload_id: String,
    file_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadAttachmentChunkParams {
    path: String,
    #[serde(default)]
    offset: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchToolBlobParams {
    /// Doc-resident sidecar ref (`{chatId}/{partId}` or `…​.diff`).
    blob_ref: String,
}

/// The Mutate surface (feature-inventory §2 DataRpc), tagged by `op`.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum MutateParams {
    #[serde(rename_all = "camelCase")]
    CreateChat {
        chat_id: String,
        /// The project the chat is created in — fixes host device + base cwd.
        /// `None` mints a project-less chat: `deviceId` picks the host and the
        /// cwd defaults to `~` (expanded on the host at run time).
        #[serde(default)]
        space_id: Option<String>,
        /// Host device for a project-less chat; ignored when `spaceId` is set.
        #[serde(default)]
        device_id: Option<String>,
        #[serde(default)]
        config: Option<ChatConfig>,
        /// The picked ref, named on the row from the first frame (the footer
        /// read "Select ref" until the diff reconciler stamped it).
        #[serde(default)]
        branch: Option<String>,
        /// Cwd override (isolated-worktree path); default = the space's folder.
        #[serde(default)]
        cwd: Option<String>,
    },
    /// Create a space (device + folder pair). Idempotent by id; a live
    /// duplicate `(deviceId, path)` no-ops. `gitDetected` is seeded from the
    /// picker's FolderEntry — the owning device's SpacesSync re-verifies.
    #[serde(rename_all = "camelCase")]
    CreateSpace {
        space_id: String,
        device_id: String,
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        git_detected: bool,
    },
    /// LWW display-name set; `name: None` clears back to basename(path).
    #[serde(rename_all = "camelCase")]
    RenameSpace {
        space_id: String,
        #[serde(default)]
        name: Option<String>,
    },
    /// Set or clear the emoji mark shown beside a project in the sidebar.
    #[serde(rename_all = "camelCase")]
    SetSpaceLogo {
        space_id: String,
        #[serde(default)]
        logo: Option<String>,
    },
    /// Hard delete: cascades to every chat (and session row) in the space.
    /// Live runs hosted here are interrupted best-effort.
    #[serde(rename_all = "camelCase")]
    DeleteSpace { space_id: String },
    #[serde(rename_all = "camelCase")]
    RenameChat { chat_id: String, title: String },
    /// Set the chat's checkout branch label — the sidebar's
    /// "project · branch" sub-line.
    #[serde(rename_all = "camelCase")]
    SetChatBranch { chat_id: String, branch: String },
    /// Retarget a chat onto another folder — mid-session switch to an
    /// EXISTING worktree (the picked ref's checkout). Next run starts a
    /// fresh harness conversation there (resume is cwd-scoped).
    #[serde(rename_all = "camelCase")]
    SetChatCwd { chat_id: String, cwd: String },
    /// Backdate a chat's activity timestamps (epoch ms) — the sidebar's
    /// relative-time column. Used by tooling/seeds; the doc fold sets these on
    /// real message traffic.
    #[serde(rename_all = "camelCase")]
    SetChatActivity {
        chat_id: String,
        #[serde(default)]
        last_message_at: Option<i64>,
        #[serde(default)]
        created_at: Option<i64>,
    },
    /// Re-home a chat to another device (tooling/seeds; device migration later).
    #[serde(rename_all = "camelCase")]
    SetChatHost { chat_id: String, device_id: String },
    #[serde(rename_all = "camelCase")]
    SetChatArchived { chat_id: String, archived: bool },
    #[serde(rename_all = "camelCase")]
    SetChatPinned { chat_id: String, pinned: bool },
    /// Full-config replace on the chat row (komet `SetChatConfig`): the
    /// composer's mid-session model / reasoning / options changes, LWW-synced
    /// so they survive restarts and reach every device.
    #[serde(rename_all = "camelCase")]
    SetChatConfig { chat_id: String, config: ChatConfig },
    /// Tombstone: removes the chats-map row; the session doc remains.
    #[serde(rename_all = "camelCase")]
    DeleteChat { chat_id: String },
    #[serde(rename_all = "camelCase")]
    RenameDevice { device_id: String, name: String },
    /// Synced seen marker (LWW + monotonic guard): clears the "completed"
    /// badge on every device. `at` is epoch ms; default = now.
    #[serde(rename_all = "camelCase")]
    MarkChatSeen {
        chat_id: String,
        #[serde(default)]
        at: Option<i64>,
    },
}

pub struct EngineRpc {
    sessions: SessionsEngine,
    doc_host: DocHost,
    workspace: WorkspaceHost,
    registry: std::sync::Arc<HarnessRegistry>,
    repos: Repos,
    workspace_files: crate::WorkspaceFiles,
    terminals: Terminals,
    diff_sync: CheckoutDiffSync,
    uploads: Uploads,
    agent_accounts: AgentAccounts,
    auth: Option<Auth>,
    links: Option<std::sync::Arc<LinkCache>>,
    updater: Option<komet_update::Updater>,
    harness_cli_checker: Option<crate::harness_cli::HarnessCliChecker>,
    local_import: Option<crate::local_import::LocalImporter>,
    engine_info: EngineInfo,
    /// External MCP server registry (shared with `SessionsEngine`).
    mcp_registry: Option<std::sync::Arc<McpRegistry>>,
    /// MCP secret store (shared with `SessionsEngine`); write-only via RPC.
    mcp_secrets: Option<std::sync::Arc<McpSecretStore>>,
    /// The environment this connection serves (`None` = this machine's workspace).
    environment: Option<String>,
    /// Environment management, attached on local connections only.
    envs: Option<std::sync::Arc<crate::EnvHosts>>,
    /// Project-transfer staging (archives + imports) on this device.
    transfers: Option<std::sync::Arc<crate::project_transfer::TransferStore>>,
    automations: Option<std::sync::Arc<crate::AutomationService>>,
    orchestrator: Option<crate::orchestrator::OrchestratorStore>,
}

impl EngineRpc {
    #[allow(clippy::too_many_arguments)] // engine assembly seam, not a public API
    pub fn new(
        sessions: SessionsEngine,
        doc_host: DocHost,
        workspace: WorkspaceHost,
        registry: std::sync::Arc<HarnessRegistry>,
        repos: Repos,
        workspace_files: crate::WorkspaceFiles,
        terminals: Terminals,
        diff_sync: CheckoutDiffSync,
        uploads: Uploads,
        agent_accounts: AgentAccounts,
        workspace_scope: WorkspaceScope,
    ) -> Self {
        let engine_info = EngineInfo {
            device_id: doc_host.device_id().to_string(),
            workspace_scope,
        };
        Self {
            sessions,
            doc_host,
            workspace,
            registry,
            repos,
            workspace_files,
            terminals,
            diff_sync,
            uploads,
            agent_accounts,
            auth: None,
            links: None,
            updater: None,
            harness_cli_checker: None,
            local_import: None,
            engine_info,
            mcp_registry: None,
            mcp_secrets: None,
            environment: None,
            envs: None,
            transfers: None,
            automations: None,
            orchestrator: None,
        }
    }

    /// Attach the project-transfer staging store (plan/export/import).
    pub fn with_transfers(
        mut self,
        transfers: std::sync::Arc<crate::project_transfer::TransferStore>,
    ) -> Self {
        self.transfers = Some(transfers);
        self
    }

    /// Attach the local sync identity status stream.
    pub fn with_auth(mut self, auth: Auth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Attach the external-MCP registry + secret store. Optional so tests and
    /// minimal assemblies can build the RPC surface without an MCP stack.
    pub fn with_mcp(
        mut self,
        registry: std::sync::Arc<McpRegistry>,
        secrets: std::sync::Arc<McpSecretStore>,
    ) -> Self {
        self.mcp_registry = Some(registry);
        self.mcp_secrets = Some(secrets);
        self
    }

    /// Attach this engine's local automation definitions and run journal.
    pub fn with_automations(
        mut self,
        automations: std::sync::Arc<crate::AutomationService>,
    ) -> Self {
        self.automations = Some(automations);
        self
    }

    pub fn with_orchestrator(mut self, store: crate::orchestrator::OrchestratorStore) -> Self {
        self.orchestrator = Some(store);
        self
    }

    fn automations(&self) -> Result<&crate::AutomationService, RpcError> {
        if self.environment.is_some() {
            return Err(RpcError::Failed("local_only: automations".into()));
        }
        self.automations
            .as_deref()
            .ok_or_else(|| RpcError::Failed("automations unavailable".into()))
    }

    fn orchestrator(&self) -> Result<&crate::orchestrator::OrchestratorStore, RpcError> {
        if self.environment.is_some() {
            return Err(RpcError::Failed("local_only: orchestrator".into()));
        }
        self.orchestrator
            .as_ref()
            .ok_or_else(|| RpcError::Failed("orchestrator unavailable".into()))
    }

    async fn validate_orchestrator_role(
        &self,
        role: &komet_proto::OrchestratorRoleConfig,
    ) -> Result<(), RpcError> {
        if role.account_id.is_some() {
            let active = self.agent_accounts.active_account_key(role.harness);
            if active.as_deref() != role.account_id.as_deref() {
                return Err(RpcError::Failed(format!(
                    "{} account is not the currently active account; switch accounts before starting",
                    role.harness.as_str()
                )));
            }
        }
        let descriptor = self
            .registry
            .descriptors()
            .into_iter()
            .find(|item| item.id == role.harness)
            .ok_or_else(|| {
                RpcError::Failed(format!("provider {:?} is unavailable", role.harness))
            })?;
        if !descriptor.installed || !descriptor.enabled.unwrap_or(false) {
            return Err(RpcError::Failed(format!(
                "provider {:?} is disabled or not installed",
                role.harness
            )));
        }
        let models = self
            .registry
            .models(role.harness, false)
            .await
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        let model = models
            .iter()
            .find(|model| model.id == role.model)
            .ok_or_else(|| {
                RpcError::Failed(format!(
                    "model {:?} is unavailable for {:?}",
                    role.model, role.harness
                ))
            })?;
        if role
            .reasoning
            .is_some_and(|reasoning| !model.reasoning_levels.contains(&reasoning))
        {
            return Err(RpcError::Failed(format!(
                "reasoning level is unavailable for model {:?}",
                role.model
            )));
        }
        Ok(())
    }

    async fn start_orchestrator(
        &self,
        request: komet_proto::StartOrchestratorRequest,
    ) -> Result<komet_proto::OrchestratorStatus, RpcError> {
        let store = self.orchestrator()?;
        if let Some(existing) = store.by_message(&request.message_id) {
            return Ok(existing.status);
        }
        if request.config.max_attempts == 0 || request.config.max_attempts > 5 {
            return Err(RpcError::Failed(
                "maxAttempts must be between 1 and 5".into(),
            ));
        }
        if request.prompt.trim().is_empty() || request.prompt.chars().count() > 12_000 {
            return Err(RpcError::Failed(
                "prompt must contain between 1 and 12000 characters".into(),
            ));
        }
        if matches!(
            request.config.mode,
            komet_proto::OrchestratorMode::SameProvider
        ) != (request.config.planner.harness == request.config.executor.harness)
        {
            return Err(RpcError::Failed(
                "planner and executor providers do not match the selected orchestration mode"
                    .into(),
            ));
        }
        self.validate_orchestrator_role(&request.config.planner)
            .await?;
        self.validate_orchestrator_role(&request.config.executor)
            .await?;
        if let Some(role) = &request.config.fallback_executor {
            self.validate_orchestrator_role(role).await?;
        }
        let parent = self
            .workspace
            .chat(&request.chat_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?
            .ok_or_else(|| RpcError::Failed("parent chat was not found".into()))?;
        if parent.archived || !self.doc_host.is_host(&request.chat_id) {
            return Err(RpcError::Failed(
                "orchestration requires an active parent chat hosted here".into(),
            ));
        }
        if self
            .sessions
            .session_status(&request.chat_id)
            .is_some_and(|s| s.status != komet_proto::SessionStatus::Idle)
        {
            return Err(RpcError::Failed(
                "parent chat must be idle before orchestration starts".into(),
            ));
        }
        let current_permission = parent
            .config
            .as_ref()
            .map(|config| config.sandbox)
            .unwrap_or(request.active_permission);
        let active_permission = crate::orchestrator::restrictive_permission(
            request.active_permission,
            current_permission,
        );
        let parent_request = self
            .sessions
            .last_request(&request.chat_id)
            .or_else(|| {
                self.doc_host
                    .request_from_chat_row(&request.chat_id, &request.prompt)
            })
            .ok_or_else(|| RpcError::Failed("parent chat request context is unavailable".into()))?;
        let active_permission =
            crate::orchestrator::restrictive_permission(active_permission, parent_request.sandbox);
        // Provider-native options are a level-derived mirror (`SandboxOptions::from_level`),
        // so the ceiling above is the whole permission story; the planner and every child
        // run on plain level semantics (`sandbox_options: None`) rather than refusing the run
        // just because the parent chat last ran with its provider's own option bundle.

        let run_id = crate::new_id();
        let mut status = komet_proto::OrchestratorStatus {
            run_id: run_id.clone(),
            chat_id: request.chat_id.clone(),
            status: komet_proto::OrchestratorRunStatus::Planning,
            plan: None,
            tasks: Vec::new(),
            active_permission,
        };
        store
            .put(
                run_id.clone(),
                crate::orchestrator::OrchestratorRun {
                    config: request.config.clone(),
                    status: status.clone(),
                    prompt: request.prompt.clone(),
                    message_id: request.message_id.clone(),
                    tokens_used: 0,
                },
            )
            .map_err(RpcError::Failed)?;
        let mut planner_request = parent_request;
        let ceiling_wire = match active_permission {
            komet_proto::SandboxLevel::ReadOnly => "read-only",
            komet_proto::SandboxLevel::WorkspaceWrite => "workspace-write",
            komet_proto::SandboxLevel::DangerFullAccess => "danger-full-access",
        };
        planner_request.prompt = format!(
            "Plan this request as JSON only. Return exactly {{\"tasks\":[{{\"id\":\"...\",\"objective\":\"...\",\"dependencies\":[],\"context\":[],\"requestedPermission\":\"{ceiling_wire}\",\"acceptanceCriteria\":[\"...\"]}}]}}.\n\
            Planning rules:\n\
            - Simple single-goal request: return EXACTLY 1 task with empty dependencies.\n\
            - Multi-part request: split into clear, non-overlapping tasks/phases.\n\
            - Tasks with no dependencies between them MUST have empty \"dependencies\": [] so they run in parallel on separate executors.\n\
            - Only list a task id in \"dependencies\" when a later phase genuinely depends on that earlier task's output.\n\
            - Declare each task's \"requestedPermission\" as the minimum access it needs (\"read-only\" for analysis/review, \"workspace-write\" for edits/tests, \"danger-full-access\" only if needed and allowed), never above the orchestrator's user-granted ceiling \"{ceiling_wire}\"; every executor runs with that full granted access.\n\
            - Keep each task \"objective\" concise and self-contained.\n\
            Run id: {run_id}\nActive permission ceiling: {ceiling_wire}.\nRequest:\n{}",
            request.prompt
        );
        planner_request.harness = Some(request.config.planner.harness);
        planner_request.model = Some(request.config.planner.model.clone());
        planner_request.reasoning = request.config.planner.reasoning;
        planner_request.model_options.clear();
        planner_request.sandbox = komet_proto::SandboxLevel::ReadOnly;
        planner_request.sandbox_options = None;
        planner_request.auto_approve = false;
        planner_request.resume = None;
        planner_request.attachments.clear();
        planner_request.worktree = None;
        planner_request.use_mcp = false;
        planner_request.mcp = None;
        planner_request.mcp_external.clear();
        // Record the user's real request under their message id BEFORE the planner
        // dispatches: `write_user_message` dedupes by id, so the planner turn (which
        // carries the JSON envelope as its prompt, under the same id) then leaves the
        // parent transcript showing the request the user actually typed.
        if !request.message_id.is_empty()
            && let Ok(handle) = self.doc_host.open(&request.chat_id)
            && let Err(error) =
                handle.write_user_message(&request.message_id, &request.prompt, crate::now_ms())
        {
            tracing::warn!(chat = %request.chat_id, error = %error, "orchestrator user message write failed");
        }
        let since = self.sessions.latest_seq(&request.chat_id);
        if let Err(error) = self
            .sessions
            .dispatch(
                &request.chat_id,
                request.config.planner.harness,
                planner_request,
                Some(request.message_id.clone()),
            )
            .await
        {
            status.status = komet_proto::OrchestratorRunStatus::Failed;
            let _ = store.put(
                run_id.clone(),
                crate::orchestrator::OrchestratorRun {
                    config: request.config.clone(),
                    status,
                    prompt: request.prompt.clone(),
                    message_id: request.message_id.clone(),
                    tokens_used: 0,
                },
            );
            return Err(RpcError::Failed(error.to_string()));
        }
        let budget = request
            .config
            .max_duration_ms
            .unwrap_or(10 * 60 * 1000)
            .min(30 * 60 * 1000);
        let (planner_text, planner_tokens) = match self
            .collect_orchestrator_turn(&request.chat_id, since, budget)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                status.status = komet_proto::OrchestratorRunStatus::Failed;
                let _ = store.put(
                    run_id.clone(),
                    crate::orchestrator::OrchestratorRun {
                        config: request.config.clone(),
                        status,
                        prompt: request.prompt.clone(),
                        message_id: request.message_id.clone(),
                        tokens_used: 0,
                    },
                );
                return Err(error);
            }
        };
        if request
            .config
            .max_tokens
            .is_some_and(|max| planner_tokens > max)
        {
            return Err(RpcError::Failed(
                "planner exceeded the orchestration token limit".into(),
            ));
        }
        let plan = crate::orchestrator::parse_plan(&planner_text, active_permission)
            .map_err(RpcError::Failed)?;
        let tasks = plan
            .tasks
            .iter()
            .map(|task| komet_proto::OrchestratorTaskStatusEntry {
                task_id: task.id.clone(),
                status: komet_proto::OrchestratorTaskStatus::Pending,
                child_chat_id: None,
                executor: request.config.executor.clone(),
                measured_cost: None,
                result: None,
            })
            .collect();
        status.plan = Some(plan);
        status.tasks = tasks;
        status.status = if request.config.require_plan_approval {
            komet_proto::OrchestratorRunStatus::AwaitingPlanApproval
        } else {
            komet_proto::OrchestratorRunStatus::Running
        };
        store
            .put(
                run_id.clone(),
                crate::orchestrator::OrchestratorRun {
                    config: request.config,
                    status: status.clone(),
                    prompt: request.prompt,
                    message_id: request.message_id,
                    tokens_used: planner_tokens,
                },
            )
            .map_err(RpcError::Failed)?;
        if status.status == komet_proto::OrchestratorRunStatus::Running {
            self.execute_orchestrator_tasks(&status.run_id).await?;
        }
        Ok(store
            .get(&status.run_id)
            .map(|run| run.status)
            .unwrap_or(status))
    }

    async fn collect_orchestrator_turn(
        &self,
        chat_id: &str,
        after_seq: u64,
        timeout_ms: u64,
    ) -> Result<(String, u64), RpcError> {
        let (replay, mut rx) = self
            .sessions
            .subscribe(chat_id, after_seq)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        let mut output = String::new();
        let mut tokens = 0u64;
        let mut done = None;
        for event in replay {
            match event.event {
                komet_proto::AgentEvent::TextDelta { text } => output.push_str(&text),
                komet_proto::AgentEvent::Usage {
                    input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    ..
                } => {
                    tokens = tokens
                        .saturating_add(input_tokens)
                        .saturating_add(output_tokens)
                        .saturating_add(reasoning_tokens);
                }
                komet_proto::AgentEvent::Done { status, .. } => done = Some(status),
                _ => {}
            }
        }
        if done.is_none() {
            let wait = async {
                loop {
                    let event = rx
                        .recv()
                        .await
                        .map_err(|error| RpcError::Failed(error.to_string()))?;
                    match event.event {
                        komet_proto::AgentEvent::TextDelta { text } => {
                            output.push_str(&text);
                            if output.len() > 64 * 1024 {
                                return Err(RpcError::Failed(
                                    "orchestrator response exceeded its size limit".into(),
                                ));
                            }
                        }
                        komet_proto::AgentEvent::Usage {
                            input_tokens,
                            output_tokens,
                            reasoning_tokens,
                            ..
                        } => {
                            tokens = tokens
                                .saturating_add(input_tokens)
                                .saturating_add(output_tokens)
                                .saturating_add(reasoning_tokens);
                        }
                        komet_proto::AgentEvent::Done { status, .. } => break Ok(status),
                        komet_proto::AgentEvent::Error { message, .. } => {
                            return Err(RpcError::Failed(message));
                        }
                        _ => {}
                    }
                }
            };
            done = Some(
                tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), wait)
                    .await
                    .map_err(|_| RpcError::Failed("orchestrator run timed out".into()))??,
            );
        }
        if done != Some(komet_proto::DoneStatus::Completed) {
            return Err(RpcError::Failed(
                "orchestrator provider run did not complete".into(),
            ));
        }
        Ok((output, tokens))
    }

    async fn approve_orchestrator_plan(
        &self,
        run_id: &str,
    ) -> Result<komet_proto::OrchestratorStatus, RpcError> {
        let store = self.orchestrator()?;
        let mut run = store
            .get(run_id)
            .ok_or_else(|| RpcError::Failed("no such orchestrator run".into()))?;
        if run.status.status != komet_proto::OrchestratorRunStatus::AwaitingPlanApproval {
            return Err(RpcError::Failed(
                "orchestrator run is not waiting for plan approval".into(),
            ));
        }
        run.status.status = komet_proto::OrchestratorRunStatus::Running;
        store
            .put(run_id.to_string(), run)
            .map_err(RpcError::Failed)?;
        self.execute_orchestrator_tasks(run_id).await?;
        Ok(store.get(run_id).expect("run remains stored").status)
    }

    async fn execute_orchestrator_tasks(&self, run_id: &str) -> Result<(), RpcError> {
        let store = self.orchestrator()?;
        let mut run = store
            .get(run_id)
            .ok_or_else(|| RpcError::Failed("no such orchestrator run".into()))?;
        let plan = run
            .status
            .plan
            .clone()
            .ok_or_else(|| RpcError::Failed("orchestrator plan is missing".into()))?;
        let waves = crate::orchestrator::execution_waves(&plan).map_err(RpcError::Failed)?;
        let mut completed = run
            .status
            .tasks
            .iter()
            .filter(|task| task.status == komet_proto::OrchestratorTaskStatus::Succeeded)
            .map(|task| task.task_id.clone())
            .collect::<HashSet<_>>();
        let mut results = Vec::new();
        let mut total_tokens = run.tokens_used;

        for wave in waves {
            let pending: Vec<_> = wave
                .into_iter()
                .filter(|task| !completed.contains(&task.id))
                .collect();
            if pending.is_empty() {
                continue;
            }
            let parent_permission = self
                .workspace
                .chat_config(&run.status.chat_id)
                .map(|config| config.sandbox)
                .unwrap_or(run.status.active_permission);
            let active = crate::orchestrator::restrictive_permission(
                run.status.active_permission,
                parent_permission,
            );
            for task in &pending {
                if !crate::orchestrator::permission_within(task.requested_permission, active) {
                    let _ = store.update(run_id, |r| {
                        if let Some(entry) =
                            r.status.tasks.iter_mut().find(|e| e.task_id == task.id)
                        {
                            entry.status = komet_proto::OrchestratorTaskStatus::Blocked;
                        }
                        r.status.status = komet_proto::OrchestratorRunStatus::Blocked;
                    });
                    return Ok(());
                }
            }

            // Mark every task in the wave as Running before spawning executors in parallel.
            let pending_ids: HashSet<String> = pending.iter().map(|t| t.id.clone()).collect();
            store
                .update(run_id, |r| {
                    for entry in &mut r.status.tasks {
                        if pending_ids.contains(&entry.task_id) {
                            entry.status = komet_proto::OrchestratorTaskStatus::Running;
                        }
                    }
                })
                .map_err(RpcError::Failed)?;

            let role = run.config.executor.clone();
            let fallback_role = run.config.fallback_executor.clone();
            let max_attempts = run.config.max_attempts;
            let timeout_ms = run
                .config
                .max_duration_ms
                .unwrap_or(10 * 60 * 1000)
                .min(30 * 60 * 1000);
            let parent_chat_id = run.status.chat_id.clone();
            let run_active_permission = run.status.active_permission;

            // Spawn every task in this phase concurrently. A single-task wave
            // runs one executor; a multi-task wave runs them in parallel.
            let futures = pending.into_iter().map(|task| {
                let prompt = crate::orchestrator::task_prompt(&task, &results);
                let role = role.clone();
                let fallback_role = fallback_role.clone();
                let parent_chat_id = parent_chat_id.clone();
                async move {
                    let delegated = match self
                        .sessions
                        .delegate_orchestrator_task(
                            &parent_chat_id,
                            &role,
                            active,
                            run_id,
                            &task.id,
                            &prompt,
                        )
                        .await
                    {
                        Ok(child) => child,
                        Err(first_error) => {
                            if let Some(fallback) = &fallback_role {
                                self.validate_orchestrator_role(fallback).await?;
                                self.sessions
                                    .delegate_orchestrator_task(
                                        &parent_chat_id,
                                        fallback,
                                        active,
                                        run_id,
                                        &task.id,
                                        &prompt,
                                    )
                                    .await
                                    .map_err(|fallback_error| {
                                        RpcError::Failed(format!(
                                            "executor failed ({first_error}); fallback failed ({fallback_error})"
                                        ))
                                    })?
                            } else {
                                return Err(RpcError::Failed(first_error));
                            }
                        }
                    };
                    let _ = store.update(run_id, |r| {
                        if let Some(entry) =
                            r.status.tasks.iter_mut().find(|e| e.task_id == task.id)
                        {
                            entry.child_chat_id = Some(delegated.task_id.clone());
                        }
                    });
                    let child_seq = self
                        .sessions
                        .latest_seq(&delegated.task_id)
                        .saturating_sub(1);
                    let (mut output, mut tokens) = self
                        .collect_orchestrator_turn(&delegated.task_id, child_seq, timeout_ms)
                        .await?;
                    let mut attempts = 1;
                    let mut verification = self.verify_orchestrator_child(&delegated.task_id).await;
                    while verification.is_err() && attempts < max_attempts {
                        let current = self
                            .workspace
                            .chat_config(&parent_chat_id)
                            .map(|config| config.sandbox)
                            .unwrap_or(run_active_permission);
                        let retry_permission = crate::orchestrator::restrictive_permission(
                            run_active_permission,
                            current,
                        );
                        if !crate::orchestrator::permission_within(
                            task.requested_permission,
                            retry_permission,
                        ) {
                            break;
                        }
                        attempts += 1;
                        let feedback = format!(
                            "Retry task {}. Previous worker output:\n{}\nVerification failed: {}",
                            task.id,
                            output.chars().take(2_000).collect::<String>(),
                            verification.as_ref().err().unwrap()
                        );
                        let mut retry = self
                            .doc_host
                            .request_from_chat_row(&delegated.task_id, &feedback)
                            .ok_or_else(|| {
                                RpcError::Failed(
                                    "child session request context is unavailable".into(),
                                )
                            })?;
                        // Respect manual model/provider changes made directly on
                        // the executor child session.
                        let child_cfg = self.workspace.chat_config(&delegated.task_id);
                        let retry_harness = child_cfg
                            .as_ref()
                            .map(|c| c.harness)
                            .unwrap_or(role.harness);
                        if let Some(cfg) = child_cfg {
                            retry.harness = Some(cfg.harness);
                            retry.model = cfg.model;
                            retry.reasoning = cfg.reasoning;
                        }
                        retry.prompt = feedback;
                        retry.sandbox = retry_permission;
                        retry.sandbox_options = None;
                        retry.use_mcp = false;
                        retry.mcp = None;
                        retry.mcp_external.clear();
                        let since = self.sessions.latest_seq(&delegated.task_id);
                        self.sessions
                            .dispatch(&delegated.task_id, retry_harness, retry, None)
                            .await
                            .map_err(|error| RpcError::Failed(error.to_string()))?;
                        let (new_output, used) = self
                            .collect_orchestrator_turn(&delegated.task_id, since, timeout_ms)
                            .await?;
                        output = new_output;
                        tokens = tokens.saturating_add(used);
                        verification = self.verify_orchestrator_child(&delegated.task_id).await;
                    }
                    Ok::<_, RpcError>((task.id, output, tokens, verification))
                }
            });

            let outcomes = futures::future::join_all(futures).await;
            let mut wave_failed = false;
            for outcome in outcomes {
                let (task_id, output, tokens, verification) = outcome?;
                total_tokens = total_tokens.saturating_add(tokens);
                let succeeded = verification.is_ok();
                store
                    .update(run_id, |r| {
                        if let Some(entry) =
                            r.status.tasks.iter_mut().find(|e| e.task_id == task_id)
                        {
                            entry.status = if succeeded {
                                komet_proto::OrchestratorTaskStatus::Succeeded
                            } else {
                                komet_proto::OrchestratorTaskStatus::Failed
                            };
                            entry.result = Some(komet_proto::OrchestratorTaskResult {
                                summary: output.chars().take(2_000).collect(),
                                files: Vec::new(),
                                diff: None,
                                confidence: None,
                                error: verification.err(),
                            });
                            entry.measured_cost = None;
                        }
                        r.tokens_used = total_tokens;
                    })
                    .map_err(RpcError::Failed)?;
                if succeeded {
                    completed.insert(task_id.clone());
                    results.push((task_id, output.chars().take(1_000).collect()));
                } else {
                    wave_failed = true;
                }
            }
            if wave_failed {
                store
                    .update(run_id, |r| {
                        r.status.status = komet_proto::OrchestratorRunStatus::Failed;
                    })
                    .map_err(RpcError::Failed)?;
                return Ok(());
            }
            if run.config.max_tokens.is_some_and(|max| total_tokens > max) {
                store
                    .update(run_id, |r| {
                        r.status.status = komet_proto::OrchestratorRunStatus::Failed;
                    })
                    .map_err(RpcError::Failed)?;
                return Err(RpcError::Failed(
                    "orchestrator exceeded its token limit".into(),
                ));
            }
        }
        run = store.get(run_id).expect("run remains stored");
        run.status.status = komet_proto::OrchestratorRunStatus::Completed;
        store
            .put(run_id.to_string(), run.clone())
            .map_err(RpcError::Failed)?;
        let synthesis_prompt = format!(
            "Write the final report for orchestration run {run_id} in markdown, in the user's language.\n\
             Required structure:\n\
             ## Summary\n\
             <2-3 sentences: what was requested and what was delivered>\n\
             ## Tasks\n\
             <one bullet per task: id, status, executor provider/model, one-line result>\n\
             ## Changes\n\
             <key files changed per task, or \"none\" for read-only tasks>\n\
             ## Verification\n\
             <what was checked and how, including retries>\n\
             ## Issues\n\
             <errors, blocked tasks, unknown costs — or \"none\">\n\
             Report only what the data shows; never invent files, results or costs.\n\
             Plan: {}\nTask results: {}",
            serde_json::to_string(&run.status.plan).unwrap_or_default(),
            serde_json::to_string(&run.status.tasks).unwrap_or_default()
        );
        let mut request = self
            .doc_host
            .request_from_chat_row(&run.status.chat_id, &synthesis_prompt)
            .ok_or_else(|| {
                RpcError::Failed("parent session request context is unavailable".into())
            })?;
        request.prompt = synthesis_prompt;
        request.harness = Some(run.config.planner.harness);
        request.model = Some(run.config.planner.model.clone());
        request.reasoning = run.config.planner.reasoning;
        request.sandbox = komet_proto::SandboxLevel::ReadOnly;
        request.sandbox_options = None;
        request.use_mcp = false;
        request.mcp = None;
        request.mcp_external.clear();
        self.sessions
            .dispatch(
                &run.status.chat_id,
                run.config.planner.harness,
                request,
                None,
            )
            .await
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        Ok(())
    }

    async fn verify_orchestrator_child(&self, chat_id: &str) -> Result<(), String> {
        let chat = self
            .workspace
            .chat(chat_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "executor chat disappeared".to_string())?;
        let cwd = chat
            .cwd
            .ok_or_else(|| "executor worktree path is missing".to_string())?;
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["diff", "--check"])
            .output()
            .await
            .map_err(|error| format!("git diff --check could not start: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(2_000)
                .collect())
        }
    }

    /// Prove an automation target is available to this owner engine. Do not
    /// infer reachability from a stored path or silently route to another host.
    fn validate_automation_target(
        &self,
        owner_environment_id: &str,
        target: &komet_proto::automation::AutomationTarget,
    ) -> Result<(), RpcError> {
        if owner_environment_id != crate::environments::LOCAL_ENV_ID {
            return Err(RpcError::Failed(format!(
                "owner environment {owner_environment_id} is not hosted by this engine"
            )));
        }
        if target.environment_id != owner_environment_id {
            return Err(RpcError::Failed(format!(
                "target project {} belongs to unreachable environment {}; no safe route is available",
                target.space_id, target.environment_id
            )));
        }
        if target.environment_id != crate::environments::LOCAL_ENV_ID {
            return Err(RpcError::Failed(format!(
                "target project {} environment {} is not routable by this engine",
                target.space_id, target.environment_id
            )));
        }
        let space = self
            .workspace
            .space(&target.space_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?
            .ok_or_else(|| {
                RpcError::Failed(format!(
                    "target project {} no longer exists",
                    target.space_id
                ))
            })?;
        if space.device_id != self.engine_info.device_id {
            return Err(RpcError::Failed(format!(
                "target project {} is hosted by device {}; no safe route is available",
                target.space_id, space.device_id
            )));
        }
        Ok(())
    }

    async fn dispatch_automation_target(
        &self,
        automation: &komet_proto::automation::Automation,
        source_id: &str,
        target: &komet_proto::automation::AutomationTarget,
    ) -> Result<komet_proto::automation::AutomationRun, RpcError> {
        use komet_proto::automation::AutomationTargetRunStatus;

        let service = self.automations()?;
        if !automation
            .targets
            .iter()
            .any(|configured| configured == target)
        {
            return Err(RpcError::Failed(
                "target is not configured for this automation".into(),
            ));
        }
        if !automation.enabled {
            return Err(RpcError::Failed("automation is paused".into()));
        }
        let run_id = match service
            .claim_target_exclusive(&automation.id, source_id, target)
            .map_err(|error| RpcError::Failed(error.to_string()))?
        {
            crate::TargetClaim::Claimed => service
                .runs(Some(&automation.id), Some(500))
                .into_iter()
                .find(|run| run.source_id == source_id)
                .map(|run| run.id)
                .ok_or_else(|| RpcError::Failed("automation run record disappeared".into()))?,
            crate::TargetClaim::WaitingForActiveRun { run_id }
            | crate::TargetClaim::AlreadyClaimed { run_id, .. } => {
                return service
                    .run(&run_id)
                    .ok_or_else(|| RpcError::Failed("automation run record disappeared".into()));
            }
        };

        let dispatch = async {
            self.validate_automation_target(&automation.owner_environment_id, target)?;
            if !automation.allowed_composio_tools.is_empty()
                && !komet_harness::capabilities::supports_dynamic_mcp_bool(automation.harness)
            {
                return Err(RpcError::Failed(format!(
                    "{} does not support connected tools in automation runs",
                    automation.harness.as_str()
                )));
            }
            let space = self
                .workspace
                .space(&target.space_id)
                .map_err(|error| RpcError::Failed(error.to_string()))?
                .ok_or_else(|| {
                    RpcError::Failed(format!(
                        "target project {} no longer exists",
                        target.space_id
                    ))
                })?;
            // Every automation runs against a throwaway worktree. Selected
            // Composio tools are separately allow-listed by the internal MCP
            // endpoint; tools not selected are denied without a prompt.
            const UNATTENDED_PERMISSION_TIMEOUT_MS: u64 = 10 * 60 * 1000;
            let repo = std::path::Path::new(&space.path);
            let base = self.repos.current_branch(repo).await.map_err(|error| {
                RpcError::Failed(format!("automation needs a git repository: {error}"))
            })?;
            if base == "HEAD" {
                return Err(RpcError::Failed(
                    "automation needs the project to be on a branch (detached HEAD)".into(),
                ));
            }
            let worktree = self
                .repos
                .create_worktree(repo, &base)
                .await
                .map_err(|error| {
                    RpcError::Failed(format!("could not create a worktree: {error}"))
                })?;
            let sandbox = komet_proto::SandboxLevel::WorkspaceWrite;
            let sandbox_options = None;
            let cwd = worktree.path;
            let worktree_branch = Some(worktree.branch);
            let detail = worktree_branch.map(|branch| format!("Worktree branch {branch}"));
            let chat_id = crate::new_id();
            let config = komet_proto::ChatConfig {
                harness: automation.harness,
                model: automation.model.clone(),
                reasoning: None,
                model_options: serde_json::Map::new(),
                sandbox,
                mcp_server_ids: Vec::new(),
                orchestrator: None,
            };
            self.workspace
                .create_chat(
                    &chat_id,
                    None,
                    Some(&space.device_id),
                    Some(config),
                    Some(cwd.clone()),
                )
                .map_err(|error| RpcError::Failed(error.to_string()))?;
            let request = komet_proto::RunRequest {
                prompt: automation.instructions.clone(),
                harness: Some(automation.harness),
                model: automation.model.clone(),
                reasoning: None,
                model_options: serde_json::Map::new(),
                cwd,
                sandbox,
                sandbox_options,
                auto_approve: true,
                resume: None,
                attachments: Vec::new(),
                worktree: None,
                permission_timeout_ms: Some(UNATTENDED_PERMISSION_TIMEOUT_MS),
                use_mcp: !automation.allowed_composio_tools.is_empty(),
                mcp: None,
                mcp_external: Vec::new(),
            };
            let message_id = crate::new_id();
            let live = self.sessions.subscribe_live(&chat_id);
            // Record run provenance before queueing so its Done hook can
            // suppress self-triggering even if the monitor settles first.
            let run = service
                .settle_target(
                    &run_id,
                    target,
                    AutomationTargetRunStatus::Running,
                    Some(chat_id.clone()),
                    detail.clone(),
                )
                .map_err(|error| RpcError::Failed(error.to_string()))?;
            self.sessions
                .set_automation_origin(&chat_id, &automation.id);
            self.sessions
                .set_automation_composio_tools(&chat_id, automation.allowed_composio_tools.clone());
            let command_id = match self.doc_host.queue_command(
                &chat_id,
                SessionCommandPayload::Run {
                    request,
                    message_id,
                },
            ) {
                Ok(command_id) => command_id,
                Err(error) => {
                    self.sessions.clear_automation_origin(&chat_id);
                    return Err(RpcError::Failed(error.to_string()));
                }
            };
            if let Some(service) = self.automations.clone() {
                crate::automation_monitor::spawn(
                    service,
                    self.sessions.clone(),
                    self.doc_host.clone(),
                    crate::automation_monitor::TargetWatch {
                        run_id: run_id.clone(),
                        target: target.clone(),
                        chat_id,
                        command_id,
                        detail,
                    },
                    live,
                );
            }
            Ok(run)
        }
        .await;
        if let Err(error) = &dispatch {
            let _ = service.settle_target(
                &run_id,
                target,
                AutomationTargetRunStatus::Failed,
                None,
                Some(error.to_string()),
            );
        }
        dispatch
    }

    /// The attached MCP registry, or an in-memory empty one (dev-mode embeds
    /// that never wired an MCP stack still answer ListMcpServers honestly).
    fn mcp_registry(&self) -> Result<std::sync::Arc<McpRegistry>, RpcError> {
        self.mcp_registry
            .clone()
            .ok_or_else(|| RpcError::Failed("MCP registry not attached".into()))
    }

    /// The attached MCP secret store (write-only surface — never serialize it).
    fn mcp_secrets(&self) -> Result<std::sync::Arc<McpSecretStore>, RpcError> {
        self.mcp_secrets
            .clone()
            .ok_or_else(|| RpcError::Failed("MCP secret store not attached".into()))
    }

    /// Attach the peer link cache — enables `targetDeviceId` relay forwarding.
    pub fn with_links(mut self, links: std::sync::Arc<LinkCache>) -> Self {
        self.links = Some(links);
        self
    }

    /// Attach the release checker (UpdateStatus stream + ApplyUpdate).
    pub fn with_updater(mut self, updater: komet_update::Updater) -> Self {
        self.updater = Some(updater);
        self
    }

    pub fn with_harness_cli_checker(
        mut self,
        checker: crate::harness_cli::HarnessCliChecker,
    ) -> Self {
        self.harness_cli_checker = Some(checker);
        self
    }

    /// Attach the local→synced profile importer (synced runtimes only).
    pub fn with_local_import(mut self, importer: crate::local_import::LocalImporter) -> Self {
        self.local_import = Some(importer);
        self
    }

    /// Serve one environment instead of this machine's workspace. Scopes session
    /// state to that environment and rejects machine-level methods.
    pub fn with_environment(mut self, id: impl Into<String>) -> Self {
        self.environment = Some(id.into());
        self
    }

    /// Attach environment management (local connections only).
    pub fn with_environments(mut self, envs: std::sync::Arc<crate::EnvHosts>) -> Self {
        self.envs = Some(envs);
        self
    }

    /// The environment store, or `local_only` on an environment connection.
    fn envs(&self) -> Result<std::sync::Arc<crate::EnvHosts>, RpcError> {
        self.envs
            .clone()
            .ok_or_else(|| RpcError::Failed("local_only: environment management".into()))
    }

    fn auth(&self) -> Result<&Auth, RpcError> {
        self.auth
            .as_ref()
            .ok_or_else(|| RpcError::Failed("auth unavailable".into()))
    }

    fn updater(&self) -> Result<&komet_update::Updater, RpcError> {
        self.updater
            .as_ref()
            .ok_or_else(|| RpcError::Failed("updates unavailable".into()))
    }

    fn local_importer(&self) -> Result<&crate::local_import::LocalImporter, RpcError> {
        self.local_import
            .as_ref()
            .ok_or_else(|| RpcError::Failed("local import requires a synced workspace".into()))
    }

    /// Resolve a mention-search root from synced workspace rows. A client may
    /// name an existing linked worktree for a new chat, but it is verified
    /// against the space repository before any filesystem walk begins.
    async fn file_search_root(&self, p: &FileSearchParams) -> Result<std::path::PathBuf, RpcError> {
        let target = komet_proto::WorkspaceTarget {
            chat_id: p.chat_id.clone(),
            space_id: p.space_id.clone(),
            checkout_path: p.path.clone(),
        };
        self.workspace_files
            .resolve_target(&target)
            .await
            .map(|workspace| workspace.root)
            .map_err(Into::into)
    }

    /// Most-recent-first paths the current chat actually touched, followed by
    /// files still changed in its checkout. The search worker validates and
    /// normalizes them against the resolved root before using them as ranking
    /// hints, so stale or out-of-workspace tool paths simply disappear.
    fn featured_file_paths(&self, chat_id: &str) -> Vec<String> {
        let mut paths = Vec::new();
        let mut seen = HashSet::new();
        if let Ok(handle) = self.doc_host.open(chat_id)
            && let Ok(entries) = handle.doc().read_entries()
        {
            for entry in entries.into_iter().rev() {
                for part in entry.parts.into_iter().rev() {
                    if let MessagePart::Tool { call, .. } = part
                        && let Some(path) = tool_file_path(&call)
                        && !path.trim().is_empty()
                        && seen.insert(path.to_string())
                    {
                        paths.push(path.to_string());
                        if paths.len() == FILE_SEARCH_FEATURED_PATHS {
                            break;
                        }
                    }
                }
                if paths.len() == FILE_SEARCH_FEATURED_PATHS {
                    break;
                }
            }
        }

        if let Ok(Some(chat)) = self.workspace.chat(chat_id) {
            let diffs = self.diff_sync.watch_diffs().borrow().clone();
            let diff = chat
                .checkout_id
                .as_deref()
                .and_then(|id| diffs.iter().find(|diff| diff.checkout_id == id))
                .or_else(|| {
                    chat.cwd
                        .as_deref()
                        .and_then(|cwd| diffs.iter().find(|diff| diff.cwd == cwd))
                });
            if let Some(diff) = diff {
                for file in &diff.files {
                    if paths.len() == FILE_SEARCH_FEATURED_PATHS {
                        break;
                    }
                    if seen.insert(file.path.clone()) {
                        paths.push(file.path.clone());
                    }
                }
            }
        }
        paths
    }

    /// Forward a device-addressed call over the target device's relay. On transport
    /// failure the cached link is invalidated so the next call re-dials.
    async fn forward(
        &self,
        target: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let Some(links) = &self.links else {
            return Err(RpcError::Failed(format!(
                "cannot reach device {target}: remote routing unavailable (offline)"
            )));
        };
        let client = links.client(target).await?;
        if is_stream_method(method) {
            let rx = match client.subscribe(method, params).await {
                Ok(rx) => rx,
                Err(err) => {
                    links.invalidate(target);
                    return Err(err);
                }
            };
            // Pipe remote items; the held client keeps the link's RpcClient alive for
            // the stream's lifetime. A remote error just ends the stream (the relay
            // link-down path fails pending calls; stream receivers close).
            let stream = futures::stream::unfold((rx, client), |(mut rx, client)| async move {
                rx.recv().await.map(|item| (item, (rx, client)))
            });
            return Ok(RpcReply::Stream(stream.boxed()));
        }
        match client.call(method, params).await {
            Ok(value) => Ok(RpcReply::Value(value)),
            Err(err) => {
                if matches!(err, RpcError::Closed | RpcError::Transport(_)) {
                    links.invalidate(target);
                }
                Err(err)
            }
        }
    }

    fn mutate(&self, params: MutateParams) -> Result<(), RpcError> {
        let failed = |e: crate::EngineError| RpcError::Failed(e.to_string());
        match params {
            MutateParams::CreateChat {
                chat_id,
                space_id,
                device_id,
                config,
                branch,
                cwd,
            } => {
                self.workspace
                    .create_chat(
                        &chat_id,
                        space_id.as_deref(),
                        device_id.as_deref(),
                        config,
                        cwd,
                    )
                    .map_err(failed)?;
                if let Some(branch) = branch.as_deref().filter(|b| !b.is_empty()) {
                    self.workspace
                        .set_chat_branch(&chat_id, branch)
                        .map_err(failed)?;
                }
                Ok(())
            }
            MutateParams::CreateSpace {
                space_id,
                device_id,
                path,
                name,
                git_detected,
            } => self
                .workspace
                .create_space(&space_id, &device_id, &path, name, git_detected)
                .map_err(failed),
            MutateParams::RenameSpace { space_id, name } => self
                .workspace
                .rename_space(&space_id, name.as_deref())
                .map_err(failed)
                .map(drop),
            MutateParams::SetSpaceLogo { space_id, logo } => self
                .workspace
                .set_space_logo(&space_id, logo.as_deref())
                .map_err(failed)
                .map(drop),
            MutateParams::DeleteSpace { space_id } => {
                let deleted = self.workspace.delete_space(&space_id).map_err(failed)?;
                // Best-effort teardown of live runs we host for the deleted chats
                // (the doc rows are already tombstoned; a straggler run would only
                // write into an orphaned session doc).
                let sessions = self.sessions.clone();
                let doc_host = self.doc_host.clone();
                let chat_ids = deleted.chat_ids;
                tokio::spawn(async move {
                    for chat_id in chat_ids {
                        if let Err(err) = sessions.interrupt(&chat_id).await {
                            tracing::debug!(chat = %chat_id, error = %err, "deleteSpace interrupt skipped");
                        }
                        doc_host.purge_chat(&chat_id);
                    }
                });
                Ok(())
            }
            MutateParams::RenameChat { chat_id, title } => self
                .workspace
                .rename_chat(&chat_id, &title)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatBranch { chat_id, branch } => self
                .workspace
                .set_chat_branch(&chat_id, &branch)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatCwd { chat_id, cwd } => self
                .workspace
                .set_chat_cwd(&chat_id, &cwd)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatActivity {
                chat_id,
                last_message_at,
                created_at,
            } => self
                .workspace
                .set_chat_activity(&chat_id, last_message_at, created_at)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatHost { chat_id, device_id } => self
                .workspace
                .set_chat_host(&chat_id, &device_id)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatArchived { chat_id, archived } => self
                .workspace
                .set_chat_archived(&chat_id, archived)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatPinned { chat_id, pinned } => self
                .workspace
                .set_chat_pinned(&chat_id, pinned)
                .map_err(failed)
                .map(drop),
            MutateParams::SetChatConfig { chat_id, config } => {
                let previous = self.workspace.chat_config(&chat_id);
                let changed = self
                    .workspace
                    .set_chat_config(&chat_id, &config)
                    .map_err(failed)?;
                if changed && let Some(previous) = previous {
                    self.note_config_switch(&chat_id, &previous, &config);
                }
                Ok(())
            }
            MutateParams::DeleteChat { chat_id } => {
                self.workspace.delete_chat(&chat_id).map_err(failed)?;
                self.doc_host.purge_chat(&chat_id);
                Ok(())
            }
            MutateParams::RenameDevice { device_id, name } => self
                .workspace
                .rename_device(&device_id, &name)
                .map_err(failed)
                .map(drop),
            MutateParams::MarkChatSeen { chat_id, at } => {
                let at = at
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                    .unwrap_or_else(chrono::Utc::now);
                self.workspace
                    .mark_chat_seen(&chat_id, at)
                    .map_err(failed)
                    .map(drop)
            }
        }
    }

    /// zcode-style switch dividers: a `System` entry at the chat doc's tail
    /// the moment the stored harness OR model changes, so the switch is
    /// permanent and visible immediately — not deferred to the next user
    /// message. The send path keeps its own agent-switch marker as a
    /// fallback (deduped against this one — sessions.rs).
    /// Host-only per the writer discipline; a config flip on a viewer device
    /// syncs the row but writes no marker here.
    fn note_config_switch(&self, chat_id: &str, previous: &ChatConfig, config: &ChatConfig) {
        let model_changed = previous.model != config.model;
        if (!model_changed && previous.harness == config.harness) || !self.doc_host.is_host(chat_id)
        {
            return;
        }
        let part = MessagePart::Switch {
            id: format!("switch-{}", crate::new_id()),
            from: if model_changed {
                previous.model.clone().unwrap_or_else(|| "default".into())
            } else {
                previous.harness.display_name().into()
            },
            to: if model_changed {
                config.model.clone().unwrap_or_else(|| "default".into())
            } else {
                config.harness.display_name().into()
            },
            from_harness: Some(previous.harness.as_str().into()),
            to_harness: Some(config.harness.as_str().into()),
            from_model: if model_changed {
                previous.model.clone()
            } else {
                None
            },
            to_model: if model_changed {
                config.model.clone()
            } else {
                None
            },
            context: None,
        };
        let result = self.doc_host.open(chat_id).and_then(|handle| {
            handle
                .doc()
                .record_switch_part(&part, self.doc_host.device_id(), crate::now_ms())
                .map_err(crate::EngineError::from)
        });
        if let Err(err) = result {
            tracing::warn!(chat = %chat_id, error = %err, "model-switch marker write failed");
        }
    }
}

impl EngineRpc {
    /// Dispatch the external-MCP surface (Task 7). Replies carry the secret-free
    /// `PublicMcpServerConfig` only: secret values flow in via `SaveMcpServer`
    /// (merged into the local store) and never flow back out — not in list/get
    /// replies, not in test results, not in status streams.
    async fn handle_mcp(
        &self,
        registry: std::sync::Arc<McpRegistry>,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        match method {
            methods::LIST_MCP_SERVERS => {
                let servers = registry.list_public();
                RpcReply::value(&serde_json::json!({ "servers": servers }))
            }
            methods::GET_MCP_SERVER => {
                let p: McpIdParams = parse_params(params)?;
                let server = registry
                    .list_public()
                    .into_iter()
                    .find(|s| s.id == p.id)
                    .ok_or_else(|| RpcError::Failed(format!("mcp server not found: {}", p.id)))?;
                RpcReply::value(&server)
            }
            methods::SAVE_MCP_SERVER => {
                let p: SaveMcpServerParams = parse_params(params)?;
                let existing = registry.get(&p.id);
                let config = p.into_config(existing.as_ref());
                config
                    .validate()
                    .map_err(|e| RpcError::BadParams(format!("mcp server config: {e}")))?;
                // Secret values are write-only: upsert into the local store.
                // Empty/absent values keep the previously stored secret, so a
                // form round-trip showing masked placeholders cannot wipe it.
                let store = self.mcp_secrets()?;
                for (key, value) in &config.headers {
                    store
                        .set_secret(&config.id, key, value)
                        .map_err(|e| RpcError::Failed(format!("mcp secret store: {e}")))?;
                }
                for (key, value) in &config.env {
                    store
                        .set_secret(&config.id, key, value)
                        .map_err(|e| RpcError::Failed(format!("mcp secret store: {e}")))?;
                }
                registry
                    .save(&config)
                    .map_err(|e| RpcError::Failed(format!("mcp registry: {e}")))?;
                RpcReply::value(&config.public_view())
            }
            methods::DELETE_MCP_SERVER => {
                let p: McpIdParams = parse_params(params)?;
                // Best-effort secret purge; the delete proceeds even if the
                // store disagrees (orphaned secrets are inert).
                if let Ok(store) = self.mcp_secrets() {
                    let keys: Vec<String> = store.resolve(&p.id).keys().cloned().collect();
                    for key in keys {
                        let _ = store.remove_secret(&p.id, &key);
                    }
                }
                registry
                    .delete(&p.id)
                    .map_err(|e| RpcError::Failed(format!("mcp registry: {e}")))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::SET_MCP_SERVER_ENABLED => {
                let enabled = params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or_else(|| RpcError::BadParams("enabled (bool) required".into()))?;
                let p: McpIdParams = parse_params(params)?;
                registry
                    .set_enabled(&p.id, enabled)
                    .map_err(|e| RpcError::Failed(format!("mcp registry: {e}")))?;
                let server = registry
                    .list_public()
                    .into_iter()
                    .find(|s| s.id == p.id)
                    .ok_or_else(|| RpcError::Failed(format!("mcp server not found: {}", p.id)))?;
                RpcReply::value(&server)
            }
            // One-shot ephemeral probe: connect (5s) + tools/list (10s), never
            // launches the provider. Accepts `{id}` to test a stored server or
            // `{config:{...}}` to probe unsaved form values (secrets included —
            // the config is dropped after the probe, nothing is persisted).
            methods::TEST_MCP_SERVER | methods::LIST_MCP_TOOLS => {
                let config = if params.get("config").is_some_and(|v| !v.is_null()) {
                    parse_params::<TestMcpOverride>(params)?.config
                } else {
                    let p: McpIdParams = parse_params(params)?;
                    registry.get(&p.id).ok_or_else(|| {
                        RpcError::Failed(format!("mcp server not found: {}", p.id))
                    })?
                };
                let started = std::time::Instant::now();
                let discovery = crate::mcp::discovery::McpDiscovery::new();
                let result = discovery.list_tools(&config).await;
                let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                match result {
                    Ok(tools) => RpcReply::value(&serde_json::json!({
                        "id": config.id,
                        "status": McpStatus::Ready,
                        "latencyMs": latency_ms,
                        "toolsCount": tools.len(),
                        "tools": tools,
                    })),
                    Err(e) => RpcReply::value(&serde_json::json!({
                        "id": config.id,
                        "status": McpStatus::Error(e.to_string()),
                        "latencyMs": latency_ms,
                        "error": e.to_string(),
                        "toolsCount": 0,
                    })),
                }
            }
            // Live status for one server: an ephemeral probe whose McpStatus
            // watch is bridged into the reply stream
            // (starting → ready|error → stopped when the probe ends).
            methods::WATCH_MCP_STATUS => {
                let id = params
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let (tx, rx) = tokio::sync::watch::channel(McpStatus::Starting);
                tokio::spawn(async move {
                    let Some(config) = registry.get(&id) else {
                        let _ = tx.send(McpStatus::Error(format!("mcp server not found: {id}")));
                        return;
                    };
                    let discovery =
                        crate::mcp::discovery::McpDiscovery::with_status(McpStatus::Starting);
                    let mut status_rx = discovery.subscribe();
                    let probe = tokio::spawn(async move {
                        let _ = discovery.list_tools(&config).await;
                    });
                    loop {
                        let _ = tx.send(status_rx.borrow_and_update().clone());
                        if status_rx.changed().await.is_err() {
                            break;
                        }
                    }
                    let _ = probe.await;
                    let _ = tx.send(McpStatus::Stopped);
                });
                Ok(RpcReply::Stream(watch_stream(rx)))
            }
            other => Err(RpcError::UnknownMethod(other.to_string())),
        }
    }

    /// Credential-vault surface (Settings → Vault, browser autofill lookups).
    /// Replies carry login metadata only — the password leaves the store
    /// solely through `VaultRevealLogin`, the explicit user-facing reveal.
    fn handle_vault(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        use crate::vault::{VaultLoginInput, VaultStatus};
        let vault = || {
            self.sessions
                .vault()
                .ok_or_else(|| RpcError::Failed("credential vault not wired".into()))
        };
        let vault_err = |e: crate::vault::VaultError| RpcError::Failed(e.to_string());
        match method {
            // Bare test runtimes report `unavailable` rather than erroring —
            // the Settings page renders the same banner for both.
            methods::VAULT_STATUS => {
                let status = self
                    .sessions
                    .vault()
                    .map(|vault| vault.status())
                    .unwrap_or(VaultStatus::Unavailable);
                RpcReply::value(&serde_json::json!({ "status": status }))
            }
            methods::VAULT_LIST_LOGINS => {
                let logins = vault()?.list().map_err(vault_err)?;
                RpcReply::value(&serde_json::json!({ "logins": logins }))
            }
            methods::VAULT_LOGINS_FOR_URL => {
                let url = params
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let logins = vault()?.logins_for(url).map_err(vault_err)?;
                RpcReply::value(&serde_json::json!({ "logins": logins }))
            }
            methods::VAULT_SAVE_LOGIN => {
                let input: VaultLoginInput = parse_params(params)?;
                let meta = vault()?.save_login(input).map_err(vault_err)?;
                RpcReply::value(&meta)
            }
            methods::VAULT_DELETE_LOGIN => {
                let id = params
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let deleted = vault()?.delete_login(id).map_err(vault_err)?;
                RpcReply::value(&serde_json::json!({ "ok": deleted }))
            }
            methods::VAULT_REVEAL_LOGIN => {
                let id = params
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let secret = vault()?.reveal(id).map_err(vault_err)?;
                RpcReply::value(&secret)
            }
            methods::VAULT_SECRET_FOR => {
                let id = params
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let url = params
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                // `secret_for` re-verifies the origin itself: a stale or
                // mismatched page gets `null`, never the password.
                let secret = vault()?.secret_for(id, url).map_err(vault_err)?;
                RpcReply::value(&serde_json::json!({ "secret": secret }))
            }
            other => Err(RpcError::UnknownMethod(other.to_string())),
        }
    }

    fn composio_api(&self) -> Result<crate::composio::ComposioApi, RpcError> {
        let api_key = self
            .mcp_secrets()?
            .composio_platform_api_key()
            .map_err(|error| RpcError::Failed(format!("Composio credential store: {error}")))?
            .ok_or_else(|| {
                RpcError::Failed("Composio Platform API key is not configured".into())
            })?;
        crate::composio::ComposioApi::new(api_key, self.engine_info.device_id.clone())
            .map_err(|error| RpcError::Failed(format!("Composio configuration: {error}")))
    }

    async fn handle_composio(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        match method {
            methods::GET_COMPOSIO_STATUS => {
                let configured = self
                    .mcp_secrets()?
                    .composio_platform_api_key()
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio credential store: {error}"))
                    })?
                    .is_some();
                RpcReply::value(&serde_json::json!({ "configured": configured }))
            }
            methods::SAVE_COMPOSIO_API_KEY => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Params {
                    api_key: String,
                }
                let Params { api_key } = parse_params(params)?;
                let api = crate::composio::ComposioApi::new(
                    api_key.clone(),
                    self.engine_info.device_id.clone(),
                )
                .map_err(|error| RpcError::BadParams(error.to_string()))?;
                api.validate_key().await.map_err(|error| {
                    RpcError::Failed(format!("Composio key validation failed: {error}"))
                })?;
                self.mcp_secrets()?
                    .set_composio_platform_api_key(&api_key)
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio credential store: {error}"))
                    })?;
                RpcReply::value(&serde_json::json!({ "configured": true }))
            }
            methods::DELETE_COMPOSIO_API_KEY => {
                self.mcp_secrets()?
                    .delete_composio_platform_api_key()
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio credential store: {error}"))
                    })?;
                RpcReply::value(&serde_json::json!({ "configured": false }))
            }
            methods::SEARCH_COMPOSIO_INTEGRATIONS => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Params {
                    #[serde(default)]
                    query: String,
                }
                let Params { query } = parse_params(params)?;
                if query.chars().count() > 80 {
                    return Err(RpcError::BadParams(
                        "Composio search query exceeds 80 characters".into(),
                    ));
                }
                let integrations = self
                    .composio_api()?
                    .search_toolkits(query.trim())
                    .await
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio search failed: {error}"))
                    })?;
                RpcReply::value(&serde_json::json!({ "integrations": integrations }))
            }
            methods::LIST_COMPOSIO_ACCOUNTS => {
                let accounts =
                    self.composio_api()?
                        .connected_accounts()
                        .await
                        .map_err(|error| {
                            RpcError::Failed(format!("Composio account lookup failed: {error}"))
                        })?;
                RpcReply::value(&serde_json::json!({ "accounts": accounts }))
            }
            methods::LIST_COMPOSIO_TOOLS => {
                let api = self.composio_api()?;
                let tools = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    api.create_session().await?.tools().await
                })
                .await
                .map_err(|_| RpcError::Failed("Composio tool lookup timed out".into()))?
                .map_err(|error| {
                    RpcError::Failed(format!("Composio tool lookup failed: {error}"))
                })?;
                let tools: Vec<_> = tools
                    .into_iter()
                    .map(|tool| {
                        serde_json::json!({
                            "slug": tool.slug,
                            "description": tool.description,
                        })
                    })
                    .collect();
                RpcReply::value(&serde_json::json!({ "tools": tools }))
            }
            methods::CONNECT_COMPOSIO_INTEGRATION => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Params {
                    toolkit_slug: String,
                }
                let Params { toolkit_slug } = parse_params(params)?;
                let link = self
                    .composio_api()?
                    .connect(&toolkit_slug)
                    .await
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio connection could not start: {error}"))
                    })?;
                RpcReply::value(&serde_json::json!({
                    "url": link.url,
                    "connectedAccountId": link.connected_account_id
                }))
            }
            methods::DISCONNECT_COMPOSIO_ACCOUNT => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Params {
                    account_id: String,
                }
                let Params { account_id } = parse_params(params)?;
                self.composio_api()?
                    .disconnect(&account_id)
                    .await
                    .map_err(|error| {
                        RpcError::Failed(format!("Composio account disconnect failed: {error}"))
                    })?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            other => Err(RpcError::UnknownMethod(other.to_string())),
        }
    }
}

/// ControlRpc methods that honor `targetDeviceId` (feature-inventory §2.1). Extend this
/// list (plus [`is_stream_method`] for streams) to make more of the surface
/// device-addressable — the handlers themselves need no changes.
fn forwardable(method: &str) -> bool {
    matches!(
        method,
        methods::LIST_HARNESSES
            | methods::GET_HARNESS_CLI_STATUS
            | methods::MANAGE_HARNESS_CLI
            | methods::SET_HARNESS_ENABLED
            | methods::LIST_CUSTOM_ACP_AGENTS
            | methods::SAVE_CUSTOM_ACP_AGENT
            | methods::REMOVE_CUSTOM_ACP_AGENT
            | methods::CHECK_CUSTOM_ACP_AGENT
            | methods::LIST_CUSTOM_ACP_ACCOUNTS
            | methods::ADD_CUSTOM_ACP_ACCOUNT
            | methods::LIST_HARNESS_EXTENSIONS
            | methods::SET_HARNESS_EXTENSION_ENABLED
            | methods::INSTALL_KOMET_SKILL
            | methods::REMOVE_KOMET_SKILL
            | methods::LIST_MODELS
            | methods::LIST_COMMANDS
            | methods::QUEUE_COMMAND
            | methods::WATCH_DOC_MESSAGES
            | methods::WATCH_REASONING
            | methods::WATCH_ACTIVITY
            | methods::GET_TOOL_DETAIL
            // A subagent's transcript is a projection of the host's journal, so
            // the tab has to reach the host — a viewer's own disk has nothing.
            | methods::WATCH_SUBAGENT
            // The recap lives in the host's run journal, so the fetch has to
            // reach the host rather than answer empty on the asking device.
            | methods::GET_COMPACTION_SUMMARY
            | methods::COMPACT_SESSION
            // Repos/worktrees/folders are device-local filesystem state.
            | methods::LIST_REPOS
            | methods::ADD_REPO
            | methods::CLONE_REPO
            | methods::CREATE_REPO
            | methods::LIST_BRANCHES
            | methods::LIST_REFS
            | methods::GET_GITHUB_STATUS
            | methods::GET_GIT_WORKING_TREE
            | methods::GIT_STAGE_PATHS
            | methods::GIT_UNSTAGE_PATHS
            | methods::GIT_COMMIT
            | methods::OPEN_PROJECT
            | methods::LIST_GIT_HISTORY
            | methods::FETCH_ALL
            | methods::SWITCH_REF
            | methods::LIST_FOLDERS
            | methods::SEARCH_FILES
            // Device-local workspace filesystem operations.
            | methods::LIST_WORKSPACE_DIRECTORY
            | methods::SEARCH_WORKSPACE_FILES
            | methods::READ_WORKSPACE_FILE
            | methods::WRITE_WORKSPACE_FILE
            | methods::WATCH_WORKSPACE_FILES
            | methods::CREATE_WORKTREE
            | methods::DELETE_WORKTREE
            // Project transfer: the folder, the archive and the checksum all
            // live on the addressed device (this machine or a paired one).
            | methods::PROJECT_TRANSFER_PLAN
            | methods::PROJECT_EXPORT_OPEN
            | methods::PROJECT_EXPORT_CHUNK
            | methods::PROJECT_IMPORT_BEGIN
            | methods::PROJECT_IMPORT_CHUNK
            | methods::PROJECT_IMPORT_COMMIT
            | methods::PROJECT_TRANSFER_CANCEL
            | methods::PROJECT_CLONE
            // Checkout diffs are produced on the device holding the checkout.
            | methods::WATCH_CHECKOUT_DIFFS
            | methods::GET_CHECKOUT_DIFF
            | methods::GET_CHECKOUT_FILE_DIFF_TEXT
            | methods::GET_GIT_CHECKOUT_STATE
            // Terminals live on the chat's host device.
            | methods::OPEN_TERMINAL
            | methods::SUBSCRIBE_TERMINAL
            | methods::WRITE_TERMINAL
            | methods::RESIZE_TERMINAL
            | methods::CLOSE_TERMINAL
            // …and so does the read surface: a viewer on another device must
            // reach the owning PTY.
            | methods::LIST_TERMINALS
            | methods::READ_TERMINAL_SCREEN
            | methods::READ_TERMINAL_TAIL
            | methods::READ_TERMINAL_DELTA
            // Machine-owned settings: each device holds its own Composio
            // session, MCP registry and agent-extension overlay, so a settings
            // page in a paired workspace must reach THAT machine's copy.
            | methods::GET_COMPOSIO_STATUS
            | methods::SAVE_COMPOSIO_API_KEY
            | methods::DELETE_COMPOSIO_API_KEY
            | methods::SEARCH_COMPOSIO_INTEGRATIONS
            | methods::LIST_COMPOSIO_ACCOUNTS
            | methods::CONNECT_COMPOSIO_INTEGRATION
            | methods::DISCONNECT_COMPOSIO_ACCOUNT
            // Agent accounts are per-device CLI logins (the device switcher
            // retargets which device's logins are shown).
            | methods::LIST_AGENT_ACCOUNTS
            | methods::GET_USAGE_REPORT
            | methods::ACTIVATE_AGENT_ACCOUNT
            | methods::FORGET_AGENT_ACCOUNT
            | methods::START_AGENT_LOGIN
            | methods::COMPLETE_AGENT_LOGIN
            | methods::POLL_AGENT_LOGIN
            | methods::CANCEL_AGENT_LOGIN
            // Uploads/attachments target the chat's host device (the agent reads
            // the committed file from that device's disk).
            | methods::UPLOAD_CHUNK
            | methods::UPLOAD_COMMIT
            | methods::READ_ATTACHMENT_CHUNK
            // Updates report/apply on the device whose binary they concern.
            | methods::UPDATE_STATUS
            | methods::CHECK_UPDATE
            | methods::APPLY_UPDATE
            | methods::GET_CONTEXT_USAGE
            // External MCP registries are device-local: each device manages its
            // own servers/secrets, and status/test run against local processes.
            | methods::LIST_MCP_SERVERS
            | methods::GET_MCP_SERVER
            | methods::SAVE_MCP_SERVER
            | methods::DELETE_MCP_SERVER
            | methods::SET_MCP_SERVER_ENABLED
            | methods::TEST_MCP_SERVER
            | methods::LIST_MCP_TOOLS
            | methods::WATCH_MCP_STATUS
            // The credential vault is device-local: its encrypted file and
            // OS-keyring master key never leave this machine.
            | methods::VAULT_STATUS
            | methods::VAULT_LIST_LOGINS
            | methods::VAULT_LOGINS_FOR_URL
            | methods::VAULT_SAVE_LOGIN
            | methods::VAULT_DELETE_LOGIN
            | methods::VAULT_REVEAL_LOGIN
            | methods::VAULT_SECRET_FOR
            // Project memory is a device-local SQLite index: its settings,
            // per-project controls and forget operations only make sense on
            // the machine that owns the store.
            | methods::GET_MEMORY_STATUS
            | methods::SET_MEMORY_ENABLED
            | methods::SET_MEMORY_PROJECT_ENABLED
            | methods::SET_MEMORY_PROJECT_EXCLUSIONS
            | methods::FORGET_MEMORY_PROJECT
            | methods::FORGET_ALL_MEMORY
            | methods::IMPORT_MEMORY_HISTORY
            | methods::GET_MEMORY_FACTS
            | methods::FORGET_MEMORY_FACT
            | methods::PROMOTE_MEMORY_FACT
            | methods::EXPORT_MEMORY_OBSIDIAN
            | methods::GET_MEMORY_PROJECT_GRAPH
            | methods::GET_MEMORY_ACTIVITY
    )
}

/// Forwardable methods whose reply is a stream (proxied item-by-item).
fn is_stream_method(method: &str) -> bool {
    matches!(
        method,
        methods::WATCH_DOC_MESSAGES
            | methods::WATCH_REASONING
            | methods::WATCH_ACTIVITY
            | methods::WATCH_SUBAGENT
            | methods::SUBSCRIBE_TERMINAL
            | methods::WATCH_CHECKOUT_DIFFS
            | methods::WATCH_WORKSPACE_FILES
            | methods::UPDATE_STATUS
            | methods::WATCH_MCP_STATUS
            | methods::WATCH_AUTOMATION_RUNS
    )
}

/// Live reasoning stream (issue #31): `ReasoningDelta` text only, from an
/// already-subscribed hub receiver. Anything else on the hub is ignored; the
/// stream ends (no empty tail) at `Done`. Extracted so tests can drive it
/// with a synthetic broadcast channel, no engine needed.
fn reasoning_stream(
    rx: tokio::sync::broadcast::Receiver<crate::sessions::JournaledEvent>,
) -> BoxStream<'static, serde_json::Value> {
    futures::stream::unfold(rx, |mut rx| async move {
        loop {
            let je = match rx.recv().await {
                Ok(je) => je,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            };
            match &je.event {
                AgentEvent::ReasoningDelta { text } => {
                    return Some((serde_json::json!({ "text": text }), rx));
                }
                AgentEvent::Done { .. } => return None,
                _ => continue,
            }
        }
    })
    .boxed()
}

/// Live activity stream: the ephemeral frames of the in-progress turn, each
/// tagged with the `kind` a viewer keys its surfaces on — a tool's output tail,
/// a subagent's live counters, a compaction's progress. From "now" (nothing here
/// is journaled, so there is nothing to replay) and ends at `Done`, exactly like
/// the reasoning stream it mirrors.
///
/// A `subagentStatus` frame is emitted per event that CHANGED a feed (a tool it
/// ran, its lifecycle), never per streamed delta: the count only moves on those,
/// and a frame per token would be a spinner with extra steps. The numbers are the
/// host's own (`feeds`), so a viewer never measures anything on its own clock.
fn activity_stream(
    rx: tokio::sync::broadcast::Receiver<crate::sessions::JournaledEvent>,
    feeds: crate::sessions::SubagentFeeds,
    chat_id: String,
) -> BoxStream<'static, serde_json::Value> {
    futures::stream::unfold(
        (rx, feeds, chat_id, VecDeque::new()),
        |(mut rx, feeds, chat_id, mut queue)| async move {
            loop {
                if let Some(frame) = queue.pop_front() {
                    return Some((frame, (rx, feeds, chat_id, queue)));
                }
                let je = match rx.recv().await {
                    Ok(je) => je,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return None,
                };
                match &je.event {
                    AgentEvent::ToolProgress { id, text, .. } => {
                        return Some((
                            serde_json::json!({ "kind": "toolProgress", "id": id, "text": text }),
                            (rx, feeds, chat_id, queue),
                        ));
                    }
                    AgentEvent::RunPhase { phase } => {
                        return Some((
                            serde_json::json!({ "kind": "runPhase", "phase": phase }),
                            (rx, feeds, chat_id, queue),
                        ));
                    }
                    // Progress only: a compaction's recap is model prose about the
                    // whole conversation, and it reaches a viewer through
                    // `GetCompactionSummary` (host-local, opt-in), not this stream.
                    AgentEvent::ContextCompaction {
                        id,
                        status,
                        tokens_before,
                        tokens_after,
                        ..
                    } => {
                        return Some((
                            serde_json::json!({
                                "kind": "compaction",
                                "compactionId": id,
                                "status": status,
                                "tokensBefore": tokens_before,
                                "tokensAfter": tokens_after,
                            }),
                            (rx, feeds, chat_id, queue),
                        ));
                    }
                    AgentEvent::Done { .. } => return None,
                    other => {
                        // Any touched feed is worth one frame; the hit kind
                        // (a tool versus a status change) makes no difference
                        // to the snapshot a viewer gets.
                        for (parent, _) in crate::sessions::touched_feeds(other) {
                            let Some(feed) = feeds.get(&chat_id, &parent) else {
                                continue;
                            };
                            queue.push_back(serde_json::json!({
                                "kind": "subagentStatus",
                                "parentToolUseId": parent,
                                "status": feed.status,
                                "toolCount": feed.tool_count,
                                // The child's current tool NAME only (null before
                                // its first call): the arguments of a command line
                                // can carry a secret, and this frame is ephemeral
                                // traffic to any viewer of the chat.
                                "lastTool": feed.last_tool,
                                "elapsedMs": crate::now_ms().saturating_sub(feed.started_at_ms),
                            }));
                        }
                        if !queue.is_empty() {
                            return Some((
                                queue.pop_front().expect("queued"),
                                (rx, feeds, chat_id, queue),
                            ));
                        }
                    }
                }
            }
        },
    )
    .boxed()
}

/// One frame of `WatchSubagent`: a position in the host's journal plus the
/// child's own event, unwrapped (the wrapper says who spawned it — the viewer
/// already knows which feed it asked for). `phase` separates the replayed past
/// from the live tail so a client can dedupe the overlap by `seq`.
fn subagent_frame(seq: u64, phase: &str, event: &AgentEvent) -> serde_json::Value {
    serde_json::json!({ "seq": seq, "phase": phase, "event": event })
}

/// The live half of a subagent transcript: the chat's hub, filtered to one
/// parent's feed by the journal's own attribution rule, closing at the run's
/// `Done` like the reasoning and activity streams.
fn live_subagent_frames(
    rx: tokio::sync::broadcast::Receiver<crate::sessions::JournaledEvent>,
    parent: String,
) -> BoxStream<'static, serde_json::Value> {
    futures::stream::unfold(
        (VecDeque::new(), rx, parent),
        |(mut queue, mut rx, parent)| async move {
            loop {
                if let Some(frame) = queue.pop_front() {
                    return Some((frame, (queue, rx, parent)));
                }
                let next = match rx.recv().await {
                    Ok(next) => next,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return None,
                };
                let mut feed = Vec::new();
                crate::run_journal::project_feed(&next.event, &parent, next.seq, &mut feed);
                queue.extend(
                    feed.into_iter()
                        .map(|(seq, event)| subagent_frame(seq, "live", &event)),
                );
                // Another feed's traffic (the parent's own, a sibling child's)
                // leaves the queue empty and the loop awaits again.
                if matches!(next.event, AgentEvent::Done { .. }) {
                    // The run ended: flush what this last line produced, and the
                    // next poll finds an empty queue and a closed tail.
                    return queue.pop_front().map(|frame| (frame, (queue, rx, parent)));
                }
            }
        },
    )
    .boxed()
}

/// `WatchSubagent`'s reply: a header that says whether this host can show the
/// feed at all, then the journaled replay, then the live tail. The header is
/// what makes the host-local journal honest — a device that never ran the chat
/// answers `unavailable` instead of opening a transcript that reads as "the
/// subagent said nothing".
fn subagent_stream(
    replay: Option<Vec<crate::sessions::JournaledEvent>>,
    rx: tokio::sync::broadcast::Receiver<crate::sessions::JournaledEvent>,
    parent: String,
) -> BoxStream<'static, serde_json::Value> {
    let Some(replay) = replay else {
        return futures::stream::once(async {
            serde_json::json!({
                "status": "unavailable",
                "reason": "no run journal for this chat on this device",
            })
        })
        .boxed();
    };
    let replayed = replay.len();
    let head = std::iter::once(serde_json::json!({ "status": "ok", "replayed": replayed }))
        .chain(
            replay
                .iter()
                .map(|frame| subagent_frame(frame.seq, "replay", &frame.event)),
        )
        .collect::<Vec<_>>();
    futures::stream::iter(head)
        .chain(live_subagent_frames(rx, parent))
        .boxed()
}

/// `GetToolDetail` reply (issue #10): `ok` with rebuilt request/response,
/// or explicit `unavailable` when the journal has nothing for the part —
/// host offline, file absent/rotated, unknown id. Pure so the Unavailable
/// path is unit-testable without a journal on disk.
fn tool_detail_reply(events: &[AgentEvent]) -> serde_json::Value {
    if events.is_empty() {
        return serde_json::json!({ "status": "unavailable" });
    }
    let view = komet_proto::view::format_tool_detail(events);
    serde_json::json!({
        "status": "ok",
        "request": view.request,
        "response": view.response,
    })
}

/// `GetCompactionSummary` reply: the recap the host's journal kept, or an
/// explicit `unavailable` with the reason. Never `ok` with an empty text — a
/// blank recap would read as "the agent summarized nothing", a different claim
/// from "this device has no journal to look in".
fn compaction_summary_reply(summary: Option<String>) -> serde_json::Value {
    match summary {
        Some(text) => serde_json::json!({ "status": "ok", "text": text }),
        None => serde_json::json!({
            "status": "unavailable",
            "reason": "no summary in this host's run journal",
        }),
    }
}

/// A watch receiver as a stream: current value first, then every change.
/// Narrow the device-wide session stream to chats that exist in `chats` (one
/// environment's registry). The registry is the authority for "which chats exist
/// here", so a local session never surfaces inside a remote environment.
fn sessions_in_registry(
    sessions: watch::Receiver<Vec<komet_proto::Session>>,
    chats: watch::Receiver<Vec<komet_proto::Chat>>,
) -> watch::Receiver<Vec<komet_proto::Session>> {
    let filter = |sessions: &[komet_proto::Session], chats: &[komet_proto::Chat]| {
        sessions
            .iter()
            .filter(|session| chats.iter().any(|chat| chat.id == session.chat_id))
            .cloned()
            .collect::<Vec<_>>()
    };
    let (tx, rx) = watch::channel(filter(&sessions.borrow(), &chats.borrow()));
    let mut sessions = sessions;
    let mut chats = chats;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = sessions.changed() => if changed.is_err() { break },
                changed = chats.changed() => if changed.is_err() { break },
            }
            // One change may land while the other stream is still stale; the next
            // change re-filters, so this converges on both edges.
            if tx
                .send(filter(
                    &sessions.borrow_and_update(),
                    &chats.borrow_and_update(),
                ))
                .is_err()
            {
                break;
            }
        }
    });
    rx
}

fn watch_stream<T>(rx: watch::Receiver<T>) -> BoxStream<'static, serde_json::Value>
where
    T: serde::Serialize + Clone + Send + Sync + 'static,
{
    futures::stream::unfold((rx, false), |(mut rx, emitted)| async move {
        if emitted {
            rx.changed().await.ok()?;
        }
        let value = {
            let borrowed = rx.borrow_and_update();
            serde_json::to_value(&*borrowed).ok()?
        };
        Some((value, (rx, true)))
    })
    .boxed()
}

/// The transcript watch as delta frames (`komet_doc::transcript_delta`): a
/// full `reset` first, then only changed entries per commit — the whole-Vec
/// serialization here was the per-tick cost that scaled with transcript size.
fn doc_messages_stream(
    rx: watch::Receiver<Vec<komet_doc::SessionMessageEntry>>,
) -> BoxStream<'static, serde_json::Value> {
    use komet_doc::transcript_delta::{TranscriptFrame, diff_transcript};
    futures::stream::unfold(
        (rx, None::<Vec<komet_doc::SessionMessageEntry>>),
        |(mut rx, mut prev)| async move {
            loop {
                if prev.is_some() {
                    rx.changed().await.ok()?;
                }
                let current: Vec<_> = rx.borrow_and_update().clone();
                let frame = match prev.as_deref() {
                    None => TranscriptFrame::reset(&current),
                    Some(prev) => diff_transcript(prev, &current),
                };
                prev = Some(current);
                // No-op commits (a second watcher attaching, command-only
                // changes) produce empty deltas — skip the frame entirely.
                if frame.is_empty_delta() {
                    continue;
                }
                let value = serde_json::to_value(&frame).ok()?;
                return Some((value, (rx, prev)));
            }
        },
    )
    .boxed()
}

/// Local sync credential status used during engine bootstrap. Keeping it
/// separate from [`EngineRpc`] lets the shell connect before profile stores
/// open; it owns [`methods::WATCH_SYNC_CREDENTIALS`] only, so the unary
/// room-stats read on [`methods::SYNC_STATUS`] still reaches [`EngineRpc`].
#[derive(Clone)]
pub struct SyncStatusRpc {
    auth: Auth,
}

impl SyncStatusRpc {
    pub fn new(auth: Auth) -> Self {
        Self { auth }
    }

    pub fn handles(method: &str) -> bool {
        method == methods::WATCH_SYNC_CREDENTIALS
    }
}

#[async_trait]
impl RpcService for SyncStatusRpc {
    async fn handle(&self, method: &str, _params: serde_json::Value) -> Result<RpcReply, RpcError> {
        match method {
            methods::WATCH_SYNC_CREDENTIALS => {
                Ok(RpcReply::Stream(watch_stream(self.auth.watch_status())))
            }
            _ => Err(RpcError::UnknownMethod(method.to_string())),
        }
    }
}

#[async_trait]
impl RpcService for EngineRpc {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        // Machine-level surfaces have no meaning inside a remote environment: the
        // laptop is a controller there, not a device. Rejected before forwarding so
        // they can never be bounced onto another device either.
        const LOCAL_ONLY: &[&str] = &[
            methods::ENGINE_INFO,
            methods::LOCAL_DEVICE,
            methods::ENGINE_READY,
            methods::PROBE_SYNC,
            methods::STOP_ENGINE,
            methods::UPDATE_STATUS,
            methods::CHECK_UPDATE,
            methods::APPLY_UPDATE,
            methods::LIST_ENVIRONMENTS,
            methods::WATCH_ENVIRONMENTS,
            methods::ADD_ENVIRONMENT,
            methods::REMOVE_ENVIRONMENT,
            methods::PREVIEW_ENVIRONMENT,
            methods::ENVIRONMENT_LINK,
            // The visible Browser is this device's UI surface: a remote
            // environment connection never drives it.
            methods::POLL_BROWSER_JOBS,
            methods::BROWSER_JOB_RESULT,
        ];
        if self.environment.is_some() && LOCAL_ONLY.contains(&method) {
            return Err(RpcError::Failed(format!("local_only: {method}")));
        }
        // Harness surfaces are per-machine: inside an environment they only mean
        // the device that runs the agents, so the caller has to name it. Without a
        // target the answer would be the controller's own machine — a plausible
        // but wrong list, which is worse than an error.
        const ENV_TARGETED: &[&str] = &[
            methods::LIST_HARNESSES,
            methods::GET_HARNESS_CLI_STATUS,
            methods::MANAGE_HARNESS_CLI,
            methods::SET_HARNESS_ENABLED,
            methods::LIST_CUSTOM_ACP_AGENTS,
            methods::SAVE_CUSTOM_ACP_AGENT,
            methods::REMOVE_CUSTOM_ACP_AGENT,
            methods::LIST_CUSTOM_ACP_ACCOUNTS,
            methods::ADD_CUSTOM_ACP_ACCOUNT,
            // Extension inventory + overlay are per-device state (the agents
            // and their config files live on the device that runs them).
            methods::LIST_HARNESS_EXTENSIONS,
            methods::SET_HARNESS_EXTENSION_ENABLED,
            methods::INSTALL_KOMET_SKILL,
            methods::REMOVE_KOMET_SKILL,
            // Project memory lives in a device-local SQLite store: inside an
            // environment the caller must name the device that owns it,
            // else the answer would describe the controller's own index.
            methods::GET_MEMORY_STATUS,
            methods::SET_MEMORY_ENABLED,
            methods::SET_MEMORY_PROJECT_ENABLED,
            methods::SET_MEMORY_PROJECT_EXCLUSIONS,
            methods::FORGET_MEMORY_PROJECT,
            methods::FORGET_ALL_MEMORY,
            methods::IMPORT_MEMORY_HISTORY,
            methods::GET_MEMORY_FACTS,
            methods::FORGET_MEMORY_FACT,
            methods::PROMOTE_MEMORY_FACT,
            methods::EXPORT_MEMORY_OBSIDIAN,
            methods::GET_MEMORY_PROJECT_GRAPH,
            methods::GET_MEMORY_ACTIVITY,
            // Folder browsing targets a specific device's disk: without a
            // target inside an environment it would list the controller's own
            // home directory.
            methods::LIST_FOLDERS,
        ];
        if self.environment.is_some()
            && ENV_TARGETED.contains(&method)
            && params
                .get("targetDeviceId")
                .and_then(|v| v.as_str())
                .is_none_or(|id| id.is_empty())
        {
            return Err(RpcError::Failed("environment_target_required".to_string()));
        }
        // Device-addressed routing: forward calls that target another device over its
        // relay. The target compares the id to its own, so forwards cannot loop.
        if forwardable(method)
            && let Some(target) = params.get("targetDeviceId").and_then(|v| v.as_str())
            && target != self.doc_host.device_id()
        {
            let target = target.to_string();
            return self.forward(&target, method, params).await;
        }
        if SyncStatusRpc::handles(method) {
            return SyncStatusRpc::new(self.auth()?.clone())
                .handle(method, params)
                .await;
        }
        // MCP external servers: every call needs the registry, and mutating
        // calls also need the (write-only) secret store.
        const MCP_MUTATING: &[&str] = &[
            methods::SAVE_MCP_SERVER,
            methods::DELETE_MCP_SERVER,
            methods::SET_MCP_SERVER_ENABLED,
        ];
        let is_mcp_method = matches!(
            method,
            methods::LIST_MCP_SERVERS
                | methods::GET_MCP_SERVER
                | methods::SAVE_MCP_SERVER
                | methods::DELETE_MCP_SERVER
                | methods::SET_MCP_SERVER_ENABLED
                | methods::TEST_MCP_SERVER
                | methods::LIST_MCP_TOOLS
                | methods::WATCH_MCP_STATUS
        );
        if is_mcp_method {
            if MCP_MUTATING.contains(&method) {
                self.mcp_secrets()?; // fail fast when the store is not wired
            }
            let registry = self.mcp_registry()?;
            return self.handle_mcp(registry, method, params).await;
        }
        // Credential vault: device-local store reached through sessions (same
        // back-edge the MCP catalog uses for `vault_*` tools).
        if matches!(
            method,
            methods::VAULT_STATUS
                | methods::VAULT_LIST_LOGINS
                | methods::VAULT_LOGINS_FOR_URL
                | methods::VAULT_SAVE_LOGIN
                | methods::VAULT_DELETE_LOGIN
                | methods::VAULT_REVEAL_LOGIN
                | methods::VAULT_SECRET_FOR
        ) {
            return self.handle_vault(method, params);
        }
        let is_composio_method = matches!(
            method,
            methods::GET_COMPOSIO_STATUS
                | methods::SAVE_COMPOSIO_API_KEY
                | methods::DELETE_COMPOSIO_API_KEY
                | methods::SEARCH_COMPOSIO_INTEGRATIONS
                | methods::LIST_COMPOSIO_ACCOUNTS
                | methods::CONNECT_COMPOSIO_INTEGRATION
                | methods::DISCONNECT_COMPOSIO_ACCOUNT
        );
        if is_composio_method {
            return self.handle_composio(method, params).await;
        }
        match method {
            methods::ENGINE_INFO => RpcReply::value(&self.engine_info),
            methods::ENGINE_READY => RpcReply::value(&serde_json::json!({ "ready": true })),
            methods::LIST_HARNESSES => RpcReply::value(&self.registry.descriptors()),
            methods::GET_HARNESS_CLI_STATUS => {
                let params: crate::harness_cli::HarnessCliStatusParams = parse_params(params)?;
                let statuses = match (&self.harness_cli_checker, params.harnesses.as_deref()) {
                    (Some(checker), Some(harnesses)) => {
                        checker.statuses_for(harnesses, params.check_latest).await
                    }
                    (Some(checker), None) => {
                        checker.statuses(params.check_latest, params.force).await
                    }
                    (None, Some(harnesses)) => {
                        crate::harness_cli::statuses(harnesses, params.check_latest).await
                    }
                    (None, None) => {
                        let harnesses = self
                            .registry
                            .descriptors()
                            .into_iter()
                            .map(|descriptor| descriptor.id)
                            .filter(|harness| *harness != HarnessId::Mock)
                            .collect::<Vec<_>>();
                        crate::harness_cli::statuses(&harnesses, params.check_latest).await
                    }
                };
                RpcReply::value(&statuses)
            }
            methods::MANAGE_HARNESS_CLI => {
                let params: crate::harness_cli::ManageHarnessCliParams = parse_params(params)?;
                crate::harness_cli::manage(params.harness)
                    .await
                    .map_err(RpcError::Failed)?;
                if let Some(checker) = &self.harness_cli_checker {
                    // Forced: the freshness window must not answer with the
                    // pre-update cache the caller is verifying against.
                    checker.statuses(true, true).await;
                }
                RpcReply::value(&self.registry.descriptors())
            }
            methods::SET_HARNESS_ENABLED => {
                let p: SetHarnessEnabledParams = parse_params(params)?;
                self.registry
                    .set_enabled(p.harness, p.enabled)
                    .map_err(RpcError::Failed)?;
                // Fresh catalog in the reply: the page repaints from it in one
                // round trip, and a refused/raced toggle self-corrects.
                RpcReply::value(&self.registry.descriptors())
            }
            methods::LIST_CUSTOM_ACP_AGENTS => {
                RpcReply::value(&crate::custom_acp::CustomAcpStore::load_default().list())
            }
            methods::SAVE_CUSTOM_ACP_AGENT => {
                let agent: crate::custom_acp::CustomAcpAgent = parse_params(params)?;
                let agents = self
                    .sessions
                    .save_custom_acp_agent(agent)
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&agents)
            }
            methods::REMOVE_CUSTOM_ACP_AGENT => {
                let request: RemoveCustomAcpAgentParams = parse_params(params)?;
                let agents = self
                    .sessions
                    .remove_custom_acp_agent(&request.id)
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&agents)
            }
            methods::CHECK_CUSTOM_ACP_AGENT => {
                let agent: crate::custom_acp::CustomAcpAgent = parse_params(params)?;
                let models = komet_harness::AcpHarness::check_custom_agent(&agent)
                    .await
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&models)
            }
            methods::LIST_CUSTOM_ACP_ACCOUNTS => {
                let request: CustomAcpAccountParams = parse_params(params)?;
                let accounts = crate::custom_acp::CustomAcpStore::load_default()
                    .list_accounts(&request.agent_id)
                    .await
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&accounts)
            }
            methods::ADD_CUSTOM_ACP_ACCOUNT => {
                let request: CustomAcpAccountParams = parse_params(params)?;
                let accounts = crate::custom_acp::CustomAcpStore::load_default()
                    .add_account(&request.agent_id)
                    .await
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&accounts)
            }
            methods::LIST_HARNESS_EXTENSIONS => {
                let home = home_dir();
                let items = tokio::task::spawn_blocking(move || komet_harness::ext::scan(&home))
                    .await
                    .map_err(|error| {
                        RpcError::Failed(format!("extension scan task failed: {error}"))
                    })?;
                let overlay = komet_harness::ext::load_overlay();
                let entries = items
                    .into_iter()
                    .map(|item| {
                        let mut enabled = BTreeMap::new();
                        let mut read_only = BTreeMap::new();
                        let mut modified = Vec::new();
                        for agent in item.sources.iter().map(|s| s.agent).collect::<HashSet<_>>() {
                            let slug = agent.as_str().to_string();
                            if let Some(e) = ext_effective_enabled(&item, agent, &overlay) {
                                enabled.insert(slug.clone(), e);
                            }
                            if let Some(reason) = ext_row_readonly(item.kind, item.origin, agent) {
                                read_only.insert(slug, reason);
                            }
                            if overlay
                                .decision(item.kind, item.origin, agent, &item.id)
                                .is_some()
                            {
                                modified.push(agent.as_str().to_string());
                            }
                        }
                        ExtListEntry {
                            item,
                            enabled,
                            read_only,
                            modified,
                        }
                    })
                    .collect::<Vec<_>>();
                RpcReply::value(&entries)
            }
            methods::SET_HARNESS_EXTENSION_ENABLED => {
                let p: SetExtEnabledParams = parse_params(params)?;
                // Refuse decisions komet cannot apply at launch — a stored
                // toggle that does nothing would lie to the user. Clearing
                // (`enabled: null`) is always allowed so stale entries can
                // be reset even if mediation for the agent went away.
                if p.enabled.is_some()
                    && let Some(reason) = ext_row_readonly(p.kind, p.origin, p.harness)
                {
                    return Err(RpcError::Unsupported(reason));
                }
                // Locked read-modify-write: concurrent toggles on different
                // RPC connections must not lose each other's decisions, and
                // a corrupt overlay must error out rather than be replaced
                // by an empty one on the next persist.
                komet_harness::ext::update_overlay(|overlay| match p.enabled {
                    Some(enabled) => {
                        overlay.set_enabled(p.kind, p.origin, p.harness, &p.id, enabled)
                    }
                    None => overlay.clear(p.kind, p.origin, p.harness, &p.id),
                })
                .map_err(|e| RpcError::Failed(format!("ext overlay: {e}")))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::INSTALL_KOMET_SKILL => {
                let p: InstallKometSkillParams = parse_params(params)?;
                let id = sanitize_skill_id(&p.id)?;
                let home = komet_harness::platform::home_dir()
                    .ok_or_else(|| RpcError::Failed("Cannot determine home directory".into()))?;
                let mut body = p.content.unwrap_or_default();
                if body.trim().is_empty()
                    && let Some(url) = p
                        .source_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                {
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        return Err(RpcError::Failed(
                            "sourceUrl must start with http:// or https://".into(),
                        ));
                    }
                    let resp = reqwest::get(url)
                        .await
                        .map_err(|e| RpcError::Failed(format!("Failed to download skill: {e}")))?;
                    if !resp.status().is_success() {
                        return Err(RpcError::Failed(format!(
                            "Skill download failed with HTTP {}",
                            resp.status()
                        )));
                    }
                    body = resp
                        .text()
                        .await
                        .map_err(|e| RpcError::Failed(format!("Failed to read skill body: {e}")))?;
                }
                let final_md = if body.trim_start().starts_with("---") {
                    body
                } else {
                    let name = p
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .unwrap_or(&id);
                    let desc = p
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .unwrap_or("Installed in Komet");
                    let content_body = if body.trim().is_empty() {
                        format!("# {name}\n\n{desc}\n")
                    } else {
                        body
                    };
                    format!("---\nname: {name}\ndescription: {desc}\n---\n\n{content_body}")
                };
                let skill_dir = komet_harness::ext::komet_skills_dir(&home).join(&id);
                tokio::fs::create_dir_all(&skill_dir)
                    .await
                    .map_err(|e| RpcError::Failed(format!("create skill dir: {e}")))?;
                tokio::fs::write(skill_dir.join("SKILL.md"), final_md)
                    .await
                    .map_err(|e| RpcError::Failed(format!("write SKILL.md: {e}")))?;
                RpcReply::value(&serde_json::json!({ "ok": true, "id": id }))
            }
            methods::LIST_AUTOMATIONS => {
                let automations = self.automations()?.automations();
                RpcReply::value(&automations)
            }
            methods::SAVE_AUTOMATION => {
                let p: SaveAutomationParams = parse_params(params)?;
                let automations = self.automations()?;
                p.automation
                    .validate()
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                if !p.automation.allowed_composio_tools.is_empty()
                    && !komet_harness::capabilities::supports_dynamic_mcp_bool(p.automation.harness)
                {
                    return Err(RpcError::Failed(format!(
                        "{} does not support connected tools in automation runs",
                        p.automation.harness.as_str()
                    )));
                }
                for target in &p.automation.targets {
                    self.validate_automation_target(&p.automation.owner_environment_id, target)?;
                }
                let automation = automations
                    .upsert(p.automation)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&automation)
            }
            methods::SET_AUTOMATION_ENABLED => {
                let p: AutomationEnabledParams = parse_params(params)?;
                let automation = self
                    .automations()?
                    .set_enabled(&p.id, p.enabled)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&automation)
            }
            methods::DELETE_AUTOMATION => {
                let p: AutomationIdParams = parse_params(params)?;
                self.automations()?
                    .remove(&p.id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::RUN_AUTOMATION_NOW => {
                let p: AutomationRunParams = parse_params(params)?;
                let source_id = p
                    .source_id
                    .unwrap_or_else(|| format!("manual:{}", crate::new_id()));
                let automation = self
                    .automations()?
                    .get(&p.id)
                    .ok_or_else(|| RpcError::Failed("no such automation".into()))?;
                if !automation.enabled {
                    return Err(RpcError::Failed("automation is paused".into()));
                }
                let requested = self
                    .automations()?
                    .request_run(&p.id, &source_id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let requested_run = match requested {
                    crate::RunRequestOutcome::Recorded(run)
                    | crate::RunRequestOutcome::Existing(run) => run,
                };
                for target_run in requested_run.targets.into_iter().filter(|target_run| {
                    target_run.status
                        == komet_proto::automation::AutomationTargetRunStatus::Scheduled
                }) {
                    // Dispatch only persisted target rows. Event batches may
                    // intentionally contain a single project from a larger definition.
                    if let Err(error) = self
                        .dispatch_automation_target(&automation, &source_id, &target_run.target)
                        .await
                    {
                        tracing::warn!(automation = %automation.id, space = %target_run.target.space_id, %error, "automation target dispatch failed");
                    }
                }
                let run = self
                    .automations()?
                    .runs(Some(&p.id), Some(100))
                    .into_iter()
                    .find(|run| run.source_id == source_id)
                    .ok_or_else(|| RpcError::Failed("automation run record disappeared".into()))?;
                RpcReply::value(&run)
            }
            methods::DISPATCH_AUTOMATION_TARGET => {
                let p: AutomationTargetRunParams = parse_params(params)?;
                let automation = self
                    .automations()?
                    .get(&p.automation_id)
                    .ok_or_else(|| RpcError::Failed("no such automation".into()))?;
                let run = self
                    .dispatch_automation_target(&automation, &p.source_id, &p.target)
                    .await?;
                RpcReply::value(&run)
            }
            methods::LIST_AUTOMATION_RUNS => {
                let p: AutomationRunsParams = parse_params(params)?;
                let runs = self
                    .automations()?
                    .runs(p.automation_id.as_deref(), p.limit);
                RpcReply::value(&runs)
            }
            methods::WATCH_AUTOMATION_RUNS => {
                let rx = self.automations()?.watch_runs();
                Ok(RpcReply::Stream(watch_stream(rx)))
            }
            methods::REMOVE_KOMET_SKILL => {
                let p: RemoveKometSkillParams = parse_params(params)?;
                let id = sanitize_skill_id(&p.id)?;
                let home = komet_harness::platform::home_dir()
                    .ok_or_else(|| RpcError::Failed("Cannot determine home directory".into()))?;
                let skill_dir = komet_harness::ext::komet_skills_dir(&home).join(&id);
                if skill_dir.exists() {
                    tokio::fs::remove_dir_all(&skill_dir)
                        .await
                        .map_err(|e| RpcError::Failed(format!("remove skill dir: {e}")))?;
                }
                let _ = komet_harness::ext::update_overlay(|overlay| {
                    for agent in komet_harness::ext::KOMET_SKILL_AGENTS {
                        let _ = overlay.clear(
                            komet_harness::ext::ExtKind::Skill,
                            komet_harness::ext::Origin::Komet,
                            *agent,
                            &id,
                        );
                    }
                    Ok(())
                });
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::LIST_MODELS => {
                let p: ListModelsParams = parse_params(params)?;
                // Cache-first off the persistent cache: any known entry serves
                // instantly (no cold agent boot per picker open) and is
                // revalidated in the background, so a probe never blocks the
                // picker and a failing CLI keeps showing its last known list.
                // `force: true` bypasses the cache and probes live — sent on
                // Rescan / Retry, where a failure must surface.
                let models = self
                    .registry
                    .models(p.harness, p.force)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&models)
            }
            methods::START_ORCHESTRATOR => {
                let request: komet_proto::StartOrchestratorRequest = parse_params(params)?;
                let status = self.start_orchestrator(request).await?;
                RpcReply::value(&status)
            }
            methods::APPROVE_ORCHESTRATOR_PLAN => {
                let request: komet_proto::OrchestratorPlanDecisionRequest = parse_params(params)?;
                let status = self.approve_orchestrator_plan(&request.run_id).await?;
                RpcReply::value(&status)
            }
            methods::REJECT_ORCHESTRATOR_PLAN => {
                let request: komet_proto::OrchestratorPlanDecisionRequest = parse_params(params)?;
                let store = self.orchestrator()?;
                let mut run = store
                    .get(&request.run_id)
                    .ok_or_else(|| RpcError::Failed("no such orchestrator run".into()))?;
                if run.status.status != komet_proto::OrchestratorRunStatus::AwaitingPlanApproval {
                    return Err(RpcError::Failed(
                        "orchestrator run is not waiting for plan approval".into(),
                    ));
                }
                run.status.status = komet_proto::OrchestratorRunStatus::Cancelled;
                let run_id = request.run_id.clone();
                store.put(run_id.clone(), run).map_err(RpcError::Failed)?;
                RpcReply::value(&store.get(&run_id).expect("saved run is present").status)
            }
            methods::GET_ORCHESTRATOR_STATUS => {
                let request: komet_proto::GetOrchestratorStatusRequest = parse_params(params)?;
                let status = self
                    .orchestrator()?
                    .get(&request.run_id)
                    .ok_or_else(|| RpcError::Failed("no such orchestrator run".into()))?
                    .status;
                RpcReply::value(&status)
            }
            methods::LIST_COMMANDS => {
                let p: ListModelsParams = parse_params(params)?;
                let commands = match self.registry.resolve(p.harness) {
                    Ok(harness) => harness
                        .commands(p.cwd.as_deref().map(std::path::Path::new))
                        .await
                        .unwrap_or_default(),
                    Err(_) => Vec::new(),
                };
                RpcReply::value(&commands)
            }
            methods::QUEUE_COMMAND => {
                let p: QueueCommandParams = parse_params(params)?;
                let command_id = self
                    .doc_host
                    .queue_command(&p.chat_id, p.command)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "commandId": command_id }))
            }
            methods::WATCH_DOC_MESSAGES => {
                let p: ChatParams = parse_params(params)?;
                let handle = self
                    .doc_host
                    .open(&p.chat_id)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                Ok(RpcReply::Stream(doc_messages_stream(
                    handle.watch_messages(),
                )))
            }
            methods::GET_CONTEXT_USAGE => {
                let p: ChatParams = parse_params(params)?;
                RpcReply::value(&self.sessions.usage_for(&p.chat_id).unwrap_or_default())
            }
            // Live reasoning stream (issue #31): ReasoningDelta only, from
            // "now" (no history replay), quiet after Done. Same hub as the
            // doc path, second consumer — the fold is untouched.
            methods::WATCH_REASONING => {
                let p: ChatParams = parse_params(params)?;
                let rx = self.sessions.subscribe_live(&p.chat_id);
                Ok(RpcReply::Stream(reasoning_stream(rx)))
            }
            // Live activity: same hub, ephemeral frames only. The engine's
            // in-memory subagent counters ride along so a viewer reads the
            // host's numbers rather than measuring the wire.
            methods::WATCH_ACTIVITY => {
                let p: ChatParams = parse_params(params)?;
                let rx = self.sessions.subscribe_live(&p.chat_id);
                let feeds = self.sessions.subagent_feeds();
                Ok(RpcReply::Stream(activity_stream(rx, feeds, p.chat_id)))
            }
            // Per-tool request/response detail from the journal (issue #10,
            // complement of #31): explicit Unavailable when the journal has
            // nothing — host offline, file absent/rotated, unknown id. Never
            // panics, never blocks.
            methods::GET_TOOL_DETAIL => {
                let p: ToolDetailParams = parse_params(params)?;
                let events = self.sessions.tool_events(&p.chat_id, &p.part_id);
                RpcReply::value(&tool_detail_reply(&events))
            }
            // A subagent's transcript, projected from the journal (Task 4):
            // subscribe before the projection so the two halves of the view
            // overlap on `seq` rather than leave a hole, and answer with an
            // explicit header when this host has nothing to project.
            methods::WATCH_SUBAGENT => {
                let p: SubagentWatchParams = parse_params(params)?;
                let (replay, rx) = self
                    .sessions
                    .subscribe_subagent(&p.chat_id, &p.parent_tool_use_id, p.after_seq)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                let parent = p.parent_tool_use_id;
                match replay {
                    Some(replay) => Ok(RpcReply::Stream(subagent_stream(Some(replay), rx, parent))),
                    // No journal here — unless a run is live on this host, in
                    // which case the feed is starting and the next frame will
                    // carry it.
                    None if self.sessions.is_running(&p.chat_id) => Ok(RpcReply::Stream(
                        subagent_stream(Some(Vec::new()), rx, parent),
                    )),
                    None => Ok(RpcReply::Stream(subagent_stream(None, rx, parent))),
                }
            }
            // The recap a compaction line offers on demand. The journal is
            // host-local, so this is answered by the device that ran the agent
            // (hence `forwardable`); anywhere else it is an honest Unavailable.
            methods::GET_COMPACTION_SUMMARY => {
                let p: CompactionSummaryParams = parse_params(params)?;
                let summary = self
                    .sessions
                    .compaction_summary(&p.chat_id, &p.compaction_id);
                RpcReply::value(&compaction_summary_reply(summary))
            }
            methods::COMPACT_SESSION => {
                let p: CompactSessionParams = parse_params(params)?;
                let reply = self
                    .sessions
                    .compact_session(&p.chat_id)
                    .await
                    .map_err(RpcError::Failed)?;
                RpcReply::value(&reply)
            }
            methods::PROBE_SYNC => {
                self.workspace.probe();
                self.doc_host.probe_open_chats();
                RpcReply::value(&serde_json::json!({}))
            }
            methods::SYNC_STATUS => {
                fn room_json(s: &komet_sync::RoomStatsSnapshot) -> serde_json::Value {
                    serde_json::json!({
                        "connected": s.connected,
                        "lastPushedMs": s.last_pushed_ms,
                        "lastAckMs": s.last_ack_ms,
                        "rejoins": s.rejoins,
                        "probes": s.probes,
                        "fullResyncs": s.full_resyncs,
                        "disconnects": s.disconnects,
                        "rejected": s.rejected,
                    })
                }
                let workspace = self.workspace.sync_status();
                let chats: Vec<serde_json::Value> = self
                    .doc_host
                    .sync_statuses()
                    .iter()
                    .map(|(chat_id, room)| {
                        serde_json::json!({
                            "chatId": chat_id,
                            "room": room.as_ref().map(room_json),
                        })
                    })
                    .collect();
                RpcReply::value(&serde_json::json!({
                    "deviceId": self.doc_host.device_id(),
                    "nowMs": crate::now_ms(),
                    "workspace": workspace.as_ref().map(room_json),
                    "chats": chats,
                }))
            }
            methods::SYNC_LEGACY => RpcReply::value(&serde_json::json!({
                "deviceId": self.doc_host.device_id(),
                "chats": self.doc_host.legacy_chat_rows(),
            })),
            methods::SYNC_MIGRATE => {
                #[derive(serde::Deserialize)]
                struct MigrateParams {
                    #[serde(rename = "dryRun", default)]
                    dry_run: bool,
                }
                let p: MigrateParams = parse_params(params)?;
                RpcReply::value(&self.doc_host.migrate_legacy(p.dry_run).await)
            }
            methods::WATCH_CHATS => {
                Ok(RpcReply::Stream(watch_stream(self.workspace.watch_chats())))
            }
            methods::WATCH_DEVICES => Ok(RpcReply::Stream(watch_stream(
                self.workspace.watch_devices(),
            ))),
            methods::WATCH_SPACES => Ok(RpcReply::Stream(watch_stream(
                self.workspace.watch_spaces(),
            ))),
            methods::WATCH_SESSIONS => {
                // Local live statuses merged with remote devices' workspace rows.
                let merged = self
                    .workspace
                    .merged_sessions_watch(self.sessions.watch_sessions());
                // Inside an environment, only chats that exist in *that* environment
                // may surface: a local session must never appear in a remote sidebar
                // (and fire its notifications there).
                let merged = match &self.environment {
                    None => merged,
                    Some(_) => sessions_in_registry(merged, self.workspace.watch_chats()),
                };
                Ok(RpcReply::Stream(watch_stream(merged)))
            }
            methods::LIST_ENVIRONMENTS => RpcReply::value(&self.envs()?.list()),
            methods::WATCH_ENVIRONMENTS => Ok(RpcReply::Stream(watch_stream(self.envs()?.watch()))),
            methods::PREVIEW_ENVIRONMENT => {
                #[derive(serde::Deserialize)]
                struct Preview {
                    link: String,
                }
                let preview: Preview = crate::rpc::parse_params(params)?;
                let payload = komet_proto::decode_pair_link(&preview.link)
                    .map_err(|err| RpcError::Failed(format!("invalid_link: {err}")))?;
                RpcReply::value(&serde_json::json!({
                    "label": payload.label,
                    "url": payload.url,
                }))
            }
            methods::ADD_ENVIRONMENT => {
                #[derive(serde::Deserialize)]
                struct Add {
                    link: String,
                }
                let add: Add = crate::rpc::parse_params(params)?;
                let env = self
                    .envs()?
                    .add(&add.link)
                    .await
                    .map_err(|err| RpcError::Failed(err.code()))?;
                RpcReply::value(&env)
            }
            methods::REMOVE_ENVIRONMENT => {
                #[derive(serde::Deserialize)]
                struct Remove {
                    id: String,
                    #[serde(default)]
                    purge: bool,
                }
                let remove: Remove = crate::rpc::parse_params(params)?;
                self.envs()?
                    .remove(&remove.id, remove.purge)
                    .await
                    .map_err(|err| RpcError::Failed(err.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::ENVIRONMENT_LINK => {
                #[derive(serde::Deserialize)]
                struct Link {
                    id: String,
                }
                let ask: Link = crate::rpc::parse_params(params)?;
                let link = self
                    .envs()?
                    .pair_link(&ask.id)
                    .ok_or_else(|| {
                        RpcError::Failed(
                            "pairing_invitation_required: create an invitation on the server with `komet access invite`"
                                .to_string(),
                        )
                    })?;
                RpcReply::value(&serde_json::json!({ "link": link }))
            }
            methods::GET_MEMORY_STATUS => {
                let Some(indexer) = self.sessions.memory() else {
                    return RpcReply::value(&serde_json::json!({
                        "available": false,
                        "enabled": false,
                        "retentionDays": komet_memory::RETENTION_DAYS,
                        "dir": null,
                        "events": 0,
                        "chats": 0,
                        "bytes": 0,
                        "processCpuMs": null,
                        "processPeakRssBytes": null,
                        "fts": false,
                        "untrackedChats": 0,
                        "projects": [],
                    }));
                };
                let (events, chats) = indexer
                    .totals()
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let (bytes, process_cpu_ms, process_peak_rss_bytes) = indexer
                    .resource_stats()
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let projects = indexer
                    .list_projects()
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let usage_week = indexer
                    .usage_stats(7)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "available": true,
                    "enabled": indexer.global_enabled(),
                    "retentionDays": komet_memory::RETENTION_DAYS,
                    "dir": indexer.store_dir().display().to_string(),
                    "events": events,
                    "chats": chats,
                    "bytes": bytes,
                    "processCpuMs": process_cpu_ms,
                    "processPeakRssBytes": process_peak_rss_bytes,
                    "fts": indexer.service().fts_enabled(),
                    "untrackedChats": indexer.untracked_journal_chats(),
                    "usageWeek": {
                        "briefings": usage_week.briefings,
                        "briefingChars": usage_week.briefing_chars,
                        "memoryCalls": usage_week
                            .memory_calls
                            .iter()
                            .map(|(metric, count)| {
                                serde_json::json!({ "metric": metric, "count": count })
                            })
                            .collect::<Vec<_>>(),
                        "sessionsBriefed": usage_week.sessions_briefed,
                        "sessionsUnbriefed": usage_week.sessions_unbriefed,
                        "readFilesBriefed": usage_week.read_files_briefed,
                        "readFilesUnbriefed": usage_week.read_files_unbriefed,
                    },
                    "projects": projects,
                }))
            }
            methods::SET_MEMORY_ENABLED => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    enabled: bool,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                indexer
                    .set_global_enabled(p.enabled)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "enabled": p.enabled }))
            }
            methods::SET_MEMORY_PROJECT_ENABLED => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    enabled: bool,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                indexer
                    .set_enabled(&p.project_id, p.enabled)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::SET_MEMORY_PROJECT_EXCLUSIONS => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    // No serde default: clearing exclusions is an explicit
                    // `[]`, never an accidentally omitted field.
                    exclusions: Vec<String>,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                indexer
                    .set_exclusions(&p.project_id, &p.exclusions)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::FORGET_MEMORY_PROJECT => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let removed = indexer
                    .forget_project(&p.project_id)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "removed": removed }))
            }
            methods::FORGET_ALL_MEMORY => {
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let removed = indexer
                    .forget_all()
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "removed": removed }))
            }
            methods::IMPORT_MEMORY_HISTORY => {
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                // The import flag is only consumed by an enabled catch-up;
                // accepting it while disabled would silently arm a surprise
                // backfill on the next re-enable instead of running now.
                if !indexer.global_enabled() {
                    return Err(RpcError::Failed("memory indexing is disabled".into()));
                }
                indexer.request_history_import();
                RpcReply::value(&serde_json::json!({ "started": true }))
            }
            methods::GET_MEMORY_FACTS => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    #[serde(default)]
                    chat_id: Option<String>,
                    #[serde(default)]
                    include_stale: bool,
                    #[serde(default)]
                    limit: Option<usize>,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let facts = indexer
                    .facts(
                        &p.project_id,
                        p.chat_id.as_deref(),
                        p.include_stale,
                        p.limit.unwrap_or(20),
                    )
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "facts": facts }))
            }
            methods::FORGET_MEMORY_FACT => {
                #[derive(serde::Deserialize)]
                struct P {
                    id: i64,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let removed = indexer
                    .forget_fact(p.id)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "removed": removed }))
            }
            methods::PROMOTE_MEMORY_FACT => {
                #[derive(serde::Deserialize)]
                struct P {
                    id: i64,
                    confirmed: bool,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let promoted = indexer
                    .promote_fact_to_global(p.id, p.confirmed)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "promoted": promoted }))
            }
            methods::EXPORT_MEMORY_OBSIDIAN => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    destination: String,
                }
                let p: P = parse_params(params)?;
                let destination = std::path::PathBuf::from(p.destination.trim());
                if !destination.is_absolute() {
                    return Err(RpcError::BadParams(
                        "Obsidian export destination must be an absolute path".into(),
                    ));
                }
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let report = indexer
                    .export_obsidian(&p.project_id, &destination)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "facts": report.facts,
                    "sessions": report.sessions,
                    "destination": destination,
                }))
            }
            methods::GET_MEMORY_PROJECT_GRAPH => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    #[serde(default)]
                    limit: Option<usize>,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let files = indexer
                    .project_graph(&p.project_id, p.limit.unwrap_or(20))
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({"files": files}))
            }
            methods::GET_MEMORY_ACTIVITY => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    project_id: String,
                    #[serde(default)]
                    limit: Option<usize>,
                }
                let p: P = parse_params(params)?;
                let indexer = self
                    .sessions
                    .memory()
                    .ok_or_else(|| RpcError::Failed("memory unavailable".into()))?;
                let events = indexer
                    .recent_activity(&p.project_id, p.limit.unwrap_or(50))
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({"events": events}))
            }
            methods::LOCAL_DEVICE => {
                RpcReply::value(&serde_json::json!({ "deviceId": self.doc_host.device_id() }))
            }
            // Browser visible → agent (spec 2026-11-24). IPC-only en pratique :
            // LOCAL_ONLY rejette les connexions d'environnement, et la méthode
            // n'est pas relay-forwardable.
            methods::POLL_BROWSER_JOBS => {
                let max = params
                    .get("max")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(8)
                    .min(32) as usize;
                match self.sessions.browser_bridge() {
                    Some(bridge) => {
                        RpcReply::value(&serde_json::json!({ "jobs": bridge.poll(max) }))
                    }
                    None => RpcReply::value(&serde_json::json!({ "jobs": [] })),
                }
            }
            methods::BROWSER_JOB_RESULT => {
                let frame: crate::browser_bridge::BrowserJobResultFrame = parse_params(params)?;
                let bridge = self
                    .sessions
                    .browser_bridge()
                    .ok_or_else(|| RpcError::Failed("browser bridge not wired".to_string()))?;
                bridge.complete(frame);
                RpcReply::value(&serde_json::json!({}))
            }
            methods::LOCAL_IMPORT_STATUS => {
                let importer = self.local_importer()?.clone();
                let status = tokio::task::spawn_blocking(move || importer.status())
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&status)
            }
            methods::IMPORT_LOCAL_WORKSPACE => {
                let importer = self.local_importer()?.clone();
                // Progress rides an unbounded channel: the importer is
                // blocking (sqlite + fs) and must never wedge on a slow
                // viewer; items are tiny and bounded by the chat count.
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
                tokio::task::spawn_blocking(move || {
                    let emit = |event: crate::local_import::ImportEvent| {
                        if let Ok(item) = serde_json::to_value(&event) {
                            let _ = tx.send(item);
                        }
                    };
                    if let Err(err) = importer.run(emit) {
                        tracing::error!(error = %err, "local import failed");
                        let _ = tx.send(serde_json::json!({
                            "kind": "summary",
                            "importedChats": 0, "importedSpaces": 0,
                            "skippedChats": 0, "skippedSpaces": 0,
                            "journalsCopied": 0, "ledgerRowsMerged": 0,
                            "errors": [format!("{err}")],
                        }));
                    }
                    // tx drops here — the stream ends after the summary item.
                });
                Ok(RpcReply::Stream(Box::pin(futures::stream::poll_fn(
                    move |cx| rx.poll_recv(cx),
                ))))
            }
            methods::UPDATE_STATUS => Ok(RpcReply::Stream(watch_stream(self.updater()?.watch()))),
            methods::CHECK_UPDATE => {
                self.updater()?.check_now();
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::APPLY_UPDATE => {
                let version = self
                    .updater()?
                    .apply()
                    .await
                    .map_err(|e| RpcError::Failed(format!("{e:#}")))?;
                RpcReply::value(&serde_json::json!({ "ok": true, "version": version }))
            }
            methods::MUTATE => {
                let p: MutateParams = parse_params(params)?;
                self.mutate(p)?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::WATCH_CHECKOUT_DIFFS => {
                Ok(RpcReply::Stream(watch_stream(self.diff_sync.watch_diffs())))
            }
            // One-shot scoped capture for the Changes pane: `branch` diffs the
            // working tree against merge-base(baseRef, HEAD); `turn` diffs the
            // turn-start tree snapshot against the current tree; anything else
            // is the plain working-tree capture.
            methods::GET_CHECKOUT_DIFF => {
                // Keep the scoped-diff future off the dispatcher's stack. The
                // per-commit path adds another nested git-capture future.
                Box::pin(async move {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct P {
                        cwd: String,
                        #[serde(default)]
                        mode: String,
                        base_ref: Option<String>,
                        chat_id: Option<String>,
                        commit_sha: Option<String>,
                    }
                    let p: P = parse_params(params)?;
                    let identity = self
                        .repos
                        .checkout_identity(std::path::Path::new(&p.cwd))
                        .await
                        .map_err(|e| RpcError::Failed(e.to_string()))?;
                    let root = identity.root.as_path();
                    let snapshot = match p.mode.as_str() {
                        "branch" => {
                            let base_ref = p
                                .base_ref
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("baseRef required".into()))?;
                            let base = crate::diff_sync::merge_base(root, base_ref)
                                .await
                                .map_err(|e| RpcError::Failed(e.to_string()))?;
                            crate::diff_sync::capture_diff_against(&self.repos, root, Some(&base))
                                .await
                        }
                        // One commit's own changes (History → per-commit tab):
                        // parent (or the empty tree) vs the commit itself.
                        "commit" => {
                            let sha = p
                                .commit_sha
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("commitSha required".into()))?;
                            crate::diff_sync::capture_commit_diff(&self.repos, root, sha).await
                        }
                        "turn" => {
                            let chat_id = p
                                .chat_id
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("chatId required".into()))?;
                            let snapshot = self
                                .diff_sync
                                .turn_snapshot(chat_id)
                                .filter(|s| s.root == identity.root)
                                .ok_or_else(|| RpcError::Failed("no turn recorded".into()))?;
                            crate::diff_sync::capture_turn_diff(&self.repos, root, &snapshot.tree)
                                .await
                        }
                        _ => crate::diff_sync::capture_diff(&self.repos, root).await,
                    }
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                    RpcReply::value(&komet_proto::CheckoutDiff {
                        checkout_id: identity.id,
                        device_id: self.doc_host.device_id().to_string(),
                        cwd: identity.root.to_string_lossy().to_string(),
                        patch: snapshot.patch,
                        files: snapshot.files,
                        additions: snapshot.additions,
                        deletions: snapshot.deletions,
                        truncated: snapshot.truncated,
                        checksum: snapshot.checksum,
                        updated_at: chrono::Utc::now(),
                    })
                })
                .await
            }
            methods::GET_CHECKOUT_FILE_DIFF_TEXT => {
                // This branch contains several large nested async futures. Keep it
                // behind an allocation so every unrelated RPC does not carry that
                // state in `EngineRpc::handle`'s stack frame.
                Box::pin(async move {
                    let p: komet_proto::GetCheckoutFileDiffTextRequest = parse_params(params)?;
                    let identity =
                        Box::pin(self.repos.checkout_identity(std::path::Path::new(&p.cwd)))
                            .await
                            .map_err(|error| RpcError::Failed(error.to_string()))?;
                    if identity.id != p.checkout_id {
                        return Err(RpcError::Failed("checkoutId does not match cwd".into()));
                    }
                    let root = identity.root.as_path();
                    let (snapshot, base, target) = match p.mode.as_str() {
                        "branch" => {
                            let base_ref = p
                                .base_ref
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("baseRef required".into()))?;
                            let base = Box::pin(crate::diff_sync::merge_base(root, base_ref))
                                .await
                                .map_err(|error| RpcError::Failed(error.to_string()))?;
                            let snapshot = Box::pin(crate::diff_sync::capture_diff_against(
                                &self.repos,
                                root,
                                Some(&base),
                            ))
                            .await
                            .map_err(|error| RpcError::Failed(error.to_string()))?;
                            (snapshot, base, None)
                        }
                        "commit" => {
                            let sha = p
                                .commit_sha
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("commitSha required".into()))?;
                            let base =
                                Box::pin(crate::diff_sync::commit_diff_base(root, sha)).await;
                            let snapshot = Box::pin(crate::diff_sync::capture_commit_diff(
                                &self.repos,
                                root,
                                sha,
                            ))
                            .await
                            .map_err(|error| RpcError::Failed(error.to_string()))?;
                            (snapshot, base, Some(sha.to_string()))
                        }
                        "turn" => {
                            let chat_id = p
                                .chat_id
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("chatId required".into()))?;
                            let turn = self
                                .diff_sync
                                .turn_snapshot(chat_id)
                                .filter(|snapshot| snapshot.root == identity.root)
                                .ok_or_else(|| RpcError::Failed("no turn recorded".into()))?;
                            let snapshot = Box::pin(crate::diff_sync::capture_turn_diff(
                                &self.repos,
                                root,
                                &turn.tree,
                            ))
                            .await
                            .map_err(|error| RpcError::Failed(error.to_string()))?;
                            (snapshot, turn.tree, None)
                        }
                        _ => {
                            let base = Box::pin(crate::diff_sync::working_diff_base(root))
                                .await
                                .map_err(|error| RpcError::Failed(error.to_string()))?;
                            let snapshot =
                                Box::pin(crate::diff_sync::capture_diff(&self.repos, root))
                                    .await
                                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                            (snapshot, base, None)
                        }
                    };
                    let stale = || komet_proto::CheckoutFileDiffText {
                        diff_checksum: p.diff_checksum.clone(),
                        old_text: None,
                        new_text: None,
                        old_content_hash: None,
                        new_content_hash: None,
                        binary: false,
                        truncated: false,
                        stale: true,
                    };
                    if snapshot.checksum != p.diff_checksum {
                        return RpcReply::value(&stale());
                    }
                    let file = snapshot
                        .files
                        .iter()
                        .find(|file| file.path == p.path)
                        .ok_or_else(|| {
                            RpcError::Failed("path is not part of diff snapshot".into())
                        })?;
                    let pair = Box::pin(crate::diff_sync::read_diff_file_text_at(
                        root,
                        &base,
                        target.as_deref(),
                        file,
                    ))
                    .await
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                    let current = match p.mode.as_str() {
                        "branch" => {
                            Box::pin(crate::diff_sync::capture_diff_against(
                                &self.repos,
                                root,
                                Some(&base),
                            ))
                            .await
                        }
                        "turn" => {
                            Box::pin(crate::diff_sync::capture_turn_diff(
                                &self.repos,
                                root,
                                &base,
                            ))
                            .await
                        }
                        "commit" => {
                            let sha = p
                                .commit_sha
                                .as_deref()
                                .ok_or_else(|| RpcError::Failed("commitSha required".into()))?;
                            Box::pin(crate::diff_sync::capture_commit_diff(
                                &self.repos,
                                root,
                                sha,
                            ))
                            .await
                        }
                        _ => Box::pin(crate::diff_sync::capture_diff(&self.repos, root)).await,
                    }
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                    if current.checksum != p.diff_checksum {
                        return RpcReply::value(&stale());
                    }
                    RpcReply::value(&komet_proto::CheckoutFileDiffText {
                        diff_checksum: p.diff_checksum,
                        old_text: pair.old_text,
                        new_text: pair.new_text,
                        old_content_hash: pair.old_content_hash,
                        new_content_hash: pair.new_content_hash,
                        binary: pair.binary,
                        truncated: pair.truncated,
                        stale: false,
                    })
                })
                .await
            }
            methods::LIST_REPOS => RpcReply::value(&self.repos.list().await),
            methods::ADD_REPO => {
                #[derive(Deserialize)]
                struct P {
                    path: String,
                }
                let p: P = parse_params(params)?;
                let repo = self
                    .repos
                    .add(&p.path)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&repo)
            }
            methods::CLONE_REPO => {
                #[derive(Deserialize)]
                struct P {
                    url: String,
                }
                let p: P = parse_params(params)?;
                let repo = self
                    .repos
                    .clone_repo(&p.url)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&repo)
            }
            methods::CREATE_REPO => {
                #[derive(Deserialize)]
                struct P {
                    name: String,
                }
                let p: P = parse_params(params)?;
                let repo = self
                    .repos
                    .create(&p.name)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&repo)
            }
            methods::LIST_BRANCHES => {
                let p: RepoPathParams = parse_params(params)?;
                let branches = self
                    .repos
                    .branches(std::path::Path::new(&p.repo_path))
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&branches)
            }
            methods::GET_GIT_CHECKOUT_STATE => {
                let p: RepoPathParams = parse_params(params)?;
                let state = self
                    .repos
                    .checkout_state(std::path::Path::new(&p.repo_path))
                    .await;
                RpcReply::value(&state)
            }
            methods::LIST_REFS => {
                let p: RepoPathParams = parse_params(params)?;
                let refs = self
                    .repos
                    .refs(std::path::Path::new(&p.repo_path))
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&refs)
            }
            methods::GET_GITHUB_STATUS => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    #[serde(alias = "repo")]
                    repo_path: String,
                    #[serde(default)]
                    branch: Option<String>,
                }
                let p: P = parse_params(params)?;
                let status = self
                    .repos
                    .github_status_for_branch(
                        std::path::Path::new(&p.repo_path),
                        p.branch.as_deref(),
                    )
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&status)
            }
            methods::GET_GIT_WORKING_TREE => {
                let p: RepoPathParams = parse_params(params)?;
                let status = self
                    .repos
                    .git_working_tree_status(std::path::Path::new(&p.repo_path))
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&status)
            }
            methods::GIT_STAGE_PATHS | methods::GIT_UNSTAGE_PATHS => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    repo_path: String,
                    paths: Vec<String>,
                }
                let p: P = parse_params(params)?;
                let paths: Vec<&str> = p.paths.iter().map(String::as_str).collect();
                if method == methods::GIT_STAGE_PATHS {
                    self.repos
                        .stage_paths(std::path::Path::new(&p.repo_path), &paths)
                        .await
                } else {
                    self.repos
                        .unstage_paths(std::path::Path::new(&p.repo_path), &paths)
                        .await
                }
                .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&())
            }
            methods::GIT_COMMIT => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    repo_path: String,
                    message: String,
                    expected_paths: Vec<String>,
                    expected_index_tree: String,
                }
                let p: P = parse_params(params)?;
                let paths: Vec<&str> = p.expected_paths.iter().map(String::as_str).collect();
                let commit = self
                    .repos
                    .commit_staged(
                        std::path::Path::new(&p.repo_path),
                        &p.message,
                        &paths,
                        &p.expected_index_tree,
                    )
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&commit)
            }
            methods::OPEN_PROJECT => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    repo_path: String,
                    target: crate::repos::ProjectOpenTarget,
                }
                let p: P = parse_params(params)?;
                self.repos
                    .open_project(std::path::Path::new(&p.repo_path), p.target)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&serde_json::json!({ "opened": true }))
            }
            methods::LIST_GIT_HISTORY => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    cwd: String,
                    #[serde(default)]
                    cursor: usize,
                    #[serde(default = "default_git_history_limit")]
                    limit: usize,
                }
                fn default_git_history_limit() -> usize {
                    crate::repos::GIT_HISTORY_DEFAULT_LIMIT
                }
                let p: P = parse_params(params)?;
                let history = self
                    .repos
                    .history(std::path::Path::new(&p.cwd), p.cursor, p.limit)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&history)
            }
            methods::FETCH_ALL => {
                let p: RepoPathParams = parse_params(params)?;
                self.repos
                    .fetch_all(std::path::Path::new(&p.repo_path))
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                // Remote refs are repository state too. Force the checkout
                // watchers to publish a fresh snapshot instead of waiting for
                // the repair tick (some platforms do not report packed-refs).
                self.diff_sync.sync_all();
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::SWITCH_REF => {
                let p: SwitchRefParams = parse_params(params)?;
                let branch = self
                    .repos
                    .switch_ref(std::path::Path::new(&p.repo_path), &p.ref_name)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "branch": branch }))
            }
            methods::LIST_FOLDERS => {
                let p: ListFoldersParams = parse_params(params)?;
                let listing = self
                    .repos
                    .list_folders(p.path)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&listing)
            }
            methods::PROJECT_TRANSFER_PLAN => {
                #[derive(Deserialize)]
                struct P {
                    path: String,
                }
                let p: P = parse_params(params)?;
                let plan = tokio::task::spawn_blocking(move || {
                    crate::project_transfer::plan(std::path::Path::new(&p.path))
                })
                .await
                .map_err(|e| RpcError::Failed(e.to_string()))?
                .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&plan)
            }
            methods::PROJECT_EXPORT_OPEN => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    path: String,
                    #[serde(default)]
                    include_secrets: bool,
                }
                let p: P = parse_params(params)?;
                let store = self.transfers.clone().ok_or_else(|| {
                    RpcError::Failed("project transfers unavailable on this device".into())
                })?;
                let staged = tokio::task::spawn_blocking(move || {
                    store.export(std::path::Path::new(&p.path), p.include_secrets)
                })
                .await
                .map_err(|e| RpcError::Failed(e.to_string()))?
                .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "transferId": staged.id,
                    "files": staged.files,
                    "bytes": staged.bytes,
                    "sha256": staged.sha256,
                }))
            }
            methods::PROJECT_EXPORT_CHUNK => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    transfer_id: String,
                    offset: u64,
                    #[serde(default)]
                    max_bytes: Option<u64>,
                }
                use base64::Engine as _;
                let p: P = parse_params(params)?;
                let store = self.transfers.clone().ok_or_else(|| {
                    RpcError::Failed("project transfers unavailable on this device".into())
                })?;
                let max = p.max_bytes.unwrap_or(crate::project_transfer::CHUNK_BYTES);
                let (chunk, next, done) = store
                    .read_chunk(&p.transfer_id, p.offset, max)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "data": base64::engine::general_purpose::STANDARD.encode(chunk),
                    "nextOffset": next,
                    "done": done,
                }))
            }
            methods::PROJECT_IMPORT_BEGIN => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    name: String,
                    bytes: u64,
                    #[serde(default)]
                    sha256: String,
                }
                let p: P = parse_params(params)?;
                let store = self.transfers.clone().ok_or_else(|| {
                    RpcError::Failed("project transfers unavailable on this device".into())
                })?;
                let staged = store
                    .begin_import(&p.name, p.bytes, &p.sha256)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "transferId": staged.id }))
            }
            methods::PROJECT_IMPORT_CHUNK => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    transfer_id: String,
                    offset: u64,
                    data: String,
                }
                use base64::Engine as _;
                let p: P = parse_params(params)?;
                let store = self.transfers.clone().ok_or_else(|| {
                    RpcError::Failed("project transfers unavailable on this device".into())
                })?;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(&p.data)
                    .map_err(|e| RpcError::BadParams(format!("data is not base64: {e}")))?;
                let received = store
                    .write_chunk(&p.transfer_id, p.offset, &data)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "received": received }))
            }
            methods::PROJECT_IMPORT_COMMIT => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    transfer_id: String,
                    base_path: String,
                    name: String,
                }
                let p: P = parse_params(params)?;
                let store = self.transfers.clone().ok_or_else(|| {
                    RpcError::Failed("project transfers unavailable on this device".into())
                })?;
                let created = tokio::task::spawn_blocking(move || {
                    store.commit_import(&p.transfer_id, std::path::Path::new(&p.base_path), &p.name)
                })
                .await
                .map_err(|e| RpcError::Failed(e.to_string()))?
                .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "path": created.to_string_lossy(),
                }))
            }
            methods::PROJECT_CLONE => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    remote: String,
                    #[serde(default)]
                    branch: Option<String>,
                    base_path: String,
                    name: String,
                }
                let p: P = parse_params(params)?;
                let base = crate::project_transfer::expand_base(std::path::Path::new(&p.base_path));
                std::fs::create_dir_all(&base)
                    .map_err(|e| RpcError::Failed(format!("destination: {e}")))?;
                // Same "never overwrite" rule as the archive path.
                let target = crate::project_transfer::resolve_destination(&base, &p.name)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                let created = self
                    .repos
                    .clone_into(&p.remote, p.branch.as_deref(), &target)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({
                    "path": created.to_string_lossy(),
                }))
            }
            methods::PROJECT_TRANSFER_CANCEL => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct P {
                    transfer_id: String,
                }
                let p: P = parse_params(params)?;
                if let Some(store) = self.transfers.clone() {
                    store.cancel(&p.transfer_id);
                }
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::SEARCH_FILES => {
                let p: FileSearchParams = parse_params(params)?;
                if p.query.chars().count() > 256 {
                    return Err(RpcError::BadParams(
                        "SearchFiles query must not exceed 256 characters".into(),
                    ));
                }
                let matches = tokio::time::timeout(FILE_SEARCH_RPC_TIMEOUT, async {
                    let root = self.file_search_root(&p).await?;
                    let featured_paths = p
                        .chat_id
                        .as_deref()
                        .filter(|_| p.query.is_empty())
                        .map(|chat_id| self.featured_file_paths(chat_id))
                        .unwrap_or_default();
                    self.repos
                        .search_files(root, p.query, featured_paths)
                        .await
                        .map_err(|e| RpcError::Failed(e.to_string()))
                })
                .await
                .map_err(|_| RpcError::Failed("file search timed out".into()))??;
                RpcReply::value(&matches)
            }
            methods::LIST_WORKSPACE_DIRECTORY => {
                let request: komet_proto::ListWorkspaceDirectoryRequest = parse_params(params)?;
                let page = tokio::time::timeout(
                    crate::workspace_files::WORKSPACE_FILE_RPC_TIMEOUT,
                    self.workspace_files.list_directory(request),
                )
                .await
                .map_err(|_| RpcError::Failed("workspace directory listing timed out".into()))?
                .map_err(RpcError::from)?;
                RpcReply::value(&page)
            }
            methods::SEARCH_WORKSPACE_FILES => {
                let request: komet_proto::SearchWorkspaceFilesRequest = parse_params(params)?;
                let matches = tokio::time::timeout(
                    crate::workspace_files::WORKSPACE_FILE_RPC_TIMEOUT,
                    self.workspace_files.search(request),
                )
                .await
                .map_err(|_| RpcError::Failed("workspace file search timed out".into()))?
                .map_err(RpcError::from)?;
                RpcReply::value(&matches)
            }
            methods::READ_WORKSPACE_FILE => {
                let request: komet_proto::ReadWorkspaceFileRequest = parse_params(params)?;
                let file = tokio::time::timeout(
                    crate::workspace_files::WORKSPACE_FILE_RPC_TIMEOUT,
                    self.workspace_files.read_file(request),
                )
                .await
                .map_err(|_| RpcError::Failed("workspace file read timed out".into()))?
                .map_err(RpcError::from)?;
                RpcReply::value(&file)
            }
            methods::WRITE_WORKSPACE_FILE => {
                let request: komet_proto::WriteWorkspaceFileRequest = parse_params(params)?;
                let outcome = tokio::time::timeout(
                    crate::workspace_files::WORKSPACE_FILE_RPC_TIMEOUT,
                    self.workspace_files.write_file(request),
                )
                .await
                .map_err(|_| RpcError::Failed("workspace file write timed out".into()))?
                .map_err(RpcError::from)?;
                RpcReply::value(&outcome)
            }
            methods::WATCH_WORKSPACE_FILES => {
                let request: komet_proto::WatchWorkspaceFilesRequest = parse_params(params)?;
                let subscription = self
                    .workspace_files
                    .watch_files(request)
                    .await
                    .map_err(RpcError::from)?;
                let stream = futures::stream::unfold(subscription, |mut subscription| async move {
                    let changes = subscription.recv().await?;
                    let value = serde_json::to_value(changes).ok()?;
                    Some((value, subscription))
                });
                Ok(RpcReply::Stream(stream.boxed()))
            }
            methods::CREATE_WORKTREE => {
                let p: CreateWorktreeParams = parse_params(params)?;
                let worktree = self
                    .repos
                    .create_worktree(std::path::Path::new(&p.repo_path), &p.branch)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&worktree)
            }
            methods::DELETE_WORKTREE => {
                let p: DeleteWorktreeParams = parse_params(params)?;
                self.repos
                    .delete_worktree(
                        std::path::Path::new(&p.repo_path),
                        std::path::Path::new(&p.worktree_path),
                    )
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::OPEN_TERMINAL => {
                let p: OpenTerminalParams = parse_params(params)?;
                // Chat checkout when a session exists; otherwise the canvas
                // project's folder. Missing both (or a row with no cwd) falls
                // back to the home directory.
                let cwd =
                    terminal_cwd(&self.workspace, p.chat_id.as_deref(), p.space_id.as_deref());
                let session = self
                    .terminals
                    .open(&cwd, p.cols, p.rows)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&session)
            }
            methods::SUBSCRIBE_TERMINAL => {
                let p: SubscribeTerminalParams = parse_params(params)?;
                let rx = self
                    .terminals
                    .subscribe(&p.terminal_id, p.after_seq)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                let stream = futures::stream::unfold(rx, |mut rx| async move {
                    let event = rx.recv().await?;
                    let value = serde_json::to_value(&event).ok()?;
                    Some((value, rx))
                });
                Ok(RpcReply::Stream(stream.boxed()))
            }
            methods::WRITE_TERMINAL => {
                let p: WriteTerminalParams = parse_params(params)?;
                self.terminals
                    .write(&p.terminal_id, &p.data)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::RESIZE_TERMINAL => {
                let p: ResizeTerminalParams = parse_params(params)?;
                self.terminals
                    .resize(&p.terminal_id, p.cols, p.rows)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::CLOSE_TERMINAL => {
                let p: TerminalIdParams = parse_params(params)?;
                self.terminals
                    .close(&p.terminal_id)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::LIST_TERMINALS => RpcReply::value(&serde_json::json!({
                "terminals": self.terminals.list_terminals()
            })),
            methods::READ_TERMINAL_SCREEN => {
                let p: TerminalIdParams = parse_params(params)?;
                let screen = self
                    .terminals
                    .screen_text(&p.terminal_id)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&screen)
            }
            methods::READ_TERMINAL_TAIL => {
                let p: ReadTerminalTailParams = parse_params(params)?;
                let tail = self
                    .terminals
                    .tail_text(&p.terminal_id, p.lines)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&tail)
            }
            methods::READ_TERMINAL_DELTA => {
                let p: ReadTerminalDeltaParams = parse_params(params)?;
                let delta = self
                    .terminals
                    .text_delta(&p.terminal_id, p.since_seq)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&delta)
            }
            methods::LIST_AGENT_ACCOUNTS => {
                let p: ListAgentAccountsParams = parse_params(params)?;
                let mode = crate::agent_accounts::UsageMode::from_params(
                    p.usage_mode.as_deref(),
                    p.force_usage,
                );
                let snapshot = self
                    .agent_accounts
                    .list(mode)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&snapshot)
            }
            methods::GET_USAGE_REPORT => {
                let p: GetUsageReportParams = parse_params(params)?;
                let mode = crate::agent_accounts::UsageMode::from_params(
                    p.usage_mode.as_deref(),
                    p.force_usage,
                );
                let harnesses = if p.agents.is_empty() {
                    vec![HarnessId::ClaudeCode, HarnessId::Codex]
                } else {
                    p.agents
                };
                let snapshot = self
                    .agent_accounts
                    .list_only(mode, &harnesses)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                let now = chrono::Utc::now();
                let store = self.sessions.usage_store();
                // Measured usage is tagged with the account active when each
                // turn ran; aggregate only rows visible to the account the
                // Providers page currently selects (untagged legacy rows
                // still count — they cannot be attributed).
                let active_accounts: HashMap<HarnessId, String> = harnesses
                    .iter()
                    .filter_map(|harness| {
                        self.agent_accounts
                            .active_account_key(*harness)
                            .map(|key| (*harness, key))
                    })
                    .collect();
                let quota_buckets: std::collections::HashSet<String> = harnesses
                    .iter()
                    .filter_map(|harness| {
                        snapshot
                            .accounts
                            .iter()
                            .find(|account| account.harness == *harness && account.active)
                            .and_then(|account| account.email.as_deref())
                            .map(|email| format!("{}:{email}", harness.as_str()))
                    })
                    .collect();
                let local_readers: Vec<(
                    HarnessId,
                    std::sync::Arc<dyn crate::usage_sources::LocalUsageReader>,
                    Option<crate::usage_sources::ActivationTimeline>,
                )> = harnesses
                    .iter()
                    .filter_map(|harness| {
                        self.agent_accounts.local_reader(*harness).map(|reader| {
                            (
                                *harness,
                                reader,
                                self.agent_accounts.usage_timeline(*harness),
                            )
                        })
                    })
                    .collect();
                let active_accounts_blocking = active_accounts.clone();
                let (report_data, mut local_by_harness) = tokio::task::spawn_blocking(move || {
                    let report_data = store
                        .as_ref()
                        .map(|store| {
                            store.collect_report_data(
                                now,
                                &active_accounts_blocking,
                                &quota_buckets,
                                2,
                            )
                        })
                        .unwrap_or_default();
                    let local_by_harness: HashMap<HarnessId, komet_proto::AgentLocalUsage> =
                        local_readers
                            .into_iter()
                            .map(|(harness, reader, timeline)| {
                                let measured = report_data
                                    .measured_keys
                                    .get(&harness)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                let local = crate::usage_local::aggregate_local(
                                    reader.as_ref(),
                                    timeline.as_ref(),
                                    active_accounts_blocking.get(&harness).map(String::as_str),
                                    measured,
                                    now,
                                );
                                (harness, local)
                            })
                            .collect();
                    (report_data, local_by_harness)
                })
                .await
                .map_err(|e| RpcError::Failed(format!("usage aggregation failed: {e}")))?;

                let crate::usage::UsageReportData {
                    day,
                    week,
                    month,
                    prev_day,
                    prev_7_days: prev_week,
                    prev_30_days: prev_month,
                    series,
                    measured_keys: _,
                    rate_limits_day,
                    rate_limits_week,
                    rate_limits_month,
                    mut quota_samples,
                } = report_data;
                let rate_limits = (rate_limits_day, rate_limits_week, rate_limits_month);
                let agents = harnesses
                    .into_iter()
                    .map(|harness| {
                        let account = snapshot
                            .accounts
                            .iter()
                            .find(|account| account.harness == harness && account.active)
                            .cloned();
                        let samples = account
                            .as_ref()
                            .and_then(|account| account.email.as_deref())
                            .and_then(|email| {
                                quota_samples.remove(&format!("{}:{email}", harness.as_str()))
                            })
                            .unwrap_or_default();
                        // Draw the newest persisted sample until a live probe
                        // answers: an Offline report is instant and never blank.
                        let mut account = account;
                        if let Some(account) = &mut account
                            && account.usage_windows.is_empty()
                            && let Some((_, windows)) = samples.first()
                        {
                            account.usage_windows = windows.clone();
                        }
                        // Local logs: attribute each turn to the account that
                        // was active when it ran, drop what Komet already
                        // measured, and report coverage — never a silent zero.
                        let local_usage = local_by_harness.remove(&harness);
                        let capability = komet_harness::capabilities::capabilities(harness);
                        let probe_failed = account.as_ref().is_some_and(|account| {
                            self.agent_accounts
                                .usage_probe_failed_at(harness, &account.id)
                                .is_some()
                        });
                        let usage_status = match capability.usage.surface {
                            komet_proto::UsageSurface::ProviderQuota => {
                                match account.as_ref() {
                                    None => komet_proto::AgentUsageStatus::NotReported {
                                        reason: komet_proto::UsageNotReportedReason::NoAccount,
                                        message: "No active account detected, so there is no quota to query"
                                            .into(),
                                    },
                                    Some(account)
                                        if probe_failed && mode != crate::agent_accounts::UsageMode::Offline =>
                                    {
                                        komet_proto::AgentUsageStatus::RetrievalError {
                                            message: if account.usage_windows.is_empty() {
                                                "Live quota refresh failed and no earlier sample is available"
                                                    .into()
                                            } else {
                                                "Live quota refresh failed; showing the last known sample"
                                                    .into()
                                            },
                                            retryable: true,
                                        }
                                    }
                                    Some(account) if !account.usage_windows.is_empty() => {
                                        komet_proto::AgentUsageStatus::Available {
                                            source: komet_proto::UsageSampleSource::ProviderQuota,
                                            collected_at: samples
                                                .first()
                                                .map(|(at, _)| *at)
                                                .or(Some(now)),
                                        }
                                    }
                                    Some(account)
                                        if account.auth_kind
                                            == Some(komet_proto::AgentAuthKind::ApiKey) =>
                                    {
                                        komet_proto::AgentUsageStatus::NotReported {
                                            reason: komet_proto::UsageNotReportedReason::NoProviderEndpoint,
                                            message: "An API-key sign-in exposes no quota endpoint"
                                                .into(),
                                        }
                                    }
                                    Some(_) if mode == crate::agent_accounts::UsageMode::Offline => {
                                        komet_proto::AgentUsageStatus::NotReported {
                                            reason: komet_proto::UsageNotReportedReason::NotCollected,
                                            message: "Opened offline: no live quota probe was attempted"
                                                .into(),
                                        }
                                    }
                                    Some(_) => komet_proto::AgentUsageStatus::RetrievalError {
                                        message: "The provider returned no quota data for the active account"
                                            .into(),
                                        retryable: true,
                                    },
                                }
                            }
                            komet_proto::UsageSurface::LocalLogs => match local_usage.as_ref() {
                                Some(local) if local.coverage != komet_proto::UsageCoverage::Unavailable => {
                                    komet_proto::AgentUsageStatus::Available {
                                        source: komet_proto::UsageSampleSource::LocalLog,
                                        collected_at: Some(now),
                                    }
                                }
                                Some(local) => komet_proto::AgentUsageStatus::NotReported {
                                    reason: komet_proto::UsageNotReportedReason::NoTokenCounter,
                                    message: local.reason.clone().unwrap_or_else(|| {
                                        "The agent's local logs carry no readable token counter".into()
                                    }),
                                },
                                None => komet_proto::AgentUsageStatus::NotReported {
                                    reason: komet_proto::UsageNotReportedReason::NoTokenCounter,
                                    message: "No local usage log found for this agent".into(),
                                },
                            },
                            komet_proto::UsageSurface::MeasuredOnly => {
                                let runs = month
                                    .totals
                                    .get(&harness)
                                    .map(|totals| totals.runs)
                                    .unwrap_or(0);
                                if runs > 0 {
                                    komet_proto::AgentUsageStatus::Available {
                                        source: komet_proto::UsageSampleSource::MeasuredTurns,
                                        collected_at: Some(now),
                                    }
                                } else {
                                    komet_proto::AgentUsageStatus::NotReported {
                                        reason: komet_proto::UsageNotReportedReason::NoProviderEndpoint,
                                        message: "No provider quota endpoint and no token counter; no Komet-measured turn yet"
                                            .into(),
                                    }
                                }
                            }
                        };
                        komet_proto::AgentUsageReport {
                            harness,
                            account,
                            last_quota_at: samples.first().map(|(at, _)| *at),
                            previous_quota: samples.get(1).map(|(at, windows)| {
                                komet_proto::UsageQuotaPoint {
                                    at: *at,
                                    windows: windows.clone(),
                                }
                            }),
                            last_day: day.totals.get(&harness).copied().unwrap_or_default(),
                            last_7_days: week.totals.get(&harness).copied().unwrap_or_default(),
                            last_30_days: month.totals.get(&harness).copied().unwrap_or_default(),
                            day_detail: day.details.get(&harness).cloned().unwrap_or_default(),
                            week_detail: week.details.get(&harness).cloned().unwrap_or_default(),
                            month_detail: month.details.get(&harness).cloned().unwrap_or_default(),
                            prev_day: prev_day.get(&harness).copied().unwrap_or_default(),
                            prev_7_days: prev_week.get(&harness).copied().unwrap_or_default(),
                            prev_30_days: prev_month.get(&harness).copied().unwrap_or_default(),
                            series: series.get(&harness).cloned().unwrap_or_default(),
                            rate_limits: komet_proto::UsageRateLimits {
                                day: rate_limits
                                    .0
                                    .as_ref()
                                    .and_then(|counts| counts.get(&harness).copied()),
                                week: rate_limits
                                    .1
                                    .as_ref()
                                    .and_then(|counts| counts.get(&harness).copied()),
                                month: rate_limits
                                    .2
                                    .as_ref()
                                    .and_then(|counts| counts.get(&harness).copied()),
                            },
                            usage_status,
                            day_cost: day
                                .details
                                .get(&harness)
                                .and_then(crate::usage_pricing::estimate),
                            week_cost: week
                                .details
                                .get(&harness)
                                .and_then(crate::usage_pricing::estimate),
                            month_cost: month
                                .details
                                .get(&harness)
                                .and_then(crate::usage_pricing::estimate),
                            local_usage,
                        }
                    })
                    .collect();
                RpcReply::value(&komet_proto::UsageReport { agents })
            }
            methods::ACTIVATE_AGENT_ACCOUNT => {
                let p: AgentAccountParams = parse_params(params)?;
                let snapshot = self
                    .agent_accounts
                    .activate(p.harness, &p.account_id)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&snapshot)
            }
            methods::FORGET_AGENT_ACCOUNT => {
                let p: AgentAccountParams = parse_params(params)?;
                let snapshot = self
                    .agent_accounts
                    .forget(p.harness, &p.account_id)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&snapshot)
            }
            methods::START_AGENT_LOGIN => {
                let p: StartAgentLoginParams = parse_params(params)?;
                let start = self
                    .agent_accounts
                    .start_login(p.harness)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&start)
            }
            methods::COMPLETE_AGENT_LOGIN => {
                let p: CompleteAgentLoginParams = parse_params(params)?;
                let snapshot = self
                    .agent_accounts
                    .complete_login(&p.login_id, &p.code)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&snapshot)
            }
            methods::POLL_AGENT_LOGIN => {
                let p: LoginIdParams = parse_params(params)?;
                let poll = self
                    .agent_accounts
                    .poll_login(&p.login_id)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&poll)
            }
            methods::CANCEL_AGENT_LOGIN => {
                let p: LoginIdParams = parse_params(params)?;
                self.agent_accounts.cancel_login(&p.login_id);
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::UPLOAD_CHUNK => {
                let p: UploadChunkParams = parse_params(params)?;
                self.uploads
                    .append(&p.upload_id, &p.data, p.seq)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "ok": true }))
            }
            methods::UPLOAD_COMMIT => {
                let p: UploadCommitParams = parse_params(params)?;
                let path = self
                    .uploads
                    .commit(&p.upload_id, &p.file_name)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "path": path }))
            }
            methods::READ_ATTACHMENT_CHUNK => {
                let p: ReadAttachmentChunkParams = parse_params(params)?;
                // Path jail: the uploads dir plus every workspace-known chat cwd.
                let roots: Vec<std::path::PathBuf> = self
                    .workspace
                    .read_chats()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|chat| chat.cwd)
                    .map(std::path::PathBuf::from)
                    .collect();
                let chunk = self
                    .uploads
                    .read_chunk(&p.path, p.offset, &roots)
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&chunk)
            }
            methods::FETCH_TOOL_BLOB => {
                let p: FetchToolBlobParams = parse_params(params)?;
                let text = self
                    .doc_host
                    .fetch_tool_blob(&p.blob_ref)
                    .await
                    .map_err(|e| RpcError::Failed(e.to_string()))?;
                RpcReply::value(&serde_json::json!({ "text": text }))
            }
            other => Err(RpcError::UnknownMethod(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An environment's `WATCH_SESSIONS` must never surface a local session: the
    /// registry is the authority for which chats exist there.
    #[tokio::test]
    async fn environment_sessions_are_limited_to_its_registry() {
        let (sessions_tx, sessions_rx) = watch::channel(Vec::new());
        let (chats_tx, chats_rx) = watch::channel(Vec::new());
        let mut scoped = sessions_in_registry(sessions_rx, chats_rx);

        let session = |chat: &str| komet_proto::Session {
            chat_id: chat.into(),
            device_id: "device-a".into(),
            status: komet_proto::SessionStatus::Idle,
            started_at: None,
            updated_at: chrono::Utc::now(),
            context_usage: None,
        };
        let chat = |id: &str| komet_proto::Chat {
            id: id.into(),
            device_id: "device-vps".into(),
            title: None,
            archived: false,
            pinned: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: chrono::Utc::now(),
            harness_session_id: None,
            room_gen: None,
            parent_chat_id: None,
            harness_session_cwd: None,
            space_id: None,
            last_seen_at: None,
        };

        sessions_tx.send_replace(vec![session("chat-local"), session("chat-b")]);
        chats_tx.send_replace(vec![chat("chat-b")]);
        tokio::time::timeout(std::time::Duration::from_secs(5), scoped.changed())
            .await
            .expect("filter reacts to a change")
            .expect("stream alive");
        let visible: Vec<String> = scoped
            .borrow_and_update()
            .iter()
            .map(|s| s.chat_id.clone())
            .collect();
        assert_eq!(
            visible,
            vec!["chat-b"],
            "a local session must not leak into an environment"
        );
    }

    /// The UI's Switch/Forget calls send `{id, accountId, harness}` (+ optional
    /// `targetDeviceId`); the extra fields must be tolerated, `accountId` wins.
    #[test]
    fn agent_account_params_accept_ui_shape() {
        let p: AgentAccountParams = parse_params(serde_json::json!({
            "id": "acct-1",
            "accountId": "acct-1",
            "harness": "claude-code",
            "targetDeviceId": "dev-2",
        }))
        .expect("ui param shape");
        assert_eq!(p.account_id, "acct-1");
        assert_eq!(p.harness, HarnessId::ClaudeCode);
    }

    #[test]
    fn local_device_is_not_forwardable() {
        assert!(!forwardable(methods::LOCAL_DEVICE));
        assert!(!forwardable(methods::ENGINE_INFO));
        assert!(!forwardable(methods::ENGINE_READY));
        for method in [
            methods::GET_MEMORY_STATUS,
            methods::SET_MEMORY_ENABLED,
            methods::SET_MEMORY_PROJECT_ENABLED,
            methods::SET_MEMORY_PROJECT_EXCLUSIONS,
            methods::FORGET_MEMORY_PROJECT,
            methods::FORGET_ALL_MEMORY,
            methods::IMPORT_MEMORY_HISTORY,
            methods::GET_MEMORY_FACTS,
            methods::FORGET_MEMORY_FACT,
            methods::PROMOTE_MEMORY_FACT,
            methods::EXPORT_MEMORY_OBSIDIAN,
            methods::GET_MEMORY_PROJECT_GRAPH,
            methods::GET_MEMORY_ACTIVITY,
        ] {
            assert!(forwardable(method), "{method} is device-local memory state");
        }
        for method in [
            methods::LIST_AUTOMATIONS,
            methods::SAVE_AUTOMATION,
            methods::SET_AUTOMATION_ENABLED,
            methods::DELETE_AUTOMATION,
            methods::RUN_AUTOMATION_NOW,
            methods::LIST_AUTOMATION_RUNS,
            methods::WATCH_AUTOMATION_RUNS,
            methods::DISPATCH_AUTOMATION_TARGET,
        ] {
            assert!(!forwardable(method), "{method} is owner-engine local");
        }
        assert!(is_stream_method(methods::WATCH_AUTOMATION_RUNS));
        assert!(forwardable(methods::QUEUE_COMMAND));
        assert!(forwardable(methods::SEARCH_FILES));
        assert!(forwardable(methods::FETCH_ALL));
        assert!(forwardable(methods::GET_GITHUB_STATUS));
        assert!(forwardable(methods::OPEN_PROJECT));
        // Issues #31 + #10 ride the same hub/philosophy as WatchDocMessages.
        assert!(forwardable(methods::WATCH_REASONING));
        assert!(forwardable(methods::GET_TOOL_DETAIL));
        assert!(is_stream_method(methods::WATCH_REASONING));
        assert!(!is_stream_method(methods::GET_TOOL_DETAIL));
        // Live tool output rides the same hub as reasoning (ephemeral twin).
        assert!(forwardable(methods::WATCH_ACTIVITY));
        assert!(is_stream_method(methods::WATCH_ACTIVITY));
    }

    #[test]
    fn check_update_method_is_forwardable() {
        assert!(forwardable(methods::CHECK_UPDATE));
        assert!(!is_stream_method(methods::CHECK_UPDATE));
    }

    #[test]
    fn custom_agent_management_methods_are_forwardable() {
        for method in [
            methods::LIST_CUSTOM_ACP_AGENTS,
            methods::SAVE_CUSTOM_ACP_AGENT,
            methods::REMOVE_CUSTOM_ACP_AGENT,
            methods::CHECK_CUSTOM_ACP_AGENT,
            methods::LIST_CUSTOM_ACP_ACCOUNTS,
            methods::ADD_CUSTOM_ACP_ACCOUNT,
        ] {
            assert!(forwardable(method), "{method} must reach the owning device");
            assert!(!is_stream_method(method), "{method} is a unary reply");
        }
    }

    /// The terminal read surface must reach the device that owns the PTY
    /// (`targetDeviceId` routing), like the live terminal methods already do.
    #[test]
    fn terminal_read_surface_is_forwardable_and_not_streaming() {
        for method in [
            methods::LIST_TERMINALS,
            methods::READ_TERMINAL_SCREEN,
            methods::READ_TERMINAL_TAIL,
            methods::READ_TERMINAL_DELTA,
        ] {
            assert!(forwardable(method), "{method} must reach the owning device");
            assert!(!is_stream_method(method), "{method} is a unary reply");
        }
    }

    use crate::sessions::JournaledEvent;

    fn reasoning_event(text: &str) -> AgentEvent {
        AgentEvent::ReasoningDelta { text: text.into() }
    }

    fn done_event() -> AgentEvent {
        AgentEvent::Done {
            status: komet_proto::DoneStatus::Completed,
            result: None,
            error: None,
            session_id: None,
            reason: None,
        }
    }

    async fn collect_texts(
        mut stream: futures::stream::BoxStream<'static, serde_json::Value>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(v) = stream.next().await {
            out.push(
                v.get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
            );
        }
        out
    }

    /// One child frame as the hub carries it: wrapped in its DIRECT parent.
    fn nested(parent: &str, text: &str) -> AgentEvent {
        AgentEvent::Subagent {
            parent_tool_use_id: parent.into(),
            event: Box::new(AgentEvent::TextDelta { text: text.into() }),
        }
    }

    /// One feed frame as `subscribe_subagent` hands it back: `project_feed`
    /// already stripped the wrapper, so a replay frame is the child's own
    /// payload, not the hub's `Subagent` envelope.
    fn unwrapped(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn frame_text(frame: &serde_json::Value) -> Option<String> {
        frame
            .get("event")
            .and_then(|event| event.get("text"))
            .and_then(|text| text.as_str())
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn subagent_stream_headers_the_feed_then_goes_live() {
        let (tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let mut stream = subagent_stream(
            Some(vec![
                JournaledEvent {
                    seq: 2,
                    event: unwrapped("past one"),
                },
                JournaledEvent {
                    seq: 4,
                    event: unwrapped("past two"),
                },
            ]),
            rx,
            "spawn-a".into(),
        );

        let head = stream.next().await.expect("header");
        assert_eq!(head.get("status").and_then(|s| s.as_str()), Some("ok"));
        assert_eq!(head.get("replayed").and_then(|r| r.as_u64()), Some(2));
        let first = stream.next().await.expect("replay frame");
        assert_eq!(first.get("phase").and_then(|p| p.as_str()), Some("replay"));
        assert_eq!(first.get("seq").and_then(|s| s.as_u64()), Some(2));
        assert_eq!(frame_text(&first).as_deref(), Some("past one"));
        stream.next().await.expect("second replay frame");

        // Live: the parent's own traffic and a sibling child's are not this
        // feed; only A's frames arrive, unwrapped and with their journal seq.
        tx.send(JournaledEvent {
            seq: 7,
            event: AgentEvent::TextDelta {
                text: "the parent".into(),
            },
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 8,
            event: nested("spawn-b", "a sibling"),
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 9,
            event: nested("spawn-a", "live one"),
        })
        .unwrap();
        let live = stream.next().await.expect("live frame");
        assert_eq!(live.get("phase").and_then(|p| p.as_str()), Some("live"));
        assert_eq!(live.get("seq").and_then(|s| s.as_u64()), Some(9));
        assert_eq!(frame_text(&live).as_deref(), Some("live one"));

        // The run's terminal Done closes the stream (a CHILD's Done is a feed
        // frame, not the end of the view).
        tx.send(JournaledEvent {
            seq: 10,
            event: nested("spawn-a", "settled"),
        })
        .unwrap();
        assert!(frame_text(&stream.next().await.expect("child settle")).is_some());
        tx.send(JournaledEvent {
            seq: 11,
            event: done_event(),
        })
        .unwrap();
        assert!(stream.next().await.is_none(), "the view ends with the run");
    }

    #[tokio::test]
    async fn subagent_stream_without_a_journal_says_so() {
        let (_tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(1);
        let mut stream = subagent_stream(None, rx, "spawn-a".into());
        let head = stream.next().await.expect("header");
        assert_eq!(
            head.get("status").and_then(|s| s.as_str()),
            Some("unavailable"),
            "an absent host journal is a typed answer, not an empty transcript"
        );
        assert!(
            head.get("reason").and_then(|r| r.as_str()).is_some(),
            "and it says why: {head}"
        );
        assert!(stream.next().await.is_none(), "nothing follows the banner");
    }

    #[test]
    fn watch_subagent_is_a_forwardable_stream() {
        // The transcript lives on the host that ran the agent, so a viewer's
        // own device must never answer it locally.
        assert!(forwardable(methods::WATCH_SUBAGENT));
        assert!(is_stream_method(methods::WATCH_SUBAGENT));
    }

    #[tokio::test]
    async fn reasoning_stream_passes_deltas_and_goes_quiet_after_done() {
        let (tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let stream = reasoning_stream(rx);
        tx.send(JournaledEvent {
            seq: 1,
            event: reasoning_event("a"),
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 2,
            event: AgentEvent::TextDelta {
                text: "ignored".into(),
            },
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 3,
            event: reasoning_event("b"),
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 4,
            event: done_event(),
        })
        .unwrap();
        drop(tx);
        // Non-reasoning events are ignored, Done ends the stream cleanly.
        assert_eq!(
            collect_texts(stream).await,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[tokio::test]
    async fn activity_stream_carries_tool_progress_and_closes_at_done() {
        let (tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let mut stream = activity_stream(rx, crate::sessions::SubagentFeeds::default(), "c".into());
        tx.send(JournaledEvent {
            // Ephemeral frames have no durable position.
            seq: 0,
            event: AgentEvent::ToolProgress {
                id: "call-1".into(),
                text: "compiling 42 files".into(),
                append: false,
            },
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 1,
            event: AgentEvent::TextDelta {
                text: "ignored".into(),
            },
        })
        .unwrap();
        tx.send(JournaledEvent {
            seq: 2,
            event: done_event(),
        })
        .unwrap();
        drop(tx);
        let frame = stream.next().await.expect("progress frame");
        assert_eq!(
            frame.get("kind").and_then(|v| v.as_str()),
            Some("toolProgress")
        );
        assert_eq!(frame.get("id").and_then(|v| v.as_str()), Some("call-1"));
        assert_eq!(
            frame.get("text").and_then(|v| v.as_str()),
            Some("compiling 42 files")
        );
        assert!(stream.next().await.is_none(), "Done closes the stream");
    }

    /// The chip's live "3 tools · 12 s" preview: a frame per event that changed
    /// a feed, carrying the HOST's counters — and nothing for a streamed delta,
    /// which changes no count.
    #[tokio::test]
    async fn activity_stream_reports_live_subagent_counters() {
        use crate::sessions::{FeedHit, SubagentFeeds};
        let feeds = SubagentFeeds::default();
        let started = crate::now_ms() - 12_000;
        feeds.record(
            "c",
            &[
                (
                    "spawn-a".into(),
                    FeedHit::Status(komet_doc::SubagentStatus::Running),
                ),
                ("spawn-a".into(), FeedHit::Tool("Read")),
                ("spawn-a".into(), FeedHit::Tool("Read")),
                ("spawn-a".into(), FeedHit::Tool("Search")),
            ],
            started,
        );
        let (tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let mut stream = activity_stream(rx, feeds, "c".into());

        // A delta is streamed, not counted: no frame.
        tx.send(JournaledEvent {
            seq: 1,
            event: nested("spawn-a", "reading"),
        })
        .unwrap();
        let tool = AgentEvent::Subagent {
            parent_tool_use_id: "spawn-a".into(),
            event: Box::new(AgentEvent::ToolCall {
                id: "bash-4".into(),
                call: komet_proto::ToolCall::Exec {
                    command: "cargo test".into(),
                },
            }),
        };
        tx.send(JournaledEvent {
            seq: 2,
            event: tool,
        })
        .unwrap();
        let frame = stream.next().await.expect("subagent frame");
        assert_eq!(
            frame.get("kind").and_then(|v| v.as_str()),
            Some("subagentStatus")
        );
        assert_eq!(
            frame.get("parentToolUseId").and_then(|v| v.as_str()),
            Some("spawn-a")
        );
        assert_eq!(
            frame.get("toolCount").and_then(|v| v.as_u64()),
            Some(3),
            "the stream reports the counters the run loop maintains — it counts nothing itself"
        );
        assert_eq!(
            frame.get("status").and_then(|v| v.as_str()),
            Some("running")
        );
        assert_eq!(
            frame.get("lastTool").and_then(|v| v.as_str()),
            Some("Search"),
            "the preview is the last tool the feed started, by name"
        );
        assert!(
            !frame.to_string().contains("cargo test"),
            "a child's tool ARGUMENTS never ride this frame: {frame}"
        );
        assert!(
            frame
                .get("elapsedMs")
                .and_then(|v| v.as_u64())
                .is_some_and(|ms| ms >= 12_000),
            "the elapsed clock is the host's, not the viewer's: {frame}"
        );
        tx.send(JournaledEvent {
            seq: 3,
            event: done_event(),
        })
        .unwrap();
        assert!(stream.next().await.is_none(), "Done closes the stream");
    }

    /// A compaction's live progress is a size and a status, never its recap: the
    /// summary is model prose about the whole conversation and reaches a viewer
    /// through `GetCompactionSummary` on the host that chose to keep it.
    #[tokio::test]
    async fn activity_stream_reports_compaction_without_its_summary() {
        let (tx, rx) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let mut stream = activity_stream(rx, crate::sessions::SubagentFeeds::default(), "c".into());
        tx.send(JournaledEvent {
            seq: 1,
            event: AgentEvent::ContextCompaction {
                id: "cmp-1".into(),
                status: komet_proto::CompactionStatus::InProgress,
                trigger: Some("auto".into()),
                tokens_before: Some(165_000),
                tokens_after: None,
                summary: Some("the user asked about the private token".into()),
                summary_delta: None,
                error: None,
            },
        })
        .unwrap();
        let frame = stream.next().await.expect("compaction frame");
        assert_eq!(
            frame.get("kind").and_then(|v| v.as_str()),
            Some("compaction")
        );
        assert_eq!(
            frame.get("compactionId").and_then(|v| v.as_str()),
            Some("cmp-1")
        );
        assert_eq!(
            frame.get("status").and_then(|v| v.as_str()),
            Some("inProgress")
        );
        assert_eq!(
            frame.get("tokensAfter").and_then(|v| v.as_u64()),
            None,
            "an unknown post-compaction count stays unknown"
        );
        assert!(
            !frame.to_string().contains("private token"),
            "the recap never rides the activity stream: {frame}"
        );
    }

    #[tokio::test]
    async fn reasoning_stream_feeds_two_simultaneous_subscribers() {
        let (tx, _) = tokio::sync::broadcast::channel::<JournaledEvent>(16);
        let s1 = reasoning_stream(tx.subscribe());
        let s2 = reasoning_stream(tx.subscribe());
        for (seq, text) in [(1, "x"), (2, "y")] {
            tx.send(JournaledEvent {
                seq,
                event: reasoning_event(text),
            })
            .unwrap();
        }
        drop(tx);
        // Broadcast hub: every consumer gets the full stream.
        assert_eq!(
            collect_texts(s1).await,
            vec!["x".to_string(), "y".to_string()]
        );
        assert_eq!(
            collect_texts(s2).await,
            vec!["x".to_string(), "y".to_string()]
        );
    }

    #[test]
    fn tool_detail_reply_is_unavailable_without_journal_events() {
        // Host offline / file absent / rotated / unknown id: explicit
        // Unavailable, never a panic nor a block.
        let reply = tool_detail_reply(&[]);
        assert_eq!(
            reply.get("status").and_then(|s| s.as_str()),
            Some("unavailable")
        );

        let events = vec![
            AgentEvent::ToolCall {
                id: "t1".into(),
                call: ToolCall::Exec {
                    command: "ls".into(),
                },
            },
            AgentEvent::ToolResult {
                id: "t1".into(),
                is_error: false,
                output: Some("a\nb".into()),
                diff: None,
            },
        ];
        let reply = tool_detail_reply(&events);
        assert_eq!(reply.get("status").and_then(|s| s.as_str()), Some("ok"));
        assert_eq!(
            reply.get("request").and_then(|r| r.as_str()),
            Some("Run: ls")
        );
        assert_eq!(reply.get("response").and_then(|r| r.as_str()), Some("a\nb"));
    }

    #[test]
    fn compaction_summary_reply_distinguishes_absent_from_empty() {
        // The plan's rule: an unavailable journal is a TYPED answer, not the
        // empty vec/string shape `GetToolDetail` settled for — an opening
        // summary line must be able to say "available on the host" out loud.
        let missing = compaction_summary_reply(None);
        assert_eq!(
            missing.get("status").and_then(|s| s.as_str()),
            Some("unavailable")
        );
        assert!(
            missing
                .get("reason")
                .and_then(|r| r.as_str())
                .is_some_and(|r| !r.is_empty()),
            "the caller has to be able to explain the gap: {missing}"
        );
        assert_eq!(
            compaction_summary_reply(Some(String::new())).get("status"),
            Some(&serde_json::json!("ok")),
            "an empty text only ever comes from a real empty recap, never from a missing one"
        );
        assert!(forwardable(methods::GET_COMPACTION_SUMMARY));
    }

    #[test]
    fn open_terminal_params_accept_space_without_chat() {
        let p: OpenTerminalParams = parse_params(serde_json::json!({
            "spaceId": "space-1",
            "cols": 80,
            "rows": 24,
        }))
        .expect("canvas OpenTerminal shape");
        assert!(p.chat_id.is_none());
        assert_eq!(p.space_id.as_deref(), Some("space-1"));
        assert_eq!(p.cols, 80);
        assert_eq!(p.rows, 24);
    }

    #[test]
    fn open_terminal_params_still_accept_chat_only() {
        let p: OpenTerminalParams = parse_params(serde_json::json!({
            "chatId": "chat-1",
            "cols": 120,
            "rows": 40,
        }))
        .expect("session OpenTerminal shape");
        assert_eq!(p.chat_id.as_deref(), Some("chat-1"));
        assert!(p.space_id.is_none());
        assert_eq!((p.cols, p.rows), (120, 40));
    }

    #[test]
    fn tool_file_paths_keep_workspace_activity_only() {
        assert_eq!(
            tool_file_path(&ToolCall::EditFile {
                path: "src/main.rs".into(),
                old_string: None,
                new_string: None,
            }),
            Some("src/main.rs")
        );
        assert_eq!(
            tool_file_path(&ToolCall::Exec {
                command: "cargo test".into(),
            }),
            None
        );
    }
}
