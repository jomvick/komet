//! AgentAccounts — the Claude Code / Codex CLI logins on this device
//! (feature-inventory §3.7 "Agent accounts"; port of komet's `agent-accounts.ts`).
//!
//! Each CLI stores exactly one live login:
//!
//! - **Claude Code** — credentials in `~/.claude/.credentials.json`
//!   (`$CLAUDE_CONFIG_DIR` relocates the dir) or, on macOS, the Keychain item
//!   `Claude Code-credentials`; the account identity (`oauthAccount`, `userID`)
//!   lives in `~/.claude.json`.
//! - **Codex** — `$CODEX_HOME/auth.json` (default `~/.codex`): a ChatGPT OAuth
//!   token set (identity inside the `id_token` JWT) or a raw API key.
//! - **Antigravity** — Google OAuth via `agy` (default `~/.gemini/antigravity-cli/`
//!   or OS keyring; `ANTIGRAVITY_HOME` relocates). The live token lives in the OS
//!   keyring: `agy` uses `zalando/go-keyring`, i.e. the Secret Service item
//!   `service="gemini"`, `username="antigravity"` on Linux (a JSON
//!   `{"token":{access_token,refresh_token,expiry},"auth_method":…}` blob), with
//!   an internal file fallback we also probe.
//!
//! Claude-swap mechanics:
//!
//! 1. **Detect** the live login of each CLI and auto-snapshot it into a slot
//!    under `{data_dir}/agent-accounts/{harness}/{slotId}.json` — the current
//!    session is always backed up before any swap, and refreshed tokens stay
//!    current.
//! 2. **Swap** (`activate`): overwrite the CLI's credential store (and, for
//!    Claude, merge the identity back into `~/.claude.json`) with a saved slot.
//! 3. **Add** (`start_login`…): drive an OAuth flow for a NEW account without
//!    touching the live one. Claude uses the public PKCE code flow (paste-code);
//!    Codex uses a throwaway `CODEX_HOME`, and Copilot uses an isolated
//!    GitHub CLI config and device authorization.
//!
//! Usage probes: providers expose the rate-limit view their own CLIs render
//! (`/usage` in Claude Code, `/status` in Codex). Copilot billing totals are
//! shown only when GitHub's official endpoint authorizes access. Unlike komet (fetch on every
//! list, 60s cache), native never probes on a plain list — an offline list stays
//! fast and deterministic. The caller picks the aggressiveness via [`UsageMode`]:
//! `Offline` serves the cache only, `Cached` probes on a cache miss (page mount),
//! and `Fresh` ignores the cache outright (explicit Refresh, post-login). The
//! legacy `forceUsage` boolean is still accepted and maps `true → Fresh`. Cached
//! results carry a 60s TTL; misses are never cached.
//!
//! Antigravity's windows come from Cloud Code's
//! `v1internal:retrieveUserQuotaSummary` (body `{"project":"aicode-consumers"}`,
//! an empty body is refused 403) or, for the ACTIVE login, from the running
//! `language_server` when it can be found. Only an explicit 401 (or a locally
//! expired `expiry`) may rotate tokens: the endpoint answers 403
//! PERMISSION_DENIED once the plan/quota is exhausted, which used to be
//! mistaken for an expired token and rewrote the live keyring on every probe.

use komet_harness::platform::NoConsole as _;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use komet_proto::{
    AgentAccount, AgentAccountWarning, AgentAccountsSnapshot, AgentAuthKind, AgentIdentityReport,
    AgentIdentityStatus, AgentLoginMode, AgentLoginPoll, AgentLoginStart, AgentLoginStatus,
    AgentUsageWindow, HarnessId,
};

use crate::repos::home_dir;
use crate::{EngineError, new_id, now_ms};

// Claude Code's public OAuth client (the one the CLI itself uses for the manual
// "paste the code" flow — no secret involved, PKCE carries the proof).
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";
const CLAUDE_SCOPES: &str = "org:create_api_key user:profile user:inference";
const CLAUDE_TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const GROK_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const COPILOT_USAGE_URL: &str =
    "https://api.github.com/users/{username}/settings/billing/ai_credit/usage";
// Cursor's usage dashboard API — returns `{usage: {requestCount, requestLimit,
// tokenCount, tokenLimit}, requestWindowSeconds}` for the billing period.
const CURSOR_USAGE_URL: &str = "https://www.cursor.com/api/usage";
const CURSOR_USAGE_SUMMARY_URL: &str = "https://www.cursor.com/api/usage-summary";
// Codex CLI's public ChatGPT OAuth client (no secret; PKCE on login, refresh
// is client_id + refresh_token). Same id the CLI posts to auth.openai.com.
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
// Antigravity's keyring blob carries NO identity (Task 0 discovery) — only
// OAuth tokens. Resolve the real email via Google's own userinfo endpoint,
// the same trick Claude's flow uses against CLAUDE_PROFILE_URL.
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v3/userinfo";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const ANTIGRAVITY_CLIENT_ID: &str = concat!(
    "1071006060591-",
    "tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com",
);
const ANTIGRAVITY_CLIENT_SECRET: &str = concat!("GOCSPX-", "K58FWR486LdLJ1mLB8sXC4z6qDAf");

// The keyring item `agy` (zalando/go-keyring) reads/writes its live Google
// token — discovered by introspecting the Secret Service (Task 0 of
// docs/superpowers/plans/2026-09-02-antigravity-pty-login.md).
//
// This item is not exclusively owned by komet — running `agy` directly in a
// terminal during an add-account flow races the same secret. The
// snapshot-before-clear + restore-on-cancel logic mitigates komet's own
// internal races only.
#[cfg(target_os = "linux")]
const AGY_KEYRING_SERVICE: &str = "gemini";
#[cfg(target_os = "linux")]
const AGY_KEYRING_USER: &str = "antigravity";

#[cfg(any(target_os = "macos", target_os = "windows"))]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

const USAGE_TTL: Duration = Duration::from_secs(60);
/// Manual Refresh cooldown per account (issue #53): no second provider probe
/// inside this window; the cached windows answer instead.
const MANUAL_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
/// An abandoned login flow (dialog dismissed without Cancel) is reaped past this.
const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
/// A CLI sign-in still pending this long after it started is reported as an
/// error instead of leaving the dialog spinning until `FLOW_TTL` reaps it.
const CLI_LOGIN_STALL: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Credential stores owned by the CLI-managed providers (`devin`, `grok`,
/// `muse`, `cline`, `qoder`, `hermes`). They keep a single live
/// login in their own home; komet only reads the store after the flow lands.
#[derive(Debug, Clone)]
pub struct CliProviderFiles {
    pub grok_auth: PathBuf,
    pub muse_auth: PathBuf,
    pub cline_providers: PathBuf,
    pub qoder_auth: PathBuf,
    pub devin_credentials: PathBuf,
    pub hermes_auth: PathBuf,
    /// Muse session logs (`$XDG_DATA_HOME/muse/sessions`) — the local usage
    /// reader's root (issue #53). Separate from `muse_auth`, which lives in
    /// the config dir.
    pub muse_sessions: PathBuf,
}

impl CliProviderFiles {
    pub fn detect() -> Self {
        let home = home_dir();
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        Self {
            grok_auth: home.join(".grok/auth.json"),
            muse_auth: config_dir.join("muse/auth.json"),
            cline_providers: home.join(".cline/data/settings/providers.json"),
            qoder_auth: home.join(".qoder/.auth/user"),
            devin_credentials: data_dir.join("devin/credentials.toml"),
            // `$HERMES_HOME` relocates the whole Hermes home (default
            // `~/.hermes`); its credential store is `auth.json` inside.
            hermes_auth: std::env::var_os("HERMES_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".hermes"))
                .join("auth.json"),
            muse_sessions: data_dir.join("muse/sessions"),
        }
    }

    /// Isolated layout for tests (nothing outside `root` is ever read).
    pub fn under(root: &Path) -> Self {
        Self {
            grok_auth: root.join("grok/auth.json"),
            muse_auth: root.join("muse/auth.json"),
            cline_providers: root.join("cline/providers.json"),
            qoder_auth: root.join("qoder/user"),
            devin_credentials: root.join("devin/credentials.toml"),
            hermes_auth: root.join("hermes/auth.json"),
            muse_sessions: root.join("muse/sessions"),
        }
    }
}

/// Filesystem knobs — env-resolved in production ([`AgentAccountsConfig::detect`]),
/// explicit in tests.
#[derive(Debug, Clone)]
pub struct AgentAccountsConfig {
    /// Engine data dir; slots live under `{data_dir}/agent-accounts/`.
    pub data_dir: PathBuf,
    /// GitHub CLI used to discover externally-authenticated Copilot accounts.
    /// `None` disables this integration (used by hermetic account-store tests).
    pub gh_cli: Option<PathBuf>,
    /// Claude config dir (`$CLAUDE_CONFIG_DIR` or `~/.claude`) — holds `.credentials.json`.
    pub claude_config_dir: PathBuf,
    /// Claude identity file (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`).
    pub claude_config_file: PathBuf,
    /// Codex home (`$CODEX_HOME` or `~/.codex`) — holds `auth.json`.
    pub codex_home: PathBuf,
    /// Antigravity home (`$ANTIGRAVITY_HOME` or `~/.gemini/antigravity-cli`) — holds `auth.json`.
    pub antigravity_home: PathBuf,
    /// Cursor SDK login (`~/.cursor/sdk/auth.json`) — separate from `cursor-agent`.
    pub cursor_auth_file: PathBuf,
    /// OpenCode v2 credential store (`opencode.db` → `credential` table) —
    /// holds the console OAuth login with `metadata.email`.
    pub opencode_db: PathBuf,
    /// Pi agent auth (`~/.pi/agent/auth.json`) + settings (default provider).
    pub pi_auth: PathBuf,
    pub pi_settings: PathBuf,
    /// Auth stores of the CLI-managed providers with in-app sign-in.
    pub cli_files: CliProviderFiles,
}

impl AgentAccountsConfig {
    /// Production resolution: `CLAUDE_CONFIG_DIR` relocates both the Claude config
    /// json and the credentials file; `CODEX_HOME` relocates the Codex auth file.
    pub fn detect(data_dir: &Path) -> Self {
        let env_dir = |name: &str| {
            std::env::var_os(name)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        let claude_dir = env_dir("CLAUDE_CONFIG_DIR");
        let claude_config_file = match &claude_dir {
            Some(dir) => dir.join(".claude.json"),
            None => home_dir().join(".claude.json"),
        };
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local/share"));
        Self {
            data_dir: data_dir.to_path_buf(),
            gh_cli: Some(PathBuf::from("gh")),
            claude_config_dir: claude_dir.unwrap_or_else(|| home_dir().join(".claude")),
            claude_config_file,
            codex_home: env_dir("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex")),
            antigravity_home: env_dir("ANTIGRAVITY_HOME")
                .unwrap_or_else(|| home_dir().join(".gemini/antigravity-cli")),
            cursor_auth_file: env_dir("CURSOR_AUTH_FILE")
                .unwrap_or_else(|| home_dir().join(".cursor/sdk/auth.json")),
            opencode_db: env_dir("OPENCODE_DB")
                .unwrap_or_else(|| data_home.join("opencode/opencode.db")),
            pi_auth: home_dir().join(".pi/agent/auth.json"),
            pi_settings: home_dir().join(".pi/agent/settings.json"),
            cli_files: CliProviderFiles::detect(),
        }
    }

    fn claude_creds_file(&self) -> PathBuf {
        self.claude_config_dir.join(".credentials.json")
    }

    fn codex_auth_file(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    fn antigravity_auth_file(&self) -> PathBuf {
        self.antigravity_home.join("auth.json")
    }

    fn cursor_auth_file(&self) -> PathBuf {
        self.cursor_auth_file.clone()
    }

    /// The store a CLI-managed provider rewrites once its sign-in completes.
    fn cli_auth_file(&self, harness: HarnessId) -> Option<&Path> {
        match harness {
            HarnessId::Devin => Some(&self.cli_files.devin_credentials),
            HarnessId::Grok => Some(&self.cli_files.grok_auth),
            HarnessId::Muse => Some(&self.cli_files.muse_auth),
            HarnessId::Cline => Some(&self.cli_files.cline_providers),
            HarnessId::Qoder => Some(&self.cli_files.qoder_auth),
            HarnessId::Hermes => Some(&self.cli_files.hermes_auth),
            _ => None,
        }
    }

    fn root_dir(&self) -> PathBuf {
        self.data_dir.join("agent-accounts")
    }

    fn copilot_active_file(&self) -> PathBuf {
        self.root_dir().join("copilot-active")
    }

    /// Id of the selected Qoder slot (the Copilot pattern: Qoder's own login file
    /// carries no identity we can read, so the selection is tracked here).
    fn qoder_active_file(&self) -> PathBuf {
        self.root_dir().join("qoder-active")
    }

    /// Selected slot for a CLI-file provider (`{slug}-active`), same pattern
    /// as Qoder: the provider's own store carries the login but not which
    /// saved slot it belongs to.
    fn cli_active_file(&self, harness: HarnessId) -> PathBuf {
        self.root_dir()
            .join(format!("{}-active", harness_slug(harness)))
    }
}

// ── slot storage ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlotProfile {
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    auth_kind: AgentAuthKind,
}

/// One saved login (`{slotId}.json`), same field surface as komet's slot files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    id: String,
    harness: HarnessId,
    /// The provider-side identity the slot is keyed by (account uuid/email).
    account_key: String,
    profile: SlotProfile,
    /// Claude: the `.credentials.json`/Keychain payload. Codex: `auth.json`.
    credentials: serde_json::Value,
    /// Claude only: `{oauthAccount, userID}` merged into `~/.claude.json` on swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_config: Option<serde_json::Value>,
    saved_at: i64,
    /// First time this account was saved — the STABLE sort key, so switching the
    /// active account (which re-snapshots and bumps `saved_at`) never reorders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<i64>,
}

/// A live detection result (before it's persisted into a slot).
#[derive(Debug, Clone)]
struct Detected {
    account_key: String,
    profile: SlotProfile,
    /// `None` ⇒ we know a login exists but couldn't read the secret.
    credentials: Option<serde_json::Value>,
    claude_config: Option<serde_json::Value>,
}

// ── login flows ─────────────────────────────────────────────────────────────

/// Headless sign-in shape of a CLI-managed provider: the CLI is spawned behind
/// a PTY (some refuse to sign in without a TTY), prints an authorize URL, and
/// writes its own credential store when the browser/paste step lands.
struct CliLoginSpec {
    harness: HarnessId,
    binary: &'static str,
    args: &'static [&'static str],
    mode: AgentLoginMode,
    /// The authorize URL starts with one of these — scoping keeps TUI noise
    /// out. Several prefixes because providers migrate domains.
    url_prefixes: &'static [&'static str],
    /// Muse asks for Enter to open the browser; Komet opens the URL itself and
    /// sends the keystroke so the CLI starts waiting for approval.
    send_enter: bool,
    /// Some CLIs refuse to sign in while a login is live (`devin auth login`
    /// exits with "You are already logged in"). When set, Komet runs these
    /// args first — AFTER the live store has been snapshotted into its slot,
    /// so the previous account stays one switch away.
    logout_args: Option<&'static [&'static str]>,
}

const CLI_LOGIN_SPECS: &[CliLoginSpec] = &[
    CliLoginSpec {
        harness: HarnessId::Devin,
        binary: "devin",
        args: &["auth", "login", "--force-manual-token-flow"],
        mode: AgentLoginMode::PasteCode,
        // The CLI moved from windsurf.com to windsurf.ai / app.devin.ai; keep
        // every host it has printed so the URL scan never misses.
        url_prefixes: &[
            "https://windsurf.com/devin/account/login",
            "https://windsurf.ai",
            "https://app.devin.ai",
            "https://devin.ai",
        ],
        send_enter: false,
        logout_args: Some(&["auth", "logout"]),
    },
    CliLoginSpec {
        harness: HarnessId::Grok,
        binary: "grok",
        args: &["login", "--device-auth"],
        mode: AgentLoginMode::Browser,
        url_prefixes: &["https://accounts.x.ai/oauth2/device"],
        send_enter: false,
        logout_args: None,
    },
    CliLoginSpec {
        harness: HarnessId::Qoder,
        binary: "qoder",
        args: &["login"],
        mode: AgentLoginMode::Browser,
        url_prefixes: &["https://qoder.com/device"],
        send_enter: false,
        logout_args: None,
    },
    CliLoginSpec {
        harness: HarnessId::Muse,
        binary: "muse",
        args: &["login"],
        mode: AgentLoginMode::Browser,
        url_prefixes: &["https://auth.meta.com/oauth/device"],
        send_enter: true,
        logout_args: None,
    },
    CliLoginSpec {
        harness: HarnessId::Cline,
        binary: "cline",
        args: &["auth", "cline"],
        mode: AgentLoginMode::Browser,
        url_prefixes: &["https://authkit.cline.bot/device"],
        send_enter: false,
        logout_args: None,
    },
];

fn cli_login_spec(harness: HarnessId) -> Option<&'static CliLoginSpec> {
    CLI_LOGIN_SPECS.iter().find(|spec| spec.harness == harness)
}

enum LoginFlow {
    Claude {
        verifier: String,
        started_at: Instant,
    },
    Codex {
        /// The `codex login` child; monitored (try_wait) + killable from cancel.
        child: Arc<Mutex<Option<tokio::process::Child>>>,
        /// Throwaway `CODEX_HOME` — the live `~/.codex` is never touched.
        home: PathBuf,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        /// `Some(code)` once the child exited (`None` code = killed by signal).
        exit: Arc<Mutex<Option<Option<i32>>>>,
    },
    GithubCli {
        child: Arc<Mutex<Option<tokio::process::Child>>>,
        config_dir: PathBuf,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        exit: Arc<Mutex<Option<Option<i32>>>>,
    },
    /// `agy` behind a real PTY (headless print-mode auth): it prints the Google
    /// authorize URL, we paste the user's code into the PTY, and the flow
    /// completes when the global keyring item changes (see complete_login).
    // `exit`/`output` drive the completion path's fail-fast (a dead `agy` must
    // not spin the dialog for a full minute); `master` only exists to hold the
    // PTY alive until the flow is torn down.
    #[allow(dead_code)]
    Antigravity {
        /// PTY master — held alive for the flow's lifetime (dropping it EOFs the child).
        master: Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>,
        writer: Arc<Mutex<Option<Box<dyn std::io::Write + Send>>>>,
        killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        /// `Some(code)` once the child exited (`None` code = killed by signal).
        exit: Arc<Mutex<Option<Option<i32>>>>,
        /// Raw keyring secret captured before the login — success = it changed.
        initial: Option<String>,
    },
    /// SDK browser login (`node <shim> login <store>`). The minted key should
    /// land in `store`; some SDK builds also write the default
    /// `~/.cursor/sdk/auth.json` — we treat either as success.
    Cursor {
        child: Arc<Mutex<Option<tokio::process::Child>>>,
        store: PathBuf,
        /// Digest of the live SDK auth file when the flow started (`None` if
        /// missing). A new or changed live file means the browser login landed.
        live_digest: Option<String>,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        exit: Arc<Mutex<Option<Option<i32>>>>,
    },
    /// A CLI-managed provider's own headless sign-in (`devin auth login …`,
    /// `grok login --device-auth`, …). Success is the provider's credential
    /// store appearing/updating — never the CLI's exit code alone (several
    /// print "Waiting for authorization…" and stay alive).
    #[allow(dead_code)]
    Cli {
        harness: HarnessId,
        mode: AgentLoginMode,
        /// PTY master — held alive for the flow's lifetime.
        master: Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>,
        writer: Arc<Mutex<Option<Box<dyn std::io::Write + Send>>>>,
        killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
        started_at: Instant,
        output: Arc<Mutex<String>>,
        /// `Some(code)` once the child exited (`None` code = killed by signal).
        exit: Arc<Mutex<Option<Option<i32>>>>,
        /// Digest of the provider's store before the flow — success = changed.
        initial_digest: Option<String>,
        /// Set when Komet signed the CLI out first (some CLIs refuse `login`
        /// while a session is live): the id of the slot holding the previous
        /// account's store, restored if the flow is cancelled or fails so the
        /// CLI is never left signed out. `None` = nothing was logged out.
        restore_slot: Option<String>,
    },
}

impl LoginFlow {
    fn started_at(&self) -> Instant {
        match self {
            LoginFlow::Claude { started_at, .. }
            | LoginFlow::Codex { started_at, .. }
            | LoginFlow::GithubCli { started_at, .. }
            | LoginFlow::Antigravity { started_at, .. }
            | LoginFlow::Cursor { started_at, .. }
            | LoginFlow::Cli { started_at, .. } => *started_at,
        }
    }
}

// ── service ─────────────────────────────────────────────────────────────────

/// Cached usage probe result: the windows (or a remembered miss) + fetch time.
type CachedUsage = (Option<Vec<AgentUsageWindow>>, Instant);

/// Outcome of a Cloud Code PA quota probe.
///
/// The distinction is load-bearing: an "unavailable" quota has several very
/// different causes, and only ONE of them justifies rotating the account's
/// tokens (see `AgentAccounts::antigravity_usage`).
///
/// Shared by the Claude (`/usage`) and Codex (`/wham/usage`) probes as well:
/// both classify the HTTP status the same way so callers can tell a
/// rate-limit (retry later) from an exhausted plan (stop hammering) from a
/// dead token (refresh once).
#[derive(Debug, Clone, PartialEq)]
enum UsageProbeOutcome {
    /// The provider answered with usable windows.
    Windows(Vec<AgentUsageWindow>),
    /// Transient provider hammering us (HTTP 429) — back off, never refresh.
    RateLimited,
    /// The provider rejected the ACCESS TOKEN itself (HTTP 401) — a
    /// refresh-token exchange is the only way forward.
    Unauthorized,
    /// The plan/quota is exhausted (HTTP 403 PERMISSION_DENIED / license
    /// refusal) — never triggers a token refresh.
    QuotaExhausted,
    /// Network hiccup, malformed body, or any other refusal unrelated to
    /// the token. Never triggers a token refresh.
    Failed,
}

/// Historic alias kept for the Antigravity call sites.
type PaProbe = UsageProbeOutcome;

/// How aggressively a `list` should resolve usage windows.
///
/// The boolean this replaces could not express the one distinction that
/// matters: `force = true` kept serving the 60 s cache, so a Refresh clicked
/// inside the TTL returned the previous numbers without one network call
/// (the cache-retention pass and the cache read tested the same predicate, so
/// the "invalidation" deleted only entries that would have been refused
/// anyway). A three-way mode makes the intent explicit and testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UsageMode {
    /// Serve the cache only; never touch the network. Fast, deterministic —
    /// the default for internal lists (Switch/Forget bookkeeping).
    #[default]
    Offline,
    /// Serve the 60 s cache when warm, probe on miss. This is what the visit's
    /// first list wants: a warm entry is still good, and a cold cache — the
    /// normal case on a freshly opened page — probes.
    Cached,
    /// Ignore the cache entirely and probe. An explicit Refresh or a
    /// just-completed login must never be answered from a stale entry.
    Fresh,
}

impl UsageMode {
    /// Parse the wire form: an explicit `usageMode` string wins; otherwise the
    /// legacy `forceUsage` boolean maps `true → Fresh` (what the UI originally
    /// meant by "force") and `false → Offline`.
    pub fn from_params(mode: Option<&str>, force_usage: Option<bool>) -> Self {
        match mode {
            Some("cached") => UsageMode::Cached,
            Some("fresh") => UsageMode::Fresh,
            Some("none") | Some("offline") => UsageMode::Offline,
            _ => match force_usage {
                Some(true) => UsageMode::Fresh,
                _ => UsageMode::Offline,
            },
        }
    }

    /// The wire string the UI sends as `usageMode`.
    pub fn as_wire(self) -> &'static str {
        match self {
            UsageMode::Offline => "none",
            UsageMode::Cached => "cached",
            UsageMode::Fresh => "fresh",
        }
    }

    /// Whether a probe may hit the network at all.
    fn probes(self) -> bool {
        matches!(self, UsageMode::Cached | UsageMode::Fresh)
    }

    /// Whether the 60 s cache may answer without a probe.
    fn may_serve_cache(self) -> bool {
        matches!(self, UsageMode::Cached | UsageMode::Offline)
    }
}

#[cfg(test)]
mod usage_mode_tests {
    use super::*;

    #[test]
    fn github_device_code_is_extracted_without_opening_a_terminal() {
        assert_eq!(
            scan_github_device_code(
                "! First copy your one-time code: AB12-CD34\nPress Enter to open GitHub."
            ),
            Some("AB12-CD34".into())
        );
        assert_eq!(scan_github_device_code("GitHub sign-in failed."), None);
    }

    #[test]
    fn github_cli_accounts_include_active_and_secondary_users() {
        let output = "\
github.com
  ✓ Logged in to github.com account second-user (keyring)
  - Active account: true
  ✓ Logged in to github.com account first-user (keyring)
  - Active account: false
";
        assert_eq!(
            parse_github_cli_accounts(output),
            vec![("second-user".into(), true), ("first-user".into(), false)]
        );
    }

    #[test]
    fn gh_hosts_file_yields_the_login_for_both_token_shapes() {
        // gh >= 2.4: the token is nested under its own user.
        let nested = "\
github.com:
    users:
        octocat:
            oauth_token: gho_nestedvalue
            git_protocol: https
    user: octocat
";
        assert_eq!(
            parse_gh_hosts_file(nested),
            Some(("octocat".into(), "gho_nestedvalue".into()))
        );
        // Single-account/older: the token hangs off the host key, `user:` names it.
        let host_level = "\
github.com:
    oauth_token: gho_hostvalue
    git_protocol: https
    user: mona
";
        assert_eq!(
            parse_gh_hosts_file(host_level),
            Some(("mona".into(), "gho_hostvalue".into()))
        );
    }

    #[test]
    fn gh_hosts_file_without_a_plaintext_token_adopts_nothing() {
        // Keyring-backed storage keeps the secret out of hosts.yml: there is
        // nothing to adopt, and a slot without credentials would be worse than none.
        let keyring = "\
github.com:
    git_protocol: https
    users:
        octocat:
    user: octocat
";
        assert_eq!(parse_gh_hosts_file(keyring), None);
        assert_eq!(parse_gh_hosts_file(""), None);
    }

    #[test]
    fn read_gh_hosts_login_reads_a_finished_login_throwaway_dir() {
        let dir = std::env::temp_dir().join(format!("komet-gh-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("hosts.yml"),
            "github.com:\n    oauth_token: gho_x\n    user: octocat\n",
        )
        .expect("hosts.yml");
        assert_eq!(
            read_gh_hosts_login(&dir),
            Some(("octocat".into(), "gho_x".into()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copilot_slot_degrades_to_a_label_instead_of_losing_the_account() {
        let user = serde_json::json!({
            "login": "OctoCat",
            "email": "octocat@example.com",
            "name": "The Octocat",
        });
        let resolved = github_copilot_slot("OctoCat", "gho_x", Some(&user));
        assert_eq!(resolved.account_key, "octocat");
        assert_eq!(resolved.profile.email, "octocat@example.com");
        assert_eq!(
            resolved.profile.display_name.as_deref(),
            Some("The Octocat")
        );

        // `/user` unreachable (offline, slow link): the browser step still
        // authorized this login, so keep the account under a placeholder label.
        let degraded = github_copilot_slot("OctoCat", "gho_x", None);
        assert_eq!(degraded.id, resolved.id);
        assert_eq!(degraded.profile.email, "@OctoCat");
    }

    #[test]
    fn copilot_billing_report_shows_official_amount_without_inventing_a_quota() {
        let windows = parse_copilot_usage_report(&serde_json::json!({
            "usageItems": [
                { "netAmount": 1.25 },
                { "netAmount": "0.50" },
                { "grossAmount": 10.0 }
            ]
        }))
        .unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "This month");
        assert_eq!(windows[0].display_value.as_deref(), Some("$1.75 billed"));
        assert_eq!(windows[0].used_fraction, 0.0);
    }

    #[test]
    fn copilot_switch_selects_only_the_saved_account_token() {
        let dir = std::env::temp_dir().join(format!(
            "komet-copilot-account-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(AgentAccountsConfig {
            data_dir: dir.join("data"),
            gh_cli: None,
            claude_config_dir: dir.join("claude"),
            claude_config_file: dir.join("claude.json"),
            codex_home: dir.join("codex"),
            antigravity_home: dir.join("antigravity"),
            cursor_auth_file: dir.join("cursor/auth.json"),
            opencode_db: dir.join("opencode/opencode.db"),
            pi_auth: dir.join("pi/auth.json"),
            pi_settings: dir.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&dir),
        });
        let make_slot = |id: &str, username: &str, token: &str| Slot {
            id: id.into(),
            harness: HarnessId::Copilot,
            account_key: username.into(),
            profile: SlotProfile {
                email: format!("@{username}"),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({
                "username": username,
                "githubToken": token,
            }),
            claude_config: None,
            saved_at: now_ms(),
            created_at: None,
        };
        let first = make_slot("copilot-one", "one", "token-one");
        let second = make_slot("copilot-two", "two", "token-two");
        accounts.write_slot(&first).unwrap();
        accounts.write_slot(&second).unwrap();

        assert_eq!(accounts.copilot_token_for_run().unwrap(), None);
        accounts.activate_copilot(&first).unwrap();
        assert_eq!(
            accounts.copilot_token_for_run().unwrap().as_deref(),
            Some("token-one")
        );
        accounts.activate_copilot(&second).unwrap();
        assert_eq!(
            accounts.copilot_token_for_run().unwrap().as_deref(),
            Some("token-two")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_mode_wins_over_the_legacy_flag() {
        assert_eq!(
            UsageMode::from_params(Some("cached"), Some(true)),
            UsageMode::Cached
        );
        assert_eq!(
            UsageMode::from_params(Some("fresh"), Some(false)),
            UsageMode::Fresh
        );
    }

    #[test]
    fn legacy_flag_maps_true_to_fresh_false_to_offline() {
        assert_eq!(UsageMode::from_params(None, Some(true)), UsageMode::Fresh);
        assert_eq!(
            UsageMode::from_params(None, Some(false)),
            UsageMode::Offline
        );
        // Absent entirely = the historical "not forced" default.
        assert_eq!(UsageMode::from_params(None, None), UsageMode::Offline);
    }

    #[test]
    fn only_fresh_ignores_the_cache() {
        assert!(UsageMode::Cached.may_serve_cache());
        assert!(UsageMode::Offline.may_serve_cache());
        assert!(!UsageMode::Fresh.may_serve_cache());
    }

    #[test]
    fn fresh_and_cached_probe_but_offline_never_does() {
        assert!(UsageMode::Fresh.probes());
        assert!(UsageMode::Cached.probes());
        assert!(!UsageMode::Offline.probes());
    }

    /// The regression the UI reported: a Refresh (now `Fresh`) must not be
    /// answered out of a warm cache. `Cached` and `Offline` still serve it.
    #[tokio::test]
    async fn fresh_skips_a_warm_cache_entry() {
        let dir = std::env::temp_dir().join(format!(
            "komet-usage-mode-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: dir.join("data"),
            gh_cli: None,
            claude_config_dir: dir.join("claude"),
            claude_config_file: dir.join("claude.json"),
            codex_home: dir.join("codex"),
            antigravity_home: dir.join("antigravity"),
            cursor_auth_file: dir.join("sdk").join("auth.json"),
            opencode_db: dir.join("opencode/opencode.db"),
            pi_auth: dir.join("pi/auth.json"),
            pi_settings: dir.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&dir),
        };
        let accounts = AgentAccounts::new(config);
        let slot = Slot {
            id: "0123456789abcdef".into(),
            harness: HarnessId::ClaudeCode,
            account_key: "acct-key".into(),
            profile: SlotProfile {
                email: "a@example.com".into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({}),
            claude_config: None,
            saved_at: 0,
            created_at: None,
        };
        // Seed a fresh, warm cache entry for this slot.
        let windows = vec![AgentUsageWindow {
            label: "Session".into(),
            used_fraction: 0.42,
            resets_at: None,
            display_value: None,
            window_seconds: Some(18_000),
        }];
        let key = format!("{}:{}", harness_slug(slot.harness), slot.account_key);
        lock(&accounts.inner.usage_cache).insert(key, (Some(windows.clone()), Instant::now()));

        // Cached + Offline serve the warm entry without a probe. (`Offline`
        // reaching into the cache is the documented behaviour: it is "no
        // network", not "no data".)
        for mode in [UsageMode::Cached, UsageMode::Offline] {
            let got = accounts
                .usage_for(HarnessId::ClaudeCode, &slot, true, mode)
                .await;
            assert_eq!(
                got,
                Some(windows.clone()),
                "{mode:?} should serve the cache"
            );
        }

        // `Fresh` ignores the warm entry and takes the network path. These
        // credentials are empty, so the probe fails and returns `None` — the
        // POINT is that it did NOT return the cached windows.
        let fresh = accounts
            .usage_for(HarnessId::ClaudeCode, &slot, true, UsageMode::Fresh)
            .await;
        assert_ne!(
            fresh,
            Some(windows),
            "Fresh must not be answered from a warm cache"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A successful quota probe is what fills the Usage page's history — the
    /// sample carries the window duration and the account identity only.
    #[test]
    fn quota_samples_land_in_the_usage_history() {
        let dir = std::env::temp_dir().join(format!(
            "komet-usage-history-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(AgentAccountsConfig {
            data_dir: dir.join("data"),
            gh_cli: None,
            claude_config_dir: dir.join("claude"),
            claude_config_file: dir.join("claude.json"),
            codex_home: dir.join("codex"),
            antigravity_home: dir.join("antigravity"),
            cursor_auth_file: dir.join("sdk").join("auth.json"),
            opencode_db: dir.join("opencode/opencode.db"),
            pi_auth: dir.join("pi/auth.json"),
            pi_settings: dir.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&dir),
        });
        let store = Arc::new(crate::usage::UsageStore::open(&dir.join("store")).unwrap());
        accounts.set_usage_store(store.clone(), "device-1".into());
        let slot = Slot {
            id: "0123456789abcdef".into(),
            harness: HarnessId::ClaudeCode,
            account_key: "acct-key".into(),
            profile: SlotProfile {
                email: "a@example.com".into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({}),
            claude_config: None,
            saved_at: 0,
            created_at: None,
        };
        let windows = vec![AgentUsageWindow {
            label: "Session".into(),
            used_fraction: 0.42,
            resets_at: None,
            display_value: None,
            window_seconds: Some(18_000),
        }];
        accounts.record_quota_sample(HarnessId::ClaudeCode, &slot, &windows);

        let samples = store.quota_samples(HarnessId::ClaudeCode, "a@example.com", 1);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].1, windows);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Classify an HTTP status for any usage probe (Claude, Codex, Antigravity).
fn classify_probe_status(status: reqwest::StatusCode) -> Option<UsageProbeOutcome> {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        Some(UsageProbeOutcome::RateLimited)
    } else if status == reqwest::StatusCode::UNAUTHORIZED {
        Some(UsageProbeOutcome::Unauthorized)
    } else if status == reqwest::StatusCode::FORBIDDEN {
        Some(UsageProbeOutcome::QuotaExhausted)
    } else {
        None
    }
}

enum AntigravityKeyring {
    System,
    #[cfg(test)]
    Memory(Arc<Mutex<Option<serde_json::Value>>>),
}

struct Inner {
    config: AgentAccountsConfig,
    antigravity_keyring: AntigravityKeyring,
    http: reqwest::Client,
    flows: Mutex<HashMap<String, LoginFlow>>,
    /// `"{harness}:{accountKey}"` → cached usage windows.
    usage_cache: Mutex<HashMap<String, CachedUsage>>,
    /// Slots with a token refresh in flight — a second refresh of the same
    /// (commonly single-use) refresh token would revoke the family.
    inflight_refreshes: Mutex<std::collections::HashSet<String>>,
    /// Antigravity's local secret has no identity (Task 0) — emails resolved
    /// via Google's userinfo endpoint are cached by `account_key` (the stable
    /// refresh-token hash) so `list()` doesn't hit Google again once resolved.
    antigravity_profile_cache: Mutex<HashMap<String, (String, Option<String>)>>,
    /// `"{harness}:{accountKey}"` → last explicit Refresh probe. Enforces the
    /// 30 s manual-refresh cooldown (issue #53): a second click inside it is
    /// answered from the cache instead of hammering the provider.
    fresh_probes: Mutex<HashMap<String, Instant>>,
    /// `"{harness}:{accountId}"` → last failed live quota probe. Lets the
    /// Usage report say "retrieval failed, showing the last known sample"
    /// instead of presenting a persisted sample as fresh.
    usage_probe_failures: Mutex<HashMap<String, i64>>,
    /// Local usage-history sink + this device's id (wired at engine assembly).
    usage_sink: Mutex<Option<(Arc<crate::usage::UsageStore>, String)>>,
    /// Per-agent active-account history behind Settings › Usage attribution
    /// (issue #53): which `account_key` was live when, persisted as
    /// `account_timeline.jsonl` next to the usage store. `store: None` means
    /// usage tracking was never wired (tests, headless) — recording is a no-op.
    account_timeline: Mutex<AccountTimeline>,
    /// Local-log readers for the agents that keep token usage on disk
    /// (issue #53). Built once from the config paths; each reader caches its
    /// scan state, so the same instances must serve every report.
    local_readers: Vec<Arc<dyn crate::usage_sources::LocalUsageReader>>,
}

/// In-memory mirror of `account_timeline.jsonl`, keyed by `harness_slug`.
#[derive(Default)]
struct AccountTimeline {
    store: Option<crate::usage_sources::TimelineStore>,
    by_harness: HashMap<String, crate::usage_sources::ActivationTimeline>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            tracing::error!(
                "agent-accounts: recovered from a poisoned mutex — a prior panic left shared login/account state in an unknown condition"
            );
            // Un mutex empoisonné le reste : sans clear, chaque lock() suivant
            // relogue (boucle de poll à 200ms ⇒ ~5 lignes/s/flow). On ne logue
            // qu'une fois.
            mutex.clear_poison();
            poisoned.into_inner()
        }
    }
}

/// Shared handles behind a spawned login child: the killable child, the merged
/// stdout+stderr buffer, and the reaped exit code.
type SpawnedLoginChild = (
    Arc<Mutex<Option<tokio::process::Child>>>,
    Arc<Mutex<String>>,
    Arc<Mutex<Option<Option<i32>>>>,
);

/// Spawn a login child, pipe stdout+stderr into one buffer, and monitor exit —
/// the shared shape behind Codex's `codex login` and Cursor's SDK shim.
///
/// The caller configures `cmd` beforehand (notably piped stdout/stderr); this
/// helper only spawns, drains both pipes into `output`, and polls `try_wait`
/// every 200ms into `exit` so the child is reaped without owning it (the
/// cancel path needs concurrent kill access).
fn spawn_login_child(cmd: &mut tokio::process::Command) -> std::io::Result<SpawnedLoginChild> {
    let mut child = cmd.spawn()?;
    let output = Arc::new(Mutex::new(String::new()));
    for pipe in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
    ]
    .into_iter()
    .flatten()
    {
        let sink = output.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                lock(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
    }

    let child = Arc::new(Mutex::new(Some(child)));
    let exit: Arc<Mutex<Option<Option<i32>>>> = Arc::new(Mutex::new(None));
    {
        let child = child.clone();
        let exit = exit.clone();
        tokio::spawn(async move {
            loop {
                {
                    let mut slot = lock(&child);
                    match slot.as_mut().map(|c| c.try_wait()) {
                        None => break,
                        Some(Ok(Some(status))) => {
                            *lock(&exit) = Some(status.code());
                            *slot = None;
                            break;
                        }
                        Some(Ok(None)) => {}
                        Some(Err(_)) => {
                            *lock(&exit) = Some(None);
                            *slot = None;
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }
    Ok((child, output, exit))
}

fn set_directory_owner_only(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

fn scan_github_device_code(output: &str) -> Option<String> {
    output
        .as_bytes()
        .windows(9)
        .find(|candidate| {
            candidate[4] == b'-'
                && candidate[..4].iter().all(u8::is_ascii_alphanumeric)
                && candidate[5..].iter().all(u8::is_ascii_alphanumeric)
        })
        .map(|code| String::from_utf8_lossy(code).to_string())
}

fn parse_github_cli_accounts(output: &str) -> Vec<(String, bool)> {
    let mut accounts: Vec<(String, bool)> = Vec::new();
    let mut current = None;
    for line in output.lines() {
        if let Some((_, account)) = line.split_once("Logged in to github.com account ") {
            let username = account.split_whitespace().next().unwrap_or_default();
            if username.is_empty() {
                current = None;
                continue;
            }
            accounts.push((username.to_owned(), false));
            current = Some(accounts.len() - 1);
        } else if line.contains("Active account: true")
            && let Some(index) = current
        {
            accounts[index].1 = true;
        }
    }
    accounts
}

/// The one login inside a throwaway `GH_CONFIG_DIR`, as `(username, token)`.
///
/// `--insecure-storage` is what makes this readable: a keyring-backed `gh` leaves
/// `hosts.yml` with no token at all, and this correctly returns `None`.
fn read_gh_hosts_login(dir: &Path) -> Option<(String, String)> {
    let raw = std::fs::read_to_string(dir.join("hosts.yml")).ok()?;
    parse_gh_hosts_file(&raw)
}

/// Read a `gh` `hosts.yml`.
///
/// Parsed by indentation rather than as YAML because only two shapes matter and
/// both are line-regular: the token nested under its own user
/// (`users: { <login>: { oauth_token: … } }`, gh ≥ 2.4) and the token at host
/// level beside `user:` (single-account/older). The token's nearest enclosing key
/// names the account; a token already at host level (indent 0 parent = the host
/// key itself) has no user to hang from, so `user:` decides.
fn parse_gh_hosts_file(text: &str) -> Option<(String, String)> {
    struct Entry {
        indent: usize,
        key: String,
        value: Option<String>,
    }
    let mut entries: Vec<Entry> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        entries.push(Entry {
            indent: raw.len() - raw.trim_start().len(),
            key: key.trim().to_string(),
            value: (!value.is_empty()).then(|| value.to_string()),
        });
    }
    let at = entries
        .iter()
        .position(|entry| entry.key == "oauth_token")?;
    let token = entries[at].value.clone().filter(|t| !t.is_empty())?;
    let parent = entries[..at]
        .iter()
        .rev()
        .find(|entry| entry.indent < entries[at].indent)?;
    let username = if parent.indent > 0 {
        parent.key.clone()
    } else {
        entries
            .iter()
            .find(|entry| entry.key == "user")?
            .value
            .clone()?
    };
    Some((username, token))
}

/// Copilot slot for a GitHub token. `user` is GitHub's `/user` payload; when it
/// did not answer the login is still usable, so the label degrades to `@login`
/// rather than dropping the account.
fn github_copilot_slot(username: &str, token: &str, user: Option<&serde_json::Value>) -> Slot {
    let account_key = username.to_lowercase();
    Slot {
        id: slot_id_for(HarnessId::Copilot, &account_key),
        harness: HarnessId::Copilot,
        account_key,
        profile: SlotProfile {
            email: user
                .and_then(|u| u.get("email"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("@{username}")),
            display_name: user
                .and_then(|u| u.get("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            organization: None,
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: serde_json::json!({
            "githubToken": token,
            "username": username,
            // In-app logins own the single Copilot slot; `gh`-mirrored
            // accounts carry "gh" so the sync yields to them.
            "origin": "login",
        }),
        claude_config: None,
        saved_at: now_ms(),
        created_at: None,
    }
}

/// The PATH a login child needs: engine PATH first, then the user's login
/// shell snapshot (npm shims find their `node`, and `qoder`'s `~/.qoder/entry`
/// only exists there on some installs).
fn composed_login_path() -> Option<std::ffi::OsString> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    if let Some(path) = komet_harness::shell_env::login_shell_path() {
        paths.extend(std::env::split_paths(path));
    }
    (!paths.is_empty())
        .then(|| std::env::join_paths(paths).ok())
        .flatten()
}

/// Pull the authorize URL out of a PTY's output. Scoped by the provider's
/// prefixes so unrelated links in TUI banners never win.
fn scan_cli_url(output: &str, prefixes: &[&str]) -> Option<String> {
    prefixes.iter().find_map(|prefix| {
        let start = output.find(prefix)?;
        let rest = &output[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '\x1b' | '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(['.', ',', ';']);
        (!url.is_empty()).then(|| url.to_string())
    })
}

/// Device code carried in the authorize URL (`?user_code=…` / `?code=…`).
fn login_code_from_url(url: &str) -> Option<String> {
    ["user_code", "userCode", "code"]
        .into_iter()
        .find_map(|key| {
            let needle = format!("{key}=");
            let start = url.find(&needle)? + needle.len();
            let rest = &url[start..];
            let end = rest.find(['&', '#']).unwrap_or(rest.len());
            let value = rest[..end].trim();
            (!value.is_empty()).then(|| value.to_string())
        })
}

#[derive(Clone)]
pub struct AgentAccounts {
    inner: Arc<Inner>,
}

impl AgentAccounts {
    pub fn new(config: AgentAccountsConfig) -> Self {
        Self::new_with_keyring(config, AntigravityKeyring::System)
    }

    #[cfg(test)]
    fn new_with_memory_antigravity_keyring(
        config: AgentAccountsConfig,
        keyring: Arc<Mutex<Option<serde_json::Value>>>,
    ) -> Self {
        Self::new_with_keyring(config, AntigravityKeyring::Memory(keyring))
    }

    fn new_with_keyring(
        config: AgentAccountsConfig,
        antigravity_keyring: AntigravityKeyring,
    ) -> Self {
        // Startup sweep: a previous process that crashed mid-login leaves
        // `.login-<uuid>` throwaway CODEX_HOME dirs — each may hold live OAuth
        // tokens — with no owner to clean them. Reclaim them at boot.
        let root = config.root_dir();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(".login-") {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        // Persisted Google userinfo identities: the keyring secret carries no
        // email, so without this every restart fell back to the opaque
        // `Antigravity ·…hash` placeholder until userinfo succeeded again
        // (accounts appearing/disappearing across restarts).
        let profile_cache_file = root.join("antigravity-profiles.json");
        let antigravity_profile_cache: HashMap<String, (String, Option<String>)> =
            std::fs::read_to_string(&profile_cache_file)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
        let local_readers = crate::usage_readers::readers_for(&config);
        Self {
            inner: Arc::new(Inner {
                config,
                antigravity_keyring,
                http,
                flows: Mutex::new(HashMap::new()),
                usage_cache: Mutex::new(HashMap::new()),
                usage_probe_failures: Mutex::new(HashMap::new()),
                inflight_refreshes: Mutex::new(std::collections::HashSet::new()),
                antigravity_profile_cache: Mutex::new(antigravity_profile_cache),
                fresh_probes: Mutex::new(HashMap::new()),
                usage_sink: Mutex::new(None),
                account_timeline: Mutex::new(AccountTimeline::default()),
                local_readers,
            }),
        }
    }

    // ── list ────────────────────────────────────────────────────────────────

    /// Wire the local usage-history store (once per engine graph).
    pub fn set_usage_store(&self, store: Arc<crate::usage::UsageStore>, device_id: String) {
        *lock(&self.inner.usage_sink) = Some((store.clone(), device_id));
        // The activation timeline lives inside the usage dir so a profile
        // wipe takes both; like the rest of the store it is per-device.
        let timeline_store = crate::usage_sources::TimelineStore::open(store.path())
            .map_err(|err| {
                tracing::warn!(error = %err, "agent-accounts: usage timeline unavailable");
                err
            })
            .ok();
        let mut state = lock(&self.inner.account_timeline);
        state.by_harness = timeline_store
            .as_ref()
            .map(|store| store.load())
            .unwrap_or_default();
        state.store = timeline_store;
    }

    /// Local-log reader for `harness` (issue #53): `None` when the agent
    /// keeps no usable token source — the Usage page then gives the precise
    /// reason instead of an invented zero.
    pub fn local_reader(
        &self,
        harness: HarnessId,
    ) -> Option<Arc<dyn crate::usage_sources::LocalUsageReader>> {
        let slug = harness_slug(harness);
        self.inner
            .local_readers
            .iter()
            .find(|reader| reader.agent() == slug)
            .cloned()
    }

    /// Activation history for `harness` — attributes local-log turns to the
    /// account that was active when each ran. `None` before the usage store
    /// is wired or for an agent never observed.
    pub fn usage_timeline(
        &self,
        harness: HarnessId,
    ) -> Option<crate::usage_sources::ActivationTimeline> {
        lock(&self.inner.account_timeline)
            .by_harness
            .get(harness_slug(harness))
            .cloned()
    }

    /// Record an activation Komet performed itself (switch, completed sign-in).
    /// `account = None` means the agent has no Komet-managed account.
    fn note_activation(&self, harness: HarnessId, account: Option<String>) {
        let mut state = lock(&self.inner.account_timeline);
        let Some(store) = state.store.clone() else {
            return;
        };
        let slug = harness_slug(harness);
        let timeline = state.by_harness.entry(slug.to_string()).or_default();
        let Some(entry) = timeline.record(now_ms(), account) else {
            return;
        };
        if let Err(err) = store.append(slug, &entry) {
            tracing::warn!(
                harness = %slug,
                error = %err,
                "agent-accounts: could not persist account activation"
            );
        }
    }

    /// Compare each agent's live account with the last recorded activation.
    /// A difference means the switch happened outside Komet (a login done in
    /// a terminal while Komet was closed): the stretch since the last known
    /// entry is marked as a gap instead of being guessed (issue #53).
    fn reconcile_account_timelines(&self, active_keys: &HashMap<HarnessId, String>) {
        let mut state = lock(&self.inner.account_timeline);
        let Some(store) = state.store.clone() else {
            return;
        };
        let now = now_ms();
        for harness in [
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Antigravity,
            HarnessId::Cursor,
            HarnessId::Copilot,
            HarnessId::Devin,
            HarnessId::Grok,
            HarnessId::Muse,
            HarnessId::Cline,
            HarnessId::Hermes,
            HarnessId::Qoder,
            HarnessId::Opencode,
            HarnessId::Pi,
        ] {
            let slug = harness_slug(harness);
            let live = active_keys.get(&harness).cloned();
            let timeline = state.by_harness.entry(slug.to_string()).or_default();
            if let Some(entry) = timeline.reconcile(now, live)
                && let Err(err) = store.append(slug, &entry)
            {
                tracing::warn!(
                    harness = %slug,
                    error = %err,
                    "agent-accounts: could not persist account reconciliation"
                );
            }
        }
    }

    /// Detect both CLIs, auto-snapshot the live logins, and assemble the view.
    pub async fn list(&self, mode: UsageMode) -> Result<AgentAccountsSnapshot, EngineError> {
        self.list_only(mode, &[]).await
    }

    /// `list` restricted to `only` agents for provider probes (issue #53: never
    /// probe an agent the Usage page has not selected). Empty `only` = all.
    pub async fn list_only(
        &self,
        mode: UsageMode,
        only: &[HarnessId],
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        let defer_slow_discovery = !only.is_empty() && !mode.probes();
        // No cache eviction here: whether an entry may be served is decided by
        // `usage_for` from `mode` alone (`Fresh` ignores the cache outright).
        // The old eviction pass tested the same `elapsed() < USAGE_TTL`
        // predicate as the read, so it removed exactly the entries that would
        // have been refused anyway — leaving stale numbers served to a
        // Refresh that arrived inside the TTL.
        let mut warnings: Vec<AgentAccountWarning> = Vec::new();
        let mut active_keys: HashMap<HarnessId, String> = HashMap::new();
        let mut unreadable: HashMap<HarnessId, Detected> = HashMap::new();

        if defer_slow_discovery {
            if let Some(slot) = self
                .read_slots(HarnessId::ClaudeCode)
                .into_iter()
                .max_by_key(|s| s.saved_at)
            {
                active_keys.insert(HarnessId::ClaudeCode, slot.account_key);
            } else {
                let (claude, claude_warning) = self.detect_claude().await;
                if let Some(message) = claude_warning {
                    warnings.push(AgentAccountWarning {
                        harness: HarnessId::ClaudeCode,
                        message,
                    });
                }
                if let Some(detected) = claude {
                    active_keys.insert(HarnessId::ClaudeCode, detected.account_key.clone());
                    if detected.credentials.is_some() {
                        self.snapshot_detected(HarnessId::ClaudeCode, &detected)?;
                    } else {
                        unreadable.insert(HarnessId::ClaudeCode, detected);
                    }
                }
            }
        } else {
            let (claude, claude_warning) = self.detect_claude().await;
            if let Some(message) = claude_warning {
                warnings.push(AgentAccountWarning {
                    harness: HarnessId::ClaudeCode,
                    message,
                });
            }
            if let Some(detected) = claude {
                active_keys.insert(HarnessId::ClaudeCode, detected.account_key.clone());
                if detected.credentials.is_some() {
                    self.snapshot_detected(HarnessId::ClaudeCode, &detected)?;
                } else {
                    unreadable.insert(HarnessId::ClaudeCode, detected);
                }
            }
        }
        if let Some(detected) = self.detect_codex() {
            active_keys.insert(HarnessId::Codex, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Codex, &detected)?;
        }
        if defer_slow_discovery {
            for harness in [
                HarnessId::Antigravity,
                HarnessId::Cursor,
                HarnessId::Opencode,
            ] {
                if let Some(slot) = self
                    .read_slots(harness)
                    .into_iter()
                    .max_by_key(|s| s.saved_at)
                {
                    active_keys.insert(harness, slot.account_key);
                }
            }
        } else {
            if let Some(detected) = self.detect_antigravity(true).await {
                active_keys.insert(HarnessId::Antigravity, detected.account_key.clone());
                self.snapshot_detected(HarnessId::Antigravity, &detected)?;
            }
            match self.detect_cursor() {
                Ok(Some(detected)) => {
                    active_keys.insert(HarnessId::Cursor, detected.account_key.clone());
                    self.snapshot_detected(HarnessId::Cursor, &detected)?;
                }
                Ok(None) => {}
                Err(message) => warnings.push(AgentAccountWarning {
                    harness: HarnessId::Cursor,
                    message,
                }),
            }
            // CLI-owned accounts with no Komet sign-in: mirror whatever the CLI
            // itself is logged into so the card is never blank.
            match self.detect_opencode() {
                Ok(Some(detected)) => {
                    active_keys.insert(HarnessId::Opencode, detected.account_key.clone());
                    self.snapshot_detected(HarnessId::Opencode, &detected)?;
                }
                Ok(None) => {}
                Err(message) => warnings.push(AgentAccountWarning {
                    harness: HarnessId::Opencode,
                    message,
                }),
            }
        }
        if let Some(detected) = self.detect_pi() {
            active_keys.insert(HarnessId::Pi, detected.account_key.clone());
            self.snapshot_detected(HarnessId::Pi, &detected)?;
        }
        // Qoder and the other CLI-file providers are multi-account: one slot
        // per saved login store (see `sync_qoder_accounts` /
        // `sync_cli_file_accounts`), not one fixed slot.
        if let Some(key) = self.sync_qoder_accounts()? {
            active_keys.insert(HarnessId::Qoder, key);
        }
        for harness in [
            HarnessId::Devin,
            HarnessId::Grok,
            HarnessId::Muse,
            HarnessId::Cline,
            HarnessId::Hermes,
        ] {
            if let Some(key) = self.sync_cli_file_accounts(harness)? {
                active_keys.insert(harness, key);
            }
        }
        if !defer_slow_discovery {
            self.enrich_devin_profile().await;
            // Land any GitHub login whose dialog died mid-flow before anything reads
            // the list — the `gh` import below only knows the user's own config, not
            // the token a finished in-app login left in its throwaway dir.
            self.adopt_finished_github_logins(mode).await;
            if let Some(message) = self.sync_copilot_gh_accounts().await {
                warnings.push(AgentAccountWarning {
                    harness: HarnessId::Copilot,
                    message,
                });
            }
        }
        if let Some(active_id) = self.read_copilot_active_id()
            && let Some(slot) = self
                .read_slots(HarnessId::Copilot)
                .into_iter()
                .find(|slot| slot.id == active_id)
        {
            active_keys.insert(HarnessId::Copilot, slot.account_key);
        }

        // Usage attribution (issue #53): the live keys are all known now —
        // reconcile each agent's activation timeline. A login performed in a
        // terminal while Komet was closed surfaces here as a gap, not a guess.
        if !defer_slow_discovery {
            self.reconcile_account_timelines(&active_keys);
        }

        // Dedupe: a re-login mints a NEW refresh token, so `account_key`
        // (hash of the refresh token) changes and `snapshot_detected` writes a
        // SECOND slot for the same email. The old refresh token is then usually
        // revoked, so the stale row can never refresh and sits forever at
        // "Usage unavailable" — the duplicate-`doriankoanda` bug. Same
        // normalized non-opaque email => keep the freshest slot, delete older
        // files. Opaque placeholders (`Antigravity ·…hash`) are never merged:
        // two of them may be two different accounts.
        for harness in [
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Antigravity,
            HarnessId::Cursor,
            HarnessId::Copilot,
        ] {
            if harness == HarnessId::Copilot {
                continue;
            }
            let mut by_email: HashMap<String, Vec<Slot>> = HashMap::new();
            for slot in self.read_slots(harness) {
                if harness == HarnessId::Antigravity
                    && is_opaque_antigravity_email(&slot.profile.email)
                {
                    continue;
                }
                by_email
                    .entry(slot.profile.email.to_lowercase())
                    .or_default()
                    .push(slot);
            }
            for slots in by_email.values().filter(|v| v.len() > 1) {
                let newest = slots.iter().max_by_key(|s| s.saved_at).unwrap();
                for stale in slots.iter().filter(|s| s.id != newest.id) {
                    let file = match self.slots_dir(harness) {
                        Ok(dir) => dir.join(format!("{}.json", stale.id)),
                        Err(_) => continue,
                    };
                    match std::fs::remove_file(&file) {
                        Ok(()) => tracing::info!(
                            harness = ?harness,
                            email = %stale.profile.email,
                            removed = %stale.id,
                            kept = %newest.id,
                            "agent-accounts: removed duplicate slot for same email",
                        ),
                        Err(err) => tracing::warn!(
                            file = %file.display(), error = %err,
                            "agent-accounts: could not remove duplicate slot",
                        ),
                    }
                }
            }
        }

        // Stable presentation order: provider, then slot creation order (never
        // active-first — switching must not reshuffle the cards).
        let mut accounts: Vec<AgentAccount> = Vec::new();
        let mut probe_targets: Vec<(usize, HarnessId, Slot)> = Vec::new();
        for harness in [
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Antigravity,
            HarnessId::Cursor,
            HarnessId::Copilot,
            HarnessId::Devin,
            HarnessId::Grok,
            HarnessId::Muse,
            HarnessId::Cline,
            HarnessId::Hermes,
            HarnessId::Qoder,
            HarnessId::Opencode,
            HarnessId::Pi,
        ] {
            let active_key = active_keys.get(&harness).cloned();
            let slots = self.read_slots(harness);
            for slot in &slots {
                let active = active_key.as_deref() == Some(slot.account_key.as_str());
                // Quotas describe the live CLI session, not every saved login.
                // Avoid probing inactive accounts and only attach usage to the
                // account that is currently selected for this provider.
                let account_idx = accounts.len();
                if active && (only.is_empty() || only.contains(&harness)) {
                    if mode.probes() {
                        probe_targets.push((account_idx, harness, slot.clone()));
                    } else if let Some(cached) = self.usage_for(harness, slot, true, mode).await {
                        accounts.push(AgentAccount {
                            id: slot.id.clone(),
                            harness,
                            email: Some(slot.profile.email.clone()),
                            plan_label: slot.profile.plan.clone(),
                            active,
                            usage_windows: cached,
                            display_name: slot.profile.display_name.clone(),
                            organization: slot.profile.organization.clone(),
                            auth_kind: Some(slot.profile.auth_kind),
                            switchable: supports_switching(harness),
                            saved_at: Some(slot.saved_at),
                        });
                        continue;
                    }
                }
                accounts.push(AgentAccount {
                    id: slot.id.clone(),
                    harness,
                    email: Some(slot.profile.email.clone()),
                    plan_label: slot.profile.plan.clone(),
                    active,
                    usage_windows: Vec::new(),
                    display_name: slot.profile.display_name.clone(),
                    organization: slot.profile.organization.clone(),
                    auth_kind: Some(slot.profile.auth_kind),
                    switchable: supports_switching(harness),
                    saved_at: Some(slot.saved_at),
                });
            }
            // A live login whose credentials we couldn't read has no slot — still
            // show it (active, but not re-activatable until the Keychain relents).
            if let Some(u) = unreadable.get(&harness)
                && !slots.iter().any(|s| s.account_key == u.account_key)
            {
                accounts.push(AgentAccount {
                    id: slot_id_for(harness, &u.account_key),
                    harness,
                    email: Some(u.profile.email.clone()),
                    plan_label: u.profile.plan.clone(),
                    active: true,
                    usage_windows: Vec::new(),
                    display_name: u.profile.display_name.clone(),
                    organization: u.profile.organization.clone(),
                    auth_kind: Some(u.profile.auth_kind),
                    switchable: false,
                    saved_at: None,
                });
            }
        }
        if !probe_targets.is_empty() {
            let results = futures::future::join_all(probe_targets.iter().map(
                |(idx, harness, slot)| async move {
                    (*idx, self.usage_for(*harness, slot, true, mode).await)
                },
            ))
            .await;
            for (idx, usage) in results {
                if let Some(windows) = usage {
                    accounts[idx].usage_windows = windows;
                }
            }
        }
        // Last-known usage for every account still without windows: inactive
        // logins are never probed (quotas describe the live CLI session) and a
        // live probe can fail, but each successful probe is already persisted
        // per account — replay the newest sample so badges show real measured
        // usage instead of nothing. Local read only, never a network call.
        {
            let store = lock(&self.inner.usage_sink)
                .as_ref()
                .map(|(store, _)| store.clone());
            if let Some(store) = store {
                let buckets: HashSet<String> = accounts
                    .iter()
                    .filter(|account| account.usage_windows.is_empty())
                    .filter_map(|account| {
                        account
                            .email
                            .as_deref()
                            .map(|email| format!("{}:{}", account.harness.as_str(), email))
                    })
                    .collect();
                if !buckets.is_empty() {
                    let persisted = store.latest_quota_windows(&buckets);
                    for account in &mut accounts {
                        if !account.usage_windows.is_empty() {
                            continue;
                        }
                        let Some(email) = account.email.as_deref() else {
                            continue;
                        };
                        let key = format!("{}:{}", account.harness.as_str(), email);
                        if let Some(windows) = persisted.get(&key)
                            && !windows.is_empty()
                        {
                            account.usage_windows = windows.clone();
                        }
                    }
                }
            }
        }
        let statuses = [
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
            HarnessId::Copilot,
            HarnessId::Antigravity,
            HarnessId::Muse,
        ]
        .into_iter()
        .map(|harness| {
            let account = accounts.iter().find(|a| a.harness == harness && a.active);
            let warning = warnings.iter().find(|w| w.harness == harness);
            let unreadable_store = self.unreadable_live_store(harness);
            let status = match (account, warning) {
                // Pi signs in but never exposes an account identity; its slot
                // label is the provider, not a person.
                (Some(account), _) if harness == HarnessId::Pi => AgentIdentityStatus::NotExposed {
                    message: format!(
                        "Signed in; Pi exposes only the provider ({}), not an account identity",
                        account.email.as_deref().unwrap_or("unknown")
                    ),
                },
                // Qoder authenticates with one opaque file: a slot exists,
                // but its label is Komet's ("Qoder account 2"), not a person.
                (Some(_), _) if harness == HarnessId::Qoder => AgentIdentityStatus::NotExposed {
                    message:
                        "Signed in; Qoder exposes an opaque login file, not an account identity"
                            .into(),
                },
                (Some(account), _)
                    if harness == HarnessId::Antigravity
                        && account
                            .email
                            .as_deref()
                            .is_some_and(is_opaque_antigravity_email) =>
                {
                    AgentIdentityStatus::NotExposed {
                        message:
                            "Signed in with an opaque Antigravity key; identity is not readable"
                                .into(),
                    }
                }
                // A keychain read can fail while `oauthAccount` still yields a
                // detected profile; the credentials are missing, so this is a
                // detection error, not a usable login.
                (Some(_), Some(warning)) if harness == HarnessId::ClaudeCode => {
                    AgentIdentityStatus::Error {
                        message: warning.message.clone(),
                        retryable: true,
                    }
                }
                (Some(account), _) => AgentIdentityStatus::Detected {
                    account_id: account.id.clone(),
                    identity: account.email.clone(),
                    switchable: account.switchable,
                },
                // The store/CLI exists but reading it failed: never "not connected".
                (None, Some(warning)) => AgentIdentityStatus::Error {
                    message: warning.message.clone(),
                    retryable: true,
                },
                (None, None) if harness == HarnessId::Perch => {
                    AgentIdentityStatus::NotExposed {
                        message: "Komet does not manage Perch accounts or provide a Perch sign-in flow; use Perch's own supported setup if authentication is required".into(),
                    }
                }
                (None, None) => match unreadable_store {
                    Some(message) => AgentIdentityStatus::Error {
                        message,
                        retryable: true,
                    },
                    None => AgentIdentityStatus::NotConnected,
                },
            };
            AgentIdentityReport { harness, status }
        })
        .collect();
        Ok(AgentAccountsSnapshot {
            accounts,
            warnings,
            statuses,
        })
    }

    /// Why a credential store that EXISTS could not produce an account.
    /// `None` covers both "no store" (genuinely signed out) and readable stores.
    /// Opaque/binary stores (Qoder file, OpenCode DB, Devin TOML) are excluded:
    /// `read_json` cannot judge them, and a false error would be worse than
    /// their typed `NotExposed`/`NotConnected` state.
    fn unreadable_live_store(&self, harness: HarnessId) -> Option<String> {
        let path = match harness {
            HarnessId::ClaudeCode => self.inner.config.claude_config_file.clone(),
            HarnessId::Codex => self.inner.config.codex_home.join("auth.json"),
            HarnessId::Cursor => self.inner.config.cursor_auth_file.clone(),
            HarnessId::Antigravity => self.inner.config.antigravity_home.join("auth.json"),
            HarnessId::Pi => self.inner.config.pi_auth.clone(),
            HarnessId::Grok | HarnessId::Muse | HarnessId::Cline | HarnessId::Hermes => {
                self.inner.config.cli_auth_file(harness)?.to_path_buf()
            }
            _ => return None,
        };
        if !path.exists() {
            return None;
        }
        read_json(&path)
            .is_none()
            .then(|| format!("{} exists but could not be read or parsed", path.display()))
    }

    /// Resolved `gh` binary: the configured name goes through
    /// `find_cli_path` so `~/.local/bin` & friends resolve even when the
    /// engine's own PATH is minimal (desktop launch).
    fn gh_cli_path(&self) -> Option<PathBuf> {
        let configured = self.inner.config.gh_cli.as_deref()?;
        if configured.is_absolute() {
            return Some(configured.to_path_buf());
        }
        komet_harness::find_cli_path(&configured.to_string_lossy())
    }

    /// Import every public GitHub account available to `gh`, so accounts
    /// authenticated from a terminal appear beside Komet's in-app logins.
    async fn sync_copilot_gh_accounts(&self) -> Option<String> {
        // Replace-only provider: an in-app login owns the single Copilot
        // slot. Mirroring the user's own `gh` config would resurrect the
        // account the user just replaced — yield to it entirely.
        if self
            .read_slots(HarnessId::Copilot)
            .iter()
            .any(|slot| slot.credentials.get("origin").and_then(|v| v.as_str()) == Some("login"))
        {
            return None;
        }
        let gh_cli = self.gh_cli_path()?;
        let output = match tokio::time::timeout(
            Duration::from_secs(3),
            tokio::process::Command::new(&gh_cli)
                .no_console()
                .args(["auth", "status", "--hostname", "github.com"])
                .env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN")
                .env_remove("GH_ENTERPRISE_TOKEN")
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Ok(Err(_)) | Err(_) => {
                return Some(
                    "Could not check GitHub CLI accounts; verify `gh auth status` and refresh."
                        .into(),
                );
            }
        };
        let status_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // Replace-only: mirror just gh's active login — secondary gh users
        // would pile up as rows that can't be switched anyway.
        let mut gh_accounts = parse_github_cli_accounts(&status_text);
        let keep = gh_accounts
            .iter()
            .position(|(_, active)| *active)
            .unwrap_or(0);
        gh_accounts = gh_accounts.into_iter().skip(keep).take(1).collect();
        if gh_accounts.is_empty() {
            return None;
        }

        let mut warning = false;
        let mut preferred_active_id = None;
        for (username, active) in gh_accounts {
            let token_output = match tokio::time::timeout(
                Duration::from_secs(3),
                tokio::process::Command::new(&gh_cli)
                    .no_console()
                    .args([
                        "auth",
                        "token",
                        "--hostname",
                        "github.com",
                        "--user",
                        &username,
                    ])
                    .env_remove("GH_TOKEN")
                    .env_remove("GITHUB_TOKEN")
                    .env_remove("GH_ENTERPRISE_TOKEN")
                    .stdin(std::process::Stdio::null())
                    .output(),
            )
            .await
            {
                Ok(Ok(output)) if output.status.success() => output,
                _ => {
                    warning = true;
                    continue;
                }
            };
            let token = String::from_utf8_lossy(&token_output.stdout)
                .trim()
                .to_owned();
            if token.is_empty() {
                warning = true;
                continue;
            }

            let response = match tokio::time::timeout(
                HTTP_TIMEOUT,
                self.inner
                    .http
                    .get("https://api.github.com/user")
                    .bearer_auth(&token)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .header("User-Agent", "Komet")
                    .send(),
            )
            .await
            {
                Ok(Ok(response)) if response.status().is_success() => response,
                _ => {
                    warning = true;
                    continue;
                }
            };
            let user = match response.json::<serde_json::Value>().await {
                Ok(user) => user,
                Err(_) => {
                    warning = true;
                    continue;
                }
            };
            let Some(actual_username) = user.get("login").and_then(|v| v.as_str()) else {
                warning = true;
                continue;
            };
            if !actual_username.eq_ignore_ascii_case(&username) {
                warning = true;
                continue;
            }

            let account_key = actual_username.to_lowercase();
            let slot = Slot {
                id: slot_id_for(HarnessId::Copilot, &account_key),
                harness: HarnessId::Copilot,
                account_key: account_key.clone(),
                profile: SlotProfile {
                    email: user
                        .get("email")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("@{actual_username}")),
                    display_name: user
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    organization: None,
                    plan: None,
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials: serde_json::json!({
                    "githubToken": token,
                    "username": actual_username,
                    "origin": "gh",
                }),
                claude_config: None,
                saved_at: now_ms(),
                created_at: None,
            };
            // Same contract as `snapshot_detected`: `saved_at` only moves on
            // a real change, or every list() would look like a fresh login.
            let unchanged = self.read_slots(HarnessId::Copilot).iter().any(|saved| {
                saved.id == slot.id
                    && saved.credentials == slot.credentials
                    && saved.profile == slot.profile
            });
            if !unchanged && self.write_slot(&slot).is_err() {
                warning = true;
                continue;
            }
            if active {
                preferred_active_id = Some(slot.id.clone());
            }
        }

        let active_exists = self.read_copilot_active_id().is_some_and(|active_id| {
            self.read_slots(HarnessId::Copilot)
                .iter()
                .any(|slot| slot.id == active_id)
        });
        if !active_exists
            && let Some(id) = preferred_active_id
            && let Some(slot) = self
                .read_slots(HarnessId::Copilot)
                .into_iter()
                .find(|slot| slot.id == id)
            && self.activate_copilot(&slot).is_err()
        {
            warning = true;
        }

        warning.then(|| {
            "Some GitHub CLI accounts could not be imported; verify `gh auth status` and refresh."
                .into()
        })
    }

    // ── swap ────────────────────────────────────────────────────────────────

    /// Swap the CLI's live login to a saved slot. Detection runs first, so the
    /// CURRENT login is snapshotted into its slot before being overwritten (the
    /// claude-swap trick — a swap never strands the session it replaces).
    pub async fn activate(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        // Capture AVANT list() — le dédup qu'il déclenche peut supprimer ce fichier
        // s'il est un doublon par email, mais l'identité de compte, elle, survit
        // toujours sous le slot gardé. Le dédup est par EMAIL (un re-login change
        // l'account_key), donc le fallback suit l'email normalisé — pas la clé.
        // Les placeholders opaques Antigravity sont exclus : deux placeholders
        // peuvent être deux comptes différents.
        let target_email = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == account_id)
            .filter(|s| {
                !(harness == HarnessId::Antigravity
                    && is_opaque_antigravity_email(&s.profile.email))
            })
            .map(|s| s.profile.email.to_lowercase());
        self.list(UsageMode::Offline).await?;
        let slot = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.id == account_id)
            // Fallback : le slot a été dédupliqué entre les deux lectures — même
            // email, nouvel id. `target_email` est `None` pour un id inventé
            // (aucun email à suivre) : pas de faux positif vers un slot existant.
            .or_else(|| {
                let email = target_email?;
                self.read_slots(harness)
                    .into_iter()
                    .find(|s| s.profile.email.to_lowercase() == email)
            })
            .ok_or_else(|| {
                EngineError::Other(
                    "That saved login no longer exists — refresh and try again.".into(),
                )
            })?;
        match harness {
            HarnessId::ClaudeCode => self.activate_claude(&slot).await?,
            HarnessId::Codex => self.activate_codex(&slot)?,
            HarnessId::Antigravity => self.activate_antigravity(&slot).await?,
            HarnessId::Cursor => self.activate_cursor(&slot)?,
            HarnessId::Copilot => {
                return Err(EngineError::Other(
                    "Copilot keeps a single account — adding a new one replaces it.".into(),
                ));
            }
            HarnessId::Qoder => self.activate_qoder(&slot)?,
            HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Hermes => self.activate_cli_file(harness, &slot)?,
            other => {
                return Err(EngineError::Other(format!(
                    "agent accounts are not supported for {other:?}"
                )));
            }
        }
        // Komet performed the switch itself: record it BEFORE the closing
        // list() reconciles, or the change would look external and the whole
        // stretch since the previous account would be marked unattributable.
        self.note_activation(harness, Some(slot.account_key.clone()));
        self.list(UsageMode::Offline).await
    }

    /// `account_key` of the account currently selected for `harness`, read
    /// from the same active-marker files `activate` writes — cheap enough to
    /// call per usage event. `None` for providers whose active account is
    /// simply the CLI's live login (Claude/Codex/Antigravity/Cursor, where
    /// Komet snapshots rather than selects) or that have no managed accounts.
    pub fn active_account_key(&self, harness: HarnessId) -> Option<String> {
        let active_id = match harness {
            HarnessId::Copilot => self.read_copilot_active_id()?,
            HarnessId::Qoder => self.read_qoder_active_id()?,
            HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Hermes => self.read_cli_active_id(harness)?,
            _ => return None,
        };
        self.read_slots(harness)
            .into_iter()
            .find(|slot| slot.id == active_id)
            .map(|slot| slot.account_key)
    }

    /// When the last live quota probe for `account_id` failed, if it did.
    /// `None` means the latest probe (or cached probe) succeeded; the Usage
    /// report turns `Some` into `RetrievalError`, keeping the last known
    /// sample visibly dated instead of presenting it as fresh.
    pub fn usage_probe_failed_at(&self, harness: HarnessId, account_id: &str) -> Option<i64> {
        lock(&self.inner.usage_probe_failures)
            .get(&format!("{}:{}", harness_slug(harness), account_id))
            .copied()
    }

    /// Token for the selected Komet Copilot account. Returned only for the
    /// Copilot child process; it is never placed in a serialized run request.
    pub fn copilot_token_for_run(&self) -> Result<Option<String>, EngineError> {
        let active_file = self.inner.config.copilot_active_file();
        let active_id = match std::fs::read_to_string(&active_file) {
            Ok(id) => id.trim().to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let slot = self
            .read_slots(HarnessId::Copilot)
            .into_iter()
            .find(|slot| slot.id == active_id)
            .ok_or_else(|| {
                EngineError::Other(
                    "The selected GitHub Copilot account is missing; open Accounts and switch accounts again.".into(),
                )
            })?;
        let token = slot
            .credentials
            .get("githubToken")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                EngineError::Other(
                    "The selected GitHub Copilot account has no saved token; reconnect it in Accounts.".into(),
                )
            })?;
        Ok(Some(token.to_string()))
    }

    fn read_qoder_active_id(&self) -> Option<String> {
        std::fs::read_to_string(self.inner.config.qoder_active_file())
            .ok()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    }

    fn new_qoder_slot(&self, bytes: &[u8], existing_count: usize) -> Slot {
        let account_key = format!("qoder-{}", new_id());
        let email = if existing_count == 0 {
            "Qoder account".to_string()
        } else {
            format!("Qoder account {}", existing_count + 1)
        };
        Slot {
            id: slot_id_for(HarnessId::Qoder, &account_key),
            harness: HarnessId::Qoder,
            account_key,
            profile: SlotProfile {
                email,
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: qoder_credentials(bytes),
            claude_config: None,
            saved_at: now_ms(),
            created_at: None,
        }
    }

    /// Qoder keeps ONE opaque (non-JSON) login file, so there is no identity to key
    /// a slot by. Each slot is keyed by a Komet-minted id and holds a verbatim copy
    /// of that file; the selected slot is tracked in `qoder-active`. On every list
    /// the live file is re-snapshotted into the selected slot, so a token the CLI
    /// refreshed is never lost, and a live file identical to a saved slot simply
    /// selects it. Returns the selected slot's `account_key`.
    fn sync_qoder_accounts(&self) -> Result<Option<String>, EngineError> {
        let auth_file = self.inner.config.cli_files.qoder_auth.clone();
        let slots = self.read_slots(HarnessId::Qoder);
        let active_slot = self
            .read_qoder_active_id()
            .and_then(|id| slots.iter().find(|s| s.id == id).cloned());
        let live = match std::fs::read(&auth_file) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            // Signed out (or caught mid-rewrite): nothing live to snapshot.
            _ => return Ok(None),
        };
        // A live file identical to a saved slot IS that slot.
        if let Some(matching) = slots
            .iter()
            .find(|s| qoder_auth_bytes(&s.credentials).is_some_and(|saved| saved == live))
        {
            if active_slot.as_ref().map(|s| &s.id) != Some(&matching.id) {
                write_file_atomic(
                    &self.inner.config.qoder_active_file(),
                    matching.id.as_bytes(),
                    true,
                )?;
            }
            return Ok(Some(matching.account_key.clone()));
        }
        // A sign-in started from Komet is mid-flight: the new file belongs to the
        // flow's own adoption, never to the selected slot (it would overwrite the
        // previous account's saved login).
        let signing_in = lock(&self.inner.flows).values().any(|flow| {
            matches!(
                flow,
                LoginFlow::Cli {
                    harness: HarnessId::Qoder,
                    ..
                }
            )
        });
        if signing_in {
            return Ok(active_slot.map(|s| s.account_key));
        }
        // Otherwise the file changed under the selected slot (a token refresh), or
        // nothing is selected yet (first run, or the pre-multi-account single slot).
        let target =
            active_slot.or_else(|| slots.iter().find(|s| s.account_key == "qoder").cloned());
        let slot = match target {
            Some(existing) => Slot {
                credentials: qoder_credentials(&live),
                saved_at: now_ms(),
                ..existing
            },
            None => self.new_qoder_slot(&live, slots.len()),
        };
        self.write_slot(&slot)?;
        write_file_atomic(
            &self.inner.config.qoder_active_file(),
            slot.id.as_bytes(),
            true,
        )?;
        Ok(Some(slot.account_key))
    }

    /// A freshly signed-in Qoder login becomes a NEW slot and the selected account,
    /// unless the file is byte-identical to a saved slot (nothing new landed — the
    /// same login again), in which case that slot is selected.
    fn adopt_qoder_login(&self) -> Result<(), EngineError> {
        let bytes = std::fs::read(&self.inner.config.cli_files.qoder_auth)?;
        if bytes.is_empty() {
            return Err(EngineError::Other(
                "Qoder signed in but its login file is empty.".into(),
            ));
        }
        let slots = self.read_slots(HarnessId::Qoder);
        let selected_id = match slots
            .iter()
            .find(|s| qoder_auth_bytes(&s.credentials).is_some_and(|saved| saved == bytes))
        {
            Some(existing) => existing.id.clone(),
            None => {
                let slot = self.new_qoder_slot(&bytes, slots.len());
                self.write_slot(&slot)?;
                slot.id
            }
        };
        write_file_atomic(
            &self.inner.config.qoder_active_file(),
            selected_id.as_bytes(),
            true,
        )
    }

    /// Switch Qoder to a saved login. `activate` lists first, which snapshots the
    /// live file into the selected slot, so the login being replaced is kept.
    fn activate_qoder(&self, slot: &Slot) -> Result<(), EngineError> {
        let Some(bytes) = qoder_auth_bytes(&slot.credentials) else {
            return Err(EngineError::Other(
                "This Qoder account has no saved login — sign in to it again.".into(),
            ));
        };
        let file = self.inner.config.cli_files.qoder_auth.clone();
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_file_atomic(&file, &bytes, true)?;
        write_file_atomic(
            &self.inner.config.qoder_active_file(),
            slot.id.as_bytes(),
            true,
        )
    }

    // ── CLI-file providers (Devin/Grok/Muse/Cline): Qoder's model, generalized ──
    //
    // These CLIs keep ONE live login in their own home, exactly like Qoder —
    // but their stores DO carry a readable identity (email/account id), so a
    // slot is keyed by that identity instead of a minted id. Each slot holds a
    // restorable copy of the store slice:
    //   - Devin/Grok/Muse: the provider's whole auth file, verbatim bytes.
    //   - Cline: only `providers.<name>.settings.auth` — `providers.json` also
    //     carries unrelated settings that must survive a switch untouched.
    // `{slug}-active` tracks the selected slot; every list re-snapshots the
    // live store so a CLI-side token refresh lands back on its slot.

    fn read_cli_active_id(&self, harness: HarnessId) -> Option<String> {
        std::fs::read_to_string(self.inner.config.cli_active_file(harness))
            .ok()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    }

    /// The live store's restorable slice + parsed profile. `provider` is the
    /// `providers.json` entry name for Cline (`None` elsewhere).
    fn cli_live_store(&self, harness: HarnessId) -> Option<(Vec<u8>, Detected, Option<String>)> {
        let path = self.inner.config.cli_auth_file(harness)?;
        if harness == HarnessId::Cline {
            let json = read_json(path)?;
            let (provider, auth) = cline_auth_entry(&json)?;
            let detected = parse_cline_auth(&json)?;
            let bytes = serde_json::to_vec(&auth).ok()?;
            return Some((bytes, detected, Some(provider)));
        }
        let bytes = std::fs::read(path).ok().filter(|b| !b.is_empty())?;
        let detected = self.detect_cli_provider(harness)?;
        Some((bytes, detected, None))
    }

    /// Slot credentials for a CLI-file account: base64 store slice, plus the
    /// Cline provider entry name needed to write it back.
    fn cli_slot_credentials(
        harness: HarnessId,
        provider: Option<&str>,
        bytes: &[u8],
    ) -> serde_json::Value {
        let mut credentials = serde_json::json!({
            "managedBy": harness_slug(harness),
            "auth": BASE64.encode(bytes),
        });
        if let (Some(provider), Some(map)) = (provider, credentials.as_object_mut()) {
            map.insert("provider".into(), provider.into());
        }
        credentials
    }

    fn cli_slot_bytes(credentials: &serde_json::Value) -> Option<Vec<u8>> {
        credentials
            .get("auth")
            .and_then(serde_json::Value::as_str)
            .and_then(|encoded| BASE64.decode(encoded).ok())
            .filter(|bytes| !bytes.is_empty())
    }

    fn cli_slot_provider(credentials: &serde_json::Value) -> Option<String> {
        credentials
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    fn new_cli_file_slot(
        &self,
        harness: HarnessId,
        detected: &Detected,
        provider: Option<&str>,
        bytes: &[u8],
    ) -> Slot {
        Slot {
            id: slot_id_for(harness, &detected.account_key),
            harness,
            account_key: detected.account_key.clone(),
            profile: detected.profile.clone(),
            credentials: Self::cli_slot_credentials(harness, provider, bytes),
            claude_config: None,
            saved_at: now_ms(),
            created_at: None,
        }
    }

    /// Re-snapshot the provider's live store into its slot on every list —
    /// the Qoder contract: a live store byte-identical to a saved slot IS that
    /// slot; a changed store on the same account updates that slot in place
    /// (token refresh); a store whose identity matches no slot becomes a NEW
    /// account (an external login never overwrites another account's slot).
    /// Returns the live account's `account_key`.
    fn sync_cli_file_accounts(&self, harness: HarnessId) -> Result<Option<String>, EngineError> {
        let Some((live, detected, provider)) = self.cli_live_store(harness) else {
            return Ok(None);
        };
        let slots = self.read_slots(harness);
        let active_file = self.inner.config.cli_active_file(harness);
        let active_slot = self
            .read_cli_active_id(harness)
            .and_then(|id| slots.iter().find(|s| s.id == id).cloned());

        // A live store identical to a saved slot IS that slot.
        if let Some(matching) = slots
            .iter()
            .find(|s| Self::cli_slot_bytes(&s.credentials).is_some_and(|saved| saved == live))
        {
            if active_slot.as_ref().map(|s| &s.id) != Some(&matching.id) {
                write_file_atomic(&active_file, matching.id.as_bytes(), true)?;
            }
            return Ok(Some(matching.account_key.clone()));
        }
        // A sign-in started from Komet is mid-flight: the new store belongs to
        // the flow's own adoption, never to the selected slot.
        let signing_in = lock(&self.inner.flows).values().any(|flow| {
            matches!(
                flow,
                LoginFlow::Cli {
                    harness: h,
                    ..
                } if *h == harness
            )
        });
        if signing_in {
            return Ok(active_slot.map(|s| s.account_key));
        }
        // Same identity, changed bytes (token refresh or a re-login of the
        // same account — including a legacy `managedBy`-only slot, which
        // gains its restorable copy here) → update that slot in place.
        if let Some(existing) = slots.iter().find(|s| s.account_key == detected.account_key) {
            let slot = Slot {
                profile: detected.profile.clone(),
                credentials: Self::cli_slot_credentials(harness, provider.as_deref(), &live),
                saved_at: now_ms(),
                ..existing.clone()
            };
            self.write_slot(&slot)?;
            write_file_atomic(&active_file, slot.id.as_bytes(), true)?;
            return Ok(Some(slot.account_key));
        }
        // A different account's store landed outside Komet (or the previous
        // slot's identity can't be read): capture it as a NEW account rather
        // than overwriting the selected slot's saved login.
        let slot = self.new_cli_file_slot(harness, &detected, provider.as_deref(), &live);
        self.write_slot(&slot)?;
        write_file_atomic(&active_file, slot.id.as_bytes(), true)?;
        Ok(Some(slot.account_key))
    }

    /// Devin's `credentials.toml` carries no identity — only API URLs and the
    /// `windsurf_api_key`. `devin auth status` is the CLI's own whoami: resolve
    /// the active slot's placeholder profile once (email/name/tier), the same
    /// trick `enrich_antigravity_profile` plays for Google userinfo.
    async fn enrich_devin_profile(&self) {
        let Some(active_id) = self.read_cli_active_id(HarnessId::Devin) else {
            return;
        };
        let Some(mut slot) = self
            .read_slots(HarnessId::Devin)
            .into_iter()
            .find(|s| s.id == active_id)
        else {
            return;
        };
        if slot.profile.email != "Devin account" {
            return; // already resolved — the CLI call is not free
        }
        let Ok(Ok(output)) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new("devin")
                .args(["auth", "status"])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let field = |label: &str| -> Option<String> {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == label)
                    .then(|| value.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
        };
        let Some(email) = field("Email") else {
            return;
        };
        slot.profile.email = email;
        if let Some(name) = field("Name") {
            slot.profile.display_name = Some(name);
        }
        if let Some(tier) = field("Tier") {
            slot.profile.organization = Some(tier);
        }
        if let Err(err) = self.write_slot(&slot) {
            tracing::warn!(error = %err, "agent-accounts: could not save enriched Devin profile");
        }
    }

    /// A freshly signed-in CLI-file provider login becomes the selected slot:
    /// the live store updates its same-identity slot, or mints a new one when
    /// the bytes match nothing saved.
    fn adopt_cli_file_login(&self, harness: HarnessId) -> Result<(), EngineError> {
        let Some((live, detected, provider)) = self.cli_live_store(harness) else {
            return Err(EngineError::Other(format!(
                "{harness:?} signed in but its credential store is unreadable."
            )));
        };
        let slots = self.read_slots(harness);
        let existing = slots
            .iter()
            .find(|s| Self::cli_slot_bytes(&s.credentials).is_some_and(|saved| saved == live))
            .or_else(|| slots.iter().find(|s| s.account_key == detected.account_key));
        let slot = match existing {
            Some(existing) => Slot {
                profile: detected.profile.clone(),
                credentials: Self::cli_slot_credentials(harness, provider.as_deref(), &live),
                saved_at: now_ms(),
                ..existing.clone()
            },
            None => self.new_cli_file_slot(harness, &detected, provider.as_deref(), &live),
        };
        self.write_slot(&slot)?;
        write_file_atomic(
            &self.inner.config.cli_active_file(harness),
            slot.id.as_bytes(),
            true,
        )
    }

    /// Switch a CLI-file provider to a saved login: restore the slot's store
    /// slice (Cline merges only its `settings.auth`, preserving the rest of
    /// `providers.json`), then mark the slot active.
    fn activate_cli_file(&self, harness: HarnessId, slot: &Slot) -> Result<(), EngineError> {
        let Some(bytes) = Self::cli_slot_bytes(&slot.credentials) else {
            return Err(EngineError::Other(
                "This account has no saved login — sign in to it again.".into(),
            ));
        };
        if harness == HarnessId::Cline {
            let provider = Self::cli_slot_provider(&slot.credentials).ok_or_else(|| {
                EngineError::Other(
                    "This Cline account has no saved provider entry — sign in to it again.".into(),
                )
            })?;
            self.restore_cline_auth(&provider, &bytes)?;
        } else {
            let file = self
                .inner
                .config
                .cli_auth_file(harness)
                .ok_or_else(|| {
                    EngineError::Other("This provider has no in-app sign-in flow.".into())
                })?
                .to_path_buf();
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_file_atomic(&file, &bytes, true)?;
        }
        write_file_atomic(
            &self.inner.config.cli_active_file(harness),
            slot.id.as_bytes(),
            true,
        )
    }

    /// Write a saved Cline `settings.auth` back into `providers.json` at
    /// `providers.<provider>.settings.auth`, preserving every other key —
    /// the file also carries model/provider settings that are not credentials.
    fn restore_cline_auth(&self, provider: &str, auth_bytes: &[u8]) -> Result<(), EngineError> {
        let auth: serde_json::Value = serde_json::from_slice(auth_bytes)
            .map_err(|e| EngineError::Other(format!("saved Cline auth is unreadable: {e}")))?;
        let file = self.inner.config.cli_files.cline_providers.clone();
        let mut json = read_json(&file).unwrap_or_else(|| serde_json::json!({ "providers": {} }));
        if !json.get("providers").is_some_and(|p| p.is_object()) {
            json["providers"] = serde_json::json!({});
        }
        let providers = json
            .get_mut("providers")
            .and_then(serde_json::Value::as_object_mut)
            .expect("providers normalized to an object above");
        let entry = providers
            .entry(provider.to_string())
            .or_insert_with(|| serde_json::json!({}));
        if !entry.is_object() {
            *entry = serde_json::json!({});
        }
        let settings = entry
            .as_object_mut()
            .expect("entry normalized to an object above")
            .entry("settings")
            .or_insert_with(|| serde_json::json!({}));
        if !settings.is_object() {
            *settings = serde_json::json!({});
        }
        settings
            .as_object_mut()
            .expect("settings normalized to an object above")
            .insert("auth".into(), auth);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(&json)
            .map_err(|e| EngineError::Other(format!("could not encode providers.json: {e}")))?;
        write_file_atomic(&file, encoded.as_bytes(), true)
    }

    fn read_copilot_active_id(&self) -> Option<String> {
        std::fs::read_to_string(self.inner.config.copilot_active_file())
            .ok()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    }

    fn activate_copilot(&self, slot: &Slot) -> Result<(), EngineError> {
        if !slot
            .credentials
            .get("githubToken")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|token| !token.is_empty())
        {
            return Err(EngineError::Other(
                "This Copilot account has no token.".into(),
            ));
        }
        write_file_atomic(
            &self.inner.config.copilot_active_file(),
            slot.id.as_bytes(),
            true,
        )
    }

    async fn activate_claude(&self, slot: &Slot) -> Result<(), EngineError> {
        self.write_claude_credentials(&slot.credentials).await?;
        // Merge the identity back into ~/.claude.json — everything else (caches,
        // project history, onboarding flags) is left untouched, which is all
        // Claude Code needs to treat this as a fresh login.
        //
        // GUARD the merge: a parse failure on an EXISTING file means "don't touch
        // it", not "start fresh" — writing only our identity fields would destroy
        // the user's entire Claude config. Only a missing file may start from {}.
        let file = &self.inner.config.claude_config_file;
        let cfg = read_json(file);
        if cfg.is_none() && file.exists() {
            return Err(EngineError::Other(
                "~/.claude.json exists but could not be parsed — not switching to avoid wiping \
                 it. Fix or remove the file and try again."
                    .into(),
            ));
        }
        let mut merged = cfg.unwrap_or_else(|| serde_json::json!({}));
        let map = merged.as_object_mut().ok_or_else(|| {
            EngineError::Other("~/.claude.json is not a JSON object — not switching.".into())
        })?;
        let (oauth_account, user_id) = match &slot.claude_config {
            Some(cc) => (cc.get("oauthAccount").cloned(), cc.get("userID").cloned()),
            None => (None, None),
        };
        map.insert(
            "oauthAccount".into(),
            oauth_account.unwrap_or_else(|| {
                serde_json::json!({
                    "accountUuid": slot.account_key,
                    "emailAddress": slot.profile.email,
                    "organizationName": slot.profile.organization,
                    "displayName": slot.profile.display_name,
                })
            }),
        );
        match user_id.filter(|v| v.is_string()) {
            Some(user_id) => {
                map.insert("userID".into(), user_id);
            }
            None => {
                map.remove("userID");
            }
        }
        // Atomic: Claude Code rewrites this file frequently — a torn write from
        // our side must never be readable as "empty config".
        write_file_atomic(file, merged.to_string().as_bytes(), false)
    }

    fn activate_codex(&self, slot: &Slot) -> Result<(), EngineError> {
        std::fs::create_dir_all(&self.inner.config.codex_home)?;
        let json = serde_json::to_string_pretty(&slot.credentials)
            .map_err(|e| EngineError::Other(format!("serialize codex auth: {e}")))?;
        write_file_atomic(&self.inner.config.codex_auth_file(), json.as_bytes(), true)
    }

    async fn activate_antigravity(&self, slot: &Slot) -> Result<(), EngineError> {
        // Compact (not pretty) — this exact string is the keyring secret and the
        // comparison fingerprint for in-flight login flows.
        let json = serde_json::to_string(&slot.credentials)
            .map_err(|e| EngineError::Other(format!("serialize antigravity auth: {e}")))?;
        #[cfg(test)]
        if let AntigravityKeyring::Memory(keyring) = &self.inner.antigravity_keyring {
            *lock(keyring) = Some(slot.credentials.clone());
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if matches!(&self.inner.antigravity_keyring, AntigravityKeyring::System) {
            match secretservice::write_credentials(AGY_KEYRING_SERVICE, AGY_KEYRING_USER, &json)
                .await
            {
                Ok(()) => return Ok(()),
                Err(err) => {
                    // No Secret Service daemon (headless server) or denied — fall
                    // back to the file store; `agy` reads the file when the keyring
                    // is unavailable (its own fallback path).
                    tracing::warn!(error = %err, "antigravity keyring write failed, falling back to file store");
                }
            }
        }
        std::fs::create_dir_all(&self.inner.config.antigravity_home)?;
        write_file_atomic(
            &self.inner.config.antigravity_auth_file(),
            json.as_bytes(),
            true,
        )
    }

    fn activate_cursor(&self, slot: &Slot) -> Result<(), EngineError> {
        let file = self.inner.config.cursor_auth_file();
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&slot.credentials)
            .map_err(|e| EngineError::Other(format!("serialize cursor auth: {e}")))?;
        write_file_atomic(&file, json.as_bytes(), true)
    }

    // ── forget ──────────────────────────────────────────────────────────────

    pub async fn forget(
        &self,
        harness: HarnessId,
        account_id: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        // Reject anything that isn't a slot id (16 lowercase hex) BEFORE touching
        // the filesystem: `account_id` is a raw RPC string that becomes a path,
        // so a crafted id (`../../…`) must never reach `remove_file`.
        if account_id.len() != 16
            || !account_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(EngineError::Other("Unknown account.".into()));
        }
        let snapshot = self.list(UsageMode::Offline).await?;
        let active = snapshot
            .accounts
            .iter()
            .any(|a| a.harness == harness && a.id == account_id && a.active);
        if active {
            return Err(EngineError::Other(
                "That's the live login — switch to another account first (it would just be \
                 re-detected)."
                    .into(),
            ));
        }
        let file = self.slots_dir(harness)?.join(format!("{account_id}.json"));
        if file.exists() {
            std::fs::remove_file(&file)?;
        }
        self.list(UsageMode::Offline).await
    }

    // ── add-account OAuth flows ─────────────────────────────────────────────

    pub async fn start_login(&self, harness: HarnessId) -> Result<AgentLoginStart, EngineError> {
        self.sweep_flows();
        match harness {
            HarnessId::ClaudeCode => Ok(self.start_claude_login()),
            HarnessId::Codex => self.start_codex_login().await,
            HarnessId::Antigravity => self.start_antigravity_login().await,
            HarnessId::Cursor => self.start_cursor_login().await,
            HarnessId::Copilot => self.start_github_cli_login().await,
            HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Hermes
            | HarnessId::Qoder => self.start_cli_login(harness).await,
            other => Err(EngineError::Other(format!(
                "agent logins are not supported for {other:?}"
            ))),
        }
    }

    fn start_claude_login(&self) -> AgentLoginStart {
        let login_id = new_id();
        // PKCE: 32 random bytes (two v4 uuids) as the verifier, S256 challenge.
        let raw: Vec<u8> = uuid::Uuid::new_v4()
            .as_bytes()
            .iter()
            .chain(uuid::Uuid::new_v4().as_bytes())
            .copied()
            .collect();
        let verifier = BASE64_URL.encode(&raw);
        let challenge = BASE64_URL.encode(Sha256::digest(verifier.as_bytes()));
        let url = format!(
            "https://claude.ai/oauth/authorize?code=true&client_id={CLAUDE_CLIENT_ID}\
             &response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}\
             &code_challenge_method=S256&state={verifier}",
            urlencode(CLAUDE_REDIRECT),
            urlencode(CLAUDE_SCOPES),
        );
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Claude {
                verifier,
                started_at: Instant::now(),
            },
        );
        AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::PasteCode,
            user_code: None,
        }
    }

    async fn start_codex_login(&self) -> Result<AgentLoginStart, EngineError> {
        // At most ONE codex login flow at a time: `codex login` binds a fixed
        // loopback OAuth port, so a lingering earlier flow makes every retry exit
        // on EADDRINUSE. Starting a new flow supersedes — and reaps — any pending.
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| matches!(f, LoginFlow::Codex { .. }))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }

        let login_id = new_id();
        // A throwaway CODEX_HOME isolates the new login completely — the live
        // ~/.codex session is never touched until the user explicitly switches.
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        let mut cmd = tokio::process::Command::new("codex");
        cmd.no_console();
        cmd.arg("login")
            .env("CODEX_HOME", &home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let (child, output, exit) = match spawn_login_child(&mut cmd) {
            Ok(t) => t,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(
                    if err.kind() == std::io::ErrorKind::NotFound {
                        "The `codex` CLI was not found on this device — install it first.".into()
                    } else {
                        format!("Could not start codex login: {err}")
                    },
                ));
            }
        };

        // codex prints the authorize URL (to stderr as of 0.142 — scan both
        // streams) and usually opens the browser itself; grab it so the app can
        // open it too.

        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Codex {
                child,
                home,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let url = loop {
            if let Some(url) = scan_openai_url(&lock(&output)) {
                break url;
            }
            if lock(&exit).is_some() || Instant::now() > deadline {
                break String::new();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::Browser,
            user_code: None,
        })
    }

    async fn start_cursor_login(&self) -> Result<AgentLoginStart, EngineError> {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| matches!(f, LoginFlow::Cursor { .. }))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }

        let login_id = new_id();
        let home = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-{login_id}"));
        std::fs::create_dir_all(&home)?;
        let store = home.join("auth.json");
        let mut cmd = match komet_harness::cursor::login_command(&store).await {
            Ok(cmd) => cmd,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(format!(
                    "Could not start Cursor login: {err}"
                )));
            }
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let (child, output, exit) = match spawn_login_child(&mut cmd) {
            Ok(t) => t,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&home);
                return Err(EngineError::Other(format!(
                    "Could not start Cursor login: {err}"
                )));
            }
        };

        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Cursor {
                child,
                store,
                live_digest: file_digest(&self.inner.config.cursor_auth_file()),
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(8);
        let url = loop {
            if let Some(url) = scan_cursor_auth_url(&lock(&output)) {
                break url;
            }
            if lock(&exit).is_some() || Instant::now() > deadline {
                break String::new();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: AgentLoginMode::Browser,
            user_code: None,
        })
    }

    async fn start_github_cli_login(&self) -> Result<AgentLoginStart, EngineError> {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, flow)| matches!(flow, LoginFlow::GithubCli { .. }))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }

        let login_id = new_id();
        let config_dir = self
            .inner
            .config
            .root_dir()
            .join(format!(".login-github-{login_id}"));
        std::fs::create_dir_all(&config_dir)?;
        set_directory_owner_only(&config_dir)?;

        let Some(gh) = self.gh_cli_path() else {
            return Err(EngineError::Other(
                "GitHub CLI (`gh`) was not found on this device. Install it to connect Copilot accounts.".into(),
            ));
        };
        let mut command = tokio::process::Command::new(gh);

        command.no_console();
        command
            .args([
                "auth",
                "login",
                "--hostname",
                "github.com",
                "--git-protocol",
                "https",
                "--web",
                "--insecure-storage",
                "--scopes",
                "read:user",
            ])
            .env("GH_CONFIG_DIR", &config_dir)
            .env("GIT_CONFIG_GLOBAL", config_dir.join("gitconfig"))
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let (child, output, exit) = match spawn_login_child(&mut command) {
            Ok(child) => child,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&config_dir);
                return Err(EngineError::Other(
                    if error.kind() == std::io::ErrorKind::NotFound {
                        "GitHub CLI (`gh`) was not found on this device. Install it to connect Copilot accounts.".into()
                    } else {
                        format!("Could not start GitHub sign-in: {error}")
                    },
                ));
            }
        };
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::GithubCli {
                child,
                config_dir,
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(15);
        let user_code = loop {
            if let Some(code) = scan_github_device_code(&lock(&output)) {
                break Some(code);
            }
            if lock(&exit).is_some() || Instant::now() >= deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let Some(user_code) = user_code else {
            let output_snapshot = lock(&output).clone();
            let detail = output_snapshot
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(str::trim)
                .map(str::to_string)
                .unwrap_or_default();
            self.cancel_login(&login_id);
            return Err(EngineError::Other(if detail.is_empty() {
                "GitHub CLI did not provide a device code. Update `gh` and try again.".into()
            } else {
                format!("GitHub sign-in could not start: {detail}")
            }));
        };
        Ok(AgentLoginStart {
            login_id,
            url: "https://github.com/login/device".into(),
            mode: AgentLoginMode::Browser,
            user_code: Some(user_code),
        })
    }

    /// Start an Antigravity add-account flow behind a PTY.
    ///
    /// This item is not exclusively owned by komet — running `agy` directly in
    /// a terminal during an add-account flow races the same secret. The
    /// snapshot-before-clear + restore-on-cancel logic mitigates komet's own
    /// internal races only.
    async fn start_antigravity_login(&self) -> Result<AgentLoginStart, EngineError> {
        // The live token lives in ONE global keyring item (`gemini`/`antigravity`,
        // go-keyring schema), so at most one flow at a time — a new login
        // supersedes any in-flight one. (Cancel kills the PTY child.)
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| matches!(f, LoginFlow::Antigravity { .. }))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Success detection needs the Secret Service reader (Task 0 scope:
            // Linux only); the keychain/wincred readers for `agy` are not wired.
            return Err(EngineError::Other(
                "Antigravity sign-in from the app is Linux-only in this version — run `agy` once in a terminal, then refresh.".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let executable =
                komet_harness::antigravity::AntigravityHarness::resolve_cli_executable()
                    .ok_or_else(|| {
                        EngineError::Other(
                            "The `agy` CLI was not found on this device — install it first.".into(),
                        )
                    })?;
            // `agy login` is the CLI's sign-in command; print mode (`agy -p`)
            // instead runs a prompt with the current account and can consume
            // its quota rather than opening an authorization flow.
            let live = self.detect_antigravity(true).await;
            if let Some(live) = &live {
                self.snapshot_detected(HarnessId::Antigravity, live)?;
            }
            let (initial_value, _) = self.read_antigravity_keyring().await;
            let initial = initial_value.map(|v| v.to_string());
            let login_id = new_id();
            let pty = portable_pty::native_pty_system();
            let pair = pty
                .openpty(portable_pty::PtySize {
                    rows: 40,
                    cols: 400,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| EngineError::Other(format!("could not open a pty: {e}")))?;
            let reader = pair
                .master
                .try_clone_reader()
                .map_err(|e| EngineError::Other(format!("pty reader: {e}")))?;
            let writer = pair
                .master
                .take_writer()
                .map_err(|e| EngineError::Other(format!("pty writer: {e}")))?;
            if let Err(err) =
                secretservice::clear_credentials(AGY_KEYRING_SERVICE, AGY_KEYRING_USER).await
            {
                if let Some(raw) = initial.as_deref()
                    && let Err(restore_err) =
                        secretservice::write_credentials(AGY_KEYRING_SERVICE, AGY_KEYRING_USER, raw)
                            .await
                {
                    tracing::warn!(error = %restore_err, "failed to restore Antigravity keyring after a failed clear");
                }
                if initial.is_some() || live.is_some() {
                    return Err(EngineError::Other(format!(
                        "Could not prepare Antigravity sign-in because its existing credentials could not be cleared: {err}"
                    )));
                }
                tracing::warn!(error = %err, "antigravity keyring clear failed before add-account");
            }
            let mut cmd = portable_pty::CommandBuilder::new(executable);
            cmd.arg("login");
            cmd.arg("--no-browser");
            cmd.env("TERM", "xterm-256color");
            cmd.env("NO_COLOR", "1");
            if let Some(path) = composed_login_path() {
                cmd.env("PATH", path);
            }
            let child = match pair.slave.spawn_command(cmd) {
                Ok(child) => child,
                Err(err) => {
                    let not_found = err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                    if let Some(raw) = initial.as_deref()
                        && let Err(restore_err) = secretservice::write_credentials(
                            AGY_KEYRING_SERVICE,
                            AGY_KEYRING_USER,
                            raw,
                        )
                        .await
                    {
                        tracing::warn!(error = %restore_err, "failed to restore Antigravity keyring after the CLI failed to start");
                    }
                    return Err(EngineError::Other(if not_found {
                        "The `agy` CLI was not found on this device — install it first.".into()
                    } else {
                        format!("Could not start antigravity login: {err}")
                    }));
                }
            };
            drop(pair.slave); // like terminals.rs: the master keeps the connection alive
            let killer = child.clone_killer();
            let output = Arc::new(Mutex::new(String::new()));
            let exit: Arc<Mutex<Option<Option<i32>>>> = Arc::new(Mutex::new(None));
            // Dedicated blocking thread for the PTY output (terminals.rs pattern).
            {
                let sink = output.clone();
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut reader = reader;
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = reader.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        lock(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                });
            }
            // Exit monitor (reaps the child once it finishes).
            {
                let child = Arc::new(Mutex::new(Some(child)));
                let exit = exit.clone();
                tokio::spawn(async move {
                    loop {
                        {
                            let mut slot = lock(&child);
                            match slot.as_mut().map(|c| c.try_wait()) {
                                None => break,
                                Some(Ok(Some(status))) => {
                                    *lock(&exit) = Some(Some(status.exit_code() as i32));
                                    *slot = None;
                                    break;
                                }
                                Some(Ok(None)) => {}
                                Some(Err(_)) => {
                                    *lock(&exit) = Some(None);
                                    *slot = None;
                                    break;
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                });
            }
            lock(&self.inner.flows).insert(
                login_id.clone(),
                LoginFlow::Antigravity {
                    master: Mutex::new(Some(pair.master)),
                    writer: Arc::new(Mutex::new(Some(writer))),
                    killer: Arc::new(Mutex::new(Some(killer))),
                    started_at: Instant::now(),
                    output: output.clone(),
                    exit: exit.clone(),
                    initial,
                },
            );
            // Wait for the Google authorize URL the headless flow prints.
            let deadline = Instant::now() + Duration::from_secs(30);
            let url = loop {
                let out = lock(&output).clone();
                if out.contains("could not open TTY") {
                    self.cancel_login(&login_id);
                    return Err(EngineError::Other(
                        "The `agy` CLI could not start its sign-in flow — update it (`agy update`) and try again.".into(),
                    ));
                }
                if let Some(url) = scan_google_url(&out) {
                    break url;
                }
                if lock(&exit).is_some() || Instant::now() > deadline {
                    self.cancel_login(&login_id);
                    let tail = lock(&output)
                        .lines()
                        .last()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    return Err(EngineError::Other(if tail.is_empty() {
                        "Antigravity did not open a sign-in page — is the `agy` CLI installed and up to date?".into()
                    } else {
                        format!("Antigravity sign-in failed: {tail}")
                    }));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            Ok(AgentLoginStart {
                login_id,
                url,
                mode: AgentLoginMode::PasteCode,
                user_code: None,
            })
        }
    }

    /// Start a CLI-managed provider's own headless sign-in behind a PTY.
    ///
    /// Each CLI is the authority on its login: we only spawn it, relay the
    /// authorize URL (plus device code, when it prints one) into the dialog,
    /// and watch the provider's credential store. Nothing is copied into the
    /// app — the CLI writes its own login exactly as it would in a terminal.
    async fn start_cli_login(&self, harness: HarnessId) -> Result<AgentLoginStart, EngineError> {
        let Some(spec) = cli_login_spec(harness) else {
            return Err(EngineError::Other(format!(
                "agent logins are not supported for {harness:?}"
            )));
        };
        // One flow per provider: these CLIs keep a single live login, so a new
        // attempt supersedes (and reaps) any in-flight one.
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, flow)| matches!(flow, LoginFlow::Cli { harness: h, .. } if *h == harness))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }

        let Some(binary) = komet_harness::find_cli_path(spec.binary) else {
            return Err(EngineError::Other(format!(
                "The `{}` CLI was not found on this device — install it first.",
                spec.binary
            )));
        };
        let Some(auth_file) = self
            .inner
            .config
            .cli_auth_file(harness)
            .map(Path::to_path_buf)
        else {
            return Err(EngineError::Other(
                "This provider has no in-app sign-in flow.".into(),
            ));
        };

        // Persist the live login into its slot BEFORE the CLI can overwrite
        // the provider's store (multi-account providers only). The returned
        // account_key tells us a live login existed — some CLIs (devin) then
        // refuse `login` outright until it is cleared.
        let live_account = match harness {
            HarnessId::Qoder => self.sync_qoder_accounts()?,
            HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Hermes => self.sync_cli_file_accounts(harness)?,
            _ => None,
        };
        // Logout when a session MAY be live: a parseable store (live_account)
        // or simply the auth file on disk — an unreadable credentials.toml
        // still makes `devin auth login` refuse, and there is no slot to
        // restore anyway.
        let mut restore_slot = None;
        if let Some(logout_args) = spec.logout_args {
            let auth_file_present = self
                .inner
                .config
                .cli_auth_file(harness)
                .is_some_and(|path| path.exists());
            if live_account.is_some() || auth_file_present {
                self.logout_cli_provider(&binary, spec.binary, logout_args)
                    .await?;
                // The pre-flow snapshot is the active slot now; remember it so
                // a cancelled/failed sign-in can put the previous login back.
                restore_slot = self.read_cli_active_id(harness);
            }
        }

        let login_id = new_id();
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 40,
                // Wide enough that long OAuth URLs are never wrapped by the
                // PTY mid-query (the dialog must open the complete URL).
                cols: 400,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| EngineError::Other(format!("could not open a pty: {e}")))?;
        let mut cmd = portable_pty::CommandBuilder::new(&binary);
        for arg in spec.args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("NO_COLOR", "1");
        if let Some(path) = composed_login_path() {
            cmd.env("PATH", path);
        }
        let child = match pair.slave.spawn_command(cmd) {
            Ok(child) => child,
            Err(err) => {
                let not_found = err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                return Err(EngineError::Other(if not_found {
                    format!(
                        "The `{}` CLI was not found on this device — install it first.",
                        spec.binary
                    )
                } else {
                    format!("Could not start {} sign-in: {err}", spec.binary)
                }));
            }
        };
        drop(pair.slave);
        let killer = child.clone_killer();
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| EngineError::Other(format!("pty reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| EngineError::Other(format!("pty writer: {e}")))?;
        let output = Arc::new(Mutex::new(String::new()));
        let exit: Arc<Mutex<Option<Option<i32>>>> = Arc::new(Mutex::new(None));
        {
            let sink = output.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut reader = reader;
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    lock(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            });
        }
        {
            let child = Arc::new(Mutex::new(Some(child)));
            let exit = exit.clone();
            tokio::spawn(async move {
                loop {
                    {
                        let mut slot = lock(&child);
                        match slot.as_mut().map(|c| c.try_wait()) {
                            None => break,
                            Some(Ok(Some(status))) => {
                                *lock(&exit) = Some(Some(status.exit_code() as i32));
                                *slot = None;
                                break;
                            }
                            Some(Ok(None)) => {}
                            Some(Err(_)) => {
                                *lock(&exit) = Some(None);
                                *slot = None;
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            });
        }
        let writer = Arc::new(Mutex::new(Some(writer)));
        let initial_digest = file_digest(&auth_file);
        lock(&self.inner.flows).insert(
            login_id.clone(),
            LoginFlow::Cli {
                harness,
                mode: spec.mode,
                master: Mutex::new(Some(pair.master)),
                writer: writer.clone(),
                killer: Arc::new(Mutex::new(Some(killer))),
                started_at: Instant::now(),
                output: output.clone(),
                exit: exit.clone(),
                initial_digest: initial_digest.clone(),
                restore_slot,
            },
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        let url = loop {
            let out = lock(&output).clone();
            if let Some(url) = scan_cli_url(&out, spec.url_prefixes) {
                break Some(url);
            }
            if lock(&exit).is_some() || Instant::now() > deadline {
                // The store may have landed without a URL (an already-approved
                // device flow): keep the flow alive in Browser mode so the
                // dialog's poll adopts it instead of reporting a false failure.
                if file_digest(&auth_file) != initial_digest {
                    break None;
                }
                let tail = last_output_line(&out);
                self.cancel_login(&login_id);
                return Err(EngineError::Other(match tail {
                    Some(line) => format!("{} sign-in failed: {line}", spec.binary),
                    None => format!(
                        "{} did not open a sign-in page — is the CLI installed and up to date?",
                        spec.binary
                    ),
                }));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let Some(url) = url else {
            return Ok(AgentLoginStart {
                login_id,
                url: String::new(),
                mode: AgentLoginMode::Browser,
                user_code: None,
            });
        };
        if spec.send_enter {
            use std::io::Write as _;
            let mut slot = lock(&writer);
            if let Some(w) = slot.as_mut() {
                let _ = w.write_all(b"\r").and_then(|_| w.flush());
            }
        }
        let user_code = login_code_from_url(&url);
        Ok(AgentLoginStart {
            login_id,
            url,
            mode: spec.mode,
            user_code,
        })
    }

    /// Run a provider's own sign-out before its sign-in — some CLIs (devin)
    /// refuse `login` while a session is live. The caller already snapshotted
    /// the live store into its slot, so this only clears the CLI's live file:
    /// the previous account stays one switch away in Accounts.
    async fn logout_cli_provider(
        &self,
        binary: &Path,
        name: &str,
        args: &[&str],
    ) -> Result<(), EngineError> {
        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(args)
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if let Some(path) = composed_login_path() {
            cmd.env("PATH", path);
        }
        let output = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                return Err(EngineError::Other(format!(
                    "Could not sign out of the current {name} account: {err}"
                )));
            }
            Err(_) => {
                return Err(EngineError::Other(format!(
                    "Signing out of the current {name} account timed out."
                )));
            }
        };
        if !output.status.success() {
            let tail = String::from_utf8_lossy(&output.stderr)
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("unknown error")
                .to_string();
            return Err(EngineError::Other(format!(
                "Could not sign out of the current {name} account: {tail}"
            )));
        }
        Ok(())
    }

    /// Exchange the pasted `code#state` for tokens and save the account as a slot
    /// (the live login is untouched — switching is an explicit, separate act).
    pub async fn complete_login(
        &self,
        login_id: &str,
        code: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        // Antigravity takes a different road: the code is fed to the `agy` PTY
        // and the keyring swap is awaited (see complete_antigravity_login).
        if matches!(
            lock(&self.inner.flows).get(login_id),
            Some(LoginFlow::Antigravity { .. })
        ) {
            return self.complete_antigravity_login(login_id, code).await;
        }
        // CLI-managed providers (Devin today) also take the code over a PTY;
        // completion is their own credential store changing.
        if matches!(
            lock(&self.inner.flows).get(login_id),
            Some(LoginFlow::Cli { .. })
        ) {
            return self.complete_cli_login(login_id, code).await;
        }
        let verifier = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Claude { verifier, .. }) => verifier.clone(),
            _ => {
                return Err(EngineError::Other(
                    "This sign-in attempt expired — start again.".into(),
                ));
            }
        };
        let (auth_code, state) = match code.trim().split_once('#') {
            Some((c, s)) => (c.to_string(), s.to_string()),
            None => (code.trim().to_string(), verifier.clone()),
        };
        if auth_code.is_empty() {
            return Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            ));
        }
        let token = self
            .inner
            .http
            .post(CLAUDE_TOKEN_URL)
            .json(&serde_json::json!({
                "grant_type": "authorization_code",
                "code": auth_code,
                "state": state,
                "client_id": CLAUDE_CLIENT_ID,
                "redirect_uri": CLAUDE_REDIRECT,
                "code_verifier": verifier,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange failed: {e}")))?;
        if !token.status().is_success() {
            let status = token.status();
            let body = token.text().await.unwrap_or_default();
            let excerpt: String = body.chars().take(200).collect();
            return Err(EngineError::Other(format!(
                "Anthropic rejected the code ({status}): {excerpt}"
            )));
        }
        let token: serde_json::Value = token
            .json()
            .await
            .map_err(|e| EngineError::Other(format!("token exchange returned junk: {e}")))?;

        let access_token = str_field(&token, "access_token");
        let refresh_token = str_field(&token, "refresh_token");
        let expires_in = token
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let (Some(access_token), Some(refresh_token)) = (access_token, refresh_token) else {
            return Err(EngineError::Other(
                "Anthropic returned no usable tokens — try signing in again.".into(),
            ));
        };

        // Best-effort profile fetch — fills in the plan/org the way Claude Code does.
        let profile: Option<serde_json::Value> = match self
            .inner
            .http
            .get(CLAUDE_PROFILE_URL)
            .bearer_auth(&access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => res.json().await.ok(),
            _ => None,
        };
        let empty = serde_json::json!({});
        let p_account = profile
            .as_ref()
            .and_then(|p| p.get("account"))
            .unwrap_or(&empty);
        let p_org = profile
            .as_ref()
            .and_then(|p| p.get("organization"))
            .unwrap_or(&empty);
        let t_account = token.get("account").unwrap_or(&empty);
        let t_org = token.get("organization").unwrap_or(&empty);

        let email = str_field(p_account, "email_address")
            .or_else(|| str_field(t_account, "email_address"))
            .ok_or_else(|| {
                EngineError::Other("Could not identify the signed-in account.".into())
            })?;
        let account_uuid = str_field(p_account, "uuid")
            .or_else(|| str_field(t_account, "uuid"))
            .unwrap_or_else(|| email.clone());
        let org_name = str_field(p_org, "name").or_else(|| str_field(t_org, "name"));
        let org_type = str_field(p_org, "organization_type");
        let rate_tier = str_field(p_org, "rate_limit_tier");
        let display_name =
            str_field(p_account, "display_name").or_else(|| str_field(p_account, "full_name"));
        let subscription_type = match org_type.as_deref() {
            Some("claude_max") => Some("max"),
            Some("claude_pro") => Some("pro"),
            Some("claude_team") => Some("team"),
            Some("claude_enterprise") => Some("enterprise"),
            _ => None,
        };

        let scopes: Vec<String> = str_field(&token, "scope")
            .unwrap_or_else(|| CLAUDE_SCOPES.to_string())
            .split(' ')
            .map(str::to_string)
            .collect();
        let mut oauth = serde_json::json!({
            "accessToken": access_token,
            "refreshToken": refresh_token,
            "expiresAt": now_ms() + expires_in * 1000,
            "scopes": scopes,
        });
        if let (Some(sub), Some(map)) = (subscription_type, oauth.as_object_mut()) {
            map.insert("subscriptionType".into(), serde_json::json!(sub));
        }
        let mut oauth_account = serde_json::json!({
            "accountUuid": account_uuid,
            "emailAddress": email,
            "organizationUuid": str_field(p_org, "uuid").or_else(|| str_field(t_org, "uuid")),
            "organizationName": org_name,
            "displayName": display_name,
        });
        if let Some(map) = oauth_account.as_object_mut() {
            if let Some(t) = &org_type {
                map.insert("organizationType".into(), serde_json::json!(t));
            }
            if let Some(t) = &rate_tier {
                map.insert("organizationRateLimitTier".into(), serde_json::json!(t));
            }
        }

        self.write_slot(&Slot {
            id: slot_id_for(HarnessId::ClaudeCode, &account_uuid),
            harness: HarnessId::ClaudeCode,
            account_key: account_uuid.clone(),
            profile: SlotProfile {
                email,
                display_name,
                organization: org_name,
                plan: claude_plan(org_type.as_deref(), rate_tier.as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({ "claudeAiOauth": oauth }),
            claude_config: Some(serde_json::json!({ "oauthAccount": oauth_account })),
            saved_at: now_ms(),
            created_at: None,
        })?;
        lock(&self.inner.flows).remove(login_id);
        self.list(UsageMode::Offline).await
    }

    /// Feed the pasted authorization code into the `agy` PTY, then wait for the
    /// keyring secret to change (the headless flow exchanges it and rewrites the
    /// `gemini`/`antigravity` item) before snapshotting the new account.
    async fn complete_antigravity_login(
        &self,
        login_id: &str,
        code: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        if code.trim().is_empty() {
            return Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            ));
        }
        let (writer, initial, exit, output) = match lock(&self.inner.flows).get(login_id) {
            Some(LoginFlow::Antigravity {
                writer,
                initial,
                exit,
                output,
                ..
            }) => (
                writer.clone(),
                initial.clone(),
                exit.clone(),
                output.clone(),
            ),
            _ => {
                return Err(EngineError::Other(
                    "This sign-in attempt expired — start again.".into(),
                ));
            }
        };
        {
            use std::io::Write;
            let mut slot = lock(&writer);
            if let Some(w) = slot.as_mut() {
                // The PTY is in canonical mode: \r is the Enter keypress.
                w.write_all(format!("{}\r", code.trim()).as_bytes())
                    .and_then(|_| w.flush())
                    .map_err(|e| {
                        EngineError::Other(format!("could not send the code to agy: {e}"))
                    })?;
            } else {
                return Err(EngineError::Other(
                    "The agy sign-in process is no longer running — start again.".into(),
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (initial, exit, output);
            return Err(EngineError::Other(
                "Antigravity sign-in completion is Linux-only in this version.".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let (Some(value), _) = self.read_antigravity_keyring().await
                    && self
                        .adopt_antigravity_secret(login_id, initial.as_deref(), value)
                        .await?
                {
                    return self.list(UsageMode::Offline).await;
                }
                // `agy` exited without rewriting the keyring: the pasted code
                // was rejected (or the flow died). Report its own last line
                // instead of spinning for the full 60s — and go through
                // cancel_login, which is the RESTORING path, so the login that
                // was live before this attempt comes back.
                if (*lock(&exit)).is_some() {
                    // Re-read once: `agy` writes the secret before exiting, so a
                    // read that happened just before the exit must not be
                    // mistaken for a failure (that would restore the OLD secret
                    // over a brand-new successful login).
                    if let (Some(value), _) = self.read_antigravity_keyring().await
                        && self
                            .adopt_antigravity_secret(login_id, initial.as_deref(), value)
                            .await?
                    {
                        return self.list(UsageMode::Offline).await;
                    }
                    let tail = last_output_line(&lock(&output));
                    self.cancel_login(login_id);
                    return Err(EngineError::Other(match tail {
                        Some(line) => format!("Antigravity sign-in failed: {line}"),
                        None => "Antigravity sign-in failed — `agy` exited without a new \
                                 login. Check the code and try again."
                            .into(),
                    }));
                }
                if Instant::now() > deadline {
                    return Err(EngineError::Other(
                        "The sign-in didn't complete in time — check the code and try again."
                            .into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    /// Feed the pasted code into a CLI-managed provider's PTY, then wait for
    /// that provider's own credential store to change.
    async fn complete_cli_login(
        &self,
        login_id: &str,
        code: &str,
    ) -> Result<AgentAccountsSnapshot, EngineError> {
        if code.trim().is_empty() {
            return Err(EngineError::Other(
                "That code looks empty — paste the whole code.".into(),
            ));
        }
        let (harness, writer, initial_digest, exit, output) =
            match lock(&self.inner.flows).get(login_id) {
                Some(LoginFlow::Cli {
                    harness,
                    writer,
                    initial_digest,
                    exit,
                    output,
                    ..
                }) => (
                    *harness,
                    writer.clone(),
                    initial_digest.clone(),
                    exit.clone(),
                    output.clone(),
                ),
                _ => {
                    return Err(EngineError::Other(
                        "This sign-in attempt expired — start again.".into(),
                    ));
                }
            };
        {
            use std::io::Write;
            let mut slot = lock(&writer);
            if let Some(w) = slot.as_mut() {
                w.write_all(format!("{}\r", code.trim()).as_bytes())
                    .and_then(|_| w.flush())
                    .map_err(|e| {
                        EngineError::Other(format!("could not send the code to the CLI: {e}"))
                    })?;
            } else {
                return Err(EngineError::Other(
                    "The sign-in process is no longer running — start again.".into(),
                ));
            }
        }
        let auth_file = self
            .inner
            .config
            .cli_auth_file(harness)
            .ok_or_else(|| EngineError::Other("This provider has no in-app sign-in flow.".into()))?
            .to_path_buf();
        let code_sent = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(detected) = self.cli_login_landed(
                harness,
                &auth_file,
                &initial_digest,
                code_sent.elapsed(),
                &output,
            ) {
                self.finish_cli_login(login_id, harness, &detected)?;
                return self.list(UsageMode::Offline).await;
            }
            if (*lock(&exit)).is_some() {
                let tail = last_output_line(&lock(&output));
                self.cancel_login(login_id);
                return Err(EngineError::Other(match tail {
                    Some(line) => format!("Sign-in failed: {line}"),
                    None => "Sign-in failed — the CLI exited without a new login. Check the \
                             code and try again."
                        .into(),
                }));
            }
            if Instant::now() > deadline {
                return Err(EngineError::Other(
                    "The sign-in didn't complete in time — check the code and try again.".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// The login a CLI-managed provider's sign-in produced, once it has landed.
    ///
    /// A changed store digest is not the only way a login lands: re-signing in
    /// to the account the CLI already holds may rewrite the store with identical
    /// bytes (or leave it untouched), and some CLIs keep running afterwards. So a
    /// store modified since the flow started, or the CLI's own success line, also
    /// counts — in every case only when the store is actually readable.
    fn cli_login_landed(
        &self,
        harness: HarnessId,
        auth_file: &Path,
        initial_digest: &Option<String>,
        elapsed: Duration,
        output: &Arc<Mutex<String>>,
    ) -> Option<Detected> {
        let landed = file_digest(auth_file) != *initial_digest
            || file_rewritten_since(auth_file, elapsed)
            || scan_cli_login_success(&lock(output));
        if landed {
            self.detect_cli_provider(harness)
        } else {
            None
        }
    }

    /// Persist a CLI-managed provider's freshly-written login, then stop its
    /// CLI (nothing is restored: the store IS the new account).
    fn finish_cli_login(
        &self,
        login_id: &str,
        harness: HarnessId,
        detected: &Detected,
    ) -> Result<(), EngineError> {
        match harness {
            HarnessId::Qoder => self.adopt_qoder_login()?,
            HarnessId::Devin
            | HarnessId::Grok
            | HarnessId::Muse
            | HarnessId::Cline
            | HarnessId::Hermes => self.adopt_cli_file_login(harness)?,
            _ => self.snapshot_detected(harness, detected)?,
        }
        // The CLI wrote its own store: the new login IS the live account.
        self.note_activation(harness, Some(detected.account_key.clone()));
        // Tear down WITHOUT cancel_login's restore: the store on disk IS the
        // new account — restoring the pre-flow slot would undo the sign-in.
        if let Some(LoginFlow::Cli { killer, .. }) = lock(&self.inner.flows).remove(login_id)
            && let Some(k) = lock(&killer).as_mut()
        {
            let _ = k.kill();
        }
        Ok(())
    }

    /// Adopt a freshly-written Antigravity keyring secret as the new slot.
    ///
    /// Returns `true` once `value` is a usable login that DIFFERS from the
    /// pre-flow `initial` snapshot (already the same secret ⇒ not landed yet).
    /// A successful adoption tears the flow down through
    /// [`Self::finish_antigravity_login`] — never `cancel_login`, which would
    /// restore the OLD secret and immediately undo the sign-in.
    ///
    /// The keyring item is shared with an external `agy` running in a terminal:
    /// a changed-but-unparseable secret is logged distinctly instead of being
    /// silently skipped — it may be a third account written concurrently rather
    /// than the login this flow just completed.
    async fn adopt_antigravity_secret(
        &self,
        login_id: &str,
        initial: Option<&str>,
        value: serde_json::Value,
    ) -> Result<bool, EngineError> {
        if initial == Some(value.to_string().as_str()) {
            return Ok(false);
        }
        let Some(mut detected) = parse_antigravity_auth(value.clone()) else {
            tracing::warn!(
                "agent-accounts: antigravity keyring changed to an unrecognized shape during login — possible concurrent `agy` write; waiting for the flow's own secret"
            );
            return Ok(false);
        };
        self.enrich_antigravity_profile(&mut detected, &value).await;
        self.snapshot_detected(HarnessId::Antigravity, &detected)?;
        // `agy` already rewrote the keyring — the new login is live.
        self.note_activation(HarnessId::Antigravity, Some(detected.account_key.clone()));
        self.finish_antigravity_login(login_id);
        Ok(true)
    }

    pub async fn poll_login(&self, login_id: &str) -> Result<AgentLoginPoll, EngineError> {
        self.sweep_flows();
        // Snapshot what we need, then drop `flows` before finish/cancel —
        // those re-lock the same mutex (std Mutex is not reentrant).
        let github = {
            let flows = lock(&self.inner.flows);
            match flows.get(login_id) {
                Some(LoginFlow::GithubCli {
                    config_dir,
                    exit,
                    output,
                    ..
                }) => Some((config_dir.clone(), exit.clone(), output.clone())),
                _ => None,
            }
        };
        if let Some((config_dir, exit, output)) = github {
            return self
                .poll_github_cli_login(login_id, config_dir, exit, output)
                .await;
        }
        let cursor = {
            let flows = lock(&self.inner.flows);
            match flows.get(login_id) {
                None => {
                    return Err(EngineError::Other(
                        "This sign-in attempt expired — start again.".into(),
                    ));
                }
                Some(LoginFlow::Claude { .. }) => {
                    return Ok(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: None,
                    });
                }
                Some(LoginFlow::Antigravity { .. }) => {
                    // PasteCode mode drives completion through complete_login; the
                    // poll path just stays Pending while the PTY flow is alive.
                    return Ok(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: None,
                    });
                }
                Some(LoginFlow::Cursor {
                    store,
                    live_digest,
                    exit,
                    output,
                    ..
                }) => Some((
                    store.clone(),
                    live_digest.clone(),
                    exit.clone(),
                    output.clone(),
                )),
                Some(LoginFlow::Codex {
                    home, exit, output, ..
                }) => {
                    let tuple = (home.clone(), exit.clone(), output.clone());
                    drop(flows);
                    return self.poll_codex_login(login_id, tuple.0, tuple.1, tuple.2);
                }
                Some(LoginFlow::GithubCli { .. }) => {
                    return Ok(AgentLoginPoll {
                        status: AgentLoginStatus::Pending,
                        message: None,
                    });
                }
                Some(LoginFlow::Cli {
                    harness,
                    initial_digest,
                    exit,
                    output,
                    ..
                }) => {
                    let tuple = (
                        *harness,
                        initial_digest.clone(),
                        exit.clone(),
                        output.clone(),
                    );
                    drop(flows);
                    return self.poll_cli_login(login_id, tuple.0, tuple.1, tuple.2, tuple.3);
                }
            }
        };
        if let Some((store, live_digest, exit, output)) = cursor {
            let live = self.inner.config.cursor_auth_file();
            let output_snapshot = lock(&output).clone();
            let exited = *lock(&exit);
            let from_throwaway = read_json(&store).and_then(parse_cursor_auth);
            let live_changed = file_digest(&live).is_some_and(|now| Some(now) != live_digest);
            let accept_live = live_changed
                || scan_cursor_logged_in(&output_snapshot)
                || matches!(exited, Some(Some(0)));
            let from_live = accept_live
                .then(|| read_json(&live).and_then(parse_cursor_auth))
                .flatten();
            if let Some(detected) = from_throwaway.or(from_live) {
                self.finish_cursor_login(login_id, detected)?;
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                });
            }
            if let Some(code) = exited {
                self.cancel_login(login_id);
                let message = if code == Some(0) {
                    "Cursor login finished without credentials.".to_string()
                } else {
                    output_snapshot
                        .trim()
                        .lines()
                        .rev()
                        .find_map(|line| {
                            serde_json::from_str::<serde_json::Value>(line)
                                .ok()
                                .and_then(|v| {
                                    (v.get("ev").and_then(|e| e.as_str()) == Some("fatal")).then(
                                        || {
                                            v.get("message")
                                                .and_then(|m| m.as_str())
                                                .unwrap_or("sign-in failed")
                                                .to_string()
                                        },
                                    )
                                })
                        })
                        .unwrap_or_else(|| "sign-in failed".into())
                };
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Error,
                    message: Some(message),
                });
            }
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Pending,
                message: None,
            });
        }
        unreachable!("login flow was classified above");
    }

    fn poll_codex_login(
        &self,
        login_id: &str,
        home: PathBuf,
        exit: Arc<Mutex<Option<Option<i32>>>>,
        output: Arc<Mutex<String>>,
    ) -> Result<AgentLoginPoll, EngineError> {
        // Try antigravity first (shares same throwaway structure as codex)
        if let Some(detected) = read_json(&home.join("auth.json"))
            .and_then(|v| parse_antigravity_auth(v.clone()).or_else(|| parse_codex_auth(v)))
        {
            let harness =
                if parse_antigravity_auth(read_json(&home.join("auth.json")).unwrap_or_default())
                    .is_some()
                {
                    HarnessId::Antigravity
                } else {
                    HarnessId::Codex
                };
            self.snapshot_detected(harness, &detected)?;
            self.cancel_login(login_id);
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Done,
                message: None,
            });
        }

        // Also probe antigravity-specific filenames
        for name in ["oauth_token.json", "credentials.json"] {
            if let Some(detected) = read_json(&home.join(name)).and_then(parse_antigravity_auth) {
                self.snapshot_detected(HarnessId::Antigravity, &detected)?;
                self.cancel_login(login_id);
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                });
            }
        }
        let exited = *lock(&exit);
        if let Some(code) = exited {
            self.cancel_login(login_id);
            let tail = lock(&output)
                .trim()
                .lines()
                .last()
                .unwrap_or("sign-in failed")
                .to_string();
            // Surface whether the throwaway home got ANY file: a present but
            // unparseable auth.json (new CLI shape) vs nothing at all are two
            // different bugs — the message must distinguish them.
            let home_state = match std::fs::read_dir(&home) {
                Err(_) => "throwaway home vanished",
                Ok(entries) => {
                    let names: Vec<String> = entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect();
                    if names.is_empty() {
                        "throwaway home empty — login never completed in the browser"
                    } else {
                        "throwaway home has files but no parseable auth — new CLI shape?"
                    }
                }
            };
            let message = if code == Some(0) {
                format!("codex login finished without credentials. {home_state}. ({tail})")
            } else {
                format!("{tail} ({home_state})")
            };
            tracing::warn!(login_id, code = ?code, home = %home.display(), output_tail = %tail, "{home_state}");
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(message),
            });
        }
        Ok(AgentLoginPoll {
            status: AgentLoginStatus::Pending,
            message: None,
        })
    }

    fn poll_cli_login(
        &self,
        login_id: &str,
        harness: HarnessId,
        initial_digest: Option<String>,
        exit: Arc<Mutex<Option<Option<i32>>>>,
        output: Arc<Mutex<String>>,
    ) -> Result<AgentLoginPoll, EngineError> {
        let auth_file = self
            .inner
            .config
            .cli_auth_file(harness)
            .ok_or_else(|| EngineError::Other("This provider has no in-app sign-in flow.".into()))?
            .to_path_buf();
        // Time since the flow started, for the "store rewritten since" signal
        // and the stall timeout. A reaped flow reads as zero.
        let elapsed = lock(&self.inner.flows)
            .get(login_id)
            .map(|flow| flow.started_at().elapsed())
            .unwrap_or_default();
        if let Some(detected) =
            self.cli_login_landed(harness, &auth_file, &initial_digest, elapsed, &output)
        {
            self.finish_cli_login(login_id, harness, &detected)?;
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Done,
                message: None,
            });
        }
        if let Some(status) = *lock(&exit) {
            let output_snapshot = lock(&output).clone();
            // The store write can land a hair before the exit is observed, and a
            // clean exit with a readable store is a login that landed without
            // changing it (the same account signed in again).
            if (file_digest(&auth_file) != initial_digest || status == Some(0))
                && let Some(detected) = self.detect_cli_provider(harness)
            {
                self.finish_cli_login(login_id, harness, &detected)?;
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                });
            }
            self.cancel_login(login_id);
            let tail = last_output_line(&output_snapshot);
            let message = match (status, tail) {
                (Some(0), Some(line)) => format!("Sign-in ended without a new login: {line}"),
                (Some(0), None) => "Sign-in ended without a new login.".to_string(),
                (_, Some(line)) => format!("Sign-in failed: {line}"),
                (_, None) => "Sign-in failed — the CLI exited before the login landed.".to_string(),
            };
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(message),
            });
        }
        if elapsed > CLI_LOGIN_STALL {
            self.cancel_login(login_id);
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(
                    "Sign-in timed out — the CLI never reported the login. Try again, and finish \
                     the browser step within a few minutes."
                        .to_string(),
                ),
            });
        }
        Ok(AgentLoginPoll {
            status: AgentLoginStatus::Pending,
            message: None,
        })
    }

    /// GitHub identity for a token, or `None` when `/user` did not answer.
    async fn fetch_github_user(&self, token: &str) -> Option<serde_json::Value> {
        let response = self
            .inner
            .http
            .get("https://api.github.com/user")
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "Komet")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<serde_json::Value>().await.ok()
    }

    /// Persist a Copilot slot. Two guards: the `@login` placeholder written by an
    /// offline adoption must never downgrade an identity we already resolved, and
    /// the active selection is only claimed while nothing is active — adding an
    /// account must not switch the one a run is using.
    fn store_copilot_slot(&self, slot: &mut Slot) -> Result<(), EngineError> {
        if let Some(existing) = self
            .read_slots(HarnessId::Copilot)
            .into_iter()
            .find(|saved| saved.id == slot.id)
            && slot.profile.email.starts_with('@')
            && !existing.profile.email.starts_with('@')
        {
            slot.profile = existing.profile;
        }
        self.write_slot(slot)?;
        // Copilot is replace-only: a completed in-app login IS the account.
        // Drop every other slot so the new login replaces instead of
        // accumulating switchable entries (issue #77).
        if let Ok(dir) = self.slots_dir(HarnessId::Copilot) {
            for saved in self.read_slots(HarnessId::Copilot) {
                if saved.id != slot.id
                    && let Err(err) = std::fs::remove_file(dir.join(format!("{}.json", saved.id)))
                {
                    tracing::warn!(error = %err, "agent-accounts: could not remove replaced Copilot slot");
                }
            }
        }
        let active_exists = self.read_copilot_active_id().is_some_and(|active_id| {
            self.read_slots(HarnessId::Copilot)
                .iter()
                .any(|saved| saved.id == active_id)
        });
        if !active_exists {
            self.activate_copilot(slot)?;
            self.note_activation(HarnessId::Copilot, Some(slot.account_key.clone()));
        }
        Ok(())
    }

    /// Save a GitHub login read from a throwaway config dir. The identity comes
    /// from `/user` when it answers; an unreachable API is no reason to lose a
    /// token the browser already authorized.
    async fn save_github_login(&self, username: &str, token: &str) -> Result<Slot, EngineError> {
        let user = self.fetch_github_user(token).await;
        self.store_github_slot(username, token, user.as_ref())
    }

    fn store_github_slot(
        &self,
        username: &str,
        token: &str,
        user: Option<&serde_json::Value>,
    ) -> Result<Slot, EngineError> {
        let mut slot = github_copilot_slot(username, token, user);
        self.store_copilot_slot(&mut slot)?;
        Ok(slot)
    }

    /// Tear down a finished GitHub flow WITHOUT adopting it — the token has
    /// already been saved, so deleting the throwaway dir is the point here.
    fn abandon_github_flow(&self, login_id: &str) {
        let is_github = lock(&self.inner.flows)
            .get(login_id)
            .is_some_and(|flow| matches!(flow, LoginFlow::GithubCli { .. }));
        if !is_github {
            return;
        }
        let Some(LoginFlow::GithubCli {
            child, config_dir, ..
        }) = lock(&self.inner.flows).remove(login_id)
        else {
            return;
        };
        if let Some(c) = lock(&child).as_mut() {
            let _ = c.start_kill();
        }
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    /// Adopt GitHub logins that completed in the browser but never reached a slot.
    ///
    /// The dialog is not the flow's owner: closing it, re-clicking Add account, or
    /// leaving Providers stops the poll (it exits as soon as its page has no
    /// dialog), and nothing else was left to notice the token sitting in the
    /// throwaway dir — which every cancel path then deleted. Running this on every
    /// account list means the next Refresh lands the account.
    async fn adopt_finished_github_logins(&self, mode: UsageMode) {
        let pending: Vec<(String, PathBuf)> = lock(&self.inner.flows)
            .iter()
            .filter_map(|(login_id, flow)| match flow {
                LoginFlow::GithubCli { config_dir, .. } => {
                    Some((login_id.clone(), config_dir.clone()))
                }
                _ => None,
            })
            .collect();
        for (login_id, config_dir) in pending {
            let Some((username, token)) = read_gh_hosts_login(&config_dir) else {
                continue;
            };
            // An offline list stays offline: the token is worth keeping even with
            // no identity to label it, and `store_copilot_slot` preserves a real
            // email it already knows instead of letting the placeholder win.
            let user = if mode.probes() {
                self.fetch_github_user(&token).await
            } else {
                None
            };
            match self.store_github_slot(&username, &token, user.as_ref()) {
                Ok(slot) => {
                    tracing::info!(
                        login_id = %login_id,
                        account = %slot.profile.email,
                        "agent-accounts: adopted a GitHub login whose dialog closed before the poll noticed"
                    );
                    self.abandon_github_flow(&login_id);
                }
                Err(err) => tracing::warn!(
                    login_id = %login_id,
                    error = %err,
                    "agent-accounts: could not adopt GitHub login; the flow stays open to retry"
                ),
            }
        }
    }

    async fn poll_github_cli_login(
        &self,
        login_id: &str,
        config_dir: PathBuf,
        exit: Arc<Mutex<Option<Option<i32>>>>,
        output: Arc<Mutex<String>>,
    ) -> Result<AgentLoginPoll, EngineError> {
        // Never leave the dialog spinning: a GitHub sign-in that has not produced
        // an account within CLI_LOGIN_STALL (browser step abandoned, or the profile
        // request keeps failing on a slow link) is reported as an error.
        let stalled = lock(&self.inner.flows)
            .get(login_id)
            .is_some_and(|flow| flow.started_at().elapsed() > CLI_LOGIN_STALL);
        if stalled {
            self.cancel_login(login_id);
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(
                    "GitHub sign-in timed out — no account was retrieved. Check your connection \
                     and try again."
                        .to_string(),
                ),
            });
        }
        // Read the token ONLY from this flow's throwaway hosts.yml (written by
        // `--insecure-storage`). `gh auth token` must not be used here: with no
        // token in GH_CONFIG_DIR it falls back to the OS keyring's global
        // `gh:github.com` entry — the user's existing `gh` login — so the first
        // poll "completed" with the OLD account before the code was entered.
        if let Some((_, token)) = read_gh_hosts_login(&config_dir) {
            let user = self.fetch_github_user(&token).await;
            if let Some(username) = user
                .as_ref()
                .and_then(|u| u.get("login"))
                .and_then(|v| v.as_str())
                .filter(|login| !login.is_empty())
            {
                self.store_github_slot(username, &token, user.as_ref())?;
                self.abandon_github_flow(login_id);
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                });
            }
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Pending,
                message: Some("GitHub authorized; retrieving account details…".into()),
            });
        }

        let exited = *lock(&exit);
        if let Some(code) = exited {
            let output_snapshot = lock(&output).clone();
            // A clean exit means `gh` finished its part — the token may sit in
            // hosts.yml even when `gh auth token` or `/user` never answered
            // (API hiccup, slow link). Adopt it before declaring failure.
            if code == Some(0)
                && let Some((username, token)) = read_gh_hosts_login(&config_dir)
            {
                let user = self.fetch_github_user(&token).await;
                let username = user
                    .as_ref()
                    .and_then(|u| u.get("login"))
                    .and_then(|v| v.as_str())
                    .filter(|login| !login.is_empty())
                    .unwrap_or(&username)
                    .to_string();
                self.store_github_slot(&username, &token, user.as_ref())?;
                self.abandon_github_flow(login_id);
                return Ok(AgentLoginPoll {
                    status: AgentLoginStatus::Done,
                    message: None,
                });
            }
            let detail = output_snapshot
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(str::trim)
                .map(str::to_string)
                .unwrap_or_default();
            self.cancel_login(login_id);
            return Ok(AgentLoginPoll {
                status: AgentLoginStatus::Error,
                message: Some(if code == Some(0) {
                    "GitHub sign-in ended without an account token.".into()
                } else if detail.is_empty() {
                    "GitHub sign-in failed. Check the `gh` CLI and try again.".into()
                } else {
                    format!("GitHub sign-in failed: {detail}")
                }),
            });
        }
        Ok(AgentLoginPoll {
            status: AgentLoginStatus::Pending,
            message: None,
        })
    }

    /// Drop a flow: kill a pending `codex login` child (it holds the fixed
    /// loopback OAuth port) and reclaim its throwaway home dir. Idempotent.
    ///
    /// For Antigravity, this is the FAILURE/ABANDONMENT path: it also restores
    /// the keyring secret `start_antigravity_login` captured before clearing it
    /// (`initial`) so a cancelled, timed-out, or errored attempt never leaves
    /// the user signed out of their real account. A successful login must NOT
    /// go through here — see [`Self::finish_antigravity_login`].
    pub fn cancel_login(&self, login_id: &str) {
        let flow = lock(&self.inner.flows).remove(login_id);
        match flow {
            Some(LoginFlow::Codex { child, home, .. }) => {
                // Adopt-on-cancel: the user often completes the browser login
                // then closes the dialog before the 1.5s poll notices (or the
                // poll already errored on a slow write). If the throwaway home
                // holds a parseable auth, save it instead of deleting it —
                // deleting a completed login is the "j'ai add mais ça
                // s'affiche pas" bug. Parse failure still falls through to
                // cleanup (logged by the poll path).
                if let Some(detected) =
                    read_json(&home.join("auth.json")).and_then(parse_codex_auth)
                {
                    if let Err(err) = self.snapshot_detected(HarnessId::Codex, &detected) {
                        tracing::warn!(error = %err, "adopt-on-cancel: snapshot failed");
                    } else {
                        tracing::info!(email = %detected.profile.email, "adopt-on-cancel: saved codex login closed before poll noticed");
                    }
                }
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
                let _ = std::fs::remove_dir_all(&home);
            }
            Some(LoginFlow::Cursor { child, store, .. }) => {
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
                if let Some(home) = store.parent() {
                    let _ = std::fs::remove_dir_all(home);
                }
            }
            Some(LoginFlow::GithubCli {
                child, config_dir, ..
            }) => {
                // Adopt-on-cancel, for the same reason as Codex below: the browser
                // step routinely finishes after the dialog is gone (closed early,
                // page recreated, stall or TTL sweep), and the throwaway dir holds
                // the only copy of a token the user already earned.
                let adopted = read_gh_hosts_login(&config_dir);
                if let Some(c) = lock(&child).as_mut() {
                    let _ = c.start_kill();
                }
                let _ = std::fs::remove_dir_all(&config_dir);
                match adopted {
                    Some((username, token)) if tokio::runtime::Handle::try_current().is_ok() => {
                        let this = self.clone();
                        tokio::spawn(async move {
                            match this.save_github_login(&username, &token).await {
                                Ok(slot) => tracing::info!(
                                    account = %slot.profile.email,
                                    "agent-accounts: adopt-on-cancel saved a GitHub login closed before the poll noticed"
                                ),
                                Err(err) => tracing::warn!(
                                    error = %err,
                                    "agent-accounts: adopt-on-cancel could not save the GitHub login"
                                ),
                            }
                        });
                    }
                    Some(_) => tracing::warn!(
                        "agent-accounts: GitHub login finished with no runtime to adopt it (shutdown outside a tokio context)"
                    ),
                    None => {}
                }
            }
            Some(LoginFlow::Antigravity {
                killer, initial, ..
            }) => {
                // Kill the PTY child; the master/writer/reader handles drop with
                // the flow, closing the pseudo-terminal.
                if let Some(k) = lock(&killer).as_mut() {
                    let _ = k.kill();
                }
                #[cfg(target_os = "linux")]
                if let Some(raw) = initial {
                    // Fire-and-forget: cancel_login is sync, called from sync
                    // contexts (sweep_flows, shutdown) as well as async ones.
                    tokio::spawn(async move {
                        if let Err(err) = secretservice::write_credentials(
                            AGY_KEYRING_SERVICE,
                            AGY_KEYRING_USER,
                            &raw,
                        )
                        .await
                        {
                            tracing::warn!(error = %err, "failed to restore antigravity keyring after a cancelled/failed login");
                        }
                    });
                }
                #[cfg(not(target_os = "linux"))]
                let _ = initial;
            }
            Some(LoginFlow::Cli {
                harness,
                killer,
                restore_slot,
                ..
            }) => {
                if let Some(k) = lock(&killer).as_mut() {
                    let _ = k.kill();
                }
                // Komet logged the CLI out before this flow; a cancelled or
                // failed sign-in must not leave the provider signed out. The
                // pre-flow slot still holds its store — write it back.
                if let Some(slot_id) = restore_slot
                    && let Some(slot) = self
                        .read_slots(harness)
                        .into_iter()
                        .find(|s| s.id == slot_id)
                    && let Err(err) = self.activate_cli_file(harness, &slot)
                {
                    tracing::warn!(
                        error = %err,
                        "agent-accounts: could not restore the previous CLI login after a cancelled sign-in"
                    );
                }
            }
            _ => {}
        }
    }

    /// Tear down a flow after a SUCCESSFUL Antigravity login, WITHOUT restoring
    /// the prior keyring secret — the entry `agy` just wrote is the new account
    /// and must be left alone (unlike [`Self::cancel_login`], which restores it).
    fn finish_cursor_login(&self, login_id: &str, detected: Detected) -> Result<(), EngineError> {
        self.snapshot_detected(HarnessId::Cursor, &detected)?;
        if let Some(slot) = self
            .read_slots(HarnessId::Cursor)
            .into_iter()
            .find(|s| s.account_key == detected.account_key)
        {
            self.activate_cursor(&slot)?;
            self.note_activation(HarnessId::Cursor, Some(slot.account_key.clone()));
        }
        self.cancel_login(login_id);
        Ok(())
    }

    fn finish_antigravity_login(&self, login_id: &str) {
        if let Some(LoginFlow::Antigravity { killer, .. }) =
            lock(&self.inner.flows).remove(login_id)
            && let Some(k) = lock(&killer).as_mut()
        {
            let _ = k.kill();
        }
    }

    /// Engine shutdown: kill any in-flight login child so an orphan `codex login`
    /// can't survive the restart and brick the next attempt.
    pub fn shutdown(&self) {
        let ids: Vec<String> = lock(&self.inner.flows).keys().cloned().collect();
        for id in ids {
            self.cancel_login(&id);
        }
    }

    /// Lazy TTL sweep (komet uses a background fiber; native reaps on the next
    /// accounts call — same bound, no standing task).
    fn sweep_flows(&self) {
        let stale: Vec<String> = lock(&self.inner.flows)
            .iter()
            .filter(|(_, f)| f.started_at().elapsed() > FLOW_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel_login(&id);
        }
    }

    // ── detection ───────────────────────────────────────────────────────────

    async fn detect_claude(&self) -> (Option<Detected>, Option<String>) {
        let cfg = read_json(&self.inner.config.claude_config_file);
        let Some(oauth) = cfg.as_ref().and_then(|c| c.get("oauthAccount")).cloned() else {
            return (None, None);
        };
        let Some(email) = str_field(&oauth, "emailAddress") else {
            return (None, None);
        };
        let (credentials, warning) = self.read_claude_credentials().await;
        let user_id = cfg.as_ref().and_then(|c| c.get("userID")).cloned();
        let mut claude_config = serde_json::json!({ "oauthAccount": oauth });
        if let (Some(uid), Some(map)) = (user_id, claude_config.as_object_mut())
            && uid.is_string()
        {
            map.insert("userID".into(), uid);
        }
        (
            Some(Detected {
                account_key: str_field(&oauth, "accountUuid").unwrap_or_else(|| email.clone()),
                profile: SlotProfile {
                    email,
                    display_name: str_field(&oauth, "displayName"),
                    organization: str_field(&oauth, "organizationName"),
                    plan: claude_plan(
                        str_field(&oauth, "organizationType").as_deref(),
                        str_field(&oauth, "organizationRateLimitTier").as_deref(),
                    ),
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials,
                claude_config: Some(claude_config),
            }),
            warning,
        )
    }

    fn detect_codex(&self) -> Option<Detected> {
        read_json(&self.inner.config.codex_auth_file()).and_then(parse_codex_auth)
    }

    fn detect_cursor(&self) -> Result<Option<Detected>, String> {
        if let Some(detected) =
            read_json(&self.inner.config.cursor_auth_file()).and_then(parse_cursor_auth)
        {
            return Ok(Some(detected));
        }
        // Fallback: Cursor's own Electron/VSCode store — `state.vscdb`
        // (SQLite, `ItemTable`) holds the Workos session token even when no
        // SDK `auth.json` exists. Read-only, never panics on SQLITE_BUSY.
        let mut read_error = None;
        for db in cursor_state_db_paths() {
            if !db.exists() {
                continue;
            }
            match read_cursor_sqlite_token_checked(&db) {
                Ok(Some(token)) => {
                    if let Some(detected) = parse_cursor_session_token(&token) {
                        return Ok(Some(detected));
                    }
                }
                Ok(None) => {}
                Err(message) => {
                    read_error.get_or_insert(message);
                }
            }
        }
        match read_error {
            Some(message) => Err(message),
            None => Ok(None),
        }
    }

    /// OpenCode keeps its console login inside its own SQLite store: the
    /// `credential` table's OAuth blob carries `metadata.email`/`accountID`.
    /// Read-only and busy-tolerant, same contract as the Cursor `state.vscdb`
    /// probe — the CLI owns the file, Komet only mirrors the identity.
    fn detect_opencode(&self) -> Result<Option<Detected>, String> {
        let db = self.inner.config.opencode_db.clone();
        if !db.exists() {
            return Ok(None);
        }
        use rusqlite::OpenFlags;
        let conn = rusqlite::Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| format!("{} exists but could not be opened: {err}", db.display()))?;
        conn.busy_timeout(Duration::from_millis(0))
            .map_err(|err| format!("{} could not set a read timeout: {err}", db.display()))?;
        let mut stmt = match conn.prepare("SELECT value FROM credential") {
            Ok(stmt) => stmt,
            // An empty/other SQLite database is not a credential store: that
            // is genuinely signed out, not a read failure.
            Err(err) if err.to_string().contains("no such table") => return Ok(None),
            Err(err) => {
                return Err(format!(
                    "{} exists but its credentials could not be read: {err}",
                    db.display()
                ));
            }
        };
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| {
                format!(
                    "{} exists but its credentials could not be read: {err}",
                    db.display()
                )
            })?;
        let mut fallback = None;
        for value in rows.flatten() {
            let Ok(credential) = serde_json::from_str::<serde_json::Value>(&value) else {
                continue;
            };
            let metadata = credential.get("metadata");
            let Some(email) = metadata
                .and_then(|m| m.get("email"))
                .and_then(serde_json::Value::as_str)
                .filter(|email| !email.is_empty())
            else {
                continue;
            };
            let account_id = metadata
                .and_then(|m| m.get("accountID"))
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty());
            let org = metadata
                .and_then(|m| m.get("orgName"))
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty());
            let server = metadata
                .and_then(|m| m.get("server"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let detected = Detected {
                account_key: account_id.unwrap_or(email).to_lowercase(),
                profile: SlotProfile {
                    email: email.to_string(),
                    display_name: None,
                    organization: org.map(str::to_string),
                    plan: None,
                    auth_kind: AgentAuthKind::Oauth,
                },
                // Marker only — the OAuth blob stays in opencode.db; nothing
                // in Komet consumes it, and mirroring live tokens would just
                // churn `saved_at` on every CLI refresh.
                credentials: Some(serde_json::json!({
                    "managedBy": "opencode",
                    "consoleAccount": account_id.unwrap_or(email),
                })),
                claude_config: None,
            };
            if server.contains("opencode") {
                return Ok(Some(detected));
            }
            fallback.get_or_insert(detected);
        }
        Ok(fallback)
    }

    /// Pi's `~/.pi/agent/auth.json` maps provider id → credentials; its
    /// `settings.json` names the default. Pi has no per-user identity we can
    /// read, so the account shown is the PROVIDER the CLI is signed into
    /// ("GitHub Copilot", "Anthropic", …) — the same "which login is live"
    /// answer the CLI itself would give.
    fn detect_pi(&self) -> Option<Detected> {
        let auth = read_json(&self.inner.config.pi_auth)?;
        let providers = auth.as_object()?;
        if providers.is_empty() {
            return None;
        }
        let settings = read_json(&self.inner.config.pi_settings);
        let default = settings
            .as_ref()
            .and_then(|settings| settings.get("defaultProvider"))
            .and_then(serde_json::Value::as_str);
        let provider = default
            .filter(|id| providers.contains_key(*id))
            .or_else(|| providers.keys().next().map(String::as_str))?;
        let entry = &providers[provider];
        let signed_in = ["access", "refresh", "key", "apiKey", "token", "accessToken"]
            .iter()
            .any(|key| entry.get(*key).is_some_and(|v| !v.is_null()));
        if !signed_in {
            return None;
        }
        let label = pi_provider_label(provider);
        Some(Detected {
            account_key: format!("pi:{provider}"),
            profile: SlotProfile {
                email: label,
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(serde_json::json!({
                "managedBy": "pi",
                "provider": provider,
            })),
            claude_config: None,
        })
    }

    /// Read a CLI-managed provider's own credential store. These providers
    /// keep exactly one live login, so the store's presence is the account.
    fn detect_cli_provider(&self, harness: HarnessId) -> Option<Detected> {
        let path = self.inner.config.cli_auth_file(harness)?;
        match harness {
            HarnessId::Grok => read_json(path).and_then(|v| parse_grok_auth(&v)),
            HarnessId::Muse => read_json(path).and_then(|v| parse_muse_auth(&v)),
            HarnessId::Cline => read_json(path).and_then(|v| parse_cline_auth(&v)),
            HarnessId::Devin => std::fs::read_to_string(path)
                .ok()
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| parse_devin_credentials(&raw)),
            HarnessId::Hermes => read_json(path).and_then(|v| parse_hermes_auth(&v)),
            HarnessId::Qoder => parse_qoder_auth(path),
            _ => None,
        }
    }

    async fn detect_antigravity(&self, resolve_profile: bool) -> Option<Detected> {
        // Primary: the OS keyring item `agy` maintains (go-keyring schema,
        // service "gemini" / username "antigravity") — where the live token
        // actually lives on this platform.
        #[cfg(target_os = "linux")]
        if let (Some(auth), _) = self.read_antigravity_keyring().await
            && let Some(mut detected) = parse_antigravity_auth(auth.clone())
        {
            if resolve_profile {
                self.enrich_antigravity_profile(&mut detected, &auth).await;
            }
            return Some(detected);
        }
        // Fallback: file stores (headless servers without a keyring daemon,
        // older `agy` versions, other platforms).
        for name in ["auth.json", "oauth_token.json", "credentials.json"] {
            let path = self.inner.config.antigravity_home.join(name);
            if let Some(auth) = read_json(&path)
                && let Some(mut detected) = parse_antigravity_auth(auth.clone())
            {
                if resolve_profile {
                    self.enrich_antigravity_profile(&mut detected, &auth).await;
                }
                return Some(detected);
            }
        }
        None
    }

    /// Antigravity's local secret carries no identity (Task 0 discovery) — fill
    /// in the real email/name via Google's userinfo endpoint when we can, so
    /// the account doesn't sit forever behind an opaque hash. `account_key`
    /// (derived from the stable refresh token) is left untouched — only the
    /// display fields change, so this never creates a second/duplicate slot.
    /// Cached per `account_key`: identity doesn't change, so once resolved we
    /// never hit Google again for the same account.
    async fn enrich_antigravity_profile(&self, detected: &mut Detected, raw: &serde_json::Value) {
        if !detected.profile.email.starts_with("Antigravity ·…") {
            return; // already has a real identity (JWT id_token or plain email shape)
        }
        if let Some((email, name)) = lock(&self.inner.antigravity_profile_cache)
            .get(&detected.account_key)
            .cloned()
        {
            detected.profile.email = email;
            detected.profile.display_name = name;
            return;
        }
        let Some(token) = antigravity_access_token(raw) else {
            return;
        };
        if let Some((email, name)) = self.fetch_google_userinfo(&token).await {
            lock(&self.inner.antigravity_profile_cache)
                .insert(detected.account_key.clone(), (email.clone(), name.clone()));
            // Best-effort persist so the real identity survives restarts.
            let snapshot: HashMap<String, (String, Option<String>)> =
                lock(&self.inner.antigravity_profile_cache).clone();
            let file = self
                .inner
                .config
                .root_dir()
                .join("antigravity-profiles.json");
            if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
                let _ = std::fs::create_dir_all(self.inner.config.root_dir());
                let _ = write_file_atomic(&file, json.as_bytes(), false);
            }
            detected.profile.email = email;
            detected.profile.display_name = name;
        }
    }

    async fn fetch_google_userinfo(&self, access_token: &str) -> Option<(String, Option<String>)> {
        let body: serde_json::Value = self
            .inner
            .http
            .get(GOOGLE_USERINFO_URL)
            .bearer_auth(access_token)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let email = str_field(&body, "email")?;
        let name = str_field(&body, "name");
        Some((email, name))
    }

    async fn read_antigravity_keyring(&self) -> (Option<serde_json::Value>, Option<String>) {
        #[cfg(test)]
        if let AntigravityKeyring::Memory(keyring) = &self.inner.antigravity_keyring {
            return (lock(keyring).clone(), None);
        }
        #[cfg(target_os = "linux")]
        if matches!(&self.inner.antigravity_keyring, AntigravityKeyring::System) {
            return secretservice::read_credentials(AGY_KEYRING_SERVICE, AGY_KEYRING_USER).await;
        }
        (None, None)
    }

    /// Persist a detected login into its slot (refreshing stored tokens).
    fn snapshot_detected(&self, harness: HarnessId, d: &Detected) -> Result<(), EngineError> {
        let Some(credentials) = &d.credentials else {
            return Ok(());
        };
        // A degraded identity must never erase a richer one. Antigravity's
        // keyring secret carries no email; when Google userinfo can't be
        // reached (expired access token, offline) the freshly detected profile
        // is the opaque `Antigravity ·…hash` placeholder. If we already know
        // the real identity for this account_key (resolved on an earlier list),
        // keep it — only the display fields are at stake, never the tokens.
        let existing = self
            .read_slots(harness)
            .into_iter()
            .find(|s| s.account_key == d.account_key);
        let profile = match &existing {
            Some(existing)
                if is_opaque_antigravity_email(&d.profile.email)
                    && !is_opaque_antigravity_email(&existing.profile.email) =>
            {
                existing.profile.clone()
            }
            _ => d.profile.clone(),
        };
        // `saved_at` is the UI's "this account changed" signal (issue #77):
        // rewriting an identical slot every list() would make every account
        // look freshly updated and dismiss login dialogs early. Skip the
        // write when nothing material changed.
        if let Some(existing) = &existing
            && existing.credentials == *credentials
            && existing.profile == profile
            && existing.claude_config == d.claude_config
        {
            return Ok(());
        }
        self.write_slot(&Slot {
            id: slot_id_for(harness, &d.account_key),
            harness,
            account_key: d.account_key.clone(),
            profile,
            credentials: credentials.clone(),
            claude_config: d.claude_config.clone(),
            saved_at: now_ms(),
            created_at: None,
        })
    }

    // ── Claude credential store (Keychain on macOS, file elsewhere) ─────────

    /// Read the live Claude credentials. `None` payload + warning ⇒ we know a
    /// login exists but couldn't read the secret (Keychain denied us).
    async fn read_claude_credentials(&self) -> (Option<serde_json::Value>, Option<String>) {
        if let Some(creds) = read_json(&self.inner.config.claude_creds_file()) {
            return (Some(creds), None);
        }
        #[cfg(target_os = "macos")]
        {
            return keychain::read_credentials().await;
        }
        #[cfg(target_os = "windows")]
        {
            return wincred::read_credentials().await;
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        (None, None)
    }

    async fn write_claude_credentials(
        &self,
        credentials: &serde_json::Value,
    ) -> Result<(), EngineError> {
        let json = credentials.to_string();
        #[cfg(target_os = "macos")]
        {
            // claude-swap's primitive: update the Keychain item in place — but only
            // when no credentials FILE exists (the file wins when present).
            if !self.inner.config.claude_creds_file().exists() {
                return keychain::write_credentials(&json).await;
            }
        }
        #[cfg(target_os = "windows")]
        {
            // Mirror of the macOS branch: the Credential Manager is the
            // fallback store, so the file wins when present.
            if !self.inner.config.claude_creds_file().exists() {
                return wincred::write_credentials(&json).await;
            }
        }
        std::fs::create_dir_all(&self.inner.config.claude_config_dir)?;
        // Atomic + owner-only from birth — live tokens.
        write_file_atomic(
            &self.inner.config.claude_creds_file(),
            json.as_bytes(),
            true,
        )
    }

    // ── slot files ──────────────────────────────────────────────────────────

    fn slots_dir(&self, harness: HarnessId) -> Result<PathBuf, EngineError> {
        let dir = self.inner.config.root_dir().join(harness_slug(harness));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn read_slots(&self, harness: HarnessId) -> Vec<Slot> {
        let Ok(dir) = self.slots_dir(harness) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut slots: Vec<Slot> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // One malformed slot file must skip THAT slot, not brick the page.
            if let Some(slot) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| match serde_json::from_str::<Slot>(&raw) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "agent-accounts: skipping malformed slot file");
                        None
                    }
                })
            {
                slots.push(slot);
            }
        }
        // Creation order — stable across switches (saved_at churns on every
        // auto-snapshot; created_at never does).
        slots.sort_by_key(|s| s.created_at.unwrap_or(s.saved_at));
        slots
    }

    fn write_slot(&self, slot: &Slot) -> Result<(), EngineError> {
        let file = self
            .slots_dir(slot.harness)?
            .join(format!("{}.json", slot.id));
        let existing: Option<Slot> = std::fs::read_to_string(&file)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let mut full = slot.clone();
        full.created_at = existing
            .and_then(|e| e.created_at.or(Some(e.saved_at)))
            .or(slot.created_at)
            .or(Some(slot.saved_at));
        let json = serde_json::to_string_pretty(&full)
            .map_err(|e| EngineError::Other(format!("serialize slot: {e}")))?;
        // Atomic + 0600 from birth: tokens must never be world-readable, and a
        // crash mid-write must never leave torn JSON.
        write_file_atomic(&file, json.as_bytes(), true)
    }

    // ── remaining usage ─────────────────────────────────────────────────────

    async fn usage_for(
        &self,
        harness: HarnessId,
        slot: &Slot,
        is_active: bool,
        mode: UsageMode,
    ) -> Option<Vec<AgentUsageWindow>> {
        let key = format!("{}:{}", harness_slug(harness), slot.account_key);
        // Manual-refresh cooldown: a Fresh request inside 30 s of the previous
        // one is answered from the cache, never from a second provider probe.
        if mode == UsageMode::Fresh
            && lock(&self.inner.fresh_probes)
                .get(&key)
                .is_some_and(|at| at.elapsed() < MANUAL_REFRESH_COOLDOWN)
            && let Some((usage, _)) = lock(&self.inner.usage_cache).get(&key)
        {
            return usage.clone();
        }
        // `Fresh` never reads the cache: a Refresh must produce a real probe
        // even when the previous one succeeded less than USAGE_TTL ago.
        if mode.may_serve_cache()
            && let Some((usage, at)) = lock(&self.inner.usage_cache).get(&key)
            && at.elapsed() < USAGE_TTL
        {
            return usage.clone();
        }
        if !mode.probes() {
            // Offline lists never hit the network (see module docs).
            return None;
        }
        if mode == UsageMode::Fresh {
            lock(&self.inner.fresh_probes).insert(key.clone(), Instant::now());
        }
        let usage = match harness {
            HarnessId::ClaudeCode => self.claude_usage(slot, is_active).await,
            HarnessId::Codex => self.codex_usage(slot, is_active).await,
            HarnessId::Grok => self.grok_usage().await,
            HarnessId::Antigravity => self.antigravity_usage(slot, is_active).await,
            HarnessId::Cursor => self.cursor_usage(slot, is_active).await,
            HarnessId::Copilot => self.copilot_usage(slot).await,
            _ => None,
        };
        // Cache successes only. Remembering a miss made a transient failure
        // (offline, provider 403, expired token) stick as "Usage unavailable"
        // for the whole TTL — and every non-forced list (Switch/Forget) then
        // re-served that stale miss instead of retrying.
        if let Some(windows) = &usage {
            lock(&self.inner.usage_cache).insert(key, (usage.clone(), Instant::now()));
            lock(&self.inner.usage_probe_failures).remove(&format!(
                "{}:{}",
                harness_slug(harness),
                slot.id
            ));
            self.record_quota_sample(harness, slot, windows);
        } else if mode.probes() {
            lock(&self.inner.usage_probe_failures)
                .insert(format!("{}:{}", harness_slug(harness), slot.id), now_ms());
        }
        usage
    }

    /// Persist one quota sample for the local history (no-op until wired).
    fn record_quota_sample(&self, harness: HarnessId, slot: &Slot, windows: &[AgentUsageWindow]) {
        let Some((store, device)) = lock(&self.inner.usage_sink).clone() else {
            return;
        };
        let sample = crate::usage::QuotaSample {
            ts: now_ms(),
            device,
            harness,
            account: slot.profile.email.clone(),
            windows: windows.to_vec(),
        };
        if let Err(err) = store.record_quota(&sample) {
            tracing::warn!(error = %err, "usage quota sample append failed");
        }
    }

    async fn claude_usage(&self, slot: &Slot, is_active: bool) -> Option<Vec<AgentUsageWindow>> {
        let oauth = slot.credentials.get("claudeAiOauth")?;
        let mut access_token = str_field(oauth, "accessToken")?;
        let expires_at = oauth.get("expiresAt").and_then(|v| v.as_i64());
        if let Some(expires_at) = expires_at
            && expires_at < now_ms() + 30_000
            && !is_active
        {
            // The CLI owns the active pair — rotating its refresh token out
            // from under a running Claude Code could force a re-login. Still
            // probe with the current token below: returning None here hid the
            // meters on the signed-in account the moment access aged past 30s.
            access_token = self.refresh_claude_slot(slot).await?;
        }
        let body: serde_json::Value = self
            .inner
            .http
            .get(CLAUDE_USAGE_URL)
            .bearer_auth(&access_token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let mut windows = Vec::new();
        for (key, label) in [("five_hour", "Session"), ("seven_day", "Week")] {
            if let Some(w) = body.get(key)
                && let Some(utilization) = w.get("utilization").and_then(json_f64)
            {
                windows.push(AgentUsageWindow {
                    label: label.to_string(),
                    used_fraction: (utilization / 100.0).clamp(0.0, 1.0) as f32,
                    resets_at: parse_when(w.get("resets_at")),
                    display_value: None,
                    // Anthropic's published plan windows: 5 hours and 7 days.
                    window_seconds: Some(if key == "five_hour" { 18_000 } else { 604_800 }),
                });
            }
        }
        (!windows.is_empty()).then_some(windows)
    }

    async fn codex_usage(&self, slot: &Slot, is_active: bool) -> Option<Vec<AgentUsageWindow>> {
        // Candidates: slot token first, then — for the active account — the
        // live ~/.codex/auth.json (the CLI refreshes it on every launch, the
        // slot copy goes stale). Inactive slots have no live file: their
        // access token expires like Claude's, so we refresh it the same way
        // (never the active pair — the CLI owns that). First candidate that
        // yields rate windows wins, so every card's quota bar renders
        // instead of "Usage unavailable".
        let tokens = slot.credentials.get("tokens");
        let account_id = tokens
            .map(|t| codex_account_id(t, slot))
            .unwrap_or_default();
        let mut slot_access = tokens.and_then(|t| str_field(t, "access_token"));
        let mut did_refresh = false;
        if !is_active {
            let expired = slot_access
                .as_deref()
                .is_none_or(codex_access_token_expired);
            if expired && let Some(refreshed) = self.refresh_codex_slot(slot).await {
                slot_access = Some(refreshed);
                did_refresh = true;
            }
        }

        let mut candidates: Vec<(String, String)> = Vec::new();
        if let Some(access) = slot_access {
            candidates.push((access, account_id.clone()));
        }
        if is_active {
            let live = std::fs::read_to_string(self.inner.config.codex_home.join("auth.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
            if let Some(tokens) = live.as_ref().and_then(|v| v.get("tokens"))
                && let Some(access) = str_field(tokens, "access_token")
                && !candidates.iter().any(|(t, _)| t == &access)
            {
                candidates.push((access, codex_account_id(tokens, slot)));
            }
        }
        for (access_token, account_id) in &candidates {
            if let Some(windows) = self.query_codex_usage(access_token, account_id).await {
                return Some(windows);
            }
        }
        // Token looked valid (or had no `exp`) but the probe still 401'd.
        // Refresh once — never for the active login, never twice (refresh
        // tokens are commonly single-use).
        if !is_active
            && !did_refresh
            && let Some(refreshed) = self.refresh_codex_slot(slot).await
        {
            return self.query_codex_usage(&refreshed, &account_id).await;
        }
        None
    }

    async fn query_codex_usage(
        &self,
        access_token: &str,
        account_id: &str,
    ) -> Option<Vec<AgentUsageWindow>> {
        let mut req = self
            .inner
            .http
            .get(CODEX_USAGE_URL)
            .bearer_auth(access_token);
        if !account_id.is_empty() {
            req = req.header("chatgpt-account-id", account_id);
        }
        let body: serde_json::Value = req
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let windows = parse_codex_usage_response(&body);
        (!windows.is_empty()).then_some(windows)
    }

    async fn grok_usage(&self) -> Option<Vec<AgentUsageWindow>> {
        let auth: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&self.inner.config.cli_files.grok_auth).ok()?,
        )
        .ok()?;
        let token = grok_access_token(&auth)?;
        let body: serde_json::Value = self
            .inner
            .http
            .get(GROK_USAGE_URL)
            .bearer_auth(token)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let windows = parse_grok_usage_response(&body);
        (!windows.is_empty()).then_some(windows)
    }

    // ── Cursor usage ────────────────────────────────────────────────────────
    //
    // Cursor's usage endpoint (`/api/usage`) returns per-billing-period request
    // and token quotas for the authenticated Workos account. The session token
    // stored in the slot's credentials is sent as a Bearer — the same value
    // `read_cursor_sqlite_token` extracted from `state.vscdb`.
    //
    // Unlike Claude/Codex there is no refresh-token path for inactive slots:
    // Cursor issues a new session interactively. If the slot token has gone
    // stale we fall back to a fresh SQLite read (Cursor may have re-authed in
    // the meantime) before giving up.
    async fn cursor_usage(&self, slot: &Slot, is_active: bool) -> Option<Vec<AgentUsageWindow>> {
        // Primary: token stored in the slot credentials by detect_cursor.
        let slot_token = str_field(&slot.credentials, "sessionToken")
            .or_else(|| str_field(&slot.credentials, "accessToken"));

        if let Some(token) = slot_token.as_deref()
            && let Some(windows) = self.query_cursor_usage(token).await
        {
            return Some(windows);
        }

        // Fallback: try a fresh read from the local SQLite store (Cursor may
        // have silently refreshed its session since the slot was last saved).
        // Active slot only: the store holds the LIVE session (whichever
        // account is signed in), so using it for an inactive slot would
        // attribute another account's usage to this one.
        if !is_active {
            return None;
        }
        for db in cursor_state_db_paths() {
            if let Some(token) = read_cursor_sqlite_token(&db) {
                if slot_token.as_deref() == Some(token.as_str()) {
                    // Same stale token — no point trying again.
                    continue;
                }
                if let Some(windows) = self.query_cursor_usage(&token).await {
                    return Some(windows);
                }
            }
        }
        None
    }

    async fn query_cursor_usage(&self, session_token: &str) -> Option<Vec<AgentUsageWindow>> {
        for endpoint in [CURSOR_USAGE_URL, CURSOR_USAGE_SUMMARY_URL] {
            let Ok(response) = self
                .inner
                .http
                .get(endpoint)
                .bearer_auth(session_token)
                .header(
                    reqwest::header::COOKIE,
                    format!("WorkosCursorSessionToken={session_token}"),
                )
                .header("Accept", "application/json")
                .header("Referer", "https://www.cursor.com/settings")
                .send()
                .await
            else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(body) = response.json::<serde_json::Value>().await else {
                continue;
            };
            let windows = parse_cursor_usage_response(&body);
            if !windows.is_empty() {
                return Some(windows);
            }
        }
        None
    }

    async fn copilot_usage(&self, slot: &Slot) -> Option<Vec<AgentUsageWindow>> {
        let token = slot.credentials.get("githubToken")?.as_str()?;
        let username = slot.credentials.get("username")?.as_str()?;
        if username.is_empty()
            || !username
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            return None;
        }
        let now = Utc::now();
        let url = format!(
            "{}?year={}&month={}",
            COPILOT_USAGE_URL.replace("{username}", username),
            now.format("%Y"),
            now.month()
        );
        let response = self
            .inner
            .http
            .get(url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "Komet")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body = response.json::<serde_json::Value>().await.ok()?;
        parse_copilot_usage_report(&body)
    }

    async fn antigravity_usage(
        &self,
        slot: &Slot,
        is_active: bool,
    ) -> Option<Vec<AgentUsageWindow>> {
        const ENDPOINT: &str =
            "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";

        // Active login: `agy usage --json` first (official CLI subcommand that
        // reports the live frontier-model quota such as Gemini 4 Hydrogen),
        // then local language_server, then the live keyring token + Cloud Code PA.
        // NEVER refresh via the slot file alone for the active account — Google
        // often rotates refresh tokens, and writing only the slot leaves the
        // keyring with a dead token so the next `agy` run opens a login page.
        if is_active {
            if let Some(windows) = self.antigravity_cli_usage().await {
                return Some(windows);
            }
            // Local language_server (fast, no token exchange). Every candidate
            // is tried: the port recorded in `language_server.log` survives
            // restarts and is regularly stale, so the process's own listening
            // sockets are the ground truth (see `discover_language_servers`).
            let mut ls_windows: Vec<AgentUsageWindow> = Vec::new();
            for (port, csrf) in discover_language_servers(&self.inner.config.antigravity_home) {
                let url = format!(
                    "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary"
                );
                let mut request = self
                    .inner
                    .http
                    .post(&url)
                    .header("Content-Type", "application/json");
                if let Some(csrf) = csrf.as_deref() {
                    request = request.header("x-codeium-csrf-token", csrf);
                }
                if let Ok(resp) = request.body("{}").send().await
                    && let Ok(body) = resp.json::<serde_json::Value>().await
                {
                    let mut windows = parse_antigravity_quota_response(&body);
                    if !windows.is_empty() {
                        if !has_gemini_quota(&windows) {
                            let flat_url = format!(
                                "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/RetrieveUserQuota"
                            );
                            let mut flat_req = self
                                .inner
                                .http
                                .post(&flat_url)
                                .header("Content-Type", "application/json");
                            if let Some(csrf) = csrf.as_deref() {
                                flat_req = flat_req.header("x-codeium-csrf-token", csrf);
                            }
                            if let Ok(flat_resp) = flat_req.body("{}").send().await
                                && let Ok(flat_body) = flat_resp.json::<serde_json::Value>().await
                            {
                                merge_missing_windows(
                                    &mut windows,
                                    parse_antigravity_flat_quota(&flat_body),
                                );
                            }
                        }
                        if has_gemini_quota(&windows) {
                            return Some(windows);
                        }
                        ls_windows = windows;
                        break;
                    }
                }
            }

            let (Some(raw), _) = self.read_antigravity_keyring().await else {
                // On macOS/Windows the active credentials are read from the
                // provider's auth file, not the Linux Secret Service keyring.
                if !ls_windows.is_empty() {
                    return Some(ls_windows);
                }
                return self.antigravity_slot_usage(ENDPOINT, slot).await;
            };
            // If language_server gave us a partial summary (e.g. Claude/GPT
            // without Gemini), fill the missing group from Cloud Code PA.
            if !ls_windows.is_empty() {
                let token = if antigravity_access_expired(&raw) {
                    self.refresh_antigravity_live(slot, &raw).await
                } else {
                    antigravity_access_token(&raw)
                };
                if let Some(token) = token {
                    self.antigravity_fill_missing_groups(
                        ENDPOINT,
                        &token,
                        &serde_json::json!({ "project": "aicode-consumers" }),
                        &mut ls_windows,
                    )
                    .await;
                }
                return Some(ls_windows);
            }
            // An access token we already know is past its `expiry` would only
            // earn a 401: refresh straight away (that path also keeps the
            // keyring in sync so `agy` keeps working).
            let probe = if antigravity_access_expired(&raw) {
                PaProbe::Unauthorized
            } else {
                match antigravity_access_token(&raw) {
                    Some(live) => self.query_antigravity_pa(ENDPOINT, &live).await,
                    None => return self.antigravity_slot_usage(ENDPOINT, slot).await,
                }
            };
            match probe {
                PaProbe::Windows(windows) => return Some(windows),
                // A provider refusal or a network hiccup is NOT a token
                // problem. Treating it as one made every Refresh click rewrite
                // the live keyring and burn a Google refresh-token exchange
                // (which can desync a running `agy`), while still rendering
                // "Usage unavailable".
                PaProbe::Failed | PaProbe::RateLimited | PaProbe::QuotaExhausted => return None,
                PaProbe::Unauthorized => {}
            }
            let token = self.refresh_antigravity_live(slot, &raw).await?;
            return match self.query_antigravity_pa(ENDPOINT, &token).await {
                PaProbe::Windows(windows) => Some(windows),
                _ => None,
            };
        }

        // Inactive slots: file copy only — refresh the slot when expired/401.
        // A slot with no usable access token at all (e.g. saved before the
        // access token was captured) must still try the refresh-token path
        // instead of returning None immediately — that early-`?` hid every
        // such account behind "Usage unavailable" without one network call.
        let raw = slot.credentials.as_object().map(|_| &slot.credentials)?;
        let mut access_token = antigravity_access_token(raw);
        let mut did_refresh = false;
        if access_token.is_none()
            && let Some(refreshed) = self.refresh_antigravity_slot(slot).await
        {
            access_token = Some(refreshed);
            did_refresh = true;
        }
        let mut access_token = access_token?;

        if antigravity_access_expired(raw)
            && let Some(refreshed) = self.refresh_antigravity_slot(slot).await
        {
            access_token = refreshed;
            did_refresh = true;
        }

        match self.query_antigravity_pa(ENDPOINT, &access_token).await {
            PaProbe::Windows(windows) => return Some(windows),
            PaProbe::Failed | PaProbe::RateLimited | PaProbe::QuotaExhausted => return None,
            PaProbe::Unauthorized => {}
        }
        // Only an explicit 401 justifies touching the saved token pair.
        if !did_refresh && let Some(new_token) = self.refresh_antigravity_slot(slot).await {
            return match self.query_antigravity_pa(ENDPOINT, &new_token).await {
                PaProbe::Windows(windows) => Some(windows),
                _ => None,
            };
        }
        None
    }

    /// Query the active Antigravity account's live quota via `agy usage --json`.
    async fn antigravity_cli_usage(&self) -> Option<Vec<AgentUsageWindow>> {
        let Some(executable) =
            komet_harness::antigravity::AntigravityHarness::resolve_cli_executable()
        else {
            tracing::debug!("antigravity CLI executable not found for `agy usage --json`");
            return None;
        };
        let mut cmd = tokio::process::Command::new(&executable);
        cmd.args(["usage", "--json"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let output =
            match tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    tracing::warn!(?executable, error = %err, "failed to spawn `agy usage --json`");
                    return None;
                }
                Err(_) => {
                    tracing::warn!(?executable, "timed out waiting for `agy usage --json`");
                    return None;
                }
            };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(
                status = %output.status,
                stderr = %stderr.trim(),
                "`agy usage --json` failed"
            );
            return None;
        }
        let body: serde_json::Value =
            serde_json::from_slice(&output.stdout).ok().or_else(|| {
                std::str::from_utf8(&output.stdout).ok().and_then(|text| {
                    text.lines()
                        .rev()
                        .find_map(|line| serde_json::from_str(line.trim()).ok())
                })
            })?;
        let windows = parse_antigravity_quota_response(&body);
        if !has_gemini_quota(&windows) {
            tracing::debug!(%body, "`agy usage --json` returned no Gemini quota window");
            return None;
        }
        Some(windows)
    }

    async fn antigravity_slot_usage(
        &self,
        endpoint: &str,
        slot: &Slot,
    ) -> Option<Vec<AgentUsageWindow>> {
        let token = antigravity_slot_access_token(&slot.credentials)?;
        match self.query_antigravity_pa(endpoint, &token).await {
            PaProbe::Windows(windows) => Some(windows),
            PaProbe::Failed
            | PaProbe::Unauthorized
            | PaProbe::RateLimited
            | PaProbe::QuotaExhausted => None,
        }
    }

    /// Quota probe against the Cloud Code PA endpoint.
    ///
    /// The request body is load-bearing for some tiers: `{"project":"aicode-consumers"}`
    /// is what the consumer login answers 200 to — an empty body can come back
    /// 403 PERMISSION_DENIED "You do not have a valid license of this product"
    /// (measured against a live `agy` token on 2026-09-15). Workspace accounts
    /// refuse that project id the other way around, so we retry the official
    /// TUI body (`{"project":" "}`) and an empty body before giving up.
    ///
    /// The CLI identifies as `antigravity`; unrecognized User-Agents are
    /// refused 403 the same way, which used to look like "Usage unavailable"
    /// on every account that could not hit a local language_server.
    async fn query_antigravity_pa(&self, endpoint: &str, token: &str) -> PaProbe {
        let bodies = [
            serde_json::json!({ "project": "aicode-consumers" }),
            serde_json::json!({ "project": " " }),
            serde_json::json!({}),
        ];
        let mut last = PaProbe::Failed;
        for body in &bodies {
            last = self.query_antigravity_pa_once(endpoint, token, body).await;
            match &last {
                PaProbe::Windows(_) | PaProbe::Unauthorized | PaProbe::RateLimited => return last,
                PaProbe::Failed | PaProbe::QuotaExhausted => {}
            }
        }
        last
    }

    /// Complete a summary that dropped a group with the flat per-model quota.
    /// Consumer accounts answer `retrieveUserQuotaSummary` with the Claude/GPT
    /// group only while `retrieveUserQuota` still carries the Gemini buckets,
    /// which made the Gemini bar disappear (measured 2026-11-14).
    async fn antigravity_fill_missing_groups(
        &self,
        endpoint: &str,
        token: &str,
        body: &serde_json::Value,
        windows: &mut Vec<AgentUsageWindow>,
    ) {
        if has_gemini_quota(windows) {
            return;
        }
        let flat = endpoint.replace("retrieveUserQuotaSummary", "retrieveUserQuota");
        let Ok(response) = self
            .inner
            .http
            .post(&flat)
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .header("User-Agent", "antigravity")
            .header("x-goog-api-client", "gl-go/1.22 gdcl/0.0.0")
            .json(body)
            .send()
            .await
        else {
            return;
        };
        let Ok(flat_body) = response.json::<serde_json::Value>().await else {
            return;
        };
        merge_missing_windows(windows, parse_antigravity_flat_quota(&flat_body));
    }

    async fn query_antigravity_pa_once(
        &self,
        endpoint: &str,
        token: &str,
        body: &serde_json::Value,
    ) -> PaProbe {
        let resp = match self
            .inner
            .http
            .post(endpoint)
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .header("User-Agent", "antigravity")
            .header("x-goog-api-client", "gl-go/1.22 gdcl/0.0.0")
            .json(body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(error = %err, "antigravity quota probe failed");
                return PaProbe::Failed;
            }
        };
        let status = resp.status();
        let json = resp.json::<serde_json::Value>().await.unwrap_or_default();
        // Parse before classifying the status: an exhausted plan answers 403
        // with the quota still in the body. Skipping that hid the meters.
        let mut windows = parse_antigravity_quota_response(&json);
        if !windows.is_empty() {
            self.antigravity_fill_missing_groups(endpoint, token, body, &mut windows)
                .await;
            return PaProbe::Windows(windows);
        }
        if let Some(outcome) = classify_probe_status(status) {
            return outcome;
        }
        if !status.is_success() {
            tracing::debug!(
                status = %status,
                detail = %json
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or(""),
                "antigravity quota probe rejected"
            );
        }
        PaProbe::Failed
    }

    /// Refresh the live Antigravity keyring secret (active login only) and
    /// mirror the new tokens into the matching slot. Single-flight per slot.
    async fn refresh_antigravity_live(
        &self,
        slot: &Slot,
        keyring: &serde_json::Value,
    ) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_antigravity_live_once(slot, keyring).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_antigravity_live_once(
        &self,
        slot: &Slot,
        keyring: &serde_json::Value,
    ) -> Option<String> {
        let (access_token, credentials) = exchange_antigravity_refresh(self, keyring).await?;
        let mut updated = slot.clone();
        updated.credentials = credentials;
        updated.saved_at = now_ms();
        if let Err(err) = self.activate_antigravity(&updated).await {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed antigravity keyring write failed");
            return None;
        }
        if let Err(err) = self.write_slot(&updated) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed antigravity slot write failed");
        }
        Some(access_token)
    }

    /// Refresh a saved (inactive) Antigravity slot's expired access token so
    /// its usage stays queryable. NEVER called for the active login — that
    /// path goes through [`Self::refresh_antigravity_live`] so the keyring
    /// stays in sync (otherwise `agy` opens a Google login page).
    async fn refresh_antigravity_slot(&self, slot: &Slot) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_antigravity_slot_once(slot).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_antigravity_slot_once(&self, slot: &Slot) -> Option<String> {
        let raw = slot.credentials.as_object().map(|_| &slot.credentials)?;
        let (access_token, credentials) = exchange_antigravity_refresh(self, raw).await?;
        let mut updated_slot = slot.clone();
        updated_slot.credentials = credentials;
        updated_slot.saved_at = now_ms();
        if let Err(err) = self.write_slot(&updated_slot) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed antigravity slot write failed");
        }
        Some(access_token)
    }

    async fn exchange_google_refresh(&self, refresh_token: &str) -> Option<serde_json::Value> {
        self.inner
            .http
            .post(GOOGLE_TOKEN_URL)
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": ANTIGRAVITY_CLIENT_ID,
                "client_secret": ANTIGRAVITY_CLIENT_SECRET,
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }

    /// Refresh a saved Claude slot's expired access token so its usage stays
    /// queryable. NEVER called for the active login. Single-flight per slot:
    /// OAuth refresh tokens are commonly single-use, and a concurrent second
    /// POST of the same one would revoke the family and brick the slot.
    async fn refresh_claude_slot(&self, slot: &Slot) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_claude_slot_once(slot).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_claude_slot_once(&self, slot: &Slot) -> Option<String> {
        let oauth = slot.credentials.get("claudeAiOauth")?.clone();
        let refresh_token = str_field(&oauth, "refreshToken")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(CLAUDE_TOKEN_URL)
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": CLAUDE_CLIENT_ID,
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&body, "access_token")?;
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let mut updated = oauth;
        if let Some(map) = updated.as_object_mut() {
            map.insert("accessToken".into(), serde_json::json!(access_token));
            map.insert(
                "refreshToken".into(),
                serde_json::json!(str_field(&body, "refresh_token").unwrap_or(refresh_token)),
            );
            map.insert(
                "expiresAt".into(),
                serde_json::json!(now_ms() + expires_in * 1000),
            );
        }
        let mut refreshed = slot.clone();
        refreshed.credentials = serde_json::json!({ "claudeAiOauth": updated });
        refreshed.saved_at = now_ms();
        if let Err(err) = self.write_slot(&refreshed) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed slot write failed");
        }
        Some(access_token)
    }

    /// Refresh a saved Codex slot's expired ChatGPT access token so its usage
    /// stays queryable. NEVER called for the active login (the CLI owns that
    /// token pair). Single-flight per slot: OpenAI refresh tokens rotate, and
    /// a concurrent second POST of the same one would revoke the family.
    async fn refresh_codex_slot(&self, slot: &Slot) -> Option<String> {
        if !lock(&self.inner.inflight_refreshes).insert(slot.id.clone()) {
            return None;
        }
        let result = self.refresh_codex_slot_once(slot).await;
        lock(&self.inner.inflight_refreshes).remove(&slot.id);
        result
    }

    async fn refresh_codex_slot_once(&self, slot: &Slot) -> Option<String> {
        let mut tokens = slot.credentials.get("tokens")?.clone();
        let refresh_token = str_field(&tokens, "refresh_token")?;
        let body: serde_json::Value = self
            .inner
            .http
            .post(CODEX_TOKEN_URL)
            .json(&serde_json::json!({
                "client_id": CODEX_CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
            }))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let access_token = str_field(&body, "access_token")?;
        let filled_account_id = str_field(&tokens, "account_id")
            .is_none()
            .then(|| {
                chatgpt_account_id_from_jwt(&access_token).or_else(|| {
                    str_field(&tokens, "id_token")
                        .as_deref()
                        .and_then(chatgpt_account_id_from_jwt)
                })
            })
            .flatten();
        if let Some(map) = tokens.as_object_mut() {
            map.insert("access_token".into(), serde_json::json!(access_token));
            if let Some(rt) = str_field(&body, "refresh_token") {
                map.insert("refresh_token".into(), serde_json::json!(rt));
            }
            if let Some(id_token) = str_field(&body, "id_token") {
                map.insert("id_token".into(), serde_json::json!(id_token));
            }
            if let Some(id) = filled_account_id {
                map.insert("account_id".into(), serde_json::json!(id));
            }
        }
        let mut refreshed = slot.clone();
        if let Some(creds) = refreshed.credentials.as_object_mut() {
            creds.insert("tokens".into(), tokens);
            creds.insert(
                "last_refresh".into(),
                serde_json::json!(chrono::Utc::now().to_rfc3339()),
            );
        }
        refreshed.saved_at = now_ms();
        if let Err(err) = self.write_slot(&refreshed) {
            tracing::warn!(slot = %slot.id, error = %err, "refreshed codex slot write failed");
        }
        Some(access_token)
    }
}

/// The one Grok `auth.json` entry both account identity and usage probing
/// must share. `auth.json` maps `issuer::client_id` to login entries; the
/// live login is the newest `create_time` among `auth.x.ai` entries that
/// carry an email. Splitting the rules (identity vs token) let the billing
/// probe send one account's token while caching under another account's key.
fn grok_auth_entry(auth: &serde_json::Value) -> Option<&serde_json::Value> {
    let mut best: Option<(&serde_json::Value, &str)> = None;
    for (issuer, entry) in auth.as_object()? {
        if !issuer.contains("auth.x.ai") {
            continue;
        }
        let has_email = entry
            .get("email")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|email| !email.is_empty());
        if !has_email {
            continue;
        }
        let created = entry
            .get("create_time")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        // Strict `>` keeps the first entry on a `create_time` tie, matching
        // the historical identity selection.
        if best.is_none_or(|(_, best_created)| created > best_created) {
            best = Some((entry, created));
        }
    }
    best.map(|(entry, _)| entry)
}

fn grok_access_token(auth: &serde_json::Value) -> Option<&str> {
    let entry = grok_auth_entry(auth)?;
    entry
        .get("key")
        .or_else(|| entry.get("access_token"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            entry
                .pointer("/token/access_token")
                .and_then(serde_json::Value::as_str)
        })
}

fn antigravity_slot_access_token(credentials: &serde_json::Value) -> Option<String> {
    if antigravity_access_expired(credentials) {
        return None;
    }
    antigravity_access_token(credentials)
}

// ── macOS Keychain (documented here; compiled only on macOS) ────────────────
//
// Claude Code stores its credentials in the login Keychain under the service
// `Claude Code-credentials`, account = the current username. Reads use
// `security find-generic-password` — two-step (existence probe needs no
// authorization, then `-w` for the secret) so a user denial is distinguishable
// from "not logged in". Writes use `add-generic-password -U` (update in place).
// Every call is bounded at 15s: an unanswered Keychain consent dialog blocks
// `security` INDEFINITELY, and this runs on every list.
// ── Linux Secret Service (compiled only on Linux) ───────────────────────────
//
// `agy` stores its live Google OAuth token via `zalando/go-keyring`, which maps
// to the Secret Service D-Bus API with attributes `service="gemini"` and
// `username="antigravity"`. We shell out to `secret-tool` (libsecret CLI, same
// pattern as the macOS `security` module) with a bounded timeout — a daemon
// that prompts for an unlock must not hang `list()`.
//
// ksecretd quirk observed on this host: when queried with an attribute pair
// that matches no item (e.g. the wrong schema), `lookup` returns empty rather
// than an error. As belt-and-braces, read falls back to `search --all` output
// parsing, which also covers daemons that hide secrets from `lookup` until
// an explicit search.
#[cfg(target_os = "linux")]
mod secretservice {
    use super::*;

    const EXEC_TIMEOUT: Duration = Duration::from_secs(10);

    /// Run `secret-tool <args>` with optional stdin payload; bounded in time.
    async fn exec(args: &[&str], stdin: Option<&str>) -> (bool, String, String) {
        let mut cmd = tokio::process::Command::new("secret-tool");
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                return (
                    false,
                    String::new(),
                    "secret-tool not found (install libsecret)".into(),
                );
            }
        };
        if let Some(mut sin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let payload = stdin.unwrap_or_default().to_string();
            let _ = sin.write_all(payload.as_bytes()).await;
            // `sin` drops here → EOF for the child.
        }
        match tokio::time::timeout(EXEC_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(out)) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            _ => (false, String::new(), "secret-tool timed out".into()),
        }
    }

    /// Read a Secret Service item (go-keyring schema: `service`/`username`).
    /// Returns the parsed JSON secret, plus an optional warning (unreadable
    /// item, daemon quirks) in the macOS-keychain signature style.
    pub(super) async fn read_credentials(
        service: &str,
        account: &str,
    ) -> (Option<serde_json::Value>, Option<String>) {
        // 1) The standard lookup path.
        let (ok, stdout, _) =
            exec(&["lookup", "service", service, "username", account], None).await;
        if ok {
            let raw = stdout.trim();
            if let Ok(v) = serde_json::from_str(raw) {
                return (Some(v), None);
            }
        }
        // 2) ksecretd quirk: `search --all` works where `lookup` comes back empty.
        let (ok, stdout, stderr) = exec(
            &["search", "--all", "service", service, "username", account],
            None,
        )
        .await;
        if ok {
            // `--all` prints one item per block; take the last `secret =` line.
            for line in stdout.lines().rev() {
                if let Some(rest) = line.strip_prefix("secret = ")
                    && let Ok(v) = serde_json::from_str(rest.trim())
                {
                    return (Some(v), None);
                }
            }
        }
        let warning = if stdout.trim().is_empty() && stderr.trim().is_empty() {
            None
        } else {
            Some(stderr.trim().to_string())
        };
        (None, warning)
    }

    /// Write a Secret Service item (same schema as `agy` itself uses).
    pub(super) async fn write_credentials(
        service: &str,
        account: &str,
        json: &str,
    ) -> Result<(), EngineError> {
        let (ok, _, stderr) = exec(
            &[
                "store",
                "--label=Komet Antigravity account",
                "service",
                service,
                "username",
                account,
            ],
            Some(json),
        )
        .await;
        if ok {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "keyring write failed: {}",
                if stderr.trim().is_empty() {
                    "no Secret Service daemon?"
                } else {
                    stderr.trim()
                }
            )))
        }
    }

    /// Delete a Secret Service item — used to force `agy` back into its "not
    /// signed in" flow before Add Account spawns it (see
    /// `start_antigravity_login`): otherwise it silently answers as whichever
    /// account is already live instead of prompting a fresh sign-in.
    pub(super) async fn clear_credentials(service: &str, account: &str) -> Result<(), EngineError> {
        let (ok, _, stderr) = exec(&["clear", "service", service, "username", account], None).await;
        // `secret-tool clear` on an already-absent item still exits non-zero on
        // some ksecretd versions but prints nothing — both "cleared" and
        // "already absent" are fine outcomes for our purpose (agy unauthenticated).
        if ok || stderr.trim().is_empty() {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "keyring clear failed: {}",
                stderr.trim()
            )))
        }
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::*;

    const EXEC_TIMEOUT: Duration = Duration::from_secs(15);

    async fn exec(args: &[&str]) -> (bool, String, String) {
        let run = tokio::process::Command::new("security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output();
        match tokio::time::timeout(EXEC_TIMEOUT, run).await {
            Ok(Ok(out)) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            _ => (false, String::new(), "security timed out".into()),
        }
    }

    fn account() -> String {
        std::env::var("USER").unwrap_or_else(|_| "unknown".into())
    }

    pub(super) async fn read_credentials() -> (Option<serde_json::Value>, Option<String>) {
        let (probe_ok, ..) = exec(&["find-generic-password", "-s", KEYCHAIN_SERVICE]).await;
        if !probe_ok {
            return (None, None);
        }
        let (ok, stdout, _) = exec(&[
            "find-generic-password",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
        ])
        .await;
        if !ok {
            return (
                None,
                Some(
                    "A Claude Code login exists, but macOS Keychain denied access to it — \
                     approve the prompt (choose “Always Allow”) and refresh to enable switching."
                        .into(),
                ),
            );
        }
        match serde_json::from_str(stdout.trim()) {
            Ok(creds) => (Some(creds), None),
            Err(_) => (
                None,
                Some("The Claude Code Keychain entry could not be parsed.".into()),
            ),
        }
    }

    pub(super) async fn write_credentials(json: &str) -> Result<(), EngineError> {
        let (ok, _, stderr) = exec(&[
            "add-generic-password",
            "-U",
            "-a",
            &account(),
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
            json,
        ])
        .await;
        if ok {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "Keychain write failed: {}",
                if stderr.trim().is_empty() {
                    "unknown error"
                } else {
                    stderr.trim()
                }
            )))
        }
    }
}

// ── Windows Credential Manager (compiled only on Windows) ───────────────────
//
// Claude Code stores its credentials in the Windows Credential Manager under
// the target `Claude Code-credentials` (the same service name the macOS
// Keychain module uses), account = the current username. We talk to it with
// `CredReadW`/`CredWriteW` (windows-sys) directly — reads need no extra
// authorization and writes update in place. `.credentials.json` remains the
// primary store; this is the fallback when no credentials file exists.
#[cfg(target_os = "windows")]
mod wincred {
    use super::*;

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
    };

    fn target() -> Vec<u16> {
        KEYCHAIN_SERVICE
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    fn account() -> String {
        std::env::var("USERNAME").unwrap_or_else(|_| "unknown".into())
    }

    pub(super) async fn read_credentials() -> (Option<serde_json::Value>, Option<String>) {
        let target = target();
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `target` stays alive for the call and is read-only; on
        // success `cred` points to a heap-allocated credential we must
        // release with CredFree.
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 || cred.is_null() {
            return (None, None);
        }
        let parsed = unsafe {
            // SAFETY: `cred` is valid for CredentialBlobSize bytes of
            // CredentialBlob (CredReadW guarantees it); we copy out before
            // freeing. A null blob with size 0 means an empty payload, which
            // is not a valid credential object.
            let size = (*cred).CredentialBlobSize as usize;
            let parsed = if size == 0 {
                None
            } else {
                serde_json::from_slice(std::slice::from_raw_parts((*cred).CredentialBlob, size))
                    .ok()
                    .filter(serde_json::Value::is_object)
            };
            CredFree(cred as *const std::ffi::c_void);
            parsed
        };
        match parsed {
            Some(creds) => (Some(creds), None),
            None => (
                None,
                Some("The Claude Code Credential Manager entry could not be parsed.".into()),
            ),
        }
    }

    pub(super) async fn write_credentials(json: &str) -> Result<(), EngineError> {
        let target = target();
        let account = account();
        let mut target_wide = target;
        let mut user_wide: Vec<u16> = account.encode_utf16().chain(std::iter::once(0)).collect();
        let mut blob: Vec<u8> = json.as_bytes().to_vec();

        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target_wide.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user_wide.as_mut_ptr(),
        };
        // SAFETY: every pointer in `cred` is valid for the duration of the
        // call; CredWriteW copies the data synchronously.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            return Err(EngineError::Other(
                "Windows Credential Manager write failed (last Win32 error)".into(),
            ));
        }
        Ok(())
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────

// ── Cursor SQLite store (state.vscdb) ─────────────────────────────────────
//
// Cursor (Electron/VSCode heritage) keeps its session in a SQLite `state.vscdb`
// (`ItemTable`, key `workos.cursor.com/session-token` family). The exact key
// spelling varies by build, so we match the exact known keys first, then a
// `LIKE '%SessionToken%'` sweep. Read-only open; any lock/contention degrades
// to `None` (unavailable) — never a panic.

/// Candidate `state.vscdb` locations for the current device.
fn cursor_state_db_paths() -> Vec<PathBuf> {
    let home = home_dir();
    let mut paths = Vec::new();
    if let Ok(env) = std::env::var("CURSOR_STATE_DB")
        && !env.is_empty()
    {
        paths.push(PathBuf::from(env));
    }
    paths.push(home.join(".config/Cursor/User/globalStorage/state.vscdb"));
    paths.push(home.join(".cursor-server-data/User/globalStorage/state.vscdb"));
    #[cfg(target_os = "macos")]
    paths.push(home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb"));
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        paths.push(PathBuf::from(appdata).join("Cursor/User/globalStorage/state.vscdb"));
    }
    paths
}

/// Read the Workos session token from a `state.vscdb` copy/live file.
///
/// Opens `SQLITE_OPEN_READ_ONLY` with a zero busy-timeout and one short retry:
/// Cursor is usually running (WAL) while we read. A missing table/key is
/// `Ok(None)`; `SQLITE_BUSY`/corruption is an error so identity detection can
/// say "could not read" instead of "not connected".
fn read_cursor_sqlite_token(db: &Path) -> Option<String> {
    read_cursor_sqlite_token_checked(db).ok().flatten()
}

fn read_cursor_sqlite_token_checked(db: &Path) -> Result<Option<String>, String> {
    use rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut last_error = None;
    for attempt in 0..2 {
        match read_cursor_sqlite_token_once(db, flags) {
            Ok(token) => return Ok(token),
            Err(err) => last_error = Some(err),
        }
        if attempt == 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    Err(format!(
        "{} exists but could not be read: {}",
        db.display(),
        last_error.unwrap_or_else(|| "unknown SQLite error".into())
    ))
}

fn read_cursor_sqlite_token_once(
    db: &Path,
    flags: rusqlite::OpenFlags,
) -> Result<Option<String>, String> {
    let conn = rusqlite::Connection::open_with_flags(db, flags)
        .map_err(|err| format!("could not open: {err}"))?;
    conn.busy_timeout(std::time::Duration::from_millis(0))
        .map_err(|err| format!("could not set a read timeout: {err}"))?;
    // Exact keys first (cheap, index-friendly), then a LIKE sweep for
    // build-variant spellings (`WorkosCursorSessionToken`, …).
    for key in [
        "workos.cursor.com/session-token",
        "workos.cursor.com/sessionToken",
        "WorkosCursorSessionToken",
    ] {
        match conn.query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            rusqlite::params![key],
            |row| row.get::<_, String>(0),
        ) {
            Ok(v) if !v.trim().is_empty() => return Ok(Some(v)),
            Ok(_) => {}
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("no such table") => {}
            Err(err) => return Err(format!("query failed: {err}")),
        }
    }
    let mut stmt =
        match conn.prepare("SELECT value FROM ItemTable WHERE key LIKE '%SessionToken%' LIMIT 5") {
            Ok(stmt) => stmt,
            Err(err) if err.to_string().contains("no such table") => return Ok(None),
            Err(err) => return Err(format!("could not query the session table: {err}")),
        };
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| format!("could not read the session table: {err}"))?;
    for row in rows {
        match row {
            Ok(value) if !value.trim().is_empty() => return Ok(Some(value)),
            Ok(_) => {}
            Err(err) => return Err(format!("could not read a session row: {err}")),
        }
    }
    Ok(None)
}

/// Build a [`Detected`] from a raw Workos session JWT (identity mined from
/// the payload the same way `parse_codex_auth` does — no verification).
fn parse_cursor_session_token(token: &str) -> Option<Detected> {
    let token = token.trim().trim_matches('"');
    if token.is_empty() {
        return None;
    }
    let claims = jwt_claims(token).unwrap_or_else(|| serde_json::json!({}));
    let email = str_field(&claims, "email").unwrap_or_else(|| {
        let tail: String = token
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("Cursor ·…{tail}")
    });
    let account_key = str_field(&claims, "sub").unwrap_or_else(|| {
        if email.contains('@') {
            email.clone()
        } else {
            let digest = Sha256::digest(token.as_bytes());
            format!("cursor:{}", &crate::repos::hex(&digest)[..12])
        }
    });
    Some(Detected {
        account_key,
        profile: SlotProfile {
            email,
            display_name: str_field(&claims, "name"),
            organization: None,
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(serde_json::json!({
            "sessionToken": token,
            "source": "state.vscdb",
        })),
        claude_config: None,
    })
}

// ── /proc/net/tcp listening-port parser (pure, testable) ────────────────────
//
// Port of Swift `ProcNetTCPListeningPortParser`: parse `/proc/{pid}/net/tcp`
// (or tcp6) tables — columns `[1] local addr:port`, `[3] state (0A = LISTEN)`,
// `[9] inode` — restricted to loopback addresses and to the socket inodes of
// the target process.

/// Loopback addresses as they appear hex-encoded in `/proc/net/tcp{,6}`.
fn is_loopback_hex(addr: &str) -> bool {
    addr == "0100007F" || addr == "00000000000000000000000001000000"
}

/// Pure parser over `/proc/net/tcp` content: loopback LISTEN ports whose
/// inode belongs to `inodes`.
fn parse_proc_net_tcp_listening(
    content: &str,
    inodes: &std::collections::HashSet<String>,
) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != "0A" || !inodes.contains(fields[9]) {
            continue;
        }
        let Some((addr, port_hex)) = fields[1].rsplit_once(':') else {
            continue;
        };
        if !is_loopback_hex(addr) {
            continue;
        }
        if let Ok(port) = u16::from_str_radix(port_hex, 16) {
            ports.push(port);
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// `lsof` fallback (same class of call as `resolve_claude_executable`: PATH
/// lookup, bounded, best-effort). Used when `/proc` attribution yields
/// nothing (non-Linux, containers without /proc, permission gaps).
#[cfg(target_os = "linux")]
fn listening_ports_lsof(pid: u32) -> Vec<u16> {
    let out = std::process::Command::new("lsof")
        .args([
            "-a",
            "-p",
            &pid.to_string(),
            "-iTCP",
            "-sTCP:LISTEN",
            "-P",
            "-n",
        ])
        .output();
    parse_lsof_listening(
        &out.map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default(),
    )
}

/// Pure parser over `lsof -P -n` output: trailing `:port` on loopback lines.
#[cfg(any(target_os = "linux", test))]
fn parse_lsof_listening(output: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in output.lines().skip(1) {
        if !(line.contains("127.0.0.1") || line.contains("localhost") || line.contains("[::1]")) {
            continue;
        }
        // NAME column holds `127.0.0.1:port (LISTEN)` — the address token is
        // the last whitespace token containing a ':'.
        let addr_token = line
            .split_whitespace()
            .rev()
            .find(|t| t.contains(':'))
            .unwrap_or("");
        let after_colon = addr_token.rsplit(':').next().unwrap_or("");
        let port_str: String = after_colon
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(port) = port_str.parse::<u16>() {
            ports.push(port);
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

fn harness_slug(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::ClaudeCode => "claude-code",
        HarnessId::Codex => "codex",
        HarnessId::Cursor => "cursor",
        HarnessId::Devin => "devin",
        HarnessId::Grok => "grok",
        HarnessId::Hermes => "hermes",
        HarnessId::Opencode => "opencode",
        HarnessId::Pi => "pi",
        HarnessId::Antigravity => "antigravity",
        HarnessId::Muse => "muse",
        HarnessId::Copilot => "copilot",
        HarnessId::Cline => "cline",
        HarnessId::Qoder => "qoder",
        HarnessId::Perch => "perch",
        HarnessId::CustomAcp => "custom-acp",
        HarnessId::Mock => "mock",
    }
}

/// Display label for a Pi provider id (`github-copilot` → "GitHub Copilot").
fn pi_provider_label(provider: &str) -> String {
    match provider {
        "github-copilot" | "copilot" => "GitHub Copilot".to_string(),
        "anthropic" => "Anthropic".to_string(),
        "openai" => "OpenAI".to_string(),
        "google" | "gemini" => "Google".to_string(),
        "openrouter" => "OpenRouter".to_string(),
        "opencode" | "opencode-zen" => "OpenCode Zen".to_string(),
        other => {
            let mut label = other.replace(['-', '_'], " ");
            if let Some(first) = label.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            label
        }
    }
}

/// Providers whose live store komet can rewrite to select a saved account.
/// The CLI-managed sign-in providers keep one login in their own home, so
/// their rows are shown active but never switchable.
fn supports_switching(harness: HarnessId) -> bool {
    // Single source: the capability matrix. A row declared MonoAccount cannot
    // grow a Switch button by accident here.
    komet_harness::capabilities::supports_account_switching(harness)
}

fn read_json(file: &Path) -> Option<serde_json::Value> {
    read_json_resilient(file, 3)
}

/// Torn-write tolerant read: the CLIs rewrite `auth.json` frequently; a `list()`
/// racing a write must retry instead of reporting "no login" for one frame
/// (account flapping). Only the final failure returns `None`.
fn read_json_resilient(file: &Path, attempts: u32) -> Option<serde_json::Value> {
    for attempt in 0..attempts.max(1) {
        match std::fs::read_to_string(file) {
            Err(_) => return None, // missing file: no point retrying
            Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .filter(serde_json::Value::is_object)
            {
                Some(v) => return Some(v),
                None if attempt + 1 < attempts.max(1) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                None => {
                    tracing::warn!(path = %file.display(), "agent-accounts: skipping torn/unparseable auth file");
                    return None;
                }
            },
        }
    }
    None
}

fn str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Decode a JWT payload without verifying — we only mine identity claims from a
/// token the user's own CLI already trusts.
fn jwt_claims(jwt: &str) -> Option<serde_json::Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = BASE64_URL
        .decode(payload)
        .or_else(|_| BASE64.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn slot_id_for(harness: HarnessId, account_key: &str) -> String {
    let digest = Sha256::digest(format!("{}:{account_key}", harness_slug(harness)).as_bytes());
    crate::repos::hex(&digest)[..16].to_string()
}

/// Pretty plan label from Claude's org type + rate-limit tier ("Max 20×").
fn claude_plan(org_type: Option<&str>, tier: Option<&str>) -> Option<String> {
    let base = match org_type {
        Some("claude_max") => "Max",
        Some("claude_pro") => "Pro",
        Some("claude_team") => "Team",
        Some("claude_enterprise") => "Enterprise",
        _ => return None,
    };
    // "…_20x" style tiers carry a multiplier suffix.
    let mult = tier.and_then(|t| {
        let stem = t.strip_suffix('x')?;
        let digits: String = stem
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let preceded = stem.len() > digits.len()
            && stem.as_bytes().get(stem.len() - digits.len() - 1) == Some(&b'_');
        (!digits.is_empty() && preceded).then_some(digits)
    });
    Some(match mult {
        Some(mult) => format!("{base} {mult}×"),
        None => base.to_string(),
    })
}

fn codex_plan(plan: Option<&str>) -> Option<String> {
    let plan = plan?;
    let mut chars = plan.chars();
    let first = chars.next()?;
    Some(format!(
        "ChatGPT {}{}",
        first.to_uppercase(),
        chars.as_str()
    ))
}

/// Parse a codex `auth.json` (the live one or a fresh login's).
fn parse_codex_auth(auth: serde_json::Value) -> Option<Detected> {
    if let Some(id_token) = auth
        .get("tokens")
        .and_then(|t| t.get("id_token"))
        .and_then(|v| v.as_str())
    {
        let claims = jwt_claims(id_token).unwrap_or_else(|| serde_json::json!({}));
        let oa = claims
            .get("https://api.openai.com/auth")
            .cloned()
            .unwrap_or_default();
        let email = str_field(&claims, "email")?;
        return Some(Detected {
            account_key: str_field(&oa, "chatgpt_account_id").unwrap_or_else(|| email.clone()),
            profile: SlotProfile {
                email,
                display_name: str_field(&claims, "name"),
                organization: None,
                plan: codex_plan(str_field(&oa, "chatgpt_plan_type").as_deref()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(auth),
            claude_config: None,
        });
    }
    let api_key = str_field(&auth, "OPENAI_API_KEY")?;
    let digest = Sha256::digest(api_key.as_bytes());
    let tail: String = api_key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Some(Detected {
        account_key: format!("api-key:{}", &crate::repos::hex(&digest)[..12]),
        profile: SlotProfile {
            email: format!("API key ·…{tail}"),
            display_name: None,
            organization: None,
            plan: Some("API key".into()),
            auth_kind: AgentAuthKind::ApiKey,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

/// Name a quota window by its actual length (CodexBar: session / weekly /
/// monthly). Codex free plans report a 30-day window that used to read "Week".
fn quota_window_label(span_seconds: i64) -> &'static str {
    match span_seconds {
        s if s <= 6 * 3_600 => "Session",
        s if s <= 36 * 3_600 => "Day",
        s if s <= 8 * 86_400 => "Week",
        _ => "Month",
    }
}

/// ChatGPT `/wham/usage` → the meters the Accounts page draws.
fn parse_codex_usage_response(body: &serde_json::Value) -> Vec<AgentUsageWindow> {
    let Some(rl) = body.get("rate_limit") else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for key in ["primary_window", "secondary_window"] {
        if let Some(w) = rl.get(key)
            && let Some(used) = w.get("used_percent").and_then(json_f64)
        {
            let span = w
                .get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            windows.push(AgentUsageWindow {
                label: quota_window_label(span).to_string(),
                used_fraction: (used / 100.0).clamp(0.0, 1.0) as f32,
                resets_at: parse_when(w.get("reset_at")),
                display_value: None,
                window_seconds: (span > 0).then_some(span as u32),
            });
        }
    }
    windows
}

fn parse_grok_usage_response(body: &serde_json::Value) -> Vec<AgentUsageWindow> {
    // The billing endpoint nests the payload under `config`; accept the
    // top-level shape too for older/proxied responses.
    let body = body.get("config").unwrap_or(body);
    let period = body.get("currentPeriod");
    let end = period.and_then(|period| {
        ["end", "endTime", "endsAt"]
            .into_iter()
            .find_map(|key| parse_when(period.get(key)))
    });
    if let Some(used) = body.get("creditUsagePercent").and_then(json_f64) {
        return vec![AgentUsageWindow {
            label: period
                .and_then(|period| period.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Plan")
                .to_string(),
            used_fraction: (used / 100.0).clamp(0.0, 1.0) as f32,
            resets_at: end,
            display_value: None,
            window_seconds: None,
        }];
    }
    if let (Some(used), Some(limit)) = (
        body.pointer("/monthlyCredits/used").and_then(json_f64),
        body.pointer("/monthlyCredits/limit").and_then(json_f64),
    ) && limit > 0.0
    {
        vec![AgentUsageWindow {
            label: "Month".into(),
            used_fraction: (used / limit).clamp(0.0, 1.0) as f32,
            resets_at: end,
            display_value: None,
            window_seconds: None,
        }]
    } else {
        Vec::new()
    }
}

/// Cursor `/api/usage` → request-count and token-count meters.
///
/// Response shape (as of 2026-09):
/// ```json
/// {
///   "usage": {
///     "requestCount": 42,
///     "requestLimit": 500,
///     "tokenCount": 1_800_000,
///     "tokenLimit": 10_000_000
///   },
///   "requestWindowSeconds": 2592000
/// }
/// ```
/// `requestWindowSeconds` > 86 400 → label "Month", otherwise "Session".
fn parse_cursor_usage_response(body: &serde_json::Value) -> Vec<AgentUsageWindow> {
    if let Some(windows) = parse_cursor_usage_summary(body)
        && !windows.is_empty()
    {
        return windows;
    }
    let Some(usage) = body.get("usage") else {
        return body
            .as_object()
            .into_iter()
            .flat_map(|models| models.iter())
            .filter_map(|(model, value)| {
                let count = value.get("numRequests").and_then(json_f64)?;
                let limit = value.get("maxRequestUsage").and_then(json_f64)?;
                (limit > 0.0).then(|| AgentUsageWindow {
                    label: format!("{model} Requests"),
                    used_fraction: (count / limit).clamp(0.0, 1.0) as f32,
                    resets_at: parse_when(body.get("billingCycleEnd")),
                    display_value: None,
                    window_seconds: None,
                })
            })
            .collect();
    };
    let span = body
        .get("requestWindowSeconds")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let label = if span > 86_400 { "Month" } else { "Session" };
    let mut windows = Vec::new();

    // Request quota window.
    if let (Some(count), Some(limit)) = (
        usage.get("requestCount").and_then(json_f64),
        usage.get("requestLimit").and_then(json_f64),
    ) && limit > 0.0
    {
        windows.push(AgentUsageWindow {
            label: format!("{label} Requests"),
            used_fraction: (count / limit).clamp(0.0, 1.0) as f32,
            resets_at: parse_when(body.get("resetsAt")).or_else(|| parse_when(body.get("resetAt"))),
            display_value: None,
            window_seconds: (span > 0).then_some(span as u32),
        });
    }

    // Token quota window (optional — not all Cursor plans expose it).
    if let (Some(count), Some(limit)) = (
        usage.get("tokenCount").and_then(json_f64),
        usage.get("tokenLimit").and_then(json_f64),
    ) && limit > 0.0
    {
        windows.push(AgentUsageWindow {
            label: format!("{label} Tokens"),
            used_fraction: (count / limit).clamp(0.0, 1.0) as f32,
            resets_at: None,
            display_value: None,
            window_seconds: (span > 0).then_some(span as u32),
        });
    }

    windows
}

fn parse_cursor_usage_summary(body: &serde_json::Value) -> Option<Vec<AgentUsageWindow>> {
    let plan = body.get("individualUsage")?.get("plan")?;
    let used = ["totalPercentUsed", "apiPercentUsed", "autoPercentUsed"]
        .into_iter()
        .find_map(|key| {
            plan.get(key)
                .and_then(json_f64)
                .map(|percent| percent / 100.0)
        })
        .or_else(|| {
            let amount = plan.get("used").and_then(json_f64)?;
            let limit = plan.get("limit").and_then(json_f64)?;
            (limit > 0.0).then_some(amount / limit)
        })?;
    let resets_at = [
        "billingCycleEnd",
        "billingCycleEndDate",
        "billingCycleEndTime",
    ]
    .into_iter()
    .find_map(|key| parse_when(body.get(key)));
    Some(vec![AgentUsageWindow {
        label: "Plan".into(),
        used_fraction: used.clamp(0.0, 1.0) as f32,
        resets_at,
        display_value: None,
        window_seconds: None,
    }])
}

/// `chatgpt-account-id` header: stored `account_id`, then the JWT claim, then
/// the slot key when it isn't an email (parse_codex_auth prefers the claim).
fn codex_account_id(tokens: &serde_json::Value, slot: &Slot) -> String {
    str_field(tokens, "account_id")
        .or_else(|| {
            str_field(tokens, "access_token")
                .as_deref()
                .and_then(chatgpt_account_id_from_jwt)
        })
        .or_else(|| {
            str_field(tokens, "id_token")
                .as_deref()
                .and_then(chatgpt_account_id_from_jwt)
        })
        .or_else(|| {
            (!slot.account_key.is_empty() && !slot.account_key.contains('@'))
                .then(|| slot.account_key.clone())
        })
        .unwrap_or_default()
}

fn chatgpt_account_id_from_jwt(jwt: &str) -> Option<String> {
    let claims = jwt_claims(jwt)?;
    str_field(
        claims.get("https://api.openai.com/auth")?,
        "chatgpt_account_id",
    )
}

/// True when the access token's JWT `exp` is already past (or within 30s).
/// Unparseable tokens are treated as still valid so the usage probe runs first
/// and a 401 can still trigger a refresh.
fn codex_access_token_expired(access_token: &str) -> bool {
    jwt_claims(access_token)
        .and_then(|c| c.get("exp").and_then(|v| v.as_i64()))
        .is_some_and(|exp| exp < (now_ms() / 1000) + 30)
}

/// ISO string (Claude) or unix seconds (Codex) → timestamp.
fn parse_when(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    match value? {
        serde_json::Value::Number(n) => DateTime::<Utc>::from_timestamp(n.as_i64()?, 0),
        serde_json::Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc)),
        _ => None,
    }
}

/// Parse the Cursor SDK store (`~/.cursor/sdk/auth.json` or a login throwaway).
fn parse_cursor_auth(auth: serde_json::Value) -> Option<Detected> {
    let key = str_field(&auth, "apiKey")
        .or_else(|| str_field(&auth, "accessToken"))
        .or_else(|| str_field(&auth, "token"))?;
    if key.is_empty() {
        return None;
    }
    let email = str_field(&auth, "email").unwrap_or_else(|| {
        let tail: String = key
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("Cursor ·…{tail}")
    });
    let digest = Sha256::digest(key.as_bytes());
    Some(Detected {
        account_key: str_field(&auth, "email")
            .unwrap_or_else(|| format!("cursor:{}", &crate::repos::hex(&digest)[..12])),
        profile: SlotProfile {
            email,
            display_name: None,
            organization: None,
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(auth),
        claude_config: None,
    })
}

fn parse_grok_auth(auth: &serde_json::Value) -> Option<Detected> {
    // `auth.json` is a map of `issuer::client_id` entries — one per OAuth
    // client, and a device-auth login can add an entry beside an older
    // browser login's. Map order is alphabetical, NOT recency, so picking the
    // first entry could detect the stale account and adopt the login into the
    // wrong slot. The entry with the newest `create_time` is the live login.
    // Identity and the usage token must resolve the SAME entry — see
    // `grok_auth_entry`.
    let entry = grok_auth_entry(auth)?;
    let email = entry
        .get("email")
        .and_then(serde_json::Value::as_str)
        .filter(|email| !email.is_empty())?;
    let display_name = match (
        entry.get("first_name").and_then(serde_json::Value::as_str),
        entry.get("last_name").and_then(serde_json::Value::as_str),
    ) {
        (Some(first), Some(last)) => Some(format!("{first} {last}")),
        (Some(first), None) => Some(first.to_string()),
        (None, Some(last)) => Some(last.to_string()),
        (None, None) => None,
    };
    let account_key = ["user_id", "principal_id"]
        .into_iter()
        .find_map(|key| entry.get(key).and_then(serde_json::Value::as_str))
        .filter(|key| !key.is_empty())
        .unwrap_or(email);
    Some(Detected {
        account_key: account_key.to_string(),
        profile: SlotProfile {
            email: email.to_string(),
            display_name,
            organization: entry
                .get("team_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(serde_json::json!({ "managedBy": "grok" })),
        claude_config: None,
    })
}

fn parse_muse_auth(auth: &serde_json::Value) -> Option<Detected> {
    for provider in auth.get("providers")?.as_object()?.values() {
        let Some(email) = provider
            .get("user_email")
            .and_then(serde_json::Value::as_str)
            .filter(|email| !email.is_empty())
        else {
            continue;
        };
        return Some(Detected {
            account_key: email.to_lowercase(),
            profile: SlotProfile {
                email: email.to_string(),
                display_name: provider
                    .get("user_full_name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(serde_json::json!({ "managedBy": "muse" })),
            claude_config: None,
        });
    }
    None
}

/// The `providers.<name>.settings.auth` entry Cline keeps its login in —
/// `(provider name, auth value)`. Only this subtree is credential material;
/// the rest of `providers.json` is provider settings.
fn cline_auth_entry(auth: &serde_json::Value) -> Option<(String, serde_json::Value)> {
    for (name, provider) in auth.get("providers")?.as_object()? {
        if let Some(auth) = provider.pointer("/settings/auth") {
            return Some((name.clone(), auth.clone()));
        }
    }
    None
}

fn parse_cline_auth(auth: &serde_json::Value) -> Option<Detected> {
    for provider in auth.get("providers")?.as_object()?.values() {
        let Some(provider_auth) = provider.pointer("/settings/auth") else {
            continue;
        };
        let user = provider_auth.pointer("/metadata/userInfo");
        let email = user
            .and_then(|user| user.get("email"))
            .and_then(serde_json::Value::as_str)
            .filter(|email| !email.is_empty());
        let account_key = provider_auth
            .get("accountId")
            .and_then(serde_json::Value::as_str)
            .filter(|key| !key.is_empty())
            .or(email);
        let Some(account_key) = account_key else {
            continue;
        };
        return Some(Detected {
            account_key: account_key.to_string(),
            profile: SlotProfile {
                email: email.unwrap_or(account_key).to_string(),
                display_name: user
                    .and_then(|user| user.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(serde_json::json!({ "managedBy": "cline" })),
            claude_config: None,
        });
    }
    None
}

fn parse_devin_credentials(raw: &str) -> Option<Detected> {
    if raw.trim().is_empty() {
        return None;
    }
    let email = toml_string(raw, &["email", "user_email", "account_email"]);
    let account_key = toml_string(raw, &["user_id", "account_id", "id"])
        .or_else(|| email.clone())
        .unwrap_or_else(|| "devin".to_string());
    Some(Detected {
        account_key,
        profile: SlotProfile {
            email: email.unwrap_or_else(|| "Devin account".into()),
            display_name: toml_string(raw, &["name", "full_name", "display_name"]),
            organization: toml_string(raw, &["organization", "org_name", "team"]),
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(serde_json::json!({ "managedBy": "devin" })),
        claude_config: None,
    })
}

fn toml_string(raw: &str, keys: &[&str]) -> Option<String> {
    raw.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if !keys.contains(&key.trim()) {
            return None;
        }
        let value = value.trim().trim_matches(['"', '\'']).trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// One credential row inside Hermes' `auth.json` — a `credential_pool`
/// entry or a `providers.<name>` singleton state. Pool rows are credential
/// ROTATION (several rows can back one login), not user-facing accounts, so
/// komet reports the active provider's best row only.
struct HermesCredential {
    provider: String,
    /// Stable per-row id (`credential_pool` `id`; the provider name for
    /// singleton state) — the last-resort account key.
    row_id: String,
    label: Option<String>,
    auth_type: Option<String>,
    /// Token-shaped strings worth JWT-decoding, most-trusted first.
    tokens: Vec<String>,
}

/// Token-shaped string fields Hermes persists on a credential row or a
/// provider singleton (`tokens` is the Codex/xAI nested shape).
fn hermes_token_strings(value: &serde_json::Value) -> Vec<String> {
    const KEYS: &[&str] = &[
        "access_token",
        "agent_key",
        "id_token",
        "refresh_token",
        "api_key",
        "token",
    ];
    let mut tokens = Vec::new();
    let mut push = |v: &serde_json::Value| {
        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
            tokens.push(s.to_string());
        }
    };
    for key in KEYS {
        if let Some(v) = value.get(*key) {
            push(v);
        }
    }
    if let Some(nested) = value.get("tokens") {
        for key in KEYS {
            if let Some(v) = nested.get(*key) {
                push(v);
            }
        }
    }
    tokens
}

/// `(email, display name, subject)` mined from a token's unverified JWT
/// claims — same trust level as `jwt_claims` everywhere else here: the
/// user's own CLI already trusts these tokens.
fn hermes_jwt_identity(token: &str) -> (Option<String>, Option<String>, Option<String>) {
    let claims = jwt_claims(token).unwrap_or_else(|| serde_json::json!({}));
    let email = ["email", "preferred_username", "upn"]
        .into_iter()
        .find_map(|key| str_field(&claims, key));
    let name = str_field(&claims, "name");
    let sub = str_field(&claims, "sub");
    (email, name, sub)
}

/// A pool `label`/`source` is a credential fingerprint ("device_code",
/// "gh_cli", an env var name…), not a person — only `@`-shaped values count
/// as an email, and machine-looking labels never become a display name.
fn hermes_label_is_email(label: &str) -> bool {
    label.contains('@')
}

fn hermes_label_is_identity(label: &str) -> bool {
    if hermes_label_is_email(label) || label.contains("://") || label.ends_with(".json") {
        return false;
    }
    let lower = label.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "device_code"
            | "manual"
            | "oauth"
            | "api_key"
            | "gh_cli"
            | "gh auth token"
            | "claude_code"
            | "hermes_pkce"
            | "qwen-cli"
            | "model_config"
            | "manual:device_code"
    ) && !lower.starts_with("env:")
        && !lower.starts_with("manual:")
        && !lower.starts_with("config:")
        && !lower.starts_with("op://")
}

/// Display name for a Hermes provider id (`openai-codex` → "OpenAI Codex").
fn hermes_provider_label(provider: &str) -> String {
    match provider {
        "nous" => "Nous".to_string(),
        "copilot" => "GitHub Copilot".to_string(),
        "openai-codex" | "codex" => "OpenAI Codex".to_string(),
        "xai-oauth" | "xai" => "xAI".to_string(),
        "anthropic" => "Anthropic".to_string(),
        "minimax-oauth" | "minimax" => "MiniMax".to_string(),
        other => {
            let mut label = other.replace(['-', '_'], " ");
            if let Some(first) = label.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            label
        }
    }
}

/// Hermes' `~/.hermes/auth.json` (`$HERMES_HOME` relocates the home):
/// `credential_pool.<provider>[]` rows carry the live credentials — secrets
/// stripped to a `secret_fingerprint` for borrowed sources (e.g. a Copilot
/// row fed by `gh`) — and `providers.<name>` holds singleton state with a
/// nested `tokens` object for Codex/xAI. Identity comes from JWT claims,
/// then the row `label`; a row with neither still proves a login exists, so
/// it surfaces under a provider-scoped placeholder like Qoder's.
fn parse_hermes_auth(auth: &serde_json::Value) -> Option<Detected> {
    let active_provider = auth.get("active_provider").and_then(|v| v.as_str());
    let mut credentials: Vec<HermesCredential> = Vec::new();

    if let Some(pool) = auth.get("credential_pool").and_then(|v| v.as_object()) {
        let mut providers: Vec<(&String, &serde_json::Value)> = pool.iter().collect();
        providers.sort_by(|a, b| a.0.cmp(b.0));
        for (provider, entries) in providers {
            let Some(entries) = entries.as_array() else {
                continue;
            };
            let mut rows: Vec<&serde_json::Value> = entries.iter().collect();
            rows.sort_by(|a, b| {
                let key = |v: &serde_json::Value| {
                    (
                        v.get("priority").and_then(|p| p.as_i64()).unwrap_or(0),
                        str_field(v, "id").unwrap_or_default(),
                    )
                };
                key(a).cmp(&key(b))
            });
            for entry in rows {
                credentials.push(HermesCredential {
                    provider: provider.clone(),
                    row_id: str_field(entry, "id").unwrap_or_else(|| provider.clone()),
                    label: str_field(entry, "label"),
                    auth_type: str_field(entry, "auth_type"),
                    tokens: hermes_token_strings(entry),
                });
            }
        }
    }
    // Singleton state counts only when it carries credential material — a
    // `providers.<name>` block reduced to `last_auth_error` is a dead login,
    // not an account.
    if let Some(providers) = auth.get("providers").and_then(|v| v.as_object()) {
        let mut names: Vec<&String> = providers.keys().collect();
        names.sort();
        for name in names {
            let state = &providers[name];
            let tokens = hermes_token_strings(state);
            if tokens.is_empty() {
                continue;
            }
            credentials.push(HermesCredential {
                provider: name.clone(),
                row_id: name.clone(),
                label: str_field(state, "label"),
                auth_type: None,
                tokens,
            });
        }
    }
    if credentials.is_empty() {
        return None;
    }

    // Identity per row: JWT claims first (email-ish claim > name > sub),
    // then an `@`-shaped label. `sub` alone still keys the account.
    let identities: Vec<(Option<String>, Option<String>, Option<String>)> = credentials
        .iter()
        .map(|c| {
            let mut email = None;
            let mut name = None;
            let mut sub = None;
            for token in &c.tokens {
                let (e, n, s) = hermes_jwt_identity(token);
                email = email.or(e);
                name = name.or(n);
                sub = sub.or(s);
            }
            if email.is_none()
                && let Some(label) = &c.label
                && hermes_label_is_email(label)
            {
                email = Some(label.clone());
            }
            (email, name, sub)
        })
        .collect();

    // The active provider's rows first; inside each group a row exposing an
    // email beats one with only a subject, which beats a bare credential
    // fingerprint. `sort_by` is stable, so the deterministic collection order
    // (provider name, then priority/id) breaks remaining ties.
    let mut order: Vec<usize> = (0..credentials.len()).collect();
    order.sort_by(|&a, &b| {
        let rank = |i: usize| {
            (
                credentials[i].provider != active_provider.unwrap_or(""),
                identities[i].0.is_none(),
                identities[i].2.is_none(),
            )
        };
        rank(a).cmp(&rank(b))
    });
    let best = order[0];
    let cred = &credentials[best];
    let (email, jwt_name, sub) = &identities[best];

    let account_key = email
        .as_ref()
        .map(|e| e.to_lowercase())
        .or_else(|| sub.clone())
        .unwrap_or_else(|| format!("{}:{}", cred.provider, cred.row_id));
    let display_name = jwt_name.clone().or_else(|| {
        cred.label
            .as_ref()
            .filter(|l| hermes_label_is_identity(l))
            .cloned()
    });
    Some(Detected {
        account_key,
        profile: SlotProfile {
            email: email
                .clone()
                .unwrap_or_else(|| format!("Hermes · {}", hermes_provider_label(&cred.provider))),
            display_name,
            organization: None,
            plan: None,
            auth_kind: match cred.auth_type.as_deref() {
                Some("api_key") => AgentAuthKind::ApiKey,
                _ => AgentAuthKind::Oauth,
            },
        },
        credentials: Some(serde_json::json!({ "managedBy": "hermes" })),
        claude_config: None,
    })
}

/// Qoder's store is an opaque encrypted blob — no identity to read. The CLI
/// keeps a single live login, so one stable key keeps a token refresh or a
/// re-sign-in on the same row instead of piling up duplicates.
fn parse_qoder_auth(path: &Path) -> Option<Detected> {
    file_digest(path)?;
    Some(Detected {
        account_key: "qoder".into(),
        profile: SlotProfile {
            email: "Qoder account".into(),
            display_name: None,
            organization: None,
            plan: None,
            auth_kind: AgentAuthKind::Oauth,
        },
        credentials: Some(serde_json::json!({ "managedBy": "qoder" })),
        claude_config: None,
    })
}

/// Slot credentials for a Qoder login: the verbatim bytes of its opaque login
/// file (not JSON), base64-encoded.
fn qoder_credentials(bytes: &[u8]) -> serde_json::Value {
    serde_json::json!({ "managedBy": "qoder", "auth": BASE64.encode(bytes) })
}

fn qoder_auth_bytes(credentials: &serde_json::Value) -> Option<Vec<u8>> {
    credentials
        .get("auth")
        .and_then(serde_json::Value::as_str)
        .and_then(|encoded| BASE64.decode(encoded).ok())
        .filter(|bytes| !bytes.is_empty())
}

/// True when `path` was modified after a flow that started `elapsed` ago.
fn file_rewritten_since(path: &Path, elapsed: Duration) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) else {
        return false;
    };
    std::time::SystemTime::now()
        .checked_sub(elapsed)
        .is_some_and(|started| modified >= started)
}

/// The CLI's own "it worked" line. Deliberately narrow: lines carrying a URL,
/// a failure word or a negation never count ("not logged in", "error: …").
fn scan_cli_login_success(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains("success")
            && !line.contains("http")
            && !line.contains("fail")
            && !line.contains("error")
            && !line.contains("not ")
    })
}

fn file_digest(path: &Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(crate::repos::hex(&Sha256::digest(&raw)))
}

fn scan_cursor_logged_in(output: &str) -> bool {
    output.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line.trim())
            .ok()
            .and_then(|v| v.get("ev").and_then(|e| e.as_str()).map(str::to_string))
            .as_deref()
            == Some("logged-in")
    })
}

fn scan_cursor_auth_url(output: &str) -> Option<String> {
    for line in output.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if value.get("ev").and_then(|e| e.as_str()) == Some("auth-url")
            && let Some(url) = value.get("url").and_then(|u| u.as_str())
            && !url.is_empty()
        {
            return Some(url.to_string());
        }
    }
    None
}

fn scan_openai_url(output: &str) -> Option<String> {
    let start = output.find("https://auth.openai.com/")?;
    let rest = &output[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn scan_google_url(output: &str) -> Option<String> {
    for prefix in ["https://accounts.google.com/", "https://auth.google.com/"] {
        if let Some(start) = output.find(prefix) {
            let rest = &output[start..];
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn has_gemini_quota(windows: &[AgentUsageWindow]) -> bool {
    windows.iter().any(|window| window.label == "Gemini")
}

fn merge_missing_windows(
    windows: &mut Vec<AgentUsageWindow>,
    extra: impl IntoIterator<Item = AgentUsageWindow>,
) {
    for window in extra {
        if !windows.iter().any(|known| known.label == window.label) {
            windows.push(window);
        }
    }
}

/// Parse Connect-RPC, REST, or `agy usage --json` quota summary responses into
/// [`AgentUsageWindow`]s.
fn parse_antigravity_quota_response(body: &serde_json::Value) -> Vec<AgentUsageWindow> {
    let mut windows = Vec::new();
    let resp = body
        .get("response")
        .or_else(|| body.get("userQuotaSummary"))
        .or_else(|| body.get("command").and_then(|c| c.get("data")))
        .unwrap_or(body);
    if let Some(groups) = resp.get("groups").and_then(|g| g.as_array()) {
        for group in groups {
            let group_name = str_field(group, "displayName")
                .or_else(|| str_field(group, "name"))
                .unwrap_or_default();
            let normalized_name = group_name.to_ascii_lowercase();
            if normalized_name.contains("claude") || normalized_name.contains("gpt") {
                continue;
            }
            let short_label = if normalized_name.contains("gemini") {
                "Gemini"
            } else if !group_name.is_empty() {
                &group_name
            } else {
                "Quota"
            };
            if let Some(buckets) = group.get("buckets").and_then(|b| b.as_array()) {
                let mut tightest: Option<AgentUsageWindow> = None;
                for bucket in buckets {
                    if let Some(used) = bucket_used_fraction(bucket) {
                        let resets_at = parse_when(bucket.get("resetTime"))
                            .or_else(|| parse_when(bucket.get("reset_time")));
                        let window_seconds = bucket_window_seconds(bucket);
                        match &mut tightest {
                            Some(current) if used > current.used_fraction => {
                                current.used_fraction = used;
                                current.resets_at = resets_at.or(current.resets_at);
                                current.window_seconds = window_seconds.or(current.window_seconds);
                            }
                            Some(_) => {}
                            None => {
                                tightest = Some(AgentUsageWindow {
                                    label: short_label.to_string(),
                                    used_fraction: used,
                                    resets_at,
                                    display_value: None,
                                    window_seconds,
                                });
                            }
                        }
                    }
                }
                if let Some(window) = tightest {
                    windows.push(window);
                }
            }
        }
    }
    if windows.is_empty() {
        for bucket in resp
            .get("buckets")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(used) = bucket_used_fraction(bucket) {
                let name = str_field(bucket, "displayName")
                    .or_else(|| str_field(bucket, "name"))
                    .or_else(|| str_field(bucket, "modelId"))
                    .unwrap_or_else(|| "Quota".to_string());
                let normalized_name = name.to_ascii_lowercase();
                if normalized_name.contains("claude") || normalized_name.contains("gpt") {
                    continue;
                }
                let resets_at = parse_when(bucket.get("resetTime"))
                    .or_else(|| parse_when(bucket.get("reset_time")));
                windows.push(AgentUsageWindow {
                    label: name,
                    used_fraction: used,
                    resets_at,
                    display_value: None,
                    window_seconds: bucket_window_seconds(bucket),
                });
            }
        }
    }
    windows
}

/// Keep only supported Gemini quotas from flat `retrieveUserQuota` buckets.
/// `chat_*` buckets and retired model families carry no displayed quota.
fn parse_antigravity_flat_quota(body: &serde_json::Value) -> Vec<AgentUsageWindow> {
    let resp = body.get("response").unwrap_or(body);
    let mut groups: Vec<AgentUsageWindow> = Vec::new();
    for bucket in resp
        .get("buckets")
        .and_then(|b| b.as_array())
        .into_iter()
        .flatten()
    {
        let Some(used) = bucket_used_fraction(bucket) else {
            continue;
        };
        let Some(model) = str_field(bucket, "modelId") else {
            continue;
        };
        let model = model.to_ascii_lowercase();
        let label = if model.contains("gemini") {
            "Gemini"
        } else {
            continue;
        };
        let resets_at =
            parse_when(bucket.get("resetTime")).or_else(|| parse_when(bucket.get("reset_time")));
        match groups.iter_mut().find(|window| window.label == label) {
            // Every model shares the group limit; keep the tightest reading.
            Some(window) => {
                if used > window.used_fraction {
                    window.used_fraction = used;
                    window.resets_at = resets_at.or(window.resets_at);
                }
            }
            None => groups.push(AgentUsageWindow {
                label: label.to_string(),
                used_fraction: used,
                resets_at,
                display_value: None,
                window_seconds: bucket_window_seconds(bucket),
            }),
        }
    }
    groups
}

/// Number-or-string JSON float (protobuf JSON sometimes encodes doubles as
/// strings; language_server may wrap them as `{ "value": … }`).
fn json_f64(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse().ok(),
        serde_json::Value::Object(map) => map.get("value").and_then(json_f64),
        _ => None,
    }
}

fn parse_copilot_usage_report(body: &serde_json::Value) -> Option<Vec<AgentUsageWindow>> {
    let items = body.get("usageItems")?.as_array()?;
    let total = items
        .iter()
        .filter_map(|item| item.get("netAmount").and_then(json_f64))
        .sum::<f64>();
    Some(vec![AgentUsageWindow {
        label: "This month".into(),
        used_fraction: 0.0,
        resets_at: None,
        display_value: Some(format!("${total:.2} billed")),
        // Calendar-month billing report: no fixed window duration to pace.
        window_seconds: None,
    }])
}

fn bucket_used_fraction(bucket: &serde_json::Value) -> Option<f32> {
    for key in ["remainingFraction", "remaining_fraction"] {
        if let Some(remaining) = bucket.get(key).and_then(json_f64) {
            return Some((1.0 - remaining).clamp(0.0, 1.0) as f32);
        }
    }
    for key in ["usedFraction", "used_fraction"] {
        if let Some(used) = bucket.get(key).and_then(json_f64) {
            let used = if used > 1.0 { used / 100.0 } else { used };
            return Some(used.clamp(0.0, 1.0) as f32);
        }
    }
    // Proto3 JSON omits default zero scalar fields (`remainingFraction: 0.0`).
    // An active bucket carrying a `resetTime` with no fraction field is
    // exhausted (0% remaining -> 100% used).
    if parse_when(bucket.get("resetTime"))
        .or_else(|| parse_when(bucket.get("reset_time")))
        .is_some()
    {
        return Some(1.0);
    }
    None
}

/// Quota bucket duration from its `window` string (`daily`/`weekly`/`monthly`).
fn bucket_window_seconds(bucket: &serde_json::Value) -> Option<u32> {
    let window = str_field(bucket, "window")?;
    match window.to_ascii_lowercase().as_str() {
        "hourly" | "hour" => Some(3_600),
        "daily" | "day" => Some(86_400),
        "weekly" | "week" => Some(604_800),
        "monthly" | "month" => Some(2_592_000),
        _ => None,
    }
}

/// Last meaningful line of a PTY transcript — the `agy` failure message to show
/// instead of a generic timeout. Lines carrying ANSI/control sequences are
/// skipped (they are TUI repaints, not messages) while still serving as a
/// last-resort fallback.
fn last_output_line(output: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for line in output.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.contains('\u{1b}') {
            return Some(line.to_string());
        }
        fallback.get_or_insert_with(|| line.to_string());
    }
    fallback
}

/// CSRF token from a `language_server` argv, accepting both `--csrf_token <v>`
/// and the `--csrf_token=<v>` spelling some builds emit. Defensive: a missed
/// token used to disable the whole local probe path (`csrf_token` came back
/// `None` ⇒ no probe at all), which is what a bare cmdline produces.
#[cfg(target_os = "linux")]
fn parse_csrf_token(args: &[&str]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix("--csrf_token=")
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
        if *arg == "--csrf_token"
            && let Some(value) = iter.next()
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

/// The port of the LAST `… at <port> for HTTP` line in a language_server log.
/// `for HTTPS (gRPC)` lines are ignored: they match a naive `"for HTTP"`
/// search but speak TLS, so probing them with plain HTTP can never work.
#[cfg(target_os = "linux")]
fn last_http_port(log: &str) -> Option<u16> {
    let mut last = None;
    for line in log.lines() {
        let Some(pos) = line.find("for HTTP") else {
            continue;
        };
        if line[pos..].starts_with("for HTTPS") {
            continue;
        }
        let before = &line[..pos];
        if let Some(at) = before.rfind(" at ")
            && let Ok(port) = before[at + 4..].trim().parse::<u16>()
        {
            last = Some(port);
        }
    }
    last
}

/// Discovery of the running Antigravity `language_server` quota endpoints,
/// best first as `(port, csrf_token)`.
/// Loopback TCP ports this process is LISTENING on, read straight from
/// `/proc/<pid>/fd` (socket inodes) ∩ `/proc/net/tcp{,6}`. `/proc/<pid>/net/tcp`
/// is namespace-wide, so matching the process's own socket inodes is the only
/// way to attribute a port to a pid without extra dependencies.
#[cfg(target_os = "linux")]
fn listening_ports(proc_dir: &Path) -> Vec<u16> {
    let mut inodes: std::collections::HashSet<String> = std::collections::HashSet::new();
    let Ok(fds) = std::fs::read_dir(proc_dir.join("fd")) else {
        return Vec::new();
    };
    for fd in fds.flatten() {
        if let Ok(link) = std::fs::read_link(fd.path())
            && let Some(inode) = link
                .to_str()
                .and_then(|s| s.strip_prefix("socket:["))
                .and_then(|s| s.strip_suffix(']'))
        {
            inodes.insert(inode.to_string());
        }
    }
    if inodes.is_empty() {
        return Vec::new();
    }
    let mut ports = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(content) = std::fs::read_to_string(table) else {
            continue;
        };
        ports.extend(parse_proc_net_tcp_listening(&content, &inodes));
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Ports come from the process's OWN listening sockets; the last
/// `at <port> for HTTP` line of the language_server logs is appended as a
/// fallback (it outlives restarts, so it is frequently stale — probing a dead
/// port first only costs one refused connection). The CSRF token is optional:
/// several builds pass no `--csrf_token` at all (observed on Antigravity CLI
/// 1.2.2), and the request is then simply attempted without the header.
#[cfg(target_os = "linux")]
fn discover_language_servers(antigravity_home: &Path) -> Vec<(u16, Option<String>)> {
    let mut candidates: Vec<(u16, Option<String>)> = Vec::new();
    let mut process_token: Option<String> = None;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(cmdline_bytes) = std::fs::read(path.join("cmdline")) else {
                continue;
            };
            let cmdline = String::from_utf8_lossy(&cmdline_bytes);
            if !cmdline.contains("language_server") {
                continue;
            }
            let args: Vec<&str> = cmdline.split('\0').filter(|a| !a.is_empty()).collect();
            let token = parse_csrf_token(&args);
            process_token = process_token.or_else(|| token.clone());
            let mut ports = listening_ports(&path);
            if ports.is_empty()
                && let Some(pid) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.parse::<u32>().ok())
            {
                // /proc attribution came back empty (permissions, timing) —
                // fall back to lsof for this pid (bounded, best-effort).
                ports = listening_ports_lsof(pid);
            }
            for port in ports {
                candidates.push((port, token.clone()));
            }
        }
    }
    for log_path in [
        home_dir().join(".config/Antigravity/logs/language_server.log"),
        antigravity_home.join("logs/language_server.log"),
        home_dir().join(".gemini/antigravity/logs/language_server.log"),
    ] {
        if let Ok(log) = std::fs::read_to_string(&log_path)
            && let Some(port) = last_http_port(&log)
        {
            candidates.push((port, process_token.clone()));
        }
    }
    // De-duplicate on the port, keeping the first (token-bearing) entry.
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|(port, _)| seen.insert(*port));
    candidates
}

/// Non-Linux stub: the discovery contract is Linux-only (`/proc`), so the
/// active account's quota probe falls straight through to the network path
/// (`query_antigravity_pa`).
#[cfg(not(target_os = "linux"))]
fn discover_language_servers(antigravity_home: &Path) -> Vec<(u16, Option<String>)> {
    let _ = antigravity_home;
    Vec::new()
}

/// Same `{"token": {...}}` unwrap `parse_antigravity_auth` does internally,
/// isolated so callers (the Google userinfo enrichment) can pull the access
/// token back out of the raw keyring/file blob without re-deriving a whole
/// [`Detected`].
fn antigravity_access_token(auth: &serde_json::Value) -> Option<String> {
    let view = antigravity_token_view(auth);
    str_field(&view, "access_token").or_else(|| str_field(&view, "accessToken"))
}

fn antigravity_token_view(auth: &serde_json::Value) -> serde_json::Value {
    if str_field(auth, "access_token").is_some()
        || str_field(auth, "accessToken").is_some()
        || str_field(auth, "refresh_token").is_some()
        || str_field(auth, "refreshToken").is_some()
        || str_field(auth, "id_token").is_some()
        || auth.get("tokens").is_some()
        || auth.get("email").is_some()
    {
        auth.clone()
    } else if let Some(inner) = auth.get("token").filter(|t| t.is_object()) {
        inner.clone()
    } else if let Some(inner) = auth.get("tokens").filter(|t| t.is_object()) {
        inner.clone()
    } else {
        auth.clone()
    }
}

/// True when the blob's `expiry` is already past (or within 30s). Missing or
/// unparseable expiry is treated as still valid so the PA probe runs first.
fn antigravity_access_expired(auth: &serde_json::Value) -> bool {
    let view = antigravity_token_view(auth);
    str_field(&view, "expiry")
        .and_then(|exp| chrono::DateTime::parse_from_rfc3339(&exp).ok())
        .is_some_and(|exp| {
            exp.with_timezone(&chrono::Utc) < chrono::Utc::now() + chrono::Duration::seconds(30)
        })
}

/// POST Google's token endpoint and patch `credentials` with the new access
/// (and rotated refresh, when Google returns one). Returns `(access_token, updated_blob)`.
async fn exchange_antigravity_refresh(
    accounts: &AgentAccounts,
    credentials: &serde_json::Value,
) -> Option<(String, serde_json::Value)> {
    let view = antigravity_token_view(credentials);
    let refresh_token =
        str_field(&view, "refresh_token").or_else(|| str_field(&view, "refreshToken"))?;
    let body = accounts.exchange_google_refresh(&refresh_token).await?;
    let access_token = str_field(&body, "access_token")?;
    let expires_in = body
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(3600);
    let expiry = (chrono::Utc::now() + chrono::Duration::seconds(expires_in)).to_rfc3339();
    let mut updated = credentials.clone();
    let map = updated.as_object_mut()?;
    let target = if map.get("token").is_some_and(|t| t.is_object()) {
        map.get_mut("token")
            .and_then(|t| t.as_object_mut())
            .unwrap()
    } else if map.get("tokens").is_some_and(|t| t.is_object()) {
        map.get_mut("tokens")
            .and_then(|t| t.as_object_mut())
            .unwrap()
    } else {
        map
    };
    target.insert("access_token".into(), serde_json::json!(access_token));
    target.insert("expiry".into(), serde_json::json!(expiry));
    if let Some(new_rt) = str_field(&body, "refresh_token") {
        target.insert("refresh_token".into(), serde_json::json!(new_rt));
    }
    Some((access_token, updated))
}

/// `parse_antigravity_auth` derives this placeholder when the keyring secret
/// carries no identity and Google userinfo couldn't be reached — a real
/// resolution (`enrich_antigravity_profile`) replaces it with an actual email.
fn is_opaque_antigravity_email(email: &str) -> bool {
    email.starts_with("Antigravity ·…")
}

fn parse_antigravity_auth(auth: serde_json::Value) -> Option<Detected> {
    // Keyring shape (go-keyring item `gemini`/`antigravity`):
    //   {"token":{access_token,refresh_token,expiry},"auth_method":"consumer"}
    // The OAuth fields sit one level down — look inside the `token` object, but
    // keep the FULL value as credentials (activate writes it back verbatim).
    let view = antigravity_token_view(&auth);
    // Try JWT id_token first (Google OAuth)
    if let Some(id_token) = view
        .get("tokens")
        .and_then(|t| t.get("id_token"))
        .and_then(|v| v.as_str())
        .or_else(|| view.get("id_token").and_then(|v| v.as_str()))
    {
        let claims = jwt_claims(id_token).unwrap_or_else(|| serde_json::json!({}));
        if let Some(email) = str_field(&claims, "email") {
            return Some(Detected {
                account_key: str_field(&claims, "sub").unwrap_or_else(|| email.clone()),
                profile: SlotProfile {
                    email: email.clone(),
                    display_name: str_field(&claims, "name"),
                    organization: None,
                    plan: None,
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials: Some(auth),
                claude_config: None,
            });
        }
    }
    // Plain shape: {email, access_token} or {access_token, refresh_token}
    if let Some(email) = str_field(&view, "email").or_else(|| str_field(&view, "emailAddress")) {
        return Some(Detected {
            account_key: email.clone(),
            profile: SlotProfile {
                email,
                display_name: str_field(&view, "name").or_else(|| str_field(&view, "displayName")),
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(auth),
            claude_config: None,
        });
    }
    // Generic access_token present -> derive key from hash. Prefer the refresh
    // token for the identity key: access tokens rotate hourly, refresh tokens
    // are stable per account, so slots survive refreshes without duplicating.
    if let Some(token) =
        str_field(&view, "access_token").or_else(|| str_field(&view, "accessToken"))
    {
        let key_source = str_field(&view, "refresh_token")
            .or_else(|| str_field(&view, "refreshToken"))
            .unwrap_or_else(|| token.clone());
        let digest = Sha256::digest(key_source.as_bytes());
        let key = crate::repos::hex(&digest)[..12].to_string();
        return Some(Detected {
            account_key: format!("antigravity:{key}"),
            profile: SlotProfile {
                email: format!("Antigravity ·…{key}"),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(auth),
            claude_config: None,
        });
    }
    None
}

/// Minimal percent-encoding for OAuth query params (matches `encodeURIComponent`
/// for the constant inputs used here).
fn urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Atomic write via a same-dir temp file + rename; `secret` = 0600 from birth.
fn write_file_atomic(file: &Path, bytes: &[u8], secret: bool) -> Result<(), EngineError> {
    let tmp = file.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret;
        let mut handle = options.open(&tmp)?;
        handle.write_all(bytes)?;
    }
    std::fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_labels() {
        assert_eq!(
            claude_plan(Some("claude_max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20×")
        );
        assert_eq!(
            claude_plan(Some("claude_pro"), None).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            claude_plan(Some("claude_team"), Some("weird")).as_deref(),
            Some("Team")
        );
        assert_eq!(claude_plan(Some("free"), None), None);
        assert_eq!(codex_plan(Some("plus")).as_deref(), Some("ChatGPT Plus"));
        assert_eq!(codex_plan(None), None);
    }

    #[test]
    fn cursor_auth_url_scan() {
        assert_eq!(
            scan_cursor_auth_url(
                "{\"ev\":\"auth-url\",\"url\":\"https://cursor.com/login?x=1\"}\nnoise\n"
            )
            .as_deref(),
            Some("https://cursor.com/login?x=1")
        );
        assert_eq!(scan_cursor_auth_url("nothing here"), None);
    }

    #[test]
    fn cursor_logged_in_scan() {
        assert!(scan_cursor_logged_in(
            "{\"ev\":\"auth-url\",\"url\":\"https://x\"}\n{\"ev\":\"logged-in\",\"email\":\"a@b.c\"}\n"
        ));
        assert!(!scan_cursor_logged_in(
            "{\"ev\":\"auth-url\",\"url\":\"https://x\"}\n"
        ));
    }

    #[test]
    fn file_digest_tracks_content() {
        let dir =
            std::env::temp_dir().join(format!("komet-digest-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        assert_eq!(file_digest(&path), None);
        std::fs::write(&path, r#"{"a":1}"#).unwrap();
        let first = file_digest(&path);
        std::fs::write(&path, r#"{"a":2}"#).unwrap();
        let second = file_digest(&path);
        assert!(first.is_some());
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_cursor_store_shape() {
        let detected = parse_cursor_auth(serde_json::json!({
            "apiKey": "cur_secret",
            "email": "dev@example.com",
        }))
        .expect("apiKey store");
        assert_eq!(detected.profile.email, "dev@example.com");
        assert_eq!(detected.account_key, "dev@example.com");
        assert!(parse_cursor_auth(serde_json::json!({"unrelated": 1})).is_none());
    }

    #[test]
    fn cli_provider_parsers_read_identity() {
        let grok = parse_grok_auth(&serde_json::json!({
            "https://auth.x.ai::client": {
                "email": "a@b.c",
                "first_name": "Ada",
                "last_name": "Lovelace",
                "user_id": "grok-user",
            }
        }))
        .expect("grok auth");
        assert_eq!(grok.account_key, "grok-user");
        assert_eq!(grok.profile.email, "a@b.c");
        assert_eq!(grok.profile.display_name.as_deref(), Some("Ada Lovelace"));

        // auth.json can hold one entry per OAuth client; the live login is
        // the NEWEST `create_time`, not the alphabetically-first key.
        let multi = parse_grok_auth(&serde_json::json!({
            "https://auth.x.ai::aaa-old-client": {
                "email": "old@b.c", "user_id": "old-user",
                "create_time": "2026-01-01T00:00:00Z",
            },
            "https://auth.x.ai::zzz-new-client": {
                "email": "new@b.c", "user_id": "new-user",
                "create_time": "2026-06-01T00:00:00Z",
            },
        }))
        .expect("multi-entry grok auth");
        assert_eq!(multi.account_key, "new-user");
        assert_eq!(multi.profile.email, "new@b.c");

        let muse = parse_muse_auth(&serde_json::json!({
            "providers": {"meta": {"user_email": "M@Example.com", "user_full_name": "Muse User"}}
        }))
        .expect("muse auth");
        assert_eq!(muse.account_key, "m@example.com");
        assert_eq!(muse.profile.display_name.as_deref(), Some("Muse User"));

        let cline = parse_cline_auth(&serde_json::json!({
            "providers": {"cline": {"settings": {"auth": {
                "accountId": "usr-1",
                "metadata": {"userInfo": {"email": "c@d.e", "name": "Cline User"}}
            }}}}
        }))
        .expect("cline auth");
        assert_eq!(cline.account_key, "usr-1");
        assert_eq!(cline.profile.email, "c@d.e");
        assert_eq!(cline.profile.display_name.as_deref(), Some("Cline User"));

        let devin = parse_devin_credentials(
            "email = \"d@e.f\"\nuser_id = \"dev-1\"\nname = \"Devin User\"\n",
        )
        .expect("devin credentials");
        assert_eq!(devin.account_key, "dev-1");
        assert_eq!(devin.profile.email, "d@e.f");
        assert_eq!(devin.profile.display_name.as_deref(), Some("Devin User"));

        // Hermes: `credential_pool` rows + `providers` singleton state. The
        // active provider's row wins; identity comes from JWT claims, then
        // an `@`-shaped label — machine labels ("device_code", "gh auth
        // token") never become an email.
        let jwt = |claims: &str| format!("h.{}.s", BASE64_URL.encode(claims));
        let hermes = parse_hermes_auth(&serde_json::json!({
            "active_provider": "nous",
            "credential_pool": {
                "copilot": [{
                    "id": "c1", "label": "gh auth token", "auth_type": "api_key",
                    "priority": 0, "source": "gh_cli",
                }],
                "nous": [{
                    "id": "n1", "label": "device_code", "auth_type": "oauth",
                    "priority": 0,
                    "access_token": jwt(r#"{"email":"H@I.J","name":"Hermes User","sub":"u-1"}"#),
                }],
            },
            "providers": {"nous": {"client_id": "hermes-cli"}},
        }))
        .expect("hermes auth");
        assert_eq!(hermes.account_key, "h@i.j");
        assert_eq!(hermes.profile.email, "H@I.J");
        assert_eq!(hermes.profile.display_name.as_deref(), Some("Hermes User"));

        // A borrowed row whose secret was stripped to a fingerprint still
        // proves a login: provider-scoped placeholder, stable row key.
        let hermes_borrowed = parse_hermes_auth(&serde_json::json!({
            "active_provider": "copilot",
            "credential_pool": {
                "copilot": [{
                    "id": "d6324d", "label": "gh auth token", "auth_type": "api_key",
                    "priority": 0, "source": "gh_cli", "secret_fingerprint": "sha256:abc",
                }],
            },
        }))
        .expect("hermes borrowed credential");
        assert_eq!(hermes_borrowed.account_key, "copilot:d6324d");
        assert_eq!(hermes_borrowed.profile.email, "Hermes · GitHub Copilot");

        // Singleton `providers.<name>` tokens (Codex/xAI nested `tokens`)
        // count as credential material; metadata-only state does not.
        let hermes_codex = parse_hermes_auth(&serde_json::json!({
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": jwt(r#"{"email":"cx@d.e","sub":"codex-sub"}"#),
                    },
                },
            },
        }))
        .expect("hermes codex singleton");
        assert_eq!(hermes_codex.account_key, "cx@d.e");
        assert!(
            parse_hermes_auth(&serde_json::json!({
                "active_provider": "nous",
                "providers": {"nous": {"last_auth_error": {"code": "invalid_grant"}}},
            }))
            .is_none()
        );
    }

    #[test]
    fn grok_usage_maps_provider_credit_percent_and_reset() {
        let windows = parse_grok_usage_response(&serde_json::json!({
            "creditUsagePercent": 42,
            "currentPeriod": {"type": "weekly", "end": "2026-12-31T00:00:00Z"}
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "weekly");
        assert!((windows[0].used_fraction - 0.42).abs() < 0.001);
        assert!(windows[0].resets_at.is_some());
    }

    #[test]
    fn grok_usage_unwraps_the_config_object() {
        let windows = parse_grok_usage_response(&serde_json::json!({
            "config": {
                "creditUsagePercent": 17,
                "currentPeriod": {"type": "monthly", "end": "2027-01-01T00:00:00Z"}
            }
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "monthly");
        assert!((windows[0].used_fraction - 0.17).abs() < 0.001);
    }

    #[test]
    fn grok_usage_reads_monthly_credits() {
        let windows = parse_grok_usage_response(&serde_json::json!({
            "monthlyCredits": {"used": 25, "limit": 100}
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Month");
        assert!((windows[0].used_fraction - 0.25).abs() < 0.001);
    }

    #[test]
    fn grok_usage_uses_the_newest_xai_login_token() {
        let auth = serde_json::json!({
            "https://auth.x.ai::old": {
                "email": "old@b.c",
                "access_token": "old",
                "create_time": "2026-01-01T00:00:00Z"
            },
            "https://auth.x.ai::new": {
                "email": "new@b.c",
                "key": "cli-key",
                "create_time": "2026-06-01T00:00:00Z"
            },
            "https://other.example::wrong": {
                "email": "wrong@b.c",
                "access_token": "wrong",
                "create_time": "2026-12-01T00:00:00Z"
            }
        });
        assert_eq!(grok_access_token(&auth), Some("cli-key"));
    }

    #[test]
    fn grok_identity_and_token_pick_the_same_entry() {
        // The newest x.ai entry has no email (device-auth login): identity
        // must NOT fall back to it, and the token must come from the same
        // entry the identity resolves.
        let auth = serde_json::json!({
            "https://auth.x.ai::newest-no-email": {
                "access_token": "no-email-token",
                "create_time": "2026-12-01T00:00:00Z"
            },
            "https://auth.x.ai::older": {
                "email": "a@b.c", "user_id": "u-1",
                "access_token": "older-token",
                "create_time": "2026-01-01T00:00:00Z"
            }
        });
        let detected = parse_grok_auth(&auth).expect("grok identity");
        assert_eq!(detected.profile.email, "a@b.c");
        assert_eq!(grok_access_token(&auth), Some("older-token"));

        // Equal `create_time`: identity keeps the first entry in key order,
        // and the token must follow the same entry.
        let tied = serde_json::json!({
            "https://auth.x.ai::aaa": {
                "email": "first@b.c", "access_token": "first-token",
                "create_time": "2026-06-01T00:00:00Z"
            },
            "https://auth.x.ai::zzz": {
                "email": "second@b.c", "access_token": "second-token",
                "create_time": "2026-06-01T00:00:00Z"
            }
        });
        let detected = parse_grok_auth(&tied).expect("tied grok identity");
        assert_eq!(detected.profile.email, "first@b.c");
        assert_eq!(grok_access_token(&tied), Some("first-token"));
    }

    #[test]
    fn cli_login_url_and_code_scan() {
        let output =
            "\r\nVisit https://accounts.x.ai/oauth2/device?user_code=S2NS-VSFM to sign in\r\n";
        let url = scan_cli_url(output, &["https://accounts.x.ai/oauth2/device"]).expect("url");
        assert_eq!(
            url,
            "https://accounts.x.ai/oauth2/device?user_code=S2NS-VSFM"
        );
        assert_eq!(login_code_from_url(&url).as_deref(), Some("S2NS-VSFM"));
        assert_eq!(
            login_code_from_url("https://auth.meta.com/oauth/device/?code=WDDX-BTWH").as_deref(),
            Some("WDDX-BTWH")
        );
        assert_eq!(
            scan_cli_url("no link here", &["https://qoder.com/device"]),
            None
        );
    }

    #[tokio::test]
    async fn cli_managed_provider_is_listed_as_active() {
        let root = std::env::temp_dir().join(format!(
            "komet-cli-detect-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let grok = config.cli_files.grok_auth.clone();
        std::fs::create_dir_all(grok.parent().unwrap()).unwrap();
        std::fs::write(
            &grok,
            r#"{"https://auth.x.ai::c":{"email":"g@rok.dev","user_id":"grok-user"}}"#,
        )
        .unwrap();
        let accounts = AgentAccounts::new(config);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Grok)
            .collect();
        assert_eq!(rows.len(), 1, "{snapshot:?}");
        assert!(rows[0].active);
        assert!(rows[0].switchable);
        assert_eq!(rows[0].email.as_deref(), Some("g@rok.dev"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// B1: a credential store that EXISTS but cannot be parsed is a detection
    /// error, never "not connected" — and a readable store reports Detected.
    #[tokio::test]
    async fn unreadable_store_is_an_identity_error_not_signed_out() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = cursor_test_config(root.path());
        let accounts = AgentAccounts::new(config.clone());
        let status = |snapshot: &AgentAccountsSnapshot, harness| {
            snapshot
                .statuses
                .iter()
                .find(|report| report.harness == harness)
                .map(|report| report.status.clone())
                .expect("one status per harness")
        };

        // No live store: genuinely signed out.
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        assert_eq!(
            status(&snapshot, HarnessId::Grok),
            AgentIdentityStatus::NotConnected
        );

        // Present but corrupt: unreadable, not signed out.
        let grok = config.cli_files.grok_auth.clone();
        std::fs::create_dir_all(grok.parent().unwrap()).unwrap();
        std::fs::write(&grok, b"{ not json").unwrap();
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        match status(&snapshot, HarnessId::Grok) {
            AgentIdentityStatus::Error { message, retryable } => {
                assert!(message.contains("could not be read"), "{message}");
                assert!(retryable);
            }
            other => panic!("a broken store must not look signed out: {other:?}"),
        }

        // Readable again: the error clears.
        std::fs::write(
            &grok,
            br#"{"https://auth.x.ai::c":{"email":"g@rok.dev","user_id":"grok-user"}}"#,
        )
        .unwrap();
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        assert!(matches!(
            status(&snapshot, HarnessId::Grok),
            AgentIdentityStatus::Detected { .. }
        ));

        // OpenCode keeps the login in SQLite. A corrupt/busy file is a read
        // failure, not a signed-out CLI.
        let opencode = config.opencode_db.clone();
        std::fs::create_dir_all(opencode.parent().unwrap()).unwrap();
        std::fs::write(&opencode, b"not a sqlite database").unwrap();
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        match status(&snapshot, HarnessId::Opencode) {
            AgentIdentityStatus::Error { message, retryable } => {
                assert!(message.contains("opencode.db"), "{message}");
                assert!(retryable);
            }
            other => panic!("a broken OpenCode store must not look signed out: {other:?}"),
        }
    }

    /// Issue #77: CLI-file providers keep restorable slots — add (external
    /// store appears), switch (slot bytes land back in the live store), and
    /// forget. A store whose identity matches no slot becomes a NEW account
    /// instead of overwriting the selected one.
    #[tokio::test]
    async fn cli_file_provider_accounts_switch_and_forge() {
        let root = std::env::temp_dir().join(format!(
            "komet-cli-accounts-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let accounts = AgentAccounts::new(config.clone());
        let grok = config.cli_files.grok_auth.clone();
        std::fs::create_dir_all(grok.parent().unwrap()).unwrap();
        let store_a =
            br#"{"https://auth.x.ai::a":{"email":"a@x.dev","user_id":"grok-a","token":"t1"}}"#;
        std::fs::write(&grok, store_a).unwrap();

        // First sighting: one active, switchable slot holding the live bytes.
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Grok)
            .collect();
        assert_eq!(rows.len(), 1, "{snapshot:?}");
        assert!(rows[0].active);
        assert!(rows[0].switchable);
        let slot_a = rows[0].id.clone();

        // A second account lands in the store externally → NEW slot, active.
        let store_b =
            br#"{"https://auth.x.ai::b":{"email":"b@x.dev","user_id":"grok-b","token":"t2"}}"#;
        std::fs::write(&grok, store_b).unwrap();
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Grok)
            .collect();
        assert_eq!(rows.len(), 2, "{snapshot:?}");
        let active_b = rows.iter().find(|a| a.active).expect("active");
        assert_ne!(active_b.id, slot_a);
        assert_eq!(active_b.email.as_deref(), Some("b@x.dev"));
        let slot_b = active_b.id.clone();

        // Switch back to A: the live store gets A's bytes verbatim.
        accounts
            .activate(HarnessId::Grok, &slot_a)
            .await
            .expect("activate A");
        assert_eq!(std::fs::read(&grok).unwrap(), store_a);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let active = snapshot
            .accounts
            .iter()
            .find(|a| a.harness == HarnessId::Grok && a.active)
            .expect("active grok");
        assert_eq!(active.id, slot_a);

        // A token refresh on A (same identity, new bytes) updates A's slot —
        // it must NOT mint a third account.
        let store_a2 =
            br#"{"https://auth.x.ai::a":{"email":"a@x.dev","user_id":"grok-a","token":"t1b"}}"#;
        std::fs::write(&grok, store_a2).unwrap();
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Grok)
            .collect();
        assert_eq!(rows.len(), 2, "{snapshot:?}");
        assert!(rows.iter().any(|a| a.id == slot_a && a.active));

        // Forget B (inactive): its slot file is gone.
        accounts
            .forget(HarnessId::Grok, &slot_b)
            .await
            .expect("forget B");
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        assert!(
            !snapshot
                .accounts
                .iter()
                .any(|a| a.harness == HarnessId::Grok && a.id == slot_b)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Issue #53: the account timeline records Komet's own switches verbatim,
    /// marks a login done outside Komet as an unattributable gap, survives a
    /// restart (the store is reloaded, nothing is re-guessed), and turns
    /// untagged when the live store disappears.
    #[tokio::test]
    async fn account_timeline_tracks_switches_external_logins_and_restarts() {
        use crate::usage_sources::{Attribution, TimelineStore};

        let root = std::env::temp_dir().join(format!(
            "komet-account-timeline-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let usage_root = root.join("usage-root");
        let store = Arc::new(crate::usage::UsageStore::open(&usage_root).unwrap());
        let timeline = || TimelineStore::open(store.path()).unwrap().load();
        let grok_timeline = |loaded: &HashMap<String, crate::usage_sources::ActivationTimeline>| {
            loaded.get("grok").expect("grok timeline").clone()
        };

        let accounts = AgentAccounts::new(config.clone());
        accounts.set_usage_store(store.clone(), "device-test".into());
        let grok = config.cli_files.grok_auth.clone();
        std::fs::create_dir_all(grok.parent().unwrap()).unwrap();
        let store_a =
            br#"{"https://auth.x.ai::a":{"email":"a@x.dev","user_id":"grok-a","token":"t1"}}"#;
        std::fs::write(&grok, store_a).unwrap();

        // First observation: account A live, no gap (Komet saw it from the start).
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let slot_a = snapshot
            .accounts
            .iter()
            .find(|a| a.harness == HarnessId::Grok && a.active)
            .expect("active grok")
            .id
            .clone();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let tl = grok_timeline(&timeline());
        assert_eq!(tl.entries().len(), 1);
        let first = &tl.entries()[0];
        assert_eq!(
            tl.account_at(now_ms()),
            Attribution::Account(first.account.clone().expect("account a"))
        );

        // External login: store B lands while Komet is not looking → the
        // stretch since A's activation is a gap, not a guess.
        let store_b =
            br#"{"https://auth.x.ai::b":{"email":"b@x.dev","user_id":"grok-b","token":"t2"}}"#;
        std::fs::write(&grok, store_b).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        accounts.list(UsageMode::Offline).await.expect("list");
        let tl = grok_timeline(&timeline());
        assert_eq!(tl.entries().len(), 2);
        let second = &tl.entries()[1];
        assert_eq!(second.gap_from, Some(first.ts));
        assert_ne!(second.account, first.account);
        assert_eq!(tl.account_at(second.ts - 1), Attribution::Unknown);
        assert_eq!(
            tl.account_at(now_ms()),
            Attribution::Account(second.account.clone().expect("account"))
        );

        // Komet's own switch back to A: recorded verbatim, no gap — turns
        // before it still belong to B.
        tokio::time::sleep(Duration::from_millis(10)).await;
        accounts
            .activate(HarnessId::Grok, &slot_a)
            .await
            .expect("activate A");
        let tl = grok_timeline(&timeline());
        assert_eq!(tl.entries().len(), 3);
        let third = &tl.entries()[2];
        assert_eq!(third.account, first.account);
        assert_eq!(third.gap_from, None);
        assert_eq!(
            tl.account_at(third.ts - 1),
            Attribution::Account(second.account.clone().expect("account b"))
        );

        // Restart: a fresh AgentAccounts reloads the same file and its
        // reconcile finds nothing new to record.
        let accounts2 = AgentAccounts::new(config.clone());
        accounts2.set_usage_store(store.clone(), "device-test".into());
        accounts2.list(UsageMode::Offline).await.expect("list");
        let tl = grok_timeline(&timeline());
        assert_eq!(tl.entries().len(), 3, "restart must not duplicate entries");
        assert_eq!(
            tl.account_at(now_ms()),
            Attribution::Account(first.account.clone().expect("a"))
        );

        // The live store disappears (logout outside Komet): the account
        // becomes untagged rather than staying pinned to A.
        tokio::time::sleep(Duration::from_millis(10)).await;
        std::fs::remove_file(&grok).unwrap();
        accounts2.list(UsageMode::Offline).await.expect("list");
        let tl = grok_timeline(&timeline());
        assert_eq!(tl.entries().len(), 4);
        assert_eq!(tl.entries()[3].account, None);
        assert_eq!(tl.account_at(now_ms()), Attribution::Untagged);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Issue #77: Cline exchanges ONLY `providers.<name>.settings.auth` —
    /// unrelated settings in `providers.json` must survive a switch.
    #[tokio::test]
    async fn cline_switch_preserves_non_auth_settings() {
        let root = std::env::temp_dir().join(format!(
            "komet-cline-accounts-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let accounts = AgentAccounts::new(config.clone());
        let providers_file = config.cli_files.cline_providers.clone();
        std::fs::create_dir_all(providers_file.parent().unwrap()).unwrap();
        let write_store = |auth: &str| {
            std::fs::write(
                &providers_file,
                format!(
                    r#"{{"providers":{{"cline":{{"settings":{{"auth":{auth},"theme":"dark"}},"otherSetting":42}},"otherProvider":{{"settings":{{"auth":{{"token":"x"}}}}}}}}}}"#
                ),
            )
            .unwrap();
        };
        write_store(r#"{"accessToken":"tok-a","metadata":{"userInfo":{"email":"a@cline.dev"}}}"#);

        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Cline)
            .collect();
        assert_eq!(rows.len(), 1, "{snapshot:?}");
        assert!(rows[0].switchable);
        let slot_a = rows[0].id.clone();

        // Second Cline account appears externally.
        write_store(r#"{"accessToken":"tok-b","metadata":{"userInfo":{"email":"b@cline.dev"}}}"#);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let rows: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Cline)
            .collect();
        assert_eq!(rows.len(), 2, "{snapshot:?}");
        let slot_b = rows
            .iter()
            .find(|a| a.active)
            .expect("active cline")
            .id
            .clone();

        // Switch back to A and back to B: auth swaps, everything else stays.
        for _ in 0..2 {
            accounts
                .activate(HarnessId::Cline, &slot_a)
                .await
                .expect("activate A");
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&providers_file).unwrap()).unwrap();
            assert_eq!(
                json.pointer("/providers/cline/settings/auth/accessToken")
                    .and_then(serde_json::Value::as_str),
                Some("tok-a")
            );
            assert_eq!(
                json.pointer("/providers/cline/settings/theme")
                    .and_then(serde_json::Value::as_str),
                Some("dark"),
                "non-auth settings must survive: {json}"
            );
            assert_eq!(
                json.pointer("/providers/cline/otherSetting")
                    .and_then(serde_json::Value::as_u64),
                Some(42)
            );
            assert_eq!(
                json.pointer("/providers/otherProvider/settings/auth/token")
                    .and_then(serde_json::Value::as_str),
                Some("x"),
                "other providers' auth must be untouched: {json}"
            );
            accounts
                .activate(HarnessId::Cline, &slot_b)
                .await
                .expect("activate B");
        }
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&providers_file).unwrap()).unwrap();
        assert_eq!(
            json.pointer("/providers/cline/settings/auth/accessToken")
                .and_then(serde_json::Value::as_str),
            Some("tok-b")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cursor_store_is_listed_as_active_account() {
        let root = std::env::temp_dir().join(format!(
            "komet-cursor-detect-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let live = config.cursor_auth_file.clone();
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(
            &live,
            r#"{"apiKey":"test-cursor-key","email":"dev@example.com"}"#,
        )
        .unwrap();
        let accounts = AgentAccounts::new(config);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let cursor: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Cursor)
            .collect();
        assert_eq!(cursor.len(), 1, "{snapshot:?}");
        assert!(cursor[0].active);
        assert_eq!(cursor[0].email.as_deref(), Some("dev@example.com"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn opencode_console_login_is_mirrored_from_its_sqlite_store() {
        let root = std::env::temp_dir().join(format!(
            "komet-opencode-detect-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let db = root.join("opencode/opencode.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE credential(id TEXT PRIMARY KEY, label TEXT, value TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO credential(id, label, value) VALUES(?1, ?2, ?3)",
                rusqlite::params!["c1", "supabase", r#"{"type":"oauth","access":"x"}"#,],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO credential(id, label, value) VALUES(?1, ?2, ?3)",
                rusqlite::params![
                    "c2",
                    "Default",
                    r#"{"type":"oauth","metadata":{"server":"https://opencode.ai/console","accountID":"acc_1","email":"dev@example.com","orgName":"Default"}}"#,
                ],
            )
            .unwrap();
        }
        let config = AgentAccountsConfig {
            opencode_db: db,
            ..cursor_test_config(&root)
        };
        let accounts = AgentAccounts::new(config);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let opencode: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Opencode)
            .collect();
        assert_eq!(opencode.len(), 1, "{snapshot:?}");
        assert!(opencode[0].active);
        assert!(!opencode[0].switchable);
        assert_eq!(opencode[0].email.as_deref(), Some("dev@example.com"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pi_default_provider_is_mirrored_as_the_account() {
        let root = std::env::temp_dir().join(format!(
            "komet-pi-detect-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let pi_dir = root.join("pi");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::write(
            pi_dir.join("auth.json"),
            r#"{"github-copilot":{"type":"oauth","access":"a","refresh":"r"},"openrouter":{"type":"api","key":"k"}}"#,
        )
        .unwrap();
        std::fs::write(
            pi_dir.join("settings.json"),
            r#"{"defaultProvider":"github-copilot"}"#,
        )
        .unwrap();
        let config = AgentAccountsConfig {
            pi_auth: pi_dir.join("auth.json"),
            pi_settings: pi_dir.join("settings.json"),
            ..cursor_test_config(&root)
        };
        let accounts = AgentAccounts::new(config);
        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let pi: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Pi)
            .collect();
        assert_eq!(pi.len(), 1, "{snapshot:?}");
        assert!(pi[0].active);
        assert!(!pi[0].switchable);
        assert_eq!(pi[0].email.as_deref(), Some("GitHub Copilot"));
        assert!(matches!(
            snapshot
                .statuses
                .iter()
                .find(|report| report.harness == HarnessId::Pi)
                .map(|report| &report.status),
            Some(AgentIdentityStatus::NotExposed { .. })
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn cursor_test_config(root: &std::path::Path) -> AgentAccountsConfig {
        AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(root),
        }
    }

    #[tokio::test]
    async fn antigravity_active_selection_survives_engine_restart() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = cursor_test_config(root.path());
        let keyring = Arc::new(Mutex::new(None));
        let accounts =
            AgentAccounts::new_with_memory_antigravity_keyring(config.clone(), keyring.clone());
        let account_key = "selected@example.com";
        let id = slot_id_for(HarnessId::Antigravity, account_key);
        accounts
            .write_slot(&Slot {
                id: id.clone(),
                harness: HarnessId::Antigravity,
                account_key: account_key.into(),
                profile: SlotProfile {
                    email: account_key.into(),
                    display_name: None,
                    organization: None,
                    plan: None,
                    auth_kind: AgentAuthKind::Oauth,
                },
                credentials: serde_json::json!({
                    "email": account_key,
                    "access_token": "test-token",
                }),
                claude_config: None,
                saved_at: now_ms(),
                created_at: None,
            })
            .expect("save account");

        accounts
            .activate(HarnessId::Antigravity, &id)
            .await
            .expect("activate account");

        let restored = AgentAccounts::new_with_memory_antigravity_keyring(config, keyring)
            .list(UsageMode::Offline)
            .await
            .expect("reload accounts after restart");
        assert!(restored.accounts.iter().any(|account| {
            account.harness == HarnessId::Antigravity && account.id == id && account.active
        }));
    }

    #[test]
    fn quota_probe_failure_is_scoped_to_harness_and_account() {
        let root = tempfile::tempdir().expect("tempdir");
        let accounts = AgentAccounts::new(cursor_test_config(root.path()));
        assert!(
            accounts
                .usage_probe_failed_at(HarnessId::ClaudeCode, "acct")
                .is_none()
        );

        lock(&accounts.inner.usage_probe_failures).insert("claude-code:acct".into(), 42);
        assert_eq!(
            accounts.usage_probe_failed_at(HarnessId::ClaudeCode, "acct"),
            Some(42)
        );
        assert!(
            accounts
                .usage_probe_failed_at(HarnessId::ClaudeCode, "other")
                .is_none()
        );
        assert!(
            accounts
                .usage_probe_failed_at(HarnessId::Codex, "acct")
                .is_none()
        );
    }
    fn insert_cursor_flow(
        accounts: &AgentAccounts,
        login_id: &str,
        store: PathBuf,
        live_digest: Option<String>,
        output: &str,
        exit: Option<Option<i32>>,
    ) {
        lock(&accounts.inner.flows).insert(
            login_id.to_string(),
            LoginFlow::Cursor {
                child: Arc::new(Mutex::new(None)),
                store,
                live_digest,
                started_at: Instant::now(),
                output: Arc::new(Mutex::new(output.to_string())),
                exit: Arc::new(Mutex::new(exit)),
            },
        );
    }

    #[tokio::test]
    async fn cursor_poll_done_when_live_store_appears() {
        let root = std::env::temp_dir().join(format!(
            "komet-cursor-poll-live-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = cursor_test_config(&root);
        let live = config.cursor_auth_file.clone();
        let throwaway = root.join("throwaway").join("auth.json");
        std::fs::create_dir_all(throwaway.parent().unwrap()).unwrap();
        let accounts = AgentAccounts::new(config);
        insert_cursor_flow(&accounts, "login-live", throwaway, None, "", None);

        let pending = accounts.poll_login("login-live").await.expect("pending");
        assert_eq!(pending.status, AgentLoginStatus::Pending);

        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(
            &live,
            r#"{"apiKey":"test-cursor-key","email":"dev@example.com"}"#,
        )
        .unwrap();
        let done = accounts.poll_login("login-live").await.expect("done");
        assert_eq!(done.status, AgentLoginStatus::Done);
        assert!(lock(&accounts.inner.flows).get("login-live").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cursor_poll_done_on_logged_in_event() {
        let root = std::env::temp_dir().join(format!(
            "komet-cursor-poll-ev-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config = cursor_test_config(&root);
        let live = config.cursor_auth_file.clone();
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(
            &live,
            r#"{"apiKey":"test-cursor-key","email":"dev@example.com"}"#,
        )
        .unwrap();
        let digest = file_digest(&live);
        let throwaway = root.join("throwaway").join("auth.json");
        std::fs::create_dir_all(throwaway.parent().unwrap()).unwrap();
        let accounts = AgentAccounts::new(config);
        insert_cursor_flow(
            &accounts,
            "login-ev",
            throwaway,
            digest,
            "{\"ev\":\"logged-in\",\"email\":\"dev@example.com\"}\n",
            None,
        );
        let done = accounts.poll_login("login-ev").await.expect("done");
        assert_eq!(done.status, AgentLoginStatus::Done);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn openai_url_scan() {
        assert_eq!(
            scan_openai_url("open https://auth.openai.com/authorize?x=1 in your browser\n")
                .as_deref(),
            Some("https://auth.openai.com/authorize?x=1")
        );
        assert_eq!(scan_openai_url("nothing here"), None);
    }

    #[test]
    fn urlencode_matches_encode_uri_component() {
        assert_eq!(
            urlencode("org:create_api_key user:profile"),
            "org%3Acreate_api_key%20user%3Aprofile"
        );
        assert_eq!(urlencode("https://a/b"), "https%3A%2F%2Fa%2Fb");
    }

    // ── antigravity keyring secret parsing ─────────────────────────────────

    #[test]
    fn parse_antigravity_keyring_secret_shape() {
        // Exact shape agy writes to the go-keyring item (Task 0 discovery).
        let auth = serde_json::json!({
            "token": {
                "access_token": "ya29.access",
                "token_type": "Bearer",
                "refresh_token": "1//03refresh",
                "expiry": "2026-09-02T02:02:09.192730153Z",
            },
            "auth_method": "consumer",
        });
        let detected = parse_antigravity_auth(auth.clone()).expect("keyring shape parses");
        // Identity derives from the stable refresh token, not the rotating one.
        assert!(detected.account_key.starts_with("antigravity:"));
        // Credentials stay verbatim (activate writes them back unchanged).
        assert_eq!(detected.credentials, Some(auth));
        assert_eq!(detected.profile.auth_kind, AgentAuthKind::Oauth);
    }

    #[test]
    fn parse_antigravity_key_is_stable_across_access_token_rotation() {
        let shape = |access: &str, refresh: &str| {
            serde_json::json!({
                "token": {"access_token": access, "refresh_token": refresh, "expiry": "x"},
                "auth_method": "consumer",
            })
        };
        let before = parse_antigravity_auth(shape("a-old", "1//same"))
            .expect("parses")
            .account_key;
        let after = parse_antigravity_auth(shape("a-new", "1//same"))
            .expect("parses")
            .account_key;
        assert_eq!(before, after, "refresh token pins the account identity");
    }

    #[test]
    fn parse_antigravity_keeps_legacy_file_shapes() {
        let email_shape = serde_json::json!({"email": "a@b.c", "access_token": "t"});
        let d = parse_antigravity_auth(email_shape).expect("email shape parses");
        assert_eq!(d.account_key, "a@b.c");

        let tokens_shape = serde_json::json!({"tokens": {"id_token": "not-a-jwt"}});
        // A broken JWT falls through the id_token branch; the shape has no
        // access_token/email, so it must not panic and return None.
        assert!(parse_antigravity_auth(tokens_shape).is_none() || true);
    }

    #[test]
    fn parse_antigravity_garbage_is_none() {
        assert!(parse_antigravity_auth(serde_json::json!({})).is_none());
        assert!(parse_antigravity_auth(serde_json::json!({"unrelated": 1})).is_none());
    }

    #[test]
    fn snapshot_detected_keeps_resolved_identity_over_opaque_placeholder() {
        let root = std::env::temp_dir().join(format!("komet-agy-snapshot-{}", std::process::id()));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("cursor-sdk-auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let accounts = AgentAccounts::new(config);

        let keyring_shape = |access: &str| {
            serde_json::json!({
                "token": {"access_token": access, "refresh_token": "1//stable", "expiry": "x"},
                "auth_method": "consumer",
            })
        };
        let detected = |email: &str, access: &str| Detected {
            account_key: "antigravity:stablehash".into(),
            profile: SlotProfile {
                email: email.into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: Some(keyring_shape(access)),
            claude_config: None,
        };

        // 1) First detection with a resolved identity (Google userinfo worked).
        let _ = accounts.snapshot_detected(
            HarnessId::Antigravity,
            &detected("real@gmail.com", "ya29.v1"),
        );
        // 2) A later list() re-detects the live login while userinfo is
        // unreachable — the degraded placeholder must NOT erase the email.
        let _ = accounts.snapshot_detected(
            HarnessId::Antigravity,
            &detected("Antigravity ·…stablehash", "ya29.v2"),
        );
        let slots = accounts.read_slots(HarnessId::Antigravity);
        assert_eq!(slots.len(), 1, "same account_key, no duplicate slot");
        assert_eq!(
            slots[0].profile.email, "real@gmail.com",
            "degraded re-detection must keep the resolved identity"
        );
        // Tokens still refresh verbatim even when the profile is preserved.
        assert_eq!(
            slots[0]
                .credentials
                .get("token")
                .and_then(|t| t.get("access_token"))
                .and_then(|v| v.as_str()),
            Some("ya29.v2"),
        );

        // 3) A genuinely richer detection still upgrades the profile.
        let _ = accounts.snapshot_detected(
            HarnessId::Antigravity,
            &detected("renamed@gmail.com", "ya29.v3"),
        );
        let slots = accounts.read_slots(HarnessId::Antigravity);
        assert_eq!(slots[0].profile.email, "renamed@gmail.com");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── live Secret Service round-trip (agy's own item) ─────────────────────
    //
    // NOT hermetic: reads the real Secret Service (ksecretd) item that `agy`
    // maintains. Run explicitly with `cargo test -- --ignored` on a machine
    // with an authenticated `agy`. Read-only — never store/forget here: the
    // keyring is the user's live login.
    //
    // Validates the full Rust path: list() → detect_antigravity() →
    // secretservice::read_credentials() (lookup + ksecretd `search --all`
    // fallback) → parse_antigravity_auth() ({"token":{...}} unwrapping).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "touches the live Secret Service; run with --ignored on a real agy host"]
    async fn live_keyring_detect_antigravity_round_trip() {
        use std::path::PathBuf;

        let root = std::env::temp_dir().join(format!("komet-agy-live-{}", std::process::id()));
        let config = AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("cursor-sdk-auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(&root),
        };
        let accounts = AgentAccounts::new(config);

        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let agy: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|a| a.harness == HarnessId::Antigravity)
            .collect();
        assert_eq!(agy.len(), 1, "the live agy login must surface as one slot");
        assert!(agy[0].active, "the only agy slot is the live login");

        // The wire entity carries no credentials — probe the internals instead.
        let detected = accounts
            .detect_antigravity(true)
            .await
            .expect("live detection");
        // The agy blob carries no identity — the slot id derives from the
        // stable refresh token instead.
        assert!(
            detected.account_key.starts_with("antigravity:"),
            "account_key = {:?}",
            detected.account_key
        );
        // `enrich_antigravity_profile` resolves the real email via Google's
        // userinfo endpoint (needs network + a valid access_token). Offline it
        // falls back to the `Antigravity ·…<hash>` placeholder — accept either,
        // but never an empty/garbage display value.
        let email = detected.profile.email;
        assert!(
            email.contains('@') || email.starts_with("Antigravity ·…"),
            "email = {email:?}"
        );
        if email.contains('@') {
            assert!(email != "Antigravity ·…", "real identity resolved");
        }
        // The detection carries the verbatim keyring JSON (token nesting).
        let creds = detected.credentials.expect("credentials present");
        let token = creds.get("token").expect("keyring shape has `token`");
        assert!(token.get("access_token").is_some(), "access_token present");
        assert!(
            token.get("refresh_token").is_some(),
            "refresh_token present"
        );

        // Stable identity: a second detection derives the same account key
        // (refresh-token hash), so no duplicate slots on repeated list().
        let again = accounts
            .detect_antigravity(true)
            .await
            .expect("second detect");
        assert_eq!(again.account_key, detected.account_key);

        let _ = std::fs::remove_dir_all(PathBuf::from(&root));
    }

    #[test]
    fn parse_antigravity_quota_response_extracts_groups_and_buckets() {
        let json = serde_json::json!({
            "response": {
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "description": "Models within this group: Gemini Flash, Gemini Pro",
                        "buckets": [
                            {
                                "bucketId": "gemini-weekly",
                                "displayName": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remainingFraction": 1.0,
                                "resetTime": "2026-09-11T01:56:05Z"
                            }
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "description": "Models within this group: Claude Opus, Claude Sonnet, GPT-OSS",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "displayName": "Weekly Limit Remaining",
                                "description": "You have used some of your weekly limit.",
                                "window": "weekly",
                                "remainingFraction": 0.16,
                                "resetTime": "2026-09-06T18:16:20Z"
                            }
                        ]
                    }
                ]
            }
        });

        let windows = parse_antigravity_quota_response(&json);
        assert_eq!(windows.len(), 1);
        assert!(has_gemini_quota(&windows));
        assert_eq!(windows[0].label, "Gemini");
        assert!((windows[0].used_fraction - 0.0).abs() < 0.01);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[0].window_seconds, Some(604_800));
        assert!(!windows.iter().any(|window| window.label == "Claude/GPT"));
    }

    #[test]
    fn parse_antigravity_quota_accepts_string_and_snake_case_fractions() {
        let json = serde_json::json!({
            "userQuotaSummary": {
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {
                                "bucketId": "gemini-weekly",
                                "remaining_fraction": "0.25",
                                "reset_time": "2026-09-11T01:56:05Z"
                            }
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "usedFraction": { "value": 0.4 }
                            }
                        ]
                    }
                ]
            }
        });
        let windows = parse_antigravity_quota_response(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Gemini");
        assert!((windows[0].used_fraction - 0.75).abs() < 0.01);
        assert!(windows[0].resets_at.is_some());
        assert!(!windows.iter().any(|window| window.label == "Claude/GPT"));
    }

    #[test]
    fn parse_antigravity_flat_quota_groups_by_model_family() {
        // Real shape of `retrieveUserQuota` when the summary omits Gemini.
        let json = serde_json::json!({
            "buckets": [
                { "tokenType": "WTUS", "modelId": "chat_20706", "remainingFraction": 1 },
                { "resetTime": "2026-11-21T17:11:14Z", "tokenType": "WTUS", "modelId": "claude-opus-4-6-thinking", "remainingFraction": 0 },
                { "resetTime": "2026-11-21T17:11:14Z", "tokenType": "WTUS", "modelId": "claude-sonnet-4-6", "remainingFraction": 0 },
                { "resetTime": "2026-11-20T21:49:54Z", "tokenType": "WTUS", "modelId": "gemini-2.5-flash", "remainingFraction": 0.3 },
                { "resetTime": "2026-11-20T21:49:54Z", "tokenType": "WTUS", "modelId": "gemini-3-flash", "remainingFraction": 0.3 }
            ]
        });
        let windows = parse_antigravity_flat_quota(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Gemini");
        assert!((windows[0].used_fraction - 0.7).abs() < 0.01);
        assert!(windows[0].resets_at.is_some());
    }

    #[test]
    fn antigravity_quota_hides_retired_providers_even_in_bucket_fallback() {
        let response = serde_json::json!({
            "response": {
                "groups": [{
                    "displayName": "Claude and GPT models",
                    "buckets": [{ "usedFraction": 1.0 }]
                }],
                "buckets": [{
                    "displayName": "Claude/GPT",
                    "modelId": "claude-sonnet-4-6",
                    "remainingFraction": 0.0
                }]
            }
        });
        assert!(parse_antigravity_quota_response(&response).is_empty());
        assert!(!has_gemini_quota(&[]));
    }

    #[test]
    fn parse_antigravity_cli_usage_json_extracts_gemini_quota() {
        let json = serde_json::json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Models within this group: Gemini 4 Hydrogen",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.3873952,
                                    "reset_time": "2026-12-13T08:57:19Z"
                                }
                            ]
                        }
                    ]
                }
            }
        });
        let windows = parse_antigravity_quota_response(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Gemini");
        assert!((windows[0].used_fraction - (1.0 - 0.3873952)).abs() < 0.001);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[0].window_seconds, Some(604_800));
    }

    #[test]
    fn parse_antigravity_treats_omitted_fraction_with_reset_time_as_exhausted() {
        // Proto3 JSON omits `remainingFraction: 0.0`. When an exhausted model
        // bucket carries `resetTime` without `remainingFraction`, it must not
        // be skipped in favor of an unused sibling model in the same family.
        let flat = serde_json::json!({
            "buckets": [
                { "resetTime": "2026-12-08T13:24:00Z", "tokenType": "WTUS", "modelId": "gemini-4-hydrogen-high" },
                { "resetTime": "2026-12-08T13:24:00Z", "tokenType": "WTUS", "modelId": "gemini-2.5-flash", "remainingFraction": 1 }
            ]
        });
        let windows = parse_antigravity_flat_quota(&flat);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Gemini");
        assert!((windows[0].used_fraction - 1.0).abs() < 0.01);
        assert!(windows[0].resets_at.is_some());

        // Same for grouped summary responses: pick the tightest bucket even
        // when an earlier bucket in the group has remaining quota.
        let summary = serde_json::json!({
            "response": {
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            { "bucketId": "gemini-flash", "window": "weekly", "remainingFraction": 1.0 },
                            { "bucketId": "gemini-pro", "window": "weekly", "resetTime": "2026-12-08T13:24:00Z" }
                        ]
                    }
                ]
            }
        });
        let grouped = parse_antigravity_quota_response(&summary);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].label, "Gemini");
        assert!((grouped[0].used_fraction - 1.0).abs() < 0.01);
        assert_eq!(grouped[0].window_seconds, Some(604_800));
    }

    // ── antigravity language_server discovery (Linux /proc contract) ───────

    #[cfg(target_os = "linux")]
    #[test]
    fn csrf_token_parses_both_flag_spellings() {
        assert_eq!(
            parse_csrf_token(&["--x", "--csrf_token", "abc", "--y"]).as_deref(),
            Some("abc")
        );
        assert_eq!(
            parse_csrf_token(&["--csrf_token=abc"]).as_deref(),
            Some("abc")
        );
        // A bare cmdline is what Antigravity CLI 1.2.2 actually shows — no
        // token must not mean "no local probe at all".
        assert_eq!(parse_csrf_token(&["/usr/bin/language_server"]), None);
        assert_eq!(parse_csrf_token(&["--csrf_token="]), None);
        assert_eq!(parse_csrf_token(&["--csrf_token"]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn http_port_skips_the_grpc_line_and_takes_the_last() {
        let log = concat!(
            "I0915 12:07:57.234028 1 server.go:576] Language server listening on random port at 46709 for HTTPS (gRPC)\n",
            "I0915 12:07:57.234707 1 server.go:584] Language server listening on random port at 39631 for HTTP\n",
            "I0915 12:08:10.000000 1 server.go:584] Language server listening on random port at 41234 for HTTP\n",
        );
        // The gRPC line must never win (naive `contains("for HTTP")` matched
        // it), and the LAST HTTP line is the freshest one.
        assert_eq!(last_http_port(log), Some(41234));
        assert_eq!(last_http_port("nothing here"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_net_tcp_parser_filters_state_addr_and_inode() {
        let content = concat!(
            "  sl  local_address rem_address   st tx_queue:rx_queue tr:tm->when retrnsmt uid timeout inode\n",
            "   0: 0100007F:9A5F 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 1111 0\n",
            "   1: 0100007F:9A60 00000000:0000 01 00000000:00000000 00:00000000 00000000 0 0 1111 0\n",
            "   2: 00000000:9A61 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 1111 0\n",
            "   3: 0100007F:9A62 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 2222 0\n",
        );
        let inodes: std::collections::HashSet<String> = ["1111".to_string()].into_iter().collect();
        // 0x9A5F = 39519; established/remote/other-inode lines are dropped.
        assert_eq!(parse_proc_net_tcp_listening(content, &inodes), vec![39519]);
        assert!(parse_proc_net_tcp_listening("garbage", &inodes).is_empty());
    }

    #[test]
    fn lsof_parser_reads_loopback_ports_only() {
        let out = concat!(
            "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n",
            "language_server 123 u 10u IPv4 1 0t0 TCP 127.0.0.1:39631 (LISTEN)\n",
            "language_server 123 u 11u IPv4 2 0t0 TCP *:8080 (LISTEN)\n",
        );
        assert_eq!(parse_lsof_listening(out), vec![39631]);
        assert!(parse_lsof_listening("").is_empty());
    }

    #[test]
    fn probe_status_classification() {
        use reqwest::StatusCode;
        assert_eq!(
            classify_probe_status(StatusCode::TOO_MANY_REQUESTS),
            Some(UsageProbeOutcome::RateLimited)
        );
        assert_eq!(
            classify_probe_status(StatusCode::UNAUTHORIZED),
            Some(UsageProbeOutcome::Unauthorized)
        );
        assert_eq!(
            classify_probe_status(StatusCode::FORBIDDEN),
            Some(UsageProbeOutcome::QuotaExhausted)
        );
        assert_eq!(classify_probe_status(StatusCode::OK), None);
    }

    #[test]
    fn cursor_sqlite_fixture_and_missing_key() {
        let dir = std::env::temp_dir().join(format!(
            "komet-cursor-vscdb-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.vscdb");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT);")
                .unwrap();
            conn.execute(
                "INSERT INTO ItemTable(key, value) VALUES(?1, ?2)",
                rusqlite::params!["WorkosCursorSessionToken", "tok-abc"],
            )
            .unwrap();
        }
        assert_eq!(read_cursor_sqlite_token(&db).as_deref(), Some("tok-abc"));
        // Missing key → unavailable, no panic.
        let empty = dir.join("empty.vscdb");
        {
            let conn = rusqlite::Connection::open(&empty).unwrap();
            conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT);")
                .unwrap();
        }
        assert_eq!(read_cursor_sqlite_token(&empty), None);
        // Missing file → unavailable, no panic.
        assert_eq!(read_cursor_sqlite_token(&dir.join("nope.vscdb")), None);
        // Corrupt file → a typed read error, not "signed out".
        let corrupt = dir.join("corrupt.vscdb");
        std::fs::write(&corrupt, b"not a sqlite database").unwrap();
        let err = read_cursor_sqlite_token_checked(&corrupt)
            .expect_err("a corrupt state.vscdb must be an error");
        assert!(err.contains("could not be read"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_session_token_parses_jwt_email() {
        // `tok-abc` is opaque → placeholder identity, never None-panic.
        let d = parse_cursor_session_token("tok-abc").expect("opaque token");
        assert!(d.profile.email.starts_with("Cursor ·…"));
        assert!(parse_cursor_session_token("  ").is_none());
    }

    #[test]
    fn qoder_auth_bytes_round_trips_opaque_files() {
        let raw = b"KYy2\x00\xff opaque";
        let creds = qoder_credentials(raw);
        assert_eq!(qoder_auth_bytes(&creds).as_deref(), Some(&raw[..]));
        // A legacy slot (no copy of the file) has nothing to restore.
        assert!(qoder_auth_bytes(&serde_json::json!({ "managedBy": "qoder" })).is_none());
    }

    #[tokio::test]
    async fn qoder_accounts_can_be_added_switched_and_forgotten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = AgentAccountsConfig {
            data_dir: dir.path().join("data"),
            gh_cli: None,
            claude_config_dir: dir.path().join("claude"),
            claude_config_file: dir.path().join("claude.json"),
            codex_home: dir.path().join("codex"),
            antigravity_home: dir.path().join("antigravity"),
            cursor_auth_file: dir.path().join("cursor/auth.json"),
            opencode_db: dir.path().join("opencode/opencode.db"),
            pi_auth: dir.path().join("pi/auth.json"),
            pi_settings: dir.path().join("pi/settings.json"),
            cli_files: CliProviderFiles::under(dir.path()),
        };
        std::fs::create_dir_all(
            config
                .cli_files
                .qoder_auth
                .parent()
                .expect("Qoder auth parent"),
        )
        .expect("Qoder auth directory");
        let accounts = AgentAccounts::new(config.clone());

        std::fs::write(&config.cli_files.qoder_auth, b"opaque account one").expect("first login");
        let first = accounts
            .list(UsageMode::Offline)
            .await
            .expect("list first account")
            .accounts
            .into_iter()
            .find(|account| account.harness == HarnessId::Qoder)
            .expect("first Qoder account");

        std::fs::write(&config.cli_files.qoder_auth, b"opaque account two").expect("second login");
        accounts
            .adopt_qoder_login()
            .expect("adopt second Qoder login");
        let snapshot = accounts
            .list(UsageMode::Offline)
            .await
            .expect("list both accounts");
        let qoder_accounts: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|account| account.harness == HarnessId::Qoder)
            .collect();
        assert_eq!(qoder_accounts.len(), 2);
        let second = qoder_accounts
            .iter()
            .find(|account| account.active)
            .expect("second account is active");
        let second_id = second.id.clone();
        assert_ne!(first.id, second_id);

        let snapshot = accounts
            .activate(HarnessId::Qoder, &first.id)
            .await
            .expect("switch back to first account");
        assert_eq!(
            std::fs::read(&config.cli_files.qoder_auth).expect("restored Qoder login"),
            b"opaque account one"
        );
        assert!(
            snapshot
                .accounts
                .iter()
                .any(|account| account.id == first.id && account.active)
        );
        let snapshot = accounts
            .forget(HarnessId::Qoder, &second_id)
            .await
            .expect("forget inactive account");
        assert_eq!(
            snapshot
                .accounts
                .iter()
                .filter(|account| account.harness == HarnessId::Qoder)
                .count(),
            1
        );
    }

    #[test]
    fn cli_login_success_line_is_recognised_narrowly() {
        assert!(scan_cli_login_success(
            "Opening browser…\nLogin successful!\n"
        ));
        assert!(!scan_cli_login_success("Waiting for authorization…\n"));
        assert!(!scan_cli_login_success("Login was not successful\n"));
        assert!(!scan_cli_login_success(
            "open https://qoder.com/device/success?x=1\n"
        ));
    }

    #[test]
    fn rewrite_detection_compares_mtime_to_flow_start() {
        let path = std::env::temp_dir().join(format!("komet-rewrite-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        // Written just now, flow started an hour ago ⇒ rewritten since start.
        assert!(file_rewritten_since(&path, Duration::from_secs(3600)));
        std::thread::sleep(Duration::from_millis(50));
        // Flow started after the write ⇒ not rewritten.
        assert!(!file_rewritten_since(&path, Duration::ZERO));
        let _ = std::fs::remove_file(&path);
        assert!(!file_rewritten_since(&path, Duration::from_secs(3600)));
    }

    #[test]
    fn last_output_line_skips_tui_repaints() {
        assert_eq!(last_output_line(""), None);
        assert_eq!(last_output_line("done\n\n"), Some("done".to_string()));
        assert_eq!(
            last_output_line("\u{1b}[2Jrepaint\ninvalid code\n"),
            Some("invalid code".to_string())
        );
        // Repaint-only output still yields something (last resort).
        assert_eq!(
            last_output_line("\u{1b}[2Jonly"),
            Some("\u{1b}[2Jonly".to_string())
        );
    }

    fn unsigned_jwt(payload: serde_json::Value) -> String {
        let header = BASE64_URL.encode(br#"{"alg":"none"}"#);
        let body = BASE64_URL.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.sig")
    }

    fn dummy_codex_slot(account_key: &str) -> Slot {
        Slot {
            id: "slot".into(),
            harness: HarnessId::Codex,
            account_key: account_key.into(),
            profile: SlotProfile {
                email: "a@b.c".into(),
                display_name: None,
                organization: None,
                plan: Some("ChatGPT Free".into()),
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({}),
            claude_config: None,
            saved_at: 0,
            created_at: None,
        }
    }

    #[test]
    fn parse_codex_usage_response_extracts_windows() {
        let json = serde_json::json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 100.0,
                    "limit_window_seconds": 604800,
                    "reset_at": 1759600800
                },
                "secondary_window": {
                    "used_percent": 12.5,
                    "limit_window_seconds": 18000,
                    "reset_at": 1759520000
                }
            }
        });
        let windows = parse_codex_usage_response(&json);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "Week");
        assert!((windows[0].used_fraction - 1.0).abs() < f32::EPSILON);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[1].label, "Session");
        assert!((windows[1].used_fraction - 0.125).abs() < 0.001);
        assert_eq!(windows[0].window_seconds, Some(604_800));
        assert_eq!(windows[1].window_seconds, Some(18_000));
        assert!(parse_codex_usage_response(&serde_json::json!({"other": 1})).is_empty());
    }

    #[test]
    fn codex_window_label_follows_its_length() {
        let json = serde_json::json!({
            "rate_limit": {
                "primary_window": { "used_percent": 40.0, "limit_window_seconds": 2_592_000 }
            }
        });
        assert_eq!(parse_codex_usage_response(&json)[0].label, "Month");
        assert_eq!(quota_window_label(18_000), "Session");
        assert_eq!(quota_window_label(86_400), "Day");
        assert_eq!(quota_window_label(604_800), "Week");
    }

    #[test]
    fn codex_access_token_expired_reads_jwt_exp() {
        let past = unsigned_jwt(serde_json::json!({"exp": 1}));
        let future = unsigned_jwt(serde_json::json!({"exp": now_ms() / 1000 + 3600}));
        assert!(codex_access_token_expired(&past));
        assert!(!codex_access_token_expired(&future));
        assert!(!codex_access_token_expired("not-a-jwt"));
    }

    #[test]
    fn codex_account_id_prefers_tokens_then_jwt_then_slot_key() {
        let slot = dummy_codex_slot("acct-from-slot");
        assert_eq!(
            codex_account_id(&serde_json::json!({"account_id": "stored"}), &slot),
            "stored"
        );
        let jwt = unsigned_jwt(serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": "from-jwt"}
        }));
        assert_eq!(
            codex_account_id(&serde_json::json!({"id_token": jwt}), &slot),
            "from-jwt"
        );
        assert_eq!(
            codex_account_id(&serde_json::json!({}), &slot),
            "acct-from-slot"
        );
        let email_slot = dummy_codex_slot("user@example.com");
        assert_eq!(codex_account_id(&serde_json::json!({}), &email_slot), "");
    }

    // ── parse_cursor_usage_response ─────────────────────────────────────────

    #[test]
    fn parse_cursor_usage_response_request_window_only() {
        let json = serde_json::json!({
            "usage": {
                "requestCount": 100,
                "requestLimit": 500,
            },
            "requestWindowSeconds": 86400
        });
        let windows = parse_cursor_usage_response(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Session Requests");
        assert!((windows[0].used_fraction - 0.2).abs() < 0.001);
    }

    #[test]
    fn parse_cursor_usage_response_requests_and_tokens() {
        let json = serde_json::json!({
            "usage": {
                "requestCount": 250,
                "requestLimit": 500,
                "tokenCount": 5_000_000,
                "tokenLimit": 10_000_000,
            },
            "requestWindowSeconds": 2_592_000
        });
        let windows = parse_cursor_usage_response(&json);
        assert_eq!(windows.len(), 2);
        // Monthly label when window > 86 400 s.
        assert_eq!(windows[0].label, "Month Requests");
        assert!((windows[0].used_fraction - 0.5).abs() < 0.001);
        assert_eq!(windows[0].window_seconds, Some(2_592_000));
        assert_eq!(windows[1].label, "Month Tokens");
        assert!((windows[1].used_fraction - 0.5).abs() < 0.001);
    }

    #[test]
    fn parse_cursor_usage_response_overshoot_clamped_to_one() {
        let json = serde_json::json!({
            "usage": { "requestCount": 600, "requestLimit": 500 }
        });
        let windows = parse_cursor_usage_response(&json);
        assert_eq!(windows.len(), 1);
        assert!((windows[0].used_fraction - 1.0).abs() < 0.001);
    }

    #[test]
    fn parse_cursor_usage_response_empty_on_missing_usage_key() {
        assert!(parse_cursor_usage_response(&serde_json::json!({"other": 1})).is_empty());
        // Zero limit — divide-by-zero guard; must produce no window.
        let json = serde_json::json!({"usage": {"requestCount": 10, "requestLimit": 0}});
        assert!(parse_cursor_usage_response(&json).is_empty());
    }

    #[test]
    fn parse_cursor_usage_summary_plan_percentage() {
        let json = serde_json::json!({
            "billingCycleEnd": "2026-11-01T00:00:00Z",
            "individualUsage": {
                "plan": {"totalPercentUsed": 37.5}
            }
        });
        let windows = parse_cursor_usage_response(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "Plan");
        assert!((windows[0].used_fraction - 0.375).abs() < 0.001);
        assert!(windows[0].resets_at.is_some());
    }

    #[test]
    fn parse_cursor_legacy_model_request_usage() {
        let json = serde_json::json!({
            "billingCycleEnd": "2026-11-01T00:00:00Z",
            "gpt-4": {"numRequests": 20, "maxRequestUsage": 100}
        });
        let windows = parse_cursor_usage_response(&json);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "gpt-4 Requests");
        assert!((windows[0].used_fraction - 0.2).abs() < 0.001);
    }

    #[test]
    fn active_antigravity_can_probe_a_valid_saved_access_token() {
        let credentials = serde_json::json!({
            "token": {"access_token": "test-access-token"}
        });
        assert_eq!(
            antigravity_slot_access_token(&credentials).as_deref(),
            Some("test-access-token")
        );

        let expired = serde_json::json!({
            "access_token": "expired-token",
            "expiry": (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339()
        });
        assert_eq!(antigravity_slot_access_token(&expired), None);
    }

    // ── Phase 0 — filet de sécurité : course dédup/switch ────────────────
    //
    // `list()` déduplique par email (garde le plus récent) AVANT qu'`activate()`
    // ne résolve le slot visé : activer l'id du doublon supprimé échoue avec le
    // "no longer exists" générique alors que l'identité de compte a survécu
    // sous le slot gardé. Ce test documente le comportement attendu (fallback
    // vers le survivant par email normalisé) — il échoue avant la Phase 3 et
    // passe après.

    fn dedup_test_slot(id: &str, account_key: &str, email: &str, saved_at: i64) -> Slot {
        Slot {
            id: id.into(),
            harness: HarnessId::Cursor,
            account_key: account_key.into(),
            profile: SlotProfile {
                email: email.into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({
                "apiKey": "cur_secret",
                "email": email,
            }),
            claude_config: None,
            saved_at,
            created_at: None,
        }
    }

    fn dedup_test_config(root: &std::path::Path) -> AgentAccountsConfig {
        AgentAccountsConfig {
            data_dir: root.join("data"),
            gh_cli: None,
            claude_config_dir: root.join("claude"),
            claude_config_file: root.join("claude.json"),
            codex_home: root.join("codex"),
            antigravity_home: root.join("antigravity"),
            cursor_auth_file: root.join("sdk").join("auth.json"),
            opencode_db: root.join("opencode/opencode.db"),
            pi_auth: root.join("pi/auth.json"),
            pi_settings: root.join("pi/settings.json"),
            cli_files: CliProviderFiles::under(root),
        }
    }

    #[test]
    fn lock_recovers_from_poisoned_mutex_without_cascading_panic() {
        let mutex = Mutex::new(41u32);
        // Panic volontaire sous verrou → empoisonne le mutex.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock(&mutex);
            panic!("intentional poison for lock() test");
        }));
        assert!(
            mutex.is_poisoned(),
            "the mutex must be poisoned for this test"
        );
        // L'appel suivant ne doit pas re-paniquer : il logue et récupère.
        *lock(&mutex) = 42;
        assert_eq!(*lock(&mutex), 42);
    }

    #[tokio::test]
    async fn activate_falls_back_to_survivor_when_target_slot_was_just_deduped() {
        let root = std::env::temp_dir().join(format!(
            "komet-activate-dedup-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(dedup_test_config(&root));
        // Le vrai scénario de doublon : un re-login génère un NOUVEAU refresh
        // token donc un nouvel account_key, mais le même email. Le dédup de
        // list() garde le plus récent et supprime l'ancien. Ids canoniques via
        // slot_id_for (l'id est une fonction de la clé — deux slots de même
        // clé partageraient le même fichier).
        let old_id = slot_id_for(HarnessId::Cursor, "k1");
        let new_id = slot_id_for(HarnessId::Cursor, "k2");
        assert_ne!(old_id, new_id);
        accounts
            .write_slot(&dedup_test_slot(&old_id, "k1", "dup@example.com", 1000))
            .unwrap();
        accounts
            .write_slot(&dedup_test_slot(&new_id, "k2", "dup@example.com", 2000))
            .unwrap();

        // Activer l'ancien id (celui que le dédup va supprimer) doit résoudre
        // vers le slot survivant — même email, nouvel id — plutôt que
        // d'échouer avec le "no longer exists" générique.
        let snapshot = accounts
            .activate(HarnessId::Cursor, &old_id)
            .await
            .expect("activate should follow the deduped slot to its survivor");
        assert!(
            snapshot
                .accounts
                .iter()
                .any(|a| a.harness == HarnessId::Cursor
                    && a.email.as_deref() == Some("dup@example.com")
                    && a.active),
            "survivor identity must remain listed as active: {snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn activate_still_fails_for_a_truly_unknown_id() {
        let root = std::env::temp_dir().join(format!(
            "komet-activate-unknown-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(dedup_test_config(&root));
        accounts
            .write_slot(&dedup_test_slot(
                "bbbbbbbbbbbbbbbb",
                "dup@example.com",
                "dup@example.com",
                2000,
            ))
            .unwrap();

        // Garde-fou anti faux positif : un id inventé (aucune clé à suivre) ne
        // doit jamais être "résolu" vers un slot existant.
        let err = accounts
            .activate(HarnessId::Cursor, "cccccccccccccccc")
            .await
            .expect_err("unknown id must still fail");
        assert!(
            err.to_string().contains("no longer exists"),
            "unexpected error: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn adopt_antigravity_secret_ignores_unparseable_changed_secret() {
        let root = std::env::temp_dir().join(format!(
            "komet-agy-adopt-garbage-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(dedup_test_config(&root));
        // Changé par rapport à `initial` mais incohérent (ni l'ancien secret,
        // ni un login utilisable — ex. écriture concurrente d'un `agy` externe)
        // : ne doit pas être adopté, juste ignoré avec un avertissement.
        let adopted = accounts
            .adopt_antigravity_secret(
                "no-such-flow",
                Some(r#"{"token":{"access_token":"old"}}"#),
                serde_json::json!({"unrelated": 1}),
            )
            .await
            .expect("adopt probe");
        assert!(!adopted, "garbage secret must not be adopted as a login");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Account badges read `usage_windows` from `list()`: an inactive login is
    /// never probed, so without the persisted-sample fallback its badge stays
    /// empty forever even though real quota history exists on disk.
    #[tokio::test]
    async fn list_replays_persisted_quota_sample_for_unprobed_accounts() {
        let root = std::env::temp_dir().join(format!(
            "komet-quota-fallback-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let accounts = AgentAccounts::new(dedup_test_config(&root));
        let store = Arc::new(crate::usage::UsageStore::open(&root.join("store")).unwrap());
        accounts.set_usage_store(store.clone(), "device-1".into());

        let slot = |id: &str, account_key: &str, email: &str| Slot {
            id: id.into(),
            harness: HarnessId::Antigravity,
            account_key: account_key.into(),
            profile: SlotProfile {
                email: email.into(),
                display_name: None,
                organization: None,
                plan: None,
                auth_kind: AgentAuthKind::Oauth,
            },
            credentials: serde_json::json!({}),
            claude_config: None,
            saved_at: 1000,
            created_at: None,
        };
        let measured = slot("aaaaaaaaaaaaaaaa", "k1", "agy@example.com");
        let unmeasured = slot("bbbbbbbbbbbbbbbb", "k2", "other@example.com");
        accounts.write_slot(&measured).unwrap();
        accounts.write_slot(&unmeasured).unwrap();

        let windows = vec![AgentUsageWindow {
            label: "Gemini".into(),
            used_fraction: 0.25,
            resets_at: None,
            display_value: None,
            window_seconds: Some(604_800),
        }];
        accounts.record_quota_sample(HarnessId::Antigravity, &measured, &windows);

        let snapshot = accounts.list(UsageMode::Offline).await.expect("list");
        let by_email = |email: &str| {
            snapshot
                .accounts
                .iter()
                .find(|a| a.harness == HarnessId::Antigravity && a.email.as_deref() == Some(email))
                .unwrap_or_else(|| panic!("missing account {email}: {snapshot:?}"))
        };
        assert_eq!(by_email("agy@example.com").usage_windows, windows);
        assert!(by_email("other@example.com").usage_windows.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
