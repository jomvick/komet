//! komet-update — release checking and self-update, shared by the engine (the
//! background checker + `ApplyUpdate`), the CLI (`komet update`), and the UI
//! (the sidebar update strip + macOS bundle swap).
//!
//! Release layout (see `.github/workflows/release.yml`):
//! artifacts are assets of the newest GitHub Release in [`RELEASE_REPO`]. The
//! latest version comes from the GitHub API (`releases/latest`); a
//! `manifest.json` release asset carries the sha256 per artifact.
//!
//! Install kinds and their update paths:
//! - **Managed** (`~/.komet/app/<ver>` + `current` symlink — the curl|sh
//!   installer): download the headless tarball into a new versioned dir, flip
//!   the symlink, restart the service. The UI stages first and applies only
//!   after the user confirms a restart.
//! - **MacApp** (running out of an app bundle): download the app tarball, swap the
//!   bundle directory, relaunch. Driven by the UI.
//! - **Unmanaged** (source builds, hand-copied binaries): report only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;

/// The version compiled into this binary (the workspace version).
pub const fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Background check cadence.
const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
/// Retry sooner after a failed check (offline boot, transient network error).
const CHECK_RETRY: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// First check waits out engine boot (room joins, doc re-sync).
const CHECK_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_secs(20);
/// While an auto-apply is deferred behind active sessions, re-probe idleness
/// this often.
const IDLE_RECHECK: std::time::Duration = std::time::Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// Release metadata
// ---------------------------------------------------------------------------

/// GitHub `owner/repo` the releases are published to (see release.yml).
const RELEASE_REPO: &str = "jomvick/komet";
/// Env override for [`RELEASE_REPO`] — lets forks self-update from their own
/// releases without recompiling.
fn release_repo() -> String {
    std::env::var("KOMET_RELEASE_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| RELEASE_REPO.into())
}

/// Stable download URL for a release asset: GitHub redirects it to S3, so no
/// API call is needed per file (only for discovering the latest tag).
fn release_asset_url(repo: &str, version: &str, file: &str) -> String {
    format!("https://github.com/{repo}/releases/download/v{version}/{file}")
}

/// Hex encoded Ed25519 public key of the release signing key, set at build
/// time by the release workflow. Deliberately not affected by
/// `KOMET_RELEASE_REPO`: a fork must build with its own key to update from
/// its own releases. See docs/release-signing.md.
const RELEASE_PUBLIC_KEY: Option<&str> = option_env!("KOMET_RELEASE_PUBLIC_KEY");

/// Release asset manifest, published with a detached signature
/// (`manifest.json.sig`) by the release workflow.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    /// Artifact file name to metadata. A file missing here is never installed.
    #[serde(default)]
    pub files: BTreeMap<String, FileMeta>,
}

/// Parse the 32 byte Ed25519 public key from its hex form.
fn parse_public_key(hex: &str) -> anyhow::Result<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 {
        bail!(
            "release public key must be 64 hex characters, got {}",
            hex.len()
        );
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .context("release public key is not valid hex")?;
    }
    Ok(key)
}

/// The public key compiled into this build, or an error explaining that this
/// build cannot verify (and therefore cannot install) updates.
fn release_public_key() -> anyhow::Result<[u8; 32]> {
    let hex = RELEASE_PUBLIC_KEY.filter(|k| !k.trim().is_empty()).ok_or_else(|| {
        anyhow::anyhow!(
            "this build has no release signing key (KOMET_RELEASE_PUBLIC_KEY), so updates cannot be verified"
        )
    })?;
    parse_public_key(hex)
}

/// Check the detached Ed25519 `signature` of the raw manifest bytes against
/// `public_key`, then parse it. The manifest must describe `tag_version`, so a
/// validly signed manifest of an older release cannot be replayed under a
/// newer tag.
fn verify_manifest(
    bytes: &[u8],
    signature: &[u8],
    public_key: &[u8; 32],
    tag_version: &str,
) -> anyhow::Result<Manifest> {
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(bytes, signature)
        .map_err(|_| anyhow::anyhow!("manifest.json signature is not valid for the release key"))?;
    let manifest: Manifest = serde_json::from_slice(bytes).context("parsing manifest.json")?;
    if manifest.version != tag_version {
        bail!(
            "manifest.json describes version {} but the release is {tag_version}",
            manifest.version
        );
    }
    Ok(manifest)
}

/// The sha256 a release file must match. Files without one are refused.
fn expected_checksum<'a>(manifest: &'a Manifest, file: &str) -> anyhow::Result<&'a str> {
    manifest
        .files
        .get(file)
        .and_then(|meta| meta.sha256.as_deref())
        .ok_or_else(|| anyhow::anyhow!("release {} has no checksum for {file}", manifest.version))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileMeta {
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Artifact-name platform pair — `uname`-style strings matching the packaging
/// scripts: `linux-x86_64`, `linux-aarch64`, `macos-arm64`.
pub fn platform_key() -> (&'static str, &'static str) {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let arch = match (os, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, arch) => arch,
    };
    (os, arch)
}

/// `komet-<ver>-<os>-<arch>.tar.gz` — the headless/CLI tarball (Linux CI builds).
pub fn headless_artifact(version: &str) -> String {
    let (os, arch) = platform_key();
    format!("komet-{version}-{os}-{arch}.tar.gz")
}

/// `komet-<ver>-macos-<arch>-app.tar.gz` — the macOS app update payload.
pub fn mac_app_artifact(version: &str) -> String {
    let (_, arch) = platform_key();
    format!("komet-{version}-macos-{arch}-app.tar.gz")
}

/// Build the public GitHub release page URL for a version.
pub fn release_url(version: &str) -> String {
    format!(
        "https://github.com/{}/releases/tag/v{version}",
        release_repo()
    )
}

/// Strictly-newer dotted-numeric compare (`0.1.10` > `0.1.9` > `0.1`).
/// Unparseable versions never count as newer — a garbage `latest.txt` must not
/// trigger an update loop.
pub fn version_newer(latest: &str, current: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        let nums: Vec<u64> = v
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        (!nums.is_empty()).then_some(nums)
    }
    match (parts(latest), parts(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Fetch the newest release metadata: the latest tag from the GitHub API, then
/// `manifest.json` and its signature. Fails unless the manifest is signed by
/// the release key compiled into this build.
pub async fn fetch_latest() -> anyhow::Result<Manifest> {
    let public_key = release_public_key()?;
    let repo = release_repo();
    let client = http_client()?;
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let release: GhRelease = client
        .get(&api_url)
        .send()
        .await
        .with_context(|| format!("fetching {api_url}"))?
        .error_for_status()
        .with_context(|| format!("fetching {api_url}"))?
        .json()
        .await
        .context("parsing the GitHub release")?;
    let version = release.tag_name.trim().trim_start_matches('v').to_string();
    if version.is_empty() {
        bail!("GitHub release has an empty tag_name");
    }
    let manifest = fetch_release_asset(&client, &repo, &version, "manifest.json").await?;
    let signature = fetch_release_asset(&client, &repo, &version, "manifest.json.sig").await?;
    verify_manifest(&manifest, &signature, &public_key, &version)
}

/// Like [`fetch_latest`] but skips signature verification — used for dev / CI
/// builds that have no `KOMET_RELEASE_PUBLIC_KEY` compiled in.  We can still
/// compare version numbers to tell the user whether a newer release exists,
/// we just cannot safely *install* it without a verified manifest.
async fn fetch_latest_unverified() -> anyhow::Result<Manifest> {
    let repo = release_repo();
    let client = http_client()?;
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let release: GhRelease = client
        .get(&api_url)
        .send()
        .await
        .with_context(|| format!("fetching {api_url}"))?
        .error_for_status()
        .with_context(|| format!("fetching {api_url}"))?
        .json()
        .await
        .context("parsing the GitHub release")?;
    let version = release.tag_name.trim().trim_start_matches('v').to_string();
    if version.is_empty() {
        bail!("GitHub release has an empty tag_name");
    }
    let manifest_bytes = fetch_release_asset(&client, &repo, &version, "manifest.json").await?;
    let manifest: Manifest =
        serde_json::from_slice(&manifest_bytes).context("parsing manifest.json")?;
    Ok(manifest)
}

async fn fetch_release_asset(
    client: &reqwest::Client,
    repo: &str,
    version: &str,
    file: &str,
) -> anyhow::Result<Vec<u8>> {
    let url = release_asset_url(repo, version, file);
    let bytes = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?
        .error_for_status()
        .with_context(|| format!("fetching {url}"))?
        .bytes()
        .await
        .with_context(|| format!("reading {url}"))?;
    Ok(bytes.to_vec())
}

/// GitHub API shape of a release (only the fields we need).
#[derive(Debug, Deserialize)]
struct GhRelease {
    #[serde(rename = "tag_name")]
    tag_name: String,
}

fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("komet/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building http client")
}

// ---------------------------------------------------------------------------
// Install-kind detection
// ---------------------------------------------------------------------------

/// How this binary was installed — decides the update path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// `~/.komet/app/<ver>/komet` behind the `current` symlink
    /// (curl|sh installer / a previous `komet update`).
    Managed { app_root: PathBuf },
    /// Running out of a macOS `.app` bundle.
    MacApp { bundle: PathBuf },
    /// Source build or hand-copied binary — updates are report-only.
    Unmanaged,
}

pub fn detect_install() -> InstallKind {
    let Ok(exe) = std::env::current_exe() else {
        return InstallKind::Unmanaged;
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    detect_install_from(&exe, home.as_deref())
}

fn detect_install_from(exe: &Path, home: Option<&Path>) -> InstallKind {
    if let Some(home) = home {
        // `current_exe` resolves the `current` symlink to the versioned dir.
        let app_root = home.join(".komet").join("app");
        if exe.starts_with(&app_root) {
            return InstallKind::Managed { app_root };
        }
    }
    for ancestor in exe.ancestors() {
        if ancestor.extension().is_some_and(|ext| ext == "app")
            && exe.starts_with(ancestor.join("Contents").join("MacOS"))
        {
            return InstallKind::MacApp {
                bundle: ancestor.to_path_buf(),
            };
        }
    }
    InstallKind::Unmanaged
}

// ---------------------------------------------------------------------------
// Download + verify
// ---------------------------------------------------------------------------

/// Stream the release asset `<file>` to `dest`, verifying it against the
/// signed manifest's sha256. Writes through a `.partial` sidecar so an
/// interrupted or rejected download never leaves a plausible artifact behind.
pub async fn download_release_file(
    manifest: &Manifest,
    file: &str,
    dest: &Path,
) -> anyhow::Result<()> {
    download_release_file_with_progress(manifest, file, dest, |_, _| {}).await
}

/// Stream a release asset while reporting the received byte count and the
/// server's declared total, when available.
pub async fn download_release_file_with_progress(
    manifest: &Manifest,
    file: &str,
    dest: &Path,
    mut progress: impl FnMut(u64, Option<u64>),
) -> anyhow::Result<()> {
    let url = release_asset_url(&release_repo(), &manifest.version, file);
    let expected = expected_checksum(manifest, file)?;
    let partial = dest.with_extension("partial");
    let resp = http_client()?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("downloading {url}"))?
        .error_for_status()
        .with_context(|| format!("downloading {url}"))?;
    let total = resp.content_length();
    let mut out = tokio::fs::File::create(&partial)
        .await
        .with_context(|| format!("creating {}", partial.display()))?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading download stream")?;
        downloaded += chunk.len() as u64;
        hasher.update(&chunk);
        out.write_all(&chunk).await.context("writing download")?;
        progress(downloaded, total);
    }
    out.flush().await.ok();
    drop(out);
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        tokio::fs::remove_file(&partial).await.ok();
        bail!("checksum mismatch for {file}: expected {expected}, got {actual}");
    }
    tokio::fs::rename(&partial, dest)
        .await
        .with_context(|| format!("moving {} into place", dest.display()))?;
    Ok(())
}

fn run(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Managed (symlink) installs — the daemon/VPS path
// ---------------------------------------------------------------------------

/// Download + unpack the headless tarball into `app_root/<ver>` (idempotent —
/// an already-staged version is reused). Returns the versioned dir.
pub async fn stage_headless(manifest: &Manifest, app_root: &Path) -> anyhow::Result<PathBuf> {
    stage_headless_with_progress(manifest, app_root, |_, _| {}).await
}

/// Like [`stage_headless`], reporting download progress while the signed
/// artifact is streamed. Extraction and checksum verification remain unchanged.
pub async fn stage_headless_with_progress(
    manifest: &Manifest,
    app_root: &Path,
    progress: impl FnMut(u64, Option<u64>),
) -> anyhow::Result<PathBuf> {
    let version = &manifest.version;
    let dest = app_root.join(version);
    if dest.join("komet").exists() {
        return Ok(dest);
    }
    let file = headless_artifact(version);
    let stage = app_root.join(format!(".stage-{version}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).with_context(|| format!("creating {}", stage.display()))?;
    let result = async {
        let tarball = stage.join(&file);
        download_release_file_with_progress(manifest, &file, &tarball, progress).await?;
        let unpacked = stage.join("unpacked");
        std::fs::create_dir_all(&unpacked)?;
        // Tarball root is the versioned stage dir (see scripts/package-linux.sh);
        // strip it exactly as install.sh does.
        run(
            "tar",
            &[
                "-xzf",
                &tarball.to_string_lossy(),
                "-C",
                &unpacked.to_string_lossy(),
                "--strip-components=1",
            ],
        )?;
        if !unpacked.join("komet").is_file() {
            bail!("tarball {file} did not contain a komet binary");
        }
        match std::fs::rename(&unpacked, &dest) {
            Ok(()) => {}
            // Lost a race with another stager — the staged copy is equivalent.
            Err(_) if dest.join("komet").exists() => {}
            Err(err) => {
                return Err(err).with_context(|| format!("moving {} into place", dest.display()));
            }
        }
        Ok(dest.clone())
    }
    .await;
    let _ = std::fs::remove_dir_all(&stage);
    result
}

/// Atomically repoint `app_root/current` at `app_root/<ver>` (symlink to a temp
/// name, then rename over — never a window with no `current`).
pub fn apply_headless(app_root: &Path, version: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let target = app_root.join(version);
        if !target.join("komet").exists() {
            bail!("{} is not a staged install", target.display());
        }
        let tmp = app_root.join(format!(".current-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(&target, &tmp).context("creating current symlink")?;
        std::fs::rename(&tmp, app_root.join("current")).context("swapping current symlink")?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Design doc (l.331-347): Windows branch — download the MSI and run
        // `msiexec /i <file> /qn /norestart`, wait for exit; no symlink swap.
        // The managed-install path does not apply to MSI-based installs on Windows
        // (detect_install returns Unmanaged), so this branch is kept for future
        // upgrade-path compatibility. In the meantime, inform the user.
        bail!(
            "Windows managed installs use MSI; updates are driven by the Komet UI. \
             See the design doc for the planned MSI upgrade path."
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (app_root, version);
        bail!("managed installs are unix-only");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRestart {
    Restarted,
    NotInstalled,
}

fn systemd_unit_is_installed(load_state: &str) -> anyhow::Result<bool> {
    match load_state.trim() {
        "not-found" => Ok(false),
        "" => bail!("systemctl returned no LoadState for komet.service"),
        _ => Ok(true),
    }
}

/// Whether the managed Linux install has the user service that restarts the
/// engine after an update is applied.
pub fn user_service_installed() -> anyhow::Result<bool> {
    if !cfg!(target_os = "linux") {
        return Ok(false);
    }
    let output = match std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "komet.service",
            "--property=LoadState",
            "--value",
        ])
        .output()
    {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).context("checking whether komet.service is installed"),
    };
    if !output.status.success() {
        bail!(
            "systemctl --user show komet.service failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    systemd_unit_is_installed(&String::from_utf8_lossy(&output.stdout))
}

fn require_quiescent(quiescent: bool) -> anyhow::Result<()> {
    if !quiescent {
        bail!("finish active sessions and close open terminals before applying the update");
    }
    Ok(())
}

/// Restart the installed engine service after a symlink swap. Desktop installs
/// do not necessarily have a service; their running app must be relaunched.
pub fn restart_service() -> anyhow::Result<ServiceRestart> {
    if cfg!(target_os = "macos") {
        let output = std::process::Command::new("id").arg("-u").output()?;
        let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        run(
            "launchctl",
            &["kickstart", "-k", &format!("gui/{uid}/sh.komet.app")],
        )?;
    } else {
        if cfg!(target_os = "linux") && !user_service_installed()? {
            return Ok(ServiceRestart::NotInstalled);
        }
        run("systemctl", &["--user", "restart", "komet.service"])
            .context("restarting komet.service")?;
    }
    Ok(ServiceRestart::Restarted)
}

// ---------------------------------------------------------------------------
// macOS app-bundle installs — the desktop path
// ---------------------------------------------------------------------------

/// Download + unpack the app tarball into `{data_dir}/updates/<ver>/Komet.app`
/// (idempotent). Returns the staged bundle path.
pub async fn stage_mac_app(manifest: &Manifest, data_dir: &Path) -> anyhow::Result<PathBuf> {
    let version = &manifest.version;
    let dir = data_dir.join("updates").join(version);
    let staged = dir.join("Komet.app");
    if staged.join("Contents/MacOS/komet").exists() {
        return Ok(staged);
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = mac_app_artifact(version);
    let tarball = dir.join(&file);
    download_release_file(manifest, &file, &tarball).await?;
    run(
        "tar",
        &[
            "-xzf",
            &tarball.to_string_lossy(),
            "-C",
            &dir.to_string_lossy(),
        ],
    )?;
    std::fs::remove_file(&tarball).ok();
    if !staged.join("Contents/MacOS/komet").exists() {
        bail!("app tarball {file} did not contain Komet.app");
    }
    Ok(staged)
}

/// Swap the installed bundle for the staged one: `ditto` the staged copy next to
/// the target (metadata-preserving, cross-volume safe), then two renames — the
/// old bundle is restored if the second rename fails.
pub fn apply_mac_app(staged: &Path, bundle: &Path) -> anyhow::Result<()> {
    let parent = bundle
        .parent()
        .context("app bundle has no parent directory")?;
    let name = bundle
        .file_name()
        .context("app bundle has no name")?
        .to_string_lossy();
    let pid = std::process::id();
    let fresh = parent.join(format!(".{name}.new-{pid}"));
    let old = parent.join(format!(".{name}.old-{pid}"));
    let _ = std::fs::remove_dir_all(&fresh);
    run(
        "ditto",
        &[&staged.to_string_lossy(), &fresh.to_string_lossy()],
    )?;
    std::fs::rename(bundle, &old).context("moving the current app aside")?;
    if let Err(err) = std::fs::rename(&fresh, bundle) {
        let _ = std::fs::rename(&old, bundle);
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(err).context("installing the new app bundle");
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Detached relauncher: waits for THIS process to exit, then `open`s the bundle.
/// (Opening before exit would race the single-instance engine lock and the IPC
/// port.) The caller quits the app after this returns.
pub fn relaunch_app_after_exit(bundle: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let pid = std::process::id();
        let script = format!(
            "while /bin/kill -0 {pid} 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"{}\"",
            bundle.display()
        );
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        if let Err(err) = command.spawn() {
            tracing::error!(error = %err, "failed to spawn the relauncher");
        }
    }
    #[cfg(windows)]
    {
        // Design doc: Windows branch — `cmd /c start "" "<exe>"`.
        // bundle on Windows is the exe path; start it detached.
        let _ = (bundle);
        let exe = bundle.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", exe])
            .spawn();
    }
    #[cfg(not(unix))]
    {
        let _ = bundle;
    }
}

/// Relaunch a managed executable after this process exits, preserving its
/// original arguments. The fixed shell program receives paths as positional
/// arguments so executable paths never become shell syntax.
pub fn relaunch_executable_after_exit(executable: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                "pid=$1; shift; while kill -0 \"$pid\" 2>/dev/null; do sleep 0.2; done; \
                 sleep 1; exec \"$@\"",
            )
            .arg("komet-relauncher")
            .arg(std::process::id().to_string())
            .arg(executable)
            .args(std::env::args_os().skip(1))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        if let Err(err) = command.spawn() {
            tracing::error!(error = %err, "failed to spawn the relauncher");
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new(executable).spawn();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = executable;
    }
}

// ---------------------------------------------------------------------------
// Engine-side checker
// ---------------------------------------------------------------------------

/// What the engine reports over the `UpdateStatus` stream. Version facts only —
/// download/apply progress is owned by whoever drives the update (UI or CLI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub update_available: bool,
    /// Epoch ms of the last successful check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Artifact names advertised by the release manifest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_assets: Vec<String>,
}

impl UpdateStatus {
    fn initial() -> Self {
        Self {
            current_version: current_version().to_string(),
            latest_version: None,
            update_available: false,
            checked_at: None,
            error: None,
            available_assets: Vec::new(),
        }
    }
}

/// `KOMET_AUTO_UPDATE=1|true|yes` — headless daemons apply updates themselves.
fn auto_update_enabled() -> bool {
    std::env::var("KOMET_AUTO_UPDATE")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// "Nothing would be interrupted by a restart right now" — wired by the engine
/// to its live-run and open-terminal registries. `None` = no gate.
pub type QuiescentCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Background release checker: polls the GitHub releases on a 6h cadence and
/// publishes [`UpdateStatus`] over a watch channel (the `UpdateStatus` RPC
/// stream). Managed installs with `KOMET_AUTO_UPDATE` set stage + apply + service
/// restart on their own — but only in a quiet window: while `quiescent` reports
/// activity, the apply defers and re-probes every [`IDLE_RECHECK`].
#[derive(Clone)]
pub struct Updater {
    status_tx: Arc<watch::Sender<UpdateStatus>>,
    check_tx: Arc<watch::Sender<u64>>,
    quiescent: Option<QuiescentCheck>,
    /// Flips to true exactly once; the check loop selects against it so
    /// cancellation lands at any await point (no tokio-util in this crate).
    shutdown_tx: Arc<watch::Sender<bool>>,
    check_task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Updater {
    /// Spawn the check loop (must run on a tokio runtime).
    pub fn spawn(quiescent: Option<QuiescentCheck>) -> Self {
        let (status_tx, _) = watch::channel(UpdateStatus::initial());
        let (check_tx, _) = watch::channel(0);
        let (shutdown_tx, _) = watch::channel(false);
        let updater = Self {
            status_tx: Arc::new(status_tx),
            check_tx: Arc::new(check_tx),
            quiescent,
            shutdown_tx: Arc::new(shutdown_tx),
            check_task: Arc::new(std::sync::Mutex::new(None)),
        };
        let for_loop = updater.clone();
        let task = tokio::spawn(async move { for_loop.check_loop().await });
        *updater.check_task.lock().unwrap() = Some(task);
        updater
    }

    /// Stop the check loop and wait for it to exit — a replaced runtime must
    /// not keep polling the release feed (or auto-applying) in the background.
    /// Idempotent, and callable from any clone.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let task = self
            .check_task
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    pub fn watch(&self) -> watch::Receiver<UpdateStatus> {
        self.status_tx.subscribe()
    }

    /// Wake the release checker immediately, for example when authentication
    /// recovers after the process started offline.
    pub fn check_now(&self) {
        self.check_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    fn quiescent_now(&self) -> bool {
        self.quiescent.as_ref().is_none_or(|check| check())
    }

    async fn check_loop(&self) {
        let mut shutdown = self.shutdown_tx.subscribe();
        // Shutdown must cut the loop at ANY await point — including mid
        // `check_once()` / `auto_apply_when_idle()` HTTP — so the whole body
        // races the flag rather than checking it between iterations.
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => {}
            _ = async {
                let mut checks = self.check_tx.subscribe();
                tokio::select! {
                    _ = tokio::time::sleep(CHECK_INITIAL_DELAY) => {}
                    _ = checks.changed() => {}
                }
                loop {
                    let ok = self.check_once().await;
                    if ok
                        && self.status_tx.borrow().update_available
                        && auto_update_enabled()
                        && let InstallKind::Managed { .. } = detect_install()
                    {
                        self.auto_apply_when_idle().await;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(if ok { CHECK_INTERVAL } else { CHECK_RETRY }) => {}
                        _ = checks.changed() => {}
                    }
                }
            } => {}
        }
    }

    /// Sessions must never die to an update: pre-stage the download now
    /// (harmless while busy), wait for a quiet window (no live runs, no open
    /// terminals), then apply — which re-fetches the manifest (so a long defer
    /// lands on whatever is newest) and reuses the staged dir, keeping the
    /// idle→restart gap to well under a second.
    async fn auto_apply_when_idle(&self) {
        if let InstallKind::Managed { app_root } = detect_install() {
            match fetch_latest().await {
                Ok(manifest) if version_newer(&manifest.version, current_version()) => {
                    if let Err(err) = stage_headless(&manifest, &app_root).await {
                        tracing::warn!(error = %err, "auto-update staging failed");
                        return;
                    }
                }
                Ok(_) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "auto-update staging fetch failed");
                    return;
                }
            }
        }
        let mut deferred = false;
        while !self.quiescent_now() {
            if !deferred {
                deferred = true;
                tracing::info!("auto-update deferred: sessions or terminals active");
            }
            tokio::time::sleep(IDLE_RECHECK).await;
        }
        match self.apply().await {
            Ok(version) => tracing::info!(%version, "auto-update applied"),
            Err(err) => tracing::warn!(error = %err, "auto-update failed"),
        }
    }

    /// One check; returns false on fetch failure (retry sooner).
    ///
    /// When this build has no `KOMET_RELEASE_PUBLIC_KEY` (dev/CI builds) we
    /// skip signature verification and just compare version numbers — the user
    /// still gets "up to date" or the update-available popup without seeing an
    /// internal build-config error.
    async fn check_once(&self) -> bool {
        // First try the verified path; if the only problem is a missing signing
        // key, fall back silently to the unverified version-number check.
        let result = match release_public_key() {
            Ok(_) => fetch_latest().await,
            Err(_) => {
                tracing::debug!(
                    "no release signing key — checking versions without signature verification"
                );
                fetch_latest_unverified().await
            }
        };

        match result {
            Ok(manifest) => {
                let status = UpdateStatus {
                    current_version: current_version().to_string(),
                    update_available: version_newer(&manifest.version, current_version()),
                    latest_version: Some(manifest.version),
                    checked_at: Some(now_ms()),
                    error: None,
                    available_assets: manifest.files.keys().cloned().collect(),
                };
                if status.update_available {
                    tracing::info!(
                        latest = status.latest_version.as_deref().unwrap_or(""),
                        current = %status.current_version,
                        "update available"
                    );
                }
                self.status_tx.send_replace(status);
                true
            }
            Err(err) => {
                tracing::debug!(error = %err, "update check failed");
                self.status_tx
                    .send_modify(|s| s.error = Some(format!("{err:#}")));
                false
            }
        }
    }

    /// Stage + apply the newest release on THIS device (managed installs only),
    /// then restart the service after a short delay so the caller's RPC reply
    /// flushes before systemd/launchd kills this process.
    pub async fn apply(&self) -> anyhow::Result<String> {
        let InstallKind::Managed { app_root } = detect_install() else {
            bail!(
                "this install is not update-managed — the desktop app updates from its UI; \
                 source builds update via git"
            );
        };
        require_quiescent(self.quiescent_now())?;
        let manifest = fetch_latest().await?;
        if !version_newer(&manifest.version, current_version()) {
            bail!("already up to date ({})", current_version());
        }
        stage_headless(&manifest, &app_root).await?;
        if !self.quiescent_now() {
            bail!("work became active while staging; the update is ready but was not applied");
        }
        apply_headless(&app_root, &manifest.version)?;
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            match restart_service() {
                Ok(ServiceRestart::Restarted) => {}
                Ok(ServiceRestart::NotInstalled) => {
                    tracing::info!("no service installed; restart Komet to finish the update");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "service restart failed — restart Komet to finish the update");
                }
            }
        });
        Ok(manifest.version)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_requires_a_quiet_engine() {
        assert!(require_quiescent(true).is_ok());
        let error = require_quiescent(false).unwrap_err().to_string();
        assert!(error.contains("active sessions"));
        assert!(error.contains("open terminals"));
    }

    #[test]
    fn systemd_missing_unit_is_not_a_restart_error() {
        assert!(!systemd_unit_is_installed("not-found\n").unwrap());
        assert!(systemd_unit_is_installed("loaded\n").unwrap());
        assert!(systemd_unit_is_installed("").is_err());
    }

    #[test]
    fn version_compare() {
        assert!(version_newer("0.1.1", "0.1.0"));
        assert!(version_newer("0.2.0", "0.1.9"));
        assert!(version_newer("0.1.10", "0.1.9"));
        assert!(version_newer("v0.1.1", "0.1.0"));
        assert!(version_newer("0.1.0.1", "0.1.0"));
        assert!(!version_newer("0.1.0", "0.1.0"));
        assert!(!version_newer("0.1.0", "0.1.1"));
        // Garbage never counts as newer.
        assert!(!version_newer("", "0.1.0"));
        assert!(!version_newer("nightly", "0.1.0"));
    }

    #[test]
    fn install_kind_detection() {
        assert_eq!(
            detect_install_from(
                Path::new("/home/u/.komet/app/0.1.1/komet"),
                Some(Path::new("/home/u")),
            ),
            InstallKind::Managed {
                app_root: PathBuf::from("/home/u/.komet/app")
            }
        );
        assert_eq!(
            detect_install_from(
                Path::new("/Applications/Komet.app/Contents/MacOS/komet"),
                Some(Path::new("/Users/u")),
            ),
            InstallKind::MacApp {
                bundle: PathBuf::from("/Applications/Komet.app")
            }
        );
        // A path merely containing `.app` without the bundle layout is not a bundle.
        assert_eq!(
            detect_install_from(Path::new("/tmp/foo.app/komet"), None),
            InstallKind::Unmanaged
        );
        assert_eq!(
            detect_install_from(
                Path::new("/src/target/release/komet"),
                Some(Path::new("/home/u"))
            ),
            InstallKind::Unmanaged
        );
    }

    #[test]
    fn artifact_names_match_packaging() {
        let (os, arch) = platform_key();
        assert!(headless_artifact("0.2.0").starts_with("komet-0.2.0-"));
        assert_eq!(
            headless_artifact("0.2.0"),
            format!("komet-0.2.0-{os}-{arch}.tar.gz")
        );
        assert!(mac_app_artifact("0.2.0").ends_with("-app.tar.gz"));
    }

    #[test]
    fn manifest_parses_with_and_without_files() {
        let full: Manifest = serde_json::from_str(
            r#"{"version":"0.1.1","files":{"komet-0.1.1-linux-x86_64.tar.gz":{"sha256":"abc"}}}"#,
        )
        .unwrap();
        assert_eq!(full.version, "0.1.1");
        assert_eq!(
            full.files["komet-0.1.1-linux-x86_64.tar.gz"]
                .sha256
                .as_deref(),
            Some("abc")
        );
        let bare: Manifest = serde_json::from_str(r#"{"version":"0.1.1"}"#).unwrap();
        assert!(bare.files.is_empty());
    }

    /// A fresh Ed25519 key pair: (signing key, 32 byte public key).
    fn test_key_pair() -> (ring::signature::Ed25519KeyPair, [u8; 32]) {
        use ring::signature::KeyPair;
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public: [u8; 32] = pair.public_key().as_ref().try_into().unwrap();
        (pair, public)
    }

    const SIGNED_MANIFEST: &[u8] =
        br#"{"version":"0.2.0","files":{"komet-0.2.0-linux-x86_64.tar.gz":{"sha256":"abc"}}}"#;

    // Audit finding 3: only a manifest signed by the release key is trusted.
    #[test]
    fn signed_manifest_is_accepted() {
        let (pair, public) = test_key_pair();
        let signature = pair.sign(SIGNED_MANIFEST);
        let manifest =
            verify_manifest(SIGNED_MANIFEST, signature.as_ref(), &public, "0.2.0").unwrap();
        assert_eq!(manifest.version, "0.2.0");
        assert_eq!(
            manifest.files["komet-0.2.0-linux-x86_64.tar.gz"]
                .sha256
                .as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn tampered_or_foreign_manifests_are_rejected() {
        let (pair, public) = test_key_pair();
        let (other_pair, _) = test_key_pair();
        let signature = pair.sign(SIGNED_MANIFEST);

        let mut tampered = SIGNED_MANIFEST.to_vec();
        tampered[20] ^= 1;
        assert!(verify_manifest(&tampered, signature.as_ref(), &public, "0.2.0").is_err());

        let foreign = other_pair.sign(SIGNED_MANIFEST);
        assert!(verify_manifest(SIGNED_MANIFEST, foreign.as_ref(), &public, "0.2.0").is_err());

        assert!(
            verify_manifest(SIGNED_MANIFEST, &signature.as_ref()[..63], &public, "0.2.0").is_err()
        );
        assert!(verify_manifest(SIGNED_MANIFEST, &[], &public, "0.2.0").is_err());
    }

    // The release workflow signs with `openssl pkeyutl -sign -rawin`. These
    // fixtures were produced by that exact command with a throwaway key whose
    // private half was deleted, so they pin the format the updater accepts.
    #[test]
    fn openssl_signed_manifest_fixture_verifies() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let manifest = std::fs::read(fixtures.join("manifest.json")).unwrap();
        let signature = std::fs::read(fixtures.join("manifest.json.sig")).unwrap();
        let key_hex = std::fs::read_to_string(fixtures.join("release-public-key.hex")).unwrap();
        let key = parse_public_key(&key_hex).unwrap();
        let verified = verify_manifest(&manifest, &signature, &key, "0.2.0").unwrap();
        assert_eq!(verified.version, "0.2.0");
    }

    // A correctly signed manifest from an older release must not be served
    // under a newer tag to force a downgrade.
    #[test]
    fn manifest_version_must_match_the_release_tag() {
        let (pair, public) = test_key_pair();
        let signature = pair.sign(SIGNED_MANIFEST);
        let err =
            verify_manifest(SIGNED_MANIFEST, signature.as_ref(), &public, "0.3.0").unwrap_err();
        assert!(format!("{err:#}").contains("0.3.0"), "{err:#}");
    }

    #[test]
    fn release_public_key_parses_from_hex() {
        let (_, public) = test_key_pair();
        let hex: String = public.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(parse_public_key(&hex).unwrap(), public);
        assert!(parse_public_key("abcd").is_err());
        assert!(parse_public_key(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn a_file_without_a_checksum_is_never_downloaded() {
        let manifest = Manifest {
            version: "0.2.0".into(),
            files: BTreeMap::new(),
        };
        let err = expected_checksum(&manifest, "komet-0.2.0-linux-x86_64.tar.gz").unwrap_err();
        assert!(format!("{err:#}").contains("komet-0.2.0-linux-x86_64.tar.gz"));
    }

    #[cfg(unix)]
    #[test]
    fn headless_symlink_swap() {
        let tmp = tempfile::tempdir().unwrap();
        let app_root = tmp.path().join("app");
        for ver in ["0.1.0", "0.1.1"] {
            std::fs::create_dir_all(app_root.join(ver)).unwrap();
            std::fs::write(app_root.join(ver).join("komet"), ver).unwrap();
        }
        apply_headless(&app_root, "0.1.0").unwrap();
        assert_eq!(
            std::fs::read_link(app_root.join("current")).unwrap(),
            app_root.join("0.1.0")
        );
        // Swap over an existing symlink.
        apply_headless(&app_root, "0.1.1").unwrap();
        assert_eq!(
            std::fs::read_link(app_root.join("current")).unwrap(),
            app_root.join("0.1.1")
        );
        // Unstaged version refuses.
        assert!(apply_headless(&app_root, "0.2.0").is_err());
    }
}
