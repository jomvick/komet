//! `komet serve` — turn this machine into a Komet environment in one command: a
//! sync server, an engine that executes the sessions started there, and a
//! single-use pairing invitation to paste in the desktop app.
//!
//! The persisted [`ServeConfig`] is the single source of truth for the separate
//! server/admin credentials, namespace and public URL.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use komet_proto::{EnvError, PAIR_VERSION, PairPayload, decode_pair_link, encode_pair_link};
use komet_sync_server::ServerIdentity;

pub const SERVE_FILE: &str = "serve.json";
pub const DEFAULT_PORT: u16 = 8787;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServeConfig {
    #[serde(default)]
    pub auth_version: u8,
    #[serde(default, alias = "token")]
    pub server_token: String,
    #[serde(default)]
    pub admin_token: String,
    pub org_id: String,
    pub user_id: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    pub label: String,
}

impl ServeConfig {
    /// Load `{data_dir}/serve.json`, creating it on first run. Flags win over the
    /// file and are persisted back; the second value is `true` when this call
    /// produced a pairing invitation — first run, or the URL or label changed.
    ///
    /// `lan` fills in a missing public URL with this machine's LAN address —
    /// explicitly asked for, and only ever when no URL is configured yet: a
    /// `--public-url` (or one already stored) is the operator's choice and wins.
    pub fn load_or_create(
        data_dir: &Path,
        public_url: Option<String>,
        port: Option<u16>,
        label: Option<String>,
        lan: bool,
    ) -> anyhow::Result<(Self, bool)> {
        // A `--public-url` copied verbatim from the docs points nowhere; fail
        // here rather than printing a link that can only ever be "unreachable".
        if let Some(url) = public_url.as_deref()
            && url_host(url).is_some_and(|host| is_placeholder_host(&host))
        {
            anyhow::bail!(
                "--public-url {url} is a documentation placeholder — pass the real public \
                 origin clients will use: a domain you control behind TLS, or the URL a \
                 tunnel prints (e.g. `instabox port publish <box> 8787`, cloudflared)"
            );
        }
        let path = data_dir.join(SERVE_FILE);
        let stored: Option<Self> = match std::fs::read(&path) {
            Ok(bytes) => Some(
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("{}: not a komet serve config", path.display()))?,
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        if stored.as_ref().is_some_and(|config| {
            config.auth_version < PAIR_VERSION
                || config.server_token.is_empty()
                || config.admin_token.is_empty()
        }) {
            anyhow::bail!(
                "this server still uses the shared bearer; run `komet access migrate` to revoke it and re-pair every device"
            );
        }
        let effective_port = port
            .or(stored.as_ref().map(|c| c.port))
            .unwrap_or(DEFAULT_PORT);
        let configured = public_url
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .or_else(|| {
                stored
                    .as_ref()
                    .and_then(|c| c.public_url.clone())
                    .map(|url| {
                        // A stored `--lan` address follows the bound port: keeping the
                        // old one would print a link nothing listens on.
                        lan_url_on_port(&url, effective_port).unwrap_or(url)
                    })
            });
        let public_url = match configured {
            Some(url) => Some(url),
            None if lan => Some(lan_url(effective_port)?),
            None => None,
        };
        let config = Self {
            auth_version: PAIR_VERSION,
            server_token: stored
                .as_ref()
                .map(|c| c.server_token.clone())
                .unwrap_or_else(fresh_token),
            admin_token: stored
                .as_ref()
                .map(|c| c.admin_token.clone())
                .unwrap_or_else(fresh_token),
            org_id: stored
                .as_ref()
                .map(|c| c.org_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            user_id: stored
                .as_ref()
                .map(|c| c.user_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            port: effective_port,
            public_url,
            label: label
                .or_else(|| stored.as_ref().map(|c| c.label.clone()))
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(default_label),
        };
        if config.server_token.trim().is_empty()
            || config.admin_token.trim().is_empty()
            || config.org_id.trim().is_empty()
            || config.user_id.trim().is_empty()
        {
            anyhow::bail!("{}: empty auth token, org or user", path.display());
        }
        if stored.as_ref() != Some(&config) {
            write_private(&path, &config)?;
        }
        // Only the three fields the link encodes make a link new; a port change
        // rewrites the file without changing what would be printed.
        let link_is_new = match stored.as_ref() {
            None => true,
            Some(previous) => {
                previous.public_url != config.public_url || previous.label != config.label
            }
        };
        Ok((config, link_is_new))
    }

    pub fn identity(&self) -> ServerIdentity {
        ServerIdentity {
            org_id: self.org_id.clone(),
            user_id: self.user_id.clone(),
            label: self.label.clone(),
        }
    }
}

pub fn migrate_shared_bearer(data_dir: &Path) -> anyhow::Result<Option<ServeConfig>> {
    let path = data_dir.join(SERVE_FILE);
    let bytes = std::fs::read(&path)
        .with_context(|| format!("{}: no existing komet serve config", path.display()))?;
    let mut config: ServeConfig = serde_json::from_slice(&bytes)
        .with_context(|| format!("{}: not a komet serve config", path.display()))?;
    if config.auth_version >= PAIR_VERSION
        && !config.server_token.is_empty()
        && !config.admin_token.is_empty()
    {
        return Ok(None);
    }
    config.auth_version = PAIR_VERSION;
    config.server_token = fresh_token();
    config.admin_token = fresh_token();
    write_private(&path, &config)?;
    komet_sync_server::ClientAuth::open(data_dir)?;
    Ok(Some(config))
}

pub fn load_saved_config(data_dir: &Path) -> anyhow::Result<ServeConfig> {
    let path = data_dir.join(SERVE_FILE);
    let bytes = std::fs::read(&path)
        .with_context(|| format!("{}: no existing komet serve config", path.display()))?;
    let config: ServeConfig = serde_json::from_slice(&bytes)
        .with_context(|| format!("{}: not a komet serve config", path.display()))?;
    if config.auth_version < PAIR_VERSION
        || config.server_token.is_empty()
        || config.admin_token.is_empty()
    {
        anyhow::bail!("shared bearer migration required; run `komet access migrate`");
    }
    Ok(config)
}

/// `komet://pair/…` for the desktop app. Rejected when no public URL is known,
/// and validated through the same decoder the app runs.
pub fn pair_link(config: &ServeConfig, invitation: &str) -> Result<String, EnvError> {
    let url = config.public_url.as_deref().ok_or(EnvError::InvalidLink)?;
    let link = encode_pair_link(&PairPayload {
        v: PAIR_VERSION,
        label: config.label.clone(),
        url: url.to_string(),
        invitation: invitation.to_string(),
    });
    decode_pair_link(&link)?;
    Ok(link)
}

/// Print a single-use invitation, or proxy setup steps when no public URL is set.
/// Never print the reusable server/admin credentials.
pub fn print_pairing(config: &ServeConfig, data_dir: &Path) -> anyhow::Result<()> {
    print_pairing_for(config, data_dir, "New device")
}

pub fn print_pairing_for(
    config: &ServeConfig,
    data_dir: &Path,
    client_name: &str,
) -> anyhow::Result<()> {
    let invitation = if config.public_url.is_some() {
        Some(komet_sync_server::ClientAuth::open(data_dir)?.issue_invitation(client_name)?)
    } else {
        None
    };
    match invitation
        .as_deref()
        .ok_or(EnvError::InvalidLink)
        .and_then(|invite| pair_link(config, invite))
    {
        Ok(link) => {
            println!(
                "\nPairing link (a secret — paste it in Komet → Settings → Sync → Add \
                 device):\n\n{link}\n"
            );
            if let Some(url) = config.public_url.as_deref() {
                if komet_sync_server::sync_url_is_insecure(url) {
                    println!(
                        "Warning: {url} is plain HTTP, so this invitation travels unencrypted \
                         and anyone on that network could redeem it first. Fine on a LAN you already \
                         trust, not on the internet — pasting this link in Komet asks you to \
                         confirm that first."
                    );
                } else if url_host(url).is_some_and(|host| is_placeholder_host(&host)) {
                    println!(
                        "Warning: {url} is a documentation placeholder — the link points \
                         nowhere. Pass the real public origin and re-run --print-link."
                    );
                } else if let Err(err) = probe_public_url(url) {
                    println!(
                        "Warning: {url} did not answer ({err}). If its TLS proxy or service \
                         is not up yet this is expected; otherwise this link will fail the \
                         same way on the desktop — check the URL before pasting it."
                    );
                }
            }
        }
        Err(_) => {
            println!("No --public-url yet, so there is no pairing link to print.");
            println!("Expose this server behind TLS, then run:");
            println!("  komet serve --public-url https://YOUR_HOST --print-link");
            println!("Caddy on the same machine:");
            println!("  YOUR_HOST {{ reverse_proxy 127.0.0.1:{} }}", config.port);
        }
    }
    Ok(())
}

pub fn revoke_client(config: &ServeConfig, client_id: &str) -> anyhow::Result<()> {
    uuid::Uuid::parse_str(client_id).context("invalid client id")?;
    let endpoint = format!(
        "http://127.0.0.1:{}/admin/clients/{client_id}/revoke",
        config.port
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let response = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()?
            .post(endpoint)
            .bearer_auth(&config.admin_token)
            .send()
            .await
            .context("could not reach the local Komet server")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("client not found or already revoked");
        }
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!("local Komet server rejected the admin credential");
        }
        if !response.status().is_success() {
            anyhow::bail!("local Komet server could not revoke the client");
        }
        Ok(())
    })
}

/// Announce an invitation only when a URL/label is new. A restart stays silent
/// unless `--print-link` is passed, so supervisors do not collect fresh invites.
pub fn should_print_link(print_link_flag: bool, link_is_new: bool) -> bool {
    print_link_flag || link_is_new
}

/// Host of an http(s) URL — lowercase, no port, path or userinfo. `None` when
/// the URL has no parseable authority (the pair-link decoder rejects those).
fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?.0,
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Documentation placeholders — `example.com` & friends and the reserved TLDs.
/// A `--public-url` with one of these was copied verbatim from the docs.
fn is_placeholder_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    const DOMAINS: &[&str] = &["example.com", "example.net", "example.org"];
    DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        || matches!(
            host.rsplit('.').next(),
            Some("example" | "test" | "invalid" | "localhost")
        )
}

/// Best-effort proof that the public URL answers: `GET {url}/env` without the
/// bearer. Any HTTP response counts — the server answers 401, which still
/// proves DNS, TLS and the proxy path work. Only a transport failure means the
/// pasted link fails the same way on the desktop. Plain-HTTP LAN links are
/// skipped by the caller: their address is auto-detected and the server may
/// legitimately not be up yet when the link is printed.
fn probe_public_url(url: &str) -> Result<(), String> {
    let endpoint = format!("{}/env", url.trim_end_matches('/'));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(async {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|err| err.to_string())?
            .get(&endpoint)
            .send()
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
}

/// Loopback by default: the engine reaches its own server over 127.0.0.1, and
/// a bearer must not cross an interface in clear text unless the operator asked
/// for a plain-HTTP LAN link.
fn bind_host(public_url: Option<&str>) -> &'static str {
    match public_url {
        Some(url) if komet_sync_server::sync_url_is_insecure(url) => "0.0.0.0",
        _ => "127.0.0.1",
    }
}

/// Sync server on loopback (all interfaces for a plain-HTTP LAN link) + the
/// engine that runs this environment's sessions. The engine reaches its own
/// server over loopback, so the token never leaves the process to reach the
/// local registry.
pub async fn run(
    config: ServeConfig,
    data_dir: PathBuf,
    ipc_port: u16,
    harness: komet_engine::HarnessId,
) -> anyhow::Result<()> {
    let host = bind_host(config.public_url.as_deref());
    let listener = tokio::net::TcpListener::bind((host, config.port))
        .await
        .with_context(|| format!("binding the sync server on {host}:{}", config.port))?;
    tracing::info!(port = config.port, label = %config.label, "komet serve starting");

    let identity = config.identity();
    let sync = tokio::spawn(komet_sync_server::serve_listener_with_identity_and_access(
        listener,
        data_dir.clone(),
        config.server_token.clone(),
        Some(config.admin_token.clone()),
        identity,
    ));
    let engine = tokio::spawn(async move {
        komet_engine::Engine::new(komet_engine::EngineConfig {
            data_dir,
            edge_url: format!("http://127.0.0.1:{}", config.port),
            // The server-only credential is never included in a pairing link.
            edge_token: Some(config.user_id.clone()),
            sync_token: Some(config.server_token.clone()),
            ipc_port,
            default_harness: harness,
            org_id: Some(config.org_id.clone()),
        })
        .run()
        .await
    });

    // Either half exiting ends the process; the runtime aborts the other spawn.
    tokio::select! {
        result = sync => result.context("sync server task")??,
        result = engine => result.context("engine task")??,
    }
    Ok(())
}

/// Install this machine's user service as `komet serve` (replacing a headless
/// daemon unit), so the environment survives logout/reboot.
pub fn install_service(data_dir: &Path) -> anyhow::Result<()> {
    if !(cfg!(target_os = "linux") || cfg!(target_os = "macos")) {
        anyhow::bail!(
            "--install-service is only supported on Linux (systemd --user) and macOS (launchd); \
             run `komet serve` under your process manager instead"
        );
    }
    // No port on the command line: serve.json is the single source of truth.
    crate::daemon::install_with_args(data_dir, &["serve"])
}

/// `--lan`: this machine's address on its own network, as `http://{addr}:{port}`.
///
/// Plain HTTP carries the bearer in clear text, which is why this is an opt-in
/// flag and why [`print_pairing`] repeats the warning: it is for a network the
/// operator already trusts, not a substitute for TLS on the public internet.
fn lan_url(port: u16) -> anyhow::Result<String> {
    let addr = primary_lan_address().ok_or_else(|| anyhow::anyhow!(
        "--lan found no private address on this machine's default route. On a VPS with a public \
         IP only, put the server behind TLS and pass --public-url https://YOUR_HOST"
    ))?;
    Ok(lan_url_on(addr, port))
}

fn lan_url_on(addr: std::net::IpAddr, port: u16) -> String {
    let host = if addr.is_ipv6() {
        format!("[{addr}]")
    } else {
        addr.to_string()
    };
    format!("http://{host}:{port}")
}

/// Re-point a stored `--lan` URL at `port`; `None` when it is not one (its host
/// is public, or the port already matches), so an operator's address survives.
fn lan_url_on_port(url: &str, port: u16) -> Option<String> {
    let authority = url.strip_prefix("http://")?.split(['/', '?', '#']).next()?;
    let (host, stored) = match authority.strip_prefix('[') {
        Some(rest) => rest.split_once("]:")?,
        None => authority.rsplit_once(':')?,
    };
    let addr: std::net::IpAddr = host.parse().ok()?;
    if !is_lan_address(&addr) || stored.parse::<u16>().ok()? == port {
        return None;
    }
    Some(lan_url_on(addr, port))
}

/// The source address the kernel would use to reach the network — read off the
/// routing table by an unconnected UDP socket, so no packet is ever sent. Only a
/// private-range answer counts as a LAN address (`--lan` on a host whose default
/// route is the public internet would otherwise print a public URL).
fn primary_lan_address() -> Option<std::net::IpAddr> {
    use std::net::UdpSocket;
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect(("8.8.8.8", 53)).ok()?;
    match probe.local_addr().ok() {
        Some(addr) if is_lan_address(&addr.ip()) => Some(addr.ip()),
        _ => None,
    }
}

/// RFC 1918 v4, ULA v6 — and neither loopback nor link-local, which no other
/// device on the network can reach.
fn is_lan_address(addr: &std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
        }
        std::net::IpAddr::V6(v6) => !v6.is_loopback() && v6.segments()[0] & 0xfe00 == 0xfc00,
    }
}

/// 64 hex chars from two independently generated UUIDs.
pub(crate) fn fresh_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn default_label() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| "komet VPS".into())
}

fn write_private(path: &Path, config: &ServeConfig) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(config)?;
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(&bytes)?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(public_url: Option<&str>) -> ServeConfig {
        ServeConfig {
            auth_version: PAIR_VERSION,
            server_token: "server-token".into(),
            admin_token: "admin-token".into(),
            org_id: "org-1".into(),
            user_id: "user-1".into(),
            port: DEFAULT_PORT,
            public_url: public_url.map(Into::into),
            label: "VPS ovh".into(),
        }
    }

    #[test]
    fn serve_config_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let (first, link_is_new) = ServeConfig::load_or_create(
            dir.path(),
            Some("https://sync.acme.dev/".into()),
            Some(9000),
            Some("VPS ovh".into()),
            false,
        )
        .unwrap();
        assert!(link_is_new);
        assert_eq!(first.server_token.len(), 64);
        assert_eq!(first.admin_token.len(), 64);
        assert_eq!(first.public_url.as_deref(), Some("https://sync.acme.dev"));
        assert_eq!(first.port, 9000);

        let (reloaded, link_is_new) =
            ServeConfig::load_or_create(dir.path(), None, None, None, false).unwrap();
        assert!(
            !link_is_new,
            "an existing file is a restart, not a first run"
        );
        assert!(reloaded == first, "token, org, user and port are stable");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(SERVE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn lan_never_overrides_a_configured_public_url() {
        // Deterministic: with a URL already known, --lan must not probe the
        // network at all — the operator's choice (or the stored one) is it.
        let dir = tempfile::tempdir().unwrap();
        let (explicit, _) = ServeConfig::load_or_create(
            dir.path(),
            Some("https://sync.acme.dev".into()),
            Some(8787),
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            explicit.public_url.as_deref(),
            Some("https://sync.acme.dev")
        );

        let (stored, _) = ServeConfig::load_or_create(dir.path(), None, None, None, true).unwrap();
        assert_eq!(
            stored.public_url.as_deref(),
            Some("https://sync.acme.dev"),
            "a second --lan run must not re-detect away the saved URL"
        );
        assert_eq!(stored.server_token, explicit.server_token);
    }

    #[test]
    fn lan_address_is_a_private_reachable_one_only() {
        let v4 = |a: u8, b: u8| std::net::IpAddr::V4(format!("{a}.{b}.1.5").parse().unwrap());
        assert!(is_lan_address(&v4(10, 0)));
        assert!(is_lan_address(&v4(172, 16)));
        assert!(is_lan_address(&v4(172, 31)));
        assert!(is_lan_address(&v4(192, 168)));
        // Not private, or not reachable from another device on the network.
        assert!(!is_lan_address(&v4(172, 32)));
        assert!(!is_lan_address(&v4(203, 0)));
        assert!(!is_lan_address(&v4(127, 0)));
        assert!(!is_lan_address(&v4(169, 254)));
        let v6 = |first: u16| {
            std::net::IpAddr::V6(
                format!("{first:x}::1")
                    .parse::<std::net::Ipv6Addr>()
                    .expect("v6 test address"),
            )
        };
        assert!(is_lan_address(&v6(0xfd12)));
        assert!(!is_lan_address(&v6(0xfe12)));
        assert!(!is_lan_address(&std::net::IpAddr::V6(
            std::net::Ipv6Addr::LOCALHOST
        )));
    }

    #[test]
    fn pair_link_requires_public_url() {
        assert_eq!(
            pair_link(&config(None), "invite"),
            Err(EnvError::InvalidLink)
        );
        assert!(pair_link(&config(Some("ftp://nope")), "invite").is_err());
    }

    #[test]
    fn pair_link_round_trips_through_decoder() {
        let link = pair_link(&config(Some("https://sync.acme.dev")), "single-use-invite").unwrap();
        let payload = decode_pair_link(&link).unwrap();
        assert_eq!(payload.label, "VPS ovh");
        assert_eq!(payload.url, "https://sync.acme.dev");
        assert_eq!(payload.invitation, "single-use-invite");
    }

    #[test]
    fn placeholder_public_url_is_rejected_at_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        for url in [
            "https://sync.example.com",
            "https://example.com",
            "https://vps.example.org:8443",
            "https://box.test",
            "https://printer.localhost",
        ] {
            let err = match ServeConfig::load_or_create(
                dir.path(),
                Some(url.into()),
                None,
                None,
                false,
            ) {
                Err(err) => err,
                Ok(_) => panic!("placeholder URL should be rejected: {url}"),
            };
            assert!(
                err.to_string().contains("documentation placeholder"),
                "{url}: {err}"
            );
        }
        // Real origins — including tunnel URLs and LAN http — still pass.
        for url in [
            "https://sync.acme.dev",
            "https://8787-abc123.instabox.tech",
            "http://192.168.1.10:8787",
        ] {
            assert!(
                ServeConfig::load_or_create(dir.path(), Some(url.into()), None, None, false)
                    .is_ok(),
                "{url}"
            );
        }
    }

    #[test]
    fn url_host_strips_port_path_and_userinfo() {
        assert_eq!(
            url_host("https://Sync.Example.com:8443/path?x=1").as_deref(),
            Some("sync.example.com")
        );
        assert_eq!(
            url_host("http://user@192.168.1.2:8787").as_deref(),
            Some("192.168.1.2")
        );
        assert_eq!(
            url_host("https://[fd12::1]:8787/x").as_deref(),
            Some("fd12::1")
        );
        assert_eq!(url_host("not-a-url"), None);
    }

    #[test]
    fn print_link_is_not_emitted_on_plain_restart() {
        assert!(!should_print_link(false, false));
        assert!(should_print_link(false, true));
        assert!(should_print_link(true, false));
    }

    /// The one-liner gets re-run with the same flags, and anything that keeps
    /// stdout collects the secret: only a link that actually changed is new.
    #[test]
    fn re_running_the_same_public_url_is_not_a_new_link() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://sync.acme.dev";
        let (_, fresh) = ServeConfig::load_or_create(
            dir.path(),
            Some(url.into()),
            None,
            Some("vm1".into()),
            false,
        )
        .unwrap();
        assert!(fresh, "the first run has no link on disk yet");
        let (_, again) = ServeConfig::load_or_create(
            dir.path(),
            Some(url.into()),
            None,
            Some("vm1".into()),
            false,
        )
        .unwrap();
        assert!(!again, "same URL, same label — nothing new to print");
        let (_, moved) = ServeConfig::load_or_create(
            dir.path(),
            Some("https://sync-other.acme.dev".into()),
            None,
            Some("vm1".into()),
            false,
        )
        .unwrap();
        assert!(moved, "a new address makes a new link, so it must be shown");
    }

    #[test]
    fn a_saved_lan_url_follows_the_new_port() {
        let dir = tempfile::tempdir().unwrap();
        let seeded = ServeConfig {
            public_url: Some("http://192.168.1.10:8787".into()),
            ..config(None)
        };
        std::fs::write(
            dir.path().join(SERVE_FILE),
            serde_json::to_vec(&seeded).unwrap(),
        )
        .unwrap();

        let (changed, link_is_new) =
            ServeConfig::load_or_create(dir.path(), None, Some(9000), None, false).unwrap();
        assert_eq!(
            changed.public_url.as_deref(),
            Some("http://192.168.1.10:9000"),
            "the stored --lan address moves to the port this run binds"
        );
        assert!(link_is_new, "a moved port changes the printed link");
    }

    #[test]
    fn shared_bearer_requires_explicit_migration_and_is_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let old = serde_json::json!({
            "token": "shared-legacy-secret",
            "orgId": "org-1",
            "userId": "user-1",
            "port": DEFAULT_PORT,
            "publicUrl": "https://sync.acme.dev",
            "label": "VPS ovh"
        });
        std::fs::write(
            dir.path().join(SERVE_FILE),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();

        let err = match ServeConfig::load_or_create(dir.path(), None, None, None, false) {
            Err(err) => err,
            Ok(_) => panic!("legacy shared bearer must require explicit migration"),
        };
        assert!(err.to_string().contains("komet access migrate"));
        let migrated = migrate_shared_bearer(dir.path()).unwrap().unwrap();
        assert_ne!(migrated.server_token, "shared-legacy-secret");
        assert!(!migrated.admin_token.is_empty());
        let saved = std::fs::read_to_string(dir.path().join(SERVE_FILE)).unwrap();
        assert!(!saved.contains("shared-legacy-secret"));
        assert_eq!(migrated.auth_version, PAIR_VERSION);
    }

    #[test]
    fn a_bearer_only_crosses_all_interfaces_on_a_plain_http_lan_link() {
        assert_eq!(bind_host(None), "127.0.0.1");
        assert_eq!(bind_host(Some("https://sync.example.com")), "127.0.0.1");
        assert_eq!(bind_host(Some("http://127.0.0.1:8787")), "127.0.0.1");
        assert_eq!(bind_host(Some("http://192.168.1.10:8787")), "0.0.0.0");
    }
}
