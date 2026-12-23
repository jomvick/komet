use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command as ProcessCommand, Stdio};
use std::sync::mpsc;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};

/// Chrome partagé par profil : une entrée par `profile_key`, refcountée par
/// surface. Retirer l'entrée (0 refs) drop le sender de kill → le thread
/// keeper tue le process. Le keeper détient le Child et ne meurt qu'avec lui,
/// donc PR_SET_PDEATHSIG tue Chrome si komet plante (pas d'orphelin).
struct PoolEntry {
    refs: u32,
    browser_ws: String,
    // seul son drop compte : retirer l'entrée tue le Chrome via le keeper
    _kill: mpsc::Sender<()>,
}

static POOL: LazyLock<Mutex<HashMap<String, PoolEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Sérialise les acquires : deux surfaces ouvertes en rafale ne doivent pas
/// lancer deux Chrome sur le même profil (le verrou user-data-dir fait
/// déléguer le 2e au 1er, qui meurt sans endpoint CDP).
static SPAWN_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Une lease sur le Chrome du profil : le drop relâche une ref ; à 0 le
/// process est tué. `(page_ws_url, warning_sandbox, lease)`.
pub struct PooledBrowser {
    profile_key: String,
}

impl Drop for PooledBrowser {
    fn drop(&mut self) {
        release_browser_ref(&self.profile_key);
    }
}

/// Relâche une ref ; `true` si l'entrée a été retirée (dernière ref).
fn release_browser_ref(profile_key: &str) -> bool {
    let Ok(mut pool) = POOL.lock() else {
        return false;
    };
    let Some(entry) = pool.get_mut(profile_key) else {
        return false;
    };
    if release_ref(&mut entry.refs) == Refcount::Last {
        pool.remove(profile_key);
        true
    } else {
        false
    }
}

/// Réserve une ref sous le verrou du pool avant de créer la page target :
/// le dernier drop concurrent ne peut plus retirer l'entrée ni tuer Chrome
/// pendant l'opération.
fn reserve_existing_browser(profile_key: &str) -> Option<String> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let entry = pool.get_mut(profile_key)?;
    acquire_ref(&mut entry.refs);
    Some(entry.browser_ws.clone())
}

pub fn acquire_browser(
    profile_key: &str,
) -> Result<(String, Option<String>, PooledBrowser), String> {
    let _serial = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Un Chrome vit déjà pour ce profil → on y ouvre notre page target.
    if let Some(browser_ws) = reserve_existing_browser(profile_key) {
        match create_page_target(&browser_ws) {
            Ok(page_ws) => {
                return Ok((
                    page_ws,
                    None,
                    PooledBrowser {
                        profile_key: profile_key.to_owned(),
                    },
                ));
            }
            // Cible impossible à créer : on rend la ref réservée. Si d'autres
            // surfaces vivent encore sur ce Chrome, on ne le tue pas ; sinon
            // l'entrée est purgée et on repart sur un spawn neuf.
            Err(error) => {
                if !release_browser_ref(profile_key) {
                    return Err(error);
                }
            }
        }
    }

    // 2. Spawn neuf (thread keeper + readiness + fallback sandbox).
    let (page_ws, browser_ws, warning, kill) = spawn_pooled_browser(profile_key)?;
    match POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(profile_key.to_owned())
    {
        Entry::Vacant(slot) => {
            slot.insert(PoolEntry {
                refs: 1,
                browser_ws,
                _kill: kill,
            });
        }
        Entry::Occupied(_) => unreachable!("SPAWN_LOCK sérialise les acquires"),
    }
    Ok((
        page_ws,
        warning,
        PooledBrowser {
            profile_key: profile_key.to_owned(),
        },
    ))
}

fn spawn_pooled_browser(
    profile_key: &str,
) -> Result<(String, String, Option<String>, mpsc::Sender<()>), String> {
    let (kill_tx, kill_rx) = mpsc::channel::<()>();
    let (reply_tx, reply_rx) =
        mpsc::sync_channel::<Result<(String, String, Option<String>), String>>(1);
    let key = profile_key.to_owned();

    thread::Builder::new()
        .name("komet-browser-keeper".into())
        .spawn(move || {
            // sandbox-first : on tente AVEC sandbox ; --no-sandbox uniquement
            // en repli si Chrome refuse de démarrer sandboxé.
            let launched = match launch_browser(&key, false) {
                Ok((child, ws)) => Ok((child, ws, None)),
                Err(e) if needs_sandbox_fallback(&e) => {
                    launch_browser(&key, true).map(|(child, ws)| (child, ws, Some(e)))
                }
                Err(e) => Err(e),
            };
            let (mut child, browser_ws, warning) = match launched {
                Ok(ok) => ok,
                Err(e) => {
                    let _ = reply_tx.send(Err(e));
                    return;
                }
            };
            let page_ws = match port_of(&browser_ws)
                .and_then(|port| resolve_page_ws_url(&browser_ws, port))
            {
                Ok(ws) => ws,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reply_tx.send(Err(e));
                    return;
                }
            };
            if reply_tx.send(Ok((page_ws, browser_ws, warning))).is_err() {
                // plus d'acquéreur : personne n'utilisera ce Chrome
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            // keeper : un signal, des senders droppés ou la mort de komet
            // (PDEATHSIG) arrêtent le process.
            let _ = kill_rx.recv();
            let _ = child.kill();
            let _ = child.wait();
        })
        .map_err(|e| format!("Failed to spawn browser keeper thread: {e}"))?;

    // couvre readiness 25 s + fallback sandbox (Chrome sandboxé échoue en <1 s)
    reply_rx
        .recv_timeout(Duration::from_secs(60))
        .map_err(|_| "Browser CDP startup timed out or keeper died".to_owned())
        .and_then(|inner| inner)
        .map(|(page_ws, browser_ws, warning)| (page_ws, browser_ws, warning, kill_tx))
}

fn launch_browser(profile_key: &str, no_sandbox: bool) -> Result<(Child, String), String> {
    let executable = find_browser_executable()
        .map(|path| resolve_browser_executable(path))
        .ok_or_else(|| {
            "No compatible browser executable found. Please install Chromium, Google Chrome, \
             Brave, Microsoft Edge, or Obscura, or set CHROME_PATH."
                .to_owned()
        })?;

    let profile_dir = browser_profile_path(profile_key);
    let config_dir = profile_dir.join("config");
    let data_dir = profile_dir.join("data");
    let cache_dir = profile_dir.join("cache");
    let crash_dir = profile_dir.join("crashes");
    let _ = std::fs::create_dir_all(&config_dir);
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    let _ = std::fs::create_dir_all(&crash_dir);

    let mut cmd = ProcessCommand::new(&executable);
    cmd.env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/dev/null")
        // Certains paquets Chromium/Qt héritent des variables de l'application
        // hôte. Le navigateur reste strictement headless : offscreen évite
        // qu'un binaire Qt tente d'ouvrir Wayland/X11 à sa place.
        .env("QT_QPA_PLATFORM", "offscreen")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY");

    cmd.arg("--headless=new")
        .arg("--ozone-platform=headless")
        .arg("--remote-debugging-port=0")
        .arg("--hide-scrollbars")
        // gpui does not color-manage the frames we display: have Chrome render
        // plain sRGB so pages match a normal browser on an sRGB display.
        .arg("--force-color-profile=srgb")
        // Headless Chrome captures the screencast at 1x whatever the emulated
        // deviceScaleFactor, so frames were half resolution on Retina. 2x lifts
        // that ceiling; lower window scales are bounded by the screencast's
        // maxWidth/maxHeight.
        .arg("--force-device-scale-factor=2")
        .arg("--disable-gpu")
        .arg("--disable-quic")
        .arg("--disable-blink-features=AutomationControlled")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-sync")
        .arg("--disable-background-networking")
        .arg("--disable-default-apps")
        .arg("--disable-extensions")
        .arg("--disable-translate")
        .arg("--disable-breakpad")
        .arg("--disable-crash-reporter")
        .arg(format!("--crash-dumps-dir={}", crash_dir.display()))
        .arg("--disable-component-update")
        .arg("--disable-domain-reliability")
        .arg("--disable-client-side-phishing-detection")
        .arg("--mute-audio")
        .arg("--password-store=basic")
        .arg("--use-mock-keychain")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--allow-insecure-localhost")
        .arg(format!("--user-agent={}", browser_user_agent(&executable)))
        .arg(format!("--user-data-dir={}", profile_dir.display()));

    if no_sandbox {
        cmd.arg("--no-sandbox");
    }

    #[cfg(target_os = "linux")]
    // Chrome meurt avec le thread keeper (donc avec komet) — pas d'orphelin.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            Ok(())
        });
    }

    // La page naît sur about:blank : la navigation est déclenchée par la
    // session CDP APRÈS le startScreencast, sinon une page rapide (localhost)
    // finit de peindre avant l'attachement et Chrome n'émet plus aucun frame.
    cmd.arg("about:blank")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "Failed to spawn browser engine at {}: {e}",
            executable.display()
        )
    })?;

    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Browser process stderr not available".into());
    };

    match wait_for_cdp_endpoint(&mut child, stderr) {
        Ok(browser_ws) => Ok((child, browser_ws)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// UA « normale » : le jeton `HeadlessChrome` déclenche les pages anti-bot
/// (DuckDuckGo sert « les bots utilisent aussi DuckDuckGo »), ce qui bloquait
/// les recherches. On garde la version réelle du binaire installé.
fn browser_user_agent(executable: &Path) -> String {
    let version = browser_version(executable).unwrap_or_else(|| "142.0.0.0".to_owned());
    format_user_agent(&version)
}

fn format_user_agent(version: &str) -> String {
    let platform = if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else {
        "X11; Linux x86_64"
    };
    format!(
        "Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{version} Safari/537.36"
    )
}

/// Cached `(user_agent, full_version)` for the detected browser binary so
/// `session.rs` can also override `Sec-CH-UA` (`userAgentMetadata`) without
/// spawning `--version` on every tab.
pub(crate) fn desktop_user_agent_and_version() -> (String, String) {
    static CACHED: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let version = find_browser_executable()
                .and_then(|exe| browser_version(&exe))
                .unwrap_or_else(|| "142.0.0.0".to_owned());
            let ua = format_user_agent(&version);
            (ua, version)
        })
        .clone()
}

#[cfg(unix)]
fn browser_version(executable: &Path) -> Option<String> {
    let output = ProcessCommand::new(executable)
        .arg("--version")
        .output()
        .ok()?;
    parse_version(&String::from_utf8_lossy(&output.stdout))
}

/// `chrome --version` → « Chromium 155.0.8059.84 … ».
#[cfg(unix)]
fn parse_version(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_owned)
}

#[cfg(not(unix))]
fn browser_version(_executable: &Path) -> Option<String> {
    None
}

pub fn find_browser_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHROME_PATH")
        .or_else(|| std::env::var_os("KOMET_BROWSER_BIN"))
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    {
        return Some(path);
    }

    let names = [
        "google-chrome-stable",
        "google-chrome",
        "chromium-browser",
        "chromium",
        "brave-browser",
        "brave",
        "microsoft-edge-stable",
        "microsoft-edge",
        "obscura",
    ];

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mac_apps = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Brave Browser.app/Contents/MacOS/Brave Browser",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ];
        // ~/Applications : installation sans droits administrateur
        let roots = [
            Some(PathBuf::from("/Applications")),
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Applications")),
        ];
        for root in roots.into_iter().flatten() {
            for app in mac_apps {
                let candidate = root.join(app);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let win_prefixes = [
            std::env::var("ProgramFiles").ok(),
            std::env::var("ProgramFiles(x86)").ok(),
            std::env::var("LOCALAPPDATA").ok(),
        ];
        let win_relatives = [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
            r"Chromium\Application\chrome.exe",
        ];
        for prefix in win_prefixes.into_iter().flatten() {
            for rel in win_relatives {
                let candidate = Path::new(&prefix).join(rel);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let linux_paths = [
            "/usr/lib64/chromium-browser/chromium-browser",
            "/usr/lib/chromium/chromium",
            "/usr/lib/chromium-browser/chromium-browser",
            "/opt/google/chrome/chrome",
            "/opt/microsoft/msedge/msedge",
            "/opt/brave.com/brave/brave-browser",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium-browser",
            "/usr/bin/chromium",
            "/usr/bin/brave-browser",
            "/usr/bin/microsoft-edge-stable",
            "/snap/bin/chromium",
        ];
        for path in linux_paths {
            let candidate = Path::new(path);
            if candidate.is_file() {
                return Some(candidate.to_path_buf());
            }
        }
    }

    None
}

/// Résout les wrappers de distribution vers leur binaire Chromium réel.
/// Fedora expose notamment `/usr/bin/chromium-browser -> ...sh`, tandis que
/// le processus exécutable se trouve comme binaire voisin.
fn resolve_browser_executable(executable: PathBuf) -> PathBuf {
    let canonical = std::fs::canonicalize(&executable).unwrap_or(executable);

    #[cfg(target_os = "linux")]
    {
        let Some(parent) = canonical.parent() else {
            return canonical;
        };

        let stem = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".sh"))
            .unwrap_or_else(|| canonical.file_name().and_then(|n| n.to_str()).unwrap_or(""));

        if !stem.is_empty() {
            let sibling = parent.join(stem);
            if sibling.is_file() && sibling != canonical {
                return sibling;
            }
        }
    }

    canonical
}

fn wait_for_cdp_endpoint(child: &mut Child, stderr: ChildStderr) -> Result<String, String> {
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::Builder::new()
        .name("komet-cdp-readiness".into())
        .spawn(move || {
            let reader = BufReader::new(stderr);
            // l'extrait stderr sert à reconnaître un échec de sandbox
            // (needs_sandbox_fallback) et à diagnostiquer les autres cas
            let mut excerpt = String::new();
            for line in reader.lines().map_while(Result::ok) {
                if let Some(idx) = line.find("DevTools listening on ") {
                    let ws_url = line[idx + "DevTools listening on ".len()..]
                        .trim()
                        .to_owned();
                    if ws_url.starts_with("ws://") {
                        let _ = tx.send(Ok(ws_url));
                        return;
                    }
                }
                if excerpt.len() < 4096 {
                    excerpt.push_str(&line);
                    excerpt.push('\n');
                }
            }
            let _ = tx.send(Err(format!(
                "Browser exited without outputting CDP WebSocket endpoint. stderr:\n{excerpt}"
            )));
        })
        .map_err(|e| format!("Failed to spawn CDP listener thread: {e}"))?;

    let browser_ws = match rx.recv_timeout(Duration::from_secs(25)) {
        Ok(res) => res?,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err("Browser CDP endpoint timed out after 25 seconds".into());
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let status = child.try_wait().ok().flatten();
            return Err(format!(
                "Browser process exited prematurely (status: {status:?})"
            ));
        }
    };

    Ok(browser_ws)
}

fn port_of(browser_ws: &str) -> Result<u16, String> {
    browser_ws
        .split(':')
        .nth(2)
        .and_then(|p| p.split('/').next())
        .and_then(|p| p.parse::<u16>().ok())
        .ok_or_else(|| format!("Could not parse port from browser ws URL: {browser_ws}"))
}

/// Ouvre un NOUVEAU page target sur un Chrome déjà lancé (le pool partage un
/// Chrome par profil : chaque surface a sa propre cible). La cible naît sur
/// about:blank : la session CDP navigue après le startScreencast (une seule
/// charge, capturée depuis le début).
fn create_page_target(browser_ws: &str) -> Result<String, String> {
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::{Message, connect as ws_connect};

    let port = port_of(browser_ws)?;
    let mut socket = None;
    for _ in 0..20 {
        if let Ok((s, _)) = ws_connect(browser_ws) {
            if let MaybeTlsStream::Plain(stream) = s.get_ref() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
            }
            socket = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut socket =
        socket.ok_or_else(|| format!("Failed to connect to browser WebSocket at {browser_ws}"))?;

    // Fenêtre dédiée : un onglet de plus dans la fenêtre existante passerait
    // devant, et Chrome headless ne peint plus l'onglet masqué — l'autre
    // surface du profil ne recevait plus aucune frame.
    let create_cmd = serde_json::json!({
        "id": 1,
        "method": "Target.createTarget",
        "params": { "url": "about:blank", "newWindow": true }
    })
    .to_string();
    socket
        .send(Message::Text(create_cmd))
        .map_err(|e| e.to_string())?;

    for _ in 0..10 {
        if let Ok(Message::Text(text)) = socket.read()
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(target_id) = val
                .pointer("/result/targetId")
                .and_then(serde_json::Value::as_str)
        {
            return Ok(format!("ws://127.0.0.1:{port}/devtools/page/{target_id}"));
        }
    }
    Err("Could not create page target on shared browser".into())
}

fn resolve_page_ws_url(browser_ws: &str, port: u16) -> Result<String, String> {
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::{Message, connect as ws_connect};

    let mut socket = None;
    for _ in 0..20 {
        if let Ok((s, _)) = ws_connect(browser_ws) {
            if let MaybeTlsStream::Plain(stream) = s.get_ref() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
            }
            socket = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut socket =
        socket.ok_or_else(|| format!("Failed to connect to browser WebSocket at {browser_ws}"))?;

    socket
        .send(Message::Text(
            r#"{"id":1,"method":"Target.getTargets"}"#.into(),
        ))
        .map_err(|e| e.to_string())?;

    for _ in 0..5 {
        if let Ok(Message::Text(text)) = socket.read() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                && let Some(targets) = val
                    .get("result")
                    .and_then(|r| r.get("targetInfos"))
                    .and_then(|t| t.as_array())
            {
                for target in targets {
                    if target.get("type").and_then(|t| t.as_str()) == Some("page")
                        && let Some(target_id) = target.get("targetId").and_then(|i| i.as_str())
                    {
                        return Ok(format!("ws://127.0.0.1:{port}/devtools/page/{target_id}"));
                    }
                }
                // targetInfos received but no page target found yet -> proceed immediately to createTarget
                break;
            }
        } else {
            break;
        }
    }

    let create_cmd = serde_json::json!({
        "id": 2,
        "method": "Target.createTarget",
        "params": { "url": "about:blank" }
    })
    .to_string();
    socket
        .send(Message::Text(create_cmd))
        .map_err(|e| e.to_string())?;

    for _ in 0..10 {
        if let Ok(Message::Text(text)) = socket.read()
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(target_id) = val
                .get("result")
                .and_then(|r| r.get("targetId"))
                .and_then(|i| i.as_str())
        {
            return Ok(format!("ws://127.0.0.1:{port}/devtools/page/{target_id}"));
        }
    }

    Err("Could not resolve page target from browser WebSocket".into())
}

/// Genre de profil Chromium : humain (clé de panneau, persistant — cookies,
/// stockage de l'utilisateur) ou agent (sessions d'automatisation). Une
/// session d'agent ne doit jamais réutiliser le profil humain sans choix
/// explicite : ses clés vivent dans l'espace de noms `agent:`.
#[allow(dead_code)] // contrat de la Phase 3 (outils agent) — utilisé par son wiring à venir
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileKind {
    Human,
    Agent,
}

/// Clé de profil pour une session d'agent — espace de noms dédié, disjoint
/// des clés de panneau (`space-canvas:*`, IDs de chat). La Phase 3 (outils
/// agent) s'appuie dessus : un agent reçoit toujours
/// `agent_profile_key(session)` et non le profil du panneau visible.
#[allow(dead_code)] // idem — consommé quand la Phase 3 créera des surfaces agent
pub fn agent_profile_key(agent_session: &str) -> String {
    format!("agent:{agent_session}")
}

/// Profil humain unique Komet : les cookies sont partagés entre les fenêtres
/// du browser, comme dans une session de navigateur standard.
pub fn human_profile_key() -> String {
    "human:default".to_owned()
}

/// Classe une clé de profil. Les clés de panneau (chats UUID,
/// `space-canvas:*`) ne peuvent pas entrer en collision : le préfixe `agent:`
/// est réservé.
#[allow(dead_code)]
pub fn profile_kind(profile_key: &str) -> ProfileKind {
    if profile_key.starts_with("agent:") {
        ProfileKind::Agent
    } else {
        ProfileKind::Human
    }
}

pub fn browser_profile_path(profile_key: &str) -> PathBuf {
    let digest = Sha256::digest(profile_key.as_bytes());
    let name = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();

    if let Some(data_dir) = std::env::var_os("KOMET_DATA_DIR").map(PathBuf::from) {
        let path = data_dir.join("komet").join("browser-profiles").join(&name);
        if std::fs::create_dir_all(&path).is_ok() {
            return path;
        }
    }

    if let Some(local_data) = dirs::data_local_dir() {
        let path = local_data
            .join("komet")
            .join("browser-profiles")
            .join(&name);
        if std::fs::create_dir_all(&path).is_ok() {
            return path;
        }
    }

    let path = std::env::temp_dir().join("komet-browser").join(&name);
    let _ = std::fs::create_dir_all(&path);
    path
}

// stubs RED (TDD #76) — implémentation dans la phase GREEN
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refcount {
    Kept,
    Last,
}

fn acquire_ref(refs: &mut u32) {
    *refs += 1;
}

fn release_ref(refs: &mut u32) -> Refcount {
    if *refs > 1 {
        *refs -= 1;
        Refcount::Kept
    } else {
        *refs = 0;
        Refcount::Last
    }
}

fn needs_sandbox_fallback(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("failed to move to new namespace") || e.contains("suid sandbox")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::Path;

    #[test]
    fn agent_profiles_are_namespaced_and_disjoint_from_human_panels() {
        // les clés humaines connues ne peuvent pas entrer dans l'espace agent
        for human in ["space-canvas:", "0f0e7d9a-chat"] {
            assert_eq!(profile_kind(human), ProfileKind::Human);
        }
        // l'espace agent est disjoint et reproductible
        let key = agent_profile_key("run-42");
        assert_eq!(key, "agent:run-42");
        assert_eq!(profile_kind(&key), ProfileKind::Agent);
        // deux sessions d'agent → deux profils isolés (cookies jamais
        // partagés entre agents ni avec l'humain)
        assert_ne!(
            browser_profile_path(&agent_profile_key("a")),
            browser_profile_path(&agent_profile_key("b"))
        );
        assert_ne!(
            browser_profile_path(&agent_profile_key("a")),
            browser_profile_path("space-canvas:demo")
        );
        assert_eq!(human_profile_key(), "human:default");
        assert_eq!(
            browser_profile_path(&human_profile_key()),
            browser_profile_path(&human_profile_key())
        );
        assert_ne!(
            browser_profile_path(&agent_profile_key("a")),
            browser_profile_path(&human_profile_key())
        );
    }

    #[test]
    fn pool_refcount_kills_only_on_last_release() {
        let mut refs: HashMap<String, u32> = HashMap::new();
        // deux surfaces sur le même profil partagent le même Chrome
        acquire_ref(refs.entry("p".into()).or_insert(0));
        acquire_ref(refs.entry("p".into()).or_insert(0));
        assert_eq!(refs["p"], 2, "deux surfaces = 2 refs");
        assert_eq!(release_ref(refs.get_mut("p").unwrap()), Refcount::Kept);
        assert_eq!(refs["p"], 1);
        assert_eq!(release_ref(refs.get_mut("p").unwrap()), Refcount::Last);
        assert_eq!(refs["p"], 0, "dernière release = 0 ref (le pool kill)");
    }

    #[test]
    fn reserved_ref_keeps_shared_browser_alive_across_last_drop() {
        let key = format!("reserve-test-{}", std::process::id());
        let insert = |refs| {
            let (kill, _kill_rx) = mpsc::channel();
            POOL.lock().unwrap().insert(
                key.clone(),
                PoolEntry {
                    refs,
                    browser_ws: "ws://127.0.0.1:1/devtools/browser/test".into(),
                    _kill: kill,
                },
            );
        };

        // L'ancienne surface drop pendant create_page_target : la ref réservée
        // garde l'entrée (et le Chrome) en vie.
        insert(1);
        assert_eq!(
            reserve_existing_browser(&key).as_deref(),
            Some("ws://127.0.0.1:1/devtools/browser/test")
        );
        assert!(!release_browser_ref(&key));
        assert_eq!(POOL.lock().unwrap().get(&key).map(|e| e.refs), Some(1));
        assert!(release_browser_ref(&key));

        // Échec de create_page_target avec une autre surface vivante : la ref
        // réservée est rendue sans tuer le Chrome partagé.
        insert(1);
        assert!(reserve_existing_browser(&key).is_some());
        assert!(!release_browser_ref(&key));
        assert_eq!(POOL.lock().unwrap().get(&key).map(|e| e.refs), Some(1));
        assert!(release_browser_ref(&key));
        assert!(!POOL.lock().unwrap().contains_key(&key));
    }

    #[test]
    fn detects_sandbox_failure_signatures() {
        assert!(needs_sandbox_fallback(
            "Failed to move to new namespace: PID namespaces supported, Network namespace supported, but failed: errno = Operation not permitted"
        ));
        assert!(needs_sandbox_fallback(
            "Running without the SUID sandbox! Read more at https://chromium.googlesource.com/"
        ));
        assert!(needs_sandbox_fallback(
            "The SUID sandbox helper binary was found, but is not configured correctly."
        ));
        assert!(!needs_sandbox_fallback("net::ERR_CONNECTION_REFUSED"));
        assert!(!needs_sandbox_fallback(""));
    }

    #[test]
    fn user_agent_never_advertises_headless() {
        let ua = browser_user_agent(Path::new("/nonexistent-browser-binary"));
        assert!(ua.starts_with("Mozilla/5.0 ("), "{ua}");
        assert!(!ua.to_ascii_lowercase().contains("headless"), "{ua}");
        assert!(ua.contains("Chrome/"), "{ua}");
    }

    #[cfg(unix)]
    #[test]
    fn parses_browser_version_line() {
        assert_eq!(
            parse_version("Chromium 155.0.8059.84 Built from source for Fedora release 44\n"),
            Some("155.0.8059.84".to_owned())
        );
        assert_eq!(parse_version(""), None);
    }
}
