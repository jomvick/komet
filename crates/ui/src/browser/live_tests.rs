//! Tests de non-régression de la surface navigateur contre un vrai Chrome
//! headless (couleurs, thème, repos, HiDPI, crash, reconnexion, panneaux partagés).
//! Ignorés par défaut : ils lancent le navigateur trouvé par
//! `find_browser_executable`.
//!
//! `cargo test -p komet-ui --lib browser::live_tests -- --ignored`

use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::process::find_browser_executable;
use super::session::{BrowserCommand, BrowserEvent, SETTLE_FRAME_ID, run_client};

/// Le test de crash tue des renderers de ce process : les tests ne doivent
/// pas tourner en parallèle.
static LIVE: Mutex<()> = Mutex::new(());

fn live() -> MutexGuard<'static, ()> {
    assert!(
        find_browser_executable().is_some(),
        "no Chromium-family browser found (set CHROME_PATH)"
    );
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Fond rouge en thème sombre, vert en thème clair.
const SCHEME_PAGE: &str = "data:text/html,<style>html,body{margin:0;height:100%;\
background:%2300ff00}@media(prefers-color-scheme:dark){html,body{background:%23ff0000}}</style>";

#[derive(Debug)]
struct Frame {
    session_id: u64,
    /// Premier pixel, ordre BGRA (celui qu'attend gpui).
    bgra: [u8; 4],
    size: (i32, i32),
}

impl Frame {
    fn is_settle(&self) -> bool {
        self.session_id == SETTLE_FRAME_ID
    }

    fn near(&self, bgr: [u8; 3]) -> bool {
        self.bgra[..3]
            .iter()
            .zip(bgr)
            .all(|(got, want)| got.abs_diff(want) < 40)
    }
}

struct Panel {
    tx: mpsc::Sender<BrowserCommand>,
    rx: mpsc::Receiver<BrowserEvent>,
    wake_w: i32,
    _wake_rx: super::session::WakeRx,
}

impl Panel {
    fn open(profile: &str, url: &str) -> Panel {
        let (tx, cmd_rx) = mpsc::channel();
        let (ev_tx, rx) = mpsc::sync_channel(64);
        let (wake_tx, wake_rx) = futures::channel::mpsc::unbounded();
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid two-element buffer.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) },
            0
        );
        let (url, profile) = (
            url.to_owned(),
            format!("live-{profile}-{}", std::process::id()),
        );
        std::thread::spawn(move || {
            run_client(
                cmd_rx,
                ev_tx,
                &wake_tx,
                Some(fds[0]),
                url,
                profile,
                std::env::temp_dir(),
            )
        });
        Panel {
            tx,
            rx,
            wake_w: fds[1],
            _wake_rx: wake_rx,
        }
    }

    fn send(&self, command: BrowserCommand) {
        let _ = self.tx.send(command);
        // SAFETY: writes one byte to the non-blocking wake pipe we own.
        unsafe { libc::write(self.wake_w, b"x".as_ptr().cast(), 1) };
    }

    /// Frames et erreurs reçues pendant `window`, en acquittant comme l'UI.
    fn collect(&self, window: Duration) -> (Vec<Frame>, Vec<String>) {
        let start = Instant::now();
        let (mut frames, mut errors) = (Vec::new(), Vec::new());
        while start.elapsed() < window {
            match self.rx.recv_timeout(Duration::from_millis(20)) {
                Ok(BrowserEvent::Page {
                    image, session_id, ..
                }) => {
                    if session_id != SETTLE_FRAME_ID {
                        self.send(BrowserCommand::AckFrame(session_id));
                    }
                    let size = image.size(0);
                    frames.push(Frame {
                        session_id,
                        bgra: image.as_bytes(0).expect("frame 0")[..4]
                            .try_into()
                            .expect("4 bytes"),
                        size: (size.width.0, size.height.0),
                    });
                }
                Ok(BrowserEvent::Failed(error)) => errors.push(error),
                _ => {}
            }
        }
        (frames, errors)
    }

    /// Attend la frame PNG de repos (page immobile).
    fn settle(&self) -> Frame {
        let (frames, errors) = self.collect(Duration::from_secs(8));
        assert!(errors.is_empty(), "session failed: {errors:?}");
        frames
            .into_iter()
            .rev()
            .find(Frame::is_settle)
            .expect("no idle PNG frame within 8 s")
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.send(BrowserCommand::Shutdown);
        std::thread::sleep(Duration::from_millis(300));
    }
}

const RED: [u8; 3] = [0, 0, 255];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [255, 0, 0];

#[test]
#[ignore = "launches a real Chromium"]
fn live_colors_reach_the_ui_in_bgra_and_follow_the_color_scheme() {
    let _live = live();
    let panel = Panel::open("colors", SCHEME_PAGE);
    panel.send(BrowserCommand::SetColorScheme { dark: true });
    let dark = panel.settle();
    assert!(dark.near(RED), "dark scheme should paint red, got {dark:?}");

    panel.send(BrowserCommand::SetColorScheme { dark: false });
    let (frames, _) = panel.collect(Duration::from_secs(2));
    let jpeg = frames
        .iter()
        .find(|f| !f.is_settle())
        .expect("a screencast frame");
    assert!(jpeg.near(GREEN), "JPEG frame should be green, got {jpeg:?}");
    let png = frames
        .iter()
        .rev()
        .find(|f| f.is_settle())
        .expect("an idle frame");
    assert!(png.near(GREEN), "idle PNG should be green, got {png:?}");
}

#[test]
#[ignore = "launches a real Chromium"]
fn live_idle_page_stops_sending_frames() {
    let _live = live();
    let panel = Panel::open("idle", SCHEME_PAGE);
    panel.settle();
    let (frames, _) = panel.collect(Duration::from_secs(2));
    assert!(frames.is_empty(), "static page kept streaming: {frames:?}");
}

#[test]
#[ignore = "launches a real Chromium"]
fn live_scale_change_streams_full_resolution_frames() {
    let _live = live();
    let panel = Panel::open("hidpi", SCHEME_PAGE);
    panel.settle();
    panel.send(BrowserCommand::Resize {
        width: 800,
        height: 600,
        scale: 2.0,
    });
    // le contenu doit changer pour que Chrome émette des frames screencast
    panel.send(BrowserCommand::Evaluate(
        "document.body.style.background='#0000ff'".into(),
    ));
    let (frames, _) = panel.collect(Duration::from_secs(2));
    let streamed = frames
        .iter()
        .rev()
        .find(|f| !f.is_settle())
        .expect("screencast frame after resize");
    assert_eq!(streamed.size, (1600, 1200), "{frames:?}");
    assert!(streamed.near(BLUE));
}

#[test]
#[ignore = "launches a real Chromium"]
fn live_renderer_crash_is_reported_and_retry_recovers() {
    let _live = live();
    let panel = Panel::open("crash", SCHEME_PAGE);
    panel.settle();
    for pid in own_renderers() {
        // SAFETY: plain signal to a child renderer of this test process.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let (_, errors) = panel.collect(Duration::from_secs(2));
    assert!(
        errors.iter().any(|e| e.contains("La page a planté")),
        "no crash error: {errors:?}"
    );
    panel.send(BrowserCommand::Retry);
    let recovered = panel.settle();
    assert!(!recovered.bgra.iter().take(3).all(|&b| b == 0));
}

#[test]
#[ignore = "launches a real Chromium"]
fn live_two_panels_on_one_profile_keep_rendering() {
    let _live = live();
    let first = Panel::open("shared", SCHEME_PAGE);
    first.send(BrowserCommand::SetColorScheme { dark: true });
    assert!(first.settle().near(RED));
    let second = Panel::open("shared", SCHEME_PAGE);
    second.settle();

    first.send(BrowserCommand::Evaluate(
        "document.body.style.background='#0000ff'".into(),
    ));
    let (frames, _) = first.collect(Duration::from_secs(2));
    assert!(
        frames.iter().any(|f| f.near(BLUE)),
        "first panel froze once the second opened: {frames:?}"
    );
}

#[test]
#[ignore = "launches a real Chromium"]
fn live_browser_exit_reconnects_without_manual_retry() {
    let _live = live();
    let first = Panel::open("browser-exit", SCHEME_PAGE);
    let (initial_frames, initial_errors) = first.collect(Duration::from_secs(8));
    assert!(
        initial_errors.is_empty(),
        "initial session failed: {initial_errors:?}"
    );
    assert!(!initial_frames.is_empty(), "initial browser did not render");
    let second = Panel::open("browser-exit", SCHEME_PAGE);
    let (second_frames, second_errors) = second.collect(Duration::from_secs(8));
    assert!(
        second_errors.is_empty(),
        "second session failed: {second_errors:?}"
    );
    assert!(
        !second_frames.is_empty(),
        "second browser surface did not render"
    );

    let browser = own_browser_pid().expect("test Chromium process");
    // SAFETY: this PID is the Chromium browser child owned by this test process.
    assert_eq!(unsafe { libc::kill(browser, libc::SIGKILL) }, 0);

    for (name, panel) in [("first", &first), ("second", &second)] {
        let (frames, errors) = panel.collect(Duration::from_secs(8));
        assert!(
            errors.is_empty(),
            "{name} recovery surfaced an error: {errors:?}"
        );
        assert!(
            !frames.is_empty(),
            "{name} surface did not render after restart"
        );
    }
}

/// Renderers Chrome descendant de ce process de test.
fn own_renderers() -> Vec<i32> {
    own_chrome_processes()
        .into_iter()
        .filter(|(_, args)| args.contains("--type=renderer"))
        .map(|(pid, _)| pid)
        .collect()
}

fn own_browser_pid() -> Option<i32> {
    own_chrome_processes()
        .into_iter()
        .find(|(_, args)| args.contains("--remote-debugging-port=0") && !args.contains("--type="))
        .map(|(pid, _)| pid)
}

fn own_chrome_processes() -> Vec<(i32, String)> {
    let out = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,args="])
        .output()
        .expect("ps");
    let rows: Vec<(i32, i32, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let ppid = parts.next()?.parse().ok()?;
            Some((pid, ppid, parts.collect::<Vec<_>>().join(" ")))
        })
        .collect();
    let mut tree = vec![std::process::id() as i32];
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        tree.extend(rows.iter().filter(|r| r.1 == parent).map(|r| r.0));
        i += 1;
    }
    rows.into_iter()
        .filter(|r| tree.contains(&r.0))
        .map(|r| (r.0, r.2))
        .collect()
}
