//! ACP harness: spawns an Agent Client Protocol agent (JSON-RPC 2.0 over
//! stdio, protocol v1) and maps its session updates onto [`AgentEvent`]s.
//!
//! KEPT ONLY for agents built ground-up on ACP: Devin ([`AcpHarness::devin`],
//! `devin acp`), GitHub Copilot ([`AcpHarness::copilot`], `copilot --acp`),
//! Grok ([`AcpHarness::grok`], `grok agent stdio`), Hermes
//! ([`AcpHarness::hermes`], `hermes acp`),
//! opencode ([`AcpHarness::opencode`], `opencode acp`) and Cline
//! ([`AcpHarness::cline`], `cline --acp`) — plus pi ([`AcpHarness::pi`])
//! via the community `pi-acp` adapter until a native driver exists.
//! Claude, Codex and Cursor moved to native drivers
//! ([`crate::ClaudeHarness`], [`crate::CodexHarness`], [`crate::CursorHarness`])
//! after adapter-mediated ACP kept manufacturing done-status bugs the native
//! wires don't have (turn-hold bookkeeping vs the CLI's own eager result).
//!
//! - `initialize` (protocolVersion 1, fs/terminal capabilities declined) →
//!   `session/new`, or `session/load` with a fresh-session fallback when
//!   resuming; replayed history during a load is dropped (the doc already
//!   holds it).
//! - `session/prompt` owns the turn: its response's `stopReason` ends the
//!   turn (`cancelled` → Interrupted, `refusal` → Errored, else Completed).
//! - `session/update` notifications normalize per [`normalize::map_update`].
//! - Permission requests on a live run honor [`SandboxLevel`]: Full access
//!   auto-allows, Read only auto-denies writes/commands, Sandboxed blocks on
//!   the engine's permission bridge. Question-shaped requests always block
//!   on the input bridge.
//! - Grok's native `--sandbox` / `--permission-mode` / `--always-approve`
//!   flags follow the same access chip. Hermes and Pi have no CLI sandbox, so
//!   the ACP permission policy is their access control.
//! - Native-first access mapping (ARCHITECTURE.md §6): branch 1 = drive the
//!   agent's own control, branch 2 = this module's permission bridge fallback,
//!   branch 3 = reject/hide unsupported surfaces loudly.
//! - Steering: agents advertising `_session/steering` get mid-turn injection;
//!   others queue steers and deliver them as the next `session/prompt` at the
//!   turn boundary. The session stays parked between turns while the
//!   steering mailbox lives.
//! - Interrupt: `session/cancel`, escalating SIGTERM → SIGKILL; the stream
//!   always ends with `Done { status: Interrupted }`.

mod normalize;
pub mod opencode_perms;
mod subagent;
mod subagent_opencode;

use crate::platform::NoConsole as _;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use komet_proto::{
    AgentEvent, CommandSource, DoneReason, DoneStatus, ErrorKind, HarnessId, Model, ModelOption,
    ModelOptionChoice, ReasoningLevel, RunRequest, SandboxLevel, SlashCommand, SteeringMode,
    UserInputAnswer, UserInputQuestion,
};

use crate::jsonrpc::{Incoming, RpcClient};
use crate::{
    Harness, HarnessError, RunControls, Signal, errors::tail_detail, errors::typed_error,
    send_signal, shutdown_child,
};
use normalize::{
    ElicitationForm, billed_usage_event, elicitation_form, elicitation_response, map_update,
    native_context_event, parse_commands, preferred_allow_option, session_info_window,
};
use subagent::SubagentTracker;
use subagent_opencode::OpencodeTracker;

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// Default model-probe bound for ACP agents that do NOT override their own
/// startup budget (grok, hermes, pi — opencode/cline set their own). Measured
/// against the installed Hermes on a WARM machine: `initialize` answers at
/// 8.2s and the `session/new` that carries the model list at 22.7s (plugin
/// discovery alone registers 57 plugins), so the old 10s bound failed a
/// perfectly healthy CLI with "model discovery did not complete within 10s".
/// The probe therefore shares the handshake's wedged-agent bound: a genuinely
/// stuck agent is still caught, a slow-but-healthy one is not — and the
/// engine's cache/fallback keeps the picker populated while it runs.
const DEFAULT_MODEL_DISCOVERY_TIMEOUT: Duration = DEFAULT_HANDSHAKE_TIMEOUT;
/// OpenCode loads its plugins and MCP configuration before it answers ACP.
/// Plugin-heavy cold starts can take minutes, so model discovery and a real
/// chat must share one generous startup budget instead of racing 10s vs 120s.
const DEFAULT_OPENCODE_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const OPENCODE_STARTUP_TIMEOUT_ENV: &str = "KOMET_OPENCODE_STARTUP_TIMEOUT_SECS";

fn opencode_startup_timeout() -> Duration {
    std::env::var(OPENCODE_STARTUP_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_OPENCODE_STARTUP_TIMEOUT)
}

/// Cline's `session/new` fetches the full model catalog (300+ models) from
/// its API before answering; a cold npm boot plus a slow fetch can outrun
/// the 10s default discovery budget. Discovery errors are not masked by a
/// static fallback for Cline, so a slow-but-healthy agent would otherwise
/// show "sign in" instead of its models. 60s covers the observed ~5s warm
/// handshake with a wide cold-start margin.
const DEFAULT_CLINE_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const CLINE_STARTUP_TIMEOUT_ENV: &str = "KOMET_CLINE_STARTUP_TIMEOUT_SECS";

fn cline_startup_timeout() -> Duration {
    std::env::var(CLINE_STARTUP_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_CLINE_STARTUP_TIMEOUT)
}

/// Per-agent configuration: which binary to spawn and what to tell the picker.
struct AcpAgentSpec {
    id: HarnessId,
    display_name: &'static str,
    /// Binary name searched on PATH (and platform install dirs).
    executable: &'static str,
    /// Env var overriding executable resolution (tests, custom installs).
    env_override: &'static str,
    /// Arguments that put the binary in ACP-serving mode.
    args: &'static [&'static str],
    /// Pinned npm package (`name@version`) installed ONCE into the managed
    /// adapters dir when the binary isn't already present — the launch then
    /// spawns `node <entry>` directly, keeping npm (and every way a user's
    /// npm state can break) out of chat turns. See [`crate::adapter_install`].
    npm_package: Option<&'static str>,
    /// Extra install locations to probe after PATH.
    extra_paths: fn() -> Vec<PathBuf>,
    /// The agent's own CLI binary (`claude`, `codex`, …) — what "installed"
    /// means to the user. Distinct from `executable` where the spawned adapter
    /// wraps the CLI (`claude-agent-acp`, `codex-acp`, `pi-acp`), and the npx
    /// fallback deliberately doesn't count: npx can fetch an adapter on
    /// demand, but an absent CLI still means no logins/config to drive.
    cli_executable: &'static str,
    /// Extra install locations probed for [`Self::cli_executable`].
    cli_extra_paths: fn() -> Vec<PathBuf>,
    /// Search summary + install hint for the NotInstalled error.
    install_hint: &'static str,
    models: fn() -> Vec<Model>,
    steering_mode: SteeringMode,
    /// Effort ladder surfaced in the picker; applied per session via the
    /// `thought_level` config option (must mirror the registry descriptor).
    reasoning_levels: &'static [ReasoningLevel],
    /// Transform applied to the initial prompt and every steer — Claude's
    /// Ultrathink is a prompt-prefix convention, not an effort flag.
    prompt_transform: fn(Option<ReasoningLevel>, &str) -> String,
    /// Preference-ordered `thought_level` value ids for the run's reasoning
    /// (per-agent clamping, e.g. Claude xhigh→max off the xhigh family). The
    /// first value the agent actually advertises wins.
    effort_values: fn(Option<ReasoningLevel>, Option<&str>) -> Vec<&'static str>,
    /// Levels appended to a DISCOVERED model's non-empty ladder: modes the
    /// wire can't advertise because they aren't `thought_level` values.
    ladder_extras: &'static [ReasoningLevel],
    /// The agent emits `_x.ai/session/prompt_complete` (Grok): treat it as
    /// the AUTHORITATIVE turn end — grok's `session/prompt` RPC can hang
    /// silently after the turn really finished (field reports: total silent
    /// non-response on some machines). The prompt response stays as the
    /// fallback; whichever lands first settles the turn, exactly once.
    prompt_complete_extension: bool,
    /// Bound on prompt-send → FIRST sign of life on the wire. `None`
    /// disables. Grok's healthy runs acknowledge a prompt within
    /// milliseconds (queue bookkeeping precedes any model work), so total
    /// silence past this window is a wedged agent (a stale shared leader,
    /// a dead update check) — surface a visible error chip instead of
    /// indefinite Working.
    prompt_stall: Option<Duration>,
    /// Quiet-turn diagnostic window (see `run_session`): after output and with
    /// no open tool, log when the stream goes quiet but keep the prompt future
    /// alive. `None` disables it for agents whose wire goes legitimately
    /// silent mid-turn (Qoder runs tool loops without emitting `session/update`).
    /// Defaults to 120s; `KOMET_ACP_QUIET_SETTLE_MS` overrides; 0 disables.
    quiet_settle: Option<Duration>,
    /// Agent-specific advice appended to the stall error chip: what a wedge
    /// usually means for THIS agent and what the user can check.
    stall_hint: &'static str,
    /// The agent's ACP process doubles as its own HTTP server (opencode):
    /// runs pass `--port <free>` and tail the `/event` SSE bus for subagent
    /// transcripts, which never ride the ACP wire. A failed port pick (or a
    /// server that never binds) degrades to chip + final output.
    http_sidecar: bool,
}

fn identity_transform(_reasoning: Option<ReasoningLevel>, text: &str) -> String {
    text.to_owned()
}

/// A kernel-assigned free localhost port, released for the child to claim.
fn free_localhost_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .ok()
}

fn opencode_native_mcp_names(
    cwd: &str,
    extra_env: &[(String, String)],
    explicitly_enabled: &BTreeSet<String>,
    overlay_enabled: &BTreeSet<String>,
) -> Result<(Vec<String>, Vec<String>), HarnessError> {
    let mut paths = BTreeSet::new();
    let custom_config = extra_env
        .iter()
        .find(|(key, _)| key == "OPENCODE_CONFIG")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("OPENCODE_CONFIG").ok());
    if let Some(path) = custom_config {
        let path = PathBuf::from(path);
        paths.insert(if path.is_absolute() {
            path
        } else {
            Path::new(cwd).join(path)
        });
    }

    if let Some(home) = crate::platform::home_dir() {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        for root in [config_home.join("opencode"), home.join(".opencode")] {
            for name in ["opencode.json", "opencode.jsonc"] {
                paths.insert(root.join(name));
            }
        }
    }
    let mut directory = Some(Path::new(cwd));
    while let Some(current) = directory {
        for root in [current.to_path_buf(), current.join(".opencode")] {
            for name in ["opencode.json", "opencode.jsonc"] {
                paths.insert(root.join(name));
            }
        }
        directory = current.parent();
    }

    let mut names = BTreeSet::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let contents = std::fs::read_to_string(&path).map_err(HarnessError::Io)?;
        collect_opencode_mcp_names(&contents, &path.display().to_string(), &mut names)?;
    }
    for (key, contents) in [
        (
            "OPENCODE_CONFIG_CONTENT",
            std::env::var("OPENCODE_CONFIG_CONTENT").ok(),
        ),
        (
            "OPENCODE_CONFIG_CONTENT",
            extra_env
                .iter()
                .find(|(key, _)| key == "OPENCODE_CONFIG_CONTENT")
                .map(|(_, value)| value.clone()),
        ),
    ] {
        if let Some(contents) = contents {
            collect_opencode_mcp_names(&contents, key, &mut names)?;
        }
    }
    Ok(opencode_mcp_names_and_enables(
        names,
        explicitly_enabled,
        overlay_enabled,
    ))
}

/// Native MCP names to disable for this launch: everything configured minus
/// (a) servers komet injects itself (`explicitly_enabled`) and (b) servers the
/// user explicitly switched on in the komet ext overlay (`overlay_enabled`).
/// Absence of an overlay entry keeps the historical posture — native configs
/// stay off unless komet or the user turns them on.
/// `(disabled, reenabled)`: every configured native is disabled unless
/// komet injects it or the overlay explicitly enabled it — and an
/// overlay-enabled name that the user's own config marked `disabled` needs
/// an explicit `disabled:false` override, since merely leaving it out of the
/// disable list cannot re-enable it (OpenCode V2 has no `enabled` field).
fn opencode_mcp_names_and_enables(
    mut configured: BTreeSet<String>,
    explicitly_enabled: &BTreeSet<String>,
    overlay_enabled: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    // Komet-injected names are excluded: komet supplies its own definition
    // for them, so re-enabling the native entry would only duplicate it.
    let reenabled = configured
        .intersection(overlay_enabled)
        .filter(|name| !explicitly_enabled.contains(*name))
        .cloned()
        .collect::<Vec<_>>();
    configured.retain(|name| !explicitly_enabled.contains(name) && !overlay_enabled.contains(name));
    (configured.into_iter().collect(), reenabled)
}

/// MCP server names the user enabled for OpenCode in the komet ext overlay.
/// The overlay keys on the OpenCode agent even when the consumer is Devin:
/// the *source* of these configs is opencode's own config files.
fn opencode_overlay_enabled_mcp() -> BTreeSet<String> {
    crate::ext::load_overlay().explicitly_enabled(
        crate::ext::ExtKind::McpServer,
        crate::ext::Origin::External,
        HarnessId::Opencode,
    )
}

fn collect_opencode_mcp_names(
    contents: &str,
    source: &str,
    names: &mut BTreeSet<String>,
) -> Result<(), HarnessError> {
    let config: Value = json5::from_str(contents).map_err(|error| {
        HarnessError::Protocol(format!(
            "could not parse OpenCode config from {source}: {error}"
        ))
    })?;
    let Some(mcp) = config.get("mcp").and_then(Value::as_object) else {
        return Ok(());
    };
    if let Some(servers) = mcp.get("servers").and_then(Value::as_object) {
        names.extend(servers.keys().cloned());
    }
    for (name, value) in mcp {
        if !matches!(name.as_str(), "servers" | "timeout" | "enabled") && value.is_object() {
            names.insert(name.clone());
        }
    }
    Ok(())
}

fn copilot_home_without_native_mcp() -> Result<Option<tempfile::TempDir>, std::io::Error> {
    let source = std::env::var_os("COPILOT_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::platform::home_dir().map(|home| home.join(".copilot")));
    let Some(source) = source else {
        return Ok(None);
    };
    let source = if source.is_absolute() {
        source
    } else {
        std::env::current_dir()?.join(source)
    };
    copilot_home_without_native_mcp_from(&source)
}

fn copilot_home_without_native_mcp_from(
    source: &Path,
) -> Result<Option<tempfile::TempDir>, std::io::Error> {
    if !source.join("mcp-config.json").is_file() {
        return Ok(None);
    }

    let isolated = tempfile::tempdir()?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("mcp-config.json" | ".mcp-writer.lock" | ".mcp-writer.binding")
        ) {
            // Copilot binds these lock files to the original home directory;
            // they must be recreated inside the isolated home.
            continue;
        }
        let target = isolated.path().join(name);
        let is_dir = std::fs::metadata(entry.path())?.is_dir();
        symlink_path(&entry.path(), &target, is_dir)?;
    }
    if let Some(home) = crate::platform::home_dir() {
        let shared_skills = home.join(".agents").join("skills");
        let target = isolated.path().join("skills");
        if shared_skills.is_dir() && !target.exists() {
            symlink_path(&shared_skills, &target, true)?;
        }
    }
    std::fs::write(
        isolated.path().join("mcp-config.json"),
        r#"{"mcpServers":{}}"#,
    )?;
    Ok(Some(isolated))
}

#[cfg(unix)]
fn symlink_path(source: &Path, target: &Path, _is_dir: bool) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

#[cfg(windows)]
fn symlink_path(source: &Path, target: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        std::os::windows::fs::symlink_dir(source, target)
    } else {
        std::os::windows::fs::symlink_file(source, target)
    }
}

/// Whether the installed opencode binary still accepts the v1 `acp --port`
/// sidecar flag. OpenCode v2 dropped the flag (the removed server never
/// binds), so passing it fails the whole spawn with "Unrecognized flag".
/// Detection is by `opencode acp --help` (cached 60s): v1 keeps the sidecar,
/// v2+ launches bare-stdio and the transcript tail degrades to final output.
/// Cache lives in-process only, keyed by the resolved executable + mtime.
fn opencode_sidecar_capable(exe: &std::path::Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    struct Entry {
        at: Instant,
        mtime: Option<std::time::SystemTime>,
        capable: bool,
    }
    static CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let mtime = std::fs::metadata(exe).and_then(|m| m.modified()).ok();
    if let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(exe)
        && entry.at.elapsed() < std::time::Duration::from_secs(60)
        && entry.mtime == mtime
    {
        return entry.capable;
    }
    // No cache lock held across the probe (a hung binary must not wedge the
    // harness): default capable=true on v1 (unchanged legacy behaviour).
    let capable = std::process::Command::new(exe)
        .no_console()
        .args(["acp", "--help"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains("--port")
                || String::from_utf8_lossy(&o.stderr).contains("--port")
        })
        .unwrap_or(true);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(
            exe.to_path_buf(),
            Entry {
                at: Instant::now(),
                mtime,
                capable,
            },
        );
    }
    capable
}

/// PATH + login-shell + extra dirs + node-version-manager scan for a binary.
pub(crate) fn find_on_paths(exe: &str, extra: Vec<PathBuf>) -> Option<PathBuf> {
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
    candidates.extend(extra);
    candidates.extend(
        crate::node_version_manager_bins()
            .into_iter()
            .map(|d| d.join(exe)),
    );
    candidates.into_iter().find(|p| p.exists())
}

/// Generic effort ladder for agents without their own clamping rules.
fn default_effort_values(
    reasoning: Option<ReasoningLevel>,
    _model: Option<&str>,
) -> Vec<&'static str> {
    let Some(level) = reasoning else {
        return Vec::new();
    };
    match level {
        ReasoningLevel::Minimal => vec!["minimal", "low"],
        ReasoningLevel::Low => vec!["low", "minimal"],
        ReasoningLevel::Medium => vec!["medium"],
        ReasoningLevel::High => vec!["high"],
        ReasoningLevel::XHigh => vec!["xhigh", "x-high", "high"],
        ReasoningLevel::Max => vec!["max", "xhigh", "high"],
        ReasoningLevel::Ultra | ReasoningLevel::Ultracode | ReasoningLevel::Ultrathink => {
            vec!["ultra", "max", "high"]
        }
    }
}

/// npm-global bin dirs for an adapter binary (`npm i -g` installs).
fn npm_global_paths(exe: &'static str) -> fn() -> Vec<PathBuf> {
    // fn pointers can't capture; probe the fixed npm-global locations and
    // append the exe at call time via a small per-exe shim table.
    match exe {
        "pi-acp" => || npm_global_bins("pi-acp"),
        _ => || Vec::new(),
    }
}

fn npm_global_bins(exe: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local").join("bin").join(exe));
        dirs.push(home.join(".npm-global").join("bin").join(exe));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin").join(exe));
    dirs.push(PathBuf::from("/usr/local/bin").join(exe));
    dirs
}

fn grok_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local").join("bin").join("grok"));
        dirs.push(home.join(".grok").join("bin").join("grok"));
        dirs.push(home.join(".npm-global").join("bin").join("grok"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/grok"));
    dirs.push(PathBuf::from("/usr/local/bin/grok"));
    dirs
}

/// Grok CLI access flags. `--sandbox` / `--permission-mode` are top-level
/// (before `agent`); `--always-approve` lives on the `agent` subcommand
/// (before `stdio`). Profiles verified against grok 1.0.24: `read-only`,
/// `workspace` (not `workspace-write`), omit sandbox for full access.
pub(crate) fn grok_args_for_sandbox(sandbox: SandboxLevel) -> Vec<String> {
    let mut args = vec!["--no-auto-update".to_owned()];
    match sandbox {
        SandboxLevel::ReadOnly => {
            args.extend([
                "--sandbox".into(),
                "read-only".into(),
                "--permission-mode".into(),
                "plan".into(),
            ]);
        }
        SandboxLevel::WorkspaceWrite => {
            args.extend([
                "--sandbox".into(),
                "workspace".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
            ]);
        }
        SandboxLevel::DangerFullAccess => {
            args.extend(["--permission-mode".into(), "bypassPermissions".into()]);
        }
    }
    args.push("agent".into());
    args.push("--no-leader".into());
    if sandbox == SandboxLevel::DangerFullAccess {
        args.push("--always-approve".into());
    }
    args.push("stdio".into());
    args
}

fn grok_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Grok,
        display_name: "Grok",
        executable: "grok",
        env_override: "GROK_EXECUTABLE",
        // Flag placement verified against grok 1.0.4: `--no-auto-update` is
        // TOP-LEVEL (before the subcommand) and kills the launch-time update
        // check (a silent multi-second network stall); `--no-leader` lives on
        // the `agent` subcommand and starts a fresh agent even when
        // `[cli] use_leader` is set — leader mode ATTACHES `agent stdio` to a
        // shared process via ~/.grok/leader.sock, so a wedged/stale leader
        // (the user's TUI) reads as total silent non-response in komet.
        args: &["--no-auto-update", "agent", "--no-leader", "stdio"],
        npm_package: Some("@xai-official/grok@1.0.4"),
        extra_paths: grok_install_paths,
        cli_executable: "grok",
        cli_extra_paths: grok_install_paths,
        install_hint: "grok (searched PATH, the login shell's PATH, ~/.local/bin, \
             ~/.grok/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and \
             fnm/nvm/volta/pnpm/bun install dirs; install with \
             `curl -fsSL https://x.ai/cli/install.sh | bash` or \
             `npm install -g @xai-official/grok`; set GROK_EXECUTABLE to override)",
        models: || {
            vec![Model {
                id: "grok-4.5".into(),
                label: "Grok 4.5".into(),
                description: Some("xAI's coding model — 500k context".into()),
                reasoning_levels: vec![
                    ReasoningLevel::Low,
                    ReasoningLevel::Medium,
                    ReasoningLevel::High,
                ],
                options: Vec::new(),
            }]
        },
        // No `_session/steering` extension: steers deliver at turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // Grok Build's advertised efforts (default high); applied through the
        // session's `thought_level` config option.
        reasoning_levels: &[
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
        ],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        // Verified live (1.0.4): the notification fires with the echoed
        // `_meta.promptId`, just ahead of the RPC response.
        prompt_complete_extension: true,
        prompt_stall: Some(Duration::from_secs(30)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "The agent process is likely wedged — a stale shared leader \
             process or a hung startup check; komet launches it with --no-leader \
             and --no-auto-update to avoid both.",
        http_sidecar: false,
    }
}

fn hermes_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local").join("bin").join("hermes"));
        dirs.push(home.join(".hermes").join("bin").join("hermes"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/hermes"));
    dirs.push(PathBuf::from("/usr/local/bin/hermes"));
    dirs
}

fn hermes_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Hermes,
        display_name: "Hermes",
        executable: "hermes",
        env_override: "HERMES_EXECUTABLE",
        args: &["acp"],
        // Python/uv install — no npm fallback exists.
        npm_package: None,
        extra_paths: hermes_install_paths,
        cli_executable: "hermes",
        cli_extra_paths: hermes_install_paths,
        install_hint: "hermes (searched PATH, the login shell's PATH, ~/.local/bin, \
             ~/.hermes/bin, /opt/homebrew/bin, /usr/local/bin, and fnm/nvm/volta/pnpm/bun \
             install dirs; install with \
             `curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash`, then \
             `cd ~/.hermes/hermes-agent && uv pip install -e '.[acp]'` for the ACP \
             server; set HERMES_EXECUTABLE to override)",
        // Hermes derives its model list from the providers the user has
        // authenticated (`hermes model`); these are the Nous flagships every
        // portal account gets. Ids the agent doesn't advertise are skipped by
        // the config-option set, falling back to the agent's own default.
        models: || {
            vec![
                Model {
                    id: "hermes-4-405b".into(),
                    label: "Hermes 4 405B".into(),
                    description: Some("Nous Research's hybrid-reasoning flagship".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
                Model {
                    id: "hermes-4-70b".into(),
                    label: "Hermes 4 70B".into(),
                    description: Some("Faster Hermes 4 — same post-training, 70B".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
            ]
        },
        // No `_session/steering` extension: steers deliver at turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // Hermes exposes no effort config over ACP today (hybrid reasoning is
        // model-internal); revisit when the adapter advertises a ladder.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: Some(Duration::from_secs(45)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "The agent process is likely wedged \\
             - a stale Python/uv environment or a hung provider auth check. \\
             Try running `hermes acp` once in a terminal to see the raw error.",
        http_sidecar: false,
    }
}

fn pi_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Pi,
        display_name: "Pi",
        executable: "pi-acp",
        env_override: "PI_ACP_EXECUTABLE",
        args: &[],
        npm_package: Some("pi-acp@0.0.33"),
        extra_paths: npm_global_paths("pi-acp"),
        cli_executable: "pi",
        cli_extra_paths: || npm_global_bins("pi"),
        install_hint: "pi-acp (searched PATH, the login shell's PATH, npm global bins, \
             and fnm/nvm/volta/pnpm/bun install dirs; komet installs the pinned \
             pi-acp automatically when npm is available — the pi CLI itself is \
             still required, `npm install -g --ignore-scripts \
             @earendil-works/pi-coding-agent`; set PI_ACP_EXECUTABLE to override)",
        // pi routes models through its own provider config (~/.pi); the picker
        // advertises the pass-through entry and pi keeps whatever the user set
        // up. Unknown ids are skipped by the config-option set.
        models: || {
            vec![Model {
                id: "default".into(),
                label: "pi default".into(),
                description: Some("Runs the model configured in pi (`pi` settings)".into()),
                reasoning_levels: vec![
                    ReasoningLevel::Minimal,
                    ReasoningLevel::Low,
                    ReasoningLevel::Medium,
                    ReasoningLevel::High,
                    ReasoningLevel::XHigh,
                    ReasoningLevel::Max,
                ],
                options: Vec::new(),
            }]
        },
        // The adapter has no `_session/steering` extension: turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // pi's thinking ladder (minimal→max; its extra "off" tier has no komet
        // equivalent and is left to the agent default).
        reasoning_levels: &[
            ReasoningLevel::Minimal,
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
            ReasoningLevel::Max,
        ],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: Some(Duration::from_secs(45)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "The agent process is likely wedged \
             \u{2014} a stale pi-acp adapter process or a hung provider call in \
             pi's own config (~/.pi). Try running `pi` once in a terminal to \
             check its provider setup.",
        http_sidecar: false,
    }
}

fn cline_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local").join("bin").join("cline"));
        dirs.push(home.join(".npm-global").join("bin").join("cline"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/cline"));
    dirs.push(PathBuf::from("/usr/local/bin/cline"));
    dirs
}

fn devin_install_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        paths.push(home.join(".local").join("bin").join("devin"));
    }
    paths.push(PathBuf::from("/opt/homebrew/bin/devin"));
    paths.push(PathBuf::from("/usr/local/bin/devin"));
    paths
}

fn devin_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Devin,
        display_name: "Devin",
        executable: "devin",
        env_override: "DEVIN_EXECUTABLE",
        args: &["acp"],
        npm_package: None,
        extra_paths: devin_install_paths,
        cli_executable: "devin",
        cli_extra_paths: devin_install_paths,
        install_hint: "devin (install with `curl -fsSL https://cli.devin.ai/install.sh | bash` \
             or `brew install --cask devin-cli`, then run `devin auth login`; \
             set DEVIN_EXECUTABLE to override)",
        models: || {
            vec![
                Model {
                    id: "swe-1-7-medium".into(),
                    label: "SWE-1.7 Medium".into(),
                    description: Some("Devin's default coding model".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
                Model {
                    id: "adaptive".into(),
                    label: "Adaptive".into(),
                    description: Some("Devin selects the model for each request".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
            ]
        },
        steering_mode: SteeringMode::TurnBoundary,
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: Some(Duration::from_secs(60)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "Check Devin CLI authentication with `devin auth login`.",
        http_sidecar: false,
    }
}

fn copilot_install_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        paths.push(home.join(".local").join("bin").join("copilot"));
        paths.push(home.join(".npm-global").join("bin").join("copilot"));
    }
    paths.push(PathBuf::from("/opt/homebrew/bin/copilot"));
    paths.push(PathBuf::from("/usr/local/bin/copilot"));
    paths
}

fn copilot_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Copilot,
        display_name: "GitHub Copilot",
        executable: "copilot",
        env_override: "COPILOT_EXECUTABLE",
        args: &["--acp"],
        npm_package: None,
        extra_paths: copilot_install_paths,
        cli_executable: "copilot",
        cli_extra_paths: copilot_install_paths,
        install_hint: "GitHub Copilot CLI (install from https://github.com/github/copilot-cli, \
             then run `copilot login`; set COPILOT_EXECUTABLE to override)",
        models: || {
            vec![Model {
                id: "auto".into(),
                label: "Copilot Auto".into(),
                description: Some("Let GitHub Copilot choose the model".into()),
                reasoning_levels: Vec::new(),
                options: Vec::new(),
            }]
        },
        steering_mode: SteeringMode::TurnBoundary,
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        prompt_stall: Some(Duration::from_secs(60)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "Check Copilot CLI authentication with `copilot login`.",
        http_sidecar: false,
    }
}

fn cline_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Cline,
        display_name: "Cline",
        executable: "cline",
        env_override: "CLINE_EXECUTABLE",
        // Verified live (cline 3.0.61 / ACP 3.0.62): `--acp` runs the Agent
        // Client Protocol server over stdio — `initialize` (protocolVersion 1,
        // fs/terminal capabilities declined) answers with `agentInfo`,
        // `authMethods` (cline / cline-pass / openai-codex) and
        // `agentCapabilities.loadSession: true`.
        args: &["--acp"],
        // The agent IS the npm package (`npm install -g cline`) — no separate
        // adapter to prewarm or pin, so no managed-install path.
        npm_package: None,
        extra_paths: cline_install_paths,
        cli_executable: "cline",
        cli_extra_paths: cline_install_paths,
        install_hint: "cline (searched PATH, the login shell's PATH, ~/.local/bin, \
             ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and \
             fnm/nvm/volta/pnpm/bun install dirs; install with \
             `npm install -g cline` and sign in once with `cline`; set \
             CLINE_EXECUTABLE to override)",
        // Discovery (ACP `session/new`) answers the live catalog (hundreds of
        // rows on a signed-in account); this static entry only shows when
        // discovery fails (e.g. not signed in — `session/new` rejects with
        // "Authentication required" until `cline` has a login).
        // `session/new` also advertises a `provider` select (cline /
        // cline-pass / openai-codex) with category=model ahead of `model`;
        // that select is a trait, and send-time set_config_option uses the
        // CLI's lastUsedProvider so chats don't stick on empty Cline Credits.
        models: || {
            let mut list = cline_builtin_free_models();
            list.push(Model {
                id: "default".into(),
                label: "Cline default".into(),
                description: Some(
                    "Runs the model configured in Cline (sign in with `cline`, then set the model/provider)".into(),
                ),
                reasoning_levels: vec![],
                options: Vec::new(),
            });
            list
        },
        // Cline's ACP advertises no `_session/steering` extension — steers
        // deliver at turn boundaries. Modes (plan/act) ride Cline's own
        // `modes` block, not komet's steering.
        steering_mode: SteeringMode::TurnBoundary,
        // Cline advertises no `thought_level` config option (the CLI's
        // `--thinking none|low|medium|high|xhigh` has no ACP equivalent), so
        // the ladder stays empty and the picker never invents levels.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        // A Node CLI with provider auth checks + a heavyweight boot: cold
        // sessions can stay silent longer than pi/hermes before the first
        // wire activity. Total silence past this is a wedge (a dead provider
        // auth check) — surface a visible error chip instead of Working.
        prompt_stall: Some(Duration::from_secs(60)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "The agent process is likely wedged — a stale provider auth \
             check in Cline's own config (~/.cline) or a hung model call. Try \
             running `cline --acp` once in a terminal to see the raw error.",
        // No HTTP sidecar: subagent transcripts (if any) ride `session/update`
        // on the ACP wire, like grok/hermes/pi.
        http_sidecar: false,
    }
}

fn qoder_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".qoder").join("bin").join("qoder"));
        dirs.push(home.join(".local").join("bin").join("qoder"));
        dirs.push(home.join(".npm-global").join("bin").join("qoder"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/qoder"));
    dirs.push(PathBuf::from("/usr/local/bin/qoder"));
    dirs
}

fn qoder_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Qoder,
        display_name: "Qoder",
        executable: "qoder",
        env_override: "QODER_EXECUTABLE",
        // Qoder CLI implements ACP natively: `qoder --acp` speaks the
        // protocol over stdio. Auth is the CLI's own login (shared with the
        // TUI) or QODER_PERSONAL_ACCESS_TOKEN in the environment.
        args: &["--acp"],
        // The CLI is the ACP server (`npm install -g @qoder-ai/qodercli`
        // installs the same binary) — no adapter to prewarm or pin.
        npm_package: None,
        extra_paths: qoder_install_paths,
        cli_executable: "qoder",
        cli_extra_paths: qoder_install_paths,
        install_hint: "qoder (searched PATH, the login shell's PATH, ~/.qoder/bin, \
             ~/.local/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and \
             fnm/nvm/volta/pnpm/bun install dirs; install with \
             `curl -fsSL https://qoder.com/install | bash` or \
             `npm install -g @qoder-ai/qodercli`, then run `qoder login` (or set \
             QODER_PERSONAL_ACCESS_TOKEN); set QODER_EXECUTABLE to override)",
        // Qoder's ACP session/new does not document a model config option;
        // the picker shows the pass-through entry and Qoder keeps the model
        // configured in its own CLI. A discovered catalog wins when present.
        models: || {
            vec![Model {
                id: "default".into(),
                label: "Qoder default".into(),
                description: Some("Runs the model configured in Qoder (`qoder` settings)".into()),
                reasoning_levels: Vec::new(),
                options: Vec::new(),
            }]
        },
        // No `_session/steering` extension in Qoder's ACP surface: steers
        // deliver at turn boundaries. Default/bypass-permissions modes ride
        // the ACP session modes, not komet's steering.
        steering_mode: SteeringMode::TurnBoundary,
        // Qoder's ACP surface exposes no `thought_level` config option today.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        // A native CLI with a login check before the ACP handshake; total
        // silence past this is a wedge (expired token, hung update check).
        prompt_stall: Some(Duration::from_secs(45)),
        // OFF for Qoder: its ACP wire goes legitimately silent while the CLI
        // runs a tool loop (no `session/update` until the loop yields), so a
        // blanket silence window synthesized Done minutes before the CLI
        // finished (2026-10-30: closed at 2.5 min, Qoder still working at
        // 12 min). The real `session/prompt` response settles the turn; the
        // engine's turn-quiesce watchdog stays as the missing-Done backstop.
        quiet_settle: None,
        stall_hint: "Check Qoder CLI authentication with `qoder login` (or set \
             QODER_PERSONAL_ACCESS_TOKEN), then run `qoder --acp` once in a \
             terminal to see the raw error.",
        http_sidecar: false,
    }
}

fn opencode_install_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".opencode").join("bin").join("opencode"));
        dirs.push(home.join(".local").join("bin").join("opencode"));
        dirs.push(home.join(".npm-global").join("bin").join("opencode"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin/opencode"));
    dirs.push(PathBuf::from("/usr/local/bin/opencode"));
    dirs
}

fn opencode_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        id: HarnessId::Opencode,
        display_name: "OpenCode",
        executable: "opencode",
        env_override: "OPENCODE_EXECUTABLE",
        args: &["acp"],
        // The opencode-ai npm package ships a NATIVE platform binary (its
        // `bin` entry is `opencode.exe` swapped in by postinstall), so the
        // managed `node <entry>` adapter path can't launch it — the CLI
        // itself is the ACP server, installed like grok/hermes.
        npm_package: None,
        extra_paths: opencode_install_paths,
        cli_executable: "opencode",
        cli_extra_paths: opencode_install_paths,
        install_hint: "opencode (searched PATH, the login shell's PATH, ~/.opencode/bin, \
             ~/.local/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and \
             fnm/nvm/volta/pnpm/bun install dirs; install with \
             `curl -fsSL https://opencode.ai/install | bash` or \
             `npm install -g opencode-ai`, then `opencode auth login`; set \
             OPENCODE_EXECUTABLE to override)",
        // opencode routes models through its provider config (`opencode auth
        // login` + opencode.json); the always-advertised OpenCode Zen frees
        // anchor the static fallback. Ids the agent doesn't advertise are
        // skipped by the config-option set (verified: the `model` config
        // option lists every configured provider, no auth needed to probe).
        models: || {
            vec![
                Model {
                    id: "opencode/big-pickle".into(),
                    label: "Big Pickle".into(),
                    description: Some("OpenCode Zen's flagship coding model".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
                Model {
                    id: "opencode/deepseek-v4-flash-free".into(),
                    label: "DeepSeek V4 Flash (free)".into(),
                    description: Some("Free tier on OpenCode Zen".into()),
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                },
            ]
        },
        // No `_session/steering` extension (1.18.18): turn boundaries.
        steering_mode: SteeringMode::TurnBoundary,
        // Effort rides opencode's model VARIANTS: when the session's current
        // model has variants, the session advertises an `effort` config option
        // (category thought_level). Variant-less models (the Zen frees today)
        // advertise no option and the run-start set skips. The harness ladder
        // stays empty so the picker does not invent Low/Medium/High for those
        // models — leftover reasoning is ignored, not forwarded as a rejected
        // set_config_option.
        reasoning_levels: &[],
        prompt_transform: identity_transform,
        effort_values: default_effort_values,
        ladder_extras: &[],
        prompt_complete_extension: false,
        // A failing model provider is INVISIBLE on this wire: opencode
        // retries the provider stream forever without failing the
        // session/prompt RPC, and neither session/update nor the /event bus
        // carries the error (verified live, 1.18.18, unreachable provider —
        // only ~/.local/share/opencode/log records the AI_APICallError
        // retry loop). Fast provider rejections (e.g. a Zen model without a
        // subscription) DO fail the RPC and surface as an error chip; total
        // silence past the bound means the retry loop, so the watchdog is
        // the only way the user ever learns.
        prompt_stall: Some(Duration::from_secs(60)),
        quiet_settle: Some(Duration::from_secs(120)),
        stall_hint: "The model provider is likely unreachable or rejecting \
             requests — opencode retries these silently and never reports the \
             failure. Check the model/provider setup (`opencode auth list`, \
             opencode.json) or the opencode log \
             (~/.local/share/opencode/log).",
        http_sidecar: true,
    }
}

/// Background-install managed npm adapters for agents whose CLI is present
/// on this device, so a first chat never pays (or trips over) an npm run.
/// Skips agents whose adapter is already resolvable; failures are logged and
/// retried on the next daemon start or blocking launch. A no-op outside a
/// tokio runtime.
pub fn prewarm_managed_adapters() {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    for spec in [grok_spec(), pi_spec()] {
        let Some(pkg) = spec.npm_package else {
            continue;
        };
        let pin = crate::adapter_install::NpmPin::parse(pkg);
        if find_on_paths(spec.executable, (spec.extra_paths)()).is_some()
            || crate::adapter_install::installed_entry(&pin, spec.executable).is_some()
            || find_on_paths(spec.cli_executable, (spec.cli_extra_paths)()).is_none()
            || crate::adapter_install::find_npm().is_none()
        {
            continue;
        }
        let (bin_name, display_name) = (spec.executable, spec.display_name);
        handle.spawn(async move {
            match crate::adapter_install::ensure_installed(pin, bin_name, display_name).await {
                Ok(entry) => tracing::info!(
                    target: "komet_harness::adapter_install",
                    adapter = %entry.display(),
                    "prewarmed {display_name} ACP adapter"
                ),
                Err(e) => tracing::warn!(
                    target: "komet_harness::adapter_install",
                    "prewarm of the {display_name} ACP adapter failed: {e}"
                ),
            }
        });
    }
}

/// A resolved launch: a concrete program, or a managed npm adapter that may
/// still need installing (see [`AcpHarness::resolve_program`]).
enum Launch {
    Program(PathBuf, Vec<String>),
    Managed {
        pin: crate::adapter_install::NpmPin,
        bin_name: &'static str,
        args: Vec<String>,
    },
}

/// One cached model probe: the list, when it was taken, and the buster it
/// was taken under. A CLI-side change must invalidate — never serve a list
/// taken under a different world.
struct ModelCacheEntry {
    buster: String,
    at: std::time::Instant,
    models: Vec<Model>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct CustomAgentManifest {
    agents: Vec<komet_proto::CustomAcpAgent>,
}

fn no_models() -> Vec<Model> {
    Vec::new()
}

fn custom_acp_default_models() -> Vec<Model> {
    vec![Model {
        id: "default".into(),
        label: "Default".into(),
        description: Some("Runs the model configured in this ACP agent".into()),
        reasoning_levels: Vec::new(),
        options: Vec::new(),
    }]
}

fn custom_acp_agents_path() -> PathBuf {
    let data_dir = std::env::var_os("KOMET_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::platform::home_dir().map(|home| home.join(".komet")))
        .unwrap_or_else(std::env::temp_dir);
    data_dir.join("custom-acp-agents.json")
}

fn read_custom_acp_agents(path: &Path) -> Result<Vec<komet_proto::CustomAcpAgent>, HarnessError> {
    let bytes = std::fs::read(path).map_err(HarnessError::Io)?;
    serde_json::from_slice::<CustomAgentManifest>(&bytes)
        .map(|manifest| manifest.agents)
        .map_err(|error| HarnessError::Protocol(format!("custom ACP manifest is invalid: {error}")))
}

/// How long a model probe stays fresh without a buster change.
const MODEL_CACHE_TTL: Duration = Duration::from_secs(300);

/// The ACP harness. Construct with [`AcpHarness::grok`]; tests point it at a
/// fake agent with [`AcpHarness::with_executable`].
pub struct AcpHarness {
    spec: AcpAgentSpec,
    executable: Option<PathBuf>,
    /// Arguments for a configured ACP command; `None` keeps the built-in
    /// per-agent argv from the static spec.
    custom_args: Option<Vec<String>>,
    /// A generic Custom ACP router reads its profiles from this Komet-owned
    /// file and encodes the profile id into the model id.
    custom_agents_path: Option<PathBuf>,
    /// Override of the agent's on-disk sessions root (grok's
    /// `~/.grok/sessions`), where subagent transcripts are tailed from.
    sessions_root: Option<PathBuf>,
    /// Grace between `session/cancel` and SIGTERM.
    interrupt_grace: Duration,
    /// Grace between SIGTERM and SIGKILL.
    kill_grace: Duration,
    /// Bound on the initialize → session handshake; a hang past it errors the
    /// run instead of spinning "Working" forever.
    handshake_timeout: Duration,
    /// Bound on the initialize → session/new probe used to populate the model
    /// picker. OpenCode shares this with its real startup budget because both
    /// paths wait for the same plugin-heavy boot.
    model_discovery_timeout: Duration,
    /// Discovery result cache, keyed by the probe cwd. Each entry carries the
    /// buster (newest mtime of the command/skill dirs) it was discovered
    /// under, so a CLI-side change re-probes instead of serving the old list.
    commands: tokio::sync::Mutex<std::collections::HashMap<String, (u128, Vec<SlashCommand>)>>,
    /// Model discovery cache: a successful, non-empty probe is reused while
    /// fresh AND the buster still matches, so a CLI-side change (Cline
    /// model/account switch) invalidates the list instead of serving it for
    /// the process lifetime. Disk-cached copies should key on the same
    /// buster (see [`cline_cache_buster`]).
    models_cache: tokio::sync::Mutex<Option<ModelCacheEntry>>,
    /// Coalesce concurrent picker/title probes. Starting several OpenCode
    /// processes at once makes cold plugin loading slower and wastes memory.
    models_probe: tokio::sync::Mutex<()>,
    /// Read the agent CLI's on-disk config during discovery/setup (Cline
    /// `providers.json`: real provider + model). Pointed at a fake via
    /// [`AcpHarness::with_executable`] this is off: fixtures must stay
    /// deterministic no matter what lives in `~`.
    cli_sync: bool,
    /// Override of Cline's on-disk data dir (`~/.cline/data`) for tests.
    cline_data_dir: Option<PathBuf>,
}

struct SpawnAgentOptions<'a> {
    cwd: Option<&'a str>,
    block_on_install: bool,
    sidecar_port: Option<u16>,
    extra_args: &'a [String],
    opencode_config_overlay: Option<&'a std::path::Path>,
    enabled_mcp_names: &'a [String],
    sandbox: Option<SandboxLevel>,
    extra_env: &'a [(String, String)],
}

impl AcpHarness {
    /// Devin's native ACP server (`devin acp`).
    pub fn devin() -> Self {
        Self::with_spec(devin_spec())
    }

    /// GitHub Copilot CLI's official ACP server (`copilot --acp`).
    pub fn copilot() -> Self {
        Self::with_spec(copilot_spec())
    }

    fn with_spec(spec: AcpAgentSpec) -> Self {
        Self {
            spec,
            executable: None,
            custom_args: None,
            custom_agents_path: None,
            sessions_root: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            // Generous: the handshake is local work for every agent
            // (session/load replays from disk), so a hang past this is a
            // wedged agent, not a slow one.
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            model_discovery_timeout: DEFAULT_MODEL_DISCOVERY_TIMEOUT,
            commands: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            models_cache: tokio::sync::Mutex::new(None),
            models_probe: tokio::sync::Mutex::new(()),
            cli_sync: true,
            cline_data_dir: None,
        }
    }

    /// Komet's dynamic ACP profile router. The profile manifest is owned by
    /// Komet and is never translated into another CLI's config directory.
    pub fn custom_agents() -> Self {
        let mut spec = hermes_spec();
        spec.id = HarnessId::CustomAcp;
        spec.display_name = "Custom ACP";
        spec.executable = "";
        spec.env_override = "";
        spec.args = &[];
        spec.install_hint = "add a custom ACP command in Settings → Providers";
        spec.models = no_models;
        let mut harness = Self::with_spec(spec);
        harness.custom_agents_path = Some(custom_acp_agents_path());
        harness
    }

    /// Probe an unsaved custom agent before it is added to Komet's manifest.
    pub async fn check_custom_agent(
        agent: &komet_proto::CustomAcpAgent,
    ) -> Result<Vec<Model>, HarnessError> {
        Self::from_custom_agent(agent).models().await
    }

    fn from_custom_agent(agent: &komet_proto::CustomAcpAgent) -> Self {
        let mut harness = Self::custom_agents();
        harness.custom_agents_path = None;
        harness.executable = Some(PathBuf::from(&agent.command));
        harness.custom_args = Some(agent.args.clone());
        harness.cli_sync = false;
        harness
    }

    /// Grok Build (`grok agent stdio`) — xAI's native ACP agent.
    pub fn grok() -> Self {
        Self::with_spec(grok_spec())
    }

    /// Hermes Agent (`hermes acp`) — Nous Research's native ACP server.
    pub fn hermes() -> Self {
        Self::with_spec(hermes_spec())
    }

    /// The pi coding agent over ACP — the community `pi-acp` adapter wrapping
    /// pi's RPC mode.
    pub fn pi() -> Self {
        Self::with_spec(pi_spec())
    }

    /// opencode (`opencode acp`) — SST's native ACP agent.
    pub fn opencode() -> Self {
        let startup_timeout = opencode_startup_timeout();
        let mut harness = Self::with_spec(opencode_spec());
        harness.handshake_timeout = startup_timeout;
        harness.model_discovery_timeout = startup_timeout;
        harness
    }

    /// Cline (`cline --acp`) — the autonomous coding agent CLI over ACP.
    /// Handshake and model discovery share the Cline startup budget: the
    /// catalog fetch inside `session/new` is the slow part of both paths.
    pub fn cline() -> Self {
        let startup_timeout = cline_startup_timeout();
        let mut harness = Self::with_spec(cline_spec());
        harness.handshake_timeout = startup_timeout;
        harness.model_discovery_timeout = startup_timeout;
        harness
    }

    /// Qoder CLI (`qoder --acp`) — Alibaba's native ACP agent.
    pub fn qoder() -> Self {
        Self::with_spec(qoder_spec())
    }

    /// Use a fixed agent binary instead of PATH/known-location resolution.
    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        // A fake stands in for the CLI: its on-disk config (another
        // installed CLI's, or nothing) must not leak into discovery.
        self.cli_sync = false;
        self
    }

    /// Test seam: tail subagent transcripts from this sessions root instead
    /// of the agent's real one (`~/.grok/sessions`).
    #[doc(hidden)]
    pub fn with_sessions_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.sessions_root = Some(root.into());
        self
    }

    /// Test seam: read Cline's on-disk data dir from here instead of
    /// `KOMET_CLINE_DATA_DIR` / `~/.cline/data`.
    #[doc(hidden)]
    pub fn with_cline_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cline_data_dir = Some(dir.into());
        self
    }

    /// Tune the interrupt→SIGTERM→SIGKILL escalation timing.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    /// Tune the handshake bound (tests shrink it; default 120s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Tune the model-probe bound (tests shrink it; OpenCode defaults to the
    /// same five-minute, environment-overridable budget as its real startup).
    #[doc(hidden)]
    pub fn with_model_discovery_timeout(mut self, timeout: Duration) -> Self {
        self.model_discovery_timeout = timeout;
        self
    }

    /// Test seam: the program `run` would spawn (the adapter binary, or —
    /// for a managed npm adapter — its installed entry, else npm as the
    /// installer that would run first).
    #[doc(hidden)]
    pub fn launch_program(&self) -> Result<PathBuf, HarnessError> {
        match self.resolve_launch()? {
            Launch::Program(program, _) => Ok(program),
            Launch::Managed { pin, bin_name, .. } => {
                match crate::adapter_install::installed_entry(&pin, bin_name) {
                    Some(entry) => Ok(entry),
                    None => crate::adapter_install::find_npm()
                        .ok_or_else(|| HarnessError::NotInstalled(self.spec.install_hint.into())),
                }
            }
        }
    }

    /// Resolve what to spawn: an explicit/installed adapter binary, or the
    /// managed install of the spec's pinned npm package. `NotInstalled` only
    /// when neither the binary nor the machinery to install it (npm) exists.
    fn resolve_launch(&self) -> Result<Launch, HarnessError> {
        let spec_args: Vec<String> = self
            .custom_args
            .clone()
            .unwrap_or_else(|| self.spec.args.iter().map(|a| a.to_string()).collect());
        if let Some(p) = &self.executable {
            return Ok(Launch::Program(p.clone(), spec_args));
        }
        if let Some(p) = std::env::var_os(self.spec.env_override)
            && !p.is_empty()
        {
            return Ok(Launch::Program(PathBuf::from(p), spec_args));
        }
        if let Some(found) = find_on_paths(self.spec.executable, (self.spec.extra_paths)()) {
            return Ok(Launch::Program(found, spec_args));
        }
        if let Some(pkg) = self.spec.npm_package {
            let pin = crate::adapter_install::NpmPin::parse(pkg);
            if crate::adapter_install::installed_entry(&pin, self.spec.executable).is_some()
                || crate::adapter_install::find_npm().is_some()
            {
                return Ok(Launch::Managed {
                    pin,
                    bin_name: self.spec.executable,
                    args: spec_args,
                });
            }
        }
        Err(HarnessError::NotInstalled(self.spec.install_hint.into()))
    }

    /// Resolve to a concrete (program, args), running the managed install if
    /// it hasn't completed yet. `block_on_install: false` (discovery paths)
    /// never waits on npm: it kicks the install in the background and errors
    /// out, so a picker open falls back to the static catalog instead of
    /// stalling for however long a 500MB dependency tree takes to land.
    async fn resolve_program(
        &self,
        block_on_install: bool,
    ) -> Result<(PathBuf, Vec<String>), HarnessError> {
        match self.resolve_launch()? {
            Launch::Program(program, args) => Ok((program, args)),
            Launch::Managed {
                pin,
                bin_name,
                args,
            } => {
                let entry = match crate::adapter_install::installed_entry(&pin, bin_name) {
                    Some(entry) => entry,
                    None if block_on_install => {
                        crate::adapter_install::ensure_installed(
                            pin,
                            bin_name,
                            self.spec.display_name,
                        )
                        .await?
                    }
                    None => {
                        let display_name = self.spec.display_name;
                        tokio::spawn(async move {
                            if let Err(e) = crate::adapter_install::ensure_installed(
                                pin,
                                bin_name,
                                display_name,
                            )
                            .await
                            {
                                tracing::warn!(
                                    target: "komet_harness::adapter_install",
                                    "background adapter install failed: {e}"
                                );
                            }
                        });
                        return Err(HarnessError::Protocol(format!(
                            "{} adapter is installing in the background",
                            self.spec.display_name
                        )));
                    }
                };
                let (program, mut node_args) = crate::adapter_install::launch_for_entry(&entry)?;
                node_args.extend(args);
                Ok((program, node_args))
            }
        }
    }

    async fn spawn_agent(
        &self,
        options: SpawnAgentOptions<'_>,
    ) -> Result<(Child, crate::StderrTail, Option<tempfile::TempDir>), HarnessError> {
        let SpawnAgentOptions {
            cwd,
            block_on_install,
            sidecar_port,
            extra_args,
            opencode_config_overlay,
            enabled_mcp_names,
            sandbox,
            extra_env,
        } = options;
        let copilot_home = if self.spec.id == HarnessId::Copilot {
            copilot_home_without_native_mcp().map_err(HarnessError::Io)?
        } else {
            None
        };
        let (exe, mut args) = self.resolve_program(block_on_install).await?;
        if self.spec.id == HarnessId::Grok
            && let Some(level) = sandbox
        {
            args = grok_args_for_sandbox(level);
        }
        let mut cmd = Command::new(&exe);
        cmd.no_console();
        cmd.args(args);
        cmd.args(extra_args);
        if self.spec.id == HarnessId::Copilot {
            cmd.env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN")
                .env_remove("GH_ENTERPRISE_TOKEN");
        }
        cmd.envs(extra_env.iter().map(|(key, value)| (key, value)));
        if let Some(home) = &copilot_home {
            cmd.env("COPILOT_HOME", home.path());
        }
        if let Some(port) = sidecar_port {
            cmd.env("PORT", port.to_string());
            cmd.env("OPENCODE_PORT", port.to_string());
        }
        crate::compose_child_path(&mut cmd, &exe);
        if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
            cmd.current_dir(cwd);
        }
        if let Some(overlay) = opencode_config_overlay {
            // Use OPENCODE_CONFIG_CONTENT for final-precedence runtime mechanism
            // to prevent project opencode.json settings from weakening generated permissions
            if let Ok(content) = std::fs::read_to_string(overlay) {
                cmd.env("OPENCODE_CONFIG_CONTENT", content);
            } else {
                // Fallback to file path if content read fails
                cmd.env("OPENCODE_CONFIG", overlay);
            }
        } else if matches!(self.spec.id, HarnessId::Opencode | HarnessId::Devin) {
            let cwd = match cwd {
                Some(cwd) => PathBuf::from(cwd),
                None => std::env::current_dir().map_err(HarnessError::Io)?,
            };
            let enabled: BTreeSet<String> = enabled_mcp_names.iter().cloned().collect();
            let overlay_enabled = opencode_overlay_enabled_mcp();
            let (disabled, reenabled) = opencode_native_mcp_names(
                &cwd.to_string_lossy(),
                extra_env,
                &enabled,
                &overlay_enabled,
            )?;
            if let Some(content) =
                opencode_perms::opencode_mcp_toggle_document(&disabled, &reenabled)
            {
                cmd.env("OPENCODE_CONFIG_CONTENT", content);
            }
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
        let stderr_tail = crate::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "komet_harness::acp", "stderr: {line}");
                    tail.push(&line);
                }
            });
        }
        Ok((child, stderr_tail, copilot_home))
    }

    /// Short-lived discovery run for [`Harness::commands`]: initialize, scan
    /// the response, then try one unauthenticated `session/new` and wait
    /// briefly for `available_commands_update`. Best-effort — an agent that
    /// refuses sessions before login still surfaces whatever the handshake
    /// advertised.
    async fn discover_commands(&self, cwd: &Path) -> Result<Vec<SlashCommand>, HarnessError> {
        let (mut child, _stderr, _copilot_home_dir) = self
            .spawn_agent(SpawnAgentOptions {
                cwd: None,
                block_on_install: false,
                sidecar_port: None,
                extra_args: &[],
                opencode_config_overlay: None,
                enabled_mcp_names: &[],
                sandbox: None,
                extra_env: &[],
            })
            .await?;
        let (client, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::new(stdin, stdout),
            _ => {
                shutdown_child(&mut child, self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let discovery = async {
            let init = client
                .request("initialize", initialize_params(self.spec.id))
                .await?;
            let mut commands = scan_available_commands(&init);
            if commands.is_empty() {
                let cwd = cwd.to_string_lossy();
                let session = client
                    .request(
                        "session/new",
                        build_acp_session_params(
                            &cwd,
                            None,
                            vec![],
                            self.spec.id,
                            &crate::ext::load_overlay(),
                        ),
                    )
                    .await;
                if session.is_ok() {
                    // The update usually arrives within milliseconds of the
                    // session response; 2s bounds a quiet agent.
                    let deadline = tokio::time::sleep(Duration::from_secs(2));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            inc = incoming.recv() => match inc {
                                Some(Incoming::Notification { method, params })
                                    if method == "session/update" =>
                                {
                                    let update = params.get("update").cloned().unwrap_or(Value::Null);
                                    if update.get("sessionUpdate").and_then(Value::as_str)
                                        == Some("available_commands_update")
                                    {
                                        commands = parse_commands(update.get("availableCommands"));
                                        break;
                                    }
                                }
                                Some(Incoming::Request { id, .. }) => {
                                    client.respond_error(&id, -32601, "unsupported during discovery");
                                }
                                Some(_) => {}
                                None => break,
                            },
                            _ = &mut deadline => break,
                        }
                    }
                }
            }
            // An empty live response is meaningful: this CLI currently
            // advertises no prompt commands.  Do not append the curated TUI
            // catalog here; doing so made the composer show commands that the
            // current agent could not execute (issue #27).  The caller keeps
            // the static list only for a genuine probe failure below.
            Ok::<Vec<SlashCommand>, HarnessError>(commands)
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("command discovery timed out".into())),
        }
    }

    /// One short-lived probe for the agent's real model list: initialize →
    /// `session/new`, then read the response's first-class `models`
    /// (SessionModelState) with the `model` config option as fallback. The
    /// wire is the source of truth — the spec's static catalog only enriches
    /// matching entries and names the pick when the agent advertises nothing.
    async fn discover_models(&self) -> Result<Vec<Model>, HarnessError> {
        let (mut child, stderr_tail, _copilot_home_dir) = self
            .spawn_agent(SpawnAgentOptions {
                cwd: None,
                block_on_install: false,
                sidecar_port: None,
                extra_args: &[],
                opencode_config_overlay: None,
                enabled_mcp_names: &[],
                sandbox: None,
                extra_env: &[],
            })
            .await?;
        let (client, _incoming) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => RpcClient::new(stdin, stdout),
            _ => {
                shutdown_child(&mut child, self.kill_grace).await;
                return Err(HarnessError::Protocol("agent child has no stdio".into()));
            }
        };
        let discovery = async {
            client
                .request("initialize", initialize_params(self.spec.id))
                .await?;
            let cwd = crate::platform::home_dir()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".into());
            let session = client
                .request(
                    "session/new",
                    build_acp_session_params(
                        &cwd,
                        None,
                        vec![],
                        self.spec.id,
                        &crate::ext::load_overlay(),
                    ),
                )
                .await?;
            let mut models = models_from_session(&session, &(self.spec.models)());
            if models.is_empty()
                && self.spec.id == HarnessId::CustomAcp
                && self.custom_agents_path.is_none()
            {
                models = custom_acp_default_models();
            }
            // Sync with the real CLI: the wire list omits the CLI's own
            // model ids (`cline-free/*`) and defaults to its own choice,
            // so the picker would never show the CLI's actual setup — and
            // a saved CLI model id would match nothing at send time.
            // Every configured provider's model is injected when missing
            // (last-used first), labelled with its provider; free-tier
            // models float to the top, labelled as such.
            if self.spec.id == HarnessId::Cline && self.cli_sync {
                // Drop obsolete fake test models
                models.retain(|m| {
                    m.id != "deepseek/deepseek-v4.1-flash" && m.id != "stealth/space-bunny-alpha"
                });

                // Inject configured CLI models first (last-used first) from providers.json:
                for (provider, model) in cline_cli_models_in(self.cline_data_dir.as_ref()) {
                    let Some(model) = model else {
                        continue;
                    };
                    if models.iter().any(|m| m.id == model) {
                        continue;
                    }
                    let short = model.rsplit('/').next().unwrap_or(&model).to_owned();
                    let label = if cline_is_free_model(&model) {
                        format!("{short} (free)")
                    } else {
                        format!("{short} ({provider})")
                    };
                    models.insert(
                        0,
                        komet_proto::Model {
                            id: model,
                            label,
                            description: Some(format!(
                                "Model configured in Cline CLI for {provider}"
                            )),
                            reasoning_levels: Vec::new(),
                            options: Vec::new(),
                        },
                    );
                }

                // Inject official Cline free-tier models next if missing.
                for builtin in cline_builtin_free_models().into_iter().rev() {
                    if !models.iter().any(|m| m.id == builtin.id) {
                        models.insert(0, builtin);
                    }
                }
                for model in &mut models {
                    if cline_is_free_model(&model.id) && !model.label.contains("(free)") {
                        model.label = format!("{} (free)", model.label);
                    }
                }
                // Stable: free-tier first, wire order preserved within tiers.
                let mut free: Vec<komet_proto::Model> = Vec::new();
                let mut rest: Vec<komet_proto::Model> = Vec::new();
                for model in models.drain(..) {
                    if cline_is_free_model(&model.id) {
                        free.push(model);
                    } else {
                        rest.push(model);
                    }
                }
                models = free.into_iter().chain(rest).collect();
            }
            // Prompt-convention modes (Claude Ultrathink) extend any real
            // ladder — never an effort-less model's empty one.
            for model in &mut models {
                if !model.reasoning_levels.is_empty() {
                    for extra in self.spec.ladder_extras {
                        if !model.reasoning_levels.contains(extra) {
                            model.reasoning_levels.push(*extra);
                        }
                    }
                }
            }
            Ok::<Vec<Model>, HarnessError>(models)
        };
        let result = tokio::time::timeout(self.model_discovery_timeout, discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => {
                let mut error = format!(
                    "{} model discovery did not complete within {}s",
                    self.spec.display_name,
                    self.model_discovery_timeout.as_secs()
                );
                if let Some(stderr) = stderr_tail.snapshot() {
                    error.push_str("; stderr: ");
                    error.push_str(&stderr);
                }
                Err(HarnessError::Protocol(error))
            }
        }
    }
}

/// Map an advertised `thought_level` value id onto komet's ladder.
fn reasoning_from_value(value: &str) -> Option<ReasoningLevel> {
    match norm_id(value).as_str() {
        "minimal" => Some(ReasoningLevel::Minimal),
        "low" => Some(ReasoningLevel::Low),
        "medium" => Some(ReasoningLevel::Medium),
        "high" => Some(ReasoningLevel::High),
        "xhigh" => Some(ReasoningLevel::XHigh),
        "max" => Some(ReasoningLevel::Max),
        "ultra" => Some(ReasoningLevel::Ultra),
        "ultracode" => Some(ReasoningLevel::Ultracode),
        "ultrathink" => Some(ReasoningLevel::Ultrathink),
        _ => None,
    }
}

/// Derive the model list a `session/new` response advertises. The `model`
/// config option's choices come FIRST, the legacy first-class `models` state
/// is only a fallback: the org adapters enumerate one `availableModels` entry
/// per model × effort combination on that deprecated surface (Zed dropped it
/// entirely), while their `configOptions` carry base model ids with effort as
/// a separate `thought_level` option. `[1m]`-suffixed long-context variants
/// collapse into the base model's Context Window trait, matching the static
/// catalogs. Traits come off the wire too — every select/boolean config
/// option outside mode / the option named `model` / thought_level becomes a
/// `ModelOption`. Sibling `category=model` selects (Cline's `provider`) are
/// auth-routing traits, not models. Unmatched models keep fast mode etc.;
/// the catalog only enriches matched ids with label/description/per-model
/// ladders.
fn models_from_session(session_response: &Value, catalog: &[Model]) -> Vec<Model> {
    let config_options = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default();

    let ladder: Vec<ReasoningLevel> = config_options
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("thought_level"))
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .map(|opts| {
            opts.iter()
                .filter_map(|o| o.get("value").and_then(Value::as_str))
                .filter_map(reasoning_from_value)
                .collect()
        })
        .unwrap_or_default();
    let wire_options: Vec<ModelOption> = config_options
        .iter()
        .filter_map(trait_from_config_option)
        .collect();

    let exact = |id: &str| catalog.iter().find(|m| norm_id(&m.id) == norm_id(id));
    // Family-alias catalog row: the claude adapter advertises bare aliases
    // (`opus`, `sonnet`, `haiku`) meaning "the current generation" — match
    // them to the first (flagship-ordered) catalog row of that family so
    // the picker shows the curated label/ladder ("Opus 5") instead of the
    // terse alias. Alphabetic-only ids ONLY: versioned ids
    // (`gpt-5.2-codex`) must never fuzzy-match a foreign row.
    let alias = |id: &str| {
        let norm = norm_id(id);
        (!norm.is_empty() && norm.chars().all(|c| c.is_ascii_alphabetic()))
            .then(|| catalog.iter().find(|m| norm_id(&m.id).contains(&norm)))
            .flatten()
    };
    let build = |id: &str,
                 name: Option<&str>,
                 description: Option<&str>,
                 options: Vec<ModelOption>|
     -> Model {
        let exact = exact(id);
        let aliased = if exact.is_none() { alias(id) } else { None };
        let known = exact.or(aliased);
        // The wire name wins for real ids; an ALIAS row's terse wire name
        // ("Opus") loses to the curated family label/description.
        Model {
            id: id.to_owned(),
            label: aliased
                .map(|m| m.label.clone())
                .or_else(|| name.map(str::to_owned))
                .or_else(|| known.map(|m| m.label.clone()))
                .unwrap_or_else(|| id.to_owned()),
            description: aliased
                .and_then(|m| m.description.clone())
                .or_else(|| description.map(str::to_owned))
                .or_else(|| known.and_then(|m| m.description.clone())),
            reasoning_levels: match known.filter(|m| !m.reasoning_levels.is_empty()) {
                Some(m) => m.reasoning_levels.clone(),
                None => ladder.clone(),
            },
            options,
        }
    };

    let model_select: Vec<&Value> = config_options
        .iter()
        // Prefer the option actually named `model`: Cline advertises a
        // `provider` select (cline / cline-pass / openai-codex) with the same
        // `model` category ahead of the real `model` select, and taking the
        // first category match would have offered the auth providers as the
        // model list. `models.availableModels` (used below when there is no
        // select) carries the same rows.
        .find(|o| {
            o.get("id").and_then(Value::as_str) == Some("model")
                && o.get("category").and_then(Value::as_str) == Some("model")
        })
        .or_else(|| {
            config_options
                .iter()
                .find(|o| o.get("category").and_then(Value::as_str) == Some("model"))
        })
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .map(|opts| opts.iter().collect())
        .unwrap_or_default();
    if !model_select.is_empty() {
        let raw_ids: Vec<&str> = model_select
            .iter()
            .filter_map(|o| o.get("value").and_then(Value::as_str))
            .collect();
        // `default` is an ALIAS row (Claude Code's "Default (recommended)"),
        // duplicating whichever real model the CLI resolves it to — dropped
        // whenever a real row exists (it read as clutter in the picker, user
        // request). Send-side, a chat that saved `default` still matches the
        // advertised value exactly.
        let has_real = raw_ids.iter().any(|id| norm_id(id) != "default");
        return model_select
            .iter()
            .filter_map(|o| {
                let id = o.get("value").and_then(Value::as_str)?;
                if has_real && norm_id(id) == "default" {
                    return None;
                }
                let name = o.get("name").and_then(Value::as_str);
                let description = o.get("description").and_then(Value::as_str);
                let mut options = wire_options.clone();
                if let Some(base) = strip_context_hint(id) {
                    // A 1M variant with its bare base advertised too folds
                    // into THAT row's Context Window trait (added below).
                    if raw_ids.contains(&base) {
                        return None;
                    }
                    // Orphan 1M variant (`opus[1m]` with no bare `opus` —
                    // the CLI pins the 1M window): present it AS the base
                    // model with the trait defaulting to 1M, instead of a
                    // one-off "Opus (1M context)" row (user request). The
                    // send path recomposes the advertised id via
                    // `pick_model_value`'s compose/family fallback.
                    let mut window = crate::claude::catalog::context_window();
                    window.default_choice = "1m".into();
                    options.push(window);
                    return Some(build(
                        base,
                        name.map(strip_trailing_parenthetical)
                            .filter(|n| !n.is_empty()),
                        description,
                        options,
                    ));
                }
                if raw_ids
                    .iter()
                    .any(|raw| strip_context_hint(raw) == Some(id))
                {
                    options.push(crate::claude::catalog::context_window());
                }
                Some(build(id, name, description, options))
            })
            .collect();
    }

    // Legacy fallback for agents predating session config options. The
    // catalog's own option sets apply here — nothing arrives on the wire.
    session_response
        .get("models")
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?;
            Some(build(
                id,
                m.get("name").and_then(Value::as_str),
                m.get("description").and_then(Value::as_str),
                exact(id).map(|k| k.options.clone()).unwrap_or_default(),
            ))
        })
        .collect()
}

/// A session config option surfaced as a Traits-dropdown section. Mode is
/// komet's own (forced to the no-prompts choice), model rides the model rows,
/// and thought_level is the Reasoning ladder — everything else the agent
/// advertises (fast mode, collaboration mode, agent persona, …) passes
/// through. `currentValue` doubles as the default: it is the state the
/// session opens in. Booleans render as an off/on select, mirroring the
/// catalogs (komet never declares the boolean config capability, so adapters
/// send selects, but handle the shape defensively).
fn trait_from_config_option(option: &Value) -> Option<ModelOption> {
    let id = option.get("id").and_then(Value::as_str)?;
    let category = option.get("category").and_then(Value::as_str);
    // Mode and thought_level have dedicated pickers. The option actually
    // named `model` is the model list. Sibling category=model selects
    // (Cline's `provider`: cline / cline-pass / openai-codex) are
    // auth-routing traits — skipping every category=model option used to
    // hide them, so chats stayed on Cline Credits even when the CLI's
    // last-used provider was ClinePass.
    if matches!(category, Some("mode" | "thought_level"))
        || (category == Some("model") && id == "model")
    {
        return None;
    }
    let label = option.get("name").and_then(Value::as_str).unwrap_or(id);
    match option.get("type").and_then(Value::as_str)? {
        "select" => {
            let choices: Vec<ModelOptionChoice> = option
                .get("options")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|c| {
                    let id = c.get("value").and_then(Value::as_str)?;
                    Some(ModelOptionChoice {
                        id: id.to_owned(),
                        label: c
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(id)
                            .to_owned(),
                    })
                })
                .collect();
            let mut default_choice = option
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| choices.first().map(|c| c.id.clone()))?;
            if id == "provider"
                && let Some((last, _)) = cline_cli_config()
                && choices.iter().any(|c| c.id == last)
            {
                default_choice = last;
            }
            (choices.len() > 1).then(|| ModelOption {
                id: id.to_owned(),
                label: label.to_owned(),
                choices,
                default_choice,
            })
        }
        "boolean" => Some(ModelOption {
            id: id.to_owned(),
            label: label.to_owned(),
            choices: vec![
                ModelOptionChoice {
                    id: "off".into(),
                    label: "Off".into(),
                },
                ModelOptionChoice {
                    id: "on".into(),
                    label: "On".into(),
                },
            ],
            default_choice: if option.get("currentValue") == Some(&Value::Bool(true)) {
                "on".into()
            } else {
                "off".into()
            },
        }),
        _ => None,
    }
}

fn cmd(name: &str, description: &str, hint: Option<&str>) -> SlashCommand {
    SlashCommand {
        name: name.into(),
        description: description.into(),
        input_hint: hint.map(str::to_owned),
        source: CommandSource::Fallback,
        ..SlashCommand::default()
    }
}

/// Built-in slash commands native to each ACP agent's own CLI / adapter.
/// Discovery (`availableCommands`) overlays this list; these are the fallback
/// when the probe is empty and the names already known to the TUI.
pub(crate) fn static_commands(id: HarnessId) -> Vec<SlashCommand> {
    match id {
        HarnessId::Opencode => vec![
            cmd("compact", "Compact the conversation context", None),
            cmd("clear", "Clear session history and reset context", None),
            cmd("diff", "Show uncommitted git changes", None),
            cmd("undo", "Undo last file modification", None),
            cmd("redo", "Redo undone file modification", None),
            cmd("model", "Switch active LLM model", Some("[model_name]")),
            cmd(
                "mode",
                "Switch execution mode (plan, build, review)",
                Some("[mode]"),
            ),
            cmd("init", "Initialize project configuration", None),
            cmd("review", "Review staged or unstaged code diffs", None),
        ],
        // Grok Build TUI (docs.x.ai/build/modes-and-commands). Skip pager-only
        // dialogs (quit/help/theme/vim/copy/find/settings/mcp tabs).
        HarnessId::Grok => vec![
            cmd(
                "compact",
                "Compact conversation history to reclaim context",
                Some("[context]"),
            ),
            cmd("context", "View context usage breakdown", None),
            cmd(
                "clear",
                "Start a fresh session and clear conversation",
                None,
            ),
            cmd("new", "Start a new session (alias of /clear)", None),
            cmd("rewind", "Rewind to a previous turn", None),
            cmd("rename", "Rename the current session", Some("<title>")),
            cmd("export", "Export the conversation to a file", None),
            cmd("fork", "Branch the current session into a peer agent", None),
            cmd(
                "plan",
                "Enter plan mode with an optional goal",
                Some("[description]"),
            ),
            cmd("view-plan", "View the current plan", None),
            cmd(
                "btw",
                "Ask a side question without interrupting the turn",
                Some("<question>"),
            ),
            cmd(
                "loop",
                "Run a prompt on a recurring interval",
                Some("[interval] <prompt>"),
            ),
            cmd("remember", "Save a memory note", Some("<note>")),
            cmd("memory", "Browse and manage memories", None),
            cmd("flush", "Flush conversation memory to disk now", None),
            cmd("model", "Switch the active model", Some("<model>")),
            cmd("effort", "Set reasoning effort for the current model", None),
            cmd(
                "deep-research",
                "Run a background research workflow",
                Some("<query>"),
            ),
            cmd(
                "create-workflow",
                "Author and save a new workflow",
                Some("[description]"),
            ),
            cmd(
                "workflow",
                "Launch or control a saved workflow",
                Some("[name|pause|resume|stop]"),
            ),
            cmd("session-info", "Show session info and context usage", None),
        ],
        // Hermes ACP adapter intercepts these on the prompt line
        // (NousResearch/hermes-agent acp_adapter). Both compact and compress
        // are listed: older adapters advertise compact, current ones compress.
        HarnessId::Hermes => vec![
            cmd("compact", "Compress conversation context", None),
            cmd("compress", "Compress conversation context", None),
            cmd("context", "Show conversation context info", None),
            cmd("reset", "Clear conversation history", None),
            cmd(
                "model",
                "Show or change the current model",
                Some("[model name]"),
            ),
            cmd("tools", "List available tools with descriptions", None),
            cmd(
                "steer",
                "Inject guidance into the currently running turn",
                Some("<guidance>"),
            ),
            cmd(
                "queue",
                "Queue a prompt to run after the current turn",
                Some("<prompt>"),
            ),
            cmd("version", "Show Hermes version", None),
        ],
        // Pi coding-agent TUI (earendil-works/pi). Skip TUI-only
        // login/logout/quit/hotkeys/theme/copy.
        HarnessId::Pi => vec![
            cmd(
                "compact",
                "Manually compact context",
                Some("[instructions]"),
            ),
            cmd("model", "Switch models", None),
            cmd("new", "Start a new session", None),
            cmd("name", "Set session display name", Some("<name>")),
            cmd("session", "Show session info, tokens, and cost", None),
            cmd("tree", "Jump to any point in the session tree", None),
            cmd(
                "fork",
                "Create a new session from a previous user message",
                None,
            ),
            cmd(
                "clone",
                "Duplicate the current branch into a new session",
                None,
            ),
            cmd("export", "Export session to HTML or JSONL", Some("[file]")),
            cmd(
                "import",
                "Import and resume a session from JSONL",
                Some("<file>"),
            ),
            cmd(
                "reload",
                "Reload keybindings, extensions, skills, and prompts",
                None,
            ),
            cmd("resume", "Pick from previous sessions", None),
        ],
        _ => Vec::new(),
    }
}

#[async_trait]
impl Harness for AcpHarness {
    fn id(&self) -> HarnessId {
        self.spec.id
    }
    fn display_name(&self) -> &str {
        self.spec.display_name
    }
    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        self.spec.steering_mode
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        self.spec.reasoning_levels
    }

    /// The agent's own CLI, not the adapter: `claude` counts as installed even
    /// when `claude-agent-acp` would arrive via npx, and an npx-reachable
    /// adapter does NOT count when the CLI itself is missing. Explicit
    /// executables (tests, `*_EXECUTABLE` overrides) always count.
    fn installed(&self) -> bool {
        if let Some(path) = &self.custom_agents_path {
            return read_custom_acp_agents(path)
                .map(|agents| !agents.is_empty())
                .unwrap_or(false);
        }
        if self.executable.is_some() {
            return true;
        }
        if std::env::var_os(self.spec.env_override).is_some_and(|v| !v.is_empty()) {
            return true;
        }
        find_on_paths(self.spec.cli_executable, (self.spec.cli_extra_paths)()).is_some()
    }

    /// ACP is the source of truth: a short-lived probe reads the agent's
    /// advertised model list (cached on success). The spec's static catalog
    /// answers when the agent advertises nothing. Most legacy ACP adapters also
    /// use it when probing fails; OpenCode and Cline do not, because
    /// presenting a stale static catalog as a successful load permanently
    /// hides a slow or failed handshake from the picker — for Cline the usual
    /// cause is a missing sign-in (`session/new` rejects with
    /// "Authentication required" until `cline` has a login).
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        if let Some(path) = &self.custom_agents_path {
            let agents = read_custom_acp_agents(path)?;
            let mut result = Vec::new();
            let mut errors = Vec::new();
            for agent in agents.into_iter().filter(|agent| agent.enabled) {
                let provider = Self::from_custom_agent(&agent);
                match provider.models().await {
                    Ok(models) => {
                        for mut model in models {
                            model.id = format!("custom-acp:{}/{}", agent.id, model.id);
                            model.label = format!("{} · {}", agent.name, model.label);
                            result.push(model);
                        }
                    }
                    Err(error) => errors.push(format!("{}: {error}", agent.name)),
                }
            }
            if !result.is_empty() {
                return Ok(result);
            }
            let detail = if errors.is_empty() {
                "no enabled custom ACP agents are configured".to_owned()
            } else {
                errors.join("; ")
            };
            return Err(HarnessError::Protocol(detail));
        }
        self.resolve_launch()?;
        let buster = acp_model_cache_buster_in(self.spec.id, self.cline_data_dir.as_ref());
        {
            let guard = self.models_cache.lock().await;
            if let Some(entry) = guard.as_ref()
                && entry.buster == buster
                && entry.at.elapsed() < MODEL_CACHE_TTL
            {
                return Ok(entry.models.clone());
            }
        }
        let _probe = self.models_probe.lock().await;
        {
            let guard = self.models_cache.lock().await;
            if let Some(entry) = guard.as_ref()
                && entry.buster == buster
                && entry.at.elapsed() < MODEL_CACHE_TTL
            {
                return Ok(entry.models.clone());
            }
        }
        match self.discover_models().await {
            Ok(models) if !models.is_empty() => {
                *self.models_cache.lock().await = Some(ModelCacheEntry {
                    buster,
                    at: std::time::Instant::now(),
                    models: models.clone(),
                });
                Ok(models)
            }
            Ok(_) => Err(HarnessError::Protocol(format!(
                "{} model discovery returned no usable models — {}",
                self.spec.display_name, self.spec.install_hint
            ))),
            // Live-only: a failed handshake errors — never let a stale static
            // catalog masquerade as a successful load. The error (and the
            // agent's own wording) stays visible, and a failed probe is
            // UNCACHED so the next picker open retries.
            Err(error) => Err(error),
        }
    }

    async fn refresh_models(&self) -> Result<Vec<Model>, HarnessError> {
        if self.custom_agents_path.is_some() {
            return self.models().await;
        }
        let _probe = self.models_probe.lock().await;
        self.resolve_launch()?;
        let models = self.discover_models().await?;
        if models.is_empty() {
            return Err(HarnessError::Protocol(format!(
                "{} model discovery returned no usable models — {}",
                self.spec.display_name, self.spec.install_hint
            )));
        }
        let buster = acp_model_cache_buster_in(self.spec.id, self.cline_data_dir.as_ref());
        *self.models_cache.lock().await = Some(ModelCacheEntry {
            buster,
            at: std::time::Instant::now(),
            models: models.clone(),
        });
        Ok(models)
    }

    async fn commands(&self, cwd: Option<&Path>) -> Result<Vec<SlashCommand>, HarnessError> {
        if self.custom_agents_path.is_some() {
            return Ok(Vec::new());
        }
        let cwd = crate::discovery_cwd(cwd);
        let key = cwd.to_string_lossy().into_owned();
        let buster = crate::commands_buster(&cwd, self.spec.id);
        if let Some((stored, commands)) = self.commands.lock().await.get(&key)
            && *stored == buster
        {
            return Ok(commands.clone());
        }
        let commands = match self.discover_commands(&cwd).await {
            // A failure is NOT cached: the next open retries the live probe.
            Err(error) => {
                tracing::debug!(harness = ?self.spec.id, %error, "live command discovery failed; using fallback catalog");
                return Ok(static_commands(self.spec.id));
            }
            Ok(commands) => commands,
        };
        self.commands
            .lock()
            .await
            .insert(key, (buster, commands.clone()));
        Ok(commands)
    }

    async fn context_usage(&self) -> Result<komet_proto::ContextUsage, HarnessError> {
        if self.custom_agents_path.is_some() {
            return Ok(komet_proto::ContextUsage::default());
        }
        self.resolve_launch()?;
        Ok(komet_proto::ContextUsage::default())
    }

    async fn run(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if let Some(path) = &self.custom_agents_path {
            let model = request.model.as_deref().ok_or_else(|| {
                HarnessError::Protocol(
                    "choose a model from a custom ACP agent before starting a run".into(),
                )
            })?;
            let encoded = model.strip_prefix("custom-acp:").ok_or_else(|| {
                HarnessError::Protocol("custom ACP model id is missing its agent identity".into())
            })?;
            let (agent_id, model_id) = encoded
                .split_once('/')
                .ok_or_else(|| HarnessError::Protocol("custom ACP model id is malformed".into()))?;
            let agents = read_custom_acp_agents(path)?;
            let agent = agents
                .into_iter()
                .find(|agent| agent.enabled && agent.id == agent_id)
                .ok_or_else(|| {
                    HarnessError::NotInstalled(format!(
                        "custom ACP agent {agent_id:?} was removed or disabled"
                    ))
                })?;
            let provider = Self::from_custom_agent(&agent);
            request.model = Some(model_id.to_owned());
            return provider.run(request, controls).await;
        }
        // An http_sidecar agent (opencode) gets a per-run port: the default
        // (4096) is shared, and a losing concurrent bind silently drops the
        // server the subagent viz tails. The pick-then-release race is
        // acceptable — a lost port only degrades transcripts to final output.
        // Port is set via env (PORT / OPENCODE_PORT) in spawn_agent, since
        // `opencode acp` stdio mode rejects `--port` on v2+. For v1 binaries
        // that still accept the flag, also pass `--port` (capability probe):
        // v1 binds the sidecar, v2+ runs bare-stdio and the transcript tail
        // degrades to final text.
        let (sidecar_port, extra_args) = if self.spec.http_sidecar {
            let port = free_localhost_port();
            if self.spec.id == HarnessId::Opencode
                && !opencode_sidecar_capable(
                    &self
                        .resolve_program(true)
                        .await
                        .map(|(p, _)| p)
                        .unwrap_or_default(),
                )
            {
                (None, Vec::new())
            } else {
                let extra_args = match port {
                    Some(p) => vec!["--port".to_owned(), p.to_string()],
                    None => Vec::new(),
                };
                (port, extra_args)
            }
        } else {
            (None, Vec::new())
        };
        let enabled_mcp_names: Vec<String> = if request.use_mcp {
            request
                .mcp
                .iter()
                .map(|mcp| mcp.server_name.clone())
                .chain(request.mcp_external.iter().map(|mcp| mcp.config.id.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let enabled_mcp_set: BTreeSet<String> = enabled_mcp_names.iter().cloned().collect();
        let (disabled_native_mcp, reenabled_native_mcp) =
            if matches!(self.spec.id, HarnessId::Opencode | HarnessId::Devin) {
                let overlay_enabled = opencode_overlay_enabled_mcp();
                opencode_native_mcp_names(
                    &request.cwd,
                    &controls.env,
                    &enabled_mcp_set,
                    &overlay_enabled,
                )?
            } else {
                (Vec::new(), Vec::new())
            };

        // The per-run overlay preserves OpenCode permissions and disables MCP
        // servers from native configs without changing those files. Devin also
        // reads the OpenCode user config, so it gets the MCP-only overlay.
        let (_runtime_overlay_dir, opencode_overlay_path) =
            if matches!(self.spec.id, HarnessId::Opencode | HarnessId::Devin) {
                let resolved_perms = request
                    .sandbox_options
                    .as_ref()
                    .and_then(|opts| opts.opencode.clone())
                    .or_else(|| komet_proto::SandboxOptions::from_level(request.sandbox).opencode);
                if self.spec.id == HarnessId::Opencode
                    && let Some(perms) = resolved_perms.as_ref()
                {
                    let dir = tempfile::tempdir().map_err(HarnessError::Io)?;
                    let path = dir.path().join("opencode.json");
                    let doc = opencode_perms::opencode_config_document_with_mcp_overlay(
                        perms,
                        &disabled_native_mcp,
                        &reenabled_native_mcp,
                    );
                    std::fs::write(&path, doc).map_err(HarnessError::Io)?;
                    // C1: opt-in sandbox-runtime — write sandbox.json alongside overlay
                    if let Some(cfg) = opencode_perms::sandbox_runtime_config(perms, &request.cwd) {
                        let sandbox_path = dir.path().join("sandbox.json");
                        std::fs::write(&sandbox_path, cfg).map_err(HarnessError::Io)?;
                        // Best-effort: also materialise into <cwd>/.opencode/sandbox.json so the
                        // plugin (which reads from cwd, not OPENCODE_CONFIG_CONTENT) sees it.
                        // Overlay dir is temp; cwd copy is additive and never overwrites user file
                        // without explicit opt-in — we only write if the file doesn't exist.
                        let cwd_sandbox =
                            std::path::Path::new(&request.cwd).join(".opencode/sandbox.json");
                        if cwd_sandbox.parent().is_some_and(|p| p.exists()) && !cwd_sandbox.exists()
                        {
                            let _ = std::fs::write(
                                &cwd_sandbox,
                                std::fs::read(&sandbox_path).unwrap_or_default(),
                            );
                        }
                    }
                    (Some(dir), Some(path))
                } else if self.spec.id == HarnessId::Devin
                    && let Some(doc) = opencode_perms::opencode_mcp_toggle_document(
                        &disabled_native_mcp,
                        &reenabled_native_mcp,
                    )
                {
                    let dir = tempfile::tempdir().map_err(HarnessError::Io)?;
                    let path = dir.path().join("opencode.json");
                    std::fs::write(&path, doc).map_err(HarnessError::Io)?;
                    (Some(dir), Some(path))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
        let (mut child, stderr_tail, copilot_home_dir) = self
            .spawn_agent(SpawnAgentOptions {
                cwd: Some(&request.cwd),
                block_on_install: true,
                sidecar_port,
                extra_args: &extra_args,
                opencode_config_overlay: opencode_overlay_path.as_deref(),
                enabled_mcp_names: &enabled_mcp_names,
                sandbox: Some(request.sandbox),
                extra_env: &controls.env,
            })
            .await?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("agent child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("agent child has no stdout".into()))?;
        let (client, incoming) = RpcClient::new(stdin, stdout);
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        tokio::spawn(run_session(Session {
            _opencode_overlay_dir: _runtime_overlay_dir,
            _copilot_home_dir: copilot_home_dir,
            child,
            client,
            incoming,
            event_tx,
            controls,
            request,
            harness: self.spec.id,
            agent_name: self.spec.display_name,
            prompt_transform: self.spec.prompt_transform,
            effort_values: self.spec.effort_values,
            prompt_complete_extension: self.spec.prompt_complete_extension,
            prompt_stall: self.spec.prompt_stall,
            quiet_settle: self.spec.quiet_settle,
            stall_hint: self.spec.stall_hint,
            sessions_root: self.sessions_root.clone(),
            sidecar_port,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            handshake_timeout: self.handshake_timeout,
            stderr_tail,
            cli_sync: self.cli_sync,
            cline_data_dir: self.cline_data_dir.clone(),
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
    _opencode_overlay_dir: Option<tempfile::TempDir>,
    _copilot_home_dir: Option<tempfile::TempDir>,
    child: Child,
    client: RpcClient,
    incoming: mpsc::Receiver<Incoming>,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    controls: RunControls,
    request: RunRequest,
    harness: HarnessId,
    agent_name: &'static str,
    prompt_complete_extension: bool,
    prompt_stall: Option<Duration>,
    quiet_settle: Option<Duration>,
    stall_hint: &'static str,
    /// Sessions-root override for the subagent transcript tail (tests).
    sessions_root: Option<PathBuf>,
    /// The http_sidecar port this run's agent was told to bind (opencode).
    sidecar_port: Option<u16>,
    prompt_transform: fn(Option<ReasoningLevel>, &str) -> String,
    effort_values: fn(Option<ReasoningLevel>, Option<&str>) -> Vec<&'static str>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    handshake_timeout: Duration,
    stderr_tail: crate::StderrTail,
    /// Sync with the agent CLI's on-disk config (Cline provider + model).
    /// Off when pointed at a fake (see `cli_sync`).
    cli_sync: bool,
    /// Override of Cline's on-disk data dir (tests).
    cline_data_dir: Option<PathBuf>,
}

/// Whether a draft ACP signal is allowed for this harness, given the raw value
/// of its experiment variable.
///
/// The value is a comma-separated list of harness slugs, and a global "on" is
/// refused (`1`, `true`, `*`…): validating a draft signal means watching one
/// pinned CLI accept it and send something back, and that evidence belongs to
/// one agent — advertising it for every ACP agent behind the same wire would
/// make unvalidated agents inherit another's verification.
fn draft_signal_allows(env_value: Option<&str>, harness: HarnessId) -> bool {
    env_value.is_some_and(|value| {
        value
            .split(',')
            .filter_map(|slug| HarnessId::from_slug(slug.trim()))
            .any(|allowed| allowed == harness)
    })
}

/// The two draft-signal opt-ins for one harness: `(elicitation, compaction)`.
fn experiment_gates(harness: HarnessId) -> (bool, bool) {
    (
        draft_signal_allows(
            std::env::var("KOMET_ACP_ELICITATION").ok().as_deref(),
            harness,
        ),
        draft_signal_allows(
            std::env::var("KOMET_ACP_COMPACTION").ok().as_deref(),
            harness,
        ),
    )
}

fn initialize_params(harness: HarnessId) -> Value {
    let (elicitation, compaction) = experiment_gates(harness);
    initialize_params_with(elicitation, compaction)
}

/// `initialize_params` with the two experiment gates passed explicitly, so the
/// wire shape is testable without mutating the process environment.
fn initialize_params_with(elicitation: bool, compaction: bool) -> Value {
    let mut capabilities = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
    });
    // Draft RFD signals, opt-in per agent (see `draft_signal_allows`). A client
    // that understands a signal is not a claim that the agent sends it: the
    // declared surface stays `None`/`PermissionShaped` until Gate B is passed.
    if elicitation {
        capabilities["elicitation"] = json!({ "form": {} });
    }
    if compaction {
        capabilities["session"] = json!({ "compaction": {} });
    }
    json!({
        "protocolVersion": 1,
        "clientInfo": {
            "name": "komet",
            "title": "Komet",
            "version": env!("CARGO_PKG_VERSION"),
        },
        // Declined: agents fall back to their own fs/terminal access, which
        // is what komet wants — the working tree is the source of truth for
        // the diff pane, and commands belong to the agent's own sandbox.
        "clientCapabilities": capabilities,
    })
}

/// ACP `McpServerConfig` headers/env are arrays of `{name, value}`, not maps.
/// OpenCode's Zod union fails HTTP first on a map, then reports stdio `env`
/// as `expected array, received undefined`.
fn acp_name_value_list(map: &std::collections::HashMap<String, String>) -> Vec<Value> {
    map.iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

fn mcp_servers(injection: Option<&komet_proto::McpInjection>) -> Vec<Value> {
    injection
        .map(|injection| {
            vec![json!({
                "type": "http",
                "name": injection.server_name,
                "url": injection.url,
                "headers": [{
                    "name": "Authorization",
                    "value": format!("Bearer {}", injection.auth_token),
                }],
            })]
        })
        .unwrap_or_default()
}

/// Build `session/new` params merging internal `komet` MCP + external resolved servers.
/// Transport handling: Http→type http, Sse→type sse, Stdio→name/command/args/env.
/// Always includes `env: []` for opencode 1.18.25+.
///
/// `agent` is the running harness and `overlay` the ext overlay to apply:
/// komet-managed externals (`Origin::Komet`) the user disabled for that agent
/// are filtered out here — the overlay is the only place that decision
/// lives, agent configs are never written. The overlay is a parameter (not
/// loaded inside) so tests can pass an empty fixture.
pub fn build_acp_session_params(
    cwd: &str,
    internal: Option<komet_proto::McpInjection>,
    externals: Vec<komet_proto::ResolvedMcpServer>,
    agent: HarnessId,
    overlay: &crate::ext::ExtOverlay,
) -> Value {
    let externals = externals
        .into_iter()
        .filter(|ext| {
            overlay.decision(
                crate::ext::ExtKind::McpServer,
                crate::ext::Origin::Komet,
                agent,
                &ext.config.id,
            ) != Some(false)
        })
        .collect::<Vec<_>>();
    let mut servers = mcp_servers(internal.as_ref());
    for ext in externals {
        match ext.config.transport {
            komet_proto::McpTransport::Http => {
                servers.push(json!({
                    "type": "http",
                    "name": ext.config.id,
                    "url": ext.config.url,
                    "headers": acp_name_value_list(&ext.resolved_headers),
                }));
            }
            komet_proto::McpTransport::Sse => {
                servers.push(json!({
                    "type": "sse",
                    "name": ext.config.id,
                    "url": ext.config.url,
                    "headers": acp_name_value_list(&ext.resolved_headers),
                }));
            }
            komet_proto::McpTransport::Stdio => {
                servers.push(json!({
                    "name": ext.config.id,
                    "command": ext.config.command,
                    "args": ext.config.args,
                    "env": acp_name_value_list(&ext.resolved_env),
                }));
            }
        }
    }
    json!({
        "cwd": cwd,
        "mcpServers": servers,
        "env": []
    })
}

/// `initialize._meta.steering.supported` — the `_session/steering` extension
/// both org-maintained adapters advertise (not part of the v1 spec).
fn steering_supported(init: &Value) -> bool {
    init.get("_meta")
        .and_then(|m| m.get("steering"))
        .and_then(|s| s.get("supported"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Depth-limited scan for an `availableCommands` array anywhere in a response
/// (agents differ on where the handshake advertises them: top level, inside
/// `agentCapabilities`, or `_meta`).
fn scan_available_commands(value: &Value) -> Vec<SlashCommand> {
    fn scan(value: &Value, depth: u8) -> Option<&Value> {
        if depth == 0 {
            return None;
        }
        let obj = value.as_object()?;
        if let Some(cmds) = obj.get("availableCommands").filter(|c| c.is_array()) {
            return Some(cmds);
        }
        obj.values().find_map(|v| scan(v, depth - 1))
    }
    parse_commands(scan(value, 4))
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

/// Normalize an option/model-option id for matching across naming styles
/// (`fastMode` == `fast_mode` == `fast-mode`).
fn norm_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Whether a model id carries the 1M-context hint, in either spelling: the
/// display form `opus[1m]` or the SDK-id form `claude-opus-4-6-1m`.
fn context_hint_1m(id: &str) -> bool {
    id.contains("[1m]") || id.ends_with("-1m")
}

/// The id with a trailing long-context hint removed; `None` when it carries
/// none.
fn strip_context_hint(id: &str) -> Option<&str> {
    id.strip_suffix("[1m]").or_else(|| id.strip_suffix("-1m"))
}

/// A wire display name with its trailing parenthetical removed
/// ("Opus (1M context)" → "Opus") — a folded base row must not keep the
/// variant tag.
fn strip_trailing_parenthetical(name: &str) -> &str {
    match name.rfind(" (") {
        Some(at) if name.ends_with(')') => name[..at].trim_end(),
        _ => name,
    }
}

/// Pick the advertised model value for a requested model id. Agents differ in
/// what they advertise: full ids (`claude-opus-5`), SDK aliases
/// (`opus`, `sonnet`, `haiku` — the claude adapter), and long-context
/// variants in either hint spelling. Exact match first (with the 1M compose
/// when the run selects the 1M window), then a family-token fallback that
/// prefers a variant matching the requested context window.
fn pick_model_value(requested: &str, available: &[&str], context_1m: bool) -> Option<String> {
    if context_1m {
        for composed in [format!("{requested}[1m]"), format!("{requested}-1m")] {
            if available.contains(&composed.as_str()) {
                return Some(composed);
            }
        }
    }
    if available.contains(&requested) {
        return Some(requested.to_owned());
    }
    // Family fallback: "claude-opus-5" → "opus" matches "opus[1m]".
    let family = ["fable", "opus", "sonnet", "haiku", "gpt"]
        .into_iter()
        .find(|f| norm_id(requested).contains(f))?;
    let candidates: Vec<&&str> = available
        .iter()
        .filter(|v| norm_id(v).contains(family))
        .collect();
    candidates
        .iter()
        .find(|v| context_hint_1m(v) == context_1m)
        .or_else(|| candidates.first())
        .map(|v| (**v).to_owned())
}

/// Pick a first-class ACP model switch when the session uses the legacy
/// `models` state instead of a category=model config option. Grok Build 1.0.5
/// has exactly this shape and accepts the selected id through
/// `session/set_model`; treating its advertised models as config options makes
/// the picker look functional while every selection is silently ignored.
///
/// Config options remain preferred when present: org adapters can expose a
/// legacy `models` matrix alongside the canonical base-model config option.
fn first_class_model_change(
    session_response: &Value,
    requested: Option<&str>,
) -> Result<Option<String>, HarnessError> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let has_model_config = session_response
        .get("configOptions")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                option.get("type").and_then(Value::as_str) == Some("select")
                    && option.get("category").and_then(Value::as_str) == Some("model")
            })
        });
    if has_model_config {
        return Ok(None);
    }

    let Some(models) = session_response.get("models") else {
        return Ok(None);
    };
    let available: Vec<&str> = models
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|models| models.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|model| model.get("modelId").and_then(Value::as_str))
        .collect();
    if available.is_empty() {
        return Ok(None);
    }

    let resolved = if available.contains(&requested) {
        Some(requested.to_owned())
    } else if let Some(fuzzy) = pick_model_value(requested, &available, false) {
        Some(fuzzy)
    } else {
        available
            .iter()
            .find(|m| {
                let m_unprefixed = m.split_once(':').map(|(_, s)| s).unwrap_or(m);
                m_unprefixed == requested
                    || m_unprefixed.rsplit('/').next() == Some(requested)
                    || requested.rsplit('/').next() == Some(m_unprefixed)
                    || m.contains(requested)
                    || requested.contains(*m)
            })
            .map(|stripped_match| (*stripped_match).to_owned())
    };

    let Some(target) = resolved else {
        return Err(HarnessError::Protocol(format!(
            "agent does not advertise requested model {requested}; available models: {}",
            available.join(", ")
        )));
    };

    if models.get("currentModelId").and_then(Value::as_str) == Some(&target) {
        return Ok(None);
    }
    Ok(Some(target))
}

/// Cline's on-disk data dir (`~/.cline/data`): sessions, settings, logs.
/// `KOMET_CLINE_DATA_DIR` overrides it (tests point it at a fixture tree);
/// an explicit harness override wins over both.
fn resolve_cline_data_dir(override_dir: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir.clone());
    }
    if let Ok(dir) = std::env::var("KOMET_CLINE_DATA_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    if cfg!(test) {
        return None;
    }
    crate::platform::home_dir().map(|home| home.join(".cline").join("data"))
}

/// Cline's CLI config (`settings/providers.json` under [`cline_data_dir`]): the
/// last-used auth provider (`cline` / `cline-pass` / `openai-codex`) plus
/// that provider's configured model id. ACP `session/new` ignores both and
/// defaults `provider` to Cline Credits (`cline`) with its own model
/// default — which then hangs or errors ("Insufficient balance") instead
/// of using the CLI's real setup. Worse, the wire model list omits the
/// CLI's own ids (`cline-free/*`): without this sync the picker can't show
/// the CLI's real model and the send path fabricates `{provider}/{name}`
/// ids the agent rejects at prompt time. Tests skip the on-disk file so
/// discovery fixtures stay deterministic; `KOMET_CLINE_PROVIDER` overrides
/// the provider (model override: `KOMET_CLINE_MODEL`).
fn cline_cli_config() -> Option<(String, Option<String>)> {
    cline_cli_config_in(None)
}

fn cline_cli_config_in(data_dir: Option<&PathBuf>) -> Option<(String, Option<String>)> {
    cline_cli_models_in(data_dir).into_iter().next()
}

/// Every configured CLI model as `(provider, model)`, last-used first:
/// the wire list omits the CLI's own ids, so discovery injects all of them
/// (not just the last-used provider's) with the provider in the label.
fn cline_cli_models_in(data_dir: Option<&PathBuf>) -> Vec<(String, Option<String>)> {
    if let Ok(value) = std::env::var("KOMET_CLINE_PROVIDER") {
        if value.is_empty() {
            return Vec::new();
        }
        let model = std::env::var("KOMET_CLINE_MODEL")
            .ok()
            .filter(|m| !m.is_empty());
        return vec![(value, model)];
    }
    if data_dir.is_none() && cfg!(test) && std::env::var("KOMET_CLINE_DATA_DIR").is_err() {
        return Vec::new();
    }
    let Some(data) = resolve_cline_data_dir(data_dir) else {
        return Vec::new();
    };
    let text = std::fs::read_to_string(data.join("settings").join("providers.json"))
        .ok()
        .unwrap_or_default();
    let doc: Value = serde_json::from_str(&text).ok().unwrap_or(Value::Null);
    let last = doc
        .get("lastUsedProvider")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    let providers = doc.get("providers").and_then(Value::as_object);
    let mut out: Vec<(String, Option<String>)> = providers
        .map(|providers| {
            providers
                .iter()
                .map(|(name, entry)| {
                    let model = entry
                        .get("settings")
                        .and_then(|s| s.get("model"))
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                        .map(str::to_owned);
                    (name.clone(), model)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|(name, _)| {
        if last.is_some_and(|l| l == name) {
            0
        } else {
            1
        }
    });
    out.retain(|(_, model)| model.is_some());
    out
}

/// Cache buster for Cline's model list: a hash of `providers.json` content.
/// Provider, model AND account all live in that file, so any CLI-side change
/// (model switch, account switch) invalidates the list — including callers
/// holding a disk-cached copy keyed on this buster.
fn cline_cache_buster_in(data_dir: Option<&PathBuf>) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let Some(data) = resolve_cline_data_dir(data_dir) else {
        return String::new();
    };
    let bytes = std::fs::read(data.join("settings").join("providers.json")).unwrap_or_default();
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Buster for an ACP harness's model cache: Cline hashes its live CLI
/// config (provider + model + account all live in `providers.json`);
/// every other agent's world is static per process, so the TTL alone
/// governs. Disk-cached copies must key on this same string.
fn acp_model_cache_buster_in(id: HarnessId, data_dir: Option<&PathBuf>) -> String {
    if id == HarnessId::Cline {
        cline_cache_buster_in(data_dir)
    } else {
        String::new()
    }
}

/// Official built-in free-tier models embedded in the Cline CLI package:
/// these are always free ($0.00) under the `cline` (Usage-Billing) provider,
/// even when the account has no credits.
fn cline_builtin_free_models() -> Vec<Model> {
    vec![Model {
        id: "cline-free/mimo-v2.6-flash".into(),
        label: "MiMo-V2.6-Flash (free)".into(),
        description: Some(
            "Mixture-of-Experts architecture with 309B total parameters (free)".into(),
        ),
        reasoning_levels: Vec::new(),
        options: Vec::new(),
    }]
}

/// Whether a model id is a free-tier one (`cline-free/*`
/// prefix on the wire catalog or `:free` suffix).
fn cline_is_free_model(id: &str) -> bool {
    id.starts_with("cline-free/") || id.ends_with(":free")
}

/// The last `displayRole: "error"` message in a Cline session file
/// (`sessions/<sessionId>/<sessionId>.messages.json` — the ACP `sessionId`
/// is the directory name). Billing/model failures (`Insufficient balance`,
/// unknown model) surface ONLY here, never on the ACP wire: a prompt can
/// return `stopReason: end_turn` with zero content while this file holds
/// the real cause. Best-effort: missing/unparseable files yield `None`.
/// Only errors from the current prompt are returned: anything at or before
/// the last user message belongs to an earlier (possibly resumed) turn, so
/// a successful empty prompt is never marked errored by a historical error.
fn cline_session_error_in(session_id: &str, data_dir: Option<&PathBuf>) -> Option<String> {
    if session_id.is_empty() || session_id.contains(['/', '\\', '.']) {
        return None;
    }
    let data = resolve_cline_data_dir(data_dir)?;
    let path = data
        .join("sessions")
        .join(session_id)
        .join(format!("{session_id}.messages.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    let messages = doc.get("messages")?.as_array()?;
    // Index of the last user message; errors at or before it are history.
    let mut last_user = None;
    for (i, message) in messages.iter().enumerate() {
        if message.get("role").and_then(Value::as_str) == Some("user") {
            last_user = Some(i);
        }
    }
    let mut last: Option<String> = None;
    for (i, message) in messages.iter().enumerate() {
        if last_user.is_some_and(|u| i <= u) {
            continue;
        }
        let metadata = message.get("metadata");
        let is_error = metadata
            .and_then(|m| m.get("displayRole"))
            .and_then(Value::as_str)
            .is_some_and(|role| role == "error");
        if !is_error {
            continue;
        }
        let Some(text) = message
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| {
                        (part.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| part.get("text").and_then(Value::as_str))
                            .flatten()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        last = Some(text);
    }
    last.map(|text| {
        const MAX: usize = 500;
        if text.len() > MAX {
            let mut end = MAX;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", text[..end].trim_end())
        } else {
            text
        }
    })
}

/// Empty-turn guard (Cline only): `end_turn` with no assistant text and no
/// tool calls is never a real answer — it is the billing/model failure from
/// [`cline_session_error`] wearing a `completed` status. Returns the `Done`
/// error text, or `None` when the turn genuinely produced nothing observable
/// (in which case the caller keeps the historical `completed`).
async fn cline_empty_turn_error(
    session_id: &str,
    content_seen: bool,
    open_tool_calls: usize,
    data_dir: Option<PathBuf>,
) -> Option<String> {
    if content_seen || open_tool_calls > 0 {
        return None;
    }
    for _ in 0..5 {
        let sid = session_id.to_owned();
        let dir = data_dir.clone();
        let found = tokio::task::spawn_blocking(move || cline_session_error_in(&sid, dir.as_ref()))
            .await
            .ok()
            .flatten();
        if let Some(raw) = found {
            if raw.contains("Insufficient balance") {
                return Some(format!(
                    "Cline credits exhausted ({raw}): pick a free model or top up, then retry."
                ));
            }
            return Some(raw);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    None
}

/// Decide the `model` value for Cline's `session/set_config_option`.
///
/// - Any CLI-configured model id that the wire never advertises is skipped
///   (`Ok(None)` — the agent default, i.e. the CLI's own model, runs).
///   Sending it verbatim kills the later `session/prompt` with
///   "model not found" while the CLI itself works.
///   Exception: `cline-free/*` — accepted, verified live.
/// - After a provider switch the same model may live under the provider
///   prefix — but only when that prefixed id is actually advertised.
/// - Anything else is a strict error: silently running the agent default
///   (possibly billed) is worse than failing loudly.
///
/// Returns `Ok(None)` when no `set_config_option` is warranted (no model
/// requested, or the normal `config_option_sets` path owns it).
fn cline_model_set(
    requested: Option<&str>,
    advertised: &[&str],
    provider: Option<&str>,
    cli_models: &[String],
) -> Result<Option<String>, String> {
    let Some(model) = requested else {
        return Ok(None);
    };
    // Under Cline Usage-Billing ("cline"), map DeepSeek V4.1 Flash to the free tier id.
    if provider.unwrap_or("cline") == "cline"
        && (model == "deepseek/deepseek-v4.1-flash" || model == "cline/deepseek-v4.1-flash")
    {
        return Ok(Some("cline-free/deepseek-v4.1-flash".into()));
    }
    if model.starts_with("cline-free/") || model == "stealth/space-bunny-alpha" {
        return Ok(Some(model.to_owned()));
    }
    if advertised.contains(&model) {
        return Ok(None);
    }
    // The CLI's own model id may use a display format the ACP wire doesn't
    // advertise (e.g. `Muse Spark 1.3 Contributor`). Sending it verbatim via
    // set_config_option is accepted but kills the later session/prompt with
    // "model not found", while the CLI itself works. Skip the set so the
    // agent default (the CLI's own model) runs: never send
    // an unadvertised id.
    if cli_models.iter().any(|id| id == model) {
        return Ok(None);
    }
    if let Some(provider) = provider
        && !model.starts_with(&format!("{provider}/"))
        && let Some((_, name)) = model.rsplit_once('/')
    {
        let prefixed = format!("{provider}/{name}");
        if advertised.contains(&prefixed.as_str()) {
            return Ok(Some(prefixed));
        }
    }
    Err(format!(
        "cline does not advertise model {model}; pick one from the announced list (the CLI's own model is synced automatically)"
    ))
}
/// Value for a sibling `category=model` select that is NOT the model list
/// itself (Cline's `provider`). Traits first, then a model-id prefix match
/// (`cline-pass/glm-5.3` → `cline-pass`).
fn auth_provider_value(
    config_id: &str,
    available: &[&str],
    model: Option<&str>,
    model_options: &serde_json::Map<String, Value>,
) -> Option<String> {
    if let Some(choice) = model_options
        .get(config_id)
        .and_then(Value::as_str)
        .filter(|choice| available.contains(choice))
    {
        return Some(choice.to_owned());
    }
    let model = model?;
    if (model.starts_with("cline-free/") || model == "stealth/space-bunny-alpha")
        && available.contains(&"cline")
    {
        return Some("cline".into());
    }
    available
        .iter()
        .copied()
        .find(|provider| model == *provider || model.starts_with(&format!("{provider}/")))
        .map(str::to_owned)
}

/// The `session/set_config_option` calls a session response's `configOptions`
/// warrant for this run:
/// - the requested model (the option named `model`, not every `category=model`
///   select — Cline advertises `provider` with that category too; a
///   `contextWindow: "1m"` model option composes the `<model>[1m]` id first),
/// - sibling category=model selects (Cline `provider`) from Traits or the
///   model-id prefix,
/// - the effort (category `thought_level`, first advertised value from the
///   spec's preference list),
/// - any remaining `model_options` matched by normalized id — selects take
///   the choice id, booleans take `on`/`true` truthiness (fastMode, thinking,
///   Cline `auto_approve`).
///
/// Matched against advertised values and skipped when already current. Pure
/// so it's testable; the returned value is the request's flattened `value`
/// payload (select: `{"value": id}`, boolean: `{"type":"boolean","value": b}`).
fn config_option_sets(
    session_response: &Value,
    model: Option<&str>,
    efforts: &[&'static str],
    model_options: &serde_json::Map<String, Value>,
) -> Vec<(String, Value)> {
    let Some(options) = session_response
        .get("configOptions")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let context_1m = model_options
        .get("contextWindow")
        .and_then(Value::as_str)
        .is_some_and(|w| w.eq_ignore_ascii_case("1m"));
    // Same preference as discovery: the option named `model` wins over the
    // first category=model select (Cline's `provider`).
    let model_select_id = options
        .iter()
        .find(|option| {
            option.get("id").and_then(Value::as_str) == Some("model")
                && option.get("category").and_then(Value::as_str) == Some("model")
        })
        .or_else(|| {
            options
                .iter()
                .find(|option| option.get("category").and_then(Value::as_str) == Some("model"))
        })
        .and_then(|option| option.get("id").and_then(Value::as_str));
    let mut sets = Vec::new();
    for option in options {
        let Some(config_id) = option.get("id").and_then(Value::as_str) else {
            continue;
        };
        let kind = option.get("type").and_then(Value::as_str).unwrap_or("");
        let category = option.get("category").and_then(Value::as_str);
        let current = option.get("currentValue");
        let available: Vec<&str> = option
            .get("options")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|o| o.get("value").and_then(Value::as_str))
            .collect();

        let wanted: Option<Value> = match (kind, category) {
            ("select", Some("model")) if Some(config_id) == model_select_id => model
                .and_then(|m| pick_model_value(m, &available, context_1m))
                .map(Value::String),
            ("select", Some("model")) => {
                auth_provider_value(config_id, &available, model, model_options).map(Value::String)
            }
            // Unattended parity with the retired custom adapters (claude
            // bypassPermissions / codex approvalPolicy never): pick the
            // no-prompts mode when the agent offers one. claude-agent-acp
            // calls it `bypassPermissions`, codex-acp `agent-full-access`
            // (approvalPolicy "never" + danger-full-access sandbox).
            // Cursor instead exposes agent/plan/ask — those arrive as a
            // Traits "Mode" option and win when the run selected one.
            ("select", Some("mode")) => model_options
                .get("mode")
                .and_then(Value::as_str)
                .filter(|c| available.contains(c))
                .map(|c| Value::String(c.to_owned()))
                .or_else(|| {
                    [
                        "bypassPermissions",
                        "bypass_permissions",
                        "yolo",
                        "agent-full-access",
                        "danger-full-access",
                        "full-access",
                    ]
                    .into_iter()
                    .find(|v| available.contains(v))
                    .map(|v| Value::String(v.to_owned()))
                }),
            ("select", Some("thought_level")) => efforts
                .iter()
                .find(|c| available.contains(*c))
                .map(|c| Value::String((*c).to_owned())),
            // Everything else: best-effort match against the run's
            // model-option selections by normalized id.
            _ => model_options.iter().find_map(|(opt_id, choice)| {
                if norm_id(opt_id) != norm_id(config_id) || opt_id == "contextWindow" {
                    return None;
                }
                match kind {
                    "select" => choice
                        .as_str()
                        .filter(|c| available.contains(c))
                        .map(|c| Value::String(c.to_owned())),
                    "boolean" => {
                        let on = choice == &Value::Bool(true)
                            || choice
                                .as_str()
                                .is_some_and(|c| c.eq_ignore_ascii_case("on"));
                        Some(Value::Bool(on))
                    }
                    _ => None,
                }
            }),
        };
        if let Some(value) = wanted
            && current != Some(&value)
        {
            let payload = match value {
                Value::Bool(b) => serde_json::json!({ "type": "boolean", "value": b }),
                other => serde_json::json!({ "value": other }),
            };
            sets.push((config_id.to_owned(), payload));
        }
    }
    sets
}

/// The per-agent subagent correlator: grok's spawn-tool + disk-tail tracker
/// (inert for agents that never emit `subagent_*` updates), or opencode's
/// task-chip + sidecar-bus tracker. Both observe the raw updates ahead of
/// [`map_update`]; their tagged events flow from their own tasks.
enum SubagentObserver {
    Grok(Box<SubagentTracker>),
    Opencode(Box<OpencodeTracker>),
}

impl SubagentObserver {
    fn observe(&mut self, update: &Value) {
        match self {
            SubagentObserver::Grok(tracker) => tracker.observe(update),
            SubagentObserver::Opencode(tracker) => tracker.observe(update),
        }
    }
}

/// The events of one notification, session-filtered. `session/update` maps
/// per [`map_update`]; `_x.ai/session_notification` is grok's extension
/// channel — same `{sessionId, update}` envelope. Its updates used to be
/// dropped (subagent lifecycle only); `turn_completed` / `session_info_update`
/// now carry the CLI's own context gauge.
fn session_update_events(
    method: &str,
    params: &Value,
    session_id: &str,
    subagents: &mut SubagentObserver,
) -> Vec<AgentEvent> {
    if params.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return Vec::new();
    }
    let update = params.get("update").unwrap_or(&Value::Null);
    match method {
        "session/update" | "_x.ai/session_notification" | "_x.ai/session/update" => {
            subagents.observe(update);
            map_update(update)
        }
        _ => Vec::new(),
    }
}

/// Per-turn token usage from a settled `session/prompt` response.
/// Native occupancy (`context.{used,total}` / `used`+`size`) becomes a
/// [`AgentEvent::ContextWindow`]; billed `_meta.inputTokens` stays
/// [`AgentEvent::Usage`] and does not fill the ring.
fn usage_events_from_response(res: &Result<Value, HarnessError>) -> Vec<AgentEvent> {
    let Ok(resp) = res.as_ref() else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if let Some(ev) =
        native_context_event(resp).or_else(|| resp.get("_meta").and_then(native_context_event))
    {
        events.push(ev);
    }
    let usage = resp.get("usage").or_else(|| resp.get("_meta"));
    if let Some(usage) = usage
        && let Some(ev) = billed_usage_event(usage)
    {
        events.push(ev);
    }
    events
}

async fn emit_usage_events(
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
    res: &Result<Value, HarnessError>,
) -> bool {
    for ev in usage_events_from_response(res) {
        if !send(event_tx, ev).await {
            return false;
        }
    }
    true
}

/// Grok's TUI reads occupancy from `_x.ai/session/info` — billed
/// `inputTokens` on the prompt response is a cumulative cost counter, not
/// the window. Best-effort: a missing method or a dead child is skipped.
async fn emit_grok_session_info(
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
    client: &RpcClient,
    session_id: &str,
    harness: HarnessId,
) -> bool {
    if harness != HarnessId::Grok {
        return true;
    }
    match tokio::time::timeout(
        Duration::from_millis(750),
        client.request("_x.ai/session/info", json!({ "sessionId": session_id })),
    )
    .await
    {
        Ok(Ok(resp)) => {
            if let Some(ev) = session_info_window(&resp) {
                return send(event_tx, ev).await;
            }
        }
        Ok(Err(e)) => {
            tracing::debug!(
                target: "komet_harness::acp",
                "_x.ai/session/info failed (skipped): {e}"
            );
        }
        Err(_) => {
            tracing::debug!(
                target: "komet_harness::acp",
                "_x.ai/session/info timed out (skipped)"
            );
        }
    }
    true
}

/// Whether the child process is gone.
///
/// A closed stdout is what fails an outstanding request, and the reader clears
/// the pending map just before it sends `Incoming::Eof` — so the select can
/// wake the prompt arm with a transport failure whose child has not been
/// reaped yet. `try_wait` is non-blocking, so give the reap a few short beats
/// before calling the child alive.
async fn child_exited(child: &mut tokio::process::Child) -> bool {
    for beat in 0..4 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if beat + 1 < 4 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    false
}

/// Map a finished `session/prompt` result to the run's terminal status.
///
/// The third element is a NON-BLOCKING error chip: `max_tokens` /
/// `max_turn_requests` end the turn with partial output already in the doc,
/// so the status stays Completed while a Truncated chip makes the cut
/// visible instead of silent.
fn stop_outcome(
    res: &Result<Value, HarnessError>,
    interrupted: bool,
) -> (DoneStatus, Option<String>, Option<AgentEvent>) {
    if interrupted {
        return (DoneStatus::Interrupted, None, None);
    }
    match res {
        Ok(resp) => match resp.get("stopReason").and_then(Value::as_str) {
            Some("cancelled") => (DoneStatus::Interrupted, None, None),
            Some("refusal") => (
                DoneStatus::Errored,
                Some("The agent refused to continue.".to_owned()),
                None,
            ),
            Some("max_tokens") => (
                DoneStatus::Completed,
                None,
                Some(AgentEvent::Error {
                    message: "The turn hit the model's output limit — output may be cut off."
                        .to_owned(),
                    kind: komet_proto::ErrorKind::Truncated,
                    detail: None,
                    retryable: false,
                }),
            ),
            Some("max_turn_requests") => (
                DoneStatus::Completed,
                None,
                Some(AgentEvent::Error {
                    message: "The turn hit the maximum number of requests — output may be cut off."
                        .to_owned(),
                    kind: komet_proto::ErrorKind::Truncated,
                    detail: None,
                    retryable: false,
                }),
            ),
            // end_turn: the turn ended; partial output is already in the doc.
            _ => (DoneStatus::Completed, None, None),
        },
        Err(e) => (DoneStatus::Errored, Some(e.to_string()), None),
    }
}

/// Generic empty-turn text for harnesses with no session-file cause source
/// (everything but Cline): a turn that ended Completed with no text, tool
/// calls or errors is never a real answer. The caller emits the identical
/// typed pair (fold dedupes to one chip); retryable — empty turns are
/// usually transient.
fn empty_turn_message(agent_name: &str) -> String {
    format!(
        "{agent_name} returned an empty turn — no text, tool calls or errors. \
         Retry the prompt; if it persists, switch models."
    )
}

/// One turn: `session/prompt` whose response (the `stopReason`) ends it.
/// `prompt_id` (agents with the prompt-complete extension) rides `_meta` so
/// the `_x.ai/session/prompt_complete` notification can be matched exactly —
/// grok echoes it back (verified live, 1.0.4).
fn prompt_turn(
    client: RpcClient,
    session_id: String,
    text: String,
    prompt_id: Option<String>,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    Box::pin(async move {
        let mut params = json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": text }],
        });
        if let Some(id) = prompt_id {
            params["_meta"] = json!({ "promptId": id, "requestId": id });
        }
        client.request("session/prompt", params).await
    })
}

/// Answer a server→client request. Permission requests are auto-accepted with
/// the agent's preferred allow option — parity with the claude harness's
/// bypassPermissions and the codex harness's approvalPolicy "never" (komet
/// sessions run unattended). Everything else (fs, terminal, elicitation) was
/// declined at initialize, so a stray request gets method-not-found rather
/// than wedging the agent.
fn handle_server_request(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
) -> Vec<AgentEvent> {
    match method {
        "session/request_permission" => {
            let options: Vec<Value> = params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            match preferred_allow_option(&options) {
                Some(option_id) => client.respond(
                    &id,
                    json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
                ),
                None => client.respond(&id, json!({ "outcome": { "outcome": "cancelled" } })),
            }
            Vec::new()
        }
        _ => {
            tracing::debug!(target: "komet_harness::acp", "unhandled server request: {method}");
            client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
            Vec::new()
        }
    }
}

type RequestInputFn = Box<
    dyn Fn(
            Vec<UserInputQuestion>,
            komet_proto::QuestionSource,
        ) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

type RequestPermissionFn = Box<
    dyn Fn(
            komet_proto::PermissionKind,
            String,
            Vec<komet_proto::PermissionChoice>,
            Option<String>,
        ) -> tokio::sync::oneshot::Receiver<komet_proto::PermissionChoice>
        + Send
        + Sync,
>;

/// A permission request is a QUESTION (not a tool permission) when any of
/// its options lacks an allow/reject kind — that's how the agent relays
/// user-facing choices (Claude's AskUserQuestion arrives this way through
/// the adapter). Every option carrying an allow/reject kind means a real
/// tool permission, which auto-accepts (unattended parity); kinds may
/// legitimately repeat — codex sends two `allow_always` options ("Allow for
/// Session" and a prefix-rule amendment) on every exec approval.
fn is_user_question(options: &[Value]) -> bool {
    options.iter().any(|option| {
        !matches!(
            option.get("kind").and_then(Value::as_str),
            Some("allow_once" | "allow_always" | "reject_once" | "reject_always")
        )
    })
}

/// The ACP option matching the user's permission choice: Allow prefers
/// `allow_once` (least sticky allow), AllowAlways wants `allow_always`, Deny
/// wants any reject kind. `None` means the wire offered no matching option
/// and the request must be cancelled instead.
fn option_for_choice(options: &[Value], choice: &komet_proto::PermissionChoice) -> Option<String> {
    fn kind(o: &Value) -> &str {
        o.get("kind").and_then(Value::as_str).unwrap_or_default()
    }
    let option = match choice {
        komet_proto::PermissionChoice::Allow => options
            .iter()
            .find(|o| kind(o) == "allow_once")
            .or_else(|| options.iter().find(|o| kind(o).starts_with("allow"))),
        komet_proto::PermissionChoice::AllowAlways { .. } => options
            .iter()
            .find(|o| kind(o) == "allow_always")
            .or_else(|| options.iter().find(|o| kind(o).starts_with("allow"))),
        komet_proto::PermissionChoice::Deny => {
            options.iter().find(|o| kind(o).starts_with("reject"))
        }
    };
    option
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn parse_acp_permission(tool_call: Option<&Value>) -> (komet_proto::PermissionKind, String) {
    let Some(tool_call) = tool_call else {
        return (
            komet_proto::PermissionKind::Tool {
                name: "tool".into(),
            },
            "tool".into(),
        );
    };
    let title = tool_call.get("title").and_then(Value::as_str);
    let tool_id = tool_call
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let summary = title.unwrap_or(tool_id).to_owned();

    let input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("input"))
        .or_else(|| tool_call.get("arguments"));

    if let Some(inp) = input {
        if let Some(cmd) = inp
            .get("command")
            .or_else(|| inp.get("cmd"))
            .and_then(Value::as_str)
        {
            return (
                komet_proto::PermissionKind::Command {
                    cmdline: cmd.to_owned(),
                },
                summary,
            );
        }
        if let Some(path) = inp
            .get("path")
            .or_else(|| inp.get("filePath"))
            .or_else(|| inp.get("file"))
            .and_then(Value::as_str)
        {
            return (
                komet_proto::PermissionKind::FileWrite {
                    path: path.to_owned(),
                },
                summary,
            );
        }
    }

    let lower_id = tool_id.to_ascii_lowercase();
    if lower_id == "bash"
        || lower_id == "command"
        || lower_id == "terminal"
        || lower_id == "execute"
    {
        return (
            komet_proto::PermissionKind::Command {
                cmdline: title.unwrap_or(tool_id).to_owned(),
            },
            summary,
        );
    }
    if lower_id == "edit" || lower_id == "write" || lower_id == "write_file" {
        return (
            komet_proto::PermissionKind::FileWrite {
                path: title.unwrap_or(tool_id).to_owned(),
            },
            summary,
        );
    }

    (
        komet_proto::PermissionKind::Tool {
            name: tool_id.to_owned(),
        },
        summary,
    )
}

/// How a live ACP tool-permission should be resolved for this access level.
fn acp_auto_permission(
    sandbox: SandboxLevel,
    kind: &komet_proto::PermissionKind,
) -> Option<komet_proto::PermissionChoice> {
    match sandbox {
        SandboxLevel::DangerFullAccess => Some(komet_proto::PermissionChoice::AllowAlways {
            scope: komet_proto::Scope::Chat,
        }),
        SandboxLevel::ReadOnly => match kind {
            komet_proto::PermissionKind::Command { .. }
            | komet_proto::PermissionKind::FileWrite { .. } => {
                Some(komet_proto::PermissionChoice::Deny)
            }
            komet_proto::PermissionKind::Tool { .. } => None,
        },
        SandboxLevel::WorkspaceWrite => None,
    }
}

/// ACP draft `elicitation/create` for a live run.
///
/// Gate B: reachable only when this harness was allowed to advertise
/// `capabilities.elicitation` (`KOMET_ACP_ELICITATION` names its slug) — a
/// request without the advertisement is answered `-32601`, not served. The
/// form mapping refuses anything it cannot render faithfully (`-32602`)
/// rather than guessing a shape the agent never asked for; `url` mode is
/// declared in the RFD but unsupported here.
fn handle_elicitation(
    client: &RpcClient,
    id: Value,
    params: &Value,
    request_input: &std::sync::Arc<RequestInputFn>,
    open_questions: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    allowed: bool,
) -> Vec<AgentEvent> {
    if !allowed {
        tracing::warn!(
            target: "komet_harness::acp",
            "elicitation/create refused: elicitation was not advertised for this agent"
        );
        client.respond_error(&id, -32601, "elicitation is not enabled for this agent");
        return Vec::new();
    }
    let form = elicitation_form(params);
    if let ElicitationForm::Unsupported(reason) = &form {
        tracing::warn!(
            target: "komet_harness::acp",
            "elicitation/create refused: {reason}"
        );
        client.respond_error(
            &id,
            -32602,
            &format!("unsupported elicitation request: {reason}"),
        );
        return Vec::new();
    }
    let ElicitationForm::Ask { fields } = &form else {
        return Vec::new();
    };
    let questions: Vec<UserInputQuestion> =
        fields.iter().map(|field| field.question.clone()).collect();
    let client = client.clone();
    let request_input = std::sync::Arc::clone(request_input);
    // Pending questions block the agent — the quiet-settle must not read that
    // silence as a finished turn.
    let open_questions = std::sync::Arc::clone(open_questions);
    open_questions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    tokio::spawn(async move {
        let answers = (request_input)(questions, komet_proto::QuestionSource::Elicitation)
            .await
            .unwrap_or_default();
        client.respond(&id, elicitation_response(&form, &answers));
        open_questions.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    });
    Vec::new()
}

/// The live-run request handler. Four shapes:
/// - `elicitation/create` → [`handle_elicitation`] (Gate B, opt-in per agent);
/// - other non-permission methods → [`handle_server_request`];
/// - question-shaped permission requests (options without allow/reject kinds)
///   block on the engine's input bridge;
/// - real tool permissions honor [`SandboxLevel`]: Full access auto-allows,
///   Read only auto-denies writes/commands, Sandboxed blocks on the engine's
///   permission bridge. A dropped resolver degrades to Deny — never a silent
///   allow.
#[allow(clippy::too_many_arguments)]
fn handle_server_request_live(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
    request_input: &std::sync::Arc<RequestInputFn>,
    request_permission: &std::sync::Arc<RequestPermissionFn>,
    open_questions: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    sandbox: SandboxLevel,
    elicitation: bool,
) -> Vec<AgentEvent> {
    if method == "elicitation/create" {
        return handle_elicitation(
            client,
            id,
            params,
            request_input,
            open_questions,
            elicitation,
        );
    }
    if method != "session/request_permission" {
        return handle_server_request(client, id, method, params);
    }
    let options: Vec<Value> = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !is_user_question(&options) {
        let tool_call = params.get("toolCall");
        let (kind, summary) = parse_acp_permission(tool_call);
        if let Some(choice) = acp_auto_permission(sandbox, &kind) {
            // Delegated level: no permission row by design (I6, docs/security.md
            // "Full access is a delegation") — keep the decision diagnosable.
            tracing::debug!(
                target: "komet_harness::acp",
                sandbox = ?sandbox,
                decision = ?choice,
                "auto-resolved ACP permission by access level"
            );
            let outcome = match option_for_choice(&options, &choice) {
                Some(option_id) => {
                    json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
                }
                None => json!({ "outcome": { "outcome": "cancelled" } }),
            };
            client.respond(&id, outcome);
            return Vec::new();
        }
        let choices = vec![
            komet_proto::PermissionChoice::Allow,
            komet_proto::PermissionChoice::AllowAlways {
                scope: komet_proto::Scope::Chat,
            },
            komet_proto::PermissionChoice::Deny,
        ];
        // ACP names the gated call when there is one (`toolCall.toolCallId`);
        // a bare `request_permission` (no tool call) leaves the link absent.
        let tool_call_id = params
            .get("toolCall")
            .and_then(|call| call.get("toolCallId"))
            .and_then(Value::as_str)
            .map(|id| id.to_string());
        let client = client.clone();
        let request_permission = std::sync::Arc::clone(request_permission);
        let open_questions = std::sync::Arc::clone(open_questions);
        open_questions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(async move {
            let choice = request_permission(kind, summary, choices, tool_call_id)
                .await
                .unwrap_or(komet_proto::PermissionChoice::Deny);
            let outcome = match option_for_choice(&options, &choice) {
                Some(option_id) => {
                    json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
                }
                None => json!({ "outcome": { "outcome": "cancelled" } }),
            };
            client.respond(&id, outcome);
            open_questions.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
        return Vec::new();
    }
    let names: Vec<String> = options
        .iter()
        .map(|o| {
            o.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let question = UserInputQuestion {
        id: new_message_id(),
        header: "Agent question".into(),
        question: params
            .get("toolCall")
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("The agent needs your input.")
            .to_owned(),
        options: names.clone(),
        multi_select: false,
        option_descriptions: Vec::new(),
        allow_free_text: false,
        secret: false,
        default: None,
    };
    let client = client.clone();
    let request_input = std::sync::Arc::clone(request_input);
    // Pending questions block the agent — the quiet-settle must not read
    // that silence as a finished turn.
    let open_questions = std::sync::Arc::clone(open_questions);
    open_questions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    tokio::spawn(async move {
        let answers = (request_input)(
            vec![question.clone()],
            komet_proto::QuestionSource::PermissionShaped,
        )
        .await
        .unwrap_or_default();
        let picked = answers
            .iter()
            .find(|a| a.question_id == question.id)
            .and_then(|a| a.labels.first())
            .and_then(|label| {
                options
                    .iter()
                    .find(|o| o.get("name").and_then(Value::as_str) == Some(label.as_str()))
            })
            .and_then(|o| o.get("optionId").and_then(Value::as_str));
        match picked {
            Some(option_id) => client.respond(
                &id,
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            ),
            None => client.respond(&id, json!({ "outcome": { "outcome": "cancelled" } })),
        }
        open_questions.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    });
    Vec::new()
}

/// Await a setup request while draining incoming messages, so a `session/load`
/// whose replay outruns the incoming channel's capacity can't deadlock the
/// reader. Replayed `session/update`s are dropped (the doc already holds the
/// history); server requests are answered.
async fn request_draining(
    client: &RpcClient,
    incoming: &mut mpsc::Receiver<Incoming>,
    method: &'static str,
    params: Value,
) -> Result<Value, HarnessError> {
    let mut fut = prompt_like_request(client.clone(), method, params);
    let res = loop {
        tokio::select! {
            res = &mut fut => break res,
            inc = incoming.recv() => match inc {
                Some(Incoming::Request { id, method, params }) => {
                    handle_server_request(client, id, &method, &params);
                }
                Some(_) => {}
                None => {
                    return Err(HarnessError::Protocol(format!(
                        "{method}: agent exited during setup"
                    )));
                }
            },
        }
    };
    // Responses resolve through the pending map, not the incoming queue, so
    // replay updates the reader forwarded BEFORE the response line may still
    // sit in the buffer — flush them now or they'd leak into the live turn.
    while let Ok(inc) = incoming.try_recv() {
        if let Incoming::Request { id, method, params } = inc {
            handle_server_request(client, id, &method, &params);
        }
    }
    res
}

/// opencode's cold start rejects `session/new` with -32603 while its model
/// catalog warms up (`/api/model` still 503s); the same call succeeds a few
/// seconds later. Retry only that signature — a real protocol error must not
/// be replayed.
const SESSION_NEW_RETRIES: usize = 2;
const SESSION_NEW_RETRY_DELAY: Duration = Duration::from_secs(3);

fn session_new_not_ready(error: &HarnessError) -> bool {
    let text = error.to_string().to_lowercase();
    text.contains("-32603")
        && (text.contains("serviceunavailable") || text.contains("service unavailable"))
}

async fn session_new_with_retry(
    client: &RpcClient,
    incoming: &mut mpsc::Receiver<Incoming>,
    params: Value,
) -> Result<Value, HarnessError> {
    let mut attempt = 0;
    loop {
        match request_draining(client, incoming, "session/new", params.clone()).await {
            Err(e) if attempt < SESSION_NEW_RETRIES && session_new_not_ready(&e) => {
                attempt += 1;
                tracing::debug!(
                    target: "komet_harness::acp",
                    "session/new not ready yet (attempt {attempt}), retrying: {e}"
                );
                tokio::time::sleep(SESSION_NEW_RETRY_DELAY).await;
            }
            res => return res,
        }
    }
}

fn prompt_like_request(
    client: RpcClient,
    method: &'static str,
    params: Value,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    Box::pin(async move { client.request(method, params).await })
}

/// Track the liveness signals the blanket quiet-settle keys on: text or
/// reasoning proves the turn produced something; an open tool call or a
/// pending question proves silence is legitimate.
fn track_turn_signals(
    ev: &AgentEvent,
    content_seen: &mut bool,
    open_tools: &mut std::collections::HashSet<String>,
) {
    match ev {
        AgentEvent::TextDelta { text } | AgentEvent::ReasoningDelta { text }
            if !text.is_empty() =>
        {
            *content_seen = true;
        }
        AgentEvent::ToolCall { id, .. } => {
            *content_seen = true;
            open_tools.insert(id.clone());
        }
        AgentEvent::ToolResult { id, .. } => {
            open_tools.remove(id);
        }
        _ => {}
    }
}

/// A mid-turn `_session/steering` call. `idleBehavior: promptRequired`
/// covers the turn-ended race: the agent hands the text back instead of
/// firing an untracked turn.
fn steering_call_future(
    client: &RpcClient,
    session_id: &str,
    text: &str,
) -> BoxFuture<'static, Result<Value, HarnessError>> {
    let params = json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": text }],
        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
    });
    prompt_like_request(client.clone(), "_session/steering", params)
}

/// The per-run event loop: one task multiplexing agent messages, the pending
/// turn, the steering mailbox, the interrupt token, and consumer liveness.
async fn run_session(session: Session) {
    let Session {
        mut child,
        client,
        mut incoming,
        event_tx,
        controls,
        mut request,
        harness,
        agent_name,
        prompt_complete_extension,
        prompt_stall,
        quiet_settle: spec_quiet_settle,
        stall_hint,
        sessions_root,
        sidecar_port,
        prompt_transform,
        effort_values,
        interrupt_grace,
        kill_grace,
        handshake_timeout,
        stderr_tail,
        cli_sync,
        cline_data_dir,
        _opencode_overlay_dir: _overlay_dir,
        _copilot_home_dir,
    } = session;
    let RunControls {
        request_input,
        request_permission,
        mut steering,
        interrupt,
        env: _,
    } = controls;
    let request_input = std::sync::Arc::new(request_input);
    let request_permission = std::sync::Arc::new(request_permission);
    // One read of the Gate B opt-ins: the advertisement and the
    // `elicitation/create` branch must never disagree inside a run.
    let (elicitation, compaction) = experiment_gates(harness);

    // ---- handshake + session (interruptible) ------------------------------
    let setup = async {
        let init = client
            .request(
                "initialize",
                initialize_params_with(elicitation, compaction),
            )
            .await?;
        let steer_ext = steering_supported(&init);
        let init_commands = scan_available_commands(&init);

        let session_params = build_acp_session_params(
            &request.cwd,
            request.mcp.clone(),
            request.mcp_external.clone(),
            harness,
            &crate::ext::load_overlay(),
        );
        let (session_id, session_response, fresh_session) = if let Some(resume) = &request.resume {
            let mut load = session_params.clone();
            load["sessionId"] = Value::String(resume.clone());
            match request_draining(&client, &mut incoming, "session/load", load).await {
                Ok(resp) => (resume.clone(), resp, false),
                // A missing/foreign session falls back to a fresh one.
                Err(e) => {
                    tracing::debug!(
                        target: "komet_harness::acp",
                        "session/load failed (starting fresh): {e}"
                    );
                    let new =
                        session_new_with_retry(&client, &mut incoming, session_params.clone())
                            .await?;
                    (
                        new.get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        new,
                        true,
                    )
                }
            }
        } else {
            let new = session_new_with_retry(&client, &mut incoming, session_params).await?;
            (
                new.get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                new,
                true,
            )
        };
        if session_id.is_empty() {
            return Err(HarnessError::Protocol(
                "session/new returned no sessionId".into(),
            ));
        }
        // ACP has had two model-selection surfaces. Newer config-option agents
        // use category=model below; Grok Build currently advertises only the
        // first-class `models` state and requires `session/set_model`. Unlike the best-effort auxiliary options,
        // an explicit model switch is strict: prompting with a different
        // model than the picker shows is worse than surfacing the RPC error.
        if let Some(model) = first_class_model_change(&session_response, request.model.as_deref())?
        {
            request_draining(
                &client,
                &mut incoming,
                "session/set_model",
                json!({
                    "sessionId": session_id,
                    "modelId": model,
                }),
            )
            .await
            .map_err(|error| {
                HarnessError::Protocol(format!("agent rejected model switch to {model}: {error}"))
            })?;
        }
        // Apply the run's model + effort + model options through the
        // session's advertised config options. Best-effort for effort and
        // traits: a rejected auxiliary set is logged and the agent default
        // runs.
        let cli_config = (harness == HarnessId::Cline && cli_sync)
            .then(|| cline_cli_config_in(cline_data_dir.as_ref()))
            .flatten();
        // Cline owns its model natively (`cline` CLI config); the Komet
        // global picker id (e.g. `Muse Spark ...`) is never a valid Cline
        // wire id and previously killed session/prompt with
        // "model not found". An explicit request model wins; the CLI
        // config is the fallback so the bottom bar's "Cline default" is
        // what actually runs when nothing is selected.
        // The static "Cline default" entry (`id: "default"`) is not a real
        // model id — treat it as no explicit selection.
        let requested_model = if harness == HarnessId::Cline {
            request
                .model
                .as_deref()
                .filter(|m| *m != "default")
                .or_else(|| cli_config.as_ref().and_then(|(_, m)| m.as_deref()))
        } else {
            request
                .model
                .as_deref()
                .or_else(|| cli_config.as_ref().and_then(|(_, m)| m.as_deref()))
        };
        let efforts = effort_values(request.reasoning, requested_model);
        let options_snapshot = session_response;
        let mut model_options = request.model_options.clone();
        // Cline's ACP session/new defaults `provider` to Cline Credits even
        // when the CLI last used another provider. Inject that last-used
        // value so set_config_option runs before the prompt (prefix
        // inference still covers `cline-pass/...` model ids without this
        // file). When the run selected a model configured under a specific
        // provider, that provider owns the run — not the last-used one.
        if !model_options.contains_key("provider") {
            let owning = requested_model.and_then(|model| {
                cline_cli_models_in(cline_data_dir.as_ref())
                    .into_iter()
                    .find(|(_, m)| m.as_deref() == Some(model))
                    .map(|(provider, _)| provider)
            });
            if let Some(provider) = owning.or_else(|| cli_config.as_ref().map(|(p, _)| p.clone())) {
                model_options.insert("provider".into(), json!(provider));
            }
        }
        // Cline's `auto_approve` boolean defaults false; without it the hub
        // parks tool calls on an approval that komet never surfaces. Full
        // access is unattended — same as auto-allowing session/request_permission.
        if request.sandbox == SandboxLevel::DangerFullAccess {
            model_options.insert("auto_approve".into(), json!(true));
        }
        for (config_id, payload) in
            config_option_sets(&options_snapshot, requested_model, &efforts, &model_options)
        {
            let mut params = serde_json::Map::new();
            params.insert("sessionId".into(), session_id.clone().into());
            params.insert("configId".into(), config_id.clone().into());
            if let Some(payload) = payload.as_object() {
                for (k, v) in payload {
                    params.insert(k.clone(), v.clone());
                }
            }
            if let Err(e) = request_draining(
                &client,
                &mut incoming,
                "session/set_config_option",
                Value::Object(params),
            )
            .await
            {
                tracing::debug!(
                    target: "komet_harness::acp",
                    "session/set_config_option {config_id}={payload} rejected (agent default runs): {e}"
                );
            }
        }
        // The wire model list omits the CLI's own ids (`cline-free/*`):
        // pass the CLI's configured model through verbatim — the agent
        // accepts it (verified live) even though it never advertises it.
        // Otherwise, after a provider switch the advertised ids change
        // (`zai/glm-5.3` on Credits → `cline-pass/glm-5.3` on ClinePass):
        // retry under the provider prefix, but ONLY when that prefixed id
        // is actually advertised — a fabricated `{provider}/{name}` (e.g.
        // `cline/deepseek-v4.1-flash` for the real `cline-free/...` id)
        // is accepted by set_config_option yet kills the prompt.
        if harness == HarnessId::Cline && cli_sync && requested_model.is_some() {
            let advertised: Vec<&str> = options_snapshot
                .get("configOptions")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or_default()
                .iter()
                .find(|o| {
                    o.get("id").and_then(Value::as_str) == Some("model")
                        && o.get("category").and_then(Value::as_str) == Some("model")
                })
                .and_then(|o| o.get("options").and_then(Value::as_array))
                .map(|opts| {
                    opts.iter()
                        .filter_map(|o| o.get("value").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            // Any provider's configured CLI model passes through verbatim.
            let cli_models: Vec<String> = cline_cli_models_in(cline_data_dir.as_ref())
                .into_iter()
                .filter_map(|(_, model)| model)
                .collect();
            let direct = cline_model_set(
                requested_model,
                &advertised,
                model_options.get("provider").and_then(Value::as_str),
                &cli_models,
            )
            .map_err(HarnessError::Protocol)?;
            if let Some(value) = direct {
                let mut params = serde_json::Map::new();
                params.insert("sessionId".into(), session_id.clone().into());
                params.insert("configId".into(), "model".into());
                params.insert("value".into(), json!(value));
                if let Err(e) = request_draining(
                    &client,
                    &mut incoming,
                    "session/set_config_option",
                    Value::Object(params),
                )
                .await
                {
                    tracing::debug!(
                        target: "komet_harness::acp",
                        "session/set_config_option model={value} rejected (agent default runs): {e}"
                    );
                }
            }
        }
        Ok::<(String, bool, Vec<SlashCommand>, bool), HarnessError>((
            session_id,
            steer_ext,
            init_commands,
            fresh_session,
        ))
    };
    let (session_id, steer_ext, init_commands, fresh_session) = tokio::select! {
        res = tokio::time::timeout(handshake_timeout, setup) => {
            let res = res.unwrap_or_else(|_| {
                // A hung handshake (agent waiting on a login it can never
                // get, a wedged adapter) used to spin "Working" forever —
                // the false "thinking for 2+ minutes then nothing" class of
                // report. Bound it and say what was reached.
                Err(HarnessError::Protocol(format!(
                    "{agent_name} did not complete the ACP handshake within {}s \
                     (the agent may be waiting for a login — try running it once \
                     in a terminal)",
                    handshake_timeout.as_secs()
                )))
            });
            match res {
                Ok(v) => v,
                Err(e) => {
                    // A child that dies before the handshake used to surface only
                    // the RPC-side symptom ("transport closed") — its exit status
                    // and stderr, both already in hand, were dropped, leaving
                    // startup crashes undiagnosable (user report). When the child
                    // is already gone, give the reader task a beat to drain the
                    // pipe, then append the crash text; the Done carrying it is
                    // journaled, so the cause survives for later inspection. A
                    // still-live child (the timeout) contributes its stderr tail.
                    let error = match child.try_wait() {
                        Ok(Some(status)) => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            format!(
                                "{e}; {}",
                                crate::crash_message(agent_name, Some(status), &stderr_tail)
                            )
                        }
                        _ => match stderr_tail.snapshot() {
                            Some(tail) => format!("{e}; stderr: {tail}"),
                            None => e.to_string(),
                        },
                    };
                    tracing::warn!(target: "komet_harness::acp", %error, "agent setup failed");
                    let _ = send(
                        &event_tx,
                        typed_error(
                            error.clone(),
                            None,
                            tail_detail(stderr_tail.snapshot()),
                        ),
                    )
                    .await;
                    tracing::warn!(
                        target: "komet_harness::acp",
                        done_origin = "child_exit",
                        "ACP child failed before session startup completed"
                    );
                    let _ = event_tx
                        .send(Ok(AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(error),
                            session_id: None,
                            reason: Some(DoneReason::ChildExit),
                        }))
                        .await;
                    shutdown_child(&mut child, kill_grace).await;
                    return;
                }
            }
        },
        _ = interrupt.cancelled() => {
            tracing::info!(
                target: "komet_harness::acp",
                done_origin = "interrupt",
                "ACP run interrupted during startup"
            );
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                    reason: Some(DoneReason::UserRequested),
                }))
                .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    };

    // A rejected `session/load` starts a fresh session the engine never saw:
    // it skipped the Komet environment block because the request carried a
    // resume id. Inject it here, at the actual fresh-session boundary —
    // idempotent, so a block the engine already added stays single.
    if fresh_session {
        crate::context::inject_komet_environment(&mut request, harness);
    }

    let mut assistant_message_id = new_message_id();
    // Startup line: one info per run (harness, provider, model, session) so a
    // later failure can be traced without crossing three log sources.
    tracing::info!(
        target: "komet_harness::acp",
        harness = ?harness,
        provider = request
            .model_options
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("-"),
        model = request.model.as_deref().unwrap_or("-"),
        session_id = session_id.as_str(),
        "agent session started",
    );
    if !send(
        &event_tx,
        AgentEvent::SessionStarted {
            harness,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: request.cwd.clone(),
            session_id: session_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
        },
    )
    .await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }
    if !init_commands.is_empty()
        && !send(
            &event_tx,
            AgentEvent::AvailableCommands {
                commands: init_commands,
            },
        )
        .await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }

    // Subagent correlation + transcript tails: opencode rides its sidecar
    // event bus; everything else gets the grok tracker (inert for agents
    // that never emit the `subagent_*` extension updates).
    let mut subagents = if harness == HarnessId::Opencode {
        SubagentObserver::Opencode(Box::new(OpencodeTracker::new(
            session_id.clone(),
            event_tx.clone(),
            sidecar_port.map(|p| format!("http://127.0.0.1:{p}")),
        )))
    } else {
        SubagentObserver::Grok(Box::new(SubagentTracker::new(
            session_id.clone(),
            event_tx.clone(),
            sessions_root,
        )))
    };

    // ---- main loop --------------------------------------------------------
    // Prompt-completion settlement state (the prompt-complete extension):
    // one prompt is outstanding at a time, identified by `current_prompt_id`;
    // settled ids are remembered so a STALE `prompt_complete` (a late replay
    // of an already-settled prompt) can never settle a newer turn.
    let mut prompt_seq: u64 = 1;
    let mut current_prompt_id = prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
    let mut completed_prompts: VecDeque<String> = VecDeque::new();
    // `KOMET_ACP_PROMPT_STALL_MS` overrides the spec's bound; 0 disables.
    let prompt_stall: Option<Duration> = match std::env::var("KOMET_ACP_PROMPT_STALL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => prompt_stall,
    };
    let mut prompt_stall_deadline: Option<tokio::time::Instant> =
        prompt_stall.map(|d| tokio::time::Instant::now() + d);
    let mut turn: Option<BoxFuture<'static, Result<Value, HarnessError>>> = Some({
        prompt_turn(
            client.clone(),
            session_id.clone(),
            prompt_transform(request.reasoning, &request.prompt),
            current_prompt_id.clone(),
        )
    });
    // Steers waiting for the turn boundary (agents without the extension, or
    // extension steers that lost the turn-end race).
    let mut queued_steers: VecDeque<String> = VecDeque::new();
    // The in-flight `_session/steering` call (text + response future), plus
    // followers awaiting their turn. Polled from the main select so the loop
    // keeps draining `incoming` while the agent responds — awaiting inline
    // deadlocks against a full incoming channel when the agent floods
    // updates (the reader blocks on the channel and never parses the
    // steering response).
    let mut steering_call: Option<(String, BoxFuture<'static, Result<Value, HarnessError>>)> = None;
    let mut steer_backlog: VecDeque<String> = VecDeque::new();
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    let mut done_current = false;
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;
    // Starved-turn recovery (2026-08-12 stuck-Working incident): a
    // `session/prompt` sent while the agent runs a SELF-CONTINUED turn (a
    // background-task re-invocation no prompt started) starves —
    // claude-agent-acp does not track turns it did not start, so the merged
    // turn's result is never attributed to the pending prompt (reproduced
    // against 0.66.0; the prompt's TEXT still reaches the model, queued by
    // the CLI). The tell is protocol evidence, not timing: a steering call
    // answered `promptRequired`/`noRunningTurn` while OUR prompt is
    // outstanding means the adapter has no turn that could ever settle it.
    // A short grace covers the true turn-end race (its response lands within
    // milliseconds); past it, the dead prompt is closed out with a Done and
    // the queued steer is promoted to a fresh turn.
    const STARVE_GRACE: Duration = Duration::from_secs(2);
    let mut starve_deadline: Option<tokio::time::Instant> = None;
    // Quiet-turn diagnostic, not a turn boundary: a silent provider may still
    // be reasoning or retrying. Keep the session/prompt future alive so its
    // eventual response remains attached to this turn. If the response is
    // genuinely lost, the engine's recoverable turn-quiesce watchdog parks
    // the session without dropping this future.
    //
    // `KOMET_ACP_QUIET_SETTLE_MS` overrides the adapter's diagnostic window;
    // 0 disables it. The 120s default is deliberately tolerant of long
    // reasoning/provider pauses. Qoder disables it because its tool loops can
    // leave the wire silent for minutes.
    let quiet_settle: Option<Duration> = match std::env::var("KOMET_ACP_QUIET_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => spec_quiet_settle,
    };
    let mut last_update_at = tokio::time::Instant::now();
    let mut turn_content_seen = false;
    let mut quiet_settle_warned = false;
    // A steering injection makes the cost hint unsafe for the REST of the
    // turn: the adapter emits a cost-bearing usage_update for the injected
    // message itself, mid-turn, indistinguishable in shape from the
    // terminal one (verified against 0.66.0 — premature Done exactly one
    // grace after injection). Steered turns settle off their real response
    // (healthy in every trace); the engine's quiesce watchdog backstops
    // them (the quiet settle used to, before the Claude exemption above).
    let mut open_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    let open_questions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // PREVENTION, ahead of all the recovery above: never send a
    // `session/prompt` into a session that is visibly mid SELF-CONTINUED
    // turn — that prompt's reply is what the adapter drops (the verified
    // starve). Visibly busy = an open tool call, or stream traffic within
    // BUSY_RECENT, with no prompt of ours outstanding. The discipline is
    // Zed's, verified against the real adapter: `session/cancel` the
    // unowned turn, give it CANCEL_FLUSH to die and drain, then prompt.
    // This makes the interactive path starve-free; the settle layers below
    // remain for the notification race a client cannot see coming.
    const BUSY_RECENT: Duration = Duration::from_secs(3);
    const CANCEL_FLUSH: Duration = Duration::from_secs(2);
    let mut cancel_flush_deadline: Option<tokio::time::Instant> = None;

    'main: loop {
        tokio::select! {
            res = async { turn.as_mut().expect("guarded by if").await }, if turn.is_some() => {
                turn = None;
                starve_deadline = None;
                prompt_stall_deadline = None;
                if let Some(id) = current_prompt_id.take() {
                    completed_prompts.push_back(id);
                    while completed_prompts.len() > 32 {
                        completed_prompts.pop_front();
                    }
                }
                // Settle an in-flight `_session/steering` call BEFORE closing
                // the turn: its response rides the same stdout as the prompt
                // response, so by now it is (nearly always) already parsed —
                // the select just hadn't polled it yet. Deciding it here keeps
                // the ordering deterministic: an injection that landed in this
                // turn emits its Steered boundary now, ahead of the drained
                // tail and the Done (a Steered AFTER Done re-armed the
                // consumer with no next turn — the stranded-Working bug); a
                // rejected/unsettled call redelivers as the next turn. The
                // timeout guards the flooded-incoming edge (reader blocked on
                // a full channel never parses the response): past it the call
                // is abandoned and the steer redelivered.
                if let Some((text, mut fut)) = steering_call.take() {
                    let outcome = match tokio::time::timeout(
                        Duration::from_millis(1000),
                        &mut fut,
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp
                            .get("outcome")
                            .and_then(Value::as_str)
                            .unwrap_or("injected")
                            .to_owned(),
                        Ok(Err(_)) | Err(_) => "promptRequired".to_owned(),
                    };
                    if interrupted {
                        // Winding down; abandoned like any queued steer.
                    } else if outcome != "promptRequired" {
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
                    } else {
                        queued_steers.push_back(text);
                    }
                    // Followers waiting on the settled call have no live turn
                    // to inject into anymore: boundary delivery.
                    while let Some(next_text) = steer_backlog.pop_front() {
                        queued_steers.push_back(next_text);
                    }
                }
                // Updates streamed before the prompt response are already
                // queued in stdout order — fold them into the turn before
                // closing it (responses bypass the incoming queue).
                let mut consumer_gone = false;
                while let Ok(inc) = incoming.try_recv() {
                    match inc {
                        Incoming::Notification { method, params } => {
                            let events =
                                session_update_events(&method, &params, &session_id, &mut subagents);
                            for ev in events {
                                track_turn_signals(
                                    &ev,
                                    &mut turn_content_seen,
                                    &mut open_tools,
                                );
                                if !send(&event_tx, ev).await {
                                    consumer_gone = true;
                                    break;
                                }
                            }
                        }
                        Incoming::Request { id, method, params } => {
                            for ev in handle_server_request_live(
                                &client,
                                id,
                                &method,
                                &params,
                                &request_input,
                                &request_permission,
                                &open_questions,
                                request.sandbox,
                                elicitation,
                            ) {
                                if !send(&event_tx, ev).await {
                                    consumer_gone = true;
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                    if consumer_gone {
                        break;
                    }
                }
                if consumer_gone {
                    break 'main;
                }
                let (prev, _next) = rotate(&mut assistant_message_id);
                if !send(
                    &event_tx,
                    AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                )
                .await
                {
                    break 'main;
                }
                // Per-turn billed tokens (popover) + Grok's native
                // occupancy probe. Billed input is not the ring fill.
                if !emit_usage_events(&event_tx, &res).await {
                    break 'main;
                }
                if !emit_grok_session_info(&event_tx, &client, &session_id, harness).await {
                    break 'main;
                }
                let (mut status, mut error, truncated) =
                    stop_outcome(&res, interrupted);
                if let Some(chip) = truncated {
                    let _ = send(&event_tx, chip).await;
                }
                // An empty turn must not journal as success. Cline's
                // real cause lives in its session file, never on the
                // wire; a clean session file keeps Completed (nothing
                // failed). Every other harness has no cause source —
                // an empty turn there is never a real answer, so the
                // generic guard errors it instead of staying silent.
                if status == DoneStatus::Completed
                    && res.is_ok()
                    && !turn_content_seen
                    && open_tools.is_empty()
                {
                    let empty = if harness == HarnessId::Cline {
                        cline_empty_turn_error(
                            &session_id,
                            turn_content_seen,
                            open_tools.len(),
                            cline_data_dir.clone(),
                        )
                        .await
                    } else {
                        None
                    };
                    match empty {
                        Some(cause) => {
                            let _ = send(
                                &event_tx,
                                typed_error(cause.clone(), None, None),
                            )
                            .await;
                            status = DoneStatus::Errored;
                            error = Some(cause);
                        }
                        None if harness != HarnessId::Cline => {
                            let message = empty_turn_message(agent_name);
                            let _ = send(
                                &event_tx,
                                AgentEvent::Error {
                                    message: message.clone(),
                                    kind: ErrorKind::Unknown,
                                    detail: None,
                                    retryable: true,
                                },
                            )
                            .await;
                            status = DoneStatus::Errored;
                            error = Some(message);
                        }
                        None => {}
                    }
                }
                done_current = true;
                if interrupted {
                    done_after_interrupt = true;
                }
                // RPC/wire failures carry no guard pair (the guard only
                // fires on Completed+ok): join the stderr tail here so
                // every errored Done still lands one detailed chip
                // (fold dedupes the identical pair).
                if res.is_err()
                    && status == DoneStatus::Errored
                    && let Some(msg) = &error
                {
                    let _ = send(
                        &event_tx,
                        typed_error(
                            msg.clone(),
                            None,
                            tail_detail(stderr_tail.snapshot()),
                        ),
                    )
                    .await;
                }
                // A prompt the reader failed because stdout closed never got a
                // response: the child exit is what ended the turn. Attributing
                // it to `PromptResponse` would journal a dropped reply as a
                // settled one (test: acp_quiet dropped-reply). An interrupted
                // run keeps its own cause.
                let child_exit = res.is_err() && !interrupted && child_exited(&mut child).await;
                let reason = if child_exit {
                    DoneReason::ChildExit
                } else {
                    DoneReason::PromptResponse
                };
                tracing::info!(
                    target: "komet_harness::acp",
                    done_origin = if child_exit { "child_exit" } else { "real" },
                    ?status,
                    "ACP prompt arm settled the turn"
                );
                if !send(
                    &event_tx,
                    AgentEvent::Done {
                        status,
                        result: None,
                        error,
                        session_id: Some(session_id.clone()),
                        reason: Some(reason),
                    },
                )
                .await
                {
                    break 'main;
                }
                if interrupted || res.is_err() || status == DoneStatus::Errored {
                    break 'main;
                }
                // Persistent session: a queued steer becomes the next turn;
                // otherwise stay alive for the mailbox — the caller owns
                // teardown (mirrors the codex harness).
                if let Some(text) = queued_steers.pop_front() {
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
                    done_current = false;
                    turn_content_seen = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        current_prompt_id.clone(),
                    ));
                } else if !steering_open {
                    break 'main;
                }
            },

            inc = incoming.recv() => match inc {
                Some(Incoming::Notification { method, params }) => {
                    last_update_at = tokio::time::Instant::now();
                    quiet_settle_warned = false;
                    // Wire traffic is a sign of life for the prompt-stall
                    // watchdog — EXCEPT session boilerplate. OpenCode also
                    // echoes user_message_chunk after a prompt; that is not
                    // provider progress and must not hide a stalled response.
                    let boilerplate = method == "session/update"
                        && matches!(
                            params
                                .get("update")
                                .and_then(|u| u.get("sessionUpdate"))
                                .and_then(Value::as_str),
                            Some("available_commands_update")
                                | Some("config_option_update")
                                | Some("current_mode_update")
                        );
                    let opencode_progress = method == "session/update"
                        && matches!(
                            params
                                .get("update")
                                .and_then(|u| u.get("sessionUpdate"))
                                .and_then(Value::as_str),
                            Some("agent_message_chunk")
                                | Some("agent_thought_chunk")
                                | Some("tool_call")
                                | Some("tool_call_update")
                                | Some("plan")
                        );
                    let prompt_progress = if harness == HarnessId::Opencode {
                        opencode_progress
                    } else {
                        !boilerplate
                    };
                    if prompt_progress {
                        prompt_stall_deadline = None;
                    }
                    // `_x.ai/session/prompt_complete` — the AUTHORITATIVE
                    // turn end for agents advertising it (grok): the
                    // `session/prompt` RPC can hang after the turn really
                    // finished. Settle through the SAME response arm by
                    // swapping the in-flight future for the synthesized
                    // response; the abandoned RPC future drains in the
                    // background and its late result is discarded. Guards:
                    // session match, an outstanding prompt, and an exact
                    // prompt-id match (a stale replay of an already-settled
                    // prompt must never settle a newer turn; grok echoes the
                    // `_meta.promptId` we mint — verified live, 1.0.4).
                    if prompt_complete_extension
                        && method == "_x.ai/session/prompt_complete"
                        && !interrupted
                        && turn.is_some()
                        && params.get("sessionId").and_then(Value::as_str)
                            == Some(session_id.as_str())
                    {
                        let pid = params
                            .get("promptId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let stale = pid.as_deref().is_some_and(|p| {
                            completed_prompts.iter().any(|c| c == p)
                        }) || (pid.is_some() && pid != current_prompt_id);
                        if !stale {
                            let stop = params
                                .get("stopReason")
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn")
                                .to_owned();
                            if let Some(old) = turn.take() {
                                tokio::spawn(async move {
                                    let _ = old.await;
                                });
                            }
                            turn = Some(Box::pin(async move {
                                Ok(json!({ "stopReason": stop }))
                            }));
                        }
                    }
                    // Other notifications (other sessions, agent noise) are
                    // tolerated by design.
                    let events =
                        session_update_events(&method, &params, &session_id, &mut subagents);
                    for ev in events {
                        track_turn_signals(&ev, &mut turn_content_seen, &mut open_tools);
                        if !send(&event_tx, ev).await {
                            break 'main;
                        }
                    }
                }
                Some(Incoming::Request { id, method, params }) => {
                    prompt_stall_deadline = None;
                    for ev in handle_server_request_live(
                        &client,
                        id,
                        &method,
                        &params,
                        &request_input,
                        &request_permission,
                        &open_questions,
                        request.sandbox,
                        elicitation,
                    ) {
                        if !send(&event_tx, ev).await {
                            break 'main;
                        }
                    }
                }
                Some(Incoming::Eof) | None => {
                    // The turn ends via a request RESPONSE, which races EOF
                    // through a different channel than notifications: an agent
                    // exiting right after its final response must read as a
                    // clean finish, not a crash. The response (if any) is
                    // already resolved by the reader before it sends Eof.
                    // Only a RESOLVED response is a clean finish; a request
                    // failed by the reader's EOF cleanup falls through to the
                    // crash-message bookkeeping below (stderr tail intact).
                    if let Some(mut fut) = turn.take()
                        && let Ok(res @ Ok(_)) =
                            tokio::time::timeout(Duration::from_millis(50), &mut fut).await
                    {
                        let (prev, _next) = rotate(&mut assistant_message_id);
                        let _ = send(
                            &event_tx,
                            AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                        )
                        .await;
                        let _ = emit_usage_events(&event_tx, &res).await;
                        let _ =
                            emit_grok_session_info(&event_tx, &client, &session_id, harness)
                                .await;
                let (mut status, mut error, truncated) =
                    stop_outcome(&res, interrupted);
                if let Some(chip) = truncated {
                    let _ = send(&event_tx, chip).await;
                }
                // An empty turn must not journal as success. Cline's
                // real cause lives in its session file, never on the
                // wire; a clean session file keeps Completed (nothing
                // failed). Every other harness has no cause source —
                // an empty turn there is never a real answer, so the
                // generic guard errors it instead of staying silent.
                if status == DoneStatus::Completed
                    && res.is_ok()
                    && !turn_content_seen
                    && open_tools.is_empty()
                {
                    let empty = if harness == HarnessId::Cline {
                        cline_empty_turn_error(
                            &session_id,
                            turn_content_seen,
                            open_tools.len(),
                            cline_data_dir.clone(),
                        )
                        .await
                    } else {
                        None
                    };
                    match empty {
                        Some(cause) => {
                            let _ = send(
                                &event_tx,
                                typed_error(cause.clone(), None, None),
                            )
                            .await;
                            status = DoneStatus::Errored;
                            error = Some(cause);
                        }
                        None if harness != HarnessId::Cline => {
                            let message = empty_turn_message(agent_name);
                            let _ = send(
                                &event_tx,
                                AgentEvent::Error {
                                    message: message.clone(),
                                    kind: ErrorKind::Unknown,
                                    detail: None,
                                    retryable: true,
                                },
                            )
                            .await;
                            status = DoneStatus::Errored;
                            error = Some(message);
                        }
                        None => {}
                    }
                }
                        done_current = true;
                        if interrupted {
                            done_after_interrupt = true;
                        }
                        // RPC/wire failures carry no guard pair (the guard only
                        // fires on Completed+ok): join the stderr tail here so
                        // every errored Done still lands one detailed chip
                        // (fold dedupes the identical pair).
                        if res.is_err()
                            && status == DoneStatus::Errored
                            && let Some(msg) = &error
                        {
                            let _ = send(
                                &event_tx,
                                typed_error(
                                    msg.clone(),
                                    None,
                                    tail_detail(stderr_tail.snapshot()),
                                ),
                            )
                            .await;
                        }
                        tracing::info!(
                            target: "komet_harness::acp",
                            done_origin = "real",
                            ?status,
                            "ACP prompt response settled the turn before child exit"
                        );
                        let _ = send(
                            &event_tx,
                            AgentEvent::Done {
                                status,
                                result: None,
                                error,
                                session_id: Some(session_id.clone()),
                            reason: Some(DoneReason::PromptResponse),
                            },
                        )
                        .await;
                    }
                    break 'main;
                }
            },

            res = async { steering_call.as_mut().expect("guarded by if").1.as_mut().await },
                if steering_call.is_some() =>
            {
                let (text, _) = steering_call.take().expect("guarded by if");
                let outcome = match &res {
                    Ok(resp) => resp
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("injected")
                        .to_owned(),
                    Err(e) => {
                        tracing::debug!(
                            target: "komet_harness::acp",
                            "_session/steering failed (redelivering): {e}"
                        );
                        // Failed calls redeliver like a lost turn-end race.
                        "promptRequired".to_owned()
                    }
                };
                if interrupted {
                    // The run is winding down; the steer is abandoned like
                    // any queued steer at interrupt.
                } else if outcome != "promptRequired" {
                    // Injected into a live turn → a Steered boundary. But if
                    // the turn ended while the call was in flight, the
                    // injection was consumed by THAT turn — its output
                    // already streamed and the turn's Done already closed the
                    // segment. Emitting Steered after that Done re-armed the
                    // consumer (parked session → Working) with no next turn
                    // and no Done ever coming — the stranded-Working /
                    // eternal-timer bug. Post-turn: nothing left to do.
                    if turn.is_some() {
                        // The injection proves the turn is LIVE: any settle
                        // deadline armed off a cost frame that raced this
                        // response is invalid evidence.
                        starve_deadline = None;
                        // Pre-injection updates can still sit in `incoming`
                        // (responses bypass that queue): drain them into the
                        // CURRENT segment first, or text the agent streamed
                        // before the injection landed folds after the split —
                        // the transcript attributes it to the reply-to-steer.
                        let mut consumer_gone = false;
                        while let Ok(inc) = incoming.try_recv() {
                            match inc {
                                Incoming::Notification { method, params } => {
                                    let events =
                                        session_update_events(&method, &params, &session_id, &mut subagents);
                                    for ev in events {
                                        track_turn_signals(
                                            &ev,
                                            &mut turn_content_seen,
                                            &mut open_tools,
                                        );
                                        if !send(&event_tx, ev).await {
                                            consumer_gone = true;
                                            break;
                                        }
                                    }
                                }
                                Incoming::Request { id, method, params } => {
                                    for ev in handle_server_request_live(
                                        &client,
                                        id,
                                        &method,
                                        &params,
                                        &request_input,
                                        &request_permission,
                                        &open_questions,
                                        request.sandbox,
                                elicitation,
                                    ) {
                                        if !send(&event_tx, ev).await {
                                            consumer_gone = true;
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                            if consumer_gone {
                                break;
                            }
                        }
                        if consumer_gone {
                            break 'main;
                        }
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
                } else if turn.is_some() {
                    // Raced the turn end: redeliver at the boundary the
                    // loop is about to hit. `noRunningTurn` is stronger —
                    // the adapter says nothing is running while our prompt
                    // is still outstanding: the starved-turn signature. Arm
                    // the grace deadline; if the prompt's response does not
                    // land first, the recovery arm below settles the dead
                    // turn and promotes this steer.
                    if res
                        .as_ref()
                        .ok()
                        .and_then(|r| r.get("reason"))
                        .and_then(Value::as_str)
                        == Some("noRunningTurn")
                    {
                        tracing::warn!(
                            target: "komet_harness::acp",
                            "steering answered noRunningTurn with a prompt \
                             outstanding; arming starved-turn recovery"
                        );
                        starve_deadline =
                            Some(tokio::time::Instant::now() + STARVE_GRACE);
                    }
                    queued_steers.push_back(text);
                } else {
                    // The turn ended while the call was in flight and its
                    // boundary already passed — the steer becomes the next
                    // turn directly.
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
                    done_current = false;
                    turn_content_seen = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        current_prompt_id.clone(),
                    ));
                }
                while let Some(next_text) = steer_backlog.pop_front() {
                    if turn.is_some() && !interrupted {
                        let fut = steering_call_future(&client, &session_id, &next_text);
                        steering_call = Some((next_text, fut));
                        break;
                    }
                    // No live turn to inject into: boundary delivery.
                    queued_steers.push_back(next_text);
                }
            },

            // Busy-session cancel flushed (see BUSY_RECENT/CANCEL_FLUSH
            // above): the unowned self-continued turn had its cancel and a
            // drain window; the queued steer becomes a fresh prompt on a
            // now-idle agent.
            _ = tokio::time::sleep_until(
                cancel_flush_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if cancel_flush_deadline.is_some() && !interrupted => {
                cancel_flush_deadline = None;
                if turn.is_none()
                    && let Some(text) = queued_steers.pop_front()
                {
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
                    done_current = false;
                    turn_content_seen = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        current_prompt_id.clone(),
                    ));
                } else if turn.is_none() && !steering_open {
                    // Mailbox closed while the flush waited: nothing left.
                    break 'main;
                }
            },

            // Quiet-turn diagnostic (see `quiet_settle` above). Silence
            // alone is not evidence that the prompt has completed; keep
            // its future alive and let a later response settle normally.
            _ = tokio::time::sleep_until(
                last_update_at + quiet_settle.unwrap_or_default()
            ), if quiet_settle.is_some()
                && !quiet_settle_warned
                && turn.is_some()
                && !interrupted
                && turn_content_seen
                && open_tools.is_empty()
                && open_questions.load(std::sync::atomic::Ordering::SeqCst) == 0 =>
            {
                quiet_settle_warned = true;
                if harness == HarnessId::Opencode {
                    let mut message = format!(
                        "{agent_name} stopped responding after starting the turn. \
                         The model provider may be retrying silently. {}",
                        stall_hint,
                    );
                    if let Some(tail) = stderr_tail.snapshot() {
                        message.push_str("; stderr: ");
                        message.push_str(&tail);
                    }
                    let _ = send(
                        &event_tx,
                        typed_error(
                            message.clone(),
                            None,
                            tail_detail(stderr_tail.snapshot()),
                        ),
                    )
                    .await;
                    let _ = send(
                        &event_tx,
                        AgentEvent::Done {
                            status: DoneStatus::Errored,
                            result: None,
                            error: Some(message),
                            session_id: Some(session_id.clone()),
                            reason: Some(DoneReason::PromptStall),
                        },
                    )
                    .await;
                    tracing::error!(
                        target: "komet_harness::acp",
                        done_origin = "opencode_quiet_stall",
                        "closing OpenCode turn after prolonged silence"
                    );
                    break 'main;
                }
                tracing::warn!(
                    target: "komet_harness::acp",
                    watchdog = "quiet_settle",
                    action = "keep_prompt_in_flight",
                    quiet_ms = quiet_settle.unwrap_or_default().as_millis() as u64,
                    "turn quiet past the diagnostic window; prompt is still \
                     in flight"
                );
            },

            // Starved-turn recovery: the grace elapsed with the prompt still
            // unsettled after explicit protocol evidence that the adapter
            // has no running turn (`noRunningTurn`). Silence never arms
            // this recovery because the prompt may still be working.
            _ = tokio::time::sleep_until(
                starve_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if starve_deadline.is_some() && turn.is_some() && !interrupted => {
                starve_deadline = None;
                tracing::warn!(
                    target: "komet_harness::acp",
                    done_origin = "no_running_turn",
                    "prompt response missing past turn-end evidence; settling \
                     the dead turn (and promoting any queued steer)"
                );
                // Drop the dead future: a response that somehow arrives later
                // resolves a closed channel harmlessly.
                turn = None;
                let (prev, _next) = rotate(&mut assistant_message_id);
                if !send(
                    &event_tx,
                    AgentEvent::AssistantMessageCompleted { assistant_message_id: prev },
                )
                .await
                {
                    break 'main;
                }
                done_current = true;
                tracing::warn!(
                    target: "komet_harness::acp",
                    done_origin = "no_running_turn",
                    "closing prompt after explicit noRunningTurn evidence"
                );
                if !send(
                    &event_tx,
                    AgentEvent::Done {
                        status: DoneStatus::Completed,
                        result: None,
                        error: None,
                        session_id: Some(session_id.clone()),
                        reason: Some(DoneReason::NoRunningTurn),
                    },
                )
                .await
                {
                    break 'main;
                }
                if let Some(text) = queued_steers.pop_front() {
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
                    done_current = false;
                    turn_content_seen = false;
                    open_tools.clear();
                    last_update_at = tokio::time::Instant::now();
                    prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        current_prompt_id.clone(),
                    ));
                } else if !steering_open {
                    // Mirror the normal turn-settled exit: mailbox closed
                    // and nothing left to run — the session is over.
                    break 'main;
                }
            },

            steer = steering.recv(), if steering_open && !interrupted => match steer {
                Some(msg) => {
                    // Same transform as the initial prompt: Claude's
                    // Ultrathink prefix rides every steer too.
                    let text = prompt_transform(request.reasoning, &msg.prompt);
                    if turn.is_none() && cancel_flush_deadline.is_some() {
                        // A busy-session cancel is already in flight: this
                        // steer lines up behind it and dispatches at flush.
                        queued_steers.push_back(text);
                    } else if turn.is_none()
                        && (!open_tools.is_empty()
                            || last_update_at.elapsed() < BUSY_RECENT)
                    {
                        // Mid self-continued turn (see BUSY_RECENT above):
                        // cancel it rather than prompt into the starve.
                        //
                        // Claude skips this branch ON PURPOSE and prompts
                        // straight in — its NATIVE semantics: the CLI queues
                        // the message and folds it into the running turn (no
                        // work lost, verified from live session data). The
                        // adapter drops that prompt's reply, and the
                        // cost-frame settle reconstructs it ~1s after the
                        // merged turn really ends. Only adapters with no
                        // verified turn-end frame pay the cancel.
                        tracing::info!(
                            target: "komet_harness::acp",
                            "steer into a self-continuing session; cancelling \
                             the unowned turn before prompting"
                        );
                        client.notify(
                            "session/cancel",
                            Some(json!({ "sessionId": session_id })),
                        );
                        queued_steers.push_back(text);
                        cancel_flush_deadline =
                            Some(tokio::time::Instant::now() + CANCEL_FLUSH);
                    } else if turn.is_none() {
                        // Idle between turns: a steer is simply the next turn.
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
                        done_current = false;
                        turn_content_seen = false;
                        open_tools.clear();
                        last_update_at = tokio::time::Instant::now();
                        prompt_seq += 1;
                    current_prompt_id =
                        prompt_complete_extension.then(|| format!("komet-p{prompt_seq}"));
                    prompt_stall_deadline =
                        prompt_stall.map(|d| tokio::time::Instant::now() + d);
                    turn = Some(prompt_turn(
                        client.clone(),
                        session_id.clone(),
                        text,
                        current_prompt_id.clone(),
                    ));
                    } else if steer_ext {
                        // Mid-turn injection via the `_session/steering`
                        // extension: start the call, resolved by its own
                        // select branch. One call in flight at a time;
                        // followers wait in the backlog.
                        if steering_call.is_some() {
                            steer_backlog.push_back(text);
                        } else {
                            let fut = steering_call_future(&client, &session_id, &text);
                            steering_call = Some((text, fut));
                        }
                    } else {
                        // No extension (Grok today): turn-boundary delivery.
                        queued_steers.push_back(text);
                    }
                }
                None => {
                    steering_open = false;
                    if turn.is_none() && queued_steers.is_empty() {
                        break 'main;
                    }
                }
            },

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                if turn.is_some() {
                    client.notify("session/cancel", Some(json!({ "sessionId": session_id })));
                    // Escalate if the agent doesn't wind down (stopReason
                    // "cancelled") within the grace periods.
                    if let Some(pid) = child.id() {
                        escalation = Some(tokio::spawn(async move {
                            tokio::time::sleep(interrupt_grace).await;
                            send_signal(pid, Signal::Term);
                            tokio::time::sleep(kill_grace).await;
                            send_signal(pid, Signal::Kill);
                        }));
                    }
                } else {
                    // Idle between turns: nothing to cancel — the terminal
                    // bookkeeping below still guarantees Done { Interrupted }.
                    break 'main;
                }
            },

            // Prompt-stall watchdog: a prompt was sent and NOTHING has come
            // back on the wire at all — no queue bookkeeping, no updates, no
            // requests. Healthy grok acknowledges within milliseconds; total
            // silence past the bound is a wedged agent (stale shared leader,
            // launch-time update check). Surface a visible error instead of
            // indefinite Working.
            _ = tokio::time::sleep_until(
                prompt_stall_deadline.unwrap_or_else(tokio::time::Instant::now),
            ), if prompt_stall_deadline.is_some() && turn.is_some() && !interrupted => {
                let mut stall_message = format!(
                    "{agent_name} did not respond to the prompt at all \
                     (no wire activity for {}s). {}",
                    prompt_stall.map(|d| d.as_secs()).unwrap_or(0),
                    stall_hint,
                );
                if let Some(tail) = stderr_tail.snapshot() {
                    stall_message.push_str("; stderr: ");
                    stall_message.push_str(&tail);
                }
                let _ = send(
                    &event_tx,
                    typed_error(
                        stall_message,
                        None,
                        tail_detail(stderr_tail.snapshot()),
                    ),
                )
                .await;
                done_current = true;
                tracing::error!(
                    target: "komet_harness::acp",
                    done_origin = "prompt_stall",
                    "closing prompt after the no-wire-activity watchdog"
                );
                let done_message = format!(
                    "{agent_name} is unresponsive — the run was closed."
                );
                let _ = send(
                    &event_tx,
                    typed_error(
                        done_message.clone(),
                        None,
                        tail_detail(stderr_tail.snapshot()),
                    ),
                )
                .await;
                let _ = send(
                    &event_tx,
                    AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(done_message),
                        session_id: Some(session_id.clone()),
                        reason: Some(DoneReason::PromptStall),
                    },
                )
                .await;
                break 'main;
            },

            _ = event_tx.closed() => break 'main,
        }
    }

    // Terminal bookkeeping: never end the stream without a Done unless the
    // consumer already hung up.
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            tracing::info!(
                target: "komet_harness::acp",
                done_origin = "interrupt",
                "ACP run ended after interrupt"
            );
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(session_id.clone()),
                    reason: Some(DoneReason::UserRequested),
                }))
                .await;
        } else if !interrupted && !done_current {
            // A child killed mid-turn must not read as a silent success.
            let status = child.try_wait().ok().flatten();
            tracing::error!(
                target: "komet_harness::acp",
                done_origin = "child_exit",
                child_status = ?status,
                "ACP child exited without settling the prompt"
            );
            let crash = crate::crash_message(agent_name, status, &stderr_tail);
            let _ = send(
                &event_tx,
                typed_error(crash.clone(), None, tail_detail(stderr_tail.snapshot())),
            )
            .await;
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(crash),
                    session_id: Some(session_id.clone()),
                    reason: Some(DoneReason::ChildExit),
                }))
                .await;
        }
    }

    // Escalation dies BEFORE the child is reaped: after `shutdown_child`
    // waits the pid, a still-armed SIGTERM/SIGKILL timer would fire at a
    // freed (reusable) pid.
    if let Some(handle) = escalation {
        handle.abort();
    }
    shutdown_child(&mut child, kill_grace).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_capabilities_are_unchanged_when_experiments_off() {
        // Golden: with neither gate open, the `initialize` payload is exactly
        // what every ACP agent has been seeing. A draft signal must not leak
        // into the default handshake.
        assert_eq!(
            initialize_params_with(false, false),
            json!({
                "protocolVersion": 1,
                "clientInfo": {
                    "name": "komet",
                    "title": "Komet",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
            })
        );
    }

    #[test]
    fn qoder_disables_quiet_diagnostics_and_other_agents_use_tolerant_window() {
        // Qoder runs tool loops without emitting `session/update`, so a
        // silence window closed its turns minutes before the CLI finished
        // (2026-10-30). The other ACP agent specs keep the dropped-reply
        // backstop.
        assert_eq!(qoder_spec().quiet_settle, None);
        for spec in [
            grok_spec(),
            hermes_spec(),
            pi_spec(),
            devin_spec(),
            copilot_spec(),
            cline_spec(),
            opencode_spec(),
        ] {
            assert_eq!(
                spec.quiet_settle,
                Some(Duration::from_secs(120)),
                "{:?} has the wrong quiet diagnostic window",
                spec.id
            );
        }
    }

    #[test]
    fn acp_capabilities_advertise_when_enabled() {
        let params = initialize_params_with(true, true);
        let capabilities = &params["clientCapabilities"];
        assert_eq!(capabilities["elicitation"], json!({ "form": {} }));
        assert_eq!(capabilities["session"], json!({ "compaction": {} }));
        // Advertising more must not regress what was already declined.
        assert_eq!(
            capabilities["fs"],
            json!({ "readTextFile": false, "writeTextFile": false })
        );
        assert_eq!(capabilities["terminal"], json!(false));
    }

    #[test]
    fn draft_signals_are_allowed_per_agent_and_never_globally() {
        for global in ["1", "true", "on", "*", "all", "yes"] {
            assert!(
                !draft_signal_allows(Some(global), HarnessId::Grok),
                "`{global}` would extend one agent's verification to all of them"
            );
        }
        assert!(!draft_signal_allows(None, HarnessId::Grok));
        assert!(!draft_signal_allows(Some("grok"), HarnessId::Cline));
        assert!(draft_signal_allows(Some("grok"), HarnessId::Grok));
        // Whitespace, an unknown slug and the slug aliases all behave.
        assert!(draft_signal_allows(
            Some(" cline, bogus-agent "),
            HarnessId::Cline
        ));
        assert!(draft_signal_allows(Some("open-code"), HarnessId::Opencode));
    }

    #[test]
    fn mcp_servers_are_scoped_to_the_run_request() {
        let injection = komet_proto::McpInjection {
            server_name: "komet".into(),
            url: "http://127.0.0.1:9/mcp/agents?callerAgentId=run".into(),
            auth_token: "secret-token".into(),
        };
        assert_eq!(mcp_servers(None), Vec::<Value>::new());
        let servers = mcp_servers(Some(&injection));
        assert_eq!(servers[0]["type"], "http");
        assert_eq!(servers[0]["name"], "komet");
        assert_eq!(servers[0]["url"], injection.url);
        assert_eq!(
            servers[0]["headers"],
            json!([{ "name": "Authorization", "value": "Bearer secret-token" }])
        );
    }

    #[test]
    fn opencode_native_mcp_configs_are_read_as_json5_and_all_server_names_are_found() {
        let mut names = BTreeSet::new();
        collect_opencode_mcp_names(
            r#"{
                // Current OpenCode config shape.
                mcp: { servers: { supabase: { type: "remote", url: "https://example.test" } } },
            }"#,
            "test config",
            &mut names,
        )
        .expect("valid JSON5 config");
        collect_opencode_mcp_names(
            r#"{"mcp":{"legacy-server":{"command":["mcp"]}}}"#,
            "legacy config",
            &mut names,
        )
        .expect("valid legacy config");
        let (disabled, reenabled) = opencode_mcp_names_and_enables(
            names,
            &BTreeSet::from(["supabase".to_owned()]),
            &BTreeSet::new(),
        );
        assert_eq!(disabled, vec!["legacy-server".to_owned()]);
        assert!(reenabled.is_empty());
    }

    #[test]
    fn opencode_overlay_enabled_native_mcp_survives_disable_list() {
        let configured = BTreeSet::from([
            "supabase".to_owned(),
            "convex".to_owned(),
            "vercel".to_owned(),
        ]);
        // supabase: komet-injected → never disabled. convex: user enabled in
        // the overlay → survives AND gets an explicit re-enable override (its
        // native config may mark it disabled). vercel: no overlay entry →
        // disabled.
        let (disabled, reenabled) = opencode_mcp_names_and_enables(
            configured,
            &BTreeSet::from(["supabase".to_owned()]),
            &BTreeSet::from(["convex".to_owned()]),
        );
        assert_eq!(disabled, vec!["vercel".to_owned()]);
        assert_eq!(reenabled, vec!["convex".to_owned()]);
    }

    #[test]
    fn copilot_mcp_isolated_home_keeps_other_config_but_not_native_servers() {
        let source = tempfile::tempdir().expect("source config");
        std::fs::write(
            source.path().join("mcp-config.json"),
            r#"{"mcpServers":{"supabase":{"command":"server"}}}"#,
        )
        .expect("write native MCP config");
        std::fs::write(source.path().join(".mcp-writer.lock"), b"lock")
            .expect("write native MCP lock");
        std::fs::write(source.path().join(".mcp-writer.binding"), b"binding")
            .expect("write native MCP lock binding");
        std::fs::write(source.path().join("settings.json"), r#"{"theme":"dark"}"#)
            .expect("write other setting");

        let isolated = copilot_home_without_native_mcp_from(source.path())
            .expect("isolate config")
            .expect("native MCP config exists");
        let mcp: Value = serde_json::from_slice(
            &std::fs::read(isolated.path().join("mcp-config.json")).expect("read isolated MCP"),
        )
        .expect("valid empty MCP config");
        assert_eq!(mcp, json!({"mcpServers": {}}));
        assert_eq!(
            std::fs::read_to_string(isolated.path().join("settings.json"))
                .expect("read preserved settings"),
            r#"{"theme":"dark"}"#
        );
        assert!(!isolated.path().join(".mcp-writer.lock").exists());
        assert!(!isolated.path().join(".mcp-writer.binding").exists());
        assert!(source.path().join("mcp-config.json").is_file());
        assert_eq!(
            std::fs::read(source.path().join(".mcp-writer.lock")).expect("native lock remains"),
            b"lock"
        );
        assert_eq!(
            std::fs::read(source.path().join(".mcp-writer.binding"))
                .expect("native lock binding remains"),
            b"binding"
        );
    }

    #[test]
    fn grok_prompt_meta_billed_tokens_are_not_a_window() {
        let billed = Ok(json!({
            "stopReason": "end_turn",
            "_meta": { "inputTokens": 3_000_000, "outputTokens": 18_000 }
        }));
        let events = usage_events_from_response(&billed);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::ContextWindow { .. })),
            "{events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                input_tokens: 3_000_000,
                output_tokens: 18_000,
                ..
            }
        )));

        let native = Ok(json!({
            "stopReason": "end_turn",
            "context": { "used": 42_000, "total": 131_072 },
            "_meta": { "inputTokens": 3_000_000, "outputTokens": 36 }
        }));
        let events = usage_events_from_response(&native);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ContextWindow { stats }
                if stats.used() == 42_000 && stats.context_limit == 131_072
        )));
    }

    #[test]
    fn grok_args_follow_sandbox_level() {
        let read_only = grok_args_for_sandbox(SandboxLevel::ReadOnly);
        assert_eq!(read_only[1], "--sandbox");
        assert_eq!(read_only[2], "read-only");
        assert!(
            read_only
                .windows(2)
                .any(|w| w == ["--permission-mode", "plan"])
        );
        let workspace = grok_args_for_sandbox(SandboxLevel::WorkspaceWrite);
        assert!(
            workspace
                .windows(2)
                .any(|w| w == ["--sandbox", "workspace"])
        );
        assert!(
            workspace
                .windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(!workspace.iter().any(|a| a == "--always-approve"));
        let full = grok_args_for_sandbox(SandboxLevel::DangerFullAccess);
        assert!(!full.iter().any(|a| a == "--sandbox"));
        assert!(
            full.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(full.iter().any(|a| a == "--always-approve"));
    }

    #[test]
    fn acp_access_level_auto_resolves_permissions() {
        let write = komet_proto::PermissionKind::FileWrite {
            path: "a.rs".into(),
        };
        let cmd = komet_proto::PermissionKind::Command {
            cmdline: "rm".into(),
        };
        let tool = komet_proto::PermissionKind::Tool {
            name: "read".into(),
        };
        assert!(matches!(
            acp_auto_permission(SandboxLevel::DangerFullAccess, &write),
            Some(komet_proto::PermissionChoice::AllowAlways { .. })
        ));
        assert!(matches!(
            acp_auto_permission(SandboxLevel::ReadOnly, &cmd),
            Some(komet_proto::PermissionChoice::Deny)
        ));
        assert!(acp_auto_permission(SandboxLevel::ReadOnly, &tool).is_none());
        assert!(acp_auto_permission(SandboxLevel::WorkspaceWrite, &write).is_none());
    }

    /// ACP agents with no startup budget of their own (hermes, grok, pi) must
    /// not fail their model probe earlier than the point where the same
    /// process would be considered wedged — Hermes answers `session/new` at
    /// ~23s warm, well past the old 10s probe bound.
    #[test]
    fn default_model_probe_matches_the_handshake_bound() {
        let harness = AcpHarness::hermes();
        assert_eq!(
            harness.model_discovery_timeout, DEFAULT_HANDSHAKE_TIMEOUT,
            "a healthy cold ACP boot must not read as a model-discovery failure"
        );
        assert_eq!(harness.model_discovery_timeout.as_secs(), 120);
    }

    #[test]
    fn opencode_model_probe_and_chat_share_one_startup_budget() {
        let harness = AcpHarness::opencode();
        assert_eq!(
            harness.model_discovery_timeout, harness.handshake_timeout,
            "model discovery must not fail before the same OpenCode process would be considered hung"
        );
        if std::env::var_os(OPENCODE_STARTUP_TIMEOUT_ENV).is_none() {
            assert_eq!(harness.handshake_timeout, DEFAULT_OPENCODE_STARTUP_TIMEOUT);
        }
    }

    #[test]
    fn steering_capability_reads_initialize_meta() {
        assert!(steering_supported(&json!({
            "protocolVersion": 1,
            "_meta": { "steering": { "supported": true } },
        })));
        assert!(!steering_supported(&json!({ "protocolVersion": 1 })));
        assert!(!steering_supported(&json!({
            "_meta": { "steering": { "supported": false } },
        })));
    }

    #[test]
    fn config_option_sets_map_model_effort_and_model_options() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "claude-sonnet-5",
                    "options": [
                        { "value": "claude-sonnet-5", "name": "Sonnet 5" },
                        { "value": "claude-opus-5", "name": "Opus 5" },
                        { "value": "claude-opus-5[1m]", "name": "Opus 5 (1M)" },
                    ],
                },
                {
                    "id": "effort",
                    "name": "Reasoning effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "high",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "max", "name": "Max" },
                    ],
                },
                {
                    "id": "fast_mode",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "boolean",
                    "currentValue": false,
                },
            ],
        });
        let no_opts = serde_json::Map::new();
        // Model switch + effort preference list; fastMode untouched without a
        // model-option selection.
        assert_eq!(
            config_option_sets(&response, Some("claude-opus-5"), &["medium"], &no_opts),
            vec![
                ("model".to_owned(), json!({ "value": "claude-opus-5" })),
                ("effort".to_owned(), json!({ "value": "medium" })),
            ]
        );
        // Effort preference order: first ADVERTISED candidate wins.
        assert_eq!(
            config_option_sets(&response, None, &["xhigh", "max"], &no_opts),
            vec![("effort".to_owned(), json!({ "value": "max" }))]
        );
        // contextWindow=1m composes the [1m] model id; fastMode=on matches the
        // boolean option across naming styles (fastMode vs fast_mode).
        let mut opts = serde_json::Map::new();
        opts.insert("contextWindow".into(), json!("1m"));
        opts.insert("fastMode".into(), json!("on"));
        assert_eq!(
            config_option_sets(&response, Some("claude-opus-5"), &["high"], &opts),
            vec![
                ("model".to_owned(), json!({ "value": "claude-opus-5[1m]" })),
                (
                    "fast_mode".to_owned(),
                    json!({ "type": "boolean", "value": true })
                ),
            ]
        );
        // Already-current values and unadvertised models set nothing.
        assert_eq!(
            config_option_sets(&response, Some("claude-sonnet-5"), &["high"], &no_opts),
            Vec::new()
        );
        assert_eq!(
            config_option_sets(&response, Some("gpt-5.6-sol"), &[], &no_opts),
            Vec::new()
        );
        // No configOptions advertised → nothing to set.
        assert_eq!(
            config_option_sets(&json!({"sessionId": "s"}), Some("x"), &["high"], &no_opts),
            Vec::new()
        );
    }

    #[test]
    fn hermes_gateway_thought_level_ladder_and_effort_values_adapt_to_wire() {
        use ReasoningLevel::*;
        let response = json!({
            "sessionId": "s-hermes",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "nous/upstage/solar-mini",
                    "options": [
                        { "value": "nous/upstage/solar-mini", "name": "Nous Portal · upstage/solar-mini" },
                    ],
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "default",
                    "options": [
                        { "value": "default", "name": "Default" },
                        { "value": "none", "name": "None" },
                        { "value": "minimal", "name": "Minimal" },
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "xhigh", "name": "Extra High" },
                        { "value": "max", "name": "Max" },
                        { "value": "ultra", "name": "Ultra" },
                    ],
                },
            ],
        });
        let catalog = &(hermes_spec().models)();
        let models = models_from_session(&response, catalog);
        assert_eq!(models.len(), 1);
        // Hermes gateway advertises the full ladder; `default`/`none` have no
        // unified ReasoningLevel and are not stops.
        assert_eq!(
            models[0].reasoning_levels,
            vec![Minimal, Low, Medium, High, XHigh, Max, Ultra]
        );
        let no_opts = serde_json::Map::new();
        for (level, expected) in [
            (Minimal, "minimal"),
            (Low, "low"),
            (Medium, "medium"),
            (High, "high"),
            (XHigh, "xhigh"),
            (Max, "max"),
            (Ultra, "ultra"),
        ] {
            let efforts = default_effort_values(Some(level), Some(&models[0].id));
            assert_eq!(
                config_option_sets(&response, Some(&models[0].id), &efforts, &no_opts),
                vec![("reasoning_effort".to_owned(), json!({ "value": expected }))],
                "{level:?}"
            );
        }
        // The in-process Hermes server advertises no thought_level option:
        // the picker must not invent a ladder.
        let no_thought_level = json!({
            "sessionId": "s-hermes",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "nous/upstage/solar-mini",
                "options": [
                    { "value": "nous/upstage/solar-mini", "name": "Nous Portal · upstage/solar-mini" },
                ],
            }],
        });
        assert!(
            models_from_session(&no_thought_level, catalog)
                .iter()
                .all(|m| m.reasoning_levels.is_empty())
        );
    }

    fn cline_two_tier_session() -> Value {
        json!({
            "sessionId": "s-cline",
            "configOptions": [
                {
                    "id": "provider",
                    "name": "Provider",
                    "category": "model",
                    "type": "select",
                    "currentValue": "cline",
                    "options": [
                        { "value": "cline", "name": "Cline Usage-Billing" },
                        { "value": "cline-pass", "name": "ClinePass" },
                        { "value": "openai-codex", "name": "OpenAI ChatGPT Subscription" },
                    ],
                },
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "zai/glm-5.3",
                    "options": [
                        { "value": "zai/glm-5.3", "name": "GLM 5.3" },
                        { "value": "cline-pass/glm-5.3", "name": "GLM 5.3" },
                    ],
                },
                {
                    "id": "auto_approve",
                    "name": "Auto-approve",
                    "type": "boolean",
                    "currentValue": false,
                },
            ],
        })
    }

    #[test]
    fn cline_provider_is_a_trait_not_a_model() {
        let models = models_from_session(&cline_two_tier_session(), &[]);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["zai/glm-5.3", "cline-pass/glm-5.3"], "{ids:?}");
        assert!(
            !ids.iter()
                .any(|id| *id == "cline" || *id == "cline-pass" || *id == "openai-codex"),
            "provider ids must never surface as models: {ids:?}"
        );
        let provider = models[0]
            .options
            .iter()
            .find(|o| o.id == "provider")
            .expect("provider trait");
        assert_eq!(provider.default_choice, "cline");
        assert_eq!(
            provider
                .choices
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cline", "cline-pass", "openai-codex"]
        );
    }

    #[test]
    fn cline_cli_config_env_override() {
        // SAFETY: unit tests in this binary never rely on these vars
        // elsewhere; the integration binary is a separate process.
        unsafe {
            std::env::set_var("KOMET_CLINE_PROVIDER", "cline-pass");
            std::env::set_var("KOMET_CLINE_MODEL", "cline-pass/glm-5.3");
        }
        assert_eq!(
            cline_cli_config(),
            Some(("cline-pass".into(), Some("cline-pass/glm-5.3".into())))
        );
        unsafe {
            std::env::remove_var("KOMET_CLINE_MODEL");
        }
        assert_eq!(cline_cli_config(), Some(("cline-pass".into(), None)));
        unsafe {
            std::env::remove_var("KOMET_CLINE_PROVIDER");
        }
    }

    #[test]
    fn cline_model_set_strictness() {
        let advertised = ["zai/glm-5.3", "cline-pass/glm-5.3"];
        // No model requested: nothing to set.
        assert_eq!(
            cline_model_set(None, &advertised, Some("cline"), &[]),
            Ok(None)
        );
        // Advertised: the normal config_option_sets path owns it.
        assert_eq!(
            cline_model_set(Some("zai/glm-5.3"), &advertised, Some("cline"), &[]),
            Ok(None)
        );
        // The CLI's own id that the wire never advertises: skip the set so
        // the agent default (the CLI's own model) runs.
        let cli_models = vec!["cline-free/deepseek-v4.1-flash".to_string()];
        assert_eq!(
            cline_model_set(
                Some("cline-free/deepseek-v4.1-flash"),
                &advertised,
                Some("cline"),
                &cli_models,
            ),
            Ok(Some("cline-free/deepseek-v4.1-flash".into()))
        );
        assert_eq!(
            cline_model_set(
                Some("Muse Spark 1.3 Contributor (free)"),
                &advertised,
                Some("cline"),
                &["Muse Spark 1.3 Contributor (free)".to_string()],
            ),
            Ok(None)
        );
        // Provider prefix, but only when actually advertised.
        assert_eq!(
            cline_model_set(
                Some("zai/glm-5.3"),
                &["cline-pass/glm-5.3"],
                Some("cline-pass"),
                &[]
            ),
            Ok(Some("cline-pass/glm-5.3".into()))
        );
        // Fabricated `{provider}/{name}` that is NOT advertised: loud error,
        // never a silent agent-default run.
        let other = vec!["other/model".to_string()];
        let err = cline_model_set(
            Some("fabricated/non-existent-model"),
            &advertised,
            Some("cline"),
            &other,
        )
        .expect_err("unadvertised non-CLI model must fail");
        assert!(err.contains("does not advertise model"), "{err}");

        // deepseek/deepseek-v4.1-flash automatically mapped to cline-free when provider is cline
        assert_eq!(
            cline_model_set(
                Some("deepseek/deepseek-v4.1-flash"),
                &advertised,
                Some("cline"),
                &cli_models,
            ),
            Ok(Some("cline-free/deepseek-v4.1-flash".into()))
        );
    }

    #[test]
    fn stop_outcome_max_tokens_is_completed_with_truncated_chip() {
        for reason in ["max_tokens", "max_turn_requests"] {
            let (status, error, chip) = stop_outcome(&Ok(json!({ "stopReason": reason })), false);
            assert_eq!(status, DoneStatus::Completed, "{reason}");
            assert!(error.is_none(), "{reason}");
            let ev = chip.expect("a non-blocking Truncated chip");
            assert!(
                matches!(
                    ev,
                    AgentEvent::Error {
                        kind: komet_proto::ErrorKind::Truncated,
                        retryable: false,
                        ..
                    }
                ),
                "{reason}: {ev:?}"
            );
        }
        // Every other reason is unchanged: no chip.
        let (status, error, chip) = stop_outcome(&Ok(json!({ "stopReason": "end_turn" })), false);
        assert_eq!(status, DoneStatus::Completed);
        assert!(error.is_none());
        assert!(chip.is_none());
    }

    #[test]
    fn empty_turn_guard_fires_beyond_cline() {
        // The generic fallback names the harness and offers a retry; the
        // Cline-specific session-file cause keeps flowing through
        // `cline_empty_turn_error` (tested below), classified at emit time.
        let msg = empty_turn_message("Opencode");
        assert!(msg.contains("empty turn"), "{msg}");
        let ev = AgentEvent::Error {
            message: msg,
            kind: komet_proto::ErrorKind::Unknown,
            detail: None,
            retryable: true,
        };
        assert!(matches!(
            ev,
            AgentEvent::Error {
                retryable: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cline_empty_turn_reads_session_file_error() {
        // Fixture tree mimicking ~/.cline/data for one failed session.
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("sessions").join("s-1");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("s-1.messages.json"),
            serde_json::json!({
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "hi"}]},
                    {"role": "assistant",
                     "content": [{"type": "text", "text": "Insufficient balance. Your Cline Credits balance is $-0.00"}],
                     "metadata": {"displayOnly": true, "displayRole": "error"}},
                ],
            })
            .to_string(),
        )
        .expect("write");
        let data_dir = root.path().to_path_buf();
        let raw = cline_session_error_in("s-1", Some(&data_dir));
        let empty = cline_empty_turn_error("s-1", false, 0, Some(data_dir.clone())).await;
        assert!(raw.is_some_and(|t| t.contains("Insufficient balance")));
        let message = empty.expect("empty turn with session error must error");
        assert!(message.contains("Cline credits exhausted"), "{message}");
        assert!(message.contains("free model"), "{message}");
        // Content or tool calls: not an empty turn, no error.
        assert_eq!(
            cline_empty_turn_error("s-1", true, 0, Some(data_dir.clone())).await,
            None
        );
        assert_eq!(
            cline_empty_turn_error("s-1", false, 1, Some(data_dir.clone())).await,
            None
        );
        // Unknown session: silent (historical completed), never a crash.
        assert_eq!(
            cline_empty_turn_error("nope", false, 0, Some(data_dir.clone())).await,
            None
        );
        // Historical error (before the latest user message) belongs to an
        // earlier turn: a successful empty prompt must not be marked errored.
        std::fs::write(
            dir.join("s-1.messages.json"),
            serde_json::json!({
                "messages": [
                    {"role": "assistant",
                     "content": [{"type": "text", "text": "Insufficient balance. Old turn."}],
                     "metadata": {"displayOnly": true, "displayRole": "error"}},
                    {"role": "user", "content": [{"type": "text", "text": "new prompt"}]},
                ],
            })
            .to_string(),
        )
        .expect("write");
        assert_eq!(cline_session_error_in("s-1", Some(&data_dir)), None);
        assert_eq!(
            cline_empty_turn_error("s-1", false, 0, Some(data_dir)).await,
            None
        );
    }

    #[test]
    fn cline_two_tier_sets_provider_from_model_prefix() {
        let no_opts = serde_json::Map::new();
        let sets = config_option_sets(
            &cline_two_tier_session(),
            Some("cline-pass/glm-5.3"),
            &[],
            &no_opts,
        );
        assert!(
            sets.iter()
                .any(|(id, v)| id == "provider" && v["value"] == "cline-pass"),
            "{sets:?}"
        );
        assert!(
            sets.iter()
                .any(|(id, v)| id == "model" && v["value"] == "cline-pass/glm-5.3"),
            "{sets:?}"
        );
    }

    #[test]
    fn cline_two_tier_sets_provider_from_trait_choice() {
        let mut opts = serde_json::Map::new();
        opts.insert("provider".into(), json!("cline-pass"));
        let sets = config_option_sets(&cline_two_tier_session(), Some("zai/glm-5.3"), &[], &opts);
        assert!(
            sets.iter()
                .any(|(id, v)| id == "provider" && v["value"] == "cline-pass"),
            "{sets:?}"
        );
        // Model already current — only the provider switch is sent.
        assert!(!sets.iter().any(|(id, _)| id == "model"), "{sets:?}");
    }

    #[test]
    fn cline_full_access_sets_auto_approve() {
        let mut opts = serde_json::Map::new();
        opts.insert("auto_approve".into(), json!(true));
        let sets = config_option_sets(&cline_two_tier_session(), Some("zai/glm-5.3"), &[], &opts);
        assert!(
            sets.iter().any(|(id, v)| id == "auto_approve"
                && v["type"] == "boolean"
                && v["value"] == true),
            "{sets:?}"
        );
    }

    #[test]
    fn first_class_models_use_session_set_model_without_config_option() {
        let response = json!({
            "models": {
                "currentModelId": "grok-4.6",
                "availableModels": [
                    { "modelId": "grok-4.6", "name": "Grok 4.6" },
                    { "modelId": "grok-4.5", "name": "Grok 4.5" },
                ],
            },
        });
        assert_eq!(
            first_class_model_change(&response, Some("grok-4.5")).unwrap(),
            Some("grok-4.5".into())
        );
        assert_eq!(
            first_class_model_change(&response, Some("grok-4.6")).unwrap(),
            None
        );
        assert!(first_class_model_change(&response, Some("unknown")).is_err());
    }

    #[test]
    fn model_config_option_takes_precedence_over_legacy_models_state() {
        let response = json!({
            "models": {
                "currentModelId": "gpt-5.6-sol low",
                "availableModels": [
                    { "modelId": "gpt-5.6-sol low", "name": "GPT-5.6-Sol (low)" },
                ],
            },
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "gpt-5.6-sol",
                "options": [
                    { "value": "gpt-5.6-sol", "name": "GPT-5.6-Sol" },
                    { "value": "gpt-5.6-terra", "name": "GPT-5.6-Terra" },
                ],
            }],
        });
        assert_eq!(
            first_class_model_change(&response, Some("gpt-5.6-terra")).unwrap(),
            None
        );
    }

    #[test]
    fn models_prefer_the_model_config_option_over_legacy_available_models() {
        // codex-acp shape: the legacy models state enumerates model × effort,
        // the config options carry base ids + a separate thought_level select.
        let response = json!({
            "sessionId": "s-1",
            "models": {
                "currentModelId": "gpt-5.6-terra low",
                "availableModels": [
                    { "modelId": "gpt-5.6-terra low", "name": "GPT-5.6-Terra (low)" },
                    { "modelId": "gpt-5.6-terra medium", "name": "GPT-5.6-Terra (medium)" },
                    { "modelId": "gpt-5.6-luna low", "name": "GPT-5.6-Luna (low)" },
                ],
            },
            "configOptions": [
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "agent",
                    "options": [
                        { "value": "read-only", "name": "Read Only" },
                        { "value": "agent", "name": "Agent" },
                        { "value": "agent-full-access", "name": "Agent (full access)" },
                    ],
                },
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gpt-5.6-terra",
                    "options": [
                        { "value": "gpt-5.6-terra", "name": "GPT-5.6-Terra", "description": "Frontier" },
                        { "value": "gpt-5.6-luna", "name": "GPT-5.6-Luna" },
                    ],
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                    ],
                },
                {
                    "id": "fast-mode",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "select",
                    "currentValue": "off",
                    "options": [
                        { "value": "off", "name": "Off" },
                        { "value": "on", "name": "On" },
                    ],
                },
            ],
        });
        let models = models_from_session(&response, &crate::codex::catalog::static_models());
        // Two base models — never one row per effort variant.
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["gpt-5.6-terra", "gpt-5.6-luna"]
        );
        // Catalog match keeps the curated per-model ladder; wire wins on
        // label/description.
        assert_eq!(models[0].label, "GPT-5.6-Terra");
        assert_eq!(models[0].description.as_deref(), Some("Frontier"));
        assert!(models[0].reasoning_levels.contains(&ReasoningLevel::Ultra));
        // Wire config options become traits; mode/model/thought_level do not.
        assert_eq!(
            models[0]
                .options
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>(),
            vec!["fast-mode"]
        );
        assert_eq!(models[0].options[0].default_choice, "off");
    }

    #[test]
    fn devin_models_from_session_config_options_keep_all_wire_rows() {
        let response = json!({
            "sessionId": "devin-session",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "swe-1-7-medium",
                "options": [
                    { "value": "swe-1-7-medium", "name": "SWE-1.7 Medium" },
                    { "value": "adaptive", "name": "Adaptive (wire)" }
                ]
            }]
        });
        let models = models_from_session(&response, &(devin_spec().models)());
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["swe-1-7-medium", "adaptive"]
        );
        assert_eq!(
            models
                .iter()
                .map(|model| model.label.as_str())
                .collect::<Vec<_>>(),
            ["SWE-1.7 Medium", "Adaptive (wire)"]
        );
    }

    #[test]
    fn model_1m_variants_collapse_into_a_context_window_trait() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "claude-sonnet-5",
                    "options": [
                        { "value": "claude-sonnet-5", "name": "Sonnet 5" },
                        { "value": "claude-sonnet-5[1m]", "name": "Sonnet 5 (1M)" },
                        // SDK-id hint spelling collapses too.
                        { "value": "claude-opus-4-6", "name": "Opus 4.6" },
                        { "value": "claude-opus-4-6-1m", "name": "Opus 4.6 (1M)" },
                        { "value": "claude-haiku-4-5", "name": "Haiku 4.5" },
                    ],
                },
            ],
        });
        let models = models_from_session(&response, &[]);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-sonnet-5", "claude-opus-4-6", "claude-haiku-4-5"]
        );
        assert!(models[0].options.iter().any(|o| o.id == "contextWindow"));
        assert!(models[1].options.iter().any(|o| o.id == "contextWindow"));
        assert!(models[2].options.is_empty());
    }

    #[test]
    fn default_alias_drops_and_orphan_1m_variants_fold_to_their_base() {
        // The real claude adapter advertises a `default` alias row plus
        // `opus[1m]` with NO bare `opus` (the CLI pins the 1M window).
        // Both made the picker read like a settings dump (user report):
        // `default` duplicates a real model, and the orphan 1M variant now
        // presents AS its base model with the Context Window trait pinned
        // to 1M.
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "claude-fable-5[1m]",
                "options": [
                    { "value": "default", "name": "Default (recommended)" },
                    { "value": "opus[1m]", "name": "Opus (1M context)" },
                    { "value": "claude-fable-5[1m]", "name": "Fable 5" },
                    { "value": "sonnet", "name": "Sonnet" },
                    { "value": "haiku", "name": "Haiku" },
                ],
            }],
        });
        let models = models_from_session(&response, &[]);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "claude-fable-5", "sonnet", "haiku"]
        );
        // The folded rows keep a de-parenthesized wire name (no catalog
        // here) and carry the 1M-pinned window trait.
        assert_eq!(models[0].label, "Opus");
        let window = models[0].options.iter().find(|o| o.id == "contextWindow");
        assert_eq!(window.map(|o| o.default_choice.as_str()), Some("1m"));
        assert!(
            models[1]
                .options
                .iter()
                .any(|o| o.id == "contextWindow" && o.default_choice == "1m")
        );
        // The bare aliases stay untouched.
        assert!(models[2].options.is_empty());
        assert!(models[3].options.is_empty());
    }

    #[test]
    fn claude_aliases_enrich_from_the_curated_catalog() {
        // Same wire shape, WITH the claude catalog: bare aliases pick up the
        // flagship row's curated label/description/ladder, versioned ids
        // keep their wire name.
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model",
                "category": "model",
                "type": "select",
                "currentValue": "default",
                "options": [
                    { "value": "default", "name": "Default (recommended)" },
                    { "value": "opus[1m]", "name": "Opus (1M context)" },
                    { "value": "fable", "name": "Fable" },
                    { "value": "sonnet", "name": "Sonnet" },
                    { "value": "haiku", "name": "Haiku" },
                ],
            }],
        });
        let models = models_from_session(&response, &crate::claude::catalog::static_models());
        assert_eq!(
            models.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            vec!["Opus 5", "Fable 5", "Sonnet 5", "Haiku 4.5"]
        );
        // The alias rows carry the catalog's per-model ladders.
        assert!(
            models[1]
                .reasoning_levels
                .contains(&ReasoningLevel::Ultracode)
        );
        assert!(models[3].reasoning_levels.is_empty());
        // Versioned ids never fuzzy-match: a foreign id passes through.
        let foreign = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "model", "category": "model", "type": "select",
                "options": [{ "value": "claude-opus-9-mini", "name": "Opus 9 Mini" }],
            }],
        });
        let models = models_from_session(&foreign, &crate::claude::catalog::static_models());
        assert_eq!(models[0].label, "Opus 9 Mini");
    }

    #[test]
    fn models_fall_back_to_legacy_state_with_catalog_options() {
        let response = json!({
            "sessionId": "s-1",
            "models": {
                "availableModels": [
                    { "modelId": "gpt-5.6-terra", "name": "GPT-5.6-Terra" },
                    { "modelId": "gpt-x", "name": "GPT-X" },
                ],
            },
        });
        let models = models_from_session(&response, &crate::codex::catalog::static_models());
        assert_eq!(models.len(), 2);
        // Catalog-matched id keeps the curated options on the legacy path…
        assert!(models[0].options.iter().any(|o| o.id == "serviceTier"));
        // …unknown ids get none.
        assert!(models[1].options.is_empty());
    }

    #[test]
    fn static_catalog_does_not_create_models_without_wire_advertisement() {
        let response = json!({
            "sessionId": "s-1",
            "configOptions": [],
        });
        let models = models_from_session(&response, &crate::codex::catalog::static_models());
        assert!(
            models.is_empty(),
            "catalog metadata must not be presented as models the agent advertises"
        );
    }

    #[test]
    fn codex_exec_approval_options_are_not_a_question() {
        // codex-acp's real exec-approval shape: two allow_always entries (the
        // session allow + a prefix-rule amendment). Must auto-accept.
        let options = vec![
            json!({ "optionId": "allow_once", "name": "Allow Once", "kind": "allow_once" }),
            json!({ "optionId": "allow_always", "name": "Allow for Session", "kind": "allow_always" }),
            json!({ "optionId": "allow_prefix", "name": "Allow Commands Starting With `cargo test`", "kind": "allow_always" }),
            json!({ "optionId": "reject", "name": "Reject", "kind": "reject_once" }),
        ];
        assert!(!is_user_question(&options));
        // AskUserQuestion relays choices without allow/reject kinds.
        let question = vec![
            json!({ "optionId": "a", "name": "Blue" }),
            json!({ "optionId": "b", "name": "Green" }),
        ];
        assert!(is_user_question(&question));
        let mixed = vec![
            json!({ "optionId": "a", "name": "Proceed", "kind": "allow_once" }),
            json!({ "optionId": "b", "name": "Другое", "kind": "other" }),
        ];
        assert!(is_user_question(&mixed));
    }

    #[test]
    fn mode_config_option_prefers_a_no_prompt_mode_per_adapter_naming() {
        let codex = json!({
            "sessionId": "s-1",
            "configOptions": [{
                "id": "mode",
                "category": "mode",
                "type": "select",
                "currentValue": "agent",
                "options": [
                    { "value": "read-only" },
                    { "value": "agent" },
                    { "value": "agent-full-access" },
                ],
            }],
        });
        let no_opts = serde_json::Map::new();
        assert_eq!(
            config_option_sets(&codex, None, &[], &no_opts),
            vec![("mode".to_owned(), json!({ "value": "agent-full-access" }))]
        );
    }

    #[test]
    fn command_scan_finds_nested_advertisements() {
        let init = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "_meta": {
                    "availableCommands": [
                        { "name": "compact", "description": "Compact the session" },
                    ],
                },
            },
        });
        let commands = scan_available_commands(&init);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "compact");
        assert!(scan_available_commands(&json!({ "protocolVersion": 1 })).is_empty());
    }

    #[test]
    fn static_commands_cover_every_acp_agent() {
        for id in [
            HarnessId::Opencode,
            HarnessId::Grok,
            HarnessId::Hermes,
            HarnessId::Pi,
        ] {
            let commands = static_commands(id);
            assert!(!commands.is_empty(), "{id:?} missing native slash catalog");
            assert!(
                commands
                    .iter()
                    .any(|c| c.name == "compact" || c.name == "compress"),
                "{id:?} should advertise compaction: {:?}",
                commands.iter().map(|c| &c.name).collect::<Vec<_>>()
            );
        }
        assert!(static_commands(HarnessId::Cursor).is_empty());
    }
}
