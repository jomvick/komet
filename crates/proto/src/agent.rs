//! Agent-side wire types: harness identity, run requests, streaming events, tool calls.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessId {
    ClaudeCode,
    Codex,
    Cursor,
    Devin,
    /// xAI's Grok Build agent, driven over ACP (`grok agent stdio`).
    Grok,
    /// Nous Research's Hermes Agent, driven over ACP (`hermes acp`).
    Hermes,
    /// The pi coding agent (pi.dev), driven over ACP via the `pi-acp` adapter.
    Pi,
    /// SST's opencode agent, driven over ACP (`opencode acp`).
    #[serde(alias = "open-code")]
    Opencode,
    /// Cline's autonomous coding agent CLI, driven over ACP (`cline --acp`).
    Cline,
    /// Qoder CLI, driven over ACP (`qoder --acp`).
    Qoder,
    /// Perch agent, driven over ACP (`perch acp`).
    Perch,
    Antigravity,
    Muse,
    Copilot,
    /// Komet-managed user-defined ACP process router. Individual entries are
    /// selected by the custom model id and remain device-local.
    CustomAcp,
    /// Test harness; never shown in production pickers.
    Mock,
}

impl HarnessId {
    /// Every production integration plus the test double, in display order.
    /// Exhaustive matrices (capabilities, golden tests) iterate this so a new
    /// variant cannot silently skip its explicit decision.
    pub const ALL: [HarnessId; 16] = [
        HarnessId::ClaudeCode,
        HarnessId::Codex,
        HarnessId::Cursor,
        HarnessId::Devin,
        HarnessId::Grok,
        HarnessId::Hermes,
        HarnessId::Pi,
        HarnessId::Opencode,
        HarnessId::Cline,
        HarnessId::Qoder,
        HarnessId::Perch,
        HarnessId::Antigravity,
        HarnessId::Muse,
        HarnessId::Copilot,
        HarnessId::CustomAcp,
        HarnessId::Mock,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            HarnessId::ClaudeCode => "claude-code",
            HarnessId::Codex => "codex",
            HarnessId::Cursor => "cursor",
            HarnessId::Devin => "devin",
            HarnessId::Grok => "grok",
            HarnessId::Hermes => "hermes",
            HarnessId::Pi => "pi",
            HarnessId::Opencode => "opencode",
            HarnessId::Cline => "cline",
            HarnessId::Qoder => "qoder",
            HarnessId::Perch => "perch",
            HarnessId::Antigravity => "antigravity",
            HarnessId::Muse => "muse",
            HarnessId::Copilot => "copilot",
            HarnessId::CustomAcp => "custom-acp",
            HarnessId::Mock => "mock",
        }
    }

    pub fn from_slug(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude-code" | "claude" => Some(HarnessId::ClaudeCode),
            "codex" => Some(HarnessId::Codex),
            "cursor" | "cursor-agent" => Some(HarnessId::Cursor),
            "devin" => Some(HarnessId::Devin),
            "grok" => Some(HarnessId::Grok),
            "hermes" => Some(HarnessId::Hermes),
            "pi" => Some(HarnessId::Pi),
            "opencode" | "open-code" => Some(HarnessId::Opencode),
            "cline" => Some(HarnessId::Cline),
            "qoder" => Some(HarnessId::Qoder),
            "perch" => Some(HarnessId::Perch),
            "antigravity" | "agy" => Some(HarnessId::Antigravity),
            "muse" => Some(HarnessId::Muse),
            "copilot" | "github-copilot" => Some(HarnessId::Copilot),
            "custom-acp" => Some(HarnessId::CustomAcp),
            "mock" => Some(HarnessId::Mock),
            _ => None,
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            HarnessId::ClaudeCode => "Claude Code",
            HarnessId::Codex => "Codex",
            HarnessId::Cursor => "Cursor",
            HarnessId::Devin => "Devin",
            HarnessId::Grok => "Grok",
            HarnessId::Hermes => "Hermes",
            HarnessId::Pi => "Pi",
            HarnessId::Opencode => "OpenCode",
            HarnessId::Cline => "Cline",
            HarnessId::Qoder => "Qoder",
            HarnessId::Perch => "Perch",
            HarnessId::Antigravity => "Antigravity CLI",
            HarnessId::Muse => "Muse",
            HarnessId::Copilot => "GitHub Copilot",
            HarnessId::CustomAcp => "Custom ACP agents",
            HarnessId::Mock => "Mock",
        }
    }
}

/// A device-local CLI that implements ACP. `env_names` documents which
/// inherited environment variables the command expects; values never travel
/// in RPC responses or the config manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAcpAgent {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_list_command: Option<CustomAcpCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_login_command: Option<CustomAcpCommand>,
    #[serde(default = "custom_agent_enabled")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAcpCommand {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAcpAccount {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub active: bool,
}

fn custom_agent_enabled() -> bool {
    true
}

/// How a question from the agent reaches the user, and how the answer travels
/// back. A declared absence, not an omission: `None` means Komet shows nothing
/// and says so, rather than inventing an affordance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuestionSurface {
    None,
    /// Questions arrive on the permission/approval wire; answering is deciding.
    PermissionShaped,
    /// ACP `elicitation/create` (draft protocol, advertised only when gated on).
    Elicitation,
    /// The CLI's own question tool (`AskUserQuestion`, `request_user_input`, …).
    Native,
}

/// What the harness reveals about context compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompactionSurface {
    None,
    /// A boundary marker in the transcript; the summary text is not exposed.
    BoundaryOnly,
    /// Start/update/end lifecycle signals, without summary text.
    Lifecycle,
    /// Lifecycle plus the summary content itself.
    LifecycleWithSummary,
}

/// How a spawned subagent's existence and work are carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubagentSurface {
    None,
    /// Events in this session carry a parent link.
    Tagged,
    /// Tagged only when this agent's adapter actually emits them — per-agent
    /// verification decides, the transport contract does not.
    TaggedIfEmitted,
    /// The child is its own session/thread, reachable apart from the parent run.
    NestedSession,
}

/// Where the agent's current plan lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanSurface {
    None,
    /// A `Todo` tool call among the transcript's chips.
    ToolChip,
    /// The live plan singleton, which also drives the persistent plan card.
    LivePanel,
}

/// What is visible of a tool's execution while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgressSurface {
    /// The CLI gives no partial output; Komet simulates none.
    None,
    /// Only the resolved result appears.
    Final,
    /// Ephemeral `ToolProgress` chunks while the tool runs (never journaled).
    Streaming,
}

/// The interaction surface one harness declares — the answer to "what can Komet
/// possibly show for this agent", kept as data so a UI never guesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInteractionSurface {
    pub questions: QuestionSurface,
    pub compaction: CompactionSurface,
    pub subagents: SubagentSurface,
    pub plans: PlanSurface,
    pub tool_progress: ProgressSurface,
}

impl HarnessInteractionSurface {
    /// Nothing declared: the fallback for a harness with no entry in the table,
    /// which the declaration test makes unreachable rather than tolerated.
    pub const fn none() -> Self {
        Self {
            questions: QuestionSurface::None,
            compaction: CompactionSurface::None,
            subagents: SubagentSurface::None,
            plans: PlanSurface::None,
            tool_progress: ProgressSurface::None,
        }
    }
}

/// All-absent, which is what a catalog from an engine predating the field
/// decodes to: no harness *declares* this (the surface test forbids it), so an
/// all-`None` surface means "unknown", not "unsupported".
impl Default for HarnessInteractionSurface {
    fn default() -> Self {
        Self::none()
    }
}

/// How many accounts Komet can actually keep side by side for one agent.
///
/// Declared per agent from the real CLI + integration behavior, never guessed:
/// `MultiAccount` means the credentials Komet swaps are sufficient to return to
/// a previous login; `MonoAccount` means a new connection REPLACES the current
/// one (the UI must say so before the action).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountMode {
    MultiAccount,
    MonoAccount,
}

/// Whether the agent exposes an identity Komet can read (account email, user id).
/// Runtime failures are a separate status ([crate::AgentIdentityStatus]) — a
/// detection error must never read as "not connected".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IdentityDetection {
    Detectable,
    NotExposed,
}

/// Best source an agent can offer for real usage, independent of whether a
/// sample exists right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageSurface {
    /// The provider exposes a quota endpoint Komet can query.
    ProviderQuota,
    /// No quota endpoint, but the CLI writes token counters Komet can read.
    LocalLogs,
    /// No provider quota and no readable CLI counter: only Komet-measured turns.
    MeasuredOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityCapability {
    pub detection: IdentityDetection,
    /// The store/API actually read, stated for the Provider panel and docs.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCapability {
    pub surface: UsageSurface,
    /// The quota endpoint / local log / measurement actually used.
    pub source: String,
}

/// The three independent capabilities the reliability plan freezes per agent.
/// Exhaustive by construction: `capabilities(id)` has a match arm for every
/// `HarnessId`, and the golden test fails if a new id is added without one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessCapabilities {
    pub accounts: AccountMode,
    pub identity: IdentityCapability,
    pub usage: UsageCapability,
}

impl HarnessCapabilities {
    /// The conservative fallback for a harness with no explicit decision:
    /// mono-account, no identity, Komet-measured only. A new agent is therefore
    /// never advertised as supported until its row is filled in.
    pub fn unknown() -> Self {
        Self {
            accounts: AccountMode::MonoAccount,
            identity: IdentityCapability {
                detection: IdentityDetection::NotExposed,
                source: "no identity source declared".into(),
            },
            usage: UsageCapability {
                surface: UsageSurface::MeasuredOnly,
                source: "Komet-measured turns only".into(),
            },
        }
    }
}

impl Default for HarnessCapabilities {
    fn default() -> Self {
        Self::unknown()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    /// xhigh + harness-specific setting.
    Ultracode,
    /// Prompt-prefix driven (Claude).
    Ultrathink,
}

impl ReasoningLevel {
    /// All defined reasoning levels in ascending order.
    pub const ALL: &'static [Self] = &[
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
        Self::Ultra,
        Self::Ultracode,
        Self::Ultrathink,
    ];

    /// Map a UI thinkingOptionId onto the level ladder. Unknown ids return
    /// `None` — the caller decides whether to drop or downgrade.
    pub fn from_thinking_id(id: &str) -> Option<Self> {
        match id {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "ultracode" => Some(Self::Ultracode),
            "ultrathink" => Some(Self::Ultrathink),
            _ => None,
        }
    }

    /// The canonical thinkingOptionId for this level (serde spelling).
    pub fn as_thinking_id(&self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Ultracode => "ultracode",
            Self::Ultrathink => "ultrathink",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxLevel {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

use std::path::PathBuf;

/// Provider-native sandbox options riding [`RunRequest`] — one slot per
/// harness family. Exactly the
/// fields each harness natively understands; strict (`deny_unknown_fields`)
/// so a typo'd option fails at the wire instead of silently no-op'ing on
/// the agent side.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexSandbox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeSandbox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode: Option<OpenCodePerms>,
}

impl SandboxOptions {
    pub fn is_empty(&self) -> bool {
        self.codex.is_none() && self.claude.is_none() && self.opencode.is_none()
    }

    pub fn from_level(level: SandboxLevel) -> Self {
        match level {
            SandboxLevel::ReadOnly => Self {
                codex: Some(CodexSandbox {
                    sandbox_mode: Some(SandboxMode::ReadOnly),
                    approval_policy: Some(ApprovalPolicy::Never),
                    shell_env_policy: Some(ShellEnvPolicy::with_defaults()),
                    ..Default::default()
                }),
                claude: Some(ClaudeSandbox {
                    filesystem: FilesystemSandbox {
                        allow: vec![],
                        deny: vec!["/".into()],
                        allow_read: vec![],
                        deny_read: vec![],
                        allow_write: vec![],
                        deny_write: vec!["/".into()],
                    },
                    allow_unsandboxed_commands: false,
                    fail_if_unavailable: true,
                    ..Default::default()
                }),
                // Opencode: ReadOnly = everything asks/denies, never ambient.
                // Kept as `ask` fallback so the future Permission flow can
                // surface, but no write is auto-allowed.
                opencode: Some(OpenCodePerms {
                    bash: BashPerms {
                        patterns: vec![("*".into(), Perm::Deny)],
                    },
                    unscoped_actions: [
                        ("webfetch".into(), Perm::Deny),
                        ("websearch".into(), Perm::Deny),
                        ("todowrite".into(), Perm::Deny),
                    ]
                    .into(),
                    read: None,
                    edit: Some(Perm::Deny),
                    external_directory: None,
                    webfetch: None,
                    websearch: None,
                    sensitive_read_deny: OPCODE_SENSITIVE_READ_DENY
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    ..Default::default()
                }),
            },
            SandboxLevel::WorkspaceWrite => Self {
                codex: Some(CodexSandbox {
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    shell_env_policy: Some(ShellEnvPolicy::with_defaults()),
                    ..Default::default()
                }),
                claude: Some(ClaudeSandbox {
                    // A6 — defense in depth: komet-level mirror of Claude's
                    // protected paths. Even with the OS sandbox active, these
                    // config surfaces are explicitly denied so a prompt
                    // injection can't rewrite the permission policy itself.
                    filesystem: FilesystemSandbox {
                        deny_write: vec![
                            ".claude/settings.json".into(),
                            ".claude/settings.local.json".into(),
                            ".claude/hooks/**".into(),
                            ".mcp.json".into(),
                        ],
                        ..Default::default()
                    },
                    // Fail closed: without bubblewrap/socat the sandbox
                    // can't start — refuse to run unsandboxed rather than
                    // silently downgrade WorkspaceWrite to permission-prompt
                    // only (sandbox.enabled is emitted for every claude
                    // table, so this flag actually gates now).
                    fail_if_unavailable: true,
                    ..Default::default()
                }),
                opencode: Some(OpenCodePerms {
                    bash: BashPerms {
                        patterns: vec![("*".into(), Perm::Ask)],
                    },
                    edit: Some(Perm::Ask),
                    sensitive_read_deny: OPCODE_SENSITIVE_READ_DENY
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    ..Default::default()
                }),
            },
            SandboxLevel::DangerFullAccess => Self {
                codex: Some(CodexSandbox {
                    sandbox_mode: Some(SandboxMode::DangerFullAccess),
                    network_access: true,
                    approval_policy: Some(ApprovalPolicy::Never),
                    ..Default::default()
                }),
                claude: Some(ClaudeSandbox {
                    allow_unsandboxed_commands: true,
                    ..Default::default()
                }),
                opencode: Some(OpenCodePerms {
                    bash: BashPerms {
                        patterns: vec![("*".into(), Perm::Allow)],
                    },
                    unscoped_actions: [("webfetch".into(), Perm::Allow)].into(),
                    ..Default::default()
                }),
            },
        }
    }
}

/// Codex sandbox table. Semantics: `approval_policy: "never"` only removes prompts — access is
/// governed by `sandbox_mode`, never by the approval policy.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodexSandboxWorkspaceWrite {
    #[serde(default)]
    pub exclude_slash_tmp: bool,
    #[serde(default)]
    pub exclude_tmpdir_env_var: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodexSandbox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_mode: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_roots: Vec<PathBuf>,
    #[serde(default)]
    pub network_access: bool,
    /// `webSearch` enum (`disabled|cached|indexed|live`). Bool input is
    /// accepted for compatibility (`true` → `live`, `false` → `disabled`); the
    /// Codex wire only carries a bool, so anything non-`disabled` maps to
    /// `webSearch: true` (the CLI has no cached/indexed gradient).
    #[serde(default)]
    pub web_search: WebSearch,
    /// `features` object (`name → true|false|policy object`). An input
    /// array of names (`["shell"]`) deserializes to all-enabled entries; the
    /// mapper emits the object form so `network_proxy`-style policies survive.
    #[serde(default)]
    pub features: CodexFeatures,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<ApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_workspace_write: Option<CodexSandboxWorkspaceWrite>,
    /// Codex filesystem entries: `filesystem."/path" = access`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem: Vec<CodexFSRule>,
    /// Codex shell environment policy — env vars excluded from the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_env_policy: Option<ShellEnvPolicy>,
}

/// `webSearch`: `"disabled" | "cached" | "indexed" | "live"`, with bool
/// compatibility (`true` → `live`, `false` → `disabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebSearch {
    #[default]
    Disabled,
    Cached,
    Indexed,
    Live,
}

impl WebSearch {
    /// The Codex CLI wire carries a bool; anything non-`disabled` is on.
    pub fn wire_bool(self) -> bool {
        !matches!(self, WebSearch::Disabled)
    }
}

impl<'de> Deserialize<'de> for WebSearch {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::Bool(true) => Ok(WebSearch::Live),
            serde_json::Value::Bool(false) | serde_json::Value::Null => Ok(WebSearch::Disabled),
            serde_json::Value::String(s) => match s.as_str() {
                "disabled" => Ok(WebSearch::Disabled),
                "cached" => Ok(WebSearch::Cached),
                "indexed" => Ok(WebSearch::Indexed),
                "live" => Ok(WebSearch::Live),
                other => Err(serde::de::Error::custom(format!(
                    "invalid webSearch: {other:?} (expected disabled|cached|indexed|live)"
                ))),
            },
            other => Err(serde::de::Error::custom(format!(
                "invalid webSearch: {other:?} (expected bool or enum string)"
            ))),
        }
    }
}

/// `features`: map of feature name → `true | false | policy object`.
/// Deserializes from an array of names (all enabled) for legacy/table inputs.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct CodexFeatures(pub BTreeMap<String, CodexFeature>);

impl CodexFeatures {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'de> Deserialize<'de> for CodexFeatures {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        let mut out = BTreeMap::new();
        match v {
            serde_json::Value::Array(names) => {
                for name in names {
                    match name {
                        serde_json::Value::String(s) => {
                            out.insert(s, CodexFeature::Enabled(true));
                        }
                        other => {
                            return Err(serde::de::Error::custom(format!(
                                "features array entries must be strings, got {other:?}"
                            )));
                        }
                    }
                }
            }
            serde_json::Value::Object(map) => {
                for (name, val) in map {
                    let feature = match val {
                        serde_json::Value::Bool(b) => CodexFeature::Enabled(b),
                        other => CodexFeature::Policy(other),
                    };
                    out.insert(name, feature);
                }
            }
            serde_json::Value::Null => {}
            other => {
                return Err(serde::de::Error::custom(format!(
                    "features must be an array of names or an object, got {other:?}"
                )));
            }
        }
        Ok(CodexFeatures(out))
    }
}

/// Feature value: `true | false | policy object`. Untagged so the wire
/// carries the bare bool or the bare policy object (no `{"Enabled": …}` wrap).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodexFeature {
    Enabled(bool),
    /// Opaque policy object (e.g. a `network_proxy` routing policy) —
    /// forwarded verbatim on the wire.
    Policy(serde_json::Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// Codex approval policy: either a blanket level (`"never"` on the wire) or a
/// granular split of commands to always-ask vs auto-approve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// `"never"` removes prompts only; [`SandboxMode`] still gates access.
    Never,
    /// `untrusted` — the agent proposes but does not run.
    Untrusted,
    /// `on-request` — prompts shown for confirmation.
    OnRequest,
    Granular {
        ask: Vec<String>,
        auto_approve: Vec<String>,
    },
}

// Hand-rolled because the wire mixes representations: a bare `"never"`
// string for the blanket level, a tagged object for the granular split.
impl Serialize for ApprovalPolicy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Never => serializer.serialize_str("never"),
            Self::Untrusted => serializer.serialize_str("untrusted"),
            Self::OnRequest => serializer.serialize_str("on-request"),
            Self::Granular { ask, auto_approve } => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("kind", "granular")?;
                if !ask.is_empty() {
                    map.serialize_entry("ask", ask)?;
                }
                if !auto_approve.is_empty() {
                    map.serialize_entry("autoApprove", auto_approve)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ApprovalPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match &value {
            serde_json::Value::String(s) if s == "never" => Ok(Self::Never),
            serde_json::Value::String(s) if s == "untrusted" => Ok(Self::Untrusted),
            serde_json::Value::String(s) if s == "on-request" => Ok(Self::OnRequest),
            serde_json::Value::Object(map)
                if map.get("kind").and_then(|k| k.as_str()) == Some("granular") =>
            {
                let get_list = |key: &str| -> Vec<String> {
                    map.get(key)
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                        .unwrap_or_default()
                };
                Ok(Self::Granular {
                    ask: get_list("ask"),
                    auto_approve: get_list("autoApprove"),
                })
            }
            _ => Err(serde::de::Error::custom(
                "approval policy must be \"never\" or {\"kind\":\"granular\",…}",
            )),
        }
    }
}

/// Claude Code sandbox settings, mirroring
/// Claude's `settings.permissions` surface.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaudeSandboxSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaudeSandbox {
    /// Automation-only permission policy: allow read/search/shell tool calls
    /// without prompting, while immediately denying file writes.
    #[serde(default)]
    pub automation_read_only: bool,
    /// Explicit sandbox on/off switch. `Some(false)` turns the
    /// whole Claude sandbox translation OFF (no permission table, no settings
    /// sandbox) — the other fields become no-ops. Absent/`true` = enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub filesystem: FilesystemSandbox,
    #[serde(default)]
    pub network: NetworkSandbox,
    #[serde(default)]
    pub allow_unsandboxed_commands: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_commands: Vec<String>,
    #[serde(default)]
    pub fail_if_unavailable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<String>,
    #[serde(default)]
    pub settings: ClaudeSandboxSettings,
    /// Raw passthrough for Claude's `settings.permissions` JSON — kept opaque
    /// so Claude-side schema evolution doesn't require a komet release.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub settings_permissions: serde_json::Value,
    /// Claude sandbox credentials files — maps to `sandbox.credentials`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<String>,
    /// Claude native permission rules — maps to `settings.permissions`
    /// allow/deny entries (e.g. `Bash(npm run *)`, `Read(~/secrets/**)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<PermissionRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemSandbox {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_write: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_write: Vec<String>,
}

impl<'de> Deserialize<'de> for FilesystemSandbox {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default)]
            allow: Vec<String>,
            #[serde(default)]
            deny: Vec<String>,
            #[serde(default, rename = "allowRead")]
            allow_read: Vec<String>,
            #[serde(default, rename = "denyRead")]
            deny_read: Vec<String>,
            #[serde(default, rename = "allowWrite")]
            allow_write: Vec<String>,
            #[serde(default, rename = "denyWrite")]
            deny_write: Vec<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            allow: raw.allow,
            deny: raw.deny,
            allow_read: raw.allow_read,
            deny_read: raw.deny_read,
            allow_write: raw.allow_write,
            deny_write: raw.deny_write,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkSandbox {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_hosts: Vec<String>,
    /// `strictAllowlist`: when true, hosts NOT in `allowed_hosts` are
    /// denied (deny-by-default networking). Forwarded to the Claude settings
    /// sandbox `network.strictAllowlist` key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_allowlist: Option<bool>,
}

/// OpenCode permission table.
///
/// `bash.patterns` is an ORDERED pattern map: matching walks insertion order
/// and the LAST matching key wins, with a trailing `"*"` entry acting as
/// fallback (`"*": "ask"` is the canonical default). Stored as
/// `Vec<(String, Perm)>` rather than a std map so document order survives a
/// wire round-trip — reordering would silently change semantics.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenCodePerms {
    #[serde(default)]
    pub bash: BashPerms,
    #[serde(default)]
    pub unscoped_actions: UnscopedActions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_directory: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webfetch: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websearch: Option<Perm>,
    /// OpenCode actions: glob, grep, skill, lsp, question,
    /// execute, task (subagents), doom_loop — each maps to a dedicated
    /// permission rule in opencode.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grep: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execute: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doom_loop: Option<Perm>,
    /// Sensitive paths to deny `read` on, by default (C3). Matching
    /// OpenCode's default `.env` deny and the upstream plugin's defaults;
    /// e.g. `~/.ssh`, `~/.aws/credentials`, `~/.config/gcloud`, `~/.npmrc`,
    /// `.env`. Emitted as granular `read` deny patterns so an ambient
    /// `"*": "allow"` read never exposes them. Populated by `from_level` for
    /// restricted levels; empty = no extra deny rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sensitive_read_deny: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_sandbox_runtime: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only_paths: Vec<String>,
}

/// Default sensitive paths OpenCode should refuse to `read` in restricted
/// sandbox levels (C3) — matches OpenCode's intrinsic `.env` deny plus the
/// upstream `opencode-sandbox-plugin` defaults. `~` is expanded by OpenCode
/// at match time.
pub const OPCODE_SENSITIVE_READ_DENY: &[&str] = &[
    ".env",
    ".env.*",
    "~/.ssh/**",
    "~/.aws/credentials",
    "~/.aws/config",
    "~/.config/gcloud/**",
    "~/.npmrc",
    "~/.netrc",
    "~/.git-credentials",
    "~/.docker/config.json",
    "~/.kube/config",
];

impl OpenCodePerms {
    /// The trailing `"*"` bash fallback perm, if any (see [`BashPerms`]).
    pub fn bash_fallback(&self) -> Option<Perm> {
        self.bash.fallback()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BashPerms {
    pub patterns: Vec<(String, Perm)>,
}

impl BashPerms {
    /// The trailing `"*"` fallback perm, if any pattern names it.
    pub fn fallback(&self) -> Option<Perm> {
        self.patterns
            .iter()
            .rev()
            .find(|(key, _)| key == "*")
            .map(|(_, perm)| *perm)
    }

    /// Resolve a command against all patterns in order; the LAST match wins.
    /// Patterns are OpenCode-style: a trailing `*` matches any remainder
    /// (`"npm *"`), otherwise the key must equal the command exactly.
    pub fn resolve(&self, command: &str) -> Option<Perm> {
        self.patterns
            .iter()
            .rev()
            .find(|(key, _)| Self::matches(key, command))
            .map(|(_, perm)| *perm)
    }

    fn matches(pattern: &str, command: &str) -> bool {
        match pattern.strip_suffix('*') {
            Some(prefix) => command.starts_with(prefix),
            None => pattern == command,
        }
    }
}

impl Serialize for BashPerms {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.patterns.iter().map(|(k, v)| (k, v)))
    }
}

impl<'de> Deserialize<'de> for BashPerms {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BashPerms;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of bash patterns to permissions")
            }
            // visit_map yields entries in DOCUMENT order regardless of any
            // map feature flags, which is exactly what we must preserve.
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut patterns = Vec::new();
                while let Some((key, perm)) = access.next_entry()? {
                    patterns.push((key, perm));
                }
                Ok(BashPerms { patterns })
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// Per-tool perms for tools outside the bash gate (`webfetch`, `websearch`,
/// `todowrite`, …). Key order carries no semantics here, so a plain map is fine.
pub type UnscopedActions = std::collections::BTreeMap<String, Perm>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Perm {
    Allow,
    Ask,
    Deny,
}

// ---------------------------------------------------------------------------
// Run-request sandbox validation
// ---------------------------------------------------------------------------

/// A structured rejection reason for [`RunRequest`] sandbox configuration.
/// Variants carry the offending values so the UI can render a precise
/// message and tests can match exactly — never an opaque string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// Codex `writable_roots` entry outside `cwd` without
    /// `sandbox_mode = danger-full-access`.
    WritableRootOutsideCwd { root: PathBuf, cwd: PathBuf },
    /// Codex `network_access: true` without danger-full access.
    NetworkAccessRequiresDanger,
    /// Codex `approval_policy: "never"` with no `sandbox_mode` — access is
    /// then governed by nothing at all.
    ApprovalNeverWithoutMode,
    /// Claude `filesystem.allow` entry outside `cwd`.
    ClaudeFilesystemOutsideCwd { path: String, cwd: PathBuf },
    /// Claude contradiction: allow unsandboxed commands AND hard-fail when
    /// sandboxing is unavailable — the run could never start coherently.
    ClaudeUnsandboxedWithFailUnavailable,
    /// Claude `settings_permissions` passthrough carries an escalation-shaped
    /// value (bypass-style defaultMode or a wildcard/bash-all allow entry).
    ClaudeSettingsPermissionsEscalation { detail: String },
    /// OpenCode bash pattern map with no `"*"` fallback entry — either
    /// empty or lacking the wildcard. Under last-match-wins semantics any
    /// unmatched command resolves to nothing (ambient default), so such a
    /// table restricts by illusion.
    OpenCodeMissingFallback,
    /// An unusable permission pattern (empty key can never match anything).
    OpenCodeUnknownPerm { pattern: String },
    /// Reasoning level requested but not supported by the target harness.
    ReasoningLevelUnsupported {
        requested: ReasoningLevel,
        supported: Vec<ReasoningLevel>,
    },
    /// Non-empty `sandbox_options` for a harness that does not support them.
    ProviderOptionsRejected { provider: HarnessId },
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WritableRootOutsideCwd { root, cwd } => write!(
                f,
                "codex writable root {root:?} is outside the workspace {cwd:?} without \
                 danger-full-access"
            ),
            Self::NetworkAccessRequiresDanger => write!(
                f,
                "codex networkAccess requires sandboxMode \"danger-full-access\""
            ),
            Self::ApprovalNeverWithoutMode => write!(
                f,
                "codex approvalPolicy \"never\" requires an explicit sandboxMode"
            ),
            Self::ClaudeFilesystemOutsideCwd { path, cwd } => write!(
                f,
                "claude filesystem.allow entry {path:?} is outside the workspace {cwd:?}"
            ),
            Self::ClaudeUnsandboxedWithFailUnavailable => write!(
                f,
                "claude allowUnsandboxedCommands contradicts failIfUnavailable"
            ),
            Self::ClaudeSettingsPermissionsEscalation { detail } => write!(
                f,
                "claude settingsPermissions passthrough would escalate access: {detail}"
            ),
            Self::OpenCodeMissingFallback => write!(
                f,
                "opencode bash permission map has no \"*\" fallback entry: an unmatched \
                 command would fall through to the ambient default instead of a chosen \
                 permission"
            ),
            Self::OpenCodeUnknownPerm { pattern } => {
                write!(f, "opencode has an unusable permission pattern {pattern:?}")
            }
            Self::ReasoningLevelUnsupported {
                requested,
                supported,
            } => write!(
                f,
                "reasoning level {:?} not supported by this harness (supported: {:?})",
                requested, supported
            ),
            Self::ProviderOptionsRejected { provider } => write!(
                f,
                "sandbox_options rejected for provider {provider:?}: this provider does not support sandbox options"
            ),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Detect escalation-shaped content in the opaque Claude
/// `settings.permissions` passthrough. Returns a human-readable detail when
/// the value would grant more than the sandbox claims: a `defaultMode` other
/// than `"default"`/`"acceptEdits"`, or an allow entry of `"*"`, bare
/// `"Bash"`, or any `"Bash(*…)"` (unsandboxed / all-commands bash).
fn settings_permissions_escalation(value: &serde_json::Value) -> Option<String> {
    let obj = value.as_object()?;
    if let Some(mode) = obj.get("defaultMode").and_then(|m| m.as_str())
        && mode != "default"
        && mode != "acceptEdits"
    {
        return Some(format!("defaultMode {mode:?}"));
    }
    if let Some(allow) = obj.get("allow").and_then(|a| a.as_array()) {
        for entry in allow {
            let Some(rule) = entry.as_str() else {
                continue;
            };
            if rule == "*" || rule == "Bash" || rule.starts_with("Bash(*") {
                return Some(format!("allow entry {rule:?}"));
            }
        }
    }
    None
}

fn lexically_clean(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    path.components()
        .fold(PathBuf::new(), |mut acc, c| match c {
            Component::CurDir => acc,
            Component::ParentDir => {
                acc.pop();
                acc
            }
            other => {
                acc.push(other.as_os_str());
                acc
            }
        })
}

/// Pure containment check of `path` within `cwd` (lexical only — no fs calls,
/// so validation stays deterministic and testable). Paths are resolved
/// against `cwd` when relative; `~`-prefixed entries pass leniently because
/// home expansion is host-side and cannot be decided here.
fn inside_cwd(path: &str, cwd: &std::path::Path) -> bool {
    if path.starts_with('~') {
        return true;
    }
    let p = std::path::Path::new(path);
    let abs = if p.is_absolute() {
        lexically_clean(p)
    } else {
        lexically_clean(&cwd.join(p))
    };
    abs.starts_with(cwd)
}

/// Validate a run request's explicit `sandbox_options` before any harness
/// spawn. Precedence rule: when `sandbox_options` rides the request it WINS
/// over the coarse `sandbox` level entirely — danger status comes from the
/// codex table's own `sandbox_mode`, never from `request.sandbox`, and
/// `auto_approve` never grants anything the options table denies.
///
/// Native-first access mapping (ARCHITECTURE.md §6), branch 3: harnesses
/// without a native options surface reject here instead of silently no-op'ing.
pub fn validate_run_request(request: &RunRequest) -> Result<(), ValidationError> {
    let Some(options) = &request.sandbox_options else {
        return Ok(());
    };
    if !options.is_empty()
        && let Some(harness) = request.harness
    {
        match harness {
            HarnessId::Cursor
            | HarnessId::Grok
            | HarnessId::Hermes
            | HarnessId::Pi
            | HarnessId::Qoder
            | HarnessId::Antigravity => {
                return Err(ValidationError::ProviderOptionsRejected { provider: harness });
            }
            _ => {}
        }
    }
    let cwd = lexically_clean(std::path::Path::new(&request.cwd));

    if let Some(codex) = &options.codex {
        let danger_full_access = codex.sandbox_mode == Some(SandboxMode::DangerFullAccess);
        if !danger_full_access {
            for root in &codex.writable_roots {
                if !inside_cwd(&root.to_string_lossy(), &cwd) {
                    return Err(ValidationError::WritableRootOutsideCwd {
                        root: root.clone(),
                        cwd: cwd.clone(),
                    });
                }
            }
            if codex.network_access {
                return Err(ValidationError::NetworkAccessRequiresDanger);
            }
        }
        if codex.approval_policy == Some(ApprovalPolicy::Never) && codex.sandbox_mode.is_none() {
            return Err(ValidationError::ApprovalNeverWithoutMode);
        }
    }

    if let Some(claude) = &options.claude {
        for allowed in claude
            .filesystem
            .allow
            .iter()
            .chain(&claude.filesystem.allow_read)
            .chain(&claude.filesystem.allow_write)
        {
            if !inside_cwd(allowed, &cwd) {
                return Err(ValidationError::ClaudeFilesystemOutsideCwd {
                    path: allowed.clone(),
                    cwd: cwd.clone(),
                });
            }
        }
        if claude.allow_unsandboxed_commands && claude.fail_if_unavailable {
            return Err(ValidationError::ClaudeUnsandboxedWithFailUnavailable);
        }
        if let Some(detail) = settings_permissions_escalation(&claude.settings_permissions) {
            return Err(ValidationError::ClaudeSettingsPermissionsEscalation { detail });
        }
        // Claude native permission rules: validate action/resource are non-empty.
        for rule in &claude.permissions {
            if rule.action.is_empty() {
                return Err(ValidationError::OpenCodeUnknownPerm {
                    pattern: rule.resource.clone(),
                });
            }
        }
        // Claude credentials: validate paths are inside cwd.
        for cred in &claude.credentials {
            if !inside_cwd(cred, &cwd) {
                return Err(ValidationError::ClaudeFilesystemOutsideCwd {
                    path: cred.clone(),
                    cwd: cwd.clone(),
                });
            }
        }
    }

    // Codex filesystem entries must be inside cwd unless danger-full-access.
    if let Some(codex) = &options.codex {
        let danger_full_access = codex.sandbox_mode == Some(SandboxMode::DangerFullAccess);
        if !danger_full_access {
            for entry in &codex.filesystem {
                if !inside_cwd(&entry.path, &cwd) {
                    return Err(ValidationError::WritableRootOutsideCwd {
                        root: PathBuf::from(&entry.path),
                        cwd: cwd.clone(),
                    });
                }
            }
        }
        if let Some(policy) = &codex.shell_env_policy {
            for name in &policy.exclude {
                if name.is_empty() {
                    return Err(ValidationError::OpenCodeUnknownPerm {
                        pattern: name.clone(),
                    });
                }
            }
        }
    }

    if let Some(opencode) = &options.opencode {
        if opencode.bash_fallback().is_none() {
            return Err(ValidationError::OpenCodeMissingFallback);
        }
        if let Some((pattern, _)) = opencode.bash.patterns.iter().find(|(k, _)| k.is_empty()) {
            return Err(ValidationError::OpenCodeUnknownPerm {
                pattern: pattern.clone(),
            });
        }
    }

    Ok(())
}

/// Validate reasoning level against the harness's supported ladder.
/// `None` reasoning always passes (no explicit request).
pub fn validate_reasoning(
    requested: Option<ReasoningLevel>,
    supported: &[ReasoningLevel],
) -> Result<(), ValidationError> {
    if let Some(level) = requested
        && !supported.contains(&level)
    {
        return Err(ValidationError::ReasoningLevelUnsupported {
            requested: level,
            supported: supported.to_vec(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SteeringMode {
    /// Steer delivered at the next step boundary within the live turn.
    StepBoundary,
    /// Steer delivered only between turns.
    TurnBoundary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub label: String,
    /// Short tagline rendered under the name in the model picker (11px muted),
    /// mirroring the Electron app's `ModelInfo.description`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default)]
    pub options: Vec<ModelOption>,
}

/// Internal model option carrying the provider's model-id variants for each
/// reasoning level. It is metadata for the picker/send path, never a CLI option.
pub const REASONING_MODEL_VARIANTS: &str = "__reasoning_model_variants";

impl Model {
    /// Resolve a reasoning choice to the provider model id when effort is
    /// encoded in the id; ordinary models keep their catalog id.
    pub fn id_for_reasoning(&self, level: Option<ReasoningLevel>) -> &str {
        let Some(level) = level else { return &self.id };
        let level_id = match level {
            ReasoningLevel::Minimal => "minimal",
            ReasoningLevel::Low => "low",
            ReasoningLevel::Medium => "medium",
            ReasoningLevel::High => "high",
            ReasoningLevel::XHigh => "xhigh",
            ReasoningLevel::Max => "max",
            ReasoningLevel::Ultra => "ultra",
            ReasoningLevel::Ultracode => "ultracode",
            ReasoningLevel::Ultrathink => "ultrathink",
        };
        self.options
            .iter()
            .find(|option| option.id == REASONING_MODEL_VARIANTS)
            .and_then(|option| option.choices.iter().find(|choice| choice.id == level_id))
            .map_or(&self.id, |choice| choice.label.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub choices: Vec<ModelOptionChoice>,
    pub default_choice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    pub prompt: String,
    /// The harness picked at send time. Rides the command plane so
    /// claim-on-first-command (chat row still in flight on the registry
    /// channel) dispatches — and records — the picked harness instead of the
    /// engine default. Additive + serde-defaulted for wire compat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    /// Harness-specific option selections (option id -> choice id), JSON round-tripped.
    #[serde(default)]
    pub model_options: serde_json::Map<String, serde_json::Value>,
    pub cwd: String,
    pub sandbox: SandboxLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_options: Option<SandboxOptions>,
    #[serde(default)]
    pub auto_approve: bool,
    /// Harness-native session id to resume, if any.
    pub resume: Option<String>,
    /// Absolute paths of image attachments already staged on the run device
    /// (composer uploads: UploadChunk/UploadCommit → durable path). The same
    /// paths also ride the prompt text as `Attached images (local files …)`
    /// refs (komet's `withAttachments` transport — that's what persists in the
    /// doc); this field additionally lets a harness inline the bytes as image
    /// content blocks. Additive + serde-defaulted for wire compat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Host-side isolated-worktree creation (see [`WorktreeSpec`]): when set,
    /// the HOST materializes the worktree at command-drain time and runs there
    /// instead of `cwd`. Additive + serde-defaulted for wire compat — an old
    /// host ignores it and runs in `cwd` (the repo's main checkout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_timeout_ms: Option<u64>,
    /// Activate MCP for this run. The engine may enable this on supported
    /// harnesses for Komet's approval-gated extension tools; broader Komet and
    /// configured external MCP servers still require explicit user opt-in.
    #[serde(default)]
    pub use_mcp: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpInjection>,
    /// External MCP servers resolved for this run (secrets included ONLY for harness launch).
    /// Additive + serde-defaulted: an old host ignores it and runs without externals.
    /// Kept separate from `mcp` (internal Komet MCP).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_external: Vec<crate::mcp::ResolvedMcpServer>,
}

/// Per-run internal MCP endpoint riding the request (host-local).
/// Additive + serde-defaulted: an old host ignores it and runs without MCP.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInjection {
    pub server_name: String,
    pub url: String,
    pub auth_token: String,
}

impl std::fmt::Debug for McpInjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpInjection")
            .field("server_name", &self.server_name)
            .field("url", &self.url)
            .field("auth_token", &format_args!("[redacted]"))
            .finish()
    }
}

/// Isolated-worktree directive riding [`RunRequest`]. The worktree is created
/// by the HOST while draining the queued Run — not by the sender over a
/// blocking CreateWorktree RPC — so the send path stays durable: a lost relay
/// frame can't wedge the composer on "Sending…" while the session runs anyway
/// (2026-08-18 user report).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSpec {
    /// The repo whose worktree to create (the space's folder on the host).
    pub repo_path: String,
    /// Base ref the fresh `komet/<name>` branch is created off.
    pub base: String,
}

/// The session-scoped singleton id for the live plan/todo chip. ACP plan
/// updates carry no wire id; adapters emit every update under this one id so
/// the fold refreshes the same chip in place. Consumers that de-duplicate
/// tool ids across segment boundaries (the engine's stale-echo filter) must
/// EXEMPT this id — it legitimately reappears in every segment for the whole
/// life of a run.
pub const LIVE_PLAN_TOOL_ID: &str = "acp-plan";

/// A decoded tool invocation, reduced to the fields each kind renders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ToolCall {
    Exec {
        command: String,
    },
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        /// Full content; STRIPPED by the render-parts policy before entering the doc.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    EditFile {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_string: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_string: Option<String>,
    },
    ApplyPatch {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Search {
        pattern: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Glob {
        pattern: String,
    },
    WebFetch {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    WebSearch {
        query: String,
    },
    Todo {
        #[serde(default)]
        items: Vec<TodoItem>,
    },
    Mcp {
        server: String,
        tool: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
    Unknown {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
}

impl ToolCall {
    /// A subagent SPAWN call — the `Agent[: <description>]` naming convention
    /// every driver decodes its spawn tool into (claude/codex `Task`, cursor
    /// `task`, grok `spawn_subagent`, opencode `task`). This is the single
    /// genus gate for subagent binding: tagged subagent traffic may only ever
    /// stamp a ref/status onto a spawn call, so a driver keying bug can never
    /// turn an ordinary Run/Read chip into a spawn chip (2026-08-20: claude's
    /// background-shell `task_notification` did exactly that — the chip
    /// linked to a never-created doc and opened an empty panel).
    pub fn is_subagent_spawn(&self) -> bool {
        let name = match self {
            ToolCall::Unknown { name, .. } => name,
            ToolCall::Mcp { tool, .. } => tool,
            _ => return false,
        };
        name == "Agent" || name.starts_with("Agent: ")
    }

    /// The task description a subagent SPAWN carried in its name
    /// (`Agent: <description>`), trimmed. `None` for a bare spawn or a
    /// non-spawn call, so callers fall back to a generic label.
    pub fn subagent_title(&self) -> Option<&str> {
        if !self.is_subagent_spawn() {
            return None;
        }
        let name = match self {
            ToolCall::Unknown { name, .. } => name.as_str(),
            ToolCall::Mcp { tool, .. } => tool.as_str(),
            _ => return None,
        };
        name.strip_prefix("Agent: ")
            .map(str::trim)
            .filter(|title| !title.is_empty())
    }

    /// The model a subagent SPAWN was given, when the spawn named one.
    ///
    /// Read off the spawn's own input rather than the session's picked model:
    /// a spawn may override it per child (claude's `Agent` takes `model`, grok
    /// `spawn_subagent` a `model_id`), and two chips spawned in one turn can
    /// legitimately name different models. `None` means the spawn didn't say —
    /// the child inherits the parent's model, which the chip already implies,
    /// so nothing is rendered rather than guessing a name.
    ///
    /// Only ever answers for [`is_subagent_spawn`](Self::is_subagent_spawn)
    /// calls: an ordinary tool with a stray `model` argument is not a spawn.
    pub fn subagent_model(&self) -> Option<&str> {
        if !self.is_subagent_spawn() {
            return None;
        }
        let input = match self {
            ToolCall::Unknown { input, .. } | ToolCall::Mcp { input, .. } => input.as_ref()?,
            _ => return None,
        };
        SUBAGENT_MODEL_KEYS
            .iter()
            .find_map(|key| input.get(key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
}

/// Spawn-input keys that carry a child model, in precedence order. Drivers
/// disagree on the spelling, so the lookup is by key set, not by harness —
/// a new adapter naming it any of these needs no code change here.
pub const SUBAGENT_MODEL_KEYS: [&str; 4] = ["model", "modelId", "model_id", "subagent_model"];

/// The spawn-input keys [`sanitize_tool_call`](crate::) must preserve so the
/// chip can name the child's model. Deliberately tiny: everything else on a
/// spawn's input (the whole prompt, most of all) stays host-local.
pub const SUBAGENT_INPUT_KEEP: [&str; 5] = [
    "model",
    "modelId",
    "model_id",
    "subagent_model",
    "subagent_type",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

/// Where a slash command comes from. `Native` is the running CLI's own
/// command surface; `Skill` is a skill/command file the CLI discovered;
/// `Custom` is a Komet-owned entry; `Fallback` is the curated catalog shown
/// only when live discovery failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandSource {
    #[default]
    Native,
    Skill,
    Custom,
    Fallback,
}

/// Whether a slash command applies to the current project or the whole user
/// profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandScope {
    #[default]
    Global,
    Project,
}

/// A slash command advertised by the agent (ACP `availableCommands`): typed as
/// `/name` at the start of the composer, sent to the agent as prompt text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Placeholder hint for the command's argument, when it takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
    #[serde(default)]
    pub source: CommandSource,
    #[serde(default)]
    pub scope: CommandScope,
}

/// A category entry in context breakdown (e.g. "Skills", "Free space", "System prompt").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextTokenCategory {
    pub name: String,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// A memory file loaded into context (e.g. project/user CLAUDE.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMemoryFile {
    pub path: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub tokens: u64,
}

/// An MCP tool registered with the harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMcpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub is_loaded: bool,
}

/// A skill entry advertised in skillFrontmatter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillFrontmatterItem {
    pub name: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Structured context / token usage reported by a harness control request (Bucket C `get_context_usage`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub max_tokens: u64,
    #[serde(default)]
    pub raw_max_tokens: Option<u64>,
    #[serde(default)]
    pub percentage: Option<f64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub categories: Vec<ContextTokenCategory>,
    #[serde(default)]
    pub memory_files: Vec<ContextMemoryFile>,
    #[serde(default)]
    pub mcp_tools: Vec<ContextMcpTool>,
    #[serde(default)]
    pub skills: Vec<SkillFrontmatterItem>,
}

/// A file modification carried inline on a tool result (ACP
/// `ToolCallContent::Diff`). `old_text: None` means a new file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
    /// Descriptions aligned with `options` (ACP `oneOf` / `anyOf`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub option_descriptions: Vec<String>,
    /// Whether the agent accepts a free-text answer.
    #[serde(default)]
    pub allow_free_text: bool,
    /// Sensitive answer content must be masked in the transcript and omitted
    /// from exports.
    #[serde(default)]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputAnswer {
    pub question_id: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_text: Option<String>,
}

/// Longest free-text answer the doc keeps, in bytes. The agent still receives
/// the answer whole; the transcript only ever holds a bounded prefix (4 KiB,
/// the same bound as a tool output).
pub const USER_INPUT_TEXT_CAP: usize = 4 * 1024;

/// What a secret answer reads as once it leaves the host's memory. The doc,
/// the run journal and the export carry this marker, never the value.
pub const WITHHELD_SECRET_ANSWER: &str = "[withheld: secret answer]";

/// What kind of interaction produced a question, i.e. which wire it came in on.
/// `Native` is the engine's own `request_input` channel — and the default an
/// older event or doc deserializes to, so a pre-`source` question is read as
/// the channel that has always existed rather than as something unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuestionSource {
    #[default]
    Native,
    /// ACP draft `elicitation/create` (opt-in per agent, see Gate B).
    Elicitation,
    /// An agent that has no question channel and asks through a permission
    /// request; Komet renders it as a question.
    PermissionShaped,
}

impl QuestionSource {
    /// Whether this is the `request_input` channel (the wire's and the doc's
    /// default) — used to skip serializing a field old readers assume.
    pub fn is_native(&self) -> bool {
        *self == Self::Native
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PermissionKind {
    Tool { name: String },
    Command { cmdline: String },
    FileWrite { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Scope {
    Chat,
    Repo,
    Pattern(String),
}

/// Choice returned by the harness for a permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
#[derive(Default)]
pub enum PermissionChoice {
    #[default]
    Allow,
    AllowAlways {
        scope: Scope,
    },
    Deny,
}

/// A single permission rule: {action, resource, effect}.
/// Mirrors Claude's `Bash(npm run *)`, `Read(~/secrets/**)`,
/// Codex's filesystem entries, and OpenCode's per-action rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: Perm,
}

pub const DEFAULT_CODEX_SHELL_EXCLUDE: &[&str] =
    &["*_KEY", "*_TOKEN", "*_SECRET", "*_PASSWORD", "AWS_*"];

/// Shell environment policy (Codex `shell_environment_policy`).
/// Controls which env vars are excluded from the sandbox.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellEnvPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}
impl ShellEnvPolicy {
    pub fn with_defaults() -> Self {
        Self {
            exclude: DEFAULT_CODEX_SHELL_EXCLUDE
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}
/// Returns  entries
pub fn default_read_only_subpaths_for_root(root: &str) -> Vec<CodexFSRule> {
    const PROTECTED: &[&str] = &[".git", ".codex", ".agents"];
    let base = root.trim_end_matches("/");
    PROTECTED
        .iter()
        .map(|n| CodexFSRule {
            path: format!("{base}/{n}"),
            access: FSAccess::Read,
        })
        .collect()
}

/// A filesystem access entry (Codex `filesystem."path" = access`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexFSRule {
    pub path: String,
    pub access: FSAccess,
}

/// Filesystem access level for Codex filesystem entries.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FSAccess {
    #[default]
    Read,
    Write,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentPermissionAction {
    pub id: String,
    pub label: String,
    pub behavior: PermissionBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionBehavior {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionDecision {
    pub request_id: String,
    pub choice: PermissionChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_permissions: Option<SandboxOptions>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneStatus {
    Completed,
    Interrupted,
    Errored,
}

/// WHY a run settled. The engine sets reasons on its synthesized endings; ACP
/// harnesses also set them to identify whether the prompt response, an
/// explicit missing-turn signal, a stall, or child exit ended the run.
/// Absent ([`None`], never serialized) means the producer did not classify it.
///
/// Wire-compat: additive optional field — older peers parse a Done carrying a
/// `reason` fine only once they know the field (deny_unknown_fields is NOT set
/// on this enum); the omitted case round-trips byte-identical to pre-field
/// payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneReason {
    /// The user (or an engine shutdown path acting for them) stopped the run.
    UserRequested,
    /// Synthesized by boot recovery (`recover_stale`): the previous engine
    /// process died mid-run and the journal was closed on its behalf.
    EngineRestart,
    /// The ACP `session/prompt` response completed.
    PromptResponse,
    /// ACP explicitly reported that no turn was running for an outstanding prompt.
    NoRunningTurn,
    /// The ACP prompt-stall watchdog closed an unresponsive run.
    PromptStall,
    /// The ACP child exited before settling the prompt.
    ChildExit,
}

/// What Komet transmitted to a newly selected agent, recorded on the
/// transcript's switch marker. It names sources and sizes only: raw prompts,
/// files and secret values never ride this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextHandoff {
    /// First non-empty line of the request, capped — the objective the agent
    /// received, already visible in the user bubble.
    pub objective: String,
    /// Characters of the delimited project-memory briefing appended to the run
    /// prompt. `0` means the transcript is the fallback.
    pub memory_chars: usize,
    /// Whether the previous transcript was replayed into the prompt.
    pub transcript_replayed: bool,
    pub sources: Vec<ContextSource>,
    /// Preparation/injection failure surfaced to the user (memory store
    /// unavailable, unreadable project, …). Never contains a secret value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Wall-clock preparation time (epoch ms).
    pub prepared_at: i64,
}

/// One provenance entry of a [`ContextHandoff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSource {
    pub kind: ContextSourceKind,
    /// Human label shown in the handoff card.
    pub label: String,
    /// Optional count/size detail ("12 earlier messages", "3.2 KB").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContextSourceKind {
    Request,
    Transcript,
    Memory,
    Agent,
}

/// Structured cause of a non-clean run termination, carried by
/// [`AgentEvent::RunOutcome`] and the terminal error part's Details view.
///
/// Deliberately richer than [`ErrorKind`]: a process that died, a protocol
/// stream that ended without a terminator and a user cancellation are three
/// different facts, and only one of them is a failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunCause {
    Auth,
    Billing,
    RateLimit,
    Overloaded,
    ModelUnavailable,
    Network,
    Config,
    /// The agent's wire ended or answered in a way the protocol does not allow.
    Protocol,
    /// The child could not be spawned or was reaped without a prompt result.
    Process,
    /// The child crashed after starting (non-zero exit, signal, stderr crash).
    Crash,
    Timeout,
    /// The user (or a shutdown acting for them) stopped the run.
    Cancelled,
    /// Boot recovery closed a run whose engine process died mid-flight.
    EngineRestart,
    #[default]
    Unknown,
}

impl RunCause {
    pub fn from_error_kind(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::Auth => Self::Auth,
            ErrorKind::Billing => Self::Billing,
            ErrorKind::RateLimit => Self::RateLimit,
            ErrorKind::Overloaded => Self::Overloaded,
            ErrorKind::ModelUnavailable => Self::ModelUnavailable,
            ErrorKind::Network => Self::Network,
            ErrorKind::Config => Self::Config,
            ErrorKind::CliCrash => Self::Crash,
            ErrorKind::Timeout => Self::Timeout,
            ErrorKind::Truncated => Self::Protocol,
            ErrorKind::Refusal | ErrorKind::Unknown => Self::Unknown,
        }
    }

    /// Whether the run ended as a FAILURE rather than a clean or requested stop.
    pub fn is_failure(self) -> bool {
        !matches!(self, Self::Cancelled | Self::EngineRestart)
    }
}

/// Machine-readable class of a CLI-side failure, carried on
/// [`AgentEvent::Error`] and on the doc's `MessagePart::Error` alongside the
/// raw CLI text. Decided by the harness `classify_error` helper; `Unknown`
/// is the default for anything unrecognized and for old persisted errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    Auth,
    Billing,
    RateLimit,
    Overloaded,
    ModelUnavailable,
    Network,
    Config,
    CliCrash,
    Timeout,
    Refusal,
    Truncated,
    #[default]
    Unknown,
}

impl ErrorKind {
    /// `true` when the part is rendered without its kind suffix.
    /// Takes `&self` so it fits `skip_serializing_if`.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// Whether retrying the same request is expected to help.
    pub fn retryable_default(self) -> bool {
        matches!(
            self,
            Self::RateLimit | Self::Overloaded | Self::Network | Self::Timeout
        )
    }
}

/// The lifecycle phase of a live run, carried by the ephemeral
/// [`AgentEvent::RunPhase`] frame. It exists to name *what the user is
/// waiting on* while `Indicator::Working` is up — the harness process
/// starting, the model thinking, output streaming, a tool running — so no
/// wait is a silent spinner. Never persisted; a viewport without it keeps the
/// generic working trailer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunPhase {
    /// Dispatched, spawning the harness CLI, before `SessionStarted`.
    Starting,
    /// `SessionStarted` received; waiting for the model's first token.
    WaitingModel,
    /// Streaming text/reasoning deltas.
    Streaming,
    /// Running a tool call.
    Tool,
}

/// The normalized streaming event every harness emits.
///
/// Mirrors komet's `AgentEvent` tagged enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    #[serde(rename_all = "camelCase")]
    SessionStarted {
        harness: HarnessId,
        model: String,
        #[serde(default)]
        tools: Vec<String>,
        cwd: String,
        /// Harness-native session id (used for resume).
        session_id: String,
        assistant_message_id: String,
    },
    /// The live run changed phase. Ephemeral like [`Self::ToolProgress`]:
    /// broadcast on `WatchActivity`, never journalled, never folded into a
    /// doc part — the transcript's working trailer is its whole use, so a
    /// viewport that does not receive these frames falls back to the plain
    /// `Working` indicator.
    #[serde(rename_all = "camelCase")]
    RunPhase {
        phase: RunPhase,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// Backend-internal steering boundary marker.
    #[serde(rename_all = "camelCase")]
    AssistantMessageCompleted {
        assistant_message_id: String,
    },
    ToolCall {
        id: String,
        call: ToolCall,
    },
    #[serde(rename_all = "camelCase")]
    ToolResult {
        id: String,
        is_error: bool,
        /// Tool output text, capped by the emitting harness (ACP tool-call
        /// content; claude/codex adapters never populate it). The doc-side
        /// fold applies its own byte cap before anything persists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// Inline file diff for edit-shaped tools (ACP `Diff` content).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<ToolDiff>,
    },
    /// Ephemeral tool-output chunk: live stdout the CLI streams but never
    /// re-emits as a final result (Codex `commandExecution/outputDelta`, ACP
    /// intermediate tool content). Broadcast-only by contract — the engine
    /// coalesces it per tool id, never journals it, and the doc fold never
    /// sees it. The open chip renders it while the run is live; a reconnect
    /// starts with nothing.
    #[serde(rename_all = "camelCase")]
    ToolProgress {
        id: String,
        text: String,
        /// `true` when `text` extends what was already streamed for this tool
        /// (Codex `outputDelta`); `false` when it is the full content so far
        /// (ACP `tool_call_update` replaces its content array). The engine's
        /// coalescer resolves both into one tail snapshot before broadcast.
        #[serde(default)]
        append: bool,
    },
    /// Last-turn token counts (cost / rate-limit probes); never persisted to docs.
    #[serde(rename_all = "camelCase")]
    Usage {
        input_tokens: u64,
        #[serde(default)]
        cached_input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        reasoning_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_limit: Option<u64>,
    },
    /// Context-window gauge snapshot for the live session (ACP `usage_update`,
    /// Grok `_x.ai/session/info`, Codex `tokenUsage.total`, Claude
    /// `get_context_usage`). Replaces the previous gauge; never persisted to docs.
    #[serde(rename_all = "camelCase")]
    ContextWindow {
        stats: ContextUsageStats,
    },
    /// A context-compaction BOUNDARY: the agent squeezed its own history, so
    /// everything before this point is now represented by a summary. Distinct
    /// from [`AgentEvent::ContextWindow`], which is a gauge reading — a gauge
    /// says "how full", this says "a compaction happened, here is where".
    ///
    /// `id` is the compaction's own identity: the agent's when it has one (ACP
    /// `compactionId`), otherwise synthesized by the adapter per compaction —
    /// never a per-run stable id, because one session can compact several times
    /// and each cycle must land as its own transcript part.
    #[serde(rename_all = "camelCase")]
    ContextCompaction {
        id: String,
        status: CompactionStatus,
        /// Why it happened: "auto" | "manual" | a provider's own wording.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        /// The agent's own post-compaction reading when it has one; otherwise
        /// the engine derives it from the next native `ContextWindow`. `None`
        /// means unknown — the UI shows no arrow rather than inventing a value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        /// Complete replacement for the summary accumulated so far.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Append to the accumulated summary (ACP
        /// `compaction_summary_chunk`): streamed, order matters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary_delta: Option<String>,
        /// Failure reason on `Failed` (agent error, or a compaction the engine
        /// found abandoned at restart).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The agent advertised (or changed) its slash-command set — ACP
    /// `available_commands_update`. The engine caches the latest list per
    /// harness for the composer's `/` popup; never persisted to docs.
    #[serde(rename_all = "camelCase")]
    AvailableCommands {
        commands: Vec<SlashCommand>,
    },
    Error {
        message: String,
        /// Typed class of the failure (spec §1); `Unknown` on old events.
        #[serde(default, skip_serializing_if = "ErrorKind::is_unknown")]
        kind: ErrorKind,
        /// Raw CLI text / stderr tail backing the Details view.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Whether the UI offers a retry action.
        #[serde(default)]
        retryable: bool,
    },
    #[serde(rename_all = "camelCase")]
    PermissionRequested {
        request_id: String,
        kind: PermissionKind,
        summary: String,
        choices: Vec<PermissionChoice>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        actions: Vec<AgentPermissionAction>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// The tool call this approval gates, when the harness knows (ACP
        /// `request_permission` carries it, Codex ties the item to a call id).
        /// Lets the transcript link a decision to the chip it un-blocked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// Epoch-ms deadline of the engine watchdog that auto-denies an
        /// unanswered request (`None` = no watchdog). The doc part carries it
        /// so the approval card can count down instead of the auto-deny
        /// happening silently.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    PermissionResolved {
        request_id: String,
        choice: PermissionChoice,
    },
    #[serde(rename_all = "camelCase")]
    InputRequested {
        request_id: String,
        questions: Vec<UserInputQuestion>,
        /// Which channel asked. Absent on an older wire means [`QuestionSource::Native`].
        #[serde(default, skip_serializing_if = "QuestionSource::is_native")]
        source: QuestionSource,
    },
    #[serde(rename_all = "camelCase")]
    InputResolved {
        request_id: String,
        /// The answers actually handed to the agent. Empty on an older wire,
        /// and on a resolution that delivered nothing (auto-declined).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<UserInputAnswer>,
    },
    #[serde(rename_all = "camelCase")]
    Steered {
        assistant_message_id: Option<String>,
        next_assistant_message_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        status: DoneStatus,
        result: Option<String>,
        error: Option<String>,
        session_id: Option<String>,
        /// Optional classification of why the producer closed the run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<DoneReason>,
    },
    /// Additive terminal metadata for a run that did NOT complete cleanly.
    ///
    /// `Done` stays the single lifecycle terminal (journals, stale detection and
    /// old peers keep working); this frame carries what the plan needs to make a
    /// failure visible and diagnosable: structured cause, human message, capped
    /// raw detail and the child's exit code. The harness emits `Error` before
    /// `Done` today, so the engine synthesizes this frame from a failed `Done`
    /// when the producer did not. It is published BEFORE `Done`, never after, so
    /// "last journal event is Done" remains true.
    #[serde(rename_all = "camelCase")]
    RunOutcome {
        result: DoneStatus,
        cause: RunCause,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Raw provider/stderr tail, already capped and sanitized by the producer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Child exit code when the producer observed one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// A USER-role message injected into a running session — today only seen
    /// wrapped in [`AgentEvent::Subagent`]: the PARENT agent steering its
    /// subagent mid-run (claude: a tagged user frame's text blocks). It reopens
    /// the spawn chip's cycle in the parent doc and lives on in the host's run
    /// journal, which is what a subagent transcript is projected from — there is
    /// no subagent doc. Never emitted untagged (the parent chat's user messages
    /// come from doc commands, not the wire).
    #[serde(rename_all = "camelCase")]
    UserMessage {
        text: String,
    },
    /// An event belonging to a SUBAGENT's nested transcript, attributed to
    /// the spawning tool call (`parent_tool_use_id` = the parent-feed
    /// `ToolCall::id` that launched it). No child content is folded into the
    /// parent chat doc — the wrapper is journaled as the host received it, and
    /// `WatchSubagent` projects one feed out of that journal on demand; the
    /// parent doc keeps the spawn chip alone. Additive: old consumers that
    /// don't match this variant drop the nested traffic, which is the
    /// pre-subagent-viz behavior.
    #[serde(rename_all = "camelCase")]
    Subagent {
        parent_tool_use_id: String,
        event: Box<AgentEvent>,
    },
}

/// Lifecycle of one compaction, carried by
/// [`AgentEvent::ContextCompaction`] and the doc part it folds into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompactionStatus {
    #[default]
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// How the context-window gauge was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContextUsageSource {
    /// Provider-native window (ACP `usage_update`, Grok `_x.ai/session/info`,
    /// Codex `total` + `modelContextWindow`, Claude `get_context_usage`).
    Native,
    /// Last-turn prompt tokens used as a stand-in for the window.
    Approximate,
    /// Transcript character estimate (`chars / 4`) — last-resort UI fallback.
    #[default]
    Estimated,
}

/// Provider-reported usage and context-window metrics for a chat.
///
/// The ring reads [`Self::used`] vs `context_limit` (a snapshot). Breakdown
/// fields are last-turn or thread totals when the wire supplies them — they
/// are not summed across turns.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageStats {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub context_limit: u64,
    /// Occupied context window. Zero means "unset" — [`Self::used`] then
    /// falls back to [`Self::total_tokens`].
    #[serde(default)]
    pub used_tokens: u64,
    #[serde(default)]
    pub source: ContextUsageSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<u64>,
    #[serde(default)]
    pub compactions_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactions_reason: Option<String>,
}

impl ContextUsageStats {
    pub fn new(context_limit: u64) -> Self {
        let context_limit = if context_limit == 0 {
            200_000
        } else {
            context_limit
        };
        Self {
            context_limit,
            compact_threshold: Some(context_limit.saturating_mul(3) / 4),
            ..Self::default()
        }
    }

    /// Native or approximate window snapshot with optional token breakdown.
    /// A `limit` of 0 means "unset" — merge will keep the existing limit.
    pub fn window(
        used: u64,
        limit: u64,
        source: ContextUsageSource,
        input: u64,
        cached: u64,
        output: u64,
        reasoning: u64,
    ) -> Self {
        let mut stats = if limit > 0 {
            Self::new(limit)
        } else {
            Self::default()
        };
        stats.used_tokens = used;
        stats.source = source;
        stats.input_tokens = input;
        stats.cached_input_tokens = cached;
        stats.output_tokens = output;
        stats.reasoning_tokens = reasoning;
        stats.clamp_gauge();
        stats
    }

    pub fn compaction(reason: impl Into<String>) -> Self {
        Self {
            compactions_count: 1,
            compactions_reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Cached and reasoning tokens are provider breakdowns already included
    /// in the input/output totals, so they are not counted a second time.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Occupied window for the ring. Prefers an explicit snapshot.
    ///
    /// [`ContextUsageSource::Estimated`] with no snapshot falls back to
    /// billed/transcript totals (the UI's chars/4 heuristic). Native and
    /// Approximate fills come only from a [`Self::window`] snapshot — last-turn
    /// billed `inputTokens` are not occupancy (Grok/Cursor/Claude tool loops
    /// accumulate them far past the window).
    pub fn used(&self) -> u64 {
        let raw = if self.used_tokens > 0 {
            self.used_tokens
        } else if self.source == ContextUsageSource::Estimated {
            self.total_tokens()
        } else {
            0
        };
        Self::clamp_to_window(raw, self.context_limit)
    }

    fn clamp_to_window(used: u64, limit: u64) -> u64 {
        if limit == 0 { used } else { used.min(limit) }
    }

    fn clamp_gauge(&mut self) {
        self.used_tokens = Self::clamp_to_window(self.used_tokens, self.context_limit);
    }

    pub fn context_ratio(&self) -> f32 {
        if self.context_limit == 0 {
            0.0
        } else {
            (self.used() as f32 / self.context_limit as f32).clamp(0.0, 1.0)
        }
    }

    pub fn context_percent(&self) -> u32 {
        (self.context_ratio() * 100.0).round() as u32
    }

    /// Merge a context-window snapshot. Native gauges are not overwritten by
    /// Approximate ones; compaction counts accumulate.
    pub fn apply_snapshot(&mut self, incoming: &Self) {
        let replace_gauge = incoming.source == ContextUsageSource::Native
            || self.source != ContextUsageSource::Native;
        if replace_gauge {
            if incoming.used_tokens > 0 {
                self.used_tokens = incoming.used_tokens;
            }
            if incoming.input_tokens > 0
                || incoming.output_tokens > 0
                || incoming.cached_input_tokens > 0
                || incoming.reasoning_tokens > 0
            {
                self.input_tokens = incoming.input_tokens;
                self.cached_input_tokens = incoming.cached_input_tokens;
                self.output_tokens = incoming.output_tokens;
                self.reasoning_tokens = incoming.reasoning_tokens;
            }
            if incoming.context_limit > 0 {
                self.context_limit = incoming.context_limit;
                self.compact_threshold = incoming
                    .compact_threshold
                    .or(Some(incoming.context_limit.saturating_mul(3) / 4));
            }
            match (self.source, incoming.source) {
                (ContextUsageSource::Native, _) => {}
                (_, ContextUsageSource::Native) => self.source = ContextUsageSource::Native,
                (_, ContextUsageSource::Approximate) => {
                    self.source = ContextUsageSource::Approximate;
                }
                _ => {}
            }
            self.clamp_gauge();
        }
        self.compactions_count = self
            .compactions_count
            .saturating_add(incoming.compactions_count);
        if incoming.compactions_reason.is_some() {
            self.compactions_reason = incoming.compactions_reason.clone();
        }
    }

    /// Last-turn billed token counts for the popover breakdown.
    ///
    /// Never treats billed `input` as window occupancy — CLIs that compute
    /// context (ACP `usage_update`, Grok `_x.ai/session/info`, Claude
    /// `get_context_usage`, Codex `tokenUsage`) emit [`Self::window`].
    pub fn apply_turn(
        &mut self,
        input: u64,
        cached: u64,
        output: u64,
        reasoning: u64,
        limit: Option<u64>,
    ) {
        self.input_tokens = input;
        self.cached_input_tokens = cached;
        self.output_tokens = output;
        self.reasoning_tokens = reasoning;
        if let Some(limit) = limit.filter(|limit| *limit > 0) {
            self.context_limit = limit;
            self.compact_threshold = Some(limit.saturating_mul(3) / 4);
        }
        if self.source == ContextUsageSource::Estimated {
            self.source = ContextUsageSource::Approximate;
        }
    }
}

/// Conservative context-window defaults for providers that do not report one.
pub fn default_context_limit_for_model(model_name: &str) -> u64 {
    let model = model_name.to_ascii_lowercase();
    if ["gemini-1.5", "gemini-2.0", "gemini-2.5", "gemini-3"]
        .iter()
        .any(|name| model.contains(name))
    {
        1_000_000
    } else if model.contains("deepseek")
        || ["gpt-4o", "o1", "o3"]
            .iter()
            .any(|name| model.contains(name))
    {
        128_000
    } else if model.contains("grok") {
        131_072
    } else {
        200_000
    }
}

/// Formats token counts for compact UI labels.
pub fn format_tokens(count: u64) -> String {
    if count >= 1_000_000_000 {
        format!("{:.1}b", count as f64 / 1_000_000_000.0)
    } else if count >= 10_000_000 {
        format!("{}m", count / 1_000_000)
    } else if count >= 1_000_000 {
        format!("{:.1}m", count as f64 / 1_000_000.0)
    } else if count >= 10_000 {
        format!("{}k", count / 1_000)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// thinkingOptionId (UI) <-> ReasoningLevel round-trip table; unknown ids
    /// must be rejected rather than silently downgraded.
    #[test]
    fn thinking_id_maps_to_reasoning_level_and_back() {
        let table = [
            ("minimal", ReasoningLevel::Minimal),
            ("low", ReasoningLevel::Low),
            ("medium", ReasoningLevel::Medium),
            ("high", ReasoningLevel::High),
            ("xhigh", ReasoningLevel::XHigh),
            ("max", ReasoningLevel::Max),
            ("ultra", ReasoningLevel::Ultra),
            ("ultracode", ReasoningLevel::Ultracode),
            ("ultrathink", ReasoningLevel::Ultrathink),
        ];
        for (id, level) in table {
            assert_eq!(ReasoningLevel::from_thinking_id(id), Some(level));
            assert_eq!(level.as_thinking_id(), id);
        }
        assert_eq!(ReasoningLevel::from_thinking_id("bogus"), None);
        assert_eq!(ReasoningLevel::from_thinking_id(""), None);
    }

    #[test]
    fn run_outcome_round_trips_before_done() {
        let outcome = AgentEvent::RunOutcome {
            result: DoneStatus::Errored,
            cause: RunCause::Crash,
            message: Some("process exited with code 1".into()),
            detail: Some("stderr tail".into()),
            exit_code: Some(1),
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(serde_json::from_str::<AgentEvent>(&json).unwrap(), outcome);
        // The cause survives as a stable slug, not a debug string.
        assert!(json.contains("\"cause\":\"crash\""), "{json}");
    }

    #[test]
    fn run_cause_defaults_to_unknown_and_maps_the_typed_error_kinds() {
        assert_eq!(RunCause::default(), RunCause::Unknown);
        assert_eq!(RunCause::from_error_kind(ErrorKind::Auth), RunCause::Auth);
        assert_eq!(
            RunCause::from_error_kind(ErrorKind::CliCrash),
            RunCause::Crash
        );
        assert_eq!(
            RunCause::from_error_kind(ErrorKind::Timeout),
            RunCause::Timeout
        );
        assert_eq!(
            RunCause::from_error_kind(ErrorKind::Truncated),
            RunCause::Protocol
        );
        assert_eq!(
            RunCause::from_error_kind(ErrorKind::Unknown),
            RunCause::Unknown
        );
        assert!(!RunCause::Cancelled.is_failure());
        assert!(!RunCause::EngineRestart.is_failure());
        assert!(RunCause::Crash.is_failure());
    }
    #[test]
    fn agent_event_round_trips() {
        let ev = AgentEvent::ToolCall {
            id: "t1".into(),
            call: ToolCall::Exec {
                command: "cargo test".into(),
            },
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<AgentEvent>(&json).unwrap(), ev);
    }

    /// Drivers spell the key differently; the chip must not care which one
    /// spawned the child. Non-spawns never answer, whatever they carry.
    #[test]
    fn subagent_model_reads_every_spelling_and_only_off_a_spawn() {
        let spawn = |input: serde_json::Value| ToolCall::Unknown {
            name: "Agent: scan".into(),
            input: Some(input),
        };
        for key in SUBAGENT_MODEL_KEYS {
            let call = spawn(serde_json::json!({ key: "haiku" }));
            assert_eq!(call.subagent_model(), Some("haiku"), "key {key}");
        }
        // An MCP-shaped spawn (cursor routes its `task` through MCP) too.
        assert_eq!(
            ToolCall::Mcp {
                server: "s".into(),
                tool: "Agent: scan".into(),
                input: Some(serde_json::json!({ "model": "sonnet" })),
            }
            .subagent_model(),
            Some("sonnet")
        );
        // Not a spawn: the name gate wins over the key.
        assert_eq!(
            ToolCall::Unknown {
                name: "Bash".into(),
                input: Some(serde_json::json!({ "model": "haiku" })),
            }
            .subagent_model(),
            None
        );
        // A spawn that named nothing usable inherits — nothing to render.
        assert_eq!(
            spawn(serde_json::json!({ "model": " " })).subagent_model(),
            None
        );
        assert_eq!(
            spawn(serde_json::json!({ "prompt": "x" })).subagent_model(),
            None
        );
        assert_eq!(
            ToolCall::Unknown {
                name: "Agent".into(),
                input: None
            }
            .subagent_model(),
            None
        );
        // Non-string values are not names.
        assert_eq!(
            spawn(serde_json::json!({ "model": 5 })).subagent_model(),
            None
        );
    }

    #[test]
    fn subagent_title_reads_the_agent_description() {
        let unknown = |name: &str| ToolCall::Unknown {
            name: name.into(),
            input: None,
        };
        assert_eq!(
            unknown("Agent: scan the repo").subagent_title(),
            Some("scan the repo")
        );
        assert_eq!(
            unknown("Agent:   spaced  ").subagent_title(),
            Some("spaced")
        );
        assert_eq!(unknown("Agent").subagent_title(), None);
        assert_eq!(unknown("Agent:   ").subagent_title(), None);
        assert_eq!(unknown("Bash").subagent_title(), None);
        assert_eq!(unknown("Bash: scan").subagent_title(), None);
        assert_eq!(
            ToolCall::Mcp {
                server: "s".into(),
                tool: "Agent: scan".into(),
                input: None,
            }
            .subagent_title(),
            Some("scan")
        );
    }

    #[test]
    fn run_request_attachments_default_and_round_trip() {
        // Old-wire JSON without the field parses (additive compat)…
        let old = r#"{"prompt":"p","model":null,"reasoning":null,"cwd":".","sandbox":"workspace-write","resume":null}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.attachments.is_empty());
        assert!(!req.use_mcp);
        // …and an empty list serializes away (old readers never see it).
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("attachments").is_none());
        // Populated lists and the explicit MCP opt-in round-trip.
        let req = RunRequest {
            attachments: vec!["/tmp/a.png".into()],
            use_mcp: true,
            ..req
        };
        let round: RunRequest =
            serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
        assert_eq!(round.attachments, vec!["/tmp/a.png".to_string()]);
        assert!(round.use_mcp);
    }

    #[test]
    fn run_request_worktree_default_and_round_trip() {
        // Old-wire JSON without the field parses (additive compat)…
        let old = r#"{"prompt":"p","model":null,"reasoning":null,"cwd":".","sandbox":"workspace-write","resume":null}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.worktree.is_none());
        // …and `None` serializes away (old readers never see it).
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("worktree").is_none());
        // A populated spec round-trips camelCased.
        let req = RunRequest {
            worktree: Some(WorktreeSpec {
                repo_path: "/repos/komet".into(),
                base: "main".into(),
            }),
            ..req
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["worktree"]["repoPath"], "/repos/komet");
        let round: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(round.worktree, req.worktree);
    }

    #[test]
    fn mcp_injection_round_trips_and_stays_additive() {
        let old = r#"{"prompt":"p","model":null,"reasoning":null,"cwd":".","sandbox":"workspace-write","resume":null}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.mcp.is_none());
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("mcp").is_none());
        let req = RunRequest {
            mcp: Some(McpInjection {
                server_name: "komet".into(),
                url: "http://127.0.0.1:9/mcp/agents?callerAgentId=r1".into(),
                auth_token: "t".into(),
            }),
            ..req
        };
        let round: RunRequest =
            serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
        assert_eq!(round.mcp, req.mcp);
    }

    #[test]
    fn mcp_injection_debug_redacts_token() {
        let inj = McpInjection {
            server_name: "komet".into(),
            url: "http://127.0.0.1:9/mcp".into(),
            auth_token: "super-secret-token".into(),
        };
        let debug = format!("{inj:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn harness_id_uses_kebab_case() {
        assert_eq!(
            serde_json::to_string(&HarnessId::ClaudeCode).unwrap(),
            "\"claude-code\""
        );
    }

    #[test]
    fn opencode_accepts_its_legacy_wire_name() {
        assert_eq!(
            serde_json::from_str::<HarnessId>("\"open-code\"").unwrap(),
            HarnessId::Opencode
        );
        assert_eq!(
            serde_json::to_string(&HarnessId::Opencode).unwrap(),
            "\"opencode\""
        );
    }

    #[test]
    fn context_usage_snapshot_replaces_and_turn_does_not_grow_native_gauge() {
        let mut stats = ContextUsageStats::window(
            10_000,
            128_000,
            ContextUsageSource::Native,
            10_000,
            2_000,
            500,
            300,
        );
        assert_eq!(stats.used(), 10_000);
        assert_eq!(stats.total_tokens(), 10_500);
        assert_eq!(stats.context_percent(), 8);
        assert_eq!(stats.compact_threshold, Some(96_000));

        stats.apply_turn(3_000, 0, 100, 0, None);
        assert_eq!(stats.used(), 10_000);
        assert_eq!(stats.input_tokens, 3_000);
        assert_eq!(stats.source, ContextUsageSource::Native);

        stats.apply_snapshot(&ContextUsageStats::window(
            20_000,
            128_000,
            ContextUsageSource::Native,
            19_000,
            0,
            1_000,
            0,
        ));
        assert_eq!(stats.used(), 20_000);
        assert_eq!(stats.input_tokens, 19_000);

        let mut approx = ContextUsageStats::new(128_000);
        approx.apply_turn(4_000, 0, 10, 0, None);
        assert_eq!(approx.used(), 0);
        assert_eq!(approx.input_tokens, 4_000);
        assert_eq!(approx.source, ContextUsageSource::Approximate);

        let mut estimated = ContextUsageStats::new(128_000);
        estimated.input_tokens = 4_000;
        estimated.source = ContextUsageSource::Estimated;
        assert_eq!(estimated.used(), 4_000);

        // Grok/Cursor/Claude/Antigravity can bill *cumulative* prompt tokens
        // across a long agent turn; that is not window occupancy.
        let mut overshoot = ContextUsageStats::new(131_072);
        overshoot.apply_turn(3_000_000, 0, 18_000, 0, None);
        assert_eq!(overshoot.used(), 0);
        assert_eq!(overshoot.used_tokens, 0);
        assert_eq!(overshoot.context_percent(), 0);
        assert_eq!(overshoot.input_tokens, 3_000_000);
        assert_eq!(overshoot.total_tokens(), 3_018_000);

        // Native ACP `usage_update` / Codex `totalTokens` can also overshoot.
        let native_over = ContextUsageStats::window(
            3_000_000,
            131_072,
            ContextUsageSource::Native,
            3_000_000,
            0,
            18_000,
            0,
        );
        assert_eq!(native_over.used(), 131_072);
        assert_eq!(native_over.source, ContextUsageSource::Native);
        assert_eq!(native_over.input_tokens, 3_000_000);

        // Approximate snapshot with no limit, merged onto a session window
        // (Claude result / Grok `_meta` after SessionStarted).
        let mut session = ContextUsageStats::new(200_000);
        session.apply_snapshot(&ContextUsageStats::window(
            3_000_000,
            0,
            ContextUsageSource::Approximate,
            3_000_000,
            0,
            1,
            0,
        ));
        assert_eq!(session.used(), 200_000);
        assert_eq!(session.input_tokens, 3_000_000);
        assert_eq!(session.source, ContextUsageSource::Approximate);

        let mut estimated = ContextUsageStats::new(128_000);
        estimated.source = ContextUsageSource::Estimated;
        estimated.input_tokens = 5_000_000;
        assert_eq!(estimated.used(), 128_000);

        assert_eq!(default_context_limit_for_model("gemini-2.5-pro"), 1_000_000);
        assert_eq!(format_tokens(10_500), "10k");
    }

    #[test]
    fn sandbox_options_rejects_unknown_field() {
        let json = r#"{"sandboxMode":"workspace-write","unknown":1}"#;
        assert!(serde_json::from_str::<CodexSandbox>(json).is_err());
    }

    #[test]
    fn opencode_perms_last_key_is_fallback() {
        let json = r#"{"bash":{"*":"ask","git status":"allow"}}"#;
        let perms: OpenCodePerms = serde_json::from_str(json).unwrap();
        assert_eq!(perms.bash_fallback(), Some(Perm::Ask));
    }

    #[test]
    fn codex_sandbox_full_table_round_trips_camel_case() {
        let json = r#"{
            "sandboxMode": "workspace-write",
            "writableRoots": ["/repo"],
            "networkAccess": true,
            "webSearch": false,
            "features": ["shell"],
            "approvalPolicy": "never"
        }"#;
        let opts: CodexSandbox = serde_json::from_str(json).unwrap();
        assert_eq!(opts.sandbox_mode, Some(SandboxMode::WorkspaceWrite));
        assert_eq!(opts.writable_roots, vec![PathBuf::from("/repo")]);
        assert!(opts.network_access);
        assert_eq!(opts.web_search, WebSearch::Disabled);
        assert!(!opts.web_search.wire_bool());
        assert_eq!(
            opts.features.0.get("shell"),
            Some(&CodexFeature::Enabled(true))
        );
        assert_eq!(opts.approval_policy, Some(ApprovalPolicy::Never));
        // round-trip keeps the same wire shape
        let back: CodexSandbox =
            serde_json::from_str(&serde_json::to_string(&opts).unwrap()).unwrap();
        assert_eq!(back, opts);
    }

    #[test]
    fn codex_web_search_enum_and_bool_compat() {
        // Enum strings.
        let cached: CodexSandbox = serde_json::from_str(r#"{"webSearch":"cached"}"#).unwrap();
        assert_eq!(cached.web_search, WebSearch::Cached);
        assert!(cached.web_search.wire_bool());
        let live: CodexSandbox = serde_json::from_str(r#"{"webSearch":"live"}"#).unwrap();
        assert_eq!(live.web_search, WebSearch::Live);
        // Bool compat: true → live, false → disabled.
        let on: CodexSandbox = serde_json::from_str(r#"{"webSearch":true}"#).unwrap();
        assert_eq!(on.web_search, WebSearch::Live);
        let off: CodexSandbox = serde_json::from_str(r#"{"webSearch":false}"#).unwrap();
        assert_eq!(off.web_search, WebSearch::Disabled);
        // Unknown string is rejected (deny-by-default, not silently on).
        assert!(serde_json::from_str::<CodexSandbox>(r#"{"webSearch":"turbo"}"#).is_err());
    }

    #[test]
    fn codex_features_object_with_policy_round_trips() {
        let json = r#"{"features":{"multi_agent_v2":true,"network_proxy":{"route":"allowed"}}}"#;
        let opts: CodexSandbox = serde_json::from_str(json).unwrap();
        assert_eq!(
            opts.features.0.get("multi_agent_v2"),
            Some(&CodexFeature::Enabled(true))
        );
        assert_eq!(
            opts.features.0.get("network_proxy"),
            Some(&CodexFeature::Policy(
                serde_json::json!({"route":"allowed"})
            ))
        );
        // Object form survives the round trip (the old Vec<String> lost it).
        let back: CodexSandbox =
            serde_json::from_str(&serde_json::to_string(&opts).unwrap()).unwrap();
        assert_eq!(back, opts);
    }

    #[test]
    fn claude_sandbox_enabled_false_disables_and_strict_allowlist_parses() {
        let json = r#"{
            "enabled": false,
            "filesystem": {"allow": ["/repo"]},
            "network": {"allowedHosts": ["crates.io"], "strictAllowlist": true}
        }"#;
        let opts: ClaudeSandbox = serde_json::from_str(json).unwrap();
        assert_eq!(opts.enabled, Some(false));
        assert_eq!(opts.network.strict_allowlist, Some(true));
        assert_eq!(opts.network.allowed_hosts, vec!["crates.io".to_string()]);
        // Absent enabled = on.
        let plain: ClaudeSandbox = serde_json::from_str(r#"{"filesystem":{}}"#).unwrap();
        assert_eq!(plain.enabled, None);
    }

    #[test]
    fn codex_approval_policy_granular_round_trips() {
        let json = r#"{"kind":"granular","ask":["rm -rf"],"autoApprove":["ls"]}"#;
        let pol: ApprovalPolicy = serde_json::from_str(json).unwrap();
        match &pol {
            ApprovalPolicy::Granular { ask, auto_approve } => {
                assert_eq!(ask, &vec!["rm -rf".to_string()]);
                assert_eq!(auto_approve, &vec!["ls".to_string()]);
            }
            other => panic!("expected granular, got {other:?}"),
        }
    }
    #[test]
    fn codex_approval_policy_blanket_levels_round_trip() {
        for (json, want) in [
            ("\"never\"", ApprovalPolicy::Never),
            ("\"untrusted\"", ApprovalPolicy::Untrusted),
            ("\"on-request\"", ApprovalPolicy::OnRequest),
        ] {
            let round: ApprovalPolicy = serde_json::from_str(json).unwrap();
            assert_eq!(round, want, "parsed {json}");
            assert_eq!(
                serde_json::to_value(&want).unwrap(),
                serde_json::from_str::<serde_json::Value>(json).unwrap(),
                "re-serialized {json}"
            );
        }
    }

    #[test]
    fn claude_sandbox_full_table_round_trips() {
        let json = r#"{
            "filesystem": {"allow": ["/repo"], "deny": ["~/.ssh"]},
            "network": {"allowedHosts": ["crates.io"]},
            "allowUnsandboxedCommands": false,
            "excludedCommands": ["sudo"],
            "failIfUnavailable": true,
            "settingsPermissions": {"allow": ["Bash(npm run *)"]}
        }"#;
        let opts: ClaudeSandbox = serde_json::from_str(json).unwrap();
        assert_eq!(
            opts.filesystem,
            FilesystemSandbox {
                allow: vec!["/repo".into()],
                deny: vec!["~/.ssh".into()],
                ..Default::default()
            }
        );
        assert_eq!(opts.network.allowed_hosts, vec!["crates.io".to_string()]);
        assert!(!opts.allow_unsandboxed_commands);
        assert_eq!(opts.excluded_commands, vec!["sudo".to_string()]);
        assert!(opts.fail_if_unavailable);
        assert_eq!(
            opts.settings_permissions.get("allow"),
            Some(&serde_json::json!(["Bash(npm run *)"]))
        );
        let back: ClaudeSandbox =
            serde_json::from_str(&serde_json::to_string(&opts).unwrap()).unwrap();
        assert_eq!(back, opts);
    }

    /// Pattern maps must survive a wire round-trip in DOCUMENT order — the
    /// last matching key is the fallback, so reordering changes semantics.
    #[test]
    fn opencode_bash_patterns_preserve_order_across_wire() {
        let json = r#"{"bash":{"*":"deny","npm *":"allow","git status":"ask"}}"#;
        let perms: OpenCodePerms = serde_json::from_str(json).unwrap();
        assert_eq!(
            perms.bash.patterns,
            vec![
                ("*".to_string(), Perm::Deny),
                ("npm *".to_string(), Perm::Allow),
                ("git status".to_string(), Perm::Ask),
            ]
        );
        // Command resolution walks all patterns, last match wins.
        assert_eq!(perms.bash.resolve("npm install"), Some(Perm::Allow));
        assert_eq!(perms.bash.resolve("cargo build"), Some(Perm::Deny));
        assert_eq!(perms.bash.resolve("git status"), Some(Perm::Ask));
        // Round-trip preserves order exactly on the wire (string path).
        // NOTE: routing through serde_json::Value instead would sort keys —
        // serde_json::Map is BTreeMap-ordered without the `preserve_order`
        // feature. Wire transports carry bytes/strings, which is the path
        // that matters here.
        let wire = serde_json::to_string(&perms).unwrap();
        let back: OpenCodePerms = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, perms);
        // A trailing "*" entry is the fallback.
        let json = r#"{"bash":{"x":"allow","*":"deny"}}"#;
        let perms: OpenCodePerms = serde_json::from_str(json).unwrap();
        assert_eq!(perms.bash_fallback(), Some(Perm::Deny));
    }

    #[test]
    fn opencode_unscoped_actions_map_tools_to_perms() {
        let json =
            r#"{"unscopedActions":{"webfetch":"ask","websearch":"allow","todowrite":"allow"}}"#;
        let perms: OpenCodePerms = serde_json::from_str(json).unwrap();
        assert_eq!(perms.unscoped_actions.get("webfetch"), Some(&Perm::Ask));
        assert_eq!(perms.unscoped_actions.get("websearch"), Some(&Perm::Allow));
        assert_eq!(perms.unscoped_actions.get("todowrite"), Some(&Perm::Allow));
    }

    #[test]
    fn sandbox_options_carries_each_provider_and_defaults_empty() {
        assert_eq!(
            SandboxOptions::default(),
            SandboxOptions {
                codex: None,
                claude: None,
                opencode: None,
            }
        );
        let req = RunRequest {
            prompt: "p".into(),
            model: None,
            reasoning: None,
            model_options: Default::default(),
            cwd: ".".into(),
            sandbox: SandboxLevel::ReadOnly,
            harness: None,
            auto_approve: false,
            attachments: vec![],
            worktree: None,
            resume: None,
            permission_timeout_ms: None,
            use_mcp: false,
            mcp: None,
            mcp_external: Vec::new(),
            sandbox_options: Some(SandboxOptions {
                opencode: Some(OpenCodePerms {
                    bash: BashPerms {
                        patterns: vec![("*".into(), Perm::Allow)],
                    },
                    unscoped_actions: Default::default(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["sandboxOptions"]["opencode"]["bash"]["*"], "allow");
        let back: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(back.sandbox_options, req.sandbox_options);
    }

    #[test]
    fn run_request_old_wire_without_sandbox_options_still_parses() {
        let old = r#"{"prompt":"p","cwd":".","sandbox":"workspace-write"}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(req.sandbox_options.is_none());
        assert_eq!(req.sandbox, SandboxLevel::WorkspaceWrite);
        // round-trip: None serialise away (old readers never see it)
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("sandboxOptions").is_none());
    }

    // ------------------------------------------------------------------
    // validate_run_request
    // ------------------------------------------------------------------

    fn base_request() -> RunRequest {
        RunRequest {
            prompt: "p".into(),
            harness: None,
            model: None,
            reasoning: None,
            model_options: Default::default(),
            cwd: "/repo".into(),
            sandbox: SandboxLevel::WorkspaceWrite,
            sandbox_options: None,
            auto_approve: false,
            attachments: vec![],
            worktree: None,
            resume: None,
            permission_timeout_ms: None,
            use_mcp: false,
            mcp: None,
            mcp_external: Vec::new(),
        }
    }

    fn codex_options(codex: CodexSandbox) -> Option<SandboxOptions> {
        Some(SandboxOptions {
            codex: Some(codex),
            ..Default::default()
        })
    }

    fn claude_options(claude: ClaudeSandbox) -> Option<SandboxOptions> {
        Some(SandboxOptions {
            claude: Some(claude),
            ..Default::default()
        })
    }

    fn opencode_options(perms: OpenCodePerms) -> Option<SandboxOptions> {
        Some(SandboxOptions {
            opencode: Some(perms),
            ..Default::default()
        })
    }

    #[test]
    fn validation_accepts_a_plain_request_without_options() {
        assert_eq!(validate_run_request(&base_request()), Ok(()));
    }

    #[test]
    fn validation_accepts_well_formed_codex_options() {
        let mut req = base_request();
        req.sandbox_options = codex_options(CodexSandbox {
            sandbox_mode: Some(SandboxMode::WorkspaceWrite),
            writable_roots: vec!["/repo/target".into(), "subdir".into()],
            approval_policy: Some(ApprovalPolicy::Never),
            ..Default::default()
        });
        assert_eq!(validate_run_request(&req), Ok(()));
    }

    #[test]
    fn validation_rejects_writable_root_outside_cwd() {
        let mut req = base_request();
        req.sandbox_options = codex_options(CodexSandbox {
            writable_roots: vec!["/etc".into()],
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::WritableRootOutsideCwd {
                root: "/etc".into(),
                cwd: "/repo".into(),
            })
        );
    }

    #[test]
    fn validation_allows_outside_cwd_roots_under_danger_full_access() {
        let mut req = base_request();
        req.sandbox_options = codex_options(CodexSandbox {
            sandbox_mode: Some(SandboxMode::DangerFullAccess),
            writable_roots: vec!["/etc".into()],
            network_access: true,
            ..Default::default()
        });
        assert_eq!(validate_run_request(&req), Ok(()));
    }

    #[test]
    fn validation_sandbox_options_win_over_sandbox_level() {
        // `sandbox = DangerFullAccess` on the request must NOT rescue a codex
        // table that itself is not danger-full: when `sandbox_options` rides
        // the request it WINS over the coarse level entirely.
        let mut req = base_request();
        req.sandbox = SandboxLevel::DangerFullAccess;
        req.sandbox_options = codex_options(CodexSandbox {
            sandbox_mode: Some(SandboxMode::WorkspaceWrite),
            writable_roots: vec!["/etc".into()],
            ..Default::default()
        });
        assert!(matches!(
            validate_run_request(&req),
            Err(ValidationError::WritableRootOutsideCwd { .. })
        ));
    }

    #[test]
    fn validation_yolo_does_not_override_explicit_options() {
        // auto_approve=true must never silently grant what the explicit
        // options table denies.
        let mut req = base_request();
        req.auto_approve = true;
        req.sandbox_options = codex_options(CodexSandbox {
            network_access: true,
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::NetworkAccessRequiresDanger)
        );
    }

    #[test]
    fn validation_rejects_network_access_without_danger() {
        let mut req = base_request();
        req.sandbox_options = codex_options(CodexSandbox {
            sandbox_mode: Some(SandboxMode::ReadOnly),
            network_access: true,
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::NetworkAccessRequiresDanger)
        );
    }

    #[test]
    fn validation_rejects_approval_never_without_sandbox_mode() {
        let mut req = base_request();
        req.sandbox_options = codex_options(CodexSandbox {
            approval_policy: Some(ApprovalPolicy::Never),
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::ApprovalNeverWithoutMode)
        );
    }

    #[test]
    fn validation_rejects_claude_allow_outside_cwd() {
        let mut req = base_request();
        req.sandbox_options = claude_options(ClaudeSandbox {
            filesystem: FilesystemSandbox {
                allow: vec!["/home/other".into()],
                deny: vec![],
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::ClaudeFilesystemOutsideCwd {
                path: "/home/other".into(),
                cwd: "/repo".into(),
            })
        );
    }

    #[test]
    fn validation_rejects_claude_unsandboxed_with_fail_if_unavailable() {
        let mut req = base_request();
        req.sandbox_options = claude_options(ClaudeSandbox {
            allow_unsandboxed_commands: true,
            fail_if_unavailable: true,
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::ClaudeUnsandboxedWithFailUnavailable)
        );
    }

    #[test]
    fn validation_accepts_well_formed_claude_options() {
        let mut req = base_request();
        req.sandbox_options = claude_options(ClaudeSandbox {
            filesystem: FilesystemSandbox {
                allow: vec!["/repo/src".into(), "relative/dir".into()],
                deny: vec!["~/.ssh".into()],
                ..Default::default()
            },
            fail_if_unavailable: true,
            ..Default::default()
        });
        assert_eq!(validate_run_request(&req), Ok(()));
    }

    #[test]
    fn validation_rejects_claude_settings_permissions_bypass_mode() {
        let mut req = base_request();
        req.sandbox_options = claude_options(ClaudeSandbox {
            settings_permissions: serde_json::json!({"defaultMode": "bypassPermissions"}),
            ..Default::default()
        });
        assert!(matches!(
            validate_run_request(&req),
            Err(ValidationError::ClaudeSettingsPermissionsEscalation { .. })
        ));
    }

    #[test]
    fn validation_rejects_claude_settings_permissions_wildcard_allow() {
        for allow in [
            serde_json::json!(["*"]),
            serde_json::json!(["Bash"]),
            serde_json::json!(["Bash(*)"]),
            serde_json::json!(["Read(src/**)", "Bash(*)"]),
        ] {
            let mut req = base_request();
            req.sandbox_options = claude_options(ClaudeSandbox {
                settings_permissions: serde_json::json!({"allow": allow}),
                ..Default::default()
            });
            assert!(
                matches!(
                    validate_run_request(&req),
                    Err(ValidationError::ClaudeSettingsPermissionsEscalation { .. })
                ),
                "should reject allow={allow}"
            );
        }
    }

    #[test]
    fn validation_accepts_non_escalating_claude_settings_permissions() {
        let mut req = base_request();
        req.sandbox_options = claude_options(ClaudeSandbox {
            settings_permissions: serde_json::json!({
                "defaultMode": "acceptEdits",
                "allow": ["Read(src/**)", "Bash(git *)"],
                "deny": ["~/.ssh"]
            }),
            ..Default::default()
        });
        assert_eq!(validate_run_request(&req), Ok(()));
    }

    #[test]
    fn validation_rejects_opencode_patterns_without_fallback() {
        // Empty AND non-empty-without-"*" both lack a fallback: under
        // last-match-wins semantics an unmatched command resolves to nothing
        // (i.e. ambient default), so either shape is unusable.
        for patterns in [
            vec![],
            vec![("npm *".to_string(), Perm::Ask)],
            vec![
                ("git *".to_string(), Perm::Deny),
                ("npm *".to_string(), Perm::Allow),
            ],
        ] {
            let mut req = base_request();
            req.sandbox_options = opencode_options(OpenCodePerms {
                bash: BashPerms { patterns },
                unscoped_actions: Default::default(),
                ..Default::default()
            });
            assert_eq!(
                validate_run_request(&req),
                Err(ValidationError::OpenCodeMissingFallback),
                "pattern table without \"*\" must be rejected"
            );
        }
    }

    #[test]
    fn validation_accepts_opencode_options_once_applicable() {
        // ACP permission surface now wired (Task 2.0), so a well-formed
        // opencode table passes validation instead of being refused.
        let mut req = base_request();
        req.sandbox_options = opencode_options(OpenCodePerms {
            bash: BashPerms {
                patterns: vec![("npm *".into(), Perm::Ask), ("*".into(), Perm::Deny)],
            },
            unscoped_actions: [("webfetch".to_string(), Perm::Allow)]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        assert_eq!(validate_run_request(&req), Ok(()));
    }

    #[test]
    fn validation_rejects_opencode_unknown_perm_pattern() {
        // An empty pattern key can never match any command — an unusable
        // ("unknown") permission entry. Structural checks (fallback, usable
        // keys) surface before the not-yet-applicable refusal so users see
        // WHY their table was rejected.
        let mut req = base_request();
        req.sandbox_options = opencode_options(OpenCodePerms {
            bash: BashPerms {
                patterns: vec![("".into(), Perm::Allow), ("*".into(), Perm::Ask)],
            },
            unscoped_actions: Default::default(),
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::OpenCodeUnknownPerm { pattern: "".into() })
        );
    }

    #[test]
    fn permission_requested_round_trips() {
        let ev = AgentEvent::PermissionRequested {
            request_id: "r1".into(),
            kind: PermissionKind::Command {
                cmdline: "rm -rf dist".into(),
            },
            summary: "Run `rm -rf dist`".into(),
            choices: vec![
                PermissionChoice::Allow,
                PermissionChoice::AllowAlways { scope: Scope::Chat },
                PermissionChoice::Deny,
            ],
            actions: vec![
                AgentPermissionAction {
                    id: "reject".into(),
                    label: "Deny".into(),
                    behavior: PermissionBehavior::Deny,
                    pattern: None,
                },
                AgentPermissionAction {
                    id: "accept".into(),
                    label: "Allow".into(),
                    behavior: PermissionBehavior::Allow,
                    pattern: None,
                },
            ],
            provider: Some("opencode".into()),
            tool_call_id: None,
            expires_at: Some(1_700_000_000_000),
        };
        let json = serde_json::to_value(&ev).unwrap();
        let back: AgentEvent = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(ev, back);
        // Additive field: a wire without it still parses (no watchdog).
        let mut legacy = json.clone();
        legacy.as_object_mut().unwrap().remove("expiresAt");
        let back: AgentEvent = serde_json::from_value(legacy).unwrap();
        let mut without_deadline = ev;
        if let AgentEvent::PermissionRequested { expires_at, .. } = &mut without_deadline {
            *expires_at = None;
        }
        assert_eq!(back, without_deadline);
    }

    #[test]
    fn old_wire_without_permission_still_parses() {
        let json = r#"{"type":"error","message":"something failed"}"#;
        let parsed: Result<AgentEvent, _> = serde_json::from_str(json);
        assert!(parsed.is_ok());
    }

    #[test]
    fn done_reason_round_trips() {
        let ev = AgentEvent::Done {
            status: DoneStatus::Interrupted,
            result: None,
            error: Some("Run interrupted by engine restart".into()),
            session_id: None,
            reason: Some(DoneReason::EngineRestart),
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains(r#""reason":"engineRestart""#));
        let back: AgentEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
    }

    /// Done payloads WITHOUT a reason (every pre-field peer, journal, and
    /// snapshot) keep parsing, with `reason` defaulting to `None` — and
    /// `None` stays absent on serialization so the omitted case is
    /// byte-identical to the old wire.
    #[test]
    fn old_wire_without_done_reason_still_parses() {
        let json = concat!(
            r#"{"type":"done","status":"completed","result":null,"#,
            r#""error":null,"sessionId":"hs-1"}"#
        );
        let parsed: AgentEvent = serde_json::from_str(json).unwrap();
        let expected = AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("hs-1".into()),
            reason: None,
        };
        assert_eq!(parsed, expected);
        // None never serializes — the field only appears when set.
        let json = serde_json::to_string(&expected).unwrap();
        assert!(!json.contains("reason"));
    }

    #[test]
    fn validation_rejects_unsupported_reasoning_level() {
        assert_eq!(
            validate_reasoning(Some(ReasoningLevel::High), &[]),
            Err(ValidationError::ReasoningLevelUnsupported {
                requested: ReasoningLevel::High,
                supported: vec![],
            })
        );
    }

    #[test]
    fn validation_accepts_reasoning_level_in_agent_ladder() {
        assert_eq!(
            validate_reasoning(
                Some(ReasoningLevel::Medium),
                &[
                    ReasoningLevel::Low,
                    ReasoningLevel::Medium,
                    ReasoningLevel::High
                ]
            ),
            Ok(())
        );
        assert_eq!(validate_reasoning(None, &[]), Ok(()));
    }

    #[test]
    fn validation_rejects_opencode_patterns_without_wildcard_fallback() {
        let mut req = base_request();
        req.sandbox_options = opencode_options(OpenCodePerms {
            bash: BashPerms {
                patterns: vec![("git status".into(), Perm::Allow)],
            },
            unscoped_actions: Default::default(),
            ..Default::default()
        });
        assert_eq!(
            validate_run_request(&req),
            Err(ValidationError::OpenCodeMissingFallback)
        );
    }

    #[test]
    fn opencode_fallback_is_keyed_not_positional() {
        let perms = OpenCodePerms {
            bash: BashPerms {
                patterns: vec![("*".into(), Perm::Ask), ("git status".into(), Perm::Allow)],
            },
            unscoped_actions: Default::default(),
            ..Default::default()
        };
        assert_eq!(perms.bash_fallback(), Some(Perm::Ask));
    }

    #[test]
    fn codex_exclude_tmp() {
        let json =
            r#"{"sandboxWorkspaceWrite":{"excludeSlashTmp":true,"excludeTmpdirEnvVar":true}}"#;
        let v: CodexSandbox = serde_json::from_str(json).unwrap();
        assert!(v.sandbox_workspace_write.unwrap().exclude_slash_tmp);
        assert!(serde_json::from_str::<CodexSandbox>(r#"{"unknown":1}"#).is_err());
    }

    #[test]
    fn claude_allowed_tools() {
        let json = r#"{"allowedTools":["Read"],"disallowedTools":["Bash"],"additionalDirectories":["/tmp"],"settings":{"sandbox":{"enabled":true}}}"#;
        let v: ClaudeSandbox = serde_json::from_str(json).unwrap();
        assert_eq!(v.allowed_tools, vec!["Read"]);
        assert_eq!(v.additional_directories, vec!["/tmp"]);
    }

    #[test]
    fn opencode_external_directory() {
        let json = r#"{"bash":{"*":"ask"},"externalDirectory":"allow","read":"deny","edit":"ask"}"#;
        let v: OpenCodePerms = serde_json::from_str(json).unwrap();
        assert_eq!(v.external_directory, Some(Perm::Allow));
        assert_eq!(v.read, Some(Perm::Deny));
    }

    #[test]
    fn claude_sandbox_separates_read_and_write_lists() {
        let fs = FilesystemSandbox {
            allow_read: vec!["/repo/.env".into()],
            deny_write: vec!["/repo/.env".into()],
            ..Default::default()
        };
        assert!(fs.allow_read.contains(&"/repo/.env".to_string()));
        assert!(fs.deny_write.contains(&"/repo/.env".to_string()));
    }

    #[test]
    fn slash_command_source_and_scope_default_when_missing() {
        let command: SlashCommand =
            serde_json::from_str(r#"{"name":"compact"}"#).expect("old wire decodes");
        assert_eq!(command.source, CommandSource::Native);
        assert_eq!(command.scope, CommandScope::Global);
    }

    #[test]
    fn slash_command_source_and_scope_round_trip() {
        let command = SlashCommand {
            name: "review".into(),
            source: CommandSource::Skill,
            scope: CommandScope::Project,
            ..SlashCommand::default()
        };
        let json = serde_json::to_string(&command).unwrap();
        assert!(json.contains(r#""source":"skill""#), "{json}");
        assert!(json.contains(r#""scope":"project""#), "{json}");
        assert_eq!(
            serde_json::from_str::<SlashCommand>(&json).unwrap(),
            command
        );
    }
}
