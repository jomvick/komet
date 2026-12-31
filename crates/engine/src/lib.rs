//! komet-engine — the headless backend: sessions engine, doc host + command executor,
//! run journal + crash recovery, and the IPC RPC server.
//!
//! Spec: ARCHITECTURE.md §5 and docs/research/feature-inventory.md §3. M2 surface:
//! sessions + docs + commands + minimal IPC. Terminals, repos/diffs, uploads, auth,
//! agent accounts, and the device-room host land in later milestones.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
pub use komet_proto::{EngineInfo, HarnessId, Namespace, WorkspaceScope};
use komet_rpc::{RpcError, RpcReply, RpcService, methods};

pub mod agent_accounts;
pub mod auth;
pub mod automation_monitor;
pub mod automation_store;
pub mod automations;
pub mod browser_bridge;
pub mod chat2_host;
pub mod composio;
pub mod crash_shield;
pub mod custom_acp;
pub mod diff_sync;
pub mod doc_host;
pub mod env_hosts;
pub mod environments;
pub mod harness_cli;
pub mod instance_lock;
pub mod local_import;
pub mod mcp;
pub mod memory;
pub mod orchestrator;
pub mod profile;
pub mod project_transfer;
pub mod registry;
pub mod repos;
pub mod rpc;
pub mod run_journal;
pub mod sessions;
pub mod spaces;
pub mod terminals;
pub mod titles;
pub mod uploads;
pub mod usage;
pub mod usage_local;
pub mod usage_pricing;
pub mod usage_readers;
pub mod usage_sources;
pub mod vault;
pub mod workspace_files;
pub mod workspace_host;
pub mod workspace_runtime;

pub use agent_accounts::{AgentAccounts, AgentAccountsConfig, CliProviderFiles, UsageMode};
pub use auth::{Auth, AuthConfig};
pub use automation_store::{
    AutomationService, AutomationStore, AutomationStoreError, RunRequestOutcome, TargetClaim,
};
pub use diff_sync::{
    CheckoutDiffSync, DiffFileTextPair, DiffSidecar, DiffSnapshot, TurnSnapshot,
    capture_commit_diff, capture_diff, capture_diff_against, capture_turn_diff, merge_base,
    read_diff_file_text, snapshot_tree, working_diff_base,
};
pub use doc_host::{ChatDocHandle, DocHost, DocHostConfig, SyncConfig};
pub use env_hosts::{EnvAddError, EnvHosts};
pub use environments::{AddOutcome, EnvStoreError, EnvironmentStore};
pub use instance_lock::InstanceLock;
pub use komet_proto::SyncStatus;
pub use profile::EngineProfile;
pub use registry::{HarnessDescriptor, HarnessRegistry, default_registry};
pub use repos::{CheckoutIdentity, Repos, worktree_branch_from_title};
pub use rpc::EngineRpc;
pub use run_journal::{JournalError, RunJournal};
pub use sessions::{JournaledEvent, SessionsEngine, SteerOutcome};
pub use spaces::SpacesSync;
pub use terminals::{TerminalDelta, TerminalScreen, TerminalTail, Terminals};
pub use titles::TitleGenerator;
pub use uploads::{AttachmentChunk, Uploads};
pub use usage::{QuotaSample, TurnUsage, UsageStore};
pub use workspace_files::{WorkspaceFiles, WorkspaceFilesError};
pub use workspace_host::{
    DEFAULT_ORG_ID, DEFAULT_USER_ID, WORKSPACE_DOC_ID, WorkspaceHost, WorkspaceHostConfig,
};

pub(crate) const LEGACY_UNKNOWN_DEVICE_NAME: &str = "unknown-device";

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("doc: {0}")]
    Doc(#[from] komet_doc::DocError),
    #[error("journal: {0}")]
    Journal(#[from] run_journal::JournalError),
    #[error("store: {0}")]
    Store(#[from] komet_sync::StoreError),
    #[error("harness: {0}")]
    Harness(#[from] komet_harness::HarnessError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

/// Epoch millis now — the doc/journal timestamp base.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Data directory (default `~/.komet`, dev `~/.komet-dev`).
    pub data_dir: PathBuf,
    /// Edge base URL.
    pub edge_url: String,
    /// Optional development identity override. It is not the sync bearer; the
    /// server credential is `sync_token`.
    pub edge_token: Option<String>,
    /// Localhost IPC port for the UI.
    pub ipc_port: u16,
    /// Harness for doc-command runs on chats without a workspace `config` row.
    pub default_harness: HarnessId,
    /// Workspace-doc org (`ws/{orgId}` room). `None` = `$KOMET_ORG_ID` or the dev default.
    pub org_id: Option<String>,
    pub sync_token: Option<String>,
}

/// The assembled engine core — also constructible without the IPC server for tests
/// and the in-process (headed) mode.
pub struct EngineCore {
    pub sessions: SessionsEngine,
    pub doc_host: DocHost,
    pub workspace: WorkspaceHost,
    pub registry: Arc<HarnessRegistry>,
    pub mcp_registry: Arc<crate::mcp::McpRegistry>,
    pub mcp_secrets: Arc<crate::mcp::McpSecretStore>,
    pub repos: Repos,
    pub workspace_files: WorkspaceFiles,
    pub terminals: Terminals,
    pub diff_sync: CheckoutDiffSync,
    pub spaces_sync: SpacesSync,
    pub uploads: Uploads,
    pub agent_accounts: AgentAccounts,
    /// Local, unsynced usage history behind Settings › Usage.
    pub usage: Arc<UsageStore>,
    /// Device-local automation definitions and durable run records.
    pub automations: Arc<AutomationService>,
    /// Durable planner/executor status and task-to-child mapping.
    pub orchestrator: orchestrator::OrchestratorStore,
    /// Local, unsynced project-memory index (issue #78); `None` when the
    /// store failed to open.
    pub memory: Option<Arc<crate::memory::MemoryIndexer>>,
    /// Remote environments: their own docs stores, registry rooms and tokens.
    pub envs: Arc<EnvHosts>,
    pub device_id: String,
    harness_cli_checker: harness_cli::HarnessCliChecker,
    /// Local→synced profile import (account-scoped runtimes only).
    pub local_import: Option<local_import::LocalImporter>,
    /// Project-transfer staging (`ProjectTransfer*`): archives and imports land
    /// under `<data_dir>/transfers/` and never in a project folder directly.
    pub transfers: Arc<project_transfer::TransferStore>,
    workspace_scope: WorkspaceScope,
    /// Auth service (attached by [`Engine::run`]; a lazy dev-mode instance otherwise).
    auth: std::sync::Mutex<Option<Auth>>,
    /// Peer link cache for `targetDeviceId` routing (attached when edge+auth are ready).
    links: std::sync::Mutex<Option<Arc<komet_rpc::LinkCache>>>,
    /// Release checker (attached by [`Engine::assemble_runtime`]) — the
    /// UpdateStatus stream + ApplyUpdate.
    updater: std::sync::Mutex<Option<komet_update::Updater>>,
    /// The updater's token-change wake forwarder — owned so shutdown can end it.
    updater_wake: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Exclusive data-dir lock — held for the engine's lifetime (single-instance).
    _instance_lock: InstanceLock,
}

impl EngineCore {
    /// Open stores under `data_dir`, wire sessions ⇄ doc host ⇄ workspace host, and
    /// recover stale journals from a previous crash. Identity comes from
    /// `$KOMET_ORG_ID` / `$KOMET_USER_ID` (dev defaults `dev-org` / `dev-user`);
    /// use [`Self::assemble_with_identity`] to pass one explicitly.
    pub fn assemble(
        data_dir: &Path,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<SyncConfig>,
    ) -> Result<Self, EngineError> {
        let org_id = env_or("KOMET_ORG_ID", DEFAULT_ORG_ID);
        let user_id = env_or("KOMET_USER_ID", DEFAULT_USER_ID);
        let profile = crate::profile::adopt_legacy_store(EngineProfile::development(
            data_dir, &org_id, &user_id,
        ));
        Self::assemble_with_profile(profile, registry, default_harness, edge)
    }

    pub fn assemble_with_identity(
        data_dir: &Path,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<SyncConfig>,
        org_id: &str,
        user_id: &str,
    ) -> Result<Self, EngineError> {
        let profile = EngineProfile::synced(data_dir, org_id, user_id);
        Self::assemble_with_profile(profile, registry, default_harness, edge)
    }

    /// Assemble the engine against one resolved, immutable workspace profile.
    pub fn assemble_with_profile(
        profile: EngineProfile,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<SyncConfig>,
    ) -> Result<Self, EngineError> {
        let data_dir = profile.device_root();
        std::fs::create_dir_all(data_dir)?;
        // Single-instance guard: two engines on one data dir would race the
        // SQLite snapshots + journals. Taken before any store opens or the IPC
        // port binds; held (and kernel-released on crash) for the engine's life.
        let lock = InstanceLock::acquire(data_dir)?;
        Self::assemble_with_profile_locked(profile, registry, default_harness, edge, lock)
    }

    /// Assemble against a pre-acquired [`InstanceLock`]. The headed app takes
    /// the lock before binding the IPC port so the listener owner and the
    /// data-dir owner cannot diverge when several viewports bootstrap at once.
    pub fn assemble_with_profile_locked(
        profile: EngineProfile,
        registry: Arc<HarnessRegistry>,
        default_harness: HarnessId,
        edge: Option<SyncConfig>,
        lock: InstanceLock,
    ) -> Result<Self, EngineError> {
        let assembly_start = std::time::Instant::now();
        let data_dir = profile.device_root();
        std::fs::create_dir_all(data_dir)?;
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "created data dir"
        );
        // Crash shield first: report a previous crashed run (and clear its
        // marker) before any store opens, then arm the panic hook. Every
        // construction path funnels through here.
        crash_shield::install(data_dir);
        // OS network-path monitor (macOS NWPathMonitor; no-op elsewhere): the
        // instant the path returns, every parked reconnect backoff redials —
        // daemon and embedded mode funnel through this assembly.
        komet_sync::net_path::spawn_path_monitor();
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "crash shield installed"
        );
        let legacy_uploads_root = profile.claim_legacy_uploads_root()?;
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "legacy uploads claimed"
        );
        let device_id = load_or_create_device_id(data_dir)?;
        // Settings › Usage history: local and unsynced, 180-day rolling retention.
        let usage = Arc::new(UsageStore::open(profile.store_root())?);
        // Backfill measured tokens from the run journals once: turns recorded
        // before this index existed would otherwise read as "no usage".
        match usage.import_journals_once(&profile.store_root().join("journals")) {
            Ok(0) => {}
            Ok(imported) => tracing::info!(imported, "usage journal backfill"),
            Err(err) => {
                tracing::warn!(error = %err, "usage journal backfill failed")
            }
        }
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "device id loaded"
        );
        // This device's harness enablement (Settings → Agents) rides the
        // engine data dir — per-device, like the CLI installs it gates.
        registry.load_prefs(data_dir);
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "registry prefs loaded"
        );
        // Persistent model discovery cache: the picker renders instantly on
        // boot instead of re-probing every agent (opencode's cold Node boot
        // measured ~13s under the app's 4-way boot prefetch).
        registry.load_models_cache(data_dir);
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "models cache loaded"
        );
        // Boot refresh: revalidate the persisted models for every offered
        // harness with an installed CLI (except Mock) in the background, two
        // at a time. Never blocks boot; a failed probe keeps the prior cache.
        // Held back by the same grace as on-demand refreshes (registry):
        // the probes spawn agent CLIs (Node, Rust) and on a small machine
        // they starve the UI's GPU/window init when launched the instant the
        // engine comes up. The picker already has the persisted cache; fresh
        // catalogs can land once the window is on screen.
        const BOOT_WARM_GRACE: std::time::Duration = crate::registry::BOOT_MODEL_GRACE;
        {
            let reg = registry.clone();
            // `descriptors()` probes every CLI (login-shell PATH capture, which
            // can block for seconds on a cold shell, plus filesystem stats):
            // resolve the ids after the grace, off the boot path.
            let warm = async move {
                tokio::time::sleep(BOOT_WARM_GRACE).await;
                let ids: Vec<HarnessId> = reg
                    .descriptors()
                    .into_iter()
                    .filter(|d| {
                        d.installed
                            && d.id != HarnessId::Mock
                            && crate::registry::descriptor_enabled(d)
                    })
                    .map(|d| d.id)
                    .collect();
                reg.warm_models_cache(ids).await;
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    std::mem::drop(handle.spawn(warm));
                }
                Err(_) => {
                    // No ambient runtime (tests, one-shot tools): an isolated
                    // thread with its own current-thread runtime instead.
                    let _ = std::thread::Builder::new()
                        .name("models-warm".into())
                        .spawn(move || {
                            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            {
                                rt.block_on(warm);
                            }
                        });
                }
            }
        }
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "models warm scheduled"
        );
        let journal = Arc::new(RunJournal::open(profile.store_root().join("journals"))?);
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "journal opened"
        );
        // The workspace needs a handle too: a chat's journal (its transcript and
        // its auto-resume budget) dies with the chat row, wherever the delete
        // comes from — RPC, space cascade, or the orphan sweep.
        let workspace_journal = journal.clone();
        let mcp_registry = Arc::new(crate::mcp::McpRegistry::load(data_dir).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "mcp registry load failed, starting empty");
            crate::mcp::McpRegistry::empty(data_dir)
        }));
        let mcp_secrets = Arc::new(crate::mcp::McpSecretStore::new(
            data_dir.join("mcp-secrets.json"),
        ));
        let memory_journal = journal.clone();
        let sessions = SessionsEngine::new(
            device_id.clone(),
            journal,
            registry.clone(),
            mcp_registry.clone(),
            mcp_secrets.clone(),
        );
        let device_name = local_device_name(&device_id);
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "device name resolved"
        );
        let runtime = crate::workspace_runtime::WorkspaceRuntime::open(
            profile.store_root(),
            &device_id,
            device_name.clone(),
            profile.org_id(),
            profile.user_id(),
            default_harness,
            edge.clone(),
            true,
        )?;
        tracing::info!(
            elapsed_ms = assembly_start.elapsed().as_millis(),
            "workspace runtime opened"
        );
        let store = runtime.store.clone();
        let store_for_import = store.clone();
        let doc_host = runtime.doc_host;
        let workspace = runtime.workspace;
        workspace.attach_journal(workspace_journal);
        doc_host.set_sessions(sessions.clone());
        sessions.set_doc_host(doc_host.clone());
        match sessions.recover_stale() {
            Ok(0) => {}
            Ok(recovered) => tracing::info!(recovered, "stale sessions recovered on boot"),
            Err(err) => tracing::error!(error = %err, "stale-session recovery failed"),
        }
        doc_host.spawn_transcript_salvage(profile.store_root().join("journals"));
        let repos = Repos::new(data_dir, &device_id);
        sessions.set_repos(repos.clone());
        let terminals = Terminals::new();
        // The internal MCP catalog reaches the terminals (terminal_list /
        // terminal_read); the RPC service gets the same handle below.
        sessions.set_terminals(terminals.clone());
        // Agent → visible-Browser bridge (spec 2026-11-24): the MCP catalog
        // and the RPC surface share this handle.
        sessions.set_browser_bridge(Arc::new(crate::browser_bridge::BrowserBridge::new()));
        // Encrypted credential vault for the built-in browser + Settings →
        // Vault. Device-local (`{data_dir}/vault`), key in the OS keyring.
        sessions.set_vault(Arc::new(crate::vault::VaultStore::open(data_dir)));
        let uploads = Uploads::from_root_with_fallback(
            profile.uploads_root(),
            legacy_uploads_root.as_deref(),
        );
        // A recorded local→synced import grants this account the local
        // profile's uploads root read-only — transcripts imported earlier
        // embed absolute paths under it (same shape as the legacy adoption).
        if profile.scope() != WorkspaceScope::Local
            && let Some(root) =
                local_import::marker_grants_read_root(data_dir, profile.org_id(), profile.user_id())
        {
            uploads.add_read_only_root(&root);
        }
        let local_import = (profile.scope() == WorkspaceScope::Synced).then(|| {
            local_import::LocalImporter::new(
                data_dir,
                &device_id,
                profile.org_id(),
                profile.user_id(),
                store_for_import.clone(),
                profile.store_root().join("journals"),
                workspace.clone(),
                uploads.clone(),
            )
        });
        let agent_accounts = AgentAccounts::new(AgentAccountsConfig::detect(data_dir));
        sessions.set_agent_accounts(agent_accounts.clone());
        sessions.set_usage_store(usage.clone());
        agent_accounts.set_usage_store(usage.clone(), device_id.clone());
        // Project memory (issue #78): a profile-scoped SQLite index under
        // `<profile_root>/memory/`, outside synchronized session data. This
        // prevents activity learned in one account/profile from surfacing in
        // another. Journal replay on boot catches up anything the bounded
        // queue dropped while the engine was down.
        let memory = match memory::MemoryIndexer::open(
            data_dir,
            profile.store_root(),
            memory_journal,
        ) {
            Ok(indexer) => {
                sessions.set_memory(indexer.clone());
                indexer.catch_up();
                Some(indexer)
            }
            Err(err) => {
                tracing::warn!(error = %err, "project memory unavailable, continuing without it");
                None
            }
        };
        if let Some(indexer) = &memory {
            workspace.attach_memory(indexer.clone());
        }
        sessions.set_titles(TitleGenerator::new(
            workspace.clone(),
            registry.clone(),
            repos.clone(),
        ));
        let diff_sync = CheckoutDiffSync::start(repos.clone(), workspace.clone(), &device_id, edge);
        // Turn starts snapshot the checkout tree — the "Latest turn" diff base.
        let turn_diff = diff_sync.clone();
        sessions.set_turn_listener(Arc::new(move |chat_id, cwd| {
            turn_diff.note_turn_start(chat_id, cwd);
        }));
        let spaces_sync = SpacesSync::start(repos.clone(), workspace.clone(), &device_id);
        let workspace_files =
            WorkspaceFiles::new(repos.clone(), workspace.clone(), device_id.clone());
        let automations = Arc::new(AutomationService::open(data_dir)?);
        let orchestrator =
            orchestrator::OrchestratorStore::open(data_dir).map_err(EngineError::Other)?;
        sessions.set_automation_service(automations.clone());
        let completion_automations = automations.clone();
        let completion_workspace = workspace.clone();
        sessions.set_session_completed_listener(Arc::new(move |chat_id, journal_sequence, origin| {
            let Ok(Some(chat)) = completion_workspace.chat(chat_id) else {
                return;
            };
            let Some(space_id) = chat.space_id else {
                return;
            };
            let target = komet_proto::automation::AutomationTarget {
                environment_id: crate::environments::LOCAL_ENV_ID.to_string(),
                space_id,
            };
            let event_id = format!("session:{chat_id}:{journal_sequence}");
            if let Err(error) = completion_automations.ingest_event(
                &event_id,
                komet_proto::automation::AutomationEventKind::SessionCompleted,
                &target,
                origin.as_deref(),
                chrono::Utc::now(),
            ) {
                tracing::warn!(chat = %chat_id, %error, "could not persist session-completion automation event");
            }
        }));
        let harness_cli_checker = harness_cli::HarnessCliChecker::new(
            registry
                .descriptors()
                .into_iter()
                .map(|descriptor| descriptor.id)
                .filter(|harness| *harness != HarnessId::Mock)
                .collect(),
        );
        Ok(Self {
            sessions,
            doc_host,
            workspace,
            registry,
            mcp_registry,
            mcp_secrets,
            repos,
            workspace_files,
            terminals,
            diff_sync,
            spaces_sync,
            uploads,
            agent_accounts,
            usage,
            memory,
            envs: Arc::new(EnvHosts::boot(
                data_dir,
                &device_id,
                device_name,
                default_harness,
                Namespace {
                    org_id: profile.org_id().to_string(),
                    user_id: profile.user_id().to_string(),
                },
            )),
            device_id,
            harness_cli_checker,
            transfers: Arc::new(project_transfer::TransferStore::open(data_dir)?),
            automations,
            orchestrator,
            local_import,
            workspace_scope: profile.scope(),
            auth: std::sync::Mutex::new(None),
            links: std::sync::Mutex::new(None),
            updater: std::sync::Mutex::new(None),
            updater_wake: std::sync::Mutex::new(None),
            _instance_lock: lock,
        })
    }

    pub fn workspace_scope(&self) -> WorkspaceScope {
        self.workspace_scope
    }

    /// Attach the auth service (before building the RPC service / relays).
    pub fn set_auth(&self, auth: Auth) {
        *self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(auth);
    }

    /// The attached auth service, or a lazily-created local identity for in-process embeds.
    pub fn auth(&self) -> Auth {
        let mut slot = self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.get_or_insert_with(|| {
            let dev_user = std::env::var("KOMET_EDGE_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "dev-user".into());
            let mut config = AuthConfig::new();
            config.dev_user_id = dev_user;
            // This fallback supplies a stable local namespace identity.
            // Runtime sync credentials are configured separately.
            config.sync_token = None;
            Auth::new(config)
        })
        .clone()
    }

    /// Attach the peer link cache — enables `targetDeviceId` routing and [`Self::dial_device`].
    pub fn set_links(&self, links: Arc<komet_rpc::LinkCache>) {
        *self
            .links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(links);
    }

    pub fn links(&self) -> Option<Arc<komet_rpc::LinkCache>> {
        self.links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Attach the release checker (before building the RPC service).
    pub fn set_updater_wake(&self, handle: tokio::task::JoinHandle<()>) {
        *self
            .updater_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    pub fn set_updater(&self, updater: komet_update::Updater) {
        *self
            .updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(updater);
    }

    pub fn updater(&self) -> Option<komet_update::Updater> {
        self.updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A live RPC client to another device's engine through its relay DO (the router's
    /// dial seam). Cached per device; invalidated + re-dialed on failure.
    pub async fn dial_device(
        &self,
        device_id: &str,
    ) -> Result<Arc<komet_rpc::RpcClient>, EngineError> {
        let links = self
            .links()
            .ok_or_else(|| EngineError::Other("peer links unavailable (offline)".into()))?;
        links
            .client(device_id)
            .await
            .map_err(|e| EngineError::Other(e.to_string()))
    }

    /// Start hosting our device room: serve the full RPC surface to relay clients and
    /// warm-open chat docs on nudges (§7 cold-chat command delivery). The token source
    /// re-reads auth on every (re)dial, so token refreshes take effect at reconnect.
    pub fn start_host_relay(&self, edge_url: &str) -> komet_rpc::HostRelay {
        let auth = self.auth();
        let config =
            komet_rpc::HostRelayConfig::new(edge_url, self.device_id.clone(), Arc::new(auth));
        let doc_host = self.doc_host.clone();
        let on_nudge: komet_rpc::NudgeHandler = Arc::new(move |chat_id: String| {
            // Opening the doc joins its room + syncs; drain fires on the change
            // subscription — the command executes with no standing per-chat socket.
            match doc_host.open(&chat_id) {
                Ok(_) => tracing::info!(chat = %chat_id, "nudge: chat doc opened"),
                Err(err) => {
                    tracing::warn!(chat = %chat_id, error = %err, "nudge: open failed")
                }
            }
        });
        komet_rpc::HostRelay::spawn(config, self.rpc_service(), on_nudge)
    }

    pub fn rpc_service(&self) -> Arc<EngineRpc> {
        let mut rpc = EngineRpc::new(
            self.sessions.clone(),
            self.doc_host.clone(),
            self.workspace.clone(),
            self.registry.clone(),
            self.repos.clone(),
            self.workspace_files.clone(),
            self.terminals.clone(),
            self.diff_sync.clone(),
            self.uploads.clone(),
            self.agent_accounts.clone(),
            self.workspace_scope,
        )
        .with_auth(self.auth())
        .with_mcp(self.mcp_registry.clone(), self.mcp_secrets.clone())
        .with_transfers(self.transfers.clone())
        .with_environments(self.envs.clone())
        .with_automations(self.automations.clone());
        rpc = rpc.with_orchestrator(self.orchestrator.clone());
        if let Some(links) = self.links() {
            rpc = rpc.with_links(links);
        }
        if let Some(updater) = self.updater() {
            rpc = rpc.with_updater(updater);
        }
        rpc = rpc.with_harness_cli_checker(self.harness_cli_checker.clone());
        if let Some(importer) = self.local_import.clone() {
            rpc = rpc.with_local_import(importer);
        }
        Arc::new(rpc)
    }

    /// The RPC surface behind one `?env=` connection. `None`/`"local"` is this
    /// machine's workspace; a remote environment gets its own doc host and
    /// workspace host, and an unknown id is an error — never a fallback to local.
    pub fn env_service(&self, env: Option<&str>) -> Result<Arc<dyn RpcService>, String> {
        let Some(id) = env.filter(|id| *id != crate::environments::LOCAL_ENV_ID) else {
            return Ok(self.rpc_service());
        };
        let runtime = self
            .envs
            .runtime(id)
            .ok_or_else(|| format!("unknown environment: {id}"))?;
        // Device-scoped services stay this machine's: a remote environment has no
        // execution role here, and its own device (the VPS) owns the rows.
        let mut rpc = EngineRpc::new(
            self.sessions.clone(),
            runtime.doc_host.clone(),
            runtime.workspace.clone(),
            self.registry.clone(),
            self.repos.clone(),
            self.workspace_files.clone(),
            self.terminals.clone(),
            self.diff_sync.clone(),
            self.uploads.clone(),
            self.agent_accounts.clone(),
            self.workspace_scope,
        )
        .with_mcp(self.mcp_registry.clone(), self.mcp_secrets.clone())
        .with_transfers(self.transfers.clone())
        .with_environment(id);
        if let Some(links) = self.envs.links(id) {
            rpc = rpc.with_links(links);
        }
        Ok(Arc::new(rpc))
    }

    /// Revoke every account-scoped transport before any slower graceful
    /// draining. Connected sockets remain authorized by their handshake, so
    /// clearing credentials alone is not a security boundary.
    pub fn disconnect_edge(&self) {
        if let Some(links) = self.links() {
            links.disconnect_all();
        }
        self.doc_host.disconnect_edge();
        self.workspace.disconnect_edge();
    }

    /// Graceful teardown: settle live runs (streaming entries stamped `aborted`),
    /// kill live PTYs, stamp our workspace `lastSeenAt`, and flush every open doc
    /// snapshot.
    pub async fn shutdown(&self) {
        self.harness_cli_checker.shutdown().await;
        self.sessions.shutdown().await;
        self.terminals.shutdown();
        self.agent_accounts.shutdown();
        // Cancel + await every worker that can reach Edge before flushing: a
        // replaced synced runtime must not keep polling releases or draining
        // the attachment outbox under the old identity after Local boots.
        let wake = self
            .updater_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(wake) = wake {
            wake.abort();
            let _ = wake.await;
        }
        let updater = self
            .updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(updater) = updater {
            updater.shutdown().await;
        }
        self.diff_sync.shutdown().await;
        self.spaces_sync.shutdown().await;
        self.doc_host.shutdown_workers().await;
        self.doc_host.flush_all();
        self.workspace.shutdown();
        self.envs.shutdown_all().await;
        // Break the sessions ⇄ doc-host retain cycle so the replaced graph can
        // actually be freed once the last handle drops.
        self.sessions.clear_doc_host();
    }
}

pub struct Engine {
    pub config: EngineConfig,
}

/// A fully assembled identity-scoped engine plus the relay handle whose lifetime
/// keeps this device reachable. Used by both the headless server and the headed
/// in-process engine so their sync credential paths cannot diverge.
pub struct EngineRuntime {
    core: Arc<EngineCore>,
    host_relay: std::sync::Mutex<Option<komet_rpc::HostRelay>>,
    automation_scheduler: std::sync::Mutex<Option<crate::automations::SchedulerHandle>>,
}

/// Routes each IPC connection to the service for its `?env=`, and keeps the
/// headless `StopEngine` control on the local connection only.
pub struct CoreRouter {
    pub core: Arc<EngineCore>,
    /// `Some` for the headless daemon: lets its own viewport drain the process.
    pub stop: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

#[async_trait]
impl komet_rpc::ServiceRouter for CoreRouter {
    async fn service_for(&self, env: Option<String>) -> Result<Arc<dyn RpcService>, String> {
        let service = self.core.env_service(env.as_deref())?;
        Ok(match &self.stop {
            Some(stop_tx) => Arc::new(HeadlessRpc {
                inner: service,
                stop_tx: stop_tx.clone(),
            }),
            None => service,
        })
    }
}

/// IPC-only lifecycle control owned by `komet headless`. The regular
/// [`EngineRpc`] deliberately does not expose this method, so a viewport
/// attached to another headed process cannot shut down that process's engine.
struct HeadlessRpc {
    inner: Arc<dyn RpcService>,
    stop_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

#[async_trait]
impl RpcService for HeadlessRpc {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        if method != methods::STOP_ENGINE {
            return self.inner.handle(method, params).await;
        }

        let stop_tx = self.stop_tx.clone();
        // Let the unary success frame reach the client before `Engine::run`
        // aborts the IPC server and drains the runtime.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let _ = stop_tx.send(());
        });
        RpcReply::value(&serde_json::json!({ "ok": true }))
    }
}

impl EngineRuntime {
    pub fn core(&self) -> &EngineCore {
        &self.core
    }

    /// The same core, shared: what the IPC router dispatches into.
    pub fn core_arc(&self) -> Arc<EngineCore> {
        self.core.clone()
    }

    pub fn workspace_scope(&self) -> WorkspaceScope {
        self.core.workspace_scope()
    }

    pub fn disconnect_edge(&self) {
        // Revoke remote reachability before graceful draining. Sessions may
        // need time to settle; no authenticated relay RPC may enter during
        // that window after sign-out.
        self.host_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.core.disconnect_edge();
    }

    pub async fn shutdown(&self) {
        self.disconnect_edge();
        let scheduler = self
            .automation_scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut scheduler) = scheduler {
            scheduler.shutdown().await;
        }
        // The headless server stops accepting new RPCs before runtime drain.
        // Let active unattended runs settle before sessions/harnesses are shut
        // down; only still-scheduled occurrences are left for restart recovery.
        self.core.automations.wait_for_idle().await;
        self.core.shutdown().await;
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        self.host_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut scheduler) = self
            .automation_scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            scheduler.abort();
        }
    }
}

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        Self { config }
    }

    /// Resolve the shared-token configuration for headed and headless modes.
    pub async fn build_auth(config: &EngineConfig) -> Auth {
        let mut auth_config = AuthConfig::new();
        auth_config.sync_token = config
            .sync_token
            .clone()
            .filter(|token| !token.trim().is_empty())
            .or_else(|| {
                std::env::var("KOMET_SYNC_TOKEN")
                    .ok()
                    .filter(|token| !token.trim().is_empty())
            });
        if let Some(token) = &config.edge_token {
            auth_config.dev_user_id = token.clone();
        } else if let Ok(user_id) = std::env::var("KOMET_USER_ID") {
            auth_config.dev_user_id = user_id;
        }
        Auth::new(auth_config)
    }

    /// Resolve the profile namespace used for a new runtime.
    ///
    /// Local-development storage is kept at its established account-scoped path
    /// for upgrade compatibility. Sync transport is independently enabled only
    /// when a server URL and shared bearer are configured.
    pub fn initial_workspace_scope() -> WorkspaceScope {
        WorkspaceScope::Development
    }

    /// Resolve a profile for the captured scope. Identity comes from explicit
    /// local configuration; no hosted account or organization lookup exists.
    pub fn resolve_profile(
        config: &EngineConfig,
        auth: &Auth,
        scope: WorkspaceScope,
    ) -> Result<Option<EngineProfile>, EngineError> {
        match scope {
            WorkspaceScope::Local => EngineProfile::local(&config.data_dir).map(Some),
            WorkspaceScope::Development => {
                let dev_token_org = config
                    .edge_token
                    .as_deref()
                    .and_then(|token| token.split_once('@'))
                    .map(|(_, org)| org.to_string())
                    .filter(|org| !org.is_empty());
                let org_id = dev_token_org
                    .or(config.org_id.clone())
                    .unwrap_or_else(|| env_or("KOMET_ORG_ID", DEFAULT_ORG_ID));
                let user_id = auth.user_id();
                // Upgrade path: keep a pre-hosted-auth store reachable instead
                // of opening an empty workspace beside it.
                Ok(Some(crate::profile::adopt_legacy_store(
                    EngineProfile::development(&config.data_dir, &org_id, &user_id),
                )))
            }
            WorkspaceScope::Synced => {
                let org_id = config
                    .org_id
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| env_or("KOMET_ORG_ID", DEFAULT_ORG_ID));
                let user_id = auth.user_id();
                Ok(Some(EngineProfile::synced(
                    &config.data_dir,
                    &org_id,
                    &user_id,
                )))
            }
        }
    }

    /// Resolve the one-shot identity served before profile stores are available.
    pub fn engine_info(
        config: &EngineConfig,
        workspace_scope: WorkspaceScope,
    ) -> Result<EngineInfo, EngineError> {
        std::fs::create_dir_all(&config.data_dir)?;
        Ok(EngineInfo {
            device_id: load_or_create_device_id(&config.data_dir)?,
            workspace_scope,
        })
    }

    /// Open one already-resolved profile. Synced profiles always keep their
    /// Edge supervisors alive; temporary token or network failures are runtime
    /// states, not a reason to permanently assemble an offline engine.
    pub async fn assemble_runtime(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
    ) -> anyhow::Result<EngineRuntime> {
        Self::assemble_runtime_inner(config, auth, profile, None).await
    }

    /// Like [`Self::assemble_runtime`], but against an [`InstanceLock`] the
    /// caller already holds on the profile's device root (headed bootstrap
    /// acquires it before binding IPC).
    pub async fn assemble_runtime_with_lock(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
        lock: InstanceLock,
    ) -> anyhow::Result<EngineRuntime> {
        Self::assemble_runtime_inner(config, auth, profile, Some(lock)).await
    }

    async fn assemble_runtime_inner(
        config: &EngineConfig,
        auth: Auth,
        profile: EngineProfile,
        lock: Option<InstanceLock>,
    ) -> anyhow::Result<EngineRuntime> {
        tracing::info!("assembling engine core");
        let sync_enabled = match profile.scope() {
            WorkspaceScope::Local => false,
            // Both account-scoped and development profiles need the same
            // explicit self-hosted connection. `edge_token` is a development
            // identity override; the actual room bearer is `KOMET_SYNC_TOKEN`
            // carried by Auth.
            WorkspaceScope::Synced | WorkspaceScope::Development => {
                !config.edge_url.trim().is_empty() && auth.access_token().await.is_some()
            }
        };
        let device_id = load_or_create_device_id(profile.device_root())?;
        let edge = sync_enabled.then(|| {
            SyncConfig::new(config.edge_url.clone(), Arc::new(auth.clone())).with_device(device_id)
        });

        let core = match lock {
            Some(lock) => EngineCore::assemble_with_profile_locked(
                profile,
                Arc::new(default_registry()),
                config.default_harness,
                edge.clone(),
                lock,
            )?,
            None => EngineCore::assemble_with_profile(
                profile,
                Arc::new(default_registry()),
                config.default_harness,
                edge.clone(),
            )?,
        };
        core.set_auth(auth.clone());
        core.harness_cli_checker.start();
        // Release checker: polls the GitHub releases on a 6h cadence;
        // headless installs with KOMET_AUTO_UPDATE=1 apply + restart
        // themselves — gated on quiescence so a restart never lands under
        // a live run or open PTY.
        let quiescent: komet_update::QuiescentCheck = {
            let sessions = core.sessions.clone();
            let terminals = core.terminals.clone();
            Arc::new(move || !sessions.any_active() && !terminals.any_open())
        };
        let updater = komet_update::Updater::spawn(Some(quiescent));
        if let Some(mut token_changes) = edge.as_ref().and_then(SyncConfig::token_changes) {
            let updater_for_tokens = updater.clone();
            let wake = tokio::spawn(async move {
                while token_changes.changed().await.is_ok() {
                    updater_for_tokens.check_now();
                }
            });
            core.set_updater_wake(wake);
        }
        core.set_updater(updater);
        tracing::info!(device_id = %core.device_id, "engine core assembled");
        // Managed ACP adapters are NOT pre-installed at boot: installing them
        // fetches from the npm registry, which would break the app's
        // local-only (no-network) guarantee. They install lazily on first use
        // (see `harness::acp::adapter_install`) and stay cached afterwards.

        let host_relay = edge.as_ref().map(|edge| {
            let links = komet_rpc::LinkCache::new(komet_rpc::LinkCacheConfig::new(
                edge.url.clone(),
                Arc::new(auth.clone()),
            ));
            let links_for_presence = links.clone();
            core.workspace
                .set_peer_alive_hook(Arc::new(move |device_id: &str| {
                    links_for_presence.reset_cooldown(device_id);
                }));
            core.set_links(links);
            core.start_host_relay(&edge.url)
        });

        let core = Arc::new(core);
        let automation_scheduler = crate::automations::spawn(Arc::downgrade(&core));
        Ok(EngineRuntime {
            core,
            host_relay: std::sync::Mutex::new(host_relay),
            automation_scheduler: std::sync::Mutex::new(Some(automation_scheduler)),
        })
    }

    /// Run until ctrl-c: the sessions engine + doc host + command
    /// executor, IPC server, and — when sync is configured — the device-room host
    /// relay + peer link cache (targetDeviceId routing).
    pub async fn run(self) -> anyhow::Result<()> {
        let config = self.config;
        tracing::info!(data_dir = %config.data_dir.display(), "engine starting");

        std::fs::create_dir_all(&config.data_dir)?;
        let auth = Self::build_auth(&config).await;
        let workspace_scope = Self::initial_workspace_scope();
        let profile = Self::resolve_profile(&config, &auth, workspace_scope)?
            .ok_or_else(|| EngineError::Other("workspace profile is not ready".into()))?;
        // Assembly (stores + provider probes) is the long, silent part of a cold
        // boot; bracket it so a slow start is attributable in the log.
        tracing::info!(
            scope = ?profile.scope(),
            device_root = %profile.device_root().display(),
            "engine profile resolved"
        );

        let runtime = Self::assemble_runtime(&config, auth, profile).await?;

        // A daemon exists to serve this port, so a bind failure is fatal here —
        // unlike the headed app, which can still work over its in-process
        // transport (see `serve_ipc`).
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Arc::new(CoreRouter {
            core: runtime.core_arc(),
            stop: Some(stop_tx),
        });
        let server = serve_ipc_with_router(config.ipc_port, router).await?;

        tokio::select! {
            result = shutdown_signal() => result?,
            requested = stop_rx.recv() => {
                if requested.is_some() {
                    tracing::info!("headless shutdown requested over IPC");
                }
            }
        }
        tracing::info!("shutting down");
        server.abort();
        runtime.shutdown().await;
        Ok(())
    }
}

/// Ctrl-C or SIGTERM. systemd/launchd stop (and the auto-updater's service
/// restart) deliver SIGTERM — without catching it the daemon dies mid-write
/// and every stop takes the crash-recovery path instead of the graceful drain.
async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = sigterm.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

/// Serve the typed RPC on the localhost IPC port.
///
/// Both engines call this: the headless daemon, and the headed app's embedded
/// engine. That second case is the point — an embedded engine that keeps the
/// port to itself forces anyone wanting a second viewport (the terminal app) to
/// stop the desktop app, start a daemon, and start it again in the right order.
/// Serving here means any viewport can just attach.
///
/// Localhost only, exactly as before: this widens *which process* can serve the
/// port, not who can reach it.
pub async fn serve_ipc(
    port: u16,
    service: std::sync::Arc<dyn komet_rpc::RpcService>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    serve_ipc_with_router(port, std::sync::Arc::new(komet_rpc::SingleService(service))).await
}

/// [`serve_ipc`] for an engine that serves several environments: the connection's
/// `?env=` picks its service, one connection per environment.
pub async fn serve_ipc_with_router(
    port: u16,
    router: std::sync::Arc<dyn komet_rpc::ServiceRouter>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    // SO_REUSEADDR lets a restarted engine bind while old connections are in
    // TIME_WAIT. SO_REUSEPORT is deliberately not set: it would let a second
    // engine bind the same port and replace the first engine's token file.
    socket.set_reuseaddr(true)?;
    socket.bind(std::net::SocketAddr::from(([127, 0, 0, 1], port)))?;
    let listener = socket.listen(1024)?;
    // Published only after the bind succeeded, so a losing engine never
    // replaces the token of the engine that owns the port.
    let published = komet_rpc::ipc_token::publish(&komet_rpc::ipc_token::default_dir()?, port)?;
    let token: std::sync::Arc<str> = published.token().into();
    tracing::info!(port, "IPC server listening");
    Ok(tokio::spawn(async move {
        // Held for the server's lifetime; dropping it removes the token file.
        let _published = published;
        komet_rpc::serve_ws_listener_with_router(listener, router, token).await;
    }))
}

/// Best-effort human name for this device's registry row.
fn local_device_name(device_id: &str) -> String {
    select_local_device_name(
        [
            std::env::var("KOMET_DEVICE_NAME").ok(),
            native_friendly_device_name(),
            std::env::var("HOSTNAME").ok(),
            gethostname::gethostname().into_string().ok(),
            std::fs::read_to_string("/etc/hostname").ok(),
        ],
        device_id,
        std::env::consts::OS,
    )
}

fn select_local_device_name(
    candidates: impl IntoIterator<Item = Option<String>>,
    device_id: &str,
    platform: &str,
) -> String {
    candidates
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| {
            let platform = match platform {
                "macos" => "macOS",
                "windows" => "Windows",
                "linux" => "Linux",
                _ => "Local",
            };
            let short_id: String = device_id.chars().take(8).collect();
            format!("{platform} device {short_id}")
        })
}

#[cfg(target_os = "macos")]
fn native_friendly_device_name() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn native_friendly_device_name() -> Option<String> {
    #[cfg(target_os = "windows")]
    return std::env::var("COMPUTERNAME").ok();

    #[cfg(not(target_os = "windows"))]
    None
}

/// Trimmed env var or the given default.
fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Stable per-installation device id, persisted at `{data_dir}/device-id`.
fn load_or_create_device_id(data_dir: &Path) -> Result<String, EngineError> {
    std::fs::create_dir_all(data_dir)?;
    // EngineInfo is resolved before the lifetime InstanceLock is acquired, so
    // identity creation and legacy repair need their own short critical section.
    // The OS releases this lock after a crash; unlike a create_new lockfile it
    // cannot strand an installation permanently.
    let _identity_lock = DeviceIdentityLock::acquire(data_dir)?;
    let path = data_dir.join("device-id");
    let recovering_empty = match std::fs::read_to_string(&path) {
        Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_string()),
        // Older releases used truncate+write. A crash between those operations
        // left a zero-byte file that is safe to replace with a fresh identity.
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };

    let id = new_id();
    let temp_path = data_dir.join(format!(
        ".device-id.tmp-{}-{}",
        std::process::id(),
        new_id()
    ));
    let write_result = (|| -> Result<(), EngineError> {
        let mut temp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        temp.write_all(id.as_bytes())?;
        temp.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    // Fresh installs use create-if-absent. Legacy empty files need an atomic
    // same-directory replacement on Unix; the Windows fallback runs under the
    // identity lock and remains recoverable if interrupted.
    let publish_result = if recovering_empty {
        match std::fs::read_to_string(&path) {
            Ok(id) if !id.trim().is_empty() => {
                let _ = std::fs::remove_file(&temp_path);
                return Ok(id.trim().to_string());
            }
            Ok(_) => replace_empty_device_id(&temp_path, &path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::hard_link(&temp_path, &path)
            }
            Err(err) => Err(err),
        }
    } else {
        std::fs::hard_link(&temp_path, &path)
    };
    let _ = std::fs::remove_file(&temp_path);
    match publish_result {
        Ok(()) => Ok(id),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let winner = std::fs::read_to_string(&path)?;
            if winner.trim().is_empty() {
                Err(EngineError::Other(format!(
                    "invalid device identity {}: file is empty",
                    path.display()
                )))
            } else {
                Ok(winner.trim().to_string())
            }
        }
        Err(err) => Err(err.into()),
    }
}

struct DeviceIdentityLock {
    _file: std::fs::File,
}

impl DeviceIdentityLock {
    fn acquire(data_dir: &Path) -> Result<Self, EngineError> {
        let path = data_dir.join("device-id.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
            let mut retries = 200;
            let file = loop {
                match options.open(&path) {
                    Ok(file) => break file,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::PermissionDenied && retries > 0 =>
                    {
                        retries -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(err) => return Err(err.into()),
                }
            };
            return Ok(Self { _file: file });
        }

        #[cfg(not(windows))]
        let file = options.open(&path)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err.into());
                }
            }
        }

        #[cfg(not(windows))]
        Ok(Self { _file: file })
    }
}

fn replace_empty_device_id(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::rename(temp_path, path)
    }
    #[cfg(not(unix))]
    {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::hard_link(temp_path, path)
    }
}

#[cfg(test)]
mod device_name_tests {
    use super::select_local_device_name;

    fn name(candidates: &[Option<&str>], device_id: &str, platform: &str) -> String {
        select_local_device_name(
            candidates
                .iter()
                .map(|candidate| candidate.map(str::to_string)),
            device_id,
            platform,
        )
    }

    #[test]
    fn explicit_override_wins_and_is_trimmed() {
        assert_eq!(
            name(
                &[Some("  Studio Mac  "), Some("system-host")],
                "17bc0aa2-rest",
                "macos"
            ),
            "Studio Mac"
        );
    }

    #[test]
    fn native_friendly_name_wins_over_hostnames() {
        assert_eq!(
            name(
                &[
                    None,
                    Some("MacBook Pro de Jose"),
                    None,
                    Some("MacBook-Pro.local"),
                ],
                "17bc0aa2-rest",
                "macos"
            ),
            "MacBook Pro de Jose"
        );
    }

    #[test]
    fn windows_computer_name_is_used_when_present() {
        assert_eq!(
            name(
                &[None, Some("DESKTOP-123"), Some("shell-host")],
                "17bc0aa2-rest",
                "windows"
            ),
            "DESKTOP-123"
        );
    }

    #[test]
    fn blank_candidates_are_ignored() {
        assert_eq!(
            name(
                &[Some("  "), None, Some("\n"), Some("linux-box")],
                "17bc0aa2-rest",
                "linux"
            ),
            "linux-box"
        );
    }

    #[test]
    fn final_fallback_is_platform_specific_and_distinct() {
        assert_eq!(
            name(&[None, Some(" ")], "17bc0aa2-rest", "linux"),
            "Linux device 17bc0aa2"
        );
    }
}
