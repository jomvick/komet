use std::collections::{BTreeSet, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Host {
    pub alias: String,
    pub hostname: String,
    pub user: String,
    pub port: u16,
    pub identity_files: Vec<String>,
    pub proxy_jump: Option<String>,
}

pub fn configured_hosts() -> anyhow::Result<Vec<String>> {
    let Some(home) = user_home() else {
        return Ok(Vec::new());
    };
    let config = home.join(".ssh").join("config");
    let mut aliases = BTreeSet::new();
    let mut visited = HashSet::new();
    collect_aliases(&config, &mut visited, &mut aliases)?;
    Ok(aliases.into_iter().collect())
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn collect_aliases(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
    aliases: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
    let Ok(canonical) = path.canonicalize() else {
        return Ok(());
    };
    if !visited.insert(canonical.clone()) {
        return Ok(());
    }
    let contents = std::fs::read_to_string(&canonical)
        .with_context(|| format!("reading SSH config {}", canonical.display()))?;
    aliases.extend(host_aliases(&contents));
    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((keyword, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("include") {
            for included in value.split_whitespace() {
                for included in expand_include(included, canonical.parent()) {
                    collect_aliases(&included, visited, aliases)?;
                }
            }
        }
    }
    Ok(())
}

fn host_aliases(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.split('#').next()?.trim();
            let (keyword, value) = line.split_once(char::is_whitespace)?;
            keyword.eq_ignore_ascii_case("host").then_some(value)
        })
        .flat_map(str::split_whitespace)
        .filter(|alias| is_literal_host_alias(alias))
        .map(str::to_owned)
        .collect()
}

fn expand_include(raw: &str, parent: Option<&Path>) -> Vec<PathBuf> {
    let path = if raw == "~" {
        user_home()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        user_home().map(|home| home.join(rest))
    } else {
        let path = PathBuf::from(raw);
        Some(if path.is_absolute() {
            path
        } else if let Some(parent) = parent {
            parent.join(path)
        } else {
            return Vec::new();
        })
    };
    let Some(path) = path else {
        return Vec::new();
    };

    let mut paths = vec![PathBuf::new()];
    for component in path.components() {
        let component = component.as_os_str();
        let Some(pattern) = component.to_str() else {
            return Vec::new();
        };
        if pattern.contains(['*', '?', '[']) {
            let mut expanded = Vec::new();
            for base in &paths {
                let directory = if base.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    base.as_path()
                };
                let Ok(entries) = std::fs::read_dir(directory) else {
                    continue;
                };
                expanded.extend(entries.filter_map(Result::ok).filter_map(|entry| {
                    let name = entry.file_name();
                    let name = name.to_str()?;
                    glob_pattern_matches(pattern, name).then_some(base.join(name))
                }));
            }
            paths = expanded;
        } else {
            for base in &mut paths {
                base.push(component);
            }
        }
    }
    paths.sort();
    paths
}

fn glob_pattern_matches(pattern: &str, value: &str) -> bool {
    fn matches(pattern: &[char], value: &[char]) -> bool {
        match pattern.first() {
            None => value.is_empty(),
            Some('*') => {
                matches(&pattern[1..], value)
                    || (!value.is_empty() && matches(pattern, &value[1..]))
            }
            Some('?') => !value.is_empty() && matches(&pattern[1..], &value[1..]),
            Some('[') => {
                let Some(end) = pattern.iter().position(|ch| *ch == ']') else {
                    return false;
                };
                let Some(value_ch) = value.first() else {
                    return false;
                };
                let set = &pattern[1..end];
                let contains = set
                    .windows(3)
                    .any(|range| range[1] == '-' && range[0] <= *value_ch && *value_ch <= range[2])
                    || set.contains(value_ch);
                contains && matches(&pattern[end + 1..], &value[1..])
            }
            Some(ch) if *ch == '\\' => {
                pattern.get(1) == value.first() && matches(&pattern[2..], &value[1..])
            }
            Some(ch) => value.first() == Some(ch) && matches(&pattern[1..], &value[1..]),
        }
    }
    matches(
        &pattern.chars().collect::<Vec<_>>(),
        &value.chars().collect::<Vec<_>>(),
    )
}

fn is_literal_host_alias(alias: &str) -> bool {
    !alias.is_empty()
        && !alias.starts_with('!')
        && !alias.starts_with('-')
        && !alias.contains(['*', '?', '[', ']', '!', '/', '\\'])
}

pub fn resolve_host(alias: &str) -> anyhow::Result<Host> {
    if !is_literal_host_alias(alias) || alias.chars().any(char::is_whitespace) {
        bail!("invalid SSH host alias");
    }
    let output = Command::new("ssh")
        .args(["-G", alias])
        .output()
        .context("running OpenSSH to resolve the host configuration")?;
    if !output.status.success() {
        bail!(
            "OpenSSH could not resolve {alias}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut hostname = alias.to_owned();
    let mut user = String::new();
    let mut port = 22;
    let mut identity_files = Vec::new();
    let mut proxy_jump = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((key, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match key {
            "hostname" => hostname = value.to_owned(),
            "user" => user = value.to_owned(),
            "port" => {
                port = value
                    .parse()
                    .with_context(|| format!("OpenSSH returned invalid port for {alias}"))?;
            }
            "identityfile" if value != "none" => identity_files.push(value.to_owned()),
            "proxyjump" if value != "none" => proxy_jump = Some(value.to_owned()),
            _ => {}
        }
    }
    if user.is_empty() || hostname.is_empty() {
        bail!("OpenSSH returned an incomplete configuration for {alias}");
    }
    Ok(Host {
        alias: alias.to_owned(),
        hostname,
        user,
        port,
        identity_files,
        proxy_jump,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePlatform {
    pub os: String,
    pub arch: String,
    pub service_state: String,
}

/// Check authentication, the server's existing host key, and the supported
/// remote install prerequisites. OpenSSH's known_hosts database is authoritative.
pub fn diagnose(alias: &str) -> anyhow::Result<RemotePlatform> {
    resolve_host(alias)?;
    println!("[1/4] Resolved {alias} using OpenSSH configuration.");

    let output = ssh_command(alias)
        .args(["sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting OpenSSH; install the OpenSSH client if it is missing")?;
    let mut child = output;
    child
        .stdin
        .take()
        .context("opening SSH diagnostic input")?
        .write_all(REMOTE_PROBE.as_bytes())
        .context("sending the SSH diagnostic")?;
    let output = child
        .wait_with_output()
        .context("waiting for SSH diagnostic")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let hint = if detail.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
            || detail.contains("Host key verification failed")
            || detail.contains("No ED25519 host key is known")
            || detail.contains("No ECDSA host key is known")
            || detail.contains("No RSA host key is known")
        {
            let candidate = candidate_host_fingerprint(alias)
                .map(|fingerprint| format!(" Candidate host fingerprint: {fingerprint}."))
                .unwrap_or_default();
            bail!(
                "OpenSSH rejected the host key for {alias}.{candidate} Verify this fingerprint through an independent trusted channel, then update ~/.ssh/known_hosts manually; Komet will not accept it automatically."
            );
        } else {
            "Check network reachability and public-key authentication. Komet uses BatchMode and will not prompt for or record a password."
        };
        bail!("SSH connection or host-key verification failed for {alias}. {hint}");
    }

    println!("[2/4] OpenSSH authenticated with a key already trusted in known_hosts.");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut os = None;
    let mut arch = None;
    let mut service_state = None;
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("os=") {
            os = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("arch=") {
            arch = Some(normalize_arch(value).to_owned());
        } else if let Some(value) = line.strip_prefix("service=") {
            service_state = Some(value.to_owned());
        }
    }
    let platform = RemotePlatform {
        os: os.context("remote diagnostic omitted OS")?,
        arch: arch.context("remote diagnostic omitted architecture")?,
        service_state: service_state.context("remote diagnostic omitted service state")?,
    };
    if platform.os != "Linux" {
        bail!(
            "SSH administration currently supports Linux hosts only; {alias} reports {}.",
            platform.os
        );
    }
    if !matches!(platform.arch.as_str(), "x86_64" | "aarch64") {
        bail!(
            "No signed Komet server artifact is published for Linux/{}.",
            platform.arch
        );
    }
    println!(
        "[3/4] Remote platform: Linux/{} (matching signed release artifacts are available).",
        platform.arch
    );
    if platform.service_state == "unavailable" {
        bail!("The remote systemd --user manager is unavailable to this SSH session.");
    }
    println!(
        "[4/4] systemd --user is available; komet.service state: {}.",
        platform.service_state
    );
    Ok(platform)
}

const REMOTE_PROBE: &str = r#"set -u
printf 'os='
uname -s || exit 1
printf 'arch='
uname -m || exit 1
if command -v systemctl >/dev/null 2>&1 && systemctl --user show -p LoadState --value komet.service >/dev/null 2>&1; then
  state="$(systemctl --user show -p LoadState --value komet.service 2>/dev/null || true)"
  printf 'service=%s\n' "${state:-unavailable}"
else
  printf 'service=unavailable\n'
fi
"#;

fn normalize_arch(arch: &str) -> &str {
    match arch {
        "amd64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    }
}

/// Download the latest signed Linux artifact for the remote host, transfer it
/// over the already-verified SSH connection, and install `komet serve` as the
/// remote user's persistent service.
pub async fn install(
    alias: &str,
    platform: &RemotePlatform,
    data_dir: &Path,
    public_url: &str,
    port: u16,
    label: Option<&str>,
    replace_service: bool,
) -> anyhow::Result<()> {
    validate_install_alias(alias)?;
    if platform.os != "Linux" || !matches!(platform.arch.as_str(), "x86_64" | "aarch64") {
        bail!("unsupported remote platform; run `komet ssh diagnose {alias}` first");
    }
    match (platform.service_state.as_str(), replace_service) {
        ("not-found", _) | ("loaded", true) => {}
        ("loaded", false) => bail!(
            "komet.service already exists on {alias}; pass --replace-service to explicitly replace it"
        ),
        (state, _) => bail!(
            "remote komet.service is in systemd state {state}; Komet will not modify this state automatically"
        ),
    }
    validate_public_url(public_url)?;

    let manifest = komet_update::fetch_latest()
        .await
        .context("fetching the latest signed Komet release manifest")?;
    if !safe_version(&manifest.version) {
        bail!("the signed release manifest contains an unsupported version string");
    }
    let artifact = format!("komet-{}-linux-{}.tar.gz", manifest.version, platform.arch);
    if !manifest.files.contains_key(&artifact) {
        bail!("the signed release manifest has no {artifact}; no remote changes were made");
    }
    println!(
        "Verified release metadata for Komet {} ({})",
        manifest.version, artifact
    );

    let transfer_dir = data_dir.join("ssh-transfers");
    std::fs::create_dir_all(&transfer_dir)
        .with_context(|| format!("creating {}", transfer_dir.display()))?;
    set_private_dir(&transfer_dir)?;
    let transfer_id = uuid::Uuid::new_v4().simple().to_string();
    let archive_path = transfer_dir.join(format!("{transfer_id}.tar.gz"));
    let _cleanup = RemoveTransfer(archive_path.clone());
    komet_update::download_release_file(&manifest, &artifact, &archive_path)
        .await
        .context("downloading and checking the release artifact against its signed SHA-256")?;
    println!("Verified SHA-256 for {artifact}.");

    let local_archive = std::fs::canonicalize(&archive_path)
        .with_context(|| format!("resolving the verified artifact {}", archive_path.display()))?;
    let remote_archive = format!(".komet-ssh-{transfer_id}.tar.gz");
    let scp = scp_command()
        .arg(local_archive)
        .arg(format!("{alias}:{remote_archive}"))
        .output()
        .context("starting scp")?;
    if !scp.status.success() {
        bail!("SCP transfer failed for {alias}; OpenSSH still requires a trusted known_hosts key");
    }

    let install_script = remote_install_script(
        &manifest.version,
        &remote_archive,
        public_url,
        port,
        label,
        replace_service,
    );
    let mut child = ssh_command(alias)
        .args(["sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting remote installation")?;
    child
        .stdin
        .take()
        .context("opening remote installer input")?
        .write_all(install_script.as_bytes())
        .context("sending the remote installer")?;
    let status = child.wait().context("waiting for remote installation")?;
    if !status.success() {
        bail!("remote Komet installation failed on {alias} (exit status {status})");
    }
    Ok(())
}

pub fn status(alias: &str, platform: &RemotePlatform) -> anyhow::Result<()> {
    require_linux_manager(platform, "show status")?;
    let output = run_remote_script(alias, "status", REMOTE_STATUS)?;
    print!("{output}");
    Ok(())
}

pub fn restart(alias: &str, platform: &RemotePlatform) -> anyhow::Result<()> {
    require_service(platform, "restart")?;
    run_remote_script(alias, "restart", REMOTE_RESTART)?;
    println!("Restarted Komet on {alias}.");
    Ok(())
}

pub fn repair(alias: &str, platform: &RemotePlatform) -> anyhow::Result<()> {
    require_linux_manager(platform, "repair")?;
    run_remote_script(alias, "repair", REMOTE_REPAIR)?;
    println!("Reloaded and restarted the Komet user service on {alias}.");
    Ok(())
}

pub async fn update(alias: &str, platform: &RemotePlatform, data_dir: &Path) -> anyhow::Result<()> {
    require_service(platform, "update")?;
    if platform.os != "Linux" || !matches!(platform.arch.as_str(), "x86_64" | "aarch64") {
        bail!("unsupported remote platform; run `komet ssh diagnose {alias}` first");
    }

    let manifest = komet_update::fetch_latest()
        .await
        .context("fetching the latest signed Komet release manifest")?;
    if !safe_version(&manifest.version) {
        bail!("the signed release manifest contains an unsupported version string");
    }
    let artifact = format!("komet-{}-linux-{}.tar.gz", manifest.version, platform.arch);
    if !manifest.files.contains_key(&artifact) {
        bail!("the signed release manifest has no {artifact}; no remote changes were made");
    }

    let transfer_dir = data_dir.join("ssh-transfers");
    std::fs::create_dir_all(&transfer_dir)
        .with_context(|| format!("creating {}", transfer_dir.display()))?;
    set_private_dir(&transfer_dir)?;
    let transfer_id = uuid::Uuid::new_v4().simple().to_string();
    let archive_path = transfer_dir.join(format!("{transfer_id}.tar.gz"));
    let _cleanup = RemoveTransfer(archive_path.clone());
    komet_update::download_release_file(&manifest, &artifact, &archive_path)
        .await
        .context("downloading and checking the release artifact against its signed SHA-256")?;
    let local_archive = std::fs::canonicalize(&archive_path)
        .with_context(|| format!("resolving the verified artifact {}", archive_path.display()))?;
    let remote_archive = format!(".komet-ssh-{transfer_id}.tar.gz");
    let scp = scp_command()
        .arg(local_archive)
        .arg(format!("{alias}:{remote_archive}"))
        .output()
        .context("starting scp")?;
    if !scp.status.success() {
        bail!("SCP transfer failed for {alias}; OpenSSH still requires a trusted known_hosts key");
    }

    let script = remote_update_script(&manifest.version, &remote_archive);
    run_remote_script(alias, "update", &script)?;
    println!("Updated Komet on {alias} to {}.", manifest.version);
    Ok(())
}

pub fn uninstall(alias: &str, platform: &RemotePlatform, remove_data: bool) -> anyhow::Result<()> {
    require_linux_manager(platform, "uninstall")?;
    let script = if remove_data {
        REMOTE_UNINSTALL_WITH_DATA
    } else {
        REMOTE_UNINSTALL
    };
    run_remote_script(alias, "uninstall", script)?;
    if remove_data {
        println!("Removed Komet and its data from {alias}.");
    } else {
        println!("Removed Komet and its service from {alias}; data was retained.");
    }
    Ok(())
}

fn require_service(platform: &RemotePlatform, operation: &str) -> anyhow::Result<()> {
    require_linux_manager(platform, operation)?;
    if platform.service_state != "loaded" {
        bail!("cannot {operation}: remote komet.service is not loaded");
    }
    Ok(())
}

fn require_linux_manager(platform: &RemotePlatform, operation: &str) -> anyhow::Result<()> {
    if platform.os != "Linux" || platform.service_state == "unavailable" {
        bail!("cannot {operation}: remote systemd --user is unavailable on this host");
    }
    Ok(())
}

fn run_remote_script(alias: &str, operation: &str, script: &str) -> anyhow::Result<String> {
    let mut child = ssh_command(alias)
        .args(["sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting the remote {operation} command"))?;
    child
        .stdin
        .take()
        .context("opening remote command input")?
        .write_all(script.as_bytes())
        .context("sending the remote command")?;
    let output = child
        .wait_with_output()
        .with_context(|| format!("waiting for the remote {operation} command"))?;
    if !output.status.success() {
        bail!(
            "remote {operation} failed on {alias}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

const REMOTE_STATUS: &str = r#"set -eu
systemctl --user show komet.service \
  --property=LoadState --property=ActiveState --property=SubState \
  --property=MainPID --property=ExecMainStatus
"#;

const REMOTE_RESTART: &str = r#"set -eu
systemctl --user restart komet.service
systemctl --user is-active --quiet komet.service
"#;

const REMOTE_REPAIR: &str = r#"set -eu
unit="$HOME/.config/systemd/user/komet.service"
test -f "$unit" || { echo "komet.service unit file is missing; refusing to recreate it without its original configuration." >&2; exit 20; }
systemctl --user daemon-reload
systemctl --user reset-failed komet.service
systemctl --user enable komet.service
systemctl --user restart komet.service || systemctl --user start komet.service
systemctl --user is-active --quiet komet.service
"#;

const REMOTE_UNINSTALL: &str = r#"set -eu
unit="$HOME/.config/systemd/user/komet.service"
if systemctl --user is-active --quiet komet.service; then
  systemctl --user stop komet.service
fi
if systemctl --user is-enabled --quiet komet.service; then
  systemctl --user disable komet.service
fi
rm -f -- "$unit"
systemctl --user daemon-reload
if [ -d "$HOME/.komet/app" ]; then
  find "$HOME/.komet/app" -mindepth 1 -maxdepth 1 -type d -name 'ssh-*' -exec rm -rf -- {} +
fi
"#;

const REMOTE_UNINSTALL_WITH_DATA: &str = r#"set -eu
if systemctl --user is-active --quiet komet.service; then
  systemctl --user stop komet.service
fi
if systemctl --user is-enabled --quiet komet.service; then
  systemctl --user disable komet.service
fi
rm -f -- "$HOME/.config/systemd/user/komet.service"
systemctl --user daemon-reload
rm -rf -- "$HOME/.komet"
"#;

fn remote_update_script(version: &str, archive: &str) -> String {
    format!(
        "set -eu\n\
         unit=\"$HOME/.config/systemd/user/komet.service\"\n\
         test -f \"$unit\" || {{ echo 'komet.service unit file is missing.' >&2; exit 20; }}\n\
         grep -F '/.komet/app/ssh-' \"$unit\" >/dev/null || {{ echo 'The service is not an SSH-managed Komet install; refusing to replace its executable.' >&2; exit 21; }}\n\
         archive=\"$HOME/{}\"\n\
         app=\"$HOME/.komet/app/ssh-{}\"\n\
         stage=\"$HOME/.komet/app/.ssh-stage-{}-$$\"\n\
         trap 'rm -rf \"$stage\"; rm -f \"$archive\"' EXIT HUP INT TERM\n\
         if [ -e \"$app\" ] || [ -L \"$app\" ]; then echo 'Refusing to overwrite an existing versioned install.' >&2; exit 22; fi\n\
         mkdir -p \"$HOME/.komet/app\"\n\
         mkdir \"$stage\"\n\
         tar -xzf \"$archive\" -C \"$stage\" --strip-components=1\n\
         test -x \"$stage/komet\"\n\
         mv \"$stage\" \"$app\"\n\
         tmp=\"$unit.komet-update-$$\"\n\
         backup=\"$unit.komet-backup-$$\"\n\
         trap 'rm -rf \"$stage\"; rm -f \"$archive\" \"$tmp\" \"$backup\"' EXIT HUP INT TERM\n\
         cp -p \"$unit\" \"$backup\"\n\
         awk -v app=\"$app\" 'BEGIN {{ n=0 }} /^ExecStart=/ {{ print \"ExecStart=\" app \"/komet serve\"; n++; next }} {{ print }} END {{ if (n != 1) exit 23 }}' \"$unit\" > \"$tmp\"\n\
         chmod --reference=\"$unit\" \"$tmp\"\n\
         mv \"$tmp\" \"$unit\"\n\
         systemctl --user daemon-reload\n\
         if ! systemctl --user restart komet.service || ! systemctl --user is-active --quiet komet.service; then\n\
           mv \"$backup\" \"$unit\"\n\
           systemctl --user daemon-reload\n\
           if ! systemctl --user restart komet.service || ! systemctl --user is-active --quiet komet.service; then\n\
             echo 'Komet update failed and the previous service could not be restarted; run komet ssh repair after inspecting journalctl --user -u komet.service.' >&2\n\
             exit 24\n\
           fi\n\
           echo 'Komet update failed; the previous service configuration was restored.' >&2\n\
           exit 25\n\
         fi\n\
         rm -f \"$backup\"\n",
        archive, version, version,
    )
}

fn ssh_command(alias: &str) -> Command {
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=10",
        alias,
    ]);
    command
}

fn candidate_host_fingerprint(alias: &str) -> Option<String> {
    let output = Command::new("ssh")
        .args([
            "-vv",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
            alias,
            "true",
        ])
        .output()
        .ok()?;
    parse_host_fingerprint(&String::from_utf8_lossy(&output.stderr))
}

fn parse_host_fingerprint(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .find_map(|line| {
            line.split_once("Server host key:")
                .map(|(_, key)| key.trim())
        })
        .and_then(|key| key.split_once("SHA256:").map(|(_, value)| value))
        .map(|value| value.split_whitespace().next().unwrap_or(value).to_owned())
}

fn scp_command() -> Command {
    let mut command = Command::new("scp");
    command.args([
        "-q",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=10",
    ]);
    command
}

pub fn validate_install_alias(alias: &str) -> anyhow::Result<()> {
    if !is_literal_host_alias(alias)
        || !alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        bail!("SSH install requires a simple OpenSSH alias (ASCII letters, digits, dot, _ or -)");
    }
    Ok(())
}

fn remote_install_script(
    version: &str,
    archive: &str,
    public_url: &str,
    port: u16,
    label: Option<&str>,
    replace_service: bool,
) -> String {
    let label_arg = label
        .map(|value| format!(" --label {}", shell_quote(value)))
        .unwrap_or_default();
    let restart = if replace_service {
        "\nsystemctl --user restart komet.service\n"
    } else {
        ""
    };
    format!(
        "set -eu\n\
         version={}\n\
         archive_name={}\n\
         archive=\"${{HOME}}/${{archive_name}}\"\n\
         app=\"${{HOME}}/.komet/app/ssh-${{version}}\"\n\
         stage=\"${{HOME}}/.komet/app/.ssh-stage-${{version}}-$$\"\n\
         trap 'rm -rf \"$stage\"; rm -f \"$archive\"' EXIT HUP INT TERM\n\
         if [ -e \"$app\" ] || [ -L \"$app\" ]; then echo 'Refusing to overwrite an existing versioned install.' >&2; exit 20; fi\n\
         mkdir -p \"${{HOME}}/.komet/app\"\n\
         mkdir \"$stage\"\n\
         tar -xzf \"$archive\" -C \"$stage\" --strip-components=1\n\
         test -x \"$stage/komet\"\n\
         mv \"$stage\" \"$app\"\n\
         \"$app/komet\" serve --public-url {} --port {}{} --install-service{}\n",
        shell_quote(version),
        shell_quote(archive),
        shell_quote(public_url),
        port,
        label_arg,
        restart
    )
}

fn validate_public_url(url: &str) -> anyhow::Result<()> {
    if !url.starts_with("https://")
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || url.len() <= "https://".len()
    {
        bail!("--public-url must be a non-empty HTTPS URL without whitespace");
    }
    Ok(())
}

fn safe_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .split('.')
            .all(|component| !component.is_empty() && component.bytes().all(|b| b.is_ascii_digit()))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn set_private_dir(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restricting permissions on {}", path.display()))?;
    }
    Ok(())
}

struct RemoveTransfer(PathBuf);

impl Drop for RemoveTransfer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("partial"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_alias_parser_excludes_patterns_and_negations() {
        let config = r#"
Host *
  User default
Host production staging *.internal !blocked
  User deploy
Host blocked
  User nobody
"#;
        let aliases: BTreeSet<_> = host_aliases(config).into_iter().collect();
        assert_eq!(
            aliases,
            BTreeSet::from(["blocked".into(), "production".into(), "staging".into()])
        );
    }

    #[test]
    fn include_glob_matches_only_the_final_component() {
        assert!(glob_pattern_matches("work-*.conf", "work-prod.conf"));
        assert!(!glob_pattern_matches("work-*.conf", "other.conf"));
        assert!(glob_pattern_matches("ssh-[0-9].conf", "ssh-4.conf"));
    }

    #[test]
    fn aliases_cannot_be_options_or_patterns() {
        for alias in ["", "-oProxyCommand=evil", "*.internal", "!blocked", "a/b"] {
            assert!(!is_literal_host_alias(alias), "{alias:?}");
        }
    }

    #[test]
    fn remote_architectures_are_normalized_to_release_names() {
        assert_eq!(normalize_arch("amd64"), "x86_64");
        assert_eq!(normalize_arch("arm64"), "aarch64");
        assert_eq!(normalize_arch("riscv64"), "riscv64");
    }

    #[test]
    fn install_script_quotes_user_values_and_uses_no_argv_secrets() {
        let script = remote_install_script(
            "1.2.3",
            ".komet-ssh-id.tar.gz",
            "https://komet.example/path?x='; touch nope",
            8787,
            Some("ops ' team"),
            false,
        );
        assert!(script.contains("'https://komet.example/path?x='\\''; touch nope'"));
        assert!(script.contains("'ops '\\'' team'"));
        assert!(script.contains("serve --public-url"));
        let replacement = remote_install_script(
            "1.2.3",
            ".komet-ssh-id.tar.gz",
            "https://komet.example",
            8787,
            None,
            true,
        );
        assert!(replacement.contains("systemctl --user restart komet.service"));
    }

    #[test]
    fn ssh_transport_requires_known_hosts_without_interactive_prompts() {
        let args: Vec<_> = ssh_command("prod")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "StrictHostKeyChecking=yes"])
        );
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(args.contains(&"prod".to_owned()));
        assert!(validate_install_alias("prod-1.example").is_ok());
        assert!(validate_install_alias("prod:other").is_err());
        assert!(validate_install_alias("user@prod").is_err());
    }

    #[test]
    fn host_key_fingerprints_are_extracted_without_weakening_known_hosts() {
        let output = "debug1: Server host key: ssh-ed25519 SHA256:abc123xyz\n";
        assert_eq!(parse_host_fingerprint(output).as_deref(), Some("abc123xyz"));
        assert_eq!(parse_host_fingerprint("connection refused"), None);
        let args: Vec<_> = ssh_command("prod")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "StrictHostKeyChecking=yes"])
        );
    }

    #[test]
    fn remote_maintenance_requires_existing_units_and_update_preserves_service_environment() {
        assert!(REMOTE_STATUS.contains("systemctl --user show komet.service"));
        assert!(REMOTE_RESTART.contains("systemctl --user restart komet.service"));
        assert!(REMOTE_REPAIR.contains("systemctl --user daemon-reload"));
        assert!(!REMOTE_UNINSTALL.contains("rm -rf -- \"$HOME/.komet\""));
        assert!(REMOTE_UNINSTALL_WITH_DATA.contains("rm -rf -- \"$HOME/.komet\""));

        let script = remote_update_script("1.2.3", ".komet-ssh-id.tar.gz");
        assert!(script.contains("grep -F '/.komet/app/ssh-'"));
        assert!(script.contains("awk -v app=\"$app\""));
        assert!(script.contains("ExecStart=\" app \"/komet serve"));
        assert!(script.contains("systemctl --user restart komet.service"));
        assert!(script.contains("the previous service configuration was restored"));
        assert!(script.contains("ssh-1.2.3"));
    }

    #[test]
    fn only_https_public_urls_and_numeric_release_versions_are_supported() {
        assert!(validate_public_url("https://komet.example").is_ok());
        for url in [
            "http://komet.example",
            "https://bad host",
            "https://\nexample",
        ] {
            assert!(validate_public_url(url).is_err(), "{url:?}");
        }
        assert!(safe_version("1.2.3"));
        assert!(!safe_version("../komet"));
        assert!(!safe_version("1.2.3-beta"));
    }
}
