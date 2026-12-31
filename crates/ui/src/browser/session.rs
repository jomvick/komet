//! Contrôleur de session Chromium/CDP : thread dédié, canal de commandes
//! UI → CDP (`BrowserCommand`) et flux d'événements CDP → UI
//! (`BrowserEvent`).
//!
//! Extrait de `browser.rs` (phase 1 du plan navigateur) : la couche session
//! ne connaît rien de gpui côté rendu — elle reçoit des commandes, parle à
//! Chrome par WebSocket et pousse des événements (`push_event`/`push_event_lossy`).
//! Les structures UI (`BrowserSurface`, rendu, entrées) restent dans
//! `browser.rs` ; le lancement/pool Chromium est dans `process.rs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gpui::RenderImage;
use image::RgbaImage;
use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket, connect as ws_connect};

use super::cdp;
use super::cdp::{ConsoleLog, FindPageResult, OverlayElement};
use super::clear::ClearSelection;
use super::downloads;
use super::element::{ElementContext, ElementHover};
use super::process::{acquire_browser, desktop_user_agent_and_version};
use super::{DEFAULT_VIEWPORT, EmulatedDevice};

type WsStream = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Canal de commandes UI → CDP, doublé du self-pipe de réveil.
#[derive(Clone)]
pub(crate) struct CommandPipe {
    pub(crate) tx: mpsc::Sender<BrowserCommand>,
    pub(crate) wake_fd: Option<i32>,
}

impl CommandPipe {
    pub(crate) fn send(&self, command: BrowserCommand) {
        if self.tx.send(command).is_err() {
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(fd) = self.wake_fd {
            // non-bloquant : pipe plein = octets en attente = déjà réveillé
            unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
        }
    }
}

// wake CDP → UI : le thread CDP signale chaque lot d'événements ; la tâche
// gpui attend dessus (futures channel) au lieu de timer toutes les 8 ms.
pub(crate) type WakeTx = futures::channel::mpsc::UnboundedSender<()>;
pub(crate) type WakeRx = futures::channel::mpsc::UnboundedReceiver<()>;

fn push_event(events: &mpsc::SyncSender<BrowserEvent>, wake: &WakeTx, event: BrowserEvent) {
    let _ = events.send(event);
    let _ = wake.unbounded_send(());
}

/// Pour les frames : channel plein → frame perdue (l'UI garde la dernière).
/// Renvoie `true` si l'événement a été enfilé, `false` s'il a été rejeté.
fn push_event_lossy(
    events: &mpsc::SyncSender<BrowserEvent>,
    wake: &WakeTx,
    event: BrowserEvent,
) -> bool {
    let sent = events.try_send(event).is_ok();
    let _ = wake.unbounded_send(());
    sent
}

pub enum BrowserCommand {
    Back,
    Forward,
    GetNavHistory,
    Reload,
    Retry,
    Navigate(String),
    KeyPress {
        key: &'static str,
        code: &'static str,
        vk: Option<u32>,
        modifiers: u32,
    },
    KeyRelease {
        key: &'static str,
        code: &'static str,
        modifiers: u32,
    },
    InsertText(String),
    MousePress {
        x: f32,
        y: f32,
        button: &'static str,
        count: u32,
    },
    MouseRelease {
        x: f32,
        y: f32,
        button: &'static str,
        count: u32,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_x: f64,
        delta_y: f64,
    },
    /// Sonde de survol du mode « Add element » : `elementFromPoint` +
    /// rectangle/pastille, ~25×/s max côté UI.
    ProbeAt {
        x: f32,
        y: f32,
    },
    /// Clic en mode sélection : décrit l'élément pour créer un annotation draft.
    DescribeAt {
        x: f32,
        y: f32,
    },
    /// Find in Page : `step` 0 = nouvelle recherche, ±1 = occurrence
    /// suivante/précédente (même requête, sans rescanner le DOM).
    FindInPage {
        query: String,
        step: i32,
    },
    /// Ferme Find in Page : retire surlignages et style injecté.
    ClearFind,
    /// Device emulation : `Some` applique viewport mobile/UA/touch,
    /// `None` revient au viewport fluide de la zone.
    SetEmulation {
        device: Option<EmulatedDevice>,
    },
    /// Dialogue « Clear Storage » confirmé : `origins` = origines connues
    /// (historique + favoris + page courante) pour `Storage.clearDataForOrigin`.
    ClearBrowsingData {
        selection: ClearSelection,
        origins: Vec<String>,
    },
    TypeText(String),
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
    CaptureScreenshot,
    /// Captures a page image for a local, cropped annotation preview.
    CaptureAnnotationScreenshot {
        token: u64,
    },
    /// Apparence Komet → `prefers-color-scheme` de la page.
    SetColorScheme {
        dark: bool,
    },
    ToggleOverlay,
    /// Sonde formulaire de connexion (autofill Vault) : réponse
    /// `BrowserEvent::LoginProbe`.
    ProbeLogin,
    Evaluate(String),
    /// Réglage du dossier de téléchargements (Settings → Browser) : le
    /// ré-applique sur la session ouverte.
    SetDownloadDir(String),
    /// Importe des cookies dont la valeur est lisible dans le profil source.
    ImportCookies(Vec<super::import::ImportedCookie>),
    /// Le panneau browser s'affiche / se cache : caché, la session CDP se
    /// gare (stopScreencast, attente bloquante — zéro réveil CPU).
    SetVisible(bool),
    /// L'UI a consommé la frame ; le thread CDP acquitte Chrome (backpressure :
    /// au plus une frame non affichée, jamais de rattrapage coûteux).
    AckFrame(u64),
    Shutdown,
}

pub enum BrowserEvent {
    Page {
        image: Arc<RenderImage>,
        title: String,
        url: String,
        session_id: u64,
    },
    Title(String),
    Loading(bool),
    GoogleVerification(bool),
    NavHistory {
        can_back: bool,
        can_forward: bool,
    },
    Elements(Vec<OverlayElement>),
    Console(ConsoleLog),
    /// Résultat d'un `ProbeAt` : `None` quand plus rien ne survole
    /// (`elementFromPoint` → null).
    ElementHover(Option<ElementHover>),
    /// Résultat d'un `DescribeAt` : contexte complet de l'élément cliqué.
    ElementContext(Box<ElementContext>),
    /// Résultat d'un `FindInPage` : nombre d'occurrences et index courant
    /// (-1 quand aucune correspondance).
    FindResult {
        count: usize,
        index: i64,
    },
    /// Résultat d'un `ProbeLogin` : `Some` = formulaire de connexion
    /// détecté, `None` = pas de champ password visible (ou page sans DOM).
    LoginProbe(Option<cdp::LoginProbe>),
    Screenshot(Vec<u8>),
    AnnotationScreenshot {
        token: u64,
        bytes: Vec<u8>,
    },
    /// `Browser.downloadWillBegin` : un téléchargement démarre.
    DownloadStart {
        id: String,
        filename: String,
        url: String,
    },
    /// Progression (`receivedBytes`/`totalBytes`) ; `total` = `None` si la
    /// taille est inconnue (`-1` CDP).
    DownloadProgress {
        id: String,
        received: u64,
        total: Option<u64>,
    },
    /// État terminal : `ok` = fichier écrit, sinon annulé ; `path` est le
    /// chemin final quand il est connu.
    DownloadDone {
        id: String,
        ok: bool,
        path: Option<String>,
    },
    /// Une requête réseau démarre (`Network.requestWillBeSent`).
    NetworkStart {
        id: String,
        url: String,
        method: String,
    },
    /// Réponse reçue (`Network.responseReceived`).
    NetworkResponded {
        id: String,
        status: u16,
    },
    /// Échec réseau (`Network.loadingFailed`) ; `canceled` = abort côté page.
    NetworkFailed {
        id: String,
        error: String,
        canceled: bool,
    },
    Failed(String),
    /// Dégradation signalée à l'utilisateur (ex. repli --no-sandbox).
    Warning(String),
}

enum SessionResult {
    Retry,
    Shutdown,
}

fn gpui_render_image(image: RgbaImage) -> Arc<RenderImage> {
    crate::render_image::from_rgba(image)
}

/// Délai sans nouvelle frame après lequel la page est jugée immobile et
/// recapturée en PNG : le JPEG du screencast (sous-échantillonnage chroma)
/// délave les aplats et bave sur le texte coloré.
const SETTLE_DELAY: Duration = Duration::from_millis(250);
/// `session_id` des frames PNG de repos : jamais un id de screencast, donc
/// l'`AckFrame` que l'UI renvoie pour elles est ignoré.
pub(crate) const SETTLE_FRAME_ID: u64 = u64::MAX;
/// `Page.captureScreenshot` makes headless Chrome briefly render at its real
/// window size (≠ the emulated viewport once the device scale is forced),
/// then back. Those echo frames would flicker on screen and, differing from
/// the last frame, re-arm the settle capture forever.
const SETTLE_ECHO_WINDOW: Duration = Duration::from_millis(300);

/// Whether a screencast frame was rendered at the viewport we asked for
/// (`metadata.deviceWidth/Height`, CSS px). Missing metadata counts as a match.
fn frame_matches_viewport(params: &Value, viewport: (u32, u32, f32)) -> bool {
    let Some(meta) = params.get("metadata") else {
        return true;
    };
    let close = |key: &str, want: u32| {
        meta.get(key)
            .and_then(Value::as_f64)
            .is_none_or(|got| (got - f64::from(want)).abs() <= 1.0)
    };
    close("deviceWidth", viewport.0) && close("deviceHeight", viewport.1)
}

fn frame_fingerprint(data: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

/// Suit quelle frame CDP est la frame principale, pour ne jamais confondre URL
/// d'iframe et URL de la barre d'adresse.
#[derive(Default)]
pub(crate) struct UrlTracker {
    main_frame_id: Option<String>,
}

impl UrlTracker {
    #[cfg(test)]
    pub(crate) fn main_frame_id(&self) -> Option<&str> {
        self.main_frame_id.as_deref()
    }

    /// Renvoie la nouvelle URL courante si l'événement affecte la frame principale.
    /// `Page.navigatedWithinDocument` porte l'URL dans `params.url` (pas
    /// `params.frame.url`) — c'était le bug de la barre d'URL sur les SPA.
    pub(crate) fn on_nav_event(&mut self, method: &str, params: &Value) -> Option<String> {
        if method == "Page.navigatedWithinDocument" {
            let frame_id = params.get("frameId").and_then(Value::as_str)?;
            if self.main_frame_id.as_deref() != Some(frame_id) {
                return None;
            }
            return params.get("url").and_then(Value::as_str).map(str::to_owned);
        }
        if method == "Page.frameNavigated" {
            let frame = params.get("frame")?;
            if frame.get("parentId").is_some() {
                // event frameNavigated est aussi émis pour les iframes
                return None;
            }
            let url = frame.get("url").and_then(Value::as_str)?.to_owned();
            if let Some(id) = frame.get("id").and_then(Value::as_str) {
                self.main_frame_id = Some(id.to_owned());
            }
            return Some(url);
        }
        None
    }

    pub(crate) fn on_loading_event(&self, method: &str, frame_id: &str) -> Option<bool> {
        if self.main_frame_id.as_deref() != Some(frame_id) {
            return None;
        }
        match method {
            "Page.frameStartedLoading" => Some(true),
            "Page.frameStoppedLoading" => Some(false),
            _ => None,
        }
    }
}

pub(crate) fn navigate_error_message(error_text: &str, url: &str) -> String {
    if error_text.contains("ERR_CONNECTION_REFUSED") {
        format!("{url} ne répond pas — lance ton serveur, puis clique Recharger/Réessayer.")
    } else if error_text.contains("ERR_NAME_NOT_RESOLVED") {
        format!("{url} : adresse introuvable ({error_text}).")
    } else {
        format!("{url} : {error_text}")
    }
}

/// A superseded navigation answers `net::ERR_ABORTED` — Chrome cancelling the
/// OLD request because a newer one replaced it. That is not a failure of the
/// page the user is waiting for, so it must never reach the status bar.
pub(crate) fn reportable_navigation_error(error_text: &str, url: &str) -> Option<String> {
    if error_text.contains("ERR_ABORTED") {
        return None;
    }
    Some(navigate_error_message(error_text, url))
}

pub(crate) fn run_client(
    commands: Receiver<BrowserCommand>,
    events: mpsc::SyncSender<BrowserEvent>,
    wake: &WakeTx,
    wake_read: Option<i32>,
    initial_url: String,
    profile_key: String,
    download_dir: PathBuf,
) {
    let mut current_url = initial_url;
    // Le dossier de téléchargements voulu survit aux tentatives : appliqué
    // au démarrage de chaque session et mis à jour par SetDownloadDir où
    // qu'il arrive (session active, surface garée, attente d'échec).
    let mut download_dir = download_dir;
    let mut reconnect_attempts = 0u32;
    loop {
        // Chrome partagé du pool (keeper thread) ; la lease rendue au bout de
        // la session décrémente le refcount — à 0 le pool tue le process.
        let result = match acquire_browser(&profile_key) {
            Ok((page_ws, warning, _lease)) => {
                if let Some(warning) = warning {
                    push_event(&events, wake, BrowserEvent::Warning(warning));
                }
                let session_started = Instant::now();
                let result = run_session(
                    &commands,
                    &events,
                    wake,
                    wake_read,
                    &mut current_url,
                    &page_ws,
                    &mut download_dir,
                );
                if session_started.elapsed() >= Duration::from_secs(10) {
                    reconnect_attempts = 0;
                }
                result
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(SessionResult::Shutdown) => break,
            Ok(SessionResult::Retry) => reconnect_attempts = 0,
            Err(error) => {
                if is_browser_transport_error(&error) && reconnect_attempts < 5 {
                    let delay = Duration::from_millis(100 << reconnect_attempts);
                    reconnect_attempts += 1;
                    push_event(&events, wake, BrowserEvent::Loading(true));
                    thread::sleep(delay);
                    continue;
                }
                push_event(&events, wake, BrowserEvent::Failed(error));
                loop {
                    match commands.recv_timeout(Duration::from_secs(30)) {
                        // une URL tapée pendant l'échec relance le moteur
                        // comme Réessayer (sinon la surface reste morte)
                        Ok(BrowserCommand::Navigate(url)) => {
                            current_url = url;
                            reconnect_attempts = 0;
                            break;
                        }
                        Ok(BrowserCommand::Retry) => {
                            reconnect_attempts = 0;
                            break;
                        }
                        // changement de dossier pendant l'échec : retenu
                        // pour la session suivante
                        Ok(BrowserCommand::SetDownloadDir(path)) => {
                            download_dir = PathBuf::from(path);
                        }
                        Ok(BrowserCommand::Shutdown)
                        | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            }
        }
    }
}

fn is_browser_transport_error(error: &str) -> bool {
    error.starts_with("Le navigateur s'est arrêté de façon inattendue")
        || error.contains("WebSocket protocol error:")
        || error.contains("Connection reset")
        || error.contains("Connection refused")
        || error.contains("Broken pipe")
        || error.contains("Connection closed")
        || error.contains("AlreadyClosed")
        || error.contains("Failed to connect to browser WebSocket")
        || error.contains("Could not create page target on shared browser")
}

fn run_session(
    commands: &Receiver<BrowserCommand>,
    events: &mpsc::SyncSender<BrowserEvent>,
    wake: &WakeTx,
    wake_read: Option<i32>,
    current_url: &mut String,
    page_ws_url: &str,
    download_dir: &mut PathBuf,
) -> Result<SessionResult, String> {
    let (mut socket, _response) = ws_connect(page_ws_url)
        .map_err(|e| format!("Le navigateur s'est arrêté de façon inattendue ({e})."))?;
    // id de la cible CDP (pour Target.closeTarget à la fermeture de la surface)
    let target_id = page_ws_url.rsplit('/').next().unwrap_or("").to_owned();

    let mut next_id: u64 = 1;

    // Initialize CDP session
    socket
        .send(Message::Text(cdp::page_enable(next_id)))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    socket
        .send(Message::Text(cdp::runtime_enable(next_id)))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    socket
        .send(Message::Text(cdp::inspector_enable(next_id)))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // Réseau + téléchargements : avant la première navigation, pour ne rien
    // rater. setDownloadBehavior s'applique au navigateur entier ; le dossier
    // existe (resolve_download_dir), sinon Chrome refuse le comportement.
    socket
        .send(Message::Text(cdp::network_enable(next_id)))
        .map_err(|e| e.to_string())?;
    next_id += 1;
    let download_path = download_dir.to_string_lossy().into_owned();
    socket
        .send(Message::Text(cdp::set_download_behavior(
            next_id,
            &download_path,
        )))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // target=_blank / window.open : attacher automatiquement les popups pour
    // pouvoir les rediriger vers la vue courante (voir Target.attachedToTarget)
    socket
        .send(Message::Text(cdp::set_auto_attach(next_id)))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // Set initial device metrics to match default viewport
    socket
        .send(Message::Text(cdp::set_device_metrics(
            next_id,
            DEFAULT_VIEWPORT.0,
            DEFAULT_VIEWPORT.1,
            1.0,
            false,
        )))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    socket
        .send(Message::Text(cdp::start_screencast(
            next_id,
            DEFAULT_VIEWPORT.0,
            DEFAULT_VIEWPORT.1,
            "jpeg",
            90,
        )))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // Avant la navigation, pour que la page peigne d'emblée dans le bon thème.
    socket
        .send(Message::Text(cdp::set_color_scheme(
            next_id,
            crate::theme::current_appearance().is_dark(),
        )))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // Override Sec-CH-UA / navigator.userAgentData so headless Chromium does not
    // advertise "HeadlessChrome" in client hints.
    let (desktop_ua, desktop_ver) = desktop_user_agent_and_version();
    socket
        .send(Message::Text(cdp::set_desktop_user_agent_with_metadata(
            next_id,
            &desktop_ua,
            &desktop_ver,
        )))
        .map_err(|e| e.to_string())?;
    next_id += 1;

    // La navigation part APRÈS le startScreencast : le screencast capture
    // ainsi la page dès son premier paint. (Naviguer avant = la page finit
    // de peindre avant l'attachement et Chrome n'émet plus aucun frame.)
    // Sans URL (surface ouverte à vide) on reste sur about:blank.
    // id → URL demandée : la réponse d'une navigation annulée doit être
    // attribuée à SA cible, pas à la dernière URL tapée.
    let mut navigate_request_ids: HashMap<u64, String> = HashMap::new();
    if !current_url.trim().is_empty() {
        socket
            .send(Message::Text(cdp::page_navigate(next_id, current_url)))
            .map_err(|e| e.to_string())?;
        navigate_request_ids.insert(next_id, current_url.clone());
        next_id += 1;
    }

    let mut page_title = String::new();
    let mut screenshot_request_id: Option<u64> = None;
    let mut annotation_screenshot_request_ids = std::collections::HashMap::new();
    let mut title_request_id: Option<u64> = None;
    let mut google_verification_request_id: Option<u64> = None;
    let mut overlay_request_id: Option<u64> = None;
    let mut dialog_request_id: Option<u64> = None;
    let mut nav_history_request_id: Option<u64> = None;
    let mut nav_history_step: i32 = 0;
    let mut eval_request_ids = std::collections::HashSet::new();
    let mut probe_ids = std::collections::HashSet::new();
    let mut describe_id: Option<u64> = None;
    let mut find_id: Option<u64> = None;
    let mut login_probe_id: Option<u64> = None;
    let mut url_tracker = UrlTracker::default();
    // Progression de téléchargement : au plus un événement par guid toutes
    // les 250 ms (les états terminaux passent toujours).
    let mut download_progress_last: HashMap<String, Instant> = HashMap::new();

    // Set non-blocking on the underlying TCP stream so we can multiplex commands and frames
    set_socket_nonblocking(&mut socket, true)?;

    // frame screencast envoyée à l'UI mais pas encore acquittée par elle
    let mut pending_frame: Option<u64> = None;
    let mut visible = true;
    let mut last_dims = (DEFAULT_VIEWPORT.0, DEFAULT_VIEWPORT.1, 1.0f32);
    // `mobile` du dernier Emulation.setDeviceMetricsOverride — piloté par
    // BrowserCommand::SetEmulation (émulation device).
    let mut emulation_mobile = false;
    // Frame PNG de repos : échéance, requête en vol, et invalidation si une
    // frame screencast arrive pendant qu'elle est en vol.
    let mut settle_at: Option<Instant> = None;
    let mut settle_request_id: Option<u64> = None;
    let mut settle_stale = false;
    let mut settle_echo_until: Option<Instant> = None;
    // Empreinte de la dernière frame affichée : Chrome renvoie une frame
    // identique quand la capture PNG force un rendu, elle ne doit ni
    // remplacer le PNG net ni relancer un cycle de capture.
    let mut last_frame_fingerprint: Option<u64> = None;

    loop {
        // parké : attente bloquante, zéro réveil tant que le panneau est caché
        if !visible {
            match commands.recv() {
                Ok(BrowserCommand::SetVisible(true)) => {
                    visible = true;
                    last_frame_fingerprint = None;
                    let (w, h, scale) = last_dims;
                    send_screencast_restart(
                        &mut socket,
                        &mut next_id,
                        w,
                        h,
                        scale,
                        emulation_mobile,
                    )?;
                }
                Ok(BrowserCommand::SetDownloadDir(path)) => {
                    // Retenu pendant le parking et appliqué tout de suite : le
                    // socket vit, le prochain téléchargement utilisera ce
                    // dossier sans attendre le réveil.
                    *download_dir = PathBuf::from(&path);
                    let _ = socket.send(Message::Text(cdp::set_download_behavior(next_id, &path)));
                    next_id += 1;
                }
                Ok(BrowserCommand::SetColorScheme { dark }) => {
                    let _ = socket.send(Message::Text(cdp::set_color_scheme(next_id, dark)));
                    next_id += 1;
                }
                Ok(BrowserCommand::Shutdown) => {
                    let _ = socket.send(Message::Text(cdp::close_target(next_id, &target_id)));
                    return Ok(SessionResult::Shutdown);
                }
                Ok(BrowserCommand::Retry) => return Ok(SessionResult::Retry),
                Ok(_) => {}
                // plus d'UI : la surface est partie
                Err(_) => return Ok(SessionResult::Shutdown),
            }
            continue;
        }

        // 1. Process pending UI commands
        let mut pending_mouse_move: Option<(f32, f32)> = None;
        loop {
            let cmd = match commands.try_recv() {
                Ok(cmd) => cmd,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(SessionResult::Shutdown),
            };
            // Flush coalesced mouse move before any pointer/scroll action so
            // click/wheel events always observe the latest hover coordinates.
            if matches!(
                cmd,
                BrowserCommand::MousePress { .. }
                    | BrowserCommand::MouseRelease { .. }
                    | BrowserCommand::Scroll { .. }
            ) && let Some((mx, my)) = pending_mouse_move.take()
            {
                socket
                    .send(Message::Text(cdp::dispatch_mouse_move(next_id, mx, my)))
                    .map_err(|e| e.to_string())?;
                next_id += 1;
            }
            match cmd {
                BrowserCommand::Back | BrowserCommand::Forward | BrowserCommand::GetNavHistory => {
                    let step = match cmd {
                        BrowserCommand::Back => -1,
                        BrowserCommand::Forward => 1,
                        _ => 0,
                    };
                    nav_history_request_id = Some(next_id);
                    nav_history_step = step;
                    socket
                        .send(Message::Text(cdp::get_navigation_history(next_id)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::Reload => {
                    push_event_lossy(events, wake, BrowserEvent::Loading(true));
                    socket
                        .send(Message::Text(cdp::page_reload(next_id)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::Retry => return Ok(SessionResult::Retry),
                BrowserCommand::Navigate(url) => {
                    push_event_lossy(events, wake, BrowserEvent::Loading(true));
                    socket
                        .send(Message::Text(cdp::page_navigate(next_id, &url)))
                        .map_err(|e| e.to_string())?;
                    navigate_request_ids.insert(next_id, url.clone());
                    next_id += 1;
                    *current_url = url;
                }
                BrowserCommand::KeyPress {
                    key,
                    code,
                    vk,
                    modifiers,
                } => {
                    socket
                        .send(Message::Text(cdp::dispatch_key_event(
                            next_id,
                            "rawKeyDown",
                            key,
                            code,
                            vk,
                            modifiers,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::KeyRelease {
                    key,
                    code,
                    modifiers,
                } => {
                    socket
                        .send(Message::Text(cdp::dispatch_key_event(
                            next_id, "keyUp", key, code, None, modifiers,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::InsertText(text) => {
                    socket
                        .send(Message::Text(cdp::insert_text(next_id, &text)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::MousePress {
                    x,
                    y,
                    button,
                    count,
                } => {
                    socket
                        .send(Message::Text(cdp::dispatch_mouse_click(
                            next_id,
                            "mousePressed",
                            x,
                            y,
                            button,
                            count,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::MouseRelease {
                    x,
                    y,
                    button,
                    count,
                } => {
                    socket
                        .send(Message::Text(cdp::dispatch_mouse_click(
                            next_id,
                            "mouseReleased",
                            x,
                            y,
                            button,
                            count,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::MouseMove { x, y } => {
                    pending_mouse_move = Some((x, y));
                }
                BrowserCommand::Scroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                } => {
                    socket
                        .send(Message::Text(cdp::dispatch_mouse_wheel(
                            next_id, x, y, delta_x, delta_y,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::TypeText(text) => {
                    for ch in text.chars() {
                        socket
                            .send(Message::Text(cdp::dispatch_char_event(
                                next_id,
                                &ch.to_string(),
                            )))
                            .map_err(|e| e.to_string())?;
                        next_id += 1;
                    }
                }
                BrowserCommand::Resize {
                    width,
                    height,
                    scale,
                } => {
                    let dims_changed = screencast_needs_restart(last_dims, (width, height, scale));
                    last_dims = (width, height, scale);
                    if dims_changed {
                        last_frame_fingerprint = None;
                        // redémarre le screencast avec les nouvelles dimensions
                        // physiques ; sinon seules les métriques bougent
                        send_screencast_restart(
                            &mut socket,
                            &mut next_id,
                            width,
                            height,
                            scale,
                            emulation_mobile,
                        )?;
                    } else {
                        socket
                            .send(Message::Text(cdp::set_device_metrics(
                                next_id,
                                width,
                                height,
                                scale,
                                emulation_mobile,
                            )))
                            .map_err(|e| e.to_string())?;
                        next_id += 1;
                    }
                }
                BrowserCommand::SetEmulation { device } => {
                    emulation_mobile = device.as_ref().is_some_and(|d| d.mobile);
                    // User-Agent : retour au UA desktop avec metadata si None.
                    let ua_cmd = match device.as_ref().and_then(|d| d.user_agent) {
                        Some(ua) => cdp::set_user_agent_override(next_id, Some(ua)),
                        None => cdp::set_desktop_user_agent_with_metadata(
                            next_id,
                            &desktop_ua,
                            &desktop_ver,
                        ),
                    };
                    socket
                        .send(Message::Text(ua_cmd))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                    let touch = device.as_ref().is_some_and(|d| d.touch);
                    socket
                        .send(Message::Text(cdp::set_touch_emulation(next_id, touch)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                    // Ré-applique les métriques courantes avec le flag
                    // `mobile` — le Resize suivant (viewport device) suit.
                    let (w, h, scale) = last_dims;
                    socket
                        .send(Message::Text(cdp::set_device_metrics(
                            next_id,
                            w,
                            h,
                            scale,
                            emulation_mobile,
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::SetVisible(false) => {
                    visible = false;
                    settle_at = None;
                    settle_stale = true;
                    let _ = socket.send(Message::Text(cdp::stop_screencast(next_id)));
                    next_id += 1;
                }
                BrowserCommand::SetColorScheme { dark } => {
                    socket
                        .send(Message::Text(cdp::set_color_scheme(next_id, dark)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::SetVisible(true) => {}
                BrowserCommand::AckFrame(session_id) => {
                    if pending_frame == Some(session_id) {
                        pending_frame = None;
                        let _ = socket.send(Message::Text(cdp::screencast_frame_ack(
                            next_id, session_id,
                        )));
                        next_id += 1;
                    }
                }
                BrowserCommand::Shutdown => {
                    // la surface ferme SA cible ; le Chrome du pool survit si
                    // d'autres surfaces l'utilisent (kill à 0 ref par le pool)
                    let _ = socket.send(Message::Text(cdp::close_target(next_id, &target_id)));
                    return Ok(SessionResult::Shutdown);
                }
                BrowserCommand::CaptureScreenshot => {
                    screenshot_request_id = Some(next_id);
                    socket
                        .send(Message::Text(cdp::capture_screenshot(next_id)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::CaptureAnnotationScreenshot { token } => {
                    annotation_screenshot_request_ids.insert(next_id, token);
                    socket
                        .send(Message::Text(cdp::capture_screenshot(next_id)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::ToggleOverlay => {
                    overlay_request_id = Some(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::extract_elements_script(),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::ProbeAt { x, y } => {
                    probe_ids.insert(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::probe_at_script(x, y),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::DescribeAt { x, y } => {
                    describe_id = Some(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::describe_at_script(x, y),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::FindInPage { query, step } => {
                    // Une seule recherche « en vol » compte : les réponses
                    // arrivent dans l'ordre d'envoi, seule la dernière est
                    // à jour — les anciennes sont ignorées par l'id.
                    find_id = Some(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::find_in_page_script(&query, step),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::ClearFind => {
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::find_clear_script(),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::ClearBrowsingData { selection, origins } => {
                    // Cookies/cache : une commande chacun, effet profil.
                    if selection.cookies {
                        socket
                            .send(Message::Text(cdp::clear_browser_cookies(next_id)))
                            .map_err(|e| e.to_string())?;
                        next_id += 1;
                    }
                    if selection.cache {
                        socket
                            .send(Message::Text(cdp::clear_browser_cache(next_id)))
                            .map_err(|e| e.to_string())?;
                        next_id += 1;
                    }
                    // Données de sites : par origine connue (historique +
                    // favoris + page courante), pas de « toutes origines ».
                    if selection.site_data {
                        for origin in origins {
                            socket
                                .send(Message::Text(cdp::clear_data_for_origin(next_id, &origin)))
                                .map_err(|e| e.to_string())?;
                            next_id += 1;
                        }
                    }
                }
                BrowserCommand::ProbeLogin => {
                    login_probe_id = Some(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(
                            next_id,
                            &cdp::login_probe_script(),
                        )))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::Evaluate(expr) => {
                    eval_request_ids.insert(next_id);
                    socket
                        .send(Message::Text(cdp::evaluate(next_id, &expr)))
                        .map_err(|e| e.to_string())?;
                    next_id += 1;
                }
                BrowserCommand::SetDownloadDir(path) => {
                    // retenu pour les sessions à venir (Retry) et appliqué
                    // tout de suite sur celle-ci
                    *download_dir = PathBuf::from(&path);
                    let _ = socket.send(Message::Text(cdp::set_download_behavior(next_id, &path)));
                    next_id += 1;
                }
                BrowserCommand::ImportCookies(cookies) => {
                    for chunk in cookies.chunks(100) {
                        socket
                            .send(Message::Text(cdp::set_cookies(next_id, chunk)))
                            .map_err(|error| error.to_string())?;
                        next_id += 1;
                    }
                }
            }
        }
        if let Some((mx, my)) = pending_mouse_move {
            socket
                .send(Message::Text(cdp::dispatch_mouse_move(next_id, mx, my)))
                .map_err(|e| e.to_string())?;
            next_id += 1;
        }
        if settle_request_id.is_none()
            && let Some(due) = settle_at
            && Instant::now() >= due
        {
            settle_at = None;
            settle_stale = false;
            settle_request_id = Some(next_id);
            socket
                .send(Message::Text(cdp::capture_screenshot(next_id)))
                .map_err(|e| e.to_string())?;
            next_id += 1;
        }

        // 3. Drain all immediately available CDP messages (including any already
        // buffered by tungstenite) before sleeping in poll(2). Cap per turn so
        // UI commands are never starved during heavy screencast/network bursts.
        let mut drained_would_block = false;
        for _ in 0..64 {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    let Ok(val) = serde_json::from_str::<Value>(text.as_ref()) else {
                        continue;
                    };

                    // Check method
                    if let Some(method) = val.get("method").and_then(Value::as_str) {
                        match method {
                            "Inspector.targetCrashed" => {
                                // Sans ça la surface reste figée sur la dernière
                                // image, sans erreur ni Réessayer. Le Retry crée
                                // une cible neuve et recharge `current_url`.
                                let _ = socket
                                    .send(Message::Text(cdp::close_target(next_id, &target_id)));
                                return Err("La page a planté (processus de rendu arrêté). \
                                 Clique Réessayer pour la recharger."
                                    .to_owned());
                            }
                            "Page.screencastFrame" => {
                                if let Some(params) = val.get("params") {
                                    let session_id =
                                        params.get("sessionId").and_then(Value::as_u64);
                                    let data = params.get("data").and_then(Value::as_str);
                                    let fingerprint = data.map(frame_fingerprint);
                                    let around_capture = settle_request_id.is_some()
                                        || settle_echo_until.is_some_and(|t| Instant::now() < t);
                                    let unchanged = fingerprint.is_some()
                                        && fingerprint == last_frame_fingerprint;
                                    if unchanged
                                        || (around_capture
                                            && !frame_matches_viewport(params, last_dims))
                                    {
                                        // contenu inchangé, ou frame parasite de la
                                        // capture PNG : rien à afficher
                                        if let Some(session_id) = session_id {
                                            let _ = socket.send(Message::Text(
                                                cdp::screencast_frame_ack(next_id, session_id),
                                            ));
                                            next_id += 1;
                                        }
                                        continue;
                                    }
                                    last_frame_fingerprint = fingerprint;
                                    settle_at = Some(Instant::now() + SETTLE_DELAY);
                                    settle_stale = true;
                                    if let Some(session_id) = session_id {
                                        // backpressure : l'UI acquitte en consommant
                                        // (AckFrame). Une nouvelle frame avant l'ack →
                                        // l'ancienne est perdue (ack immédiat, Chrome
                                        // continue de produire).
                                        if let Some(stale) = pending_frame.replace(session_id) {
                                            let _ = socket.send(Message::Text(
                                                cdp::screencast_frame_ack(next_id, stale),
                                            ));
                                            next_id += 1;
                                        }
                                    }

                                    if let Some(base64_data) = data
                                        && let Ok(bytes) = STANDARD.decode(base64_data)
                                        && let Ok(dyn_image) = image::load_from_memory_with_format(
                                            &bytes,
                                            image::ImageFormat::Jpeg,
                                        )
                                    {
                                        let rgba = dyn_image.into_rgba8();
                                        let render_img = gpui_render_image(rgba);
                                        let pushed = push_event_lossy(
                                            events,
                                            wake,
                                            BrowserEvent::Page {
                                                image: render_img,
                                                title: page_title.clone(),
                                                url: current_url.clone(),
                                                session_id: session_id.unwrap_or(0),
                                            },
                                        );
                                        // If the UI channel was full and dropped the frame,
                                        // ack immediately so Chrome does not stall screencast.
                                        if !pushed && let Some(sid) = session_id {
                                            if pending_frame == Some(sid) {
                                                pending_frame = None;
                                            }
                                            let _ = socket.send(Message::Text(
                                                cdp::screencast_frame_ack(next_id, sid),
                                            ));
                                            next_id += 1;
                                        }
                                    }
                                }
                            }
                            "Page.navigatedWithinDocument" | "Page.frameNavigated" => {
                                // Le UrlTracker filtre les iframes ; l'URL vient de
                                // params.url (navigatedWithinDocument) ou params.frame.url.
                                if let Some(params) = val.get("params")
                                    && let Some(url) = url_tracker.on_nav_event(method, params)
                                {
                                    *current_url = url;
                                    // rafraîchit les états back/forward après chaque navigation
                                    nav_history_request_id = Some(next_id);
                                    nav_history_step = 0;
                                    socket
                                        .send(Message::Text(cdp::get_navigation_history(next_id)))
                                        .map_err(|e| e.to_string())?;
                                    next_id += 1;
                                }
                            }
                            "Page.frameStartedLoading" | "Page.frameStoppedLoading" => {
                                if let Some(frame_id) = val
                                    .get("params")
                                    .and_then(|p| p.get("frameId"))
                                    .and_then(Value::as_str)
                                    && let Some(loading) =
                                        url_tracker.on_loading_event(method, frame_id)
                                {
                                    push_event_lossy(events, wake, BrowserEvent::Loading(loading));
                                    if method == "Page.frameStoppedLoading" {
                                        title_request_id = Some(next_id);
                                        let _ = socket.send(Message::Text(cdp::evaluate(
                                            next_id,
                                            "document.title",
                                        )));
                                        next_id += 1;
                                        google_verification_request_id = Some(next_id);
                                        let _ = socket.send(Message::Text(cdp::evaluate(
                                            next_id,
                                            google_verification_probe_script(),
                                        )));
                                        next_id += 1;
                                    }
                                }
                            }
                            "Page.javascriptDialogOpening" => {
                                if let Some(params) = val.get("params") {
                                    let message =
                                        params.get("message").and_then(Value::as_str).unwrap_or("");
                                    let prompt = params
                                        .get("defaultPrompt")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned);
                                    // auto-accept : sinon la page reste bloquée sur alert()
                                    dialog_request_id = Some(next_id);
                                    socket
                                        .send(Message::Text(cdp::handle_java_script_dialog(
                                            next_id,
                                            true,
                                            prompt.as_deref(),
                                        )))
                                        .map_err(|e| e.to_string())?;
                                    next_id += 1;
                                    push_event(
                                        events,
                                        wake,
                                        BrowserEvent::Console(ConsoleLog {
                                            level: "dialog".into(),
                                            text: format!("{message} (accepté automatiquement)"),
                                        }),
                                    );
                                }
                            }
                            "Target.attachedToTarget" => {
                                if let Some(target_info) = val.pointer("/params/targetInfo") {
                                    let is_page = target_info.get("type").and_then(Value::as_str)
                                        == Some("page");
                                    let has_opener = target_info.get("openerId").is_some();
                                    // popup ouvert par la page → on y navigue dans la vue courante
                                    if is_page
                                        && has_opener
                                        && let Some(url) =
                                            target_info.get("url").and_then(Value::as_str)
                                    {
                                        *current_url = url.to_owned();
                                        push_event_lossy(events, wake, BrowserEvent::Loading(true));
                                        socket
                                            .send(Message::Text(cdp::page_navigate(next_id, url)))
                                            .map_err(|e| e.to_string())?;
                                        navigate_request_ids.insert(next_id, url.to_owned());
                                        next_id += 1;
                                    }
                                }
                            }
                            "Runtime.consoleAPICalled" => {
                                if let Some(params) = val.get("params") {
                                    let level = params
                                        .get("type")
                                        .and_then(Value::as_str)
                                        .unwrap_or("log")
                                        .to_owned();
                                    let mut text_parts = Vec::new();
                                    if let Some(args) = params.get("args").and_then(Value::as_array)
                                    {
                                        for arg in args {
                                            if let Some(val) = arg.get("value") {
                                                text_parts.push(val.to_string());
                                            } else if let Some(desc) =
                                                arg.get("description").and_then(Value::as_str)
                                            {
                                                text_parts.push(desc.to_owned());
                                            }
                                        }
                                    }
                                    push_event(
                                        events,
                                        wake,
                                        BrowserEvent::Console(ConsoleLog {
                                            level,
                                            text: text_parts.join(" "),
                                        }),
                                    );
                                }
                            }
                            "Runtime.exceptionThrown" => {
                                if let Some(params) = val.get("params") {
                                    let desc = params
                                        .get("exceptionDetails")
                                        .and_then(|e| e.get("text"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("Uncaught exception")
                                        .to_owned();
                                    push_event(
                                        events,
                                        wake,
                                        BrowserEvent::Console(ConsoleLog {
                                            level: "error".into(),
                                            text: desc,
                                        }),
                                    );
                                }
                            }
                            "Browser.downloadWillBegin" => {
                                if let Some(params) = val.get("params")
                                    && let Some(id) = params.get("guid").and_then(Value::as_str)
                                {
                                    let filename = params
                                        .get("suggestedFilename")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let url =
                                        params.get("url").and_then(Value::as_str).unwrap_or("");
                                    push_event(
                                        events,
                                        wake,
                                        BrowserEvent::DownloadStart {
                                            id: id.to_owned(),
                                            filename: filename.to_owned(),
                                            url: url.to_owned(),
                                        },
                                    );
                                }
                            }
                            "Browser.downloadProgress" => {
                                if let Some(params) = val.get("params")
                                    && let Some(id) = params.get("guid").and_then(Value::as_str)
                                {
                                    let received = params
                                        .get("receivedBytes")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0);
                                    let total = params
                                        .get("totalBytes")
                                        .and_then(Value::as_i64)
                                        .filter(|t| *t >= 0)
                                        .map(|t| t as u64);
                                    let state = params
                                        .get("state")
                                        .and_then(Value::as_str)
                                        .and_then(downloads::DownloadState::from_cdp);
                                    match state {
                                        Some(downloads::DownloadState::InProgress) => {
                                            // progression throttlée par guid
                                            let now = Instant::now();
                                            let send =
                                                download_progress_last.get(id).is_none_or(|last| {
                                                    now.duration_since(*last)
                                                        > Duration::from_millis(250)
                                                });
                                            if send {
                                                download_progress_last.insert(id.to_owned(), now);
                                                push_event_lossy(
                                                    events,
                                                    wake,
                                                    BrowserEvent::DownloadProgress {
                                                        id: id.to_owned(),
                                                        received,
                                                        total,
                                                    },
                                                );
                                            }
                                        }
                                        Some(state) => {
                                            download_progress_last.remove(id);
                                            let path = params
                                                .get("filePath")
                                                .and_then(Value::as_str)
                                                .map(str::to_owned);
                                            push_event(
                                                events,
                                                wake,
                                                BrowserEvent::DownloadDone {
                                                    id: id.to_owned(),
                                                    ok: state
                                                        == downloads::DownloadState::Completed,
                                                    path,
                                                },
                                            );
                                        }
                                        None => {}
                                    }
                                }
                            }
                            "Network.requestWillBeSent" => {
                                if let Some(params) = val.get("params")
                                    && let Some(id) =
                                        params.get("requestId").and_then(Value::as_str)
                                    && let Some(request) = params.get("request")
                                {
                                    let url =
                                        request.get("url").and_then(Value::as_str).unwrap_or("");
                                    let method =
                                        request.get("method").and_then(Value::as_str).unwrap_or("");
                                    push_event_lossy(
                                        events,
                                        wake,
                                        BrowserEvent::NetworkStart {
                                            id: id.to_owned(),
                                            url: url.to_owned(),
                                            method: method.to_owned(),
                                        },
                                    );
                                }
                            }
                            "Network.responseReceived" => {
                                if let Some(params) = val.get("params")
                                    && let Some(id) =
                                        params.get("requestId").and_then(Value::as_str)
                                    && let Some(status) =
                                        params.pointer("/response/status").and_then(Value::as_u64)
                                {
                                    push_event_lossy(
                                        events,
                                        wake,
                                        BrowserEvent::NetworkResponded {
                                            id: id.to_owned(),
                                            status: status as u16,
                                        },
                                    );
                                }
                            }
                            "Network.loadingFailed" => {
                                if let Some(params) = val.get("params")
                                    && let Some(id) =
                                        params.get("requestId").and_then(Value::as_str)
                                {
                                    let error = params
                                        .get("errorText")
                                        .and_then(Value::as_str)
                                        .unwrap_or("network error");
                                    let canceled = params
                                        .get("canceled")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    push_event_lossy(
                                        events,
                                        wake,
                                        BrowserEvent::NetworkFailed {
                                            id: id.to_owned(),
                                            error: error.to_owned(),
                                            canceled,
                                        },
                                    );
                                }
                            }
                            _ => {}
                        }
                    }

                    // Check responses to requests
                    if let Some(resp_id) = val.get("id").and_then(Value::as_u64) {
                        if let Some(requested_url) = navigate_request_ids.remove(&resp_id) {
                            if let Some(error_text) = val
                                .get("result")
                                .and_then(|r| r.get("errorText"))
                                .and_then(Value::as_str)
                                && !error_text.is_empty()
                                && let Some(message) =
                                    reportable_navigation_error(error_text, &requested_url)
                            {
                                push_event(events, wake, BrowserEvent::Failed(message));
                            }
                        } else if dialog_request_id == Some(resp_id) {
                            dialog_request_id = None;
                        } else if nav_history_request_id == Some(resp_id) {
                            nav_history_request_id = None;
                            if let Some(result) = val.get("result") {
                                let index = result
                                    .get("currentIndex")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let entries = result.get("entries").and_then(Value::as_array);
                                if let Some(entries) = entries {
                                    let can_back = index > 0;
                                    let can_forward = (index as usize) + 1 < entries.len();
                                    push_event_lossy(
                                        events,
                                        wake,
                                        BrowserEvent::NavHistory {
                                            can_back,
                                            can_forward,
                                        },
                                    );
                                    if nav_history_step != 0 {
                                        let target = index + nav_history_step as i64;
                                        if let Some(entry) =
                                            entries.get(target.unsigned_abs() as usize)
                                            && let Some(entry_id) =
                                                entry.get("id").and_then(Value::as_u64)
                                        {
                                            socket
                                                .send(Message::Text(
                                                    cdp::navigate_to_history_entry(
                                                        next_id, entry_id,
                                                    ),
                                                ))
                                                .map_err(|e| e.to_string())?;
                                            next_id += 1;
                                        }
                                        nav_history_step = 0;
                                    }
                                }
                            }
                        }
                        if settle_request_id == Some(resp_id) {
                            settle_request_id = None;
                            settle_echo_until = Some(Instant::now() + SETTLE_ECHO_WINDOW);
                            // une frame screencast plus récente a déjà été affichée
                            if !settle_stale
                                && let Some(base64_data) = val
                                    .get("result")
                                    .and_then(|r| r.get("data"))
                                    .and_then(Value::as_str)
                                && let Ok(bytes) = STANDARD.decode(base64_data)
                                && let Ok(dyn_image) = image::load_from_memory_with_format(
                                    &bytes,
                                    image::ImageFormat::Png,
                                )
                            {
                                push_event_lossy(
                                    events,
                                    wake,
                                    BrowserEvent::Page {
                                        image: gpui_render_image(dyn_image.into_rgba8()),
                                        title: page_title.clone(),
                                        url: current_url.clone(),
                                        session_id: SETTLE_FRAME_ID,
                                    },
                                );
                            }
                        } else if let Some(token) =
                            annotation_screenshot_request_ids.remove(&resp_id)
                        {
                            let bytes = val
                                .get("result")
                                .and_then(|r| r.get("data"))
                                .and_then(Value::as_str)
                                .and_then(|data| STANDARD.decode(data).ok())
                                .unwrap_or_default();
                            push_event(
                                events,
                                wake,
                                BrowserEvent::AnnotationScreenshot { token, bytes },
                            );
                        } else if screenshot_request_id == Some(resp_id) {
                            screenshot_request_id = None;
                            if let Some(base64_data) = val
                                .get("result")
                                .and_then(|r| r.get("data"))
                                .and_then(Value::as_str)
                                && let Ok(bytes) = STANDARD.decode(base64_data)
                            {
                                push_event(events, wake, BrowserEvent::Screenshot(bytes));
                            }
                        } else if google_verification_request_id == Some(resp_id) {
                            google_verification_request_id = None;
                            let detected = val
                                .pointer("/result/result/value")
                                .and_then(Value::as_bool)
                                .is_some_and(|challenge| {
                                    google_verification_detected(current_url, challenge)
                                });
                            push_event_lossy(
                                events,
                                wake,
                                BrowserEvent::GoogleVerification(detected),
                            );
                        } else if title_request_id == Some(resp_id) {
                            title_request_id = None;
                            if let Some(title) = val
                                .get("result")
                                .and_then(|r| r.get("result"))
                                .and_then(|res| res.get("value"))
                                .and_then(Value::as_str)
                            {
                                page_title = title.to_owned();
                                push_event_lossy(
                                    events,
                                    wake,
                                    BrowserEvent::Title(page_title.clone()),
                                );
                            }
                        } else if overlay_request_id == Some(resp_id) {
                            overlay_request_id = None;
                            if let Some(value) = val
                                .get("result")
                                .and_then(|r| r.get("result"))
                                .and_then(|res| res.get("value"))
                                && let Ok(elements) =
                                    serde_json::from_value::<Vec<OverlayElement>>(value.clone())
                            {
                                push_event(events, wake, BrowserEvent::Elements(elements));
                            }
                        } else if probe_ids.remove(&resp_id) {
                            // `null` côté page → plus d'élément survolé.
                            let hover = val
                                .pointer("/result/result/value")
                                .and_then(|v| {
                                    serde_json::from_value::<Option<ElementHover>>(v.clone()).ok()
                                })
                                .flatten();
                            push_event_lossy(events, wake, BrowserEvent::ElementHover(hover));
                        } else if describe_id == Some(resp_id) {
                            describe_id = None;
                            if let Some(value) = val
                                .get("result")
                                .and_then(|r| r.get("result"))
                                .and_then(|res| res.get("value"))
                                && let Ok(context) =
                                    serde_json::from_value::<ElementContext>(value.clone())
                            {
                                push_event(
                                    events,
                                    wake,
                                    BrowserEvent::ElementContext(Box::new(context)),
                                );
                            }
                        } else if find_id == Some(resp_id) {
                            find_id = None;
                            // `{count, index}` produit par find_in_page_script ;
                            // toute autre forme (erreur JS, page sans CSS.highlights)
                            // est ignorée — le compteur reste à son état précédent.
                            if let Some(value) = val.pointer("/result/result/value")
                                && let Ok(result) =
                                    serde_json::from_value::<FindPageResult>(value.clone())
                            {
                                push_event(
                                    events,
                                    wake,
                                    BrowserEvent::FindResult {
                                        count: result.count,
                                        index: result.index,
                                    },
                                );
                            }
                        } else if login_probe_id == Some(resp_id) {
                            login_probe_id = None;
                            // `null` (pas de formulaire) ou un objet
                            // `{origin,url,user,pass}` ; toute autre forme
                            // est ignorée — la sonde reste à son état.
                            let probe = val.pointer("/result/result/value").and_then(|v| {
                                serde_json::from_value::<cdp::LoginProbe>(v.clone()).ok()
                            });
                            push_event(events, wake, BrowserEvent::LoginProbe(probe));
                        } else if eval_request_ids.remove(&resp_id) {
                            let text = if let Some(err) = val.get("error") {
                                format!("Error: {err}")
                            } else if let Some(res) =
                                val.get("result").and_then(|r| r.get("result"))
                            {
                                res.get("value")
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| res.to_string())
                            } else {
                                "undefined".into()
                            };
                            push_event(
                                events,
                                wake,
                                BrowserEvent::Console(ConsoleLog {
                                    level: "result".into(),
                                    text,
                                }),
                            );
                        }
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = socket.send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) => {
                    return Err(
                        "Le navigateur a fermé la connexion CDP de façon inattendue.".to_owned(),
                    );
                }
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    drained_would_block = true;
                    break;
                }
                Err(e) => {
                    return Err(format!(
                        "Le navigateur s'est arrêté de façon inattendue ({e}). \
                     Clique Réessayer pour le relancer."
                    ));
                }
                _ => {}
            }
        } // end inner CDP drain loop

        // 4. Only sleep in poll(2) when the socket had no more buffered messages.
        if drained_would_block {
            #[cfg(target_os = "linux")]
            match raw_socket_fd(&socket) {
                Some(fd) => {
                    let timeout_ms = settle_at.map_or(-1, |due| {
                        due.saturating_duration_since(Instant::now())
                            .as_millis()
                            .min(i32::MAX as u128) as i32
                    });
                    wait_io(fd, wake_read, timeout_ms);
                }
                None => thread::sleep(Duration::from_millis(4)),
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = &wake_read;
                thread::sleep(Duration::from_millis(4));
            }
        }
    }
}

fn google_verification_detected(url: &str, page_challenge: bool) -> bool {
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let is_google = host == "google.com" || host.ends_with(".google.com");
    is_google
        && (page_challenge
            || url.contains("google.com/sorry/")
            || url.contains("google.com/recaptcha/"))
}

fn google_verification_probe_script() -> &'static str {
    r#"(() => {
      const body = document.body?.innerText || '';
      const title = document.title || '';
      const captcha = document.querySelector('#captcha-form, #captcha, iframe[src*="recaptcha"], iframe[src*="captcha"], [id*="captcha"]');
      return location.hostname === 'google.com' || location.hostname.endsWith('.google.com')
        ? Boolean(captcha || /unusual traffic|automated queries|verify you are human|our systems have detected/i.test(body) || /sorry\/index|recaptcha/i.test(location.pathname + title))
        : false;
    })()"#
}

fn set_socket_nonblocking(socket: &mut WsStream, nonblocking: bool) -> Result<(), String> {
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream
            .set_nonblocking(nonblocking)
            .map_err(|e| e.to_string()),
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn raw_socket_fd(socket: &WsStream) -> Option<i32> {
    use std::os::fd::AsRawFd;
    match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => Some(stream.as_raw_fd()),
        _ => None,
    }
}

/// Bloque jusqu'à activité sur le socket CDP ou le self-pipe de commandes.
/// Renvoie true si le pipe a réveillé (des commandes attendent). Zéro réveil
/// à vide : le thread dort dans poll(2), pas dans une boucle à 4 ms.
/// `timeout_ms` = -1 attend indéfiniment.
#[cfg(target_os = "linux")]
fn wait_io(socket_fd: i32, wake_fd: Option<i32>, timeout_ms: i32) -> bool {
    let mut fds = [
        libc::pollfd {
            fd: socket_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let count = if wake_fd.is_some() { 2 } else { 1 };
    loop {
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), count, timeout_ms) };
        if ready < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
    let pipe_fired = fds[1].revents & libc::POLLIN != 0;
    if pipe_fired {
        // vide le pipe (sinon poll re-rentre immédiatement en boucle)
        if let Some(fd) = wake_fd {
            let mut buf = [0u8; 64];
            unsafe { while libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {} }
        }
    }
    pipe_fired
}

/// Le screencast est borné en pixels physiques (`maxWidth`/`maxHeight`) :
/// tout changement de taille physique — y compris un deviceScaleFactor seul
/// (écran Retina, zoom) — doit le relancer, sinon Chrome réduit l'image.
fn screencast_needs_restart(prev: (u32, u32, f32), next: (u32, u32, f32)) -> bool {
    let physical = |(w, h, scale): (u32, u32, f32)| {
        (
            ((w as f32) * scale).round() as u32,
            ((h as f32) * scale).round() as u32,
        )
    };
    prev.0 != next.0 || prev.1 != next.1 || physical(prev) != physical(next)
}

/// Métriques + redémarrage du screencast aux nouvelles dimensions.
fn send_screencast_restart(
    socket: &mut WsStream,
    next_id: &mut u64,
    width: u32,
    height: u32,
    scale: f32,
    mobile: bool,
) -> Result<(), String> {
    socket
        .send(Message::Text(cdp::set_device_metrics(
            *next_id, width, height, scale, mobile,
        )))
        .map_err(|e| e.to_string())?;
    *next_id += 1;

    let _ = socket.send(Message::Text(cdp::stop_screencast(*next_id)));
    *next_id += 1;

    let physical_w = ((width as f32) * scale).round() as u32;
    let physical_h = ((height as f32) * scale).round() as u32;
    socket
        .send(Message::Text(cdp::start_screencast(
            *next_id,
            physical_w.max(width),
            physical_h.max(height),
            "jpeg",
            90,
        )))
        .map_err(|e| e.to_string())?;
    *next_id += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scale_change_alone_restarts_the_screencast() {
        // fenêtre déplacée sur un écran Retina : même taille CSS, ×2 physique
        assert!(screencast_needs_restart((800, 600, 1.0), (800, 600, 2.0)));
        assert!(screencast_needs_restart((800, 600, 1.0), (801, 600, 1.0)));
        assert!(!screencast_needs_restart((800, 600, 2.0), (800, 600, 2.0)));
    }

    #[test]
    fn google_verification_is_detected_only_on_google_pages() {
        assert!(google_verification_detected(
            "https://www.google.com/sorry/index?q=komet",
            false
        ));
        assert!(google_verification_detected(
            "https://www.google.com/search?q=komet",
            true
        ));
        assert!(!google_verification_detected(
            "https://example.com/sorry/index",
            true
        ));
        assert!(!google_verification_detected(
            "https://www.google.com/search?q=komet",
            false
        ));
    }

    #[test]
    fn google_verification_probe_checks_captcha_and_challenge_copy() {
        let script = google_verification_probe_script();
        assert!(script.contains("#captcha-form"));
        assert!(script.contains("recaptcha"));
        assert!(script.contains("unusual traffic"));
        assert!(script.contains("location.hostname === 'google.com'"));
    }

    #[test]
    fn superseded_navigation_is_not_a_failure() {
        // Chrome aborts the OLD navigation when a newer URL replaces it.
        assert_eq!(
            reportable_navigation_error("net::ERR_ABORTED", "https://www.google.com/search?q=xal"),
            None
        );
    }

    #[test]
    fn a_real_failure_names_its_own_url() {
        let message =
            reportable_navigation_error("net::ERR_CONNECTION_REFUSED", "http://localhost:3000/")
                .expect("a real navigation error is reported");
        assert!(message.contains("http://localhost:3000/"));
        assert!(message.contains("lance ton serveur"));
    }

    #[test]
    fn browser_transport_disconnects_are_recoverable() {
        assert!(is_browser_transport_error(
            "Le navigateur s'est arrêté de façon inattendue (WebSocket protocol error: Connection reset without closing handshake)"
        ));
        assert!(is_browser_transport_error(
            "WebSocket protocol error: Connection reset without closing handshake"
        ));
        assert!(is_browser_transport_error(
            "Failed to connect to browser WebSocket at ws://127.0.0.1:1234/devtools/browser/id"
        ));
        assert!(!is_browser_transport_error("net::ERR_CONNECTION_REFUSED"));
        assert!(!is_browser_transport_error(
            "La page a planté (processus de rendu arrêté)."
        ));
    }

    #[test]
    fn capture_echo_frames_at_the_window_size_are_rejected() {
        let frame = |w: f64, h: f64| serde_json::json!({ "metadata": { "deviceWidth": w, "deviceHeight": h } });
        let viewport = (1280, 800, 2.0);
        assert!(frame_matches_viewport(&frame(1280.0, 800.0), viewport));
        assert!(frame_matches_viewport(&frame(1280.5, 799.6), viewport));
        assert!(!frame_matches_viewport(&frame(640.0, 400.0), viewport));
        assert!(frame_matches_viewport(&serde_json::json!({}), viewport));
    }
}
