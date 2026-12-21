//! komet — headed by default; `komet headless` runs the engine alone. Sync is
//! configured explicitly with `KOMET_EDGE_URL` and `KOMET_SYNC_TOKEN`.

mod daemon;
mod models_cli;
mod serve;
mod ssh;
mod status_cli;
mod update_cli;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "komet", about = "Multi-device controller for coding agents")]
struct Cli {
    /// Internal: run as the Windows service (invoked by the SCM via the
    /// `--service` launch argument set at `komet daemon install`).
    #[arg(long, hide = true)]
    service: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Self-hosted sync server (v1 shared-secret)
    SyncServer {
        #[arg(long, default_value = "8787")]
        port: u16,
    },
    /// Generate a sync token for self-hosting
    SyncInit,
    /// Turn this machine into a Komet environment: sync server + engine, and
    /// print the pairing link on first run.
    Serve {
        /// Public HTTPS URL of this server (what your TLS proxy serves).
        #[arg(long)]
        public_url: Option<String>,
        /// Sync server port (saved on first run; default 8787).
        #[arg(long)]
        port: Option<u16>,
        /// Name shown in the desktop environment switcher.
        #[arg(long)]
        label: Option<String>,
        /// Serve over plain HTTP on this machine's LAN address instead of a
        /// `--public-url`: for a network you already trust, and the pairing link
        /// then carries its bearer unencrypted.
        #[arg(long)]
        lan: bool,
        /// Install and start the user service, then exit.
        #[arg(long)]
        install_service: bool,
        /// Print the pairing link and exit.
        #[arg(long)]
        print_link: bool,
    },
    /// Create, list, migrate or revoke remote server access.
    Access {
        #[command(subcommand)]
        command: AccessCommand,
    },
    /// Inspect SSH hosts from the existing OpenSSH configuration.
    Ssh {
        #[command(subcommand)]
        command: SshCommand,
    },
    /// Run the engine without a UI (local-only unless a saved session enables sync).
    Headless,
    /// Manage the detached engine started by the desktop app.
    Engine {
        #[command(subcommand)]
        command: Option<EngineCommand>,
    },
    /// Show sync configuration and engine status.
    Status,
    /// Live sync introspection from the running engine: per-room connection
    /// state, last pushed-frame/ack ages, rejoin/probe/resync counters.
    /// `status --legacy` lists chats still on the s2 room; `migrate`
    /// drives the s2→chat2 cutover on this device.
    Sync {
        #[command(subcommand)]
        command: Option<SyncCommand>,
    },
    /// List available models for an agent harness.
    Models {
        /// Target agent harness (claude-code, cline, codex, opencode, cursor, grok, hermes, pi, antigravity, mock).
        /// Optional when `--check` is passed.
        harness: Option<models_cli::HarnessIdArg>,

        /// Output as formatted JSON
        #[arg(long)]
        json: bool,

        /// Print only model IDs (ideal for scripting and pipes)
        #[arg(short, long)]
        quiet: bool,

        /// Include reasoning levels and model options
        #[arg(long)]
        reasoning: bool,

        /// Live-vs-cache drift check over every installed harness (Mock
        /// excluded). Exits non-zero on drift or on any failed probe.
        #[arg(long)]
        check: bool,
    },
    /// Manage `komet headless` as a background service (launchd / systemd --user).
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Check for a newer release and apply it (download → verify → swap →
    /// service restart). `--check` only reports (exits 1 when one is available).
    Update {
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Per-room sync state (default) — `--legacy` lists s2 chats instead.
    Status {
        /// List registry chats still on the legacy s2 room (roomGen < 2).
        #[arg(long)]
        legacy: bool,
    },
    /// Migrate legacy s2 chats hosted by this device to chat2. Idempotent;
    /// `--dry-run` only reports what would happen.
    Migrate {
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum AccessCommand {
    /// Revoke the legacy shared bearer and require all existing devices to pair again.
    Migrate,
    /// Create a 15-minute, single-use pairing invitation.
    Invite {
        #[arg(default_value = "New device")]
        name: String,
    },
    /// List active paired clients without showing credentials.
    List,
    /// Revoke a paired client and close its active connections.
    Revoke { client_id: String },
}

#[derive(Subcommand)]
enum SshCommand {
    /// List literal Host aliases from ~/.ssh/config, resolved by OpenSSH.
    Hosts {
        #[arg(long)]
        json: bool,
    },
    /// Show OpenSSH's resolved host, user, port, identity files, and bastion.
    Resolve { host: String },
    /// Diagnose host-key trust, key-based SSH access, remote platform, and systemd.
    Diagnose { host: String },
    /// Show the remote Komet service state and installed version.
    Status { host: String },
    /// Restart the remote Komet service.
    Restart {
        host: String,
        /// Confirm restarting the remote service.
        #[arg(long)]
        yes: bool,
    },
    /// Repair the remote user-service registration and start it.
    Repair {
        host: String,
        /// Confirm changing the remote service registration.
        #[arg(long)]
        yes: bool,
    },
    /// Install the latest signed release over an existing remote installation.
    Update {
        host: String,
        /// Confirm updating and restarting the remote service.
        #[arg(long)]
        yes: bool,
    },
    /// Remove the remote Komet service and installed application.
    Uninstall {
        host: String,
        /// Also permanently delete the remote Komet data directory.
        #[arg(long, requires = "yes")]
        remove_data: bool,
        /// Confirm the remote removal.
        #[arg(long)]
        yes: bool,
    },
    /// Install the signed Linux release as a persistent remote Komet environment.
    Install {
        host: String,
        /// Public HTTPS origin for remote Komet pairing links.
        #[arg(long)]
        public_url: String,
        /// Sync server port (default 8787).
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Name shown in the desktop environment switcher.
        #[arg(long)]
        label: Option<String>,
        /// Explicitly allow replacing an existing komet.service on the remote.
        #[arg(long, requires = "yes")]
        replace_service: bool,
        /// Confirm installing files and starting/replacing the remote service.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum EngineCommand {
    /// Gracefully stop the background engine.
    Stop,
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Install, enable, and start the service (captures KOMET_* env).
    Install,
    /// Stop and remove the service.
    Uninstall,
    /// Start the installed service.
    Start,
    /// Stop the service.
    Stop,
    /// Restart the service.
    Restart,
    /// Show the service manager's view of the daemon.
    Status,
}

/// Self-hosted sync server URL. An unset value keeps the runtime local-only.
fn edge_url_from_env() -> String {
    std::env::var("KOMET_EDGE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .inspect(|url| komet_sync_server::warn_if_insecure_sync_url(url))
        .unwrap_or_default()
}

/// mimalloc: system malloc (macOS libmalloc especially) never returns the
/// streaming churn's high-water pages, so transient allocation became
/// permanent RSS (docs/memory-plan.md §1).
#[cfg(not(windows))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    // Debug builds of komet-engine/komet-rpc can produce deep unoptimized async
    // frames that exceed Tokio's default 2 MiB worker stack.
    if std::env::var_os("RUST_MIN_STACK").is_none() {
        // SAFETY: called at the very start of main() before any threads are spawned.
        unsafe { std::env::set_var("RUST_MIN_STACK", "8388608") };
    }
    let cli = Cli::parse();
    // Service mode re-applies the environment captured at install time (SCM
    // starts services with a minimal env) BEFORE logging init reads it.
    if cli.service {
        daemon::load_persisted_env();
    }
    // Long-running modes log at info, one-shot CLI commands at warn (RUST_LOG
    // overrides either).
    // loro's internal block-encode diagnostics log at info and flood
    // journald on every snapshot export — enough to fill a disk on a
    // long-running headless host. Quiet them by default (RUST_LOG still
    // overrides the whole filter).
    let long_running = cli.service
        || matches!(
            &cli.command,
            None | Some(
                Command::Headless | Command::Engine { command: None } | Command::Serve { .. }
            )
        );
    let default_filter = if long_running {
        "info,loro_internal=warn,loro=warn"
    } else {
        "warn"
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| default_filter.into());
    // Long-running modes mirror stdout logging to {data_dir}/logs — a headed
    // app launched from Finder has no visible stdout, which left every sync
    // wedge report ("stale until restart") with zero diagnostics even though
    // the engine logs the exact failure line. One file per launch, previous
    // launch kept as `.old`.
    let log_file = if long_running {
        let mode = if cli.service || cli.command.is_some() {
            "headless"
        } else {
            "headed"
        };
        open_log_file(mode)
    } else {
        None
    };
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let registry = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer());
        match log_file {
            Some(file) => registry
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(std::sync::Arc::new(file)),
                )
                .init(),
            None => registry.init(),
        }
    }

    // Hidden SCM entry point; blocks until the service stops.
    if cli.service {
        return daemon::run_as_windows_service();
    }

    match cli.command {
        Some(Command::SyncInit) => {
            let token = serve::fresh_token();
            println!("KOMET_SYNC_TOKEN={token}");
            println!("KOMET_EDGE_URL=https://YOUR_VPS_HOST:8787");
            println!(
                "\nSur chaque device: export KOMET_SYNC_TOKEN={token} KOMET_EDGE_URL=https://YOUR_VPS_HOST:8787"
            );
            println!(
                "Exposez le serveur via un reverse proxy TLS (voir docs/self-hosted-sync.md)."
            );
            Ok(())
        }
        Some(Command::SyncServer { port }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            let token = komet_sync_server::require_token(std::env::var("KOMET_SYNC_TOKEN").ok())?;
            let data_dir = std::env::var_os("KOMET_DATA_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(dirs_data_dir);
            runtime.block_on(komet_sync_server::serve(data_dir, token, port))
        }
        Some(Command::Serve {
            public_url,
            port,
            label,
            lan,
            install_service,
            print_link,
        }) => {
            let engine_config = engine_config_from_env();
            let (config, link_is_new) = serve::ServeConfig::load_or_create(
                &engine_config.data_dir,
                public_url,
                port,
                label,
                lan,
            )?;
            if print_link {
                serve::print_pairing(&config, &engine_config.data_dir)?;
                return Ok(());
            }
            if install_service {
                serve::print_pairing(&config, &engine_config.data_dir)?;
                serve::install_service(&engine_config.data_dir)?;
                return Ok(());
            }
            if serve::should_print_link(false, link_is_new) {
                serve::print_pairing(&config, &engine_config.data_dir)?;
            }
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(serve::run(
                config,
                engine_config.data_dir,
                engine_config.ipc_port,
                engine_config.default_harness,
            ))
        }
        Some(Command::Access { command }) => {
            let data_dir = engine_config_from_env().data_dir;
            match command {
                AccessCommand::Migrate => {
                    if let Some(config) = serve::migrate_shared_bearer(&data_dir)? {
                        let restarted = daemon::restart_if_installed()?;
                        if restarted {
                            println!("Server restarted with new credentials.");
                        } else {
                            eprintln!(
                                "Stop and restart the running `komet serve` process now; \
                                 it still has the old bearer in memory."
                            );
                        }
                        println!("Re-pair every existing device:");
                        serve::print_pairing(&config, &data_dir)?;
                    } else {
                        println!("This server already uses per-client credentials.");
                    }
                    Ok(())
                }
                AccessCommand::Invite { name } => {
                    let config = serve::load_saved_config(&data_dir)?;
                    serve::print_pairing_for(&config, &data_dir, &name)
                }
                AccessCommand::List => {
                    let clients = komet_sync_server::ClientAuth::open(&data_dir)?.list_clients()?;
                    if clients.is_empty() {
                        println!("No active clients.");
                    } else {
                        for client in clients {
                            let last_seen = client
                                .last_seen_ms
                                .map(|timestamp| timestamp.to_string())
                                .unwrap_or_else(|| "never".into());
                            println!(
                                "{}\t{}\tpaired={}\tlast_seen={}",
                                client.id, client.name, client.paired_at_ms, last_seen
                            );
                        }
                    }
                    Ok(())
                }
                AccessCommand::Revoke { client_id } => {
                    let config = serve::load_saved_config(&data_dir)?;
                    serve::revoke_client(&config, &client_id)?;
                    println!("Client revoked.");
                    Ok(())
                }
            }
        }
        Some(Command::Ssh { command }) => match command {
            SshCommand::Hosts { json } => {
                let hosts = ssh::configured_hosts()?
                    .iter()
                    .map(|alias| ssh::resolve_host(alias))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                if json {
                    println!("{}", serde_json::to_string(&hosts)?);
                } else if hosts.is_empty() {
                    println!("No SSH Host aliases found in ~/.ssh/config.");
                } else {
                    for host in hosts {
                        println!(
                            "{}\t{}@{}:{}{}",
                            host.alias,
                            host.user,
                            host.hostname,
                            host.port,
                            host.proxy_jump
                                .as_deref()
                                .map(|jump| format!("\tvia {jump}"))
                                .unwrap_or_default()
                        );
                    }
                }
                Ok(())
            }
            SshCommand::Resolve { host } => {
                let resolved = ssh::resolve_host(&host)?;
                println!("{}", serde_json::to_string_pretty(&resolved)?);
                Ok(())
            }
            SshCommand::Diagnose { host } => {
                ssh::diagnose(&host)?;
                println!("SSH diagnostics passed. No remote files or services were changed.");
                Ok(())
            }
            SshCommand::Status { host } => {
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                ssh::status(&host, &platform)
            }
            SshCommand::Restart { host, yes } => {
                if !yes {
                    anyhow::bail!("restarting the remote Komet service requires --yes");
                }
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                ssh::restart(&host, &platform)
            }
            SshCommand::Repair { host, yes } => {
                if !yes {
                    anyhow::bail!("repairing the remote Komet service requires --yes");
                }
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                ssh::repair(&host, &platform)
            }
            SshCommand::Update { host, yes } => {
                if !yes {
                    anyhow::bail!(
                        "updating and restarting the remote Komet service requires --yes"
                    );
                }
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                let data_dir = engine_config_from_env().data_dir;
                let runtime = tokio::runtime::Runtime::new()?;
                runtime.block_on(ssh::update(&host, &platform, &data_dir))
            }
            SshCommand::Uninstall {
                host,
                remove_data,
                yes,
            } => {
                if !yes {
                    anyhow::bail!(
                        "remote uninstall removes the Komet service and application; repeat with --yes"
                    );
                }
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                ssh::uninstall(&host, &platform, remove_data)
            }
            SshCommand::Install {
                host,
                public_url,
                port,
                label,
                replace_service,
                yes,
            } => {
                if !yes {
                    anyhow::bail!(
                        "remote installation changes files and installs/starts komet.service; \
                         inspect the target with `komet ssh diagnose {host}`, then repeat with --yes"
                    );
                }
                ssh::validate_install_alias(&host)?;
                let platform = ssh::diagnose(&host)?;
                println!(
                    "Installing Komet on {host} ({}/{}) using HTTPS origin {public_url}.",
                    platform.os, platform.arch
                );
                if replace_service {
                    println!(
                        "--replace-service explicitly authorizes replacing remote komet.service."
                    );
                }
                let data_dir = engine_config_from_env().data_dir;
                let runtime = tokio::runtime::Runtime::new()?;
                runtime.block_on(ssh::install(
                    &host,
                    &platform,
                    &data_dir,
                    &public_url,
                    port,
                    label.as_deref(),
                    replace_service,
                ))
            }
        },
        Some(Command::Headless) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(async {
                let engine = komet_engine::Engine::new(engine_config_from_env());
                engine.run().await
            })
        }
        Some(Command::Engine { command: None }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(async {
                let engine = komet_engine::Engine::new(engine_config_from_env());
                engine.run().await
            })
        }
        Some(Command::Engine {
            command: Some(EngineCommand::Stop),
        }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(stop_engine(engine_config_from_env().ipc_port))
        }
        Some(Command::Status) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(status_cli::status(engine_config_from_env()))
        }
        Some(Command::Sync { command }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(sync_cli(engine_config_from_env().ipc_port, command))
        }
        Some(Command::Models {
            harness,
            json,
            quiet,
            reasoning,
            check,
        }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            let config = engine_config_from_env();
            if check {
                runtime.block_on(models_cli::run_check(config.data_dir))
            } else {
                let Some(harness) = harness else {
                    return Err(anyhow::anyhow!(
                        "specify a harness (e.g. `komet models antigravity`) or pass `--check`"
                    ));
                };
                runtime.block_on(models_cli::run(
                    config.ipc_port,
                    harness,
                    json,
                    quiet,
                    reasoning,
                    config.data_dir,
                ))
            }
        }
        Some(Command::Update { check }) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(update_cli::update(check))
        }
        Some(Command::Daemon { command }) => match command {
            DaemonCommand::Install => daemon::install(&engine_config_from_env().data_dir),
            DaemonCommand::Uninstall => daemon::uninstall(),
            DaemonCommand::Start => daemon::start(),
            DaemonCommand::Stop => daemon::stop(),
            DaemonCommand::Restart => daemon::restart(),
            DaemonCommand::Status => daemon::status(),
        },
        None => {
            komet_ui::run_app(komet_ui::UiConfig {
                data_dir: std::env::var_os("KOMET_DATA_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(dirs_data_dir),
                ipc_port: std::env::var("KOMET_IPC_PORT")
                    .ok()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(27654),
                edge_url: edge_url_from_env(),
                edge_token: None,
                sync_token: std::env::var("KOMET_SYNC_TOKEN").ok(),
                org_id: std::env::var("KOMET_ORG_ID").ok(),
                default_harness: komet_ui::HarnessId::ClaudeCode,
            });
            Ok(())
        }
    }
}

/// Resolve the engine configuration from the current process environment.
fn engine_config_from_env() -> komet_engine::EngineConfig {
    komet_engine::EngineConfig {
        data_dir: std::env::var_os("KOMET_DATA_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(dirs_data_dir),
        edge_url: edge_url_from_env(),
        edge_token: std::env::var("KOMET_EDGE_TOKEN").ok(),
        sync_token: std::env::var("KOMET_SYNC_TOKEN").ok(),
        ipc_port: std::env::var("KOMET_IPC_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(27654),
        default_harness: harness_from_env(),
        org_id: std::env::var("KOMET_ORG_ID").ok(),
    }
}

/// `KOMET_HARNESS` (kebab-case id) picks the default harness for chats without a
/// config row — `mock` powers the e2e smoke; default `claude-code`.
fn harness_from_env() -> komet_engine::HarnessId {
    match std::env::var("KOMET_HARNESS").as_deref().map(str::trim) {
        Ok("mock") => komet_engine::HarnessId::Mock,
        Ok("codex") => komet_engine::HarnessId::Codex,
        Ok("cursor") => komet_engine::HarnessId::Cursor,
        Ok("grok") => komet_engine::HarnessId::Grok,
        Ok("hermes") => komet_engine::HarnessId::Hermes,
        Ok("opencode") => komet_engine::HarnessId::Opencode,
        Ok("pi") => komet_engine::HarnessId::Pi,
        Ok("cline") => komet_engine::HarnessId::Cline,
        Ok("qoder") => komet_engine::HarnessId::Qoder,
        _ => komet_engine::HarnessId::ClaudeCode,
    }
}

fn dirs_data_dir() -> std::path::PathBuf {
    // Windows has no HOME (USERPROFILE instead) — same fallback chain as
    // the engine's home_dir().
    let home = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()))
        .expect("HOME not set");
    std::path::PathBuf::from(home).join(".komet")
}

async fn stop_engine(ipc_port: u16) -> anyhow::Result<()> {
    let token = komet_rpc::ipc_token::read_default(ipc_port)
        .map_err(|err| anyhow::anyhow!("no engine token for port {ipc_port}: {err}"))?;
    let client = komet_rpc::connect_ws(&format!("ws://127.0.0.1:{ipc_port}"), &token)
        .await
        .map_err(|err| anyhow::anyhow!("no engine listening on port {ipc_port}: {err}"))?;
    client
        .call(komet_rpc::methods::STOP_ENGINE, serde_json::json!({}))
        .await
        .map_err(|err| anyhow::anyhow!("engine does not support graceful stop: {err}"))?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", ipc_port))
            .await
            .is_err()
        {
            println!("Engine stopped.");
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("engine accepted the stop request but did not release port {ipc_port}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// `komet sync`: dial the running engine's IPC and print per-room sync state.
/// The introspection surface every 2026-08 incident was missing — "is this
/// device's workspace room actually receiving?" as a one-liner.
async fn sync_cli(ipc_port: u16, command: Option<SyncCommand>) -> anyhow::Result<()> {
    let token = komet_rpc::ipc_token::read_default(ipc_port).map_err(|e| {
        anyhow::anyhow!("no engine token for port {ipc_port} ({e}); is komet running?")
    })?;
    let client = komet_rpc::connect_ws(&format!("ws://127.0.0.1:{ipc_port}"), &token)
        .await
        .map_err(|e| {
            anyhow::anyhow!("no engine listening on 127.0.0.1:{ipc_port} ({e}) — is komet running?")
        })?;
    match command {
        Some(SyncCommand::Status { legacy: true }) => {
            let status = client
                .call(komet_rpc::methods::SYNC_LEGACY, serde_json::json!({}))
                .await
                .map_err(|e| anyhow::anyhow!("SyncLegacy failed: {e}"))?;
            let chats = status
                .get("chats")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if chats.is_empty() {
                println!("No legacy s2 chats — everything is on chat2.");
                return Ok(());
            }
            for chat in &chats {
                let id = chat.get("chatId").and_then(|v| v.as_str()).unwrap_or("?");
                let title = chat.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let host = if chat.get("hostedHere").and_then(|v| v.as_bool()) == Some(true) {
                    "this device"
                } else {
                    chat.get("hostDevice")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                };
                let local = if chat.get("localDoc").and_then(|v| v.as_bool()) == Some(true) {
                    "local doc"
                } else {
                    "NO local doc"
                };
                println!(
                    "{}  {}  host={}  {}{}",
                    &id[..id.len().min(8)],
                    title,
                    host,
                    local,
                    if chat.get("archived").and_then(|v| v.as_bool()) == Some(true) {
                        "  (archived)"
                    } else {
                        ""
                    },
                );
            }
            return Ok(());
        }
        Some(SyncCommand::Migrate { dry_run }) => {
            let result = client
                .call(
                    komet_rpc::methods::SYNC_MIGRATE,
                    serde_json::json!({ "dryRun": dry_run }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("SyncMigrate failed: {e}"))?;
            if dry_run {
                let chats = result
                    .get("chats")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                println!("dry-run: {} legacy chat(s) would be migrated", chats.len());
                for chat in &chats {
                    println!(
                        "  {}  {}",
                        chat.get("chatId").and_then(|v| v.as_str()).unwrap_or("?"),
                        chat.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                }
                return Ok(());
            }
            if let Some(outcomes) = result.get("outcomes").and_then(|v| v.as_array()) {
                for o in outcomes {
                    println!(
                        "{}: {}{}",
                        o.get("chatId").and_then(|v| v.as_str()).unwrap_or("?"),
                        o.get("result").and_then(|v| v.as_str()).unwrap_or("?"),
                        o.get("reason")
                            .and_then(|v| v.as_str())
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default(),
                    );
                }
            }
            let pending = result
                .get("outcomes")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter(|o| o.get("result").and_then(|v| v.as_str()) == Some("pending"))
                        .count()
                })
                .unwrap_or(0);
            if pending > 0 {
                println!(
                    "{pending} chat(s) still pending — rerun `komet sync migrate` or let the background sweep finish."
                );
            }
            return Ok(());
        }
        _ => {}
    }
    let status = client
        .call(komet_rpc::methods::SYNC_STATUS, serde_json::json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("SyncStatus failed: {e}"))?;
    let now = status.get("nowMs").and_then(|v| v.as_i64()).unwrap_or(0);
    let age = |ms: i64| -> String {
        if ms <= 0 {
            return "never".into();
        }
        let s = (now - ms).max(0) / 1000;
        if s >= 3600 {
            format!("{}h{}m ago", s / 3600, (s % 3600) / 60)
        } else if s >= 60 {
            format!("{}m{}s ago", s / 60, s % 60)
        } else {
            format!("{s}s ago")
        }
    };
    let room_line = |room: Option<&serde_json::Value>| -> String {
        let Some(room) = room else {
            return "no room (dialing or edge-less)".into();
        };
        let get = |k: &str| room.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        // REJECTED is loud and only shown when nonzero: rejected writes with
        // a fresh-looking room is exactly the latched-session wedge
        // (2026-08-04) this readout previously masked.
        let rejected = get("rejected");
        format!(
            "{} pushed {} · acked {} · rejoins {} probes {} resyncs {} drops {}{}",
            if room.get("connected").and_then(|v| v.as_bool()) == Some(true) {
                "connected ·"
            } else {
                "DISCONNECTED ·"
            },
            age(get("lastPushedMs")),
            age(get("lastAckMs")),
            get("rejoins"),
            get("probes"),
            get("fullResyncs"),
            get("disconnects"),
            if rejected > 0 {
                format!(" REJECTED {rejected}")
            } else {
                String::new()
            },
        )
    };
    println!(
        "Device:    {}",
        status
            .get("deviceId")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
    );
    println!(
        "Workspace: {}",
        room_line(status.get("workspace").filter(|v| !v.is_null()))
    );
    let chats = status
        .get("chats")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if chats.is_empty() {
        println!("Chats:     none open");
    }
    for chat in &chats {
        println!(
            "Chat {}: {}",
            chat.get("chatId")
                .and_then(|v| v.as_str())
                .map(|s| &s[..s.len().min(8)])
                .unwrap_or("?"),
            room_line(chat.get("room").filter(|v| !v.is_null()))
        );
    }
    Ok(())
}

/// `{data_dir}/logs/komet-{mode}.log`, previous launch preserved as `.old`.
/// Headed and headless are separate files so an embedded-engine app and a
/// daemon on the same machine never interleave writes.
///
/// The returned file holds an exclusive `flock` for the process lifetime:
/// rotate-on-launch is only safe when nothing is still WRITING the current
/// file. On 2026-08-04 a dev build launched twice next to the running
/// installed app — the first rename put the daemon's live log at `.old`, the
/// second unlinked it entirely, and the daemon spent the rest of the incident
/// logging to an orphaned inode (an entire day of sync diagnostics gone at
/// the exact moment they were needed). A launch that finds the canonical file
/// locked logs to `komet-{mode}.{pid}.log` instead; the next lock-holding
/// launch sweeps pid-suffixed files older than a week.
fn open_log_file(mode: &str) -> Option<std::fs::File> {
    let dir = std::env::var_os("KOMET_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(dirs_data_dir)
        .join("logs");
    open_log_file_in(&dir, mode)
}

/// Dir-parameterized body of [`open_log_file`] (unit-testable without env).
fn open_log_file_in(dir: &std::path::Path, mode: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(format!("komet-{mode}.log"));
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // Probe the CURRENT inode for a live writer before touching it.
        let preexisting = path.exists();
        let existing = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        let rc = unsafe { libc::flock(existing.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            // A live process owns the canonical log — leave it alone.
            return std::fs::File::create(
                dir.join(format!("komet-{mode}.{}.log", std::process::id())),
            )
            .ok();
        }
        // No live writer: rotate, create fresh, and lock it as ours. (The
        // probe's flock dies with `existing`; a first-ever launch has nothing
        // to rotate — the probe itself created the empty file.)
        drop(existing);
        if preexisting {
            let _ = std::fs::rename(&path, dir.join(format!("komet-{mode}.log.old")));
        }
        let file = std::fs::File::create(&path).ok()?;
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        sweep_stale_pid_logs(dir, mode);
        Some(file)
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::rename(&path, dir.join(format!("komet-{mode}.log.old")));
        std::fs::File::create(&path).ok()
    }
}

#[cfg(all(test, unix))]
mod log_file_tests {
    use super::open_log_file_in;

    #[test]
    fn second_launch_never_rotates_a_live_processes_log() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        // First launch owns the canonical file and keeps writing.
        let first = open_log_file_in(dir, "headed").expect("first log");
        assert!(dir.join("komet-headed.log").is_file());
        // Second launch while the first is alive: canonical file untouched,
        // pid-suffixed overflow file instead (the 2026-08-04 clobber).
        let second = open_log_file_in(dir, "headed").expect("second log");
        let pid_path = dir.join(format!("komet-headed.{}.log", std::process::id()));
        assert!(pid_path.is_file(), "expected pid-suffixed overflow log");
        assert!(
            !dir.join("komet-headed.log.old").exists(),
            "live canonical log must not be rotated away"
        );
        drop(second);
        // After the owner exits, a fresh launch rotates normally.
        drop(first);
        let third = open_log_file_in(dir, "headed").expect("third log");
        assert!(
            dir.join("komet-headed.log.old").is_file(),
            "rotation resumes"
        );
        drop(third);
    }
}

/// Delete `komet-{mode}.{pid}.log` overflow files older than a week — they
/// only exist when a second instance raced a live one for the canonical log.
#[cfg(unix)]
fn sweep_stale_pid_logs(dir: &std::path::Path, mode: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("komet-{mode}.");
    let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(middle) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".log"))
        else {
            continue;
        };
        if !middle.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > week);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
